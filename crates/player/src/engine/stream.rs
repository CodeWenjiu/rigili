use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use reqwest::header::{
    ACCEPT_RANGES, CONTENT_RANGE, HeaderMap, HeaderValue, ORIGIN, RANGE, REFERER,
};

pub(super) const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(super) const REFERER_URL: &str = "https://www.bilibili.com/";
const ORIGIN_URL: &str = "https://www.bilibili.com";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const CHUNK_SIZE: usize = 256 * 1024;

fn shared_http() -> &'static (tokio::runtime::Runtime, reqwest::Client) {
    static HTTP: OnceLock<(tokio::runtime::Runtime, reqwest::Client)> = OnceLock::new();
    HTTP.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rigili-av-io")
            .enable_all()
            .build()
            .expect("initialize player HTTP runtime");
        let mut headers = HeaderMap::new();
        headers.insert(REFERER, HeaderValue::from_static(REFERER_URL));
        headers.insert(ORIGIN, HeaderValue::from_static(ORIGIN_URL));
        // Disable automatic redirect Referer rewriting so 302 CDN hops keep
        // `Referer: https://www.bilibili.com/` instead of getting 403 Forbidden.
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .referer(false)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()
            .expect("initialize player HTTP client");
        (runtime, client)
    })
}

pub(super) fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

pub(super) fn is_hls_url(url: &str) -> bool {
    let base = url.split('?').next().unwrap_or(url);
    base.len() >= 5 && base[base.len() - 5..].eq_ignore_ascii_case(".m3u8")
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BufferProgress {
    pub(super) read_pos: u64,
    pub(super) queued_bytes: usize,
    pub(super) total_len: Option<u64>,
    pub(super) eof: bool,
}

pub(super) enum StreamSource {
    File {
        file: File,
        len: u64,
        pos: u64,
    },
    Http(Box<HttpStream>),
}

impl StreamSource {
    pub(super) fn open(url: &str, max_buffer_bytes: usize) -> Result<Self, String> {
        if is_http_url(url) {
            Ok(Self::Http(Box::new(HttpStream::open(
                url.to_owned(),
                max_buffer_bytes,
            )?)))
        } else {
            let file = File::open(url).map_err(|error| format!("open {url}: {error}"))?;
            let len = file
                .metadata()
                .map_err(|error| format!("stat {url}: {error}"))?
                .len();
            Ok(Self::File { file, len, pos: 0 })
        }
    }

    pub(super) fn abort(&self) {
        if let Self::Http(http) = self {
            http.abort();
        }
    }

    pub(super) fn buffer_progress(&self) -> BufferProgress {
        match self {
            Self::File { len, pos, .. } => BufferProgress {
                read_pos: *pos,
                queued_bytes: 0,
                total_len: Some(*len),
                eof: true,
            },
            Self::Http(http) => http.buffer_progress(),
        }
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        match self {
            Self::File { file, pos, .. } => {
                let n = file.read(buf).map_err(|error| error.to_string())?;
                *pos += n as u64;
                Ok(n)
            }
            Self::Http(http) => http.read(buf),
        }
    }

    pub(super) fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        const AVSEEK_SIZE: i32 = 0x10000;
        const SEEK_SET: i32 = 0;
        const SEEK_CUR: i32 = 1;
        const SEEK_END: i32 = 2;

        if whence & AVSEEK_SIZE != 0 {
            return match self {
                Self::File { len, .. } => Ok(*len as i64),
                Self::Http(http) => Ok(http.total_len().map_or(-1, |len| len as i64)),
            };
        }

        let base_whence = whence & !0x20000;
        match self {
            Self::File { file, len, pos } => {
                let target = match base_whence {
                    SEEK_SET => SeekFrom::Start(offset.max(0) as u64),
                    SEEK_CUR => SeekFrom::Current(offset),
                    SEEK_END => SeekFrom::End(offset),
                    _ => return Err(format!("unsupported seek whence {whence}")),
                };
                let next = file.seek(target).map_err(|error| error.to_string())?;
                *pos = next.min(*len);
                Ok(next as i64)
            }
            Self::Http(http) => {
                let target = match base_whence {
                    SEEK_SET => offset.max(0) as u64,
                    SEEK_CUR => http.pos().saturating_add_signed(offset),
                    SEEK_END => {
                        let Some(total) = http.total_len() else {
                            return Err("cannot seek from end on unknown-length stream".into());
                        };
                        total.saturating_add_signed(offset)
                    }
                    _ => return Err(format!("unsupported seek whence {whence}")),
                };
                http.seek_to(target)?;
                Ok(target as i64)
            }
        }
    }
}

struct CachedChunk {
    data: Vec<u8>,
    last_used: u64,
}

struct BlockCache {
    chunks: HashMap<u64, CachedChunk>,
    cached_bytes: usize,
    max_bytes: usize,
    prefetch_ahead: usize,
    tick: u64,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        let max_bytes = max_bytes.max(CHUNK_SIZE * 2);
        // Reserve half of the cache budget for backward history and recently
        // visited jump regions so short rewinds and glance-and-return seeks hit RAM.
        let prefetch_ahead = (max_bytes / 2).max(CHUNK_SIZE);
        Self {
            chunks: HashMap::new(),
            cached_bytes: 0,
            max_bytes,
            prefetch_ahead,
            tick: 0,
        }
    }

    fn has_byte(&self, offset: u64) -> bool {
        let idx = offset / CHUNK_SIZE as u64;
        let in_chunk = (offset % CHUNK_SIZE as u64) as usize;
        self.chunks
            .get(&idx)
            .is_some_and(|chunk| in_chunk < chunk.data.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> usize {
        let idx = offset / CHUNK_SIZE as u64;
        let in_chunk = (offset % CHUNK_SIZE as u64) as usize;
        let Some(chunk) = self.chunks.get_mut(&idx) else {
            return 0;
        };
        if in_chunk >= chunk.data.len() {
            return 0;
        }
        let to_read = buf.len().min(chunk.data.len() - in_chunk);
        buf[..to_read].copy_from_slice(&chunk.data[in_chunk..in_chunk + to_read]);
        self.tick = self.tick.wrapping_add(1);
        chunk.last_used = self.tick;
        to_read
    }

    fn first_missing_from(&self, offset: u64, end_limit: Option<u64>) -> u64 {
        let mut idx = offset / CHUNK_SIZE as u64;
        let in_chunk = (offset % CHUNK_SIZE as u64) as usize;
        if let Some(chunk) = self.chunks.get(&idx) {
            if in_chunk >= chunk.data.len() {
                return idx * CHUNK_SIZE as u64 + chunk.data.len() as u64;
            }
            if chunk.data.len() < CHUNK_SIZE {
                let end = idx * CHUNK_SIZE as u64 + chunk.data.len() as u64;
                return end_limit.map_or(end, |limit| end.min(limit));
            }
            idx += 1;
        } else {
            return idx * CHUNK_SIZE as u64;
        }

        loop {
            let chunk_start = idx * CHUNK_SIZE as u64;
            if let Some(limit) = end_limit
                && chunk_start >= limit
            {
                return limit;
            }
            let Some(chunk) = self.chunks.get(&idx) else {
                return chunk_start;
            };
            if chunk.data.len() < CHUNK_SIZE {
                let end = chunk_start + chunk.data.len() as u64;
                return end_limit.map_or(end, |limit| end.min(limit));
            }
            idx += 1;
        }
    }

    fn contiguous_cached_ahead(&self, offset: u64, end_limit: Option<u64>) -> usize {
        if !self.has_byte(offset) {
            return 0;
        }
        let end = self.first_missing_from(offset, end_limit);
        end.saturating_sub(offset) as usize
    }

    fn insert(&mut self, mut offset: u64, mut bytes: &[u8], read_pos: u64) {
        while !bytes.is_empty() {
            let idx = offset / CHUNK_SIZE as u64;
            let in_chunk = (offset % CHUNK_SIZE as u64) as usize;
            let take = bytes.len().min(CHUNK_SIZE - in_chunk);
            self.tick = self.tick.wrapping_add(1);
            let tick = self.tick;

            let added = {
                let chunk = self.chunks.entry(idx).or_insert_with(|| CachedChunk {
                    data: Vec::with_capacity(CHUNK_SIZE.min(bytes.len().max(64 * 1024))),
                    last_used: tick,
                });
                chunk.last_used = tick;
                if chunk.data.len() == in_chunk {
                    chunk.data.extend_from_slice(&bytes[..take]);
                    take
                } else if chunk.data.len() > in_chunk {
                    let overlap = chunk.data.len() - in_chunk;
                    if overlap < take {
                        chunk.data.extend_from_slice(&bytes[overlap..take]);
                        take - overlap
                    } else {
                        0
                    }
                } else {
                    0
                }
            };

            self.cached_bytes += added;
            offset += take as u64;
            bytes = &bytes[take..];

            if self.cached_bytes > self.max_bytes {
                self.evict(idx, read_pos);
            }
        }
    }

    fn evict(&mut self, writing_idx: u64, read_pos: u64) {
        let keep_start = read_pos / CHUNK_SIZE as u64;
        let keep_end = read_pos.saturating_add(self.prefetch_ahead as u64) / CHUNK_SIZE as u64;
        while self.cached_bytes > self.max_bytes {
            let victim = self
                .chunks
                .iter()
                .filter(|&(&idx, _)| idx != writing_idx && !(idx >= keep_start && idx <= keep_end))
                .min_by_key(|(_, chunk)| chunk.last_used)
                .map(|(&idx, _)| idx)
                .or_else(|| {
                    self.chunks
                        .iter()
                        .filter(|&(&idx, _)| idx != writing_idx && idx != keep_start)
                        .min_by_key(|(_, chunk)| chunk.last_used)
                        .map(|(&idx, _)| idx)
                });
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.chunks.remove(&victim) {
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.data.len());
            }
        }
    }
}

struct SharedBuffer {
    cache: BlockCache,
    read_pos: u64,
    fetch_offset: u64,
    fetcher_active: bool,
    eof_offset: Option<u64>,
    error: Option<String>,
    total_len: Option<u64>,
    seekable: bool,
    closed: bool,
    generation: u64,
}

impl SharedBuffer {
    fn end_limit(&self) -> Option<u64> {
        self.eof_offset.or(self.total_len)
    }

    fn is_eof_at(&self, pos: u64) -> bool {
        self.eof_offset.is_some_and(|eof| pos >= eof)
            || self.total_len.is_some_and(|total| pos >= total)
    }

    fn ensure_fetcher(&mut self, from_pos: u64) -> Option<(u64, u64)> {
        let limit = self.end_limit();
        let next_missing = self.cache.first_missing_from(from_pos, limit);
        if limit.is_some_and(|end| next_missing >= end) {
            return None;
        }
        if self.fetcher_active && self.fetch_offset == next_missing {
            return None;
        }
        self.error = None;
        self.fetch_offset = next_missing;
        self.fetcher_active = true;
        self.generation = self.generation.wrapping_add(1);
        Some((next_missing, self.generation))
    }
}

struct HttpControl {
    state: Mutex<SharedBuffer>,
    readable: Condvar,
    writable: Condvar,
    aborted: AtomicBool,
}

pub(super) struct HttpStream {
    url: String,
    pos: u64,
    control: Arc<HttpControl>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HttpStream {
    fn open(url: String, max_buffer_bytes: usize) -> Result<Self, String> {
        let control = Arc::new(HttpControl {
            state: Mutex::new(SharedBuffer {
                cache: BlockCache::new(max_buffer_bytes),
                read_pos: 0,
                fetch_offset: 0,
                fetcher_active: true,
                eof_offset: None,
                error: None,
                total_len: None,
                seekable: false,
                closed: false,
                generation: 1,
            }),
            readable: Condvar::new(),
            writable: Condvar::new(),
            aborted: AtomicBool::new(false),
        });

        let mut stream = Self {
            url,
            pos: 0,
            control,
            task: None,
        };
        stream.spawn_reader(0, 1);

        // Wait briefly for response headers / first chunk so content-length is known
        // before FFmpeg probes the container.
        let mut guard = stream
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !guard.cache.has_byte(0)
            && !guard.is_eof_at(0)
            && guard.error.is_none()
            && !guard.closed
            && !stream.control.aborted.load(Ordering::Relaxed)
        {
            guard = stream
                .control
                .readable
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if let Some(error) = guard.error.clone() {
            return Err(error);
        }
        drop(guard);
        Ok(stream)
    }

    fn spawn_reader(&mut self, offset: u64, generation: u64) {
        if let Some(old) = self.task.take() {
            old.abort();
        }
        let (runtime, client) = shared_http();
        let client = client.clone();
        let url = self.url.clone();
        let control = Arc::clone(&self.control);

        self.task = Some(runtime.spawn(async move {
            run_http_fetch(client, url, offset, generation, control).await;
        }));
    }

    fn pos(&self) -> u64 {
        self.pos
    }

    fn total_len(&self) -> Option<u64> {
        self.control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .total_len
    }

    fn buffer_progress(&self) -> BufferProgress {
        let state = self
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let limit = state.end_limit();
        let queued_bytes = state.cache.contiguous_cached_ahead(self.pos, limit);
        let eof = limit.is_some_and(|end| self.pos.saturating_add(queued_bytes as u64) >= end);
        BufferProgress {
            read_pos: self.pos,
            queued_bytes,
            total_len: state.total_len,
            eof,
        }
    }

    fn abort(&self) {
        self.control.aborted.store(true, Ordering::Relaxed);
        let mut state = self
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        state.fetcher_active = false;
        self.control.readable.notify_all();
        self.control.writable.notify_all();
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut respawn = None;
            {
                let mut state = self
                    .control
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let read = state.cache.read_at(self.pos, buf);
                if read > 0 {
                    self.pos += read as u64;
                    state.read_pos = self.pos;
                    self.control.writable.notify_one();
                    return Ok(read);
                }
                if self.control.aborted.load(Ordering::Relaxed) || state.closed {
                    return Err("stream aborted".into());
                }
                if state.is_eof_at(self.pos) {
                    return Ok(0);
                }
                if let Some(error) = state.error.clone() {
                    return Err(error);
                }
                if !state.fetcher_active {
                    respawn = state.ensure_fetcher(self.pos);
                }
                if respawn.is_none() {
                    let _guard = self
                        .control
                        .readable
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            if let Some((offset, generation)) = respawn {
                self.spawn_reader(offset, generation);
            }
        }
    }

    fn seek_to(&mut self, target: u64) -> Result<(), String> {
        if target == self.pos {
            return Ok(());
        }
        let respawn = {
            let mut state = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if !state.seekable && target > 0 && !state.cache.has_byte(target) {
                return Err("stream is not seekable".into());
            }
            if let Some(total) = state.total_len
                && target >= total
            {
                self.pos = total;
                state.read_pos = total;
                return Ok(());
            }

            self.pos = target;
            state.read_pos = target;
            let respawn = state.ensure_fetcher(target);
            self.control.writable.notify_all();
            respawn
        };

        if let Some((offset, generation)) = respawn {
            self.spawn_reader(offset, generation);
        }
        Ok(())
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        self.abort();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn run_http_fetch(
    client: reqwest::Client,
    url: String,
    initial_offset: u64,
    generation: u64,
    control: Arc<HttpControl>,
) {
    let mut offset = initial_offset;
    let mut attempts = 0u32;

    loop {
        if control.aborted.load(Ordering::Relaxed) {
            return;
        }

        // Skip over already-cached chunks and park cleanly if prefetch budget ahead
        // of read_pos is already satisfied before issuing a Range request.
        loop {
            let (full, stale, skip_to, finished) = {
                let mut state = control
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.generation != generation || state.closed {
                    (false, true, offset, false)
                } else {
                    let limit = state.end_limit();
                    let next_missing = state.cache.first_missing_from(offset, limit);
                    if next_missing != offset {
                        state.fetch_offset = next_missing;
                    }
                    if limit.is_some_and(|end| next_missing >= end) {
                        state.fetcher_active = false;
                        control.readable.notify_all();
                        (false, false, next_missing, true)
                    } else {
                        let ahead = next_missing.saturating_sub(state.read_pos);
                        let full = next_missing >= state.read_pos
                            && ahead >= state.cache.prefetch_ahead as u64;
                        (full, false, next_missing, false)
                    }
                }
            };
            offset = skip_to;
            if stale || finished || control.aborted.load(Ordering::Relaxed) {
                return;
            }
            if !full {
                break;
            }
            let ctrl = Arc::clone(&control);
            let _ = tokio::task::spawn_blocking(move || {
                let state = ctrl
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.generation == generation && !state.closed {
                    let ahead = state.fetch_offset.saturating_sub(state.read_pos);
                    if state.fetch_offset >= state.read_pos
                        && ahead >= state.cache.prefetch_ahead as u64
                    {
                        let _ = ctrl.writable.wait_timeout(state, Duration::from_millis(200));
                    }
                }
            })
            .await;
        }

        let mut req = client.get(&url);
        if offset > 0 {
            req = req.header(RANGE, format!("bytes={offset}-"));
        }

        let response = match req.send().await {
            Ok(resp) => resp,
            Err(error) => {
                attempts += 1;
                if attempts <= 2 && !control.aborted.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                fail_stream(&control, generation, format!("HTTP error: {error}"));
                return;
            }
        };

        let status = response.status();
        if !status.is_success() {
            fail_stream(&control, generation, format!("HTTP status {status}"));
            return;
        }
        if offset > 0 && status != reqwest::StatusCode::PARTIAL_CONTENT {
            fail_stream(
                &control,
                generation,
                format!("HTTP server ignored Range request (status {status})"),
            );
            return;
        }

        let accepts_ranges = response
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
        let total_len = parse_total_length(response.headers())
            .or_else(|| (offset == 0).then(|| response.content_length()).flatten());
        let seekable = status == reqwest::StatusCode::PARTIAL_CONTENT
            || accepts_ranges
            || total_len.is_some();

        {
            let mut state = control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation || state.closed {
                return;
            }
            if state.total_len.is_none() {
                state.total_len = total_len;
            }
            state.seekable = state.seekable || seekable;
        }

        let mut resp = response;
        let mut bridged_cached = false;
        let error = loop {
            if control.aborted.load(Ordering::Relaxed) {
                return;
            }
            loop {
                let (full, stale) = {
                    let state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let ahead = offset.saturating_sub(state.read_pos);
                    (
                        offset >= state.read_pos && ahead >= state.cache.prefetch_ahead as u64,
                        state.generation != generation || state.closed,
                    )
                };
                if stale || control.aborted.load(Ordering::Relaxed) {
                    return;
                }
                if !full {
                    break;
                }
                let ctrl = Arc::clone(&control);
                let _ = tokio::task::spawn_blocking(move || {
                    let state = ctrl
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let ahead = offset.saturating_sub(state.read_pos);
                    if offset >= state.read_pos
                        && ahead >= state.cache.prefetch_ahead as u64
                        && state.generation == generation
                        && !state.closed
                    {
                        let _ = ctrl.writable.wait_timeout(state, Duration::from_millis(200));
                    }
                })
                .await;
            }

            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    attempts = 0;
                    let write_offset = offset;
                    offset += chunk.len() as u64;
                    let mut state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.generation != generation || state.closed {
                        return;
                    }
                    let read_pos = state.read_pos;
                    state.cache.insert(write_offset, &chunk, read_pos);
                    let limit = state.end_limit();
                    let next_missing = state.cache.first_missing_from(offset, limit);
                    state.fetch_offset = next_missing;
                    control.readable.notify_all();
                    if next_missing > offset {
                        offset = next_missing;
                        bridged_cached = true;
                        break String::new();
                    }
                }
                Ok(None) => {
                    let mut state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.generation != generation || state.closed {
                        return;
                    }
                    state.eof_offset = Some(offset);
                    if state.total_len.is_none() {
                        state.total_len = Some(offset);
                    }
                    state.fetcher_active = false;
                    control.readable.notify_all();
                    return;
                }
                Err(error) => {
                    break error.to_string();
                }
            }
        };

        if bridged_cached {
            continue;
        }

        attempts += 1;
        let can_resume = seekable && attempts <= 2 && !control.aborted.load(Ordering::Relaxed);
        if can_resume {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        }
        fail_stream(&control, generation, format!("HTTP read error: {error}"));
        return;
    }
}

fn fail_stream(control: &HttpControl, generation: u64, message: String) {
    let mut state = control
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.generation == generation && !state.closed {
        state.error = Some(message);
        state.fetcher_active = false;
        control.readable.notify_all();
    }
}

fn parse_total_length(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let total = value.rsplit('/').next()?;
    if total == "*" {
        return None;
    }
    total.parse().ok()
}

#[cfg(test)]
mod tests {
    use reqwest::header::{CONTENT_RANGE, HeaderMap, HeaderValue};

    use super::{BlockCache, CHUNK_SIZE, is_hls_url, parse_total_length};

    #[test]
    fn parses_content_range_total_length() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1023/4096"));
        assert_eq!(parse_total_length(&headers), Some(4096));

        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1023/*"));
        assert_eq!(parse_total_length(&headers), None);
    }

    #[test]
    fn detects_hls_playlists_with_or_without_query() {
        assert!(is_hls_url("https://live.bilivideo.com/stream.m3u8?token=abc"));
        assert!(is_hls_url("https://live.bilivideo.com/stream.M3U8"));
        assert!(!is_hls_url("https://upos.bilivideo.com/video.m4s?token=abc"));
    }

    #[test]
    fn block_cache_serves_backward_seeks_and_glance_and_return_from_ram() {
        // 8 chunks total (2 MiB): 4 chunks forward prefetch + 4 chunks backward/LRU history.
        let mut cache = BlockCache::new(CHUNK_SIZE * 8);
        let fill = |tag: u8| vec![tag; CHUNK_SIZE];

        // Simulate playing chunks 10..18 (8 chunks).
        for chunk in 10u64..18 {
            let offset = chunk * CHUNK_SIZE as u64;
            cache.insert(offset, &fill(chunk as u8), 14 * CHUNK_SIZE as u64);
        }
        // Mark chunks 14 and 15 as just read around current playback position.
        let mut buf = [0u8; 64];
        assert_eq!(cache.read_at(14 * CHUNK_SIZE as u64 + 128, &mut buf), 64);
        assert!(buf.iter().all(|&b| b == 14));
        assert_eq!(cache.read_at(15 * CHUNK_SIZE as u64, &mut buf), 64);
        assert!(buf.iter().all(|&b| b == 15));

        // Short backward seek to chunk 12 hits RAM without losing forward coverage through chunk 18.
        assert_eq!(cache.read_at(12 * CHUNK_SIZE as u64, &mut buf), 64);
        assert!(buf.iter().all(|&b| b == 12));
        assert_eq!(
            cache.contiguous_cached_ahead(12 * CHUNK_SIZE as u64, None),
            6 * CHUNK_SIZE
        );

        // Glance far back to chunks 0..3 (3 chunks < 4-chunk prefetch budget), then return to chunk 14.
        for chunk in 0u64..3 {
            let offset = chunk * CHUNK_SIZE as u64;
            cache.insert(offset, &fill(chunk as u8), 0);
        }
        assert!(cache.cached_bytes <= CHUNK_SIZE * 8);

        // Chunks 14 and 15 (where we jumped from) must survive LRU eviction for instant return.
        assert!(cache.has_byte(14 * CHUNK_SIZE as u64));
        assert!(cache.has_byte(15 * CHUNK_SIZE as u64));
        assert_eq!(cache.read_at(14 * CHUNK_SIZE as u64, &mut buf), 64);
        assert!(buf.iter().all(|&b| b == 14));
        assert_eq!(
            cache.first_missing_from(14 * CHUNK_SIZE as u64, None),
            18 * CHUNK_SIZE as u64
        );
    }

    #[test]
    fn block_cache_aligns_misses_and_bridges_into_cached_chunks() {
        let mut cache = BlockCache::new(CHUNK_SIZE * 8);
        let chunk_u64 = CHUNK_SIZE as u64;

        // Unaligned miss aligns down to chunk boundary.
        assert_eq!(cache.first_missing_from(chunk_u64 + 1234, None), chunk_u64);

        // Populate chunk 2 completely and first half of chunk 1.
        cache.insert(2 * chunk_u64, &vec![2u8; CHUNK_SIZE], chunk_u64);
        cache.insert(chunk_u64, &vec![1u8; CHUNK_SIZE / 2], chunk_u64);
        assert_eq!(
            cache.first_missing_from(chunk_u64, None),
            chunk_u64 + (CHUNK_SIZE / 2) as u64
        );

        // Filling the second half of chunk 1 bridges straight across already-cached chunk 2.
        cache.insert(
            chunk_u64 + (CHUNK_SIZE / 2) as u64,
            &vec![1u8; CHUNK_SIZE / 2],
            chunk_u64,
        );
        assert_eq!(cache.first_missing_from(chunk_u64, None), 3 * chunk_u64);
    }

    #[test]
    fn http_stream_reuses_cached_ranges_across_backward_and_return_seeks() {
        use std::{
            io::{Read as _, Write as _},
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            thread,
        };

        use super::HttpStream;

        // 6 chunks (1.5 MiB) of deterministic byte pattern (each chunk filled with its index).
        let total = CHUNK_SIZE * 6;
        let mut payload = vec![0u8; total];
        for chunk in 0..6 {
            payload[chunk * CHUNK_SIZE..(chunk + 1) * CHUNK_SIZE].fill((chunk + 1) as u8);
        }
        let payload = Arc::new(payload);
        let requests = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server_payload = Arc::clone(&payload);
        let server_requests = Arc::clone(&requests);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut conn) = incoming else {
                    break;
                };
                let payload = Arc::clone(&server_payload);
                let requests = Arc::clone(&server_requests);
                thread::spawn(move || {
                    let mut req_buf = [0u8; 2048];
                    let n = conn.read(&mut req_buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    requests.fetch_add(1, Ordering::Relaxed);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let start: usize = req
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("range").then(|| {
                                v.trim()
                                    .strip_prefix("bytes=")?
                                    .split('-')
                                    .next()?
                                    .parse()
                                    .ok()
                            })?
                        })
                        .unwrap_or(0);
                    let body = &payload[start.min(payload.len())..];
                    let header = if start > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len() - 1,
                            payload.len(),
                            body.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        )
                    };
                    let _ = conn.write_all(header.as_bytes());
                    let _ = conn.write_all(body);
                });
            }
        });

        let url = format!("http://{addr}/video.m4s");
        // Cache holds all 6 chunks (8 chunks capacity, 4 chunks forward prefetch).
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 8).expect("open stream");

        // Read through chunks 0..3.
        let mut buf = vec![0u8; 4096];
        let mut read_total = 0usize;
        while read_total < CHUNK_SIZE * 3 {
            let n = stream.read(&mut buf).expect("read");
            assert!(n > 0);
            read_total += n;
        }
        let reqs_after_initial = requests.load(Ordering::Relaxed);
        assert_eq!(reqs_after_initial, 1);

        // Seek backward to chunk 1, read, then seek forward to chunk 3 — zero new HTTP requests.
        stream.seek_to(CHUNK_SIZE as u64 + 512).expect("seek back");
        let n = stream.read(&mut buf).expect("read after seek back");
        assert!(n > 0);
        assert!(buf[..n].iter().all(|&b| b == 2));

        stream
            .seek_to((CHUNK_SIZE * 3) as u64 + 128)
            .expect("seek forward");
        let n = stream.read(&mut buf).expect("read after return");
        assert!(n > 0);
        assert!(buf[..n].iter().all(|&b| b == 4));
        assert_eq!(
            requests.load(Ordering::Relaxed),
            reqs_after_initial,
            "backward and return seeks inside cached chunks must not issue new HTTP requests"
        );
    }
}

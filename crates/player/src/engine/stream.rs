use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, OnceLock, atomic::Ordering},
    time::{Duration, Instant},
};

use reqwest::{
    StatusCode,
    header::{ACCEPT_RANGES, CONTENT_RANGE, HeaderMap, HeaderValue, ORIGIN, RANGE, REFERER},
};
use tokio::sync::Notify;

use crate::playback::{HttpDownload, IoInterrupt, TabMode, lock};

pub(super) const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(super) const REFERER_URL: &str = "https://www.bilibili.com/";
const ORIGIN_URL: &str = "https://www.bilibili.com";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(40);
const MAX_RETRIES: u32 = 2;
const CHUNK_SIZE: usize = 256 * 1024;
const MIB: usize = 1024 * 1024;
pub(super) const VIDEO_CACHE_BYTES: usize = 40 * MIB;
const AUDIO_CACHE_BYTES: usize = 8 * MIB;
const PREFETCH_SECONDS: f64 = 8.;
const REWIND_SECONDS: f64 = 12.;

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

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn is_hls_url(url: &str) -> bool {
    url.split(['?', '#'])
        .next()
        .and_then(|base| base.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("m3u8"))
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BufferProgress {
    pub(super) read_pos: u64,
    pub(super) queued_bytes: usize,
    pub(super) total_len: Option<u64>,
    pub(super) eof: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum StreamKind {
    Video,
    Audio,
    Preview,
}

impl StreamKind {
    fn prefetch_limits(self) -> (usize, usize) {
        match self {
            Self::Video => (2 * MIB, 12 * MIB),
            Self::Audio => (MIB / 2, 3 * MIB / 2),
            Self::Preview => (MIB, MIB),
        }
    }

    fn cache_window(self, length: Option<u64>, duration: f64, rewind: bool) -> CacheWindow {
        let (min, max) = self.prefetch_limits();
        let Some(bytes) = length.filter(|&len| len > 0) else {
            return CacheWindow::symmetric(2 * max);
        };
        if !duration.is_finite() || duration <= 0. {
            return CacheWindow::symmetric(2 * max);
        }
        let rate = bytes as f64 / duration;
        let ahead = ((rate * PREFETCH_SECONDS).ceil() as usize)
            .clamp(min, max)
            .next_multiple_of(CHUNK_SIZE);
        let budget = match self {
            Self::Video if rewind => VIDEO_CACHE_BYTES,
            Self::Audio if rewind => AUDIO_CACHE_BYTES,
            _ => return CacheWindow::symmetric(2 * ahead),
        };
        // The read cursor can split a block between history and prefetch.
        let history = ((rate * REWIND_SECONDS).ceil() as usize)
            .saturating_add(CHUNK_SIZE)
            .clamp(min, budget - ahead)
            .next_multiple_of(CHUNK_SIZE);
        CacheWindow { ahead, history }
    }
}

#[derive(Debug, PartialEq)]
struct CacheWindow {
    ahead: usize,
    history: usize,
}

impl CacheWindow {
    fn symmetric(bytes: usize) -> Self {
        let blocks = (bytes / CHUNK_SIZE).max(2);
        let ahead = blocks / 2 * CHUNK_SIZE;
        Self {
            ahead,
            history: blocks * CHUNK_SIZE - ahead,
        }
    }

    fn capped(self, bytes: usize) -> Self {
        let capacity = (bytes / CHUNK_SIZE).max(2) * CHUNK_SIZE;
        // An unaligned read cursor needs one more block than the prefetch distance.
        let ahead = self.ahead.min(capacity - CHUNK_SIZE);
        Self {
            ahead,
            history: self.history.min(capacity - ahead),
        }
    }

    fn blocks(&self) -> usize {
        (self.ahead + self.history) / CHUNK_SIZE
    }
}

pub(super) enum StreamSource {
    Url(String),
    Http(Box<HttpStream>),
}

impl StreamSource {
    pub(super) fn download_counter(&self) -> Option<Arc<HttpDownload>> {
        match self {
            Self::Url(_) => None,
            Self::Http(stream) => Some(Arc::clone(&stream.control.download)),
        }
    }

    pub(super) fn start(url: &str, kind: StreamKind, interrupt: &Arc<IoInterrupt>) -> Self {
        if !is_http_url(url) || is_hls_url(url) {
            return Self::Url(url.to_owned());
        }
        let (min_ahead, _) = kind.prefetch_limits();
        Self::Http(Box::new(HttpStream::start(
            url.to_owned(),
            kind,
            2 * min_ahead,
            Arc::clone(interrupt),
        )))
    }
}

struct CachedChunk {
    data: Vec<u8>,
    last_used: u64,
}

struct BlockCache {
    chunks: HashMap<u64, CachedChunk>,
    window: CacheWindow,
    tick: u64,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            chunks: HashMap::new(),
            window: CacheWindow::symmetric(max_bytes),
            tick: 0,
        }
    }

    fn resize(&mut self, window: CacheWindow, read_pos: u64) {
        self.window = window;
        let blocks = self.window.blocks();
        if self.chunks.len() > blocks {
            let current = read_pos / CHUNK_SIZE as u64;
            let end = self
                .first_missing_from(read_pos, None)
                .div_ceil(CHUNK_SIZE as u64)
                .min(current + blocks as u64);
            let keep = end.saturating_sub(blocks as u64)..end;
            self.chunks.retain(|idx, _| keep.contains(idx));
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
            if in_chunk == 0 && !self.chunks.contains_key(&idx) {
                let mut data = self.take_buffer(read_pos);
                data.clear();
                self.chunks.insert(
                    idx,
                    CachedChunk {
                        data,
                        last_used: self.tick,
                    },
                );
            }
            if let Some(chunk) = self.chunks.get_mut(&idx) {
                chunk.last_used = self.tick;
                if let Some(overlap) = chunk.data.len().checked_sub(in_chunk)
                    && overlap < take
                {
                    chunk.data.extend_from_slice(&bytes[overlap..take]);
                }
            }
            offset += take as u64;
            bytes = &bytes[take..];
        }
    }

    fn take_buffer(&mut self, read_pos: u64) -> Vec<u8> {
        if self.chunks.len() < self.window.blocks() {
            return Vec::with_capacity(CHUNK_SIZE);
        }
        let keep_start = read_pos / CHUNK_SIZE as u64;
        let keep_end = read_pos.saturating_add(self.window.ahead as u64 - 1) / CHUNK_SIZE as u64;
        let victim = self
            .chunks
            .iter()
            .min_by_key(|&(&idx, chunk)| {
                (
                    idx == keep_start,
                    (keep_start..=keep_end).contains(&idx),
                    chunk.last_used,
                )
            })
            .map(|(&idx, _)| idx);
        victim
            .and_then(|idx| self.chunks.remove(&idx))
            .map_or_else(|| Vec::with_capacity(CHUNK_SIZE), |chunk| chunk.data)
    }
}

struct SharedBuffer {
    cache: BlockCache,
    read_pos: u64,
    fetch_offset: u64,
    fetcher_active: bool,
    error: Option<String>,
    total_len: Option<u64>,
    seekable: bool,
    closed: bool,
    generation: u64,
}

impl SharedBuffer {
    fn set_total_len(&mut self, total: u64) -> Result<(), FetchError> {
        if self.total_len.is_some_and(|known| known != total) {
            return Err(FetchError::Invalid("HTTP file length changed".into()));
        }
        self.total_len = Some(total);
        Ok(())
    }

    fn is_eof_at(&self, pos: u64) -> bool {
        self.total_len.is_some_and(|total| pos >= total)
    }

    fn prefetch_space(&self) -> usize {
        self.read_pos
            .saturating_add(self.cache.window.ahead as u64)
            .saturating_sub(self.fetch_offset) as usize
    }

    fn ensure_fetcher(&mut self, from_pos: u64) -> Option<u64> {
        let next_missing = self.cache.first_missing_from(from_pos, self.total_len);
        if self.is_eof_at(next_missing) {
            return None;
        }
        if self.fetcher_active && self.fetch_offset == next_missing {
            return None;
        }
        self.error = None;
        self.fetch_offset = next_missing;
        self.fetcher_active = true;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }
}

struct HttpControl {
    kind: StreamKind,
    download: Arc<HttpDownload>,
    state: Mutex<SharedBuffer>,
    readable: Condvar,
    writable: Notify,
}

impl HttpControl {
    async fn next_offset(&self, generation: u64) -> Option<u64> {
        loop {
            {
                let mut state = lock(&self.state);
                if state.generation != generation || state.closed {
                    return None;
                }
                if state.is_eof_at(state.fetch_offset) {
                    state.fetcher_active = false;
                    self.readable.notify_all();
                    return None;
                }
                if state.prefetch_space() > 0 {
                    return Some(state.fetch_offset);
                }
            }
            self.writable.notified().await;
        }
    }
}

pub(super) struct HttpStream {
    url: String,
    pos: u64,
    control: Arc<HttpControl>,
    interrupt: Arc<IoInterrupt>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HttpStream {
    #[cfg(test)]
    fn open(url: String, max_buffer_bytes: usize) -> Result<Self, String> {
        let stream = Self::start(url, StreamKind::Video, max_buffer_bytes, Arc::default());
        stream.wait_for_data()?;
        Ok(stream)
    }

    fn start(
        url: String,
        kind: StreamKind,
        max_buffer_bytes: usize,
        interrupt: Arc<IoInterrupt>,
    ) -> Self {
        let control = Arc::new(HttpControl {
            kind,
            download: Arc::default(),
            state: Mutex::new(SharedBuffer {
                cache: BlockCache::new(max_buffer_bytes),
                read_pos: 0,
                fetch_offset: 0,
                fetcher_active: true,
                error: None,
                total_len: None,
                seekable: false,
                closed: false,
                generation: 1,
            }),
            readable: Condvar::new(),
            writable: Notify::new(),
        });

        let mut stream = Self {
            url,
            pos: 0,
            control,
            interrupt,
            task: None,
        };
        stream.spawn_reader(1);
        stream
    }

    pub(super) fn wait_for_data(&self) -> Result<(), String> {
        let mut guard = lock(&self.control.state);
        while !guard.cache.has_byte(0)
            && !guard.is_eof_at(0)
            && guard.error.is_none()
            && !guard.closed
            && !self.interrupt.pending()
        {
            guard = self
                .control
                .readable
                .wait_timeout(guard, INTERRUPT_INTERVAL)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        if guard.closed || self.interrupt.pending() {
            return Err("stream aborted".into());
        }
        if !guard.cache.has_byte(0)
            && let Some(error) = guard.error.clone()
        {
            self.control.download.set_read_failed(true);
            return Err(error);
        }
        Ok(())
    }

    fn spawn_reader(&mut self, generation: u64) {
        if let Some(old) = self.task.take() {
            old.abort();
        }
        let (runtime, client) = shared_http();
        let client = client.clone();
        let url = self.url.clone();
        let control = Arc::clone(&self.control);

        self.task = Some(runtime.spawn(async move {
            run_http_fetch(client, url, generation, control).await;
        }));
    }

    fn pos(&self) -> u64 {
        self.pos
    }

    fn total_len(&self) -> Option<u64> {
        lock(&self.control.state).total_len
    }

    pub(super) fn seekable(&self) -> bool {
        lock(&self.control.state).seekable
    }

    pub(super) fn configure_cache(&mut self, duration: f64, mode: TabMode) {
        let mut state = lock(&self.control.state);
        if state.closed {
            return;
        }
        let kind = self.control.kind;
        let mut window =
            kind.cache_window(state.total_len, duration, state.seekable && mode.renders());
        if state.seekable && matches!(kind, StreamKind::Video) {
            window = window.capped(mode.video_budget());
        }
        if window == state.cache.window {
            return;
        }
        state.cache.resize(window, self.pos);
        self.control.writable.notify_one();
        if state.seekable
            && self.task.is_some()
            && state.error.is_none()
            && !state.is_eof_at(self.pos)
            && let Some(generation) = state.ensure_fetcher(self.pos)
        {
            drop(state);
            self.spawn_reader(generation);
        }
    }

    pub(super) fn buffer_progress(&self) -> BufferProgress {
        let state = lock(&self.control.state);
        let queued_bytes = state
            .cache
            .contiguous_cached_ahead(self.pos, state.total_len);
        let eof = state.is_eof_at(self.pos.saturating_add(queued_bytes as u64));
        BufferProgress {
            read_pos: self.pos,
            queued_bytes,
            total_len: state.total_len,
            eof,
        }
    }

    pub(super) fn suspend(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let mut state = lock(&self.control.state);
        state.generation = state.generation.wrapping_add(1);
        state.fetcher_active = false;
        state.cache.chunks.clear();
    }

    pub(super) fn abort(&self) {
        if let Some(task) = &self.task {
            task.abort();
        }
        let mut state = lock(&self.control.state);
        state.closed = true;
        state.fetcher_active = false;
        self.control.readable.notify_all();
        self.control.writable.notify_one();
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut state = lock(&self.control.state);
            if state.closed || self.interrupt.pending() {
                return Err("stream aborted".into());
            }
            let read = state.cache.read_at(self.pos, buf);
            if read > 0 {
                self.control.download.set_read_failed(false);
                self.pos += read as u64;
                state.read_pos = self.pos;
                self.control.writable.notify_one();
                return Ok(read);
            }
            if state.is_eof_at(self.pos) {
                return Ok(0);
            }
            if let Some(error) = state.error.clone() {
                self.control.download.set_read_failed(true);
                return Err(error);
            }
            if let Some(generation) = state.ensure_fetcher(self.pos) {
                drop(state);
                self.spawn_reader(generation);
            } else {
                let _guard = self
                    .control
                    .readable
                    .wait_timeout(state, INTERRUPT_INTERVAL)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }

    pub(super) fn read_sample(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let mut filled = 0;
        while filled < buf.len() {
            let read = self.read(&mut buf[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        Ok(filled)
    }

    pub(super) fn seek(&mut self, offset: i64, whence: i32) -> Result<i64, String> {
        const AVSEEK_SIZE: i32 = 0x10000;
        const SEEK_SET: i32 = 0;
        const SEEK_CUR: i32 = 1;
        const SEEK_END: i32 = 2;

        if whence & AVSEEK_SIZE != 0 {
            return Ok(self.total_len().map_or(-1, |len| len as i64));
        }
        let target = match whence & !0x20000 {
            SEEK_SET => offset.max(0) as u64,
            SEEK_CUR => self.pos().saturating_add_signed(offset),
            SEEK_END => {
                let Some(total) = self.total_len() else {
                    return Err("cannot seek from end on unknown-length stream".into());
                };
                total.saturating_add_signed(offset)
            }
            _ => return Err(format!("unsupported seek whence {whence}")),
        };
        self.seek_to(target)?;
        Ok(target as i64)
    }

    fn seek_to(&mut self, target: u64) -> Result<(), String> {
        if target == self.pos {
            return Ok(());
        }
        if self.interrupt.pending() {
            return Err("stream aborted".into());
        }
        let respawn = {
            let mut state = lock(&self.control.state);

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
            self.control.writable.notify_one();
            respawn
        };

        if let Some(generation) = respawn {
            self.spawn_reader(generation);
        }
        Ok(())
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        self.abort();
    }
}

enum FetchError {
    Transient(String),
    Invalid(String),
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        Self::Transient(error.without_url().to_string())
    }
}

async fn run_http_fetch(
    client: reqwest::Client,
    url: String,
    generation: u64,
    control: Arc<HttpControl>,
) {
    let mut retries = 0;
    while let Some(start) = control.next_offset(generation).await {
        let Err(error) = fetch_range(&client, &url, start, generation, &control).await else {
            retries = 0;
            continue;
        };
        {
            let mut state = lock(&control.state);
            if state.generation != generation || state.closed {
                return;
            }
            let offset = state.fetch_offset;
            // A long-lived connection may break repeatedly over a whole video. A
            // few bytes from a broken response must not replenish the retry budget.
            if offset.saturating_sub(start) >= CHUNK_SIZE as u64 {
                retries = 0;
            }
            let retry = matches!(error, FetchError::Transient(_))
                && retries < MAX_RETRIES
                && (offset == 0 || state.seekable);
            let (FetchError::Transient(message) | FetchError::Invalid(message)) = error;
            rigili_monitor::monitor!(
                "player",
                "HTTP {:?} offset={offset} retry={retry}: {message}",
                control.kind
            );
            if !retry {
                state.error = Some(message);
                state.fetcher_active = false;
                control.readable.notify_all();
                return;
            }
        }
        retries += 1;
        tokio::time::sleep(Duration::from_millis(250) * retries).await;
    }
}

async fn fetch_range(
    client: &reqwest::Client,
    url: &str,
    mut offset: u64,
    generation: u64,
    control: &HttpControl,
) -> Result<(), FetchError> {
    let mut started = rigili_monitor::enabled().then(Instant::now);
    let mut req = client.get(url);
    if offset > 0 {
        req = req.header(RANGE, format!("bytes={offset}-"));
    }
    let mut response = req.send().await?;
    let status = response.status();
    let headers = response.headers();
    let length = response.content_length();

    let end = {
        let mut state = lock(&control.state);
        if state.generation != generation || state.closed {
            return Ok(());
        }
        match status {
            StatusCode::OK if offset == 0 => {
                // Some CDN nodes include a redundant full-file Content-Range on 200 OK.
                if headers.contains_key(CONTENT_RANGE)
                    && !parse_content_range(headers).is_some_and(|range| {
                        range.start == 0 && range.total == Some(range.end) && range.total == length
                    })
                {
                    return Err(FetchError::Invalid(
                        "Invalid HTTP Content-Range for full response".into(),
                    ));
                }
                if let Some(total) = length {
                    state.set_total_len(total)?;
                }
                state.seekable = headers
                    .get(ACCEPT_RANGES)
                    .map_or(length.is_some(), |value| {
                        value.as_bytes().eq_ignore_ascii_case(b"bytes")
                    });
                state.total_len
            }
            StatusCode::PARTIAL_CONTENT => {
                let range = parse_content_range(headers)
                    .ok_or_else(|| FetchError::Invalid("Invalid HTTP Content-Range".into()))?;
                if range.start != offset || length.is_some_and(|len| len != range.end - offset) {
                    return Err(FetchError::Invalid("Mismatched HTTP byte range".into()));
                }
                if let Some(total) = range.total {
                    state.set_total_len(total)?;
                }
                if state.total_len.is_some_and(|total| range.end > total) {
                    return Err(FetchError::Invalid("HTTP range exceeds file length".into()));
                }
                state.seekable = true;
                Some(range.end)
            }
            StatusCode::RANGE_NOT_SATISFIABLE
                if offset > 0
                    && headers
                        .get(CONTENT_RANGE)
                        .is_some_and(|value| value == format!("bytes */{offset}").as_str()) =>
            {
                state.set_total_len(offset)?;
                return Ok(());
            }
            _ if status.is_server_error()
                || matches!(
                    status,
                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                ) =>
            {
                return Err(FetchError::Transient(format!("HTTP status {status}")));
            }
            _ => {
                return Err(FetchError::Invalid(format!(
                    "Unexpected HTTP status {status} at {offset}"
                )));
            }
        }
    };

    let mut chunk;
    let mut pending: &[u8] = &[];
    while control.next_offset(generation).await == Some(offset) {
        if pending.is_empty() {
            let Some(data) = response.chunk().await? else {
                if end.is_some() {
                    return Err(FetchError::Transient("Incomplete HTTP response".into()));
                }
                let mut state = lock(&control.state);
                if state.generation == generation && !state.closed {
                    state.set_total_len(offset)?;
                }
                break;
            };
            control
                .download
                .bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            offset
                .checked_add(data.len() as u64)
                .filter(|&next| end.is_none_or(|end| next <= end))
                .ok_or_else(|| FetchError::Invalid("HTTP body exceeds byte range".into()))?;
            if !data.is_empty()
                && let Some(started) = started.take()
            {
                rigili_monitor::monitor!(
                    "player",
                    "HTTP {:?} offset={offset} first bytes in {:?}",
                    control.kind,
                    started.elapsed()
                );
            }
            chunk = data;
            pending = &chunk;
        }
        let mut state = lock(&control.state);
        if state.generation != generation || state.closed {
            break;
        }
        // A single HTTP chunk can overflow the prefetch window and evict unread blocks.
        let (part, rest) = pending.split_at(pending.len().min(state.prefetch_space()));
        let read_pos = state.read_pos;
        state.cache.insert(offset, part, read_pos);
        pending = rest;
        offset += part.len() as u64;
        state.fetch_offset = state.cache.first_missing_from(offset, state.total_len);
        control.readable.notify_all();
        // A complete 206 only ends this response, not necessarily the file.
        if end == Some(offset) || state.fetch_offset != offset {
            break;
        }
    }
    Ok(())
}

struct ContentRange {
    start: u64,
    end: u64,
    total: Option<u64>,
}

fn parse_content_range(headers: &HeaderMap) -> Option<ContentRange> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let (unit, range) = value.split_once(' ')?;
    let (bounds, total) = range.split_once('/')?;
    let (start, last) = bounds.split_once('-')?;
    let start = start.parse().ok()?;
    let end = last.parse::<u64>().ok()?.checked_add(1)?;
    let total = if total == "*" {
        None
    } else {
        Some(total.parse().ok()?)
    };
    (unit.eq_ignore_ascii_case("bytes") && start < end && total.is_none_or(|size| end <= size))
        .then_some(ContentRange { start, end, total })
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        sync::{Arc, atomic::Ordering, mpsc},
        time::{Duration, Instant},
    };

    use reqwest::header::{CONTENT_RANGE, HeaderMap, HeaderValue};

    use super::{
        AUDIO_CACHE_BYTES, BlockCache, CHUNK_SIZE, CacheWindow, HttpStream, MIB, StreamKind,
        VIDEO_CACHE_BYTES, is_hls_url, parse_content_range,
    };
    use crate::engine::{AudioSink, EngineState, RenderBackend, WorkerSlots, lock};
    use crate::{AudioState, PlaybackPhase, Player, PlayerStatus, TabMode};

    fn serve_responses(
        responses: Vec<impl AsRef<[u8]> + Send + 'static>,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let (tx, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut conn, _) = listener.accept().expect("accept");
                let range = BufReader::new(&conn)
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("range")
                            .then(|| value.trim().to_owned())
                    })
                    .unwrap_or_default();
                let _ = tx.send(range);
                conn.write_all(response.as_ref()).expect("write response");
            }
        });
        (format!("http://{addr}/video.m4s"), requests)
    }

    fn partial(start: usize, total: usize, body: &str) -> String {
        let end = start + body.len() - 1;
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_stream(stream: &mut HttpStream) -> Result<Vec<u8>, String> {
        let mut data = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Ok(data);
            }
            data.extend_from_slice(&buf[..n]);
        }
    }

    fn wait_for_prefetched_end(stream: &HttpStream, len: usize) -> Result<(), String> {
        let control = &stream.control;
        let (state, _) = control
            .readable
            .wait_timeout_while(lock(&control.state), Duration::from_secs(5), |state| {
                state.fetcher_active
            })
            .map_err(|_| "prefetch lock poisoned")?;
        assert_eq!(state.fetch_offset, len as u64);
        Ok(())
    }

    fn test_video() -> Vec<u8> {
        video_frames(72)
    }

    fn video_frames(count: usize) -> Vec<u8> {
        let frame = format!("FRAME\n{}", "x".repeat(64 * 48 * 3 / 2));
        format!(
            "YUV4MPEG2 W64 H48 F24:1 Ip A1:1 C420jpeg\n{}",
            frame.repeat(count)
        )
        .into_bytes()
    }

    fn test_audio(rate: u32) -> Vec<u8> {
        let data_len = rate * 4;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data_len).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * 4).to_le_bytes());
        wav.extend(4u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(data_len.to_le_bytes());
        for i in 0..rate {
            let sample = (i as i16).to_le_bytes();
            wav.extend(sample);
            wav.extend(sample);
        }
        wav
    }

    fn wait_for_phase(
        player: &Player,
        phase: PlaybackPhase,
        timeout: Duration,
    ) -> Arc<PlayerStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let status = player.status();
            if status.phase == phase {
                return status;
            }
            assert!(
                status.error.is_none() && Instant::now() < deadline,
                "expected {phase:?}, got {status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stalled_server(path: &str, count: usize) -> (String, mpsc::Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let (tx, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for conn in listener.incoming().take(count) {
                let conn = conn.expect("accept");
                conn.set_read_timeout(Some(Duration::from_secs(3)))
                    .expect("read timeout");
                for line in BufReader::new(&conn).lines() {
                    if line.expect("read headers").is_empty() {
                        break;
                    }
                }
                if tx.send(conn).is_err() {
                    break;
                }
            }
        });
        (format!("http://{addr}/{path}"), requests)
    }

    fn stalled_requests(player: &Player, path: &str, count: usize) -> mpsc::Receiver<TcpStream> {
        let (url, requests) = stalled_server(path, count);
        player.load(&url, None, None);
        requests
    }

    #[test]
    fn parallel_audio_fetch_is_cancelled_when_video_open_fails() {
        let (video, video_requests) = stalled_server("video.m4s", 1);
        let (audio, audio_requests) = stalled_server("audio.m4s", 1);
        let player = Player::new();
        player.load(&video, Some(&audio), None);
        let mut video = video_requests
            .recv_timeout(Duration::from_secs(3))
            .expect("video request");
        let mut audio = audio_requests
            .recv_timeout(Duration::from_secs(3))
            .expect("audio request must not wait for the video response");
        video
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("reject video");
        let failed = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(3));
        assert!(failed.error.is_some());
        assert!(failed.network_error);
        assert_eq!(failed.audio_state, AudioState::Absent);
        assert_eq!(failed.video_downloaded, None);
        assert_eq!(failed.audio_downloaded, None);
        assert_eq!(audio.read(&mut [0]).expect("audio connection closed"), 0);
    }

    #[test]
    fn exhausted_audio_timeouts_preserve_pause_and_position_until_the_next_load() {
        let data = test_video();
        let (video, _) = serve_responses(vec![response_until(&data, 0, data.len())]);
        let timeout =
            "HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (audio, attempts) = serve_responses(vec![timeout; 3]);
        let player = Player::new();
        player.switch_video(&video, Some(&audio), 0.5, true);
        let failed = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(5));
        assert_eq!(attempts.try_iter().count(), 3);
        assert_eq!(failed.audio_state, AudioState::Failed);
        assert!(failed.error.is_some() && failed.network_error);
        assert!(failed.paused);
        assert_eq!(failed.time_pos, 0.5);

        player.load("/dev/null", None, None);
        assert!(!player.status().network_error);
        let local = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(3));
        assert!(local.error.is_some() && !local.network_error);
    }

    #[test]
    fn resampling_drains_large_audio_frames_and_preserves_timestamps_through_eof() {
        use crate::engine::{
            AUDIO_SAMPLE_RATE, AUDIO_SCRATCH_FRAMES,
            ffmpeg::{AvSession, DemuxStep, ReceiveStatus},
            stream::StreamSource,
        };

        let audio = test_audio(44_100);
        let (url, _) = serve_responses(vec![response_until(&audio, 0, audio.len())]);
        let slots = WorkerSlots::default();
        let input = StreamSource::start(&url, StreamKind::Audio, &slots.interrupt);
        let mut session = AvSession::open(
            input,
            false,
            true,
            false,
            1,
            AUDIO_SAMPLE_RATE,
            &slots.interrupt,
        )
        .expect("open audio fixture");
        for (capacity, start) in [(AUDIO_SCRATCH_FRAMES, 0.), (257, 0.5)] {
            if start > 0. {
                assert!(session.seek(start));
            }
            let mut out = vec![0.; capacity * 2];
            let mut total = 0;
            let mut tail = 0.;
            for _ in 0..512 {
                let (status, frames, pts) = session.receive_audio_f32(&mut out);
                match status {
                    ReceiveStatus::Frame if frames > 0 => {
                        let expected = start + total as f64 / f64::from(AUDIO_SAMPLE_RATE);
                        assert!(
                            (pts - expected).abs() < 1e-7,
                            "got {pts}, expected {expected}"
                        );
                        total += frames;
                        tail = out[frames * 2 - 1];
                    }
                    ReceiveStatus::Frame => {}
                    ReceiveStatus::Again => assert!(matches!(
                        session.step_demux(false, true),
                        DemuxStep::AudioPacket | DemuxStep::Eof
                    )),
                    ReceiveStatus::Eof => break,
                    ReceiveStatus::Error => panic!("audio decoding failed"),
                }
            }
            assert_eq!(
                total,
                ((1. - start) * f64::from(AUDIO_SAMPLE_RATE)) as usize
            );
            assert!((tail - f32::from(44_099u16 as i16) / 32768.).abs() < 0.001);
            assert!(matches!(
                session.receive_audio_f32(&mut out).0,
                ReceiveStatus::Eof
            ));
        }
    }

    #[test]
    fn decoded_audio_gates_video_and_paused_seeks() {
        let video = test_video();
        let audio = test_audio(48_000);
        let (url, _) = serve_responses(vec![response_until(&video, 0, video.len())]);
        let (track, _) = serve_responses(vec![response_until(&audio, 0, audio.len())]);
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_sink = Some(AudioSink::empty());
        state.begin_load(0, url, Some(track), 0., false, &slots);
        state.open_streams(&slots);

        for position in [0., 0.5] {
            if position > 0. {
                state.seek(position, &slots);
                state.toggle_pause(&slots.status);
            }
            let waiting = slots.status.read();
            assert!(waiting.audio_codec.is_some(), "{waiting:?}");
            assert!(waiting.video_downloaded.is_some_and(|bytes| bytes > 0));
            assert!(waiting.audio_downloaded.is_some_and(|bytes| bytes > 0));
            assert_eq!(waiting.audio_state, AudioState::Loading);
            assert_eq!(waiting.phase, PlaybackPhase::Buffering);
            assert_eq!(waiting.time_pos, position);
            assert!(state.pending_video.is_some());
            state.pump_video(&slots);
            assert!(lock(&slots.frame).is_none());

            state.pump_audio(&slots.status);
            let mut out = [1.0; 960];
            let sink = state.audio_sink.as_ref().expect("sink");
            assert!(!sink.can_accept());
            sink.fill_output(&mut out, 0.);
            assert_eq!(out, [0.; 960]);
            state.finish_preroll(&slots);
            let ready = slots.status.read();
            assert_eq!(ready.audio_state, AudioState::Ready);
            assert_eq!(ready.phase, PlaybackPhase::Playing);
            assert_eq!(ready.time_pos, position);
            assert_eq!(ready.clock_speed, 0.);
            if position > 0. {
                assert!(ready.paused);
                state
                    .audio_sink
                    .as_ref()
                    .expect("sink")
                    .fill_output(&mut out, 0.);
                assert_eq!(out, [0.; 960]);
                assert_eq!(state.master_clock(), position);
                state.toggle_pause(&slots.status);
            } else {
                state.pump_video(&slots);
            }
            assert!(lock(&slots.frame).take().is_some());
            state
                .audio_sink
                .as_ref()
                .expect("sink")
                .fill_output(&mut out, 0.);
            let mut next_frame = (position * 48_000.) as usize;
            let mut check_audio = |out: &[f32]| {
                for frame in out.as_chunks::<2>().0 {
                    let expected = f32::from(next_frame as i16) / 32768.;
                    assert_eq!(*frame, [expected; 2], "audio frame {next_frame}");
                    next_frame += 1;
                }
            };
            check_audio(&out);
            std::thread::sleep(Duration::from_millis(1));
            state.toggle_pause(&slots.status);
            let frozen = slots.status.read().time_pos;
            assert!(frozen > position && frozen <= position + 0.010001);
            state.toggle_pause(&slots.status);
            for _ in 0..8 {
                state.pump_audio(&slots.status);
                state
                    .audio_sink
                    .as_ref()
                    .expect("sink")
                    .fill_output(&mut out, 0.29065);
                check_audio(&out);
                state.pump_video(&slots);
                assert!(lock(&slots.frame).is_none());
                assert_eq!(state.playback_clock(), (frozen, 0.));
            }
        }
    }

    #[test]
    fn seeking_to_the_end_keeps_the_last_frame_and_allows_replay() {
        let video = video_frames(24);
        let audio = test_audio(48_000);
        for paused in [false, true] {
            let (url, _) = serve_responses(vec![response_until(&video, 0, video.len())]);
            let (track, _) = serve_responses(vec![response_until(&audio, 0, audio.len())]);
            let slots = WorkerSlots::default();
            let mut state = EngineState::new(RenderBackend::GpuPreferred);
            state.audio_sink = Some(AudioSink::empty());
            state.begin_load(0, url, Some(track), 0., paused, &slots);
            state.open_streams(&slots);
            assert_eq!(state.duration, 1.);
            state.seek(state.duration, &slots);
            state.pump_audio(&slots.status);
            state.finish_preroll(&slots);
            assert_eq!(state.audio_state, AudioState::Ready, "{:?}", state.error);
            assert!(lock(&slots.frame).take().is_some());
            if paused {
                assert!(slots.status.read().paused);
                state.toggle_pause(&slots.status);
            }
            state.pump_video(&slots);
            let end = slots.status.read();
            assert_eq!(end.phase, PlaybackPhase::Ended, "{end:?}");
            assert!(end.error.is_none());
            state.paused = false;
            state.seek(0., &slots);
            state.pump_audio(&slots.status);
            state.finish_preroll(&slots);
            assert_eq!(slots.status.read().phase, PlaybackPhase::Playing);
        }
    }

    #[test]
    fn audio_only_tab_finishes_after_the_last_buffered_samples() {
        let video = test_video();
        let audio = test_audio(48_000);
        let (url, _) = serve_responses(vec![response_until(&video, 0, video.len())]);
        let (track, _) = serve_responses(vec![response_until(&audio, 0, audio.len())]);
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_sink = Some(AudioSink::empty());
        state.begin_load(0, url, Some(track), 0., false, &slots);
        state.open_streams(&slots);
        state.pump_audio(&slots.status);
        state.finish_preroll(&slots);
        state.set_tab_mode(TabMode::AudioOnly, false, &slots);
        state.audio_eof = true;
        state.pump_video(&slots);
        assert_eq!(state.phase, PlaybackPhase::Playing);
        state.audio_sink.as_mut().expect("sink").flush();
        state.pump_video(&slots);
        assert_eq!(slots.status.read().phase, PlaybackPhase::Ended);
        assert!(state.paused);
    }

    #[test]
    fn tab_restore_keeps_audio_contiguous_while_the_video_range_is_blocked() {
        let frame = format!("FRAME\n{}", "x".repeat(320 * 180 * 3 / 2));
        let video = format!(
            "YUV4MPEG2 W320 H180 F12:1 Ip A1:1 C420jpeg\n{}",
            frame.repeat(16)
        );
        let response = response_until(video.as_bytes(), 0, video.len());
        let (url, requests) = stalled_server("video.m4s", 2);
        let server = std::thread::spawn(move || {
            requests
                .recv_timeout(Duration::from_secs(3))
                .expect("open video")
                .write_all(&response)
                .expect("video data");
            (requests, response)
        });
        let audio = test_audio(48_000);
        let (track, _) = serve_responses(vec![response_until(&audio, 0, audio.len())]);
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_sink = Some(AudioSink::empty());
        state.begin_load(0, url, Some(track), 0., false, &slots);
        state.open_streams(&slots);
        state.pump_audio(&slots.status);
        state.finish_preroll(&slots);
        assert!(lock(&slots.frame).take().is_some());
        let (requests, response) = server.join().expect("server");
        state.set_tab_mode(TabMode::Warm, false, &slots);
        assert!(lock(&slots.frame).is_none());
        state.set_tab_mode(TabMode::SharedForeground, false, &slots);
        assert!(lock(&slots.frame).take().is_some());
        assert!(requests.try_recv().is_err());

        state.set_tab_mode(TabMode::AudioOnly, false, &slots);
        state.set_tab_mode(TabMode::Foreground, false, &slots);
        let mut blocked = requests
            .recv_timeout(Duration::from_secs(3))
            .expect("video resume");
        let mut out = [0.; 960];
        for block in 0..16 {
            state.pump_audio(&slots.status);
            state.pump_video(&slots);
            state
                .audio_sink
                .as_ref()
                .expect("sink")
                .fill_output(&mut out, 0.);
            for (i, pair) in out.as_chunks::<2>().0.iter().enumerate() {
                assert_eq!(*pair, [(block * 480 + i) as f32 / 32768.; 2]);
            }
        }
        assert!(state.restoring.is_some());
        blocked.write_all(&response).expect("resume range");
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.restoring.is_some() {
            assert!(Instant::now() < deadline);
            state.poll_video_restore(&slots);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(state.video_session.is_some(), "{:?}", state.error);
        assert_eq!(state.audio_state, AudioState::Ready);
        assert_eq!(state.seek_id, 0);
    }

    #[test]
    fn replacing_stalled_audio_preserves_pause_and_start_position() {
        let video = test_video();
        let response = response_until(&video, 0, video.len());
        let (url, _) = serve_responses(vec![response.clone(), response]);
        let (audio, requests) = stalled_server("audio.m4s", 1);
        let (backup, retries) = stalled_server("backup.m4s", 1);
        let player = Player::new();
        player.load(&url, Some(&audio), Some(0.5));
        let _blocked = requests
            .recv_timeout(Duration::from_secs(3))
            .expect("audio request");
        wait_for_phase(&player, PlaybackPhase::Buffering, Duration::from_secs(3));
        player.toggle_pause();
        player.replace_audio(&backup);
        let _retry = retries
            .recv_timeout(Duration::from_secs(3))
            .expect("backup request");
        let waiting = wait_for_phase(&player, PlaybackPhase::Buffering, Duration::from_secs(3));
        assert_eq!(waiting.phase, PlaybackPhase::Buffering);
        assert_eq!(waiting.audio_state, AudioState::Loading);
        assert!(waiting.paused);
        assert_eq!(waiting.time_pos, 0.5);
        assert!(player.take_frame().is_none());
    }

    #[test]
    fn missing_external_audio_never_starts_silent_playback() {
        let video = test_video();
        let response = response_until(&video, 0, video.len());
        let (url, _) = serve_responses(vec![response.clone()]);
        let (audio, requests) = stalled_server("audio.m4s", 1);
        let player = Player::new();
        player.load(&url, Some(&audio), None);
        let mut connection = requests
            .recv_timeout(Duration::from_secs(3))
            .expect("audio request");
        let waiting = wait_for_phase(&player, PlaybackPhase::Buffering, Duration::from_secs(3));
        assert!(waiting.video_size.is_some());
        assert!(waiting.video_downloaded.is_some_and(|bytes| bytes > 0));
        assert_eq!(waiting.audio_downloaded, Some(0));
        assert_eq!(waiting.phase, PlaybackPhase::Buffering);
        assert_eq!(waiting.audio_state, AudioState::Loading);
        assert_eq!(waiting.time_pos, 0.0);
        assert!(player.take_frame().is_none());

        connection
            .write_all(&response)
            .expect("stream without audio");
        let failed = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(3));
        assert_eq!(failed.audio_state, AudioState::Failed);
        assert!(failed.error.is_some());
        assert!(!failed.network_error);
        assert_eq!(failed.time_pos, waiting.time_pos);
        assert!(player.take_frame().is_none());

        let (silent, _) = serve_responses(vec![response]);
        player.load(&silent, None, None);
        let playing = wait_for_phase(&player, PlaybackPhase::Playing, Duration::from_secs(3));
        assert_eq!(playing.audio_state, AudioState::Absent);
        assert_eq!(playing.audio_downloaded, None);
        assert!(player.take_frame().is_some());
    }

    #[test]
    fn switching_streams_interrupts_http_and_ffmpeg_open() {
        let video = test_video();
        for path in ["video.m4s", "playlist.m3u8"] {
            let player = Player::new_software();
            let requests = stalled_requests(&player, path, 1);
            let _blocked = requests
                .recv_timeout(Duration::from_secs(3))
                .expect("initial request");
            let first = player.status();
            assert_eq!(first.phase, PlaybackPhase::Loading);
            let (fresh, _) = serve_responses(vec![response_until(&video, 0, video.len())]);
            player.switch_video(&fresh, None, 0.5, true);
            let switched = wait_for_phase(&player, PlaybackPhase::Playing, Duration::from_secs(2));
            assert_ne!(switched.stream_id, first.stream_id);
            assert!(switched.paused && switched.error.is_none());
            assert_eq!(switched.time_pos, 0.5);
            assert!(player.take_frame().is_some());
        }
    }

    #[test]
    fn stop_and_shutdown_do_not_wait_for_http_timeout() {
        let player = Player::new_software();
        let _blocked = stalled_requests(&player, "video.m4s", 1)
            .recv_timeout(Duration::from_secs(3))
            .expect("initial request");
        player.stop();
        let stopped = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(2));
        assert!(stopped.error.is_none());
        let _playlist = stalled_requests(&player, "playlist.m3u8", 1)
            .recv_timeout(Duration::from_secs(3))
            .expect("playlist request");
        let (done, joined) = mpsc::channel();
        std::thread::spawn(move || {
            drop(player);
            let _ = done.send(());
        });
        joined
            .recv_timeout(Duration::from_secs(2))
            .expect("stalled shutdown");
    }

    #[test]
    fn stalled_input_buffers_then_resumes_or_seeks() {
        let video = test_video();
        let cut = video.len() / 2;
        for seek in [false, true] {
            let player = Player::new_software();
            player.set_speed(2.0);
            let requests = stalled_requests(&player, "video.m4s", if seek { 2 } else { 1 });
            let mut stream = requests
                .recv_timeout(Duration::from_secs(3))
                .expect("initial request");
            stream
                .write_all(&response_until(&video, 0, cut))
                .expect("first half");
            let stalled = wait_for_phase(&player, PlaybackPhase::Buffering, Duration::from_secs(5));
            assert!(
                stalled.time_pos > 0. && stalled.time_pos < stalled.duration,
                "{stalled:?}"
            );
            assert!(player.take_frame().is_some());
            if seek {
                player.toggle_pause();
                player.seek(0.5);
                let mut reopened = requests
                    .recv_timeout(Duration::from_secs(2))
                    .expect("reopen after interrupted read");
                reopened
                    .write_all(&response_until(&video, 0, video.len()))
                    .expect("full response");
            } else {
                stream.write_all(&video[cut..]).expect("second half");
            }
            let resumed = wait_for_phase(&player, PlaybackPhase::Playing, Duration::from_secs(2));
            assert_eq!(resumed.stream_id, stalled.stream_id);
            assert_eq!(resumed.paused, seek);
            assert!(resumed.error.is_none());
            if seek {
                assert_eq!(resumed.time_pos, 0.5);
                assert!(player.take_frame().is_some());
            } else {
                let end = wait_for_phase(&player, PlaybackPhase::Ended, Duration::from_secs(3));
                assert!(end.time_pos > stalled.time_pos && end.error.is_none());
            }
        }
    }

    #[test]
    fn interrupted_playback_resumes_without_a_false_end() {
        check_interrupted_playback(&test_video());
    }

    #[test]
    #[ignore = "requires a short fast-start MP4 in RIGILI_TEST_VIDEO"]
    fn interrupted_mp4_resumes_without_a_false_end() {
        let path = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        check_interrupted_playback(&std::fs::read(path).expect("read test MP4"));
    }

    #[test]
    #[ignore = "requires a short fast-start MP4 in RIGILI_TEST_VIDEO"]
    fn cancelling_a_stalled_mp4_preview_stops_without_a_playback_error() {
        let path = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let video = std::fs::read(path).expect("read test MP4");
        let player = Player::new_software();
        player.set_speed(2.0);
        let mut stream = stalled_requests(&player, "video.m4s", 1)
            .recv_timeout(Duration::from_secs(3))
            .expect("preview request");
        stream
            .write_all(&response_until(&video, 0, video.len() / 2))
            .expect("partial video");
        let stalled = wait_for_phase(&player, PlaybackPhase::Buffering, Duration::from_secs(8));
        assert!(stalled.time_pos > 0. && stalled.time_pos < stalled.duration);
        player.stop();
        let stopped = wait_for_phase(&player, PlaybackPhase::Idle, Duration::from_secs(2));
        assert!(stopped.error.is_none());
    }

    fn response_until(data: &[u8], start: usize, cut: usize) -> Vec<u8> {
        let total = data.len();
        let header = if start == 0 {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                total - 1,
                total - start
            )
        };
        let mut response = header.into_bytes();
        response.extend_from_slice(&data[start..cut]);
        response
    }

    fn check_interrupted_playback(video: &[u8]) {
        let cut = video.len() / 2;
        let prefix = response_until(video, 0, cut);
        let (expired, attempts) = serve_responses(vec![
            prefix.clone(),
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let player = Player::new_software();
        let wait = |phase| wait_for_phase(&player, phase, Duration::from_secs(8));
        player.set_speed(2.0);
        player.set_volume(35.0);
        player.set_muted(true);
        player.load(&expired, None, None);
        let failed = wait(PlaybackPhase::Idle);
        assert!(failed.error.is_some() && failed.network_error);
        assert!(
            failed.time_pos > 0. && failed.time_pos < failed.duration,
            "{failed:?}"
        );
        assert!(player.take_frame().is_some());
        let range = format!("bytes={cut}-");
        assert_eq!(attempts.try_iter().collect::<Vec<_>>(), ["", &range]);

        let suffix = response_until(video, cut, video.len());
        let (fresh, attempts) = serve_responses(vec![prefix, suffix]);
        player.switch_video(&fresh, None, failed.time_pos, true);
        let resumed = wait(PlaybackPhase::Playing);
        assert_ne!(resumed.stream_id, failed.stream_id);
        assert_eq!(resumed.time_pos, failed.time_pos);
        assert!(!resumed.network_error);
        assert!(resumed.paused && resumed.muted && resumed.error.is_none());
        assert_eq!((resumed.speed, resumed.volume), (2.0, 35.0));
        assert!(player.take_frame().is_some());
        player.toggle_pause();
        let end = wait(PlaybackPhase::Ended);
        assert!(end.error.is_none() && end.time_pos > failed.time_pos);
        assert_eq!(attempts.try_iter().collect::<Vec<_>>(), ["", &range]);
    }

    #[test]
    fn full_prefetch_survives_repeated_disconnects_without_gaps() {
        use std::time::Duration;

        let data: Vec<_> = (0..5 * CHUNK_SIZE + 123).map(|i| (i % 251) as u8).collect();
        let cuts = [
            0,
            CHUNK_SIZE,
            2 * CHUNK_SIZE - 8,
            3 * CHUNK_SIZE + 17,
            data.len(),
        ];
        let responses = cuts
            .windows(2)
            .map(|w| response_until(&data, w[0], w[1]))
            .collect();
        let (url, requests) = serve_responses(responses);
        let mut stream = HttpStream::open(url, 2 * CHUNK_SIZE).expect("open");
        let mut buf = vec![0; CHUNK_SIZE - 1];
        let mut pos = 0;
        while pos < data.len() {
            let ahead = CHUNK_SIZE.min(data.len() - pos);
            let control = &stream.control;
            let (state, _) = control
                .readable
                .wait_timeout_while(
                    super::lock(&control.state),
                    Duration::from_secs(5),
                    |state| state.fetcher_active && state.fetch_offset < (pos + ahead) as u64,
                )
                .expect("wait for prefetch");
            assert_eq!(
                state
                    .cache
                    .contiguous_cached_ahead(pos as u64, state.total_len),
                ahead,
                "at {pos}"
            );
            drop(state);
            let n = stream.read(&mut buf).expect("read");
            assert!(n > 0 && buf[..n] == data[pos..pos + n], "at {pos}");
            pos += n;
        }
        assert_eq!(stream.read(&mut buf), Ok(0));
        assert!(stream.buffer_progress().eof);
        let mut ranges = requests.try_iter();
        assert_eq!(ranges.next().as_deref(), Some(""));
        for offset in &cuts[1..cuts.len() - 1] {
            assert_eq!(ranges.next(), Some(format!("bytes={offset}-")));
        }
        assert_eq!(ranges.next(), None);
    }

    #[test]
    fn http_stream_continues_after_a_complete_partial_response() {
        let (url, requests) = serve_responses(vec![
            partial(0, 10, "abc"),
            partial(3, 10, "defg"),
            partial(7, 10, "hij"),
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert_eq!(read_stream(&mut stream).expect("read"), b"abcdefghij");
        assert!(stream.buffer_progress().eof);
        let ranges: Vec<_> = requests.try_iter().collect();
        assert_eq!(ranges.len(), 3);
        assert!(ranges[1].starts_with("bytes=3-"));
        assert!(ranges[2].starts_with("bytes=7-"));
    }

    #[test]
    fn sample_reads_span_cache_blocks_and_finish_at_eof() {
        let data = vec![0x5a; CHUNK_SIZE + 17];
        let (url, _) = serve_responses(vec![response_until(&data, 0, data.len())]);
        let mut stream = HttpStream::open(url, 2 * CHUNK_SIZE).expect("open");
        let mut sample = vec![0; data.len()];
        assert_eq!(stream.read_sample(&mut sample), Ok(data.len()));
        assert_eq!(sample, data);
        assert_eq!(stream.read_sample(&mut sample), Ok(0));
    }

    #[test]
    fn sample_reads_never_publish_a_prefix_after_a_failed_range() {
        let (url, _) = serve_responses(vec![
            partial(0, 6, "abc"),
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        ]);
        let mut stream = HttpStream::open(url, 2 * CHUNK_SIZE).expect("open");
        assert!(!stream.control.download.read_failed());
        assert!(stream.read_sample(&mut [0; 6]).is_err());
        assert!(stream.control.download.read_failed());
        assert_eq!(stream.pos(), 3);
        assert!(!stream.buffer_progress().eof);
    }

    #[test]
    fn http_stream_resumes_truncated_body_through_transient_server_error() {
        let (url, requests) = serve_responses(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc".into(),
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .into(),
            partial(3, 10, "defghij"),
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert_eq!(read_stream(&mut stream).expect("read"), b"abcdefghij");
        assert_eq!(stream.control.download.bytes.load(Ordering::Relaxed), 10);
        let ranges: Vec<_> = requests.try_iter().collect();
        assert_eq!(ranges.len(), 3);
        assert!(ranges[1].starts_with("bytes=3-"));
        assert_eq!(ranges[1], ranges[2]);
    }

    #[test]
    fn http_stream_rejects_misaligned_resume_before_caching_bytes() {
        let (url, _) = serve_responses(vec![partial(0, 6, "abc"), partial(2, 6, "cdef")]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert!(read_stream(&mut stream).is_err());
        assert_eq!(stream.pos(), 3);
        assert!(!stream.buffer_progress().eof);
    }

    #[test]
    fn http_stream_does_not_guess_the_total_from_a_partial_content_length() {
        let (url, requests) = serve_responses(vec![
            partial(0, 6, "abc").replace("/6", "/*"),
            partial(3, 6, "def").replace("/6", "/*"),
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */6\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert_eq!(read_stream(&mut stream).expect("read"), b"abcdef");
        assert_eq!(stream.total_len(), Some(6));
        assert_eq!(
            requests.try_iter().collect::<Vec<_>>(),
            ["", "bytes=3-", "bytes=6-"]
        );
    }

    #[test]
    fn http_stream_rejects_inconsistent_responses_before_appending() {
        for invalid in [
            partial(3, 7, "def"),
            partial(3, 6, "def").replace("3-5", "3-4"),
            partial(3, 6, "def").replace("3-5", "5-3"),
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef".into(),
            partial(0, 6, "abcdef").replace("206 Partial Content", "200 OK"),
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
        ] {
            let (url, _) = serve_responses(vec![partial(0, 6, "abc"), invalid]);
            let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
            assert!(read_stream(&mut stream).is_err());
            assert_eq!(stream.pos(), 3);
            assert_eq!(stream.total_len(), Some(6));
            assert!(!stream.buffer_progress().eof);
        }
    }

    #[test]
    fn http_stream_limits_retries_even_if_each_broken_response_sends_a_byte() {
        let (url, requests) = serve_responses(vec![
            partial(0, 6, "abcdef").replace("abcdef", "a"),
            partial(1, 6, "bcdef").replace("bcdef", "b"),
            partial(2, 6, "cdef").replace("cdef", "c"),
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert!(read_stream(&mut stream).is_err());
        assert_eq!(stream.pos(), 3);
        assert_eq!(requests.try_iter().count(), 3);
        assert!(!stream.buffer_progress().eof);
    }

    #[test]
    fn http_stream_accepts_empty_and_complete_files() {
        for body in ["", "abcdef"] {
            let (url, _) = serve_responses(vec![format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )]);
            let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
            assert_eq!(read_stream(&mut stream).expect("read"), body.as_bytes());
            assert!(stream.buffer_progress().eof);
        }
    }

    #[test]
    fn http_stream_accepts_full_content_range_on_initial_200() {
        let (url, _) = serve_responses(vec![
            "HTTP/1.1 200 OK\r\nContent-Range: bytes 0-5/6\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\nabcdef",
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2).expect("open");
        assert_eq!(stream.total_len(), Some(6));
        assert_eq!(read_stream(&mut stream).expect("read"), b"abcdef");
        assert!(stream.buffer_progress().eof);
    }

    #[test]
    fn http_stream_rejects_inconsistent_content_range_on_initial_200() {
        for range in [
            "bytes 1-6/7",
            "bytes 0-5/7",
            "bytes 0-4/5",
            "bytes 0-5/*",
            "invalid",
        ] {
            let (url, _) = serve_responses(vec![format!(
                "HTTP/1.1 200 OK\r\nContent-Range: {range}\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef"
            )]);
            assert!(HttpStream::open(url, CHUNK_SIZE * 2).is_err(), "{range}");
        }
    }

    #[test]
    fn parses_content_range_total_length() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1023/4096"));
        assert_eq!(
            parse_content_range(&headers).expect("range").total,
            Some(4096)
        );

        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-1023/*"));
        assert_eq!(parse_content_range(&headers).expect("range").total, None);
    }

    #[test]
    fn ffmpeg_managed_inputs_have_no_download_counter() {
        for url in ["video.mp4", "http://127.0.0.1/live.m3u8"] {
            let source = super::StreamSource::start(url, StreamKind::Video, &Arc::default());
            assert!(source.download_counter().is_none());
        }
    }

    #[test]
    fn detects_hls_playlists_by_path_extension() {
        assert!(is_hls_url(
            "https://live.bilivideo.com/stream.m3u8?token=abc"
        ));
        assert!(is_hls_url("https://live.bilivideo.com/stream.M3U8"));
        assert!(is_hls_url("https://cdn.invalid/直播.m3u8#part"));
        assert!(!is_hls_url("https://cdn.invalid/video.m4s#part.m3u8"));
        assert!(!is_hls_url(
            "https://upos.bilivideo.com/video.m4s?token=abc"
        ));
    }

    #[test]
    fn detects_hls_without_slicing_through_utf8() {
        assert!(!is_hls_url("https://cdn.invalid/中文?token=abc"));
        assert!(!is_hls_url("https://cdn.invalid/中文.m4s"));
    }

    #[test]
    fn suspended_stream_releases_memory_and_restarts_at_an_aligned_range() -> Result<(), String> {
        let data = vec![9; CHUNK_SIZE * 3];
        let (url, requests) = serve_responses(vec![
            response_until(&data, 0, data.len()),
            response_until(&data, CHUNK_SIZE, data.len()),
        ]);
        let mut stream = HttpStream::open(url, CHUNK_SIZE * 2)?;
        assert_eq!(
            requests.recv_timeout(Duration::from_secs(2)).as_deref(),
            Ok("")
        );
        assert!(stream.seekable());
        stream.suspend();
        assert!(stream.task.is_none());
        assert!(lock(&stream.control.state).cache.chunks.is_empty());
        stream.seek_to(CHUNK_SIZE as u64 + 123)?;
        assert_eq!(read_stream(&mut stream)?, data[CHUNK_SIZE + 123..]);
        assert_eq!(
            requests.recv_timeout(Duration::from_secs(2)),
            Ok(format!("bytes={CHUNK_SIZE}-"))
        );
        Ok(())
    }

    #[test]
    fn video_budget_trims_history_before_prefetch_and_never_grows_a_small_window() {
        let rate_window = StreamKind::Video.cache_window(Some(200 * MIB as u64), 400., true);
        let shared = rate_window.capped(5 * MIB);
        assert_eq!((shared.ahead, shared.history), (4 * MIB, MIB));
        let small = CacheWindow::symmetric(4 * MIB);
        assert_eq!(CacheWindow::symmetric(4 * MIB).capped(20 * MIB), small);
        let mut cache = BlockCache::new(8 * MIB);
        let pos = (3 * MIB + 1) as u64;
        cache.insert(0, &vec![17; 7 * MIB + 1], pos);
        cache.resize(shared, pos);
        assert_eq!(cache.chunks.len(), 5 * MIB / CHUNK_SIZE);
        assert!(cache.has_byte(pos - 3 * CHUNK_SIZE as u64));
        assert!(!cache.has_byte(pos - MIB as u64));
        assert_eq!(cache.contiguous_cached_ahead(pos, None), 4 * MIB);
    }

    #[test]
    fn changing_video_budget_keeps_an_in_flight_response() -> Result<(), String> {
        let (url, requests) = stalled_server("video.m4s", 1);
        let mut stream = HttpStream::start(url, StreamKind::Video, 4 * MIB, Arc::default());
        let mut socket = requests
            .recv_timeout(Duration::from_secs(2))
            .map_err(|e| e.to_string())?;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nAccept-Ranges: bytes\r\n\r\nabc")
            .map_err(|e| e.to_string())?;
        stream.wait_for_data()?;
        stream.configure_cache(0., TabMode::Foreground);
        stream.configure_cache(0., TabMode::Warm);
        stream.configure_cache(0., TabMode::Foreground);
        assert_eq!(lock(&stream.control.state).generation, 1);
        socket.write_all(b"def").map_err(|e| e.to_string())?;
        assert_eq!(read_stream(&mut stream)?, b"abcdef");
        Ok(())
    }

    #[test]
    fn shrinking_then_restoring_video_budget_prefetches_from_the_first_evicted_block()
    -> Result<(), String> {
        let pos = CHUNK_SIZE + 13;
        let resume = CHUNK_SIZE + 2 * MIB;
        let data: Vec<_> = (0..3 * MIB + 31).map(|i| (i % 251) as u8).collect();
        let (url, requests) = serve_responses(vec![
            response_until(&data, 0, data.len()),
            response_until(&data, resume, data.len()),
        ]);
        let mut stream = HttpStream::open(url, 4 * MIB)?;
        stream.configure_cache(4., TabMode::Foreground);
        let mut prefix = vec![0; pos];
        assert_eq!(stream.read_sample(&mut prefix)?, pos);
        assert_eq!(prefix, data[..pos]);
        wait_for_prefetched_end(&stream, data.len())?;
        stream.configure_cache(4., TabMode::AudioOnly);
        assert_eq!(stream.buffer_progress().queued_bytes, resume - pos);
        {
            let state = lock(&stream.control.state);
            assert_eq!(state.cache.chunks.len(), 2 * MIB / CHUNK_SIZE);
            assert_eq!(state.fetch_offset, resume as u64);
        }
        stream.configure_cache(4., TabMode::Foreground);
        assert_eq!(
            lock(&stream.control.state).cache.window,
            StreamKind::Video.cache_window(Some(data.len() as u64), 4., true)
        );
        assert_eq!(
            requests.recv_timeout(Duration::from_secs(2)).as_deref(),
            Ok("")
        );
        assert_eq!(
            requests.recv_timeout(Duration::from_secs(2)),
            Ok(format!("bytes={resume}-"))
        );
        assert_eq!(read_stream(&mut stream)?, data[pos..]);
        Ok(())
    }

    #[test]
    fn stream_cache_scales_with_bitrate_and_preserves_high_bitrate_prefetch() {
        let length = Some(200 * MIB as u64);
        let video = |duration| StreamKind::Video.cache_window(length, duration, true);
        assert_eq!(
            video(400.),
            CacheWindow {
                ahead: 4 * MIB,
                history: 6 * MIB + CHUNK_SIZE
            }
        );
        assert_eq!(video(1600.), CacheWindow::symmetric(4 * MIB));
        assert_eq!(
            video(60.),
            CacheWindow {
                ahead: 12 * MIB,
                history: VIDEO_CACHE_BYTES - 12 * MIB,
            }
        );
        assert_eq!(
            StreamKind::Video.cache_window(length, 400., false),
            CacheWindow::symmetric(8 * MIB)
        );
        assert_eq!(
            StreamKind::Preview.cache_window(length, 60., true),
            CacheWindow::symmetric(2 * MIB)
        );
        assert_eq!(
            StreamKind::Audio.cache_window(Some(8 * MIB as u64), 400., true),
            CacheWindow::symmetric(MIB)
        );
        assert_eq!(
            StreamKind::Audio.cache_window(length, 60., true),
            CacheWindow {
                ahead: 3 * MIB / 2,
                history: AUDIO_CACHE_BYTES - 3 * MIB / 2,
            }
        );
        assert_eq!(
            StreamKind::Audio.cache_window(None, 400., true),
            CacheWindow::symmetric(3 * MIB)
        );
        for duration in [0., -1., f64::INFINITY, f64::NAN] {
            assert_eq!(video(duration), CacheWindow::symmetric(24 * MIB));
        }
    }

    #[test]
    fn unaligned_video_cursor_keeps_a_rewind_and_all_prefetched_bytes() {
        let mut cache = BlockCache::new(4 * MIB);
        cache.window = StreamKind::Video.cache_window(Some(150 * MIB as u64), 100., true);
        let block = vec![42; CHUNK_SIZE];
        let mut read = 0;
        for i in 0..128 {
            read = (i * CHUNK_SIZE + 1) as u64;
            let end = read + cache.window.ahead as u64;
            let mut missing = cache.first_missing_from(read, None);
            while missing < end {
                let len =
                    ((end - missing) as usize).min(CHUNK_SIZE - missing as usize % CHUNK_SIZE);
                cache.insert(missing, &block[..len], read);
                missing += len as u64;
            }
        }
        assert_eq!(cache.contiguous_cached_ahead(read, None), 12 * MIB);
        assert!(cache.has_byte(read - (18 * MIB) as u64));
        assert_eq!(cache.chunks.len(), 30 * MIB / CHUNK_SIZE + 1);
    }

    #[test]
    fn two_rewinds_and_keyframe_preroll_reuse_both_http_tracks() -> Result<(), String> {
        for (kind, rate, ahead) in [
            (StreamKind::Video, MIB / 2, 4 * MIB),
            (StreamKind::Audio, 320 * 1024, 3 * MIB / 2),
        ] {
            let len = 25 * rate;
            let pos = len - ahead;
            let mut data = vec![0; len];
            for seconds in [5, 10, 12] {
                data[pos - seconds * rate] = seconds as u8;
            }
            let (url, _) = serve_responses(vec![response_until(&data, 0, len)]);
            let super::StreamSource::Http(mut stream) =
                super::StreamSource::start(&url, kind, &Arc::default())
            else {
                return Err("expected an HTTP stream".into());
            };
            stream.wait_for_data()?;
            stream.configure_cache(25., TabMode::SharedForeground);
            assert_eq!(stream.read_sample(&mut data[..pos])?, pos);
            wait_for_prefetched_end(&stream, len)?;
            let download = Arc::clone(&stream.control.download);
            assert_eq!(download.bytes.load(Ordering::Relaxed), len as u64);
            assert_eq!(lock(&stream.control.state).cache.window.ahead, ahead);
            for seconds in [5, 10, 12] {
                stream.seek_to((pos - seconds * rate) as u64)?;
                assert_eq!(lock(&stream.control.state).generation, 1);
                let mut byte = [0];
                assert_eq!(stream.read(&mut byte)?, 1);
                assert_eq!(byte, [seconds as u8]);
            }
            stream.seek_to(pos as u64)?;
            assert_eq!(download.bytes.load(Ordering::Relaxed), len as u64);
            assert_eq!(stream.buffer_progress().queued_bytes, ahead);
            if matches!(kind, StreamKind::Audio) {
                stream.configure_cache(25., TabMode::Warm);
                assert_eq!(
                    lock(&stream.control.state).cache.window,
                    CacheWindow::symmetric(3 * MIB)
                );
                assert_eq!(stream.buffer_progress().queued_bytes, ahead);
                stream.configure_cache(25., TabMode::Foreground);
                assert_eq!(
                    lock(&stream.control.state).cache.window.history,
                    12 * rate + CHUNK_SIZE
                );
                assert_eq!(lock(&stream.control.state).generation, 1);
            }
        }
        Ok(())
    }

    #[test]
    fn fragmented_http_chunks_reuse_bounded_storage_without_exposing_stale_bytes() {
        let mut cache = BlockCache::new(CHUNK_SIZE * 2);
        let size = CHUNK_SIZE as u64;
        let data = vec![1; CHUNK_SIZE];
        for offset in (0..CHUNK_SIZE).step_by(100_000) {
            cache.insert(
                offset as u64,
                &data[offset..(offset + 100_000).min(CHUNK_SIZE)],
                0,
            );
        }
        let first = cache.chunks[&0].data.as_ptr();
        assert_eq!(cache.chunks[&0].data.capacity(), CHUNK_SIZE);
        cache.insert(size, &data, size);
        cache.insert(2 * size, &[2; 17], size);
        assert_eq!(cache.chunks.len(), 2);
        assert_eq!(cache.chunks[&2].data.as_ptr(), first);
        assert_eq!(cache.chunks[&2].data, [2; 17]);
        assert!(cache.has_byte(size));
        assert!(!cache.has_byte(2 * size + 17));
        assert!(!cache.has_byte(0));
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
        assert!(cache.chunks.len() <= 8);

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

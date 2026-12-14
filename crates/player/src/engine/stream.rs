use std::{
    collections::VecDeque,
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

struct SharedBuffer {
    queue: VecDeque<u8>,
    eof: bool,
    error: Option<String>,
    total_len: Option<u64>,
    seekable: bool,
    closed: bool,
    generation: u64,
    start_offset: u64,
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
    max_buffer_bytes: usize,
    control: Arc<HttpControl>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HttpStream {
    fn open(url: String, max_buffer_bytes: usize) -> Result<Self, String> {
        let control = Arc::new(HttpControl {
            state: Mutex::new(SharedBuffer {
                queue: VecDeque::with_capacity(max_buffer_bytes.min(512 * 1024)),
                eof: false,
                error: None,
                total_len: None,
                seekable: false,
                closed: false,
                generation: 1,
                start_offset: 0,
            }),
            readable: Condvar::new(),
            writable: Condvar::new(),
            aborted: AtomicBool::new(false),
        });

        let mut stream = Self {
            url,
            pos: 0,
            max_buffer_bytes: max_buffer_bytes.max(256 * 1024),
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
        while guard.queue.is_empty()
            && !guard.eof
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
        let max_buf = self.max_buffer_bytes;

        self.task = Some(runtime.spawn(async move {
            run_http_fetch(client, url, offset, generation, max_buf, control).await;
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
        BufferProgress {
            read_pos: self.pos,
            queued_bytes: state.queue.len(),
            total_len: state.total_len,
            eof: state.eof,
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
        self.control.readable.notify_all();
        self.control.writable.notify_all();
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.queue.is_empty() {
            if self.control.aborted.load(Ordering::Relaxed) || state.closed {
                return Err("stream aborted".into());
            }
            if let Some(error) = state.error.clone() {
                return Err(error);
            }
            if state.eof {
                return Ok(0);
            }
            state = self
                .control
                .readable
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }

        let to_read = buf.len().min(state.queue.len());
        let (front, back) = state.queue.as_slices();
        let first = to_read.min(front.len());
        buf[..first].copy_from_slice(&front[..first]);
        if first < to_read {
            let rest = to_read - first;
            buf[first..to_read].copy_from_slice(&back[..rest]);
        }
        state.queue.drain(..to_read);
        self.pos += to_read as u64;
        self.control.writable.notify_one();
        Ok(to_read)
    }

    fn seek_to(&mut self, target: u64) -> Result<(), String> {
        if target == self.pos {
            return Ok(());
        }
        let mut state = self
            .control
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Fast path: forward seek within already-buffered bytes avoids any HTTP request.
        if target > self.pos {
            let skip = (target - self.pos) as usize;
            if skip <= state.queue.len() {
                state.queue.drain(..skip);
                self.pos = target;
                self.control.writable.notify_one();
                return Ok(());
            }
        }

        if !state.seekable && target > 0 {
            return Err("stream is not seekable".into());
        }
        if let Some(total) = state.total_len
            && target >= total
        {
            state.queue.clear();
            state.eof = true;
            state.error = None;
            state.generation = state.generation.wrapping_add(1);
            self.pos = total;
            if let Some(old) = self.task.take() {
                old.abort();
            }
            return Ok(());
        }

        state.queue.clear();
        state.eof = false;
        state.error = None;
        state.start_offset = target;
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        self.pos = target;
        drop(state);

        self.spawn_reader(target, generation);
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
    max_buf: usize,
    control: Arc<HttpControl>,
) {
    let mut offset = initial_offset;
    let mut attempts = 0u32;

    loop {
        if control.aborted.load(Ordering::Relaxed) {
            return;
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
        let error = loop {
            if control.aborted.load(Ordering::Relaxed) {
                return;
            }
            // Backpressure: park cleanly when buffer is full instead of spinning CPU.
            loop {
                let (full, stale) = {
                    let state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (
                        state.queue.len() >= max_buf,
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
                    if state.queue.len() >= max_buf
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
                    offset += chunk.len() as u64;
                    let mut state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.generation != generation || state.closed {
                        return;
                    }
                    state.queue.extend(chunk.iter().copied());
                    control.readable.notify_all();
                }
                Ok(None) => {
                    let mut state = control
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.generation != generation || state.closed {
                        return;
                    }
                    state.eof = true;
                    control.readable.notify_all();
                    return;
                }
                Err(error) => {
                    break error.to_string();
                }
            }
        };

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

    use super::{is_hls_url, parse_total_length};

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
}

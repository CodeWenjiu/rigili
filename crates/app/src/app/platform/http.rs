use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{AsyncReadExt, future::BoxFuture};
use gpui_kit::http_client::{AsyncBody, HttpClient, Url, http};
use gpui_kit::*;
use tokio::sync::Semaphore;

use rigili_core::runtime::Tokio;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const REFERER: &str = "https://www.bilibili.com/";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_IMAGES: usize = 8;
// The viewer decodes images but copying needs their encoded bytes again; keep
// the responses so a copy after the preview loads does not hit the network.
const IMAGE_CACHE_BUDGET_BYTES: usize = 32 * 1024 * 1024;
const IMAGE_CACHE_MAX_ENTRIES: usize = 256;

pub(crate) fn init(cx: &mut App) {
    cx.set_http_client(Arc::new(ImageHttpClient::new(Tokio::handle(cx))));
}

struct ImageHttpClient {
    client: reqwest::Client,
    user_agent: http::HeaderValue,
    handle: tokio::runtime::Handle,
    requests: Arc<Semaphore>,
    cache: Arc<Mutex<ResponseCache>>,
}

#[derive(Clone)]
struct CachedResponse {
    status: u16,
    headers: http::HeaderMap,
    body: bytes::Bytes,
}

struct CachedEntry {
    response: Arc<CachedResponse>,
    size: usize,
    used: u64,
}

struct ResponseCache {
    entries: HashMap<String, CachedEntry>,
    bytes: usize,
    budget_bytes: usize,
    max_entries: usize,
    tick: u64,
}

impl ResponseCache {
    fn new(budget_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            budget_bytes,
            max_entries,
            tick: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<CachedResponse>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.used = tick;
        Some(entry.response.clone())
    }

    fn insert(&mut self, key: String, response: CachedResponse) {
        let size = response.body.len();
        if size > self.budget_bytes {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.size);
        }
        while self.entries.len() >= self.max_entries
            || self.bytes.saturating_add(size) > self.budget_bytes
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&victim) {
                self.bytes = self.bytes.saturating_sub(entry.size);
            }
        }
        self.tick += 1;
        self.entries.insert(
            key,
            CachedEntry {
                response: Arc::new(response),
                size,
                used: self.tick,
            },
        );
        self.bytes += size;
    }
}

impl ImageHttpClient {
    fn new(handle: tokio::runtime::Handle) -> Self {
        let mut headers = http::HeaderMap::new();
        headers.insert(REFERER_HEADER, http::HeaderValue::from_static(REFERER));

        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .timeout(TIMEOUT)
            .build()
            .expect("failed to initialize image HTTP client");

        Self {
            client,
            user_agent: http::HeaderValue::from_static(USER_AGENT),
            handle,
            requests: Arc::new(Semaphore::new(MAX_CONCURRENT_IMAGES)),
            cache: Arc::new(Mutex::new(ResponseCache::new(
                IMAGE_CACHE_BUDGET_BYTES,
                IMAGE_CACHE_MAX_ENTRIES,
            ))),
        }
    }
}

fn cached_response(cached: &CachedResponse) -> anyhow::Result<http::Response<AsyncBody>> {
    let mut builder = http::Response::builder().status(cached.status);
    for (name, value) in cached.headers.iter() {
        builder = builder.header(name, value);
    }
    Ok(builder.body(AsyncBody::from_bytes(cached.body.clone()))?)
}

impl HttpClient for ImageHttpClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<http::Response<AsyncBody>>> {
        let client = self.client.clone();
        let handle = self.handle.clone();
        let requests = Arc::clone(&self.requests);
        let cache = Arc::clone(&self.cache);
        let cache_key = (request.method() == http::Method::GET).then(|| request.uri().to_string());
        if let Some(key) = &cache_key
            && let Some(cached) = cache.lock().ok().and_then(|mut cache| cache.get(key))
        {
            return Box::pin(async move { cached_response(&cached) });
        }
        Box::pin(async move {
            let (sender, receiver) = futures::channel::oneshot::channel();
            handle.spawn(async move {
                let result = async {
                    let _permit = requests
                        .acquire()
                        .await
                        .map_err(|_| anyhow::anyhow!("image concurrency limiter closed"))?;
                    let (parts, mut body) = request.into_parts();
                    let mut body_bytes = Vec::new();
                    body.read_to_end(&mut body_bytes).await?;

                    let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())?;
                    let mut outgoing = client.request(method, parts.uri.to_string());
                    for (name, value) in parts.headers.iter() {
                        outgoing = outgoing.header(name.clone(), value.clone());
                    }

                    let response = outgoing.body(body_bytes).send().await?;
                    let status = response.status();
                    let headers = response.headers().clone();
                    let body = response.bytes().await?;
                    if status == reqwest::StatusCode::OK
                        && headers
                            .get(http::header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .is_some_and(|value| value.starts_with("image/"))
                        && let Some(key) = cache_key
                        && let Ok(mut cache) = cache.lock()
                    {
                        cache.insert(
                            key,
                            CachedResponse {
                                status: status.as_u16(),
                                headers: headers.clone(),
                                body: body.clone(),
                            },
                        );
                    }

                    let mut builder = http::Response::builder().status(status.as_u16());
                    for (name, value) in headers.iter() {
                        builder = builder.header(name.clone(), value.clone());
                    }

                    Ok(builder.body(AsyncBody::from_bytes(body))?)
                }
                .await;
                let _ = sender.send(result);
            });

            receiver
                .await
                .map_err(|_| anyhow::anyhow!("image HTTP task cancelled"))?
        })
    }
}

const REFERER_HEADER: http::HeaderName = http::header::REFERER;

#[cfg(test)]
mod tests {
    use super::{CachedResponse, ResponseCache, cached_response};
    use futures::AsyncReadExt as _;
    use gpui_kit::http_client::http;

    fn response(size: usize) -> CachedResponse {
        CachedResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: bytes::Bytes::from(vec![0; size]),
        }
    }

    #[test]
    fn serves_cached_headers_and_bytes() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("image/gif"),
        );
        let cached = CachedResponse {
            status: 200,
            headers,
            body: bytes::Bytes::from_static(b"GIF89a"),
        };

        let response = cached_response(&cached).expect("cached response");
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("image/gif")
        );
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        futures::executor::block_on(async {
            body.read_to_end(&mut bytes).await.expect("cached body")
        });
        assert_eq!(bytes, b"GIF89a");
    }

    #[test]
    fn returns_cached_images() {
        let mut cache = ResponseCache::new(1024, 4);
        assert!(cache.get("a").is_none());

        cache.insert("a".into(), response(3));
        assert_eq!(cache.get("a").expect("cached image").body.len(), 3);
    }

    #[test]
    fn evicts_least_recently_used_entries() {
        let mut cache = ResponseCache::new(4, 2);
        cache.insert("a".into(), response(2));
        cache.insert("b".into(), response(2));
        assert!(cache.get("a").is_some());

        cache.insert("c".into(), response(2));

        assert!(cache.get("a").is_some());
        assert!(cache.get("b").is_none());
        assert!(cache.get("c").is_some());
    }

    #[test]
    fn skips_responses_larger_than_the_budget() {
        let mut cache = ResponseCache::new(2, 4);
        cache.insert("large".into(), response(3));

        assert!(cache.get("large").is_none());
        assert_eq!(cache.bytes, 0);
    }
}

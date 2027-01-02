use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{
    Client as HttpClient, Method, RequestBuilder, Response, StatusCode, Url,
    cookie::{CookieStore, Jar},
    header::{ACCEPT, ACCEPT_LANGUAGE, HeaderMap, HeaderValue, ORIGIN, REFERER},
};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::sync::{Mutex, OnceCell, Semaphore};

use super::error::ApiError;
use super::session::{Session, SessionError};
use super::wbi::WbiSigner;
use crate::store;

pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const API_REFERER: &str = "https://www.bilibili.com/";
const FINGERPRINT_URL: &str = "https://api.bilibili.com/x/frontend/finger/spi";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_LIMIT: usize = 3;
const RETRY_DELAY: Duration = Duration::from_millis(250);
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(200);
const MAX_CONCURRENT_REQUESTS: usize = 8;
const COOKIE_URL: &str = "https://api.bilibili.com/";

#[derive(Clone)]
pub struct Client {
    http: HttpClient,
    jar: Arc<Jar>,
    cookies: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    session_dir: Option<PathBuf>,
    next_request: Arc<Mutex<Option<Instant>>>,
    requests: Arc<Semaphore>,
    wbi: Arc<OnceCell<WbiSigner>>,
    buvid: Arc<OnceCell<()>>,
    dev_id: String,
}

impl Client {
    pub fn new() -> Result<Self, ApiError> {
        Self::with_data_dir(store::data_dir())
    }

    pub fn with_data_dir(session_dir: Option<PathBuf>) -> Result<Self, ApiError> {
        let jar = Arc::new(Jar::default());
        let mut cookies = BTreeMap::new();

        if let Some(dir) = session_dir.as_deref()
            && let Ok(Some(session)) = Session::load(dir)
        {
            for (name, value) in session.cookies() {
                add_cookie(&jar, name, value);
            }
            cookies = session.cookies().clone();
        }

        let mut headers = HeaderMap::new();
        headers.insert(REFERER, HeaderValue::from_static(API_REFERER));
        headers.insert(ORIGIN, HeaderValue::from_static("https://www.bilibili.com"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("zh-CN,zh;q=0.9"));

        let http = HttpClient::builder()
            .user_agent(USER_AGENT)
            .default_headers(headers)
            .cookie_provider(Arc::clone(&jar))
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()?;

        Ok(Self {
            http,
            jar,
            cookies: Arc::new(std::sync::Mutex::new(cookies)),
            session_dir,
            next_request: Arc::new(Mutex::new(None)),
            requests: Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            wbi: Arc::new(OnceCell::new()),
            buvid: Arc::new(OnceCell::new()),
            dev_id: generate_dev_id(),
        })
    }

    pub fn set_cookies(&self, cookies: impl IntoIterator<Item = (String, String)>) {
        let mut stored = lock_cookies(&self.cookies);
        for (name, value) in cookies {
            add_cookie(&self.jar, &name, &value);
            stored.insert(name, value);
        }
    }

    pub fn cookie_values(&self) -> BTreeMap<String, String> {
        lock_cookies(&self.cookies).clone()
    }

    pub fn has_session(&self) -> bool {
        !self.cookie_values().is_empty()
    }

    pub fn csrf(&self) -> Result<String, ApiError> {
        self.cookie_values()
            .get("bili_jct")
            .filter(|value| !value.is_empty())
            .cloned()
            .ok_or_else(login_required)
    }

    pub fn account_uid(&self) -> Result<u64, ApiError> {
        lock_cookies(&self.cookies)
            .get("DedeUserID")
            .and_then(|value| value.parse().ok())
            .ok_or_else(login_required)
    }

    pub(crate) fn dev_id(&self) -> &str {
        &self.dev_id
    }

    pub fn jar_cookies(&self) -> BTreeMap<String, String> {
        let Ok(url) = Url::parse(COOKIE_URL) else {
            return BTreeMap::new();
        };
        let Some(header) = CookieStore::cookies(&*self.jar, &url) else {
            return BTreeMap::new();
        };
        let Ok(text) = header.to_str() else {
            return BTreeMap::new();
        };
        text.split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
            .collect()
    }

    pub fn save_session(&self) -> Result<(), SessionError> {
        let Some(dir) = self.session_dir.as_deref() else {
            return Ok(());
        };
        Session::new(self.cookie_values()).save(dir)
    }

    pub fn clear_session(&self) -> Result<(), SessionError> {
        let mut stored = lock_cookies(&self.cookies);
        let url = Url::parse(COOKIE_URL).expect("cookie url is a constant");
        for name in stored.keys() {
            // Device cookies outlive the session; ensure_buvid only initializes once.
            if !matches!(name.as_str(), "buvid3" | "buvid4") {
                let expired = format!("{name}=; Max-Age=0; Domain=.bilibili.com; Path=/; Secure");
                self.jar.add_cookie_str(&expired, &url);
            }
        }
        stored.clear();
        match self.session_dir.as_deref() {
            Some(dir) => Session::clear(dir),
            None => Ok(()),
        }
    }

    pub async fn get_json<T>(&self, url: &str, params: &[(&str, String)]) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        self.json(url, || self.http.get(url).query(params)).await
    }

    pub async fn get_json_or_default<T>(
        &self,
        url: &str,
        params: &[(&str, String)],
    ) -> Result<T, ApiError>
    where
        T: DeserializeOwned + Default,
    {
        let body = self.send(url, || self.http.get(url).query(params)).await?;
        self.parse_or_default(&body)
    }

    pub async fn get_wbi_json<T>(&self, url: &str, params: &[(&str, String)]) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        let target = self.wbi_url(url, params).await?;
        self.json(&target, || self.http.get(&target)).await
    }

    pub async fn post_form<T>(&self, url: &str, params: &[(&str, String)]) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        self.json(url, || self.http.post(url).form(params)).await
    }

    pub async fn post_wbi_form<T>(
        &self,
        url: &str,
        params: &[(&str, String)],
        form: &[(&str, String)],
    ) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        let target = self.wbi_url(url, params).await?;
        self.json(&target, || self.http.post(&target).form(form))
            .await
    }

    pub async fn post_form_ack(
        &self,
        url: &str,
        params: &[(&str, String)],
    ) -> Result<(), ApiError> {
        self.post_form_ack_with_referer(url, None, params).await
    }

    pub(crate) async fn post_form_ack_with_referer(
        &self,
        url: &str,
        referer: Option<&str>,
        params: &[(&str, String)],
    ) -> Result<(), ApiError> {
        self.post_form_ack_data(url, referer, params)
            .await
            .map(drop)
    }

    pub(crate) async fn post_form_ack_data(
        &self,
        url: &str,
        referer: Option<&str>,
        params: &[(&str, String)],
    ) -> Result<Option<serde_json::Value>, ApiError> {
        let body = self
            .send(url, || {
                let request = self.http.post(url);
                let request = match referer {
                    Some(referer) => request.header(REFERER, referer),
                    None => request,
                };
                request.form(params)
            })
            .await?;
        self.parse_ack(&body)
    }

    pub(crate) async fn post_form_once(
        &self,
        url: &str,
        origin: &str,
        referer: &str,
        params: &[(&str, String)],
    ) -> Result<String, ApiError> {
        self.send_with_limit(
            url,
            1,
            || {
                self.http
                    .post(url)
                    .header(ORIGIN, origin)
                    .header(REFERER, referer)
                    .form(params)
            },
            Response::text,
        )
        .await
    }

    async fn ensure_buvid(&self) -> Result<(), ApiError> {
        if self.cookie_values().contains_key("buvid3") {
            return Ok(());
        }
        self.buvid
            .get_or_try_init(|| async {
                let response = self.http.get(FINGERPRINT_URL).send().await?;
                if !response.status().is_success() {
                    return Err(ApiError::Status(response.status()));
                }
                let body = response.text().await?;
                let fingerprint: Fingerprint = serde_json::from_str(&body)?;
                if let Some(data) = fingerprint.data {
                    if !data.b_3.is_empty() {
                        add_cookie(&self.jar, "buvid3", &data.b_3);
                        lock_cookies(&self.cookies).insert("buvid3".into(), data.b_3);
                    }
                    if !data.b_4.is_empty() {
                        add_cookie(&self.jar, "buvid4", &data.b_4);
                        lock_cookies(&self.cookies).insert("buvid4".into(), data.b_4);
                    }
                }
                Ok::<(), ApiError>(())
            })
            .await
            .map(|_| ())
    }

    async fn wbi_url(&self, url: &str, params: &[(&str, String)]) -> Result<String, ApiError> {
        let signer = self.wbi.get_or_try_init(|| WbiSigner::fetch(self)).await?;
        let params = params
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect::<Vec<_>>();
        let query = signer.sign(&params, unix_timestamp());
        Ok(format!("{url}?{query}"))
    }

    pub(crate) async fn get_raw<T>(&self, url: &str) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        let body = self.send(url, || self.http.get(url)).await?;
        Ok(serde_json::from_str(&body)?)
    }

    pub(crate) async fn get_bytes(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        let body = self
            .send_with_limit(url, RETRY_LIMIT, || self.http.get(url), Response::bytes)
            .await?;
        Ok(body.to_vec())
    }

    async fn json<T>(
        &self,
        url: &str,
        request: impl Fn() -> RequestBuilder + Send,
    ) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        let body = self.send(url, request).await?;
        self.parse(&body)
    }

    fn parse<T>(&self, body: &str) -> Result<T, ApiError>
    where
        T: DeserializeOwned,
    {
        match parse_envelope(body) {
            Ok(value) => Ok(value),
            Err(error) => {
                if error.is_login_required() {
                    let _ = self.clear_session();
                }
                Err(error)
            }
        }
    }

    fn parse_or_default<T>(&self, body: &str) -> Result<T, ApiError>
    where
        T: DeserializeOwned + Default,
    {
        let Envelope {
            code,
            message,
            data,
            result,
        } = serde_json::from_str(body)?;
        self.check_code(code, message)?;
        Ok(data.or(result).unwrap_or_default())
    }

    fn parse_ack(&self, body: &str) -> Result<Option<serde_json::Value>, ApiError> {
        let envelope: Envelope<serde_json::Value> = serde_json::from_str(body)?;
        if envelope.code == -401
            && let Some(decisions) = envelope
                .data
                .as_ref()
                .and_then(|data| data.get("ga_data"))
                .and_then(|gaia| gaia.get("decisions"))
                .and_then(|decisions| decisions.as_array())
        {
            let decisions = decisions
                .iter()
                .filter_map(|decision| decision.as_str())
                .collect::<Vec<_>>();
            rigili_monitor::monitor!("http", "risk control: {decisions:?}");
        }
        self.check_code(envelope.code, envelope.message)?;
        Ok(envelope.data)
    }

    pub(crate) fn check_code(&self, code: i64, message: String) -> Result<(), ApiError> {
        if code == 0 {
            return Ok(());
        }

        let error = ApiError::Bilibili { code, message };
        if error.is_login_required() {
            let _ = self.clear_session();
        }
        Err(error)
    }

    async fn send(
        &self,
        url: &str,
        request: impl Fn() -> RequestBuilder + Send,
    ) -> Result<String, ApiError> {
        self.send_with_limit(url, RETRY_LIMIT, request, Response::text)
            .await
    }

    async fn send_with_limit<T, F>(
        &self,
        url: &str,
        limit: usize,
        request: impl Fn() -> RequestBuilder + Send,
        read: impl Fn(Response) -> F + Send,
    ) -> Result<T, ApiError>
    where
        T: AsRef<[u8]>,
        F: Future<Output = reqwest::Result<T>>,
    {
        let url = url.split(['?', '#']).next().unwrap_or_default();
        if let Err(error) = self.ensure_buvid().await {
            rigili_monitor::monitor!("http", "fingerprint failed: {error}");
        }
        let queued = Instant::now();
        let _permit = self
            .requests
            .acquire()
            .await
            .map_err(|_| ApiError::InvalidResponse("请求并发限制已关闭".into()))?;
        let queued_for = queued.elapsed();
        if queued_for >= Duration::from_millis(50) {
            rigili_monitor::monitor!("http", "{url} waited {queued_for:?} for a request slot");
        }

        let mut attempt = 1;
        loop {
            let slot_wait = self.wait_for_slot().await;
            let started = Instant::now();
            let request = request().build()?;
            let get = request.method() == Method::GET;
            let error = match self.http.execute(request).await {
                Ok(response) if response.status().is_success() => {
                    let status = response.status();
                    match read(response).await {
                        Ok(body) => {
                            rigili_monitor::monitor!(
                                "http",
                                "{url} {status} {} bytes in {:?} (attempt {attempt}, rate-limit wait {slot_wait:?})",
                                body.as_ref().len(),
                                started.elapsed()
                            );
                            return Ok(body);
                        }
                        Err(error) if !get => return Err(error.into()),
                        Err(error) => ApiError::from(error),
                    }
                }
                Ok(response) => ApiError::Status(response.status()),
                Err(error) => ApiError::from(error),
            };
            let retryable = if get {
                error.is_transient()
            } else {
                match &error {
                    ApiError::Http(e) => e.is_timeout() || e.is_connect(),
                    ApiError::Status(s) => {
                        s.is_server_error() || *s == StatusCode::TOO_MANY_REQUESTS
                    }
                    _ => false,
                }
            };
            rigili_monitor::monitor!(
                "http",
                "{url} failed in {:?}: {error} (attempt {attempt}/{limit})",
                started.elapsed()
            );
            if attempt >= limit || !retryable {
                return Err(error);
            }

            let delay = RETRY_DELAY * 2u32.pow(attempt as u32 - 1);
            attempt += 1;
            rigili_monitor::monitor!("http", "{url} retrying in {delay:?}");
            tokio::time::sleep(delay).await;
        }
    }

    async fn wait_for_slot(&self) -> Duration {
        let wait = {
            let mut next_slot = self.next_request.lock().await;
            let now = Instant::now();
            let wait = next_slot
                .map(|slot| slot.saturating_duration_since(now))
                .unwrap_or_default();
            *next_slot = Some(now.max(next_slot.unwrap_or(now)) + MIN_REQUEST_INTERVAL);
            wait
        };

        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        wait
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    code: i64,
    #[serde(default)]
    message: String,
    data: Option<T>,
    result: Option<T>,
}

fn parse_envelope<T>(body: &str) -> Result<T, ApiError>
where
    T: DeserializeOwned,
{
    let envelope: Envelope<T> = serde_json::from_str(body)?;
    if envelope.code != 0 {
        return Err(ApiError::Bilibili {
            code: envelope.code,
            message: envelope.message,
        });
    }
    envelope
        .data
        .or(envelope.result)
        .ok_or_else(|| ApiError::InvalidResponse("响应缺少 data".into()))
}

pub(crate) fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub(crate) fn login_required() -> ApiError {
    ApiError::Bilibili {
        code: -101,
        message: "账号未登录".into(),
    }
}

fn generate_dev_id() -> String {
    use std::{
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
    };

    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let counter = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let seed = nanos.wrapping_add(u128::from(counter) << 64);

    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    let high = hasher.finish();
    let mut hasher = DefaultHasher::new();
    (high, seed).hash(&mut hasher);
    let low = hasher.finish();

    let mut bytes = ((u128::from(high) << 64) | u128::from(low)).to_be_bytes();
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[derive(Deserialize)]
struct Fingerprint {
    #[serde(default)]
    data: Option<FingerprintData>,
}

#[derive(Deserialize)]
struct FingerprintData {
    #[serde(default)]
    b_3: String,
    #[serde(default)]
    b_4: String,
}

fn add_cookie(jar: &Jar, name: &str, value: &str) {
    let cookie = format!("{name}={value}; Domain=.bilibili.com; Path=/; Secure");
    let url = Url::parse(COOKIE_URL).expect("cookie url is a constant");
    jar.add_cookie_str(&cookie, &url);
}

fn lock_cookies(
    cookies: &std::sync::Mutex<BTreeMap<String, String>>,
) -> std::sync::MutexGuard<'_, BTreeMap<String, String>> {
    cookies
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlayUrl, Popular, Session, SpaceRelationStatus, VideoInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{collections::BTreeMap, fs, path::PathBuf};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const POPULAR_FIXTURE: &str = include_str!("../../fixtures/popular.json");
    const VIEW_FIXTURE: &str = include_str!("../../fixtures/view.json");
    const PLAYURL_FIXTURE: &str = include_str!("../../fixtures/playurl.json");
    const TRUNCATED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nxyz";
    const SUCCESS: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n42";

    type FixtureResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    async fn fixture<const N: usize>(
        responses: [&'static str; N],
    ) -> FixtureResult<(Client, String, Arc<AtomicUsize>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/test?w_rid=secret", listener.local_addr()?);
        let mut client = Client::with_data_dir(None)?;
        client.buvid.set(())?;
        client.http = HttpClient::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await?;
                let mut lines = BufReader::new(&mut socket).lines();
                while lines
                    .next_line()
                    .await?
                    .is_some_and(|line| !line.is_empty())
                {}
                count.fetch_add(1, Ordering::Relaxed);
                socket.write_all(response.as_bytes()).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        Ok((client, url, calls))
    }

    #[tokio::test]
    async fn get_retries_disconnects_before_and_after_headers() -> FixtureResult {
        let (client, url, calls) = fixture(["", TRUNCATED, SUCCESS]).await?;
        assert_eq!(client.get_raw::<u32>(&url).await?, 42);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        Ok(())
    }

    #[tokio::test]
    async fn status_and_body_failures_share_one_retry_limit() -> FixtureResult {
        let (client, url, calls) = fixture([
            "HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\n\r\n",
            TRUNCATED,
            TRUNCATED,
            SUCCESS,
        ])
        .await?;
        let error = client
            .get_bytes(&url)
            .await
            .err()
            .ok_or("unexpected success")?;
        assert!(error.is_transient(), "{error:?}");
        assert!(!error.to_string().contains("secret"));
        assert_eq!(calls.load(Ordering::Relaxed), RETRY_LIMIT);
        Ok(())
    }

    #[tokio::test]
    async fn get_does_not_retry_denied_or_invalid_responses() -> FixtureResult {
        for response in [
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"code\":-412}",
            SUCCESS,
        ] {
            let (client, url, calls) = fixture([response, SUCCESS]).await?;
            let error = client
                .get_json::<u32>(&url, &[])
                .await
                .err()
                .ok_or("unexpected success")?;
            assert!(!error.is_transient());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
        Ok(())
    }

    #[tokio::test]
    async fn post_does_not_repeat_after_a_partial_reply() -> FixtureResult {
        let (client, url, calls) = fixture([TRUNCATED, SUCCESS]).await?;
        assert!(client.post_form_ack(&url, &[]).await.is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        Ok(())
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rigili-client-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn session_cookies() -> BTreeMap<String, String> {
        BTreeMap::from([("SESSDATA".to_string(), "value".to_string())])
    }

    #[test]
    fn persists_and_clears_a_session() {
        let dir = temp_dir("session");
        let client = Client::with_data_dir(Some(dir.clone())).expect("client");

        client.set_cookies(session_cookies());
        client.save_session().expect("save session");
        assert_eq!(
            Session::load(&dir)
                .expect("load")
                .expect("session")
                .cookies(),
            &session_cookies()
        );

        let restored = Client::with_data_dir(Some(dir.clone())).expect("client");
        assert_eq!(restored.cookie_values(), session_cookies());

        let shared = restored.clone();
        restored.clear_session().expect("clear session");
        assert!(restored.cookie_values().is_empty());
        assert!(shared.jar_cookies().is_empty());
        assert!(Session::load(&dir).expect("load").is_none());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn logout_expires_all_stored_session_fields_but_not_the_device() {
        let client = Client::with_data_dir(None).expect("client");
        client.set_cookies(
            [
                "SESSDATA",
                "bili_jct",
                "DedeUserID",
                "extra",
                "buvid3",
                "buvid4",
            ]
            .map(|name| (name.to_owned(), "fixture".to_owned())),
        );
        client.clear_session().expect("clear session");
        assert!(!client.has_session());
        assert_eq!(
            client.jar_cookies().into_keys().collect::<Vec<_>>(),
            ["buvid3", "buvid4"]
        );
    }

    #[test]
    fn reads_cookies_back_from_the_jar() {
        let client = Client::with_data_dir(None).expect("client");
        client.set_cookies([("SESSDATA".to_string(), "value".to_string())]);
        assert_eq!(
            client.jar_cookies().get("SESSDATA").map(String::as_str),
            Some("value")
        );
    }

    #[test]
    fn clears_the_session_when_login_is_required() {
        let dir = temp_dir("login-required");
        Session::new(session_cookies())
            .save(&dir)
            .expect("save session");
        let client = Client::with_data_dir(Some(dir.clone())).expect("client");
        assert!(!client.cookie_values().is_empty());

        let error = client
            .parse::<Popular>(r#"{"code":-101,"message":"账号未登录"}"#)
            .expect_err("login required");
        assert!(error.is_login_required());
        assert!(client.cookie_values().is_empty());
        assert!(client.jar_cookies().is_empty());
        assert!(Session::load(&dir).expect("load").is_none());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exposes_account_cookies_and_a_stable_device_id() {
        let client = Client::with_data_dir(None).expect("client");
        assert!(matches!(
            client.csrf(),
            Err(ApiError::Bilibili { code: -101, .. })
        ));
        assert!(matches!(
            client.account_uid(),
            Err(ApiError::Bilibili { code: -101, .. })
        ));

        client.set_cookies([
            ("bili_jct".to_string(), "csrf".to_string()),
            ("DedeUserID".to_string(), "42".to_string()),
        ]);
        assert_eq!(client.csrf().expect("csrf"), "csrf");
        assert_eq!(client.account_uid().expect("uid"), 42);

        let dev_id = client.dev_id();
        assert_eq!(dev_id.len(), 36);
        let groups = dev_id.split('-').map(str::len).collect::<Vec<_>>();
        assert_eq!(groups, [8, 4, 4, 4, 12]);
        assert!(
            dev_id
                .chars()
                .all(|character| character.is_ascii_hexdigit() || character == '-')
        );
        assert_eq!(client.clone().dev_id(), dev_id);
    }

    #[test]
    fn treats_missing_optional_data_as_default() {
        let client = Client::with_data_dir(None).expect("client");
        let statuses: BTreeMap<String, SpaceRelationStatus> = client
            .parse_or_default(r#"{"code":0,"message":"0","ttl":1,"data":null}"#)
            .expect("empty statuses");
        assert!(statuses.is_empty());

        let statuses: BTreeMap<String, SpaceRelationStatus> = client
            .parse_or_default(r#"{"code":0,"data":{"2":{"mid":2,"attribute":6}}}"#)
            .expect("statuses");
        assert!(statuses["2"].is_followed());

        let error = client
            .parse_or_default::<BTreeMap<String, SpaceRelationStatus>>(
                r#"{"code":-101,"message":"账号未登录"}"#,
            )
            .expect_err("login required");
        assert!(error.is_login_required());
    }

    #[test]
    fn parses_api_fixtures() {
        let popular: Popular = parse_envelope(POPULAR_FIXTURE).expect("popular fixture");
        assert!(!popular.list.is_empty());
        assert_eq!(popular.list[0].bvid, "BV1TgWp6MEHJ");
        assert_eq!(popular.list[0].owner.name, "哔哩哔哩英雄联盟赛事");

        let info: VideoInfo = parse_envelope(VIEW_FIXTURE).expect("view fixture");
        assert_eq!(info.bvid, "BV1TgWp6MEHJ");
        assert_eq!(info.cid, 43_448_467_681);
        assert_eq!(info.pages.len(), 2);
        assert_eq!(info.pages[1].part, "第二局");

        let playurl: PlayUrl = parse_envelope(PLAYURL_FIXTURE).expect("playurl fixture");
        let dash = playurl.dash.as_ref().expect("dash");
        let video = dash.best_video().expect("video");
        let audio = dash.best_audio().expect("audio");
        assert_eq!(video.codecid, 7);
        assert_eq!((video.width, video.height), (852, 480));
        assert_eq!(audio.bandwidth, 196_608);
    }

    #[test]
    fn parses_dolby_and_flac_audio() {
        let playurl: PlayUrl = parse_envelope(
            r#"
            {
              "code": 0,
              "data": {
                "dash": {
                  "video": [],
                  "audio": null,
                  "dolby": {
                    "type": 2,
                    "audio": [
                      {
                        "id": 30250,
                        "baseUrl": "https://example.invalid/dolby.m4s",
                        "backupUrl": [],
                        "bandwidth": 1025174,
                        "codecs": "ec-3"
                      }
                    ]
                  },
                  "flac": {
                    "display": true,
                    "audio": {
                      "id": 30251,
                      "baseUrl": "https://example.invalid/hires.m4s",
                      "backupUrl": [],
                      "bandwidth": 1642465,
                      "codecs": "fLaC"
                    }
                  }
                }
              }
            }
            "#,
        )
        .expect("audio fixture");
        let dash = playurl.dash.expect("dash");
        assert!(dash.audio.is_empty());

        let dolby = dash.dolby.expect("dolby");
        assert_eq!(dolby.audio.len(), 1);
        assert_eq!(dolby.audio[0].id, 30250);
        assert_eq!(dolby.audio[0].codecs, "ec-3");

        let flac = dash.flac.expect("flac");
        assert!(flac.display);
        let flac_audio = flac.audio.expect("flac audio");
        assert_eq!(flac_audio.id, 30251);
        assert_eq!(flac_audio.bandwidth, 1_642_465);
    }

    #[test]
    fn surfaces_api_errors() {
        let risk = parse_envelope::<Popular>(r#"{"code":-352,"message":"风控校验失败"}"#)
            .expect_err("risk control response");
        assert!(risk.is_risk_control());

        let missing =
            parse_envelope::<Popular>(r#"{"code":0,"message":"0"}"#).expect_err("missing data");
        assert!(matches!(missing, ApiError::InvalidResponse(_)));
    }

    #[test]
    fn accepts_acknowledgements_without_data() {
        let client = Client::with_data_dir(None).expect("client");
        let empty = client
            .parse_ack(r#"{"code":0,"message":"0"}"#)
            .expect("acknowledgement");
        assert!(empty.is_none());
        let data = client
            .parse_ack(r#"{"code":0,"data":{"reply":{"rpid":42}}}"#)
            .expect("acknowledgement with reply");
        assert_eq!(data, Some(serde_json::json!({"reply": {"rpid": 42}})));

        let error = client
            .parse_ack(r#"{"code":-400,"message":"请求错误"}"#)
            .expect_err("api error");
        assert!(matches!(error, ApiError::Bilibili { code: -400, .. }));
    }
}

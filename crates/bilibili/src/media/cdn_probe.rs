use std::time::{Duration, Instant};

use reqwest::{
    Client, RequestBuilder, Response, Url,
    header::{ACCEPT_ENCODING, ORIGIN, RANGE, REFERER},
    redirect::Policy,
};

use crate::{ApiError, http::USER_AGENT};

/// Measures playback CDN latency without sending account cookies.
#[derive(Clone)]
pub struct CdnProbe {
    http: Client,
}

impl CdnProbe {
    pub fn new() -> Result<Self, ApiError> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .cookie_store(false)
            .referer(false)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() <= 2 && allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .pool_max_idle_per_host(1)
            .pool_idle_timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self { http })
    }

    pub fn host(url: &str) -> Option<String> {
        target(url)?.host_str().map(str::to_owned)
    }

    pub async fn measure(&self, url: &str) -> Result<Duration, &'static str> {
        let request = self.request(target(url).ok_or("无效地址")?);
        let start = Instant::now();
        let response = request.send().await.map_err(network_error)?;
        first_byte(response).await?;
        Ok(start.elapsed())
    }

    fn request(&self, url: Url) -> RequestBuilder {
        self.http
            .get(url)
            .header(REFERER, "https://www.bilibili.com/")
            .header(ORIGIN, "https://www.bilibili.com")
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, "bytes=0-0")
    }
}

fn target(url: &str) -> Option<Url> {
    Url::parse(url).ok().filter(allowed)
}

fn allowed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

fn network_error(error: reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "请求超时"
    } else {
        "网络错误"
    }
}

async fn first_byte(mut response: Response) -> Result<(), &'static str> {
    if !response.status().is_success() {
        return Err("HTTP 错误");
    }
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if !chunk.is_empty() {
            return Ok(());
        }
    }
    Err("空响应")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_hides_signed_paths_and_rejects_credentials() {
        for scheme in ["http", "https"] {
            let url = format!("{scheme}://CDN.invalid:8443/video.m4s?token=secret#fragment");
            assert_eq!(CdnProbe::host(&url).as_deref(), Some("cdn.invalid"));
        }
        for url in [
            "https://user@cdn.invalid/video",
            "http://:password@cdn.invalid/video",
            "ftp://cdn.invalid/file",
            "file:///tmp/file",
            "//cdn.invalid/file",
            "https://",
        ] {
            assert!(CdnProbe::host(url).is_none());
        }
    }

    #[test]
    fn requests_only_the_first_byte() -> Result<(), Box<dyn std::error::Error>> {
        let url = Url::parse("https://cdn.invalid/video.m4s?token=secret")?;
        let request = CdnProbe::new()?.request(url).build()?;
        let headers = request.headers();
        assert_eq!(headers[RANGE], "bytes=0-0");
        assert_eq!(headers[ACCEPT_ENCODING], "identity");
        assert_eq!(headers[REFERER], "https://www.bilibili.com/");
        assert_eq!(headers[ORIGIN], "https://www.bilibili.com");
        assert!(!headers.contains_key("cookie"));
        assert!(!headers.contains_key("authorization"));
        Ok(())
    }

    #[tokio::test]
    async fn requires_a_successful_body() -> Result<(), Box<dyn std::error::Error>> {
        use tokio_tungstenite::tungstenite::http;

        for (status, body, expected) in [
            (206, "x", Ok(())),
            (200, "range ignored", Ok(())),
            (204, "", Err("空响应")),
            (302, "signed location", Err("HTTP 错误")),
            (403, "secret error detail", Err("HTTP 错误")),
        ] {
            let response = http::Response::builder().status(status).body(body)?;
            assert_eq!(first_byte(response.into()).await, expected);
        }
        Ok(())
    }
}

use std::{collections::TryReserveError, time::Duration};

use reqwest::{Client, Url, header::REFERER, redirect::Policy};
use tokio::sync::Semaphore;

use crate::{ApiError, http::USER_AGENT};

const MAX_BYTES: usize = 512 * 1024;
const MAX_SPRITE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 2;

/// Cookie-free downloads from the public image CDN.
pub struct PublicImageClient {
    http: Client,
    slots: Semaphore,
}

impl PublicImageClient {
    pub const MAX_IN_FLIGHT: usize = 4;

    pub fn new() -> Result<Self, ApiError> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .cookie_store(false)
            .https_only(true)
            .referer(false)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() <= MAX_REDIRECTS && allowed(attempt.url()) {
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
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .pool_max_idle_per_host(1)
            .pool_idle_timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            http,
            slots: Semaphore::new(Self::MAX_IN_FLIGHT),
        })
    }

    /// Downloads a size-limited image, for example the result of [`crate::thumbnail`].
    pub async fn fetch(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        self.download(url, Some(MAX_BYTES)).await
    }

    /// Downloads a storyboard sheet of up to 2 MiB from the public CDN.
    pub async fn fetch_sprite(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        self.download(url, Some(MAX_SPRITE_BYTES)).await
    }

    /// Downloads an original comment image from the public CDN.
    pub async fn fetch_picture(&self, url: &str) -> Result<Vec<u8>, ApiError> {
        self.download(url, None).await
    }

    async fn download(&self, url: &str, limit: Option<usize>) -> Result<Vec<u8>, ApiError> {
        let url = Url::parse(url)
            .ok()
            .filter(allowed)
            .ok_or_else(|| ApiError::InvalidResponse("不支持的图片地址".into()))?;
        let _permit = self
            .slots
            .acquire()
            .await
            .map_err(|_| ApiError::InvalidResponse("图片请求队列已关闭".into()))?;
        let mut request = self
            .http
            .get(url)
            .header(REFERER, "https://www.bilibili.com/");
        if limit.is_none() {
            request = request.timeout(Duration::from_secs(30));
        }
        let mut response = request.send().await?;
        if !response.status().is_success() {
            return Err(ApiError::Status(response.status()));
        }
        let mut bytes = response_buffer(response.content_length(), limit)?;
        while let Some(chunk) = response.chunk().await? {
            append_chunk(&mut bytes, &chunk, limit)?;
        }
        Ok(bytes)
    }
}

fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && match url.host_str() {
            Some("i0.hdslb.com" | "i1.hdslb.com" | "i2.hdslb.com") => true,
            Some("bimp.hdslb.com") => ["/videoshotpvhdboss/", "/videoshot/"].iter().any(|prefix| {
                url.path()
                    .strip_prefix(prefix)
                    .is_some_and(|s| !s.is_empty())
            }),
            _ => false,
        }
}

fn too_large() -> ApiError {
    ApiError::InvalidResponse("图片超过大小限制".into())
}

fn allocation_failed(_: TryReserveError) -> ApiError {
    ApiError::InvalidResponse("无法为图片分配内存".into())
}

fn response_buffer(length: Option<u64>, limit: Option<usize>) -> Result<Vec<u8>, ApiError> {
    let mut bytes = Vec::new();
    if let (Some(length), Some(limit)) = (length, limit) {
        if length > limit as u64 {
            return Err(too_large());
        }
        bytes
            .try_reserve_exact(length as usize)
            .map_err(allocation_failed)?;
    }
    Ok(bytes)
}

fn append_chunk(bytes: &mut Vec<u8>, chunk: &[u8], limit: Option<usize>) -> Result<(), ApiError> {
    if limit.is_some_and(|max| bytes.len().saturating_add(chunk.len()) > max) {
        return Err(too_large());
    }
    bytes.try_reserve(chunk.len()).map_err(allocation_failed)?;
    bytes.extend_from_slice(chunk);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_image_queue_waits_for_a_slot() -> Result<(), Box<dyn std::error::Error>> {
        let client = PublicImageClient::new()?;
        let _occupied = client
            .slots
            .acquire_many(PublicImageClient::MAX_IN_FLIGHT as u32)
            .await?;
        let request = client.fetch("https://i0.hdslb.com/bfs/archive/test.jpg");
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        client.slots.close();
        assert!(matches!(request.await, Err(ApiError::InvalidResponse(_))));
        Ok(())
    }

    #[test]
    fn restricts_initial_and_redirect_targets() -> Result<(), Box<dyn std::error::Error>> {
        for url in ["//i1.hdslb.com/a", "http://i2.hdslb.com/b", "bfs/archive/c"] {
            assert!(allowed(&Url::parse(&crate::thumbnail(url, 320))?));
            assert!(allowed(&Url::parse(&crate::original_image(url))?));
        }
        for url in [
            "//bimp.hdslb.com/videoshotpvhdboss/a-0001.jpg",
            "//bimp.hdslb.com/videoshot/1.jpg",
            "//i0.hdslb.com/bfs/videoshot/1.jpg",
        ] {
            assert!(allowed(&Url::parse(&crate::sprite(url, 3200, 1800))?));
        }
        for url in [
            "http://i0.hdslb.com/a",
            "https://i0.hdslb.com.example.org/a",
            "https://i0.hdslb.com@localhost/a",
            "https://user:pass@i0.hdslb.com/a",
            "https://i0.hdslb.com:8443/a",
            "https://127.0.0.1/a",
            "https://bimp.hdslb.com/videoshot/",
            "https://bimp.hdslb.com/videoshot-extra/a.jpg",
            "https://bimp.hdslb.com/videoshot/../archive/a.jpg",
            "https://bimp.hdslb.com/archive/a.jpg?path=/videoshot/",
            "https://bimp.hdslb.com.example.org/videoshot/a.jpg",
            "http://bimp.hdslb.com/videoshot/a.jpg",
        ] {
            assert!(!allowed(&Url::parse(url)?));
        }
        Ok(())
    }

    #[test]
    fn limits_cover_and_sprite_headers_and_chunks_without_content_length() -> Result<(), ApiError> {
        for max in [MAX_BYTES, MAX_SPRITE_BYTES] {
            let limit = Some(max);
            assert!(response_buffer(Some(u64::MAX), limit).is_err());
            assert!(response_buffer(Some(max as u64 + 1), limit).is_err());
            let mut bytes = response_buffer(None, limit)?;
            bytes.resize(max - 1, 0);
            assert!(append_chunk(&mut bytes, &[1, 2], limit).is_err());
            append_chunk(&mut bytes, &[1], limit)?;
            assert!(append_chunk(&mut bytes, &[2], limit).is_err());
            assert_eq!(bytes.len(), max);
        }
        Ok(())
    }

    #[test]
    fn original_pictures_grow_past_eight_mib_without_trusting_the_header() -> Result<(), ApiError> {
        let mut bytes = response_buffer(Some(u64::MAX), None)?;
        assert_eq!(bytes.capacity(), 0);
        bytes.resize(8 * 1024 * 1024, 0);
        append_chunk(&mut bytes, &[1, 2], None)?;
        assert!(bytes.ends_with(&[1, 2]));
        Ok(())
    }
}

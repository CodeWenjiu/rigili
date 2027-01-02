use std::{
    error::Error as _,
    io::{self, ErrorKind},
};

use reqwest::{Error as ReqwestError, StatusCode};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ApiError {
    #[error("网络请求失败：{0}")]
    Http(#[source] ReqwestError),
    #[error("响应解析失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("B 站接口错误 {code}：{message}")]
    Bilibili { code: i64, message: String },
    #[error("HTTP 状态错误：{0}")]
    Status(StatusCode),
    #[error("响应格式异常：{0}")]
    InvalidResponse(String),
    #[error("实时连接失败：{0}")]
    Live(String),
}

impl ApiError {
    pub fn is_transient(&self) -> bool {
        let temporary = |status: StatusCode| matches!(status.as_u16(), 408 | 429 | 500..=599);
        match self {
            Self::Status(status) => temporary(*status),
            Self::Http(error) if error.is_timeout() => true,
            Self::Http(error) if error.is_decode() => {
                // reqwest wraps an interrupted response body in a decode error.
                std::iter::successors(error.source(), |&e| e.source())
                    .filter_map(|cause| cause.downcast_ref::<io::Error>())
                    .any(|cause| {
                        matches!(
                            cause.kind(),
                            ErrorKind::ConnectionAborted
                                | ErrorKind::ConnectionReset
                                | ErrorKind::BrokenPipe
                                | ErrorKind::UnexpectedEof
                        )
                    })
            }
            Self::Http(error) => {
                error.is_request()
                    || error.is_connect()
                    || error.is_body()
                    || error.status().is_some_and(temporary)
            }
            _ => false,
        }
    }

    pub fn is_login_required(&self) -> bool {
        matches!(self, Self::Bilibili { code: -101, .. })
    }

    pub fn is_risk_control(&self) -> bool {
        matches!(
            self,
            Self::Bilibili {
                code: -352 | -412,
                ..
            }
        ) || matches!(self, Self::Status(status) if status.as_u16() == 412)
    }

    pub fn is_captcha_required(&self) -> bool {
        matches!(self, Self::Bilibili { code: -401, .. })
    }
}

impl From<ReqwestError> for ApiError {
    fn from(error: ReqwestError) -> Self {
        Self::Http(error.without_url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_errors_exclude_permanent_failures() -> Result<(), Box<dyn std::error::Error>> {
        for status in [408, 429, 500, 502, 503, 599] {
            assert!(ApiError::Status(StatusCode::from_u16(status)?).is_transient());
        }
        for status in [400, 401, 403, 404, 410, 412, 416] {
            assert!(!ApiError::Status(StatusCode::from_u16(status)?).is_transient());
        }
        for code in [-101, -352, -401, -412, -500] {
            assert!(
                !ApiError::Bilibili {
                    code,
                    message: String::new()
                }
                .is_transient()
            );
        }
        assert!(!ApiError::InvalidResponse(String::new()).is_transient());
        assert!(!ApiError::Live(String::new()).is_transient());
        let invalid = reqwest::Client::builder()
            .build()?
            .get("://invalid")
            .build()
            .err()
            .ok_or("invalid URL accepted")?;
        assert!(!ApiError::from(invalid).is_transient());
        Ok(())
    }
}

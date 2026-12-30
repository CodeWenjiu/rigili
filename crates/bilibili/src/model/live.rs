use serde::{Deserialize, Deserializer};

use super::null_or_default;
use crate::{ApiError, DanmakuMode, normalize_url};

#[derive(Clone, Debug, PartialEq)]
pub struct LiveDanmaku {
    pub text: String,
    pub mode: DanmakuMode,
    pub font_size: u8,
    pub color: u32,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct LiveRoom {
    #[serde(default)]
    pub roomid: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub uname: String,
    #[serde(default)]
    pub online: u64,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub system_cover: String,
    #[serde(default)]
    pub area_name: String,
    #[serde(default)]
    pub face: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveQuality {
    pub qn: u32,
    pub label: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct LivePlayback {
    /// The quality selected by the server, or zero when it did not report one.
    pub current_qn: u32,
    pub qualities: Vec<LiveQuality>,
    /// Primary address followed by alternate CDNs for the same rendition.
    pub urls: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct LivePlayUrl {
    #[serde(deserialize_with = "quality_number")]
    current_qn: u32,
    #[serde(deserialize_with = "quality_number")]
    current_quality: u32,
    #[serde(deserialize_with = "null_or_default")]
    accept_quality: Vec<QualityNumber>,
    #[serde(deserialize_with = "null_or_default")]
    quality_description: Vec<QualityDescription>,
    #[serde(deserialize_with = "null_or_default")]
    durl: Vec<LiveStream>,
}

#[derive(Deserialize)]
struct QualityNumber(#[serde(deserialize_with = "quality_number")] u32);

fn quality_number<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(match value {
        serde_json::Value::String(s) => s.trim().parse().unwrap_or_default(),
        _ => value
            .as_u64()
            .and_then(|n| n.try_into().ok())
            .unwrap_or_default(),
    })
}

#[derive(Deserialize)]
struct QualityDescription {
    #[serde(default, deserialize_with = "quality_number")]
    qn: u32,
    #[serde(default, deserialize_with = "null_or_default")]
    desc: String,
}

#[derive(Deserialize)]
struct LiveStream {
    #[serde(default, deserialize_with = "null_or_default")]
    url: String,
}

fn quality_label(qn: u32) -> String {
    match qn {
        2 | 80 => "流畅",
        3 | 150 => "高清",
        250 => "超清",
        400 => "蓝光",
        4 | 10000 => "原画",
        20000 => "4K",
        25000 => "默认",
        30000 => "杜比",
        _ => return format!("画质 {qn}"),
    }
    .to_owned()
}

impl LivePlayUrl {
    pub(crate) fn playback(self) -> Result<LivePlayback, ApiError> {
        let mut urls = Vec::new();
        for stream in self.durl {
            let url = normalize_url(stream.url.trim());
            if reqwest::Url::parse(&url)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
                && !urls.contains(&url)
            {
                urls.push(url);
            }
        }
        if urls.is_empty() {
            return Err(ApiError::InvalidResponse(
                "该直播间没有可用的播放地址".into(),
            ));
        }
        let mut available: Vec<_> = self
            .accept_quality
            .into_iter()
            .map(|n| n.0)
            .filter(|&qn| qn != 0)
            .collect();
        // A legacy accept_quality list can accompany a more precise set of modern qn tiers.
        let modern_descriptions = self.current_qn > 4
            && self
                .quality_description
                .iter()
                .any(|d| d.qn == self.current_qn)
            && available.iter().all(|&qn| matches!(qn, 2..=4));
        if available.is_empty() || modern_descriptions {
            available = self
                .quality_description
                .iter()
                .map(|d| d.qn)
                .filter(|&qn| qn != 0 && (!modern_descriptions || qn > 4))
                .collect();
        }
        let mut current_qn = if self.current_qn == 0
            || (!available.contains(&self.current_qn) && available.contains(&self.current_quality))
        {
            self.current_quality
        } else {
            self.current_qn
        };
        available.push(current_qn);
        let mut qualities = Vec::new();
        for qn in available {
            if qn == 0 || qualities.iter().any(|q: &LiveQuality| q.qn == qn) {
                continue;
            }
            let label = self
                .quality_description
                .iter()
                .find(|d| d.qn == qn && !d.desc.trim().is_empty())
                .map_or_else(|| quality_label(qn), |d| d.desc.trim().to_owned());
            qualities.push(LiveQuality { qn, label });
        }
        if current_qn == 0
            && let [only] = qualities.as_slice()
        {
            current_qn = only.qn;
        }
        Ok(LivePlayback {
            current_qn,
            qualities,
            urls,
        })
    }
}

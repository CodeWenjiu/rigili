use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use gpui_kit::*;
use rigili_bilibili::store;
use serde::{Deserialize, Serialize};

use crate::request::AudioKind;

const FILE_NAME: &str = "playback.json";
const DEFAULT_SCROLL_SECONDS: f64 = 8.0;
const DEFAULT_AREA_RATIO: f32 = 0.72;
const DEFAULT_SUBTITLE_X: f32 = 0.5;
const DEFAULT_SUBTITLE_Y: f32 = 0.8;
pub(crate) const DEFAULT_VOLUME: f64 = 100.0;
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
const RESUME_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ResumePoint {
    pub(crate) position: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct DanmakuSettings {
    pub(crate) enabled: bool,
    pub(crate) opacity: f32,
    pub(crate) font_scale: f32,
    pub(crate) scroll_seconds: f64,
    pub(crate) area_ratio: f32,
}

impl Default for DanmakuSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            opacity: 1.0,
            font_scale: 1.0,
            scroll_seconds: DEFAULT_SCROLL_SECONDS,
            area_ratio: DEFAULT_AREA_RATIO,
        }
    }
}

impl DanmakuSettings {
    fn sanitize(&mut self) {
        self.opacity = finite_or(self.opacity, 1.0).clamp(0.05, 1.0);
        self.font_scale = finite_or(self.font_scale, 1.0).clamp(0.5, 2.0);
        if !self.scroll_seconds.is_finite() {
            self.scroll_seconds = DEFAULT_SCROLL_SECONDS;
        }
        self.scroll_seconds = self.scroll_seconds.clamp(2.0, 30.0);
        self.area_ratio = finite_or(self.area_ratio, DEFAULT_AREA_RATIO).clamp(0.1, 1.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SubtitleSettings {
    pub(crate) enabled: bool,
    /// Horizontal center of the subtitle box, as a fraction of the video width.
    pub(crate) x: f32,
    /// Top edge of the subtitle box, as a fraction of the video height.
    pub(crate) y: f32,
}

impl Default for SubtitleSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            x: DEFAULT_SUBTITLE_X,
            y: DEFAULT_SUBTITLE_Y,
        }
    }
}

impl SubtitleSettings {
    fn sanitize(&mut self) {
        self.x = finite_or(self.x, DEFAULT_SUBTITLE_X).clamp(0.0, 1.0);
        self.y = finite_or(self.y, DEFAULT_SUBTITLE_Y).clamp(0.0, 1.0);
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct PlaybackSettings {
    pub(crate) danmaku: DanmakuSettings,
    pub(crate) subtitle: SubtitleSettings,
    pub(crate) speed: f64,
    pub(crate) preferred_quality: Option<u32>,
    pub(crate) preferred_audio: AudioKind,
    pub(crate) last_cids: HashMap<String, u64>,
    pub(crate) resume: HashMap<String, ResumePoint>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    save_generation: u64,
    #[serde(skip)]
    dir: Option<PathBuf>,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            danmaku: DanmakuSettings::default(),
            subtitle: SubtitleSettings::default(),
            speed: 1.0,
            preferred_quality: None,
            preferred_audio: AudioKind::Regular,
            last_cids: HashMap::new(),
            resume: HashMap::new(),
            dirty: false,
            save_generation: 0,
            dir: None,
        }
    }
}

impl Global for PlaybackSettings {}

pub fn init(cx: &mut App) {
    cx.set_global(load());
    cx.on_app_quit(|cx| {
        if let Some(settings) = cx.try_global::<PlaybackSettings>()
            && settings.dirty
            && let Err(error) = settings.save()
        {
            eprintln!("failed to save playback settings: {error}");
        }
        async {}
    })
    .detach();
}

pub(crate) fn current(cx: &App) -> PlaybackSettings {
    cx.try_global::<PlaybackSettings>()
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn update(cx: &mut App, update: impl FnOnce(&mut PlaybackSettings)) {
    if !cx.has_global::<PlaybackSettings>() {
        return;
    }
    let generation = cx.update_global::<PlaybackSettings, _>(|settings, _| {
        update(settings);
        settings.normalize();
        settings.dirty = true;
        settings.save_generation = settings.save_generation.wrapping_add(1);
        settings.save_generation
    });
    schedule_save(cx, generation);
}

fn schedule_save(cx: &mut App, generation: u64) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(SAVE_DEBOUNCE).await;
        cx.update(|cx| {
            let pending = cx
                .try_global::<PlaybackSettings>()
                .is_some_and(|settings| settings.dirty && settings.save_generation == generation);
            if !pending {
                return;
            }
            let saved = cx.global::<PlaybackSettings>().save();
            match saved {
                Ok(()) => cx.update_global::<PlaybackSettings, _>(|settings, _| {
                    settings.dirty = false;
                }),
                Err(error) => eprintln!("failed to save playback settings: {error}"),
            }
        });
    })
    .detach();
}

fn load() -> PlaybackSettings {
    match store::data_dir() {
        Some(dir) => PlaybackSettings::load_from(&dir),
        None => PlaybackSettings::default(),
    }
}

impl PlaybackSettings {
    fn normalize(&mut self) {
        self.danmaku.sanitize();
        self.subtitle.sanitize();
        if self.speed.is_finite() {
            self.speed = self.speed.clamp(0.25, 4.0);
        } else {
            self.speed = 1.0;
        }
        self.last_cids.retain(|_, cid| *cid != 0);
        self.resume.retain(|_, point| point.position > 0);
    }

    pub(crate) fn last_cid(&self, bvid: &str) -> Option<u64> {
        self.last_cids.get(bvid).copied()
    }

    pub(crate) fn remember_cid(&mut self, bvid: &str, cid: u64) {
        if cid == 0 {
            return;
        }
        if !self.last_cids.contains_key(bvid) {
            self.trim_cids();
        }
        self.last_cids.insert(bvid.to_owned(), cid);
    }

    pub(crate) fn has_resume(&self, bvid: &str) -> bool {
        self.last_cids.contains_key(bvid)
    }

    pub(crate) fn resume_point(&self, bvid: &str, cid: u64) -> Option<f64> {
        self.resume
            .get(&resume_key(bvid, cid))
            .map(|point| point.position as f64)
    }

    pub(crate) fn remember_point(&mut self, bvid: &str, cid: u64, position: u64) {
        if position == 0 {
            return;
        }
        let key = resume_key(bvid, cid);
        if !self.resume.contains_key(&key) {
            self.trim_resume();
        }
        self.resume.insert(key, ResumePoint { position });
        self.remember_cid(bvid, cid);
    }

    fn trim_cids(&mut self) {
        while self.last_cids.len() >= RESUME_LIMIT {
            let Some(key) = self.last_cids.keys().next().cloned() else {
                break;
            };
            self.last_cids.remove(&key);
        }
    }

    fn trim_resume(&mut self) {
        while self.resume.len() >= RESUME_LIMIT {
            let Some(key) = self.resume.keys().next().cloned() else {
                break;
            };
            self.resume.remove(&key);
        }
    }

    fn load_from(dir: &Path) -> Self {
        match store::load_json::<Self>(dir, FILE_NAME) {
            Ok(Some(mut settings)) => {
                settings.dir = Some(dir.to_owned());
                settings.normalize();
                settings
            }
            _ => Self {
                dir: Some(dir.to_owned()),
                ..Self::default()
            },
        }
    }

    fn save(&self) -> Result<(), store::Error> {
        match &self.dir {
            Some(dir) => self.save_to(dir),
            None => Ok(()),
        }
    }

    fn save_to(&self, dir: &Path) -> Result<(), store::Error> {
        store::save_private(dir, FILE_NAME, self)
    }
}

fn resume_key(bvid: &str, cid: u64) -> String {
    format!("{bvid}/{cid}")
}

fn finite_or(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use gpui_kit::TestAppContext;

    use super::{
        DanmakuSettings, FILE_NAME, PlaybackSettings, SAVE_DEBOUNCE, SubtitleSettings, update,
    };
    use crate::request::AudioKind;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rigili-playback-settings-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn round_trips_through_the_settings_file() {
        let dir = temp_dir("roundtrip");
        let settings = PlaybackSettings {
            danmaku: DanmakuSettings {
                enabled: false,
                opacity: 0.5,
                font_scale: 1.25,
                scroll_seconds: 5.0,
                area_ratio: 1.0,
            },
            subtitle: SubtitleSettings {
                enabled: true,
                x: 0.3,
                y: 0.7,
            },
            speed: 2.0,
            preferred_quality: Some(80),
            preferred_audio: AudioKind::Dolby,
            last_cids: Default::default(),
            resume: Default::default(),
            dirty: false,
            save_generation: 0,
            dir: Some(dir.clone()),
        };
        settings.save_to(&dir).expect("save");

        assert_eq!(PlaybackSettings::load_from(&dir), settings);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remembers_the_last_part_and_its_position() {
        let mut settings = PlaybackSettings::default();
        assert!(!settings.has_resume("BV1"));
        settings.remember_cid("BV1", 10);
        assert_eq!(settings.last_cid("BV1"), Some(10));
        assert!(settings.has_resume("BV1"));
        assert_eq!(settings.resume_point("BV1", 10), None);

        settings.remember_point("BV1", 10, 42);
        assert_eq!(settings.resume_point("BV1", 10), Some(42.0));
        assert_eq!(settings.resume_point("BV1", 11), None);
    }

    #[test]
    fn clamps_invalid_values() {
        let dir = temp_dir("invalid");
        fs::write(
            dir.join(super::FILE_NAME),
            r#"{"danmaku":{"opacity":4.0,"font_scale":0.1},"speed":12.0,"volume":140.0}"#,
        )
        .expect("write");

        let loaded = PlaybackSettings::load_from(&dir);
        assert_eq!(loaded.danmaku.opacity, 1.0);
        assert_eq!(loaded.danmaku.font_scale, 0.5);
        assert_eq!(loaded.speed, 4.0);
        assert_eq!(loaded.subtitle.x, 0.5);
        assert_eq!(loaded.subtitle.y, 0.8);

        let mut subtitles = SubtitleSettings {
            x: f32::NAN,
            y: 2.0,
            ..SubtitleSettings::default()
        };
        subtitles.sanitize();
        assert_eq!(subtitles.x, 0.5);
        assert_eq!(subtitles.y, 1.0);

        let mut danmaku = DanmakuSettings {
            scroll_seconds: f64::NAN,
            ..DanmakuSettings::default()
        };
        danmaku.sanitize();
        assert_eq!(danmaku.scroll_seconds, 8.0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ignores_the_volume_and_mute_of_older_files() {
        let dir = temp_dir("legacy-volume");
        fs::write(dir.join(super::FILE_NAME), r#"{"volume":42.0,"mute":true}"#).expect("write");

        let loaded = PlaybackSettings::load_from(&dir);
        assert_eq!(
            loaded,
            PlaybackSettings {
                dir: Some(dir.clone()),
                ..PlaybackSettings::default()
            }
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ignores_corrupt_files() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join(super::FILE_NAME), "{not json").expect("write");
        assert_eq!(
            PlaybackSettings::load_from(&dir),
            PlaybackSettings {
                dir: Some(dir.clone()),
                ..PlaybackSettings::default()
            }
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[gpui_kit::test]
    fn saves_once_after_changes_settle(cx: &mut TestAppContext) {
        let dir = temp_dir("debounce");
        cx.update(|cx| {
            cx.set_global(PlaybackSettings {
                dir: Some(dir.clone()),
                ..PlaybackSettings::default()
            });
            update(cx, |settings| settings.speed = 2.0);
            update(cx, |settings| settings.preferred_quality = Some(80));
        });

        assert!(!dir.join(FILE_NAME).exists(), "nothing before the delay");

        cx.background_executor
            .advance_clock(SAVE_DEBOUNCE + Duration::from_millis(1));
        cx.run_until_parked();

        let loaded = PlaybackSettings::load_from(&dir);
        assert_eq!(loaded.speed, 2.0);
        assert_eq!(loaded.preferred_quality, Some(80));
        cx.update(|cx| assert!(!cx.global::<PlaybackSettings>().dirty));
        fs::remove_dir_all(&dir).ok();
    }
}

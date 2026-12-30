use crate::{Target, source::Source};
use cpui::Ui;
use rigili_bilibili::store;
use rigili_player::{PlaybackPhase, PlayerStatus};
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) type Settings = Map<String, Value>;

fn read_settings(dir: &Path, name: &str) -> anyhow::Result<Settings> {
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::new()),
        Err(error) => Err(error.into()),
    }
}

#[derive(Default)]
struct Pending {
    running: bool,
    fields: Settings,
}

pub(crate) struct Writer {
    name: &'static str,
    dir: PathBuf,
    pending: Mutex<Pending>,
}

impl Writer {
    pub(crate) fn load(name: &'static str) -> (Settings, Option<Arc<Self>>) {
        let Some(dir) = store::data_dir() else {
            return (Settings::new(), None);
        };
        let Ok(fields) = read_settings(&dir, name) else {
            eprintln!("无法读取 {name}，本次仅在内存中保存");
            return (Settings::new(), None);
        };
        (
            fields,
            Some(Arc::new(Self {
                name,
                dir,
                pending: Mutex::default(),
            })),
        )
    }

    pub(crate) fn enqueue(self: &Arc<Self>, fields: Settings) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.fields.extend(fields);
        if pending.running {
            return;
        }
        pending.running = true;
        drop(pending);
        let writer = Arc::clone(self);
        tokio::task::spawn_blocking(move || writer.drain());
    }

    fn drain(&self) {
        loop {
            let fields = {
                let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                if pending.fields.is_empty() {
                    pending.running = false;
                    return;
                }
                std::mem::take(&mut pending.fields)
            };
            if self.save(fields).is_err() {
                eprintln!("无法保存偏好设置：{}", self.name);
            }
        }
    }

    fn save(&self, fields: Settings) -> anyhow::Result<()> {
        // Other clients may have edited unrelated settings since startup.
        let mut settings = read_settings(&self.dir, self.name)?;
        settings.extend(fields);
        store::save_private(&self.dir, self.name, &settings)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Style {
    pub(crate) opacity: f32,
    pub(crate) font_scale: f32,
    pub(crate) scroll_seconds: f64,
    pub(crate) area_ratio: f32,
    pub(crate) x: f32,
    pub(crate) y: f32,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            opacity: 1.,
            font_scale: 1.,
            scroll_seconds: 8.,
            area_ratio: 0.72,
            x: 0.5,
            y: 0.8,
        }
    }
}

impl Style {
    pub(crate) fn danmaku_presets(&mut self, ui: &mut Ui<'_>) {
        let percentage = |value: f32| format!("{:.0}%", value * 100.);
        presets(
            ui,
            "不透明度",
            &mut self.opacity,
            &[(1., "100%"), (0.75, "75%"), (0.5, "50%"), (0.25, "25%")],
            percentage,
        );
        presets(
            ui,
            "字号",
            &mut self.font_scale,
            &[(0.8, "小"), (1., "标准"), (1.25, "大"), (1.5, "特大")],
            percentage,
        );
        presets(
            ui,
            "滚动速度",
            &mut self.scroll_seconds,
            &[(12., "慢"), (8., "标准"), (5., "快")],
            |value| format!("{value:.1} 秒"),
        );
        presets(
            ui,
            "显示区域",
            &mut self.area_ratio,
            &[(0.25, "1/4"), (0.5, "1/2"), (0.75, "3/4"), (1., "满屏")],
            percentage,
        );
    }

    pub(crate) fn danmaku_sliders(&mut self, ui: &mut Ui<'_>) {
        percent(ui, "不透明度", &mut self.opacity, 5., 100.);
        percent(ui, "字号", &mut self.font_scale, 50., 200.);
        ui.text(format_args!(
            "滚动速度 · 横穿屏幕 {:.1} 秒",
            self.scroll_seconds
        ))
        .text_sm();
        ui.slider(&mut self.scroll_seconds, 2.0..=30.0)
            .w_fill()
            .aria_label("滚动时长");
        percent(ui, "显示区域", &mut self.area_ratio, 10., 100.);
        if ui.button("恢复默认样式").small().ghost().clicked() {
            *self = Self {
                x: self.x,
                y: self.y,
                ..Self::default()
            };
            ui.request_repaint();
        }
    }

    pub(crate) fn subtitle_position(&mut self, ui: &mut Ui<'_>) {
        percent(ui, "水平位置", &mut self.x, 0., 100.);
        percent(ui, "垂直位置", &mut self.y, 0., 100.);
        if ui.button("恢复默认位置").small().ghost().clicked() {
            let default = Self::default();
            (self.x, self.y) = (default.x, default.y);
            ui.request_repaint();
        }
    }
}

fn presets<T: Copy + PartialEq>(
    ui: &mut Ui<'_>,
    title: &str,
    value: &mut T,
    options: &[(T, &str)],
    custom: impl FnOnce(T) -> String,
) {
    ui.column().w_fill().gap(4).children(|ui| {
        ui.row().w_fill().items_center().children(|ui| {
            ui.text(title).text_sm().muted();
            if !options.iter().any(|(v, _)| v == value) {
                ui.spacer();
                ui.text(custom(*value)).text_sm().muted();
            }
        });
        if ui
            .radio_group(value)
            .horizontal()
            .aria_label(title)
            .children(|group| {
                for &(v, label) in options {
                    group.item(v, label);
                }
            })
        {
            ui.request_repaint();
        }
    });
}

fn percent(ui: &mut Ui<'_>, label: &str, value: &mut f32, min: f64, max: f64) {
    let mut n = f64::from(*value) * 100.;
    ui.text(format!("{label}  {n:.0}%"))
        .text_sm()
        .tabular_nums(true);
    if ui
        .slider(&mut n, min..=max)
        .w_fill()
        .aria_label(label)
        .changed()
    {
        *value = (n / 100.) as f32;
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Controls {
    pub(crate) style: Style,
    pub(crate) speed: f64,
    pub(crate) quality: Option<u32>,
    pub(crate) live_quality: Option<u32>,
    pub(crate) audio: Option<&'static str>,
    pub(crate) danmaku: bool,
    pub(crate) subtitles: bool,
}

impl Controls {
    fn read(fields: &Settings) -> Self {
        let dm = fields.get("danmaku").unwrap_or(&Value::Null);
        let sub = fields.get("subtitle").unwrap_or(&Value::Null);
        let default = Style::default();
        let number = |v: &Value, fallback: f32, lo: f32, hi: f32| {
            v.as_f64().map_or(fallback, |n| (n as f32).clamp(lo, hi))
        };
        let quality = |key: &str| {
            fields
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|q| u32::try_from(q).ok())
                .filter(|q| *q > 0)
        };
        Self {
            style: Style {
                opacity: number(&dm["opacity"], default.opacity, 0.05, 1.),
                font_scale: number(&dm["font_scale"], default.font_scale, 0.5, 2.),
                scroll_seconds: dm["scroll_seconds"]
                    .as_f64()
                    .unwrap_or(default.scroll_seconds)
                    .clamp(2., 30.),
                area_ratio: number(&dm["area_ratio"], default.area_ratio, 0.1, 1.),
                x: number(&sub["x"], default.x, 0., 1.),
                y: number(&sub["y"], default.y, 0., 1.),
            },
            speed: fields
                .get("speed")
                .and_then(Value::as_f64)
                .unwrap_or(1.)
                .clamp(0.25, 4.),
            quality: quality("preferred_quality"),
            live_quality: quality("preferred_live_quality"),
            audio: ["regular", "dolby", "flac"]
                .into_iter()
                .find(|&name| fields.get("preferred_audio").and_then(Value::as_str) == Some(name)),
            danmaku: dm["enabled"].as_bool().unwrap_or(true),
            subtitles: sub["enabled"].as_bool().unwrap_or(false),
        }
    }
}

const LIMIT: usize = 512;

pub(crate) struct Preferences {
    pub(crate) controls: Controls,
    saved: Controls,
    fields: Settings,
    writer: Option<Arc<Writer>>,
    changed: Option<Instant>,
    checkpoint: Option<Instant>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self::new(Settings::new(), None)
    }
}

impl Preferences {
    pub(crate) fn load() -> Self {
        let (fields, writer) = Writer::load("playback.json");
        Self::new(fields, writer)
    }

    fn new(fields: Settings, writer: Option<Arc<Writer>>) -> Self {
        let controls = Controls::read(&fields);
        Self {
            controls,
            saved: controls,
            fields,
            writer,
            changed: None,
            checkpoint: None,
        }
    }

    pub(crate) fn last_cid(&self, bvid: &str) -> Option<u64> {
        self.fields
            .get("last_cids")?
            .get(bvid)?
            .as_u64()
            .filter(|id| *id != 0)
    }

    pub(crate) fn start(&self, source: &Source, target: &Target) -> Option<f64> {
        if matches!(target, Target::Video { start: Some(_), .. })
            || self.last_cid(&source.bvid).is_none()
        {
            return source.start;
        }
        let key = format!("{}/{}", source.bvid, source.cid);
        let seconds = self
            .fields
            .get("resume")?
            .get(key)?
            .get("position")?
            .as_u64()? as f64;
        (seconds >= 3. && seconds < source.duration - 10.).then_some(seconds)
    }

    pub(crate) fn remember(&mut self, source: &Source, status: &PlayerStatus, force: bool) {
        if !force
            && self
                .checkpoint
                .is_some_and(|at| at.elapsed() < Duration::from_secs(10))
        {
            return;
        }
        if source.duration <= 0.
            || source.bvid.is_empty()
            || source.cid == 0
            || !matches!(status.phase, PlaybackPhase::Playing | PlaybackPhase::Ended)
            || !status.time_pos.is_finite()
            || status.time_pos < 1.
        {
            return;
        }
        self.checkpoint = Some(Instant::now());
        let mut changes = Settings::new();
        let key = format!("{}/{}", source.bvid, source.cid);
        let position = if status.phase == PlaybackPhase::Ended {
            source.duration
        } else {
            status.time_pos
        } as u64;
        for (name, key, value) in [
            ("last_cids", source.bvid.clone(), json!(source.cid)),
            ("resume", key, json!({"position":position})),
        ] {
            let Some(map) = self
                .fields
                .entry(name)
                .or_insert_with(|| json!({}))
                .as_object_mut()
            else {
                continue;
            };
            if map.get(&key) == Some(&value) {
                continue;
            }
            map.insert(key.clone(), value);
            while map.len() > LIMIT {
                let Some(old) = map.keys().find(|k| **k != key).cloned() else {
                    break;
                };
                map.remove(&old);
            }
            changes.insert(name.into(), Value::Object(map.clone()));
        }
        if let Some(writer) = &self.writer
            && !changes.is_empty()
        {
            writer.enqueue(changes);
        }
    }

    pub(crate) fn tick(&mut self, ui: &mut Ui<'_>) {
        if self.controls == self.saved {
            self.changed = None;
            return;
        }
        let elapsed = self.changed.get_or_insert_with(Instant::now).elapsed();
        if let Some(wait) = Duration::from_millis(500).checked_sub(elapsed) {
            ui.request_repaint_after(wait);
        } else {
            self.flush();
        }
    }

    pub(crate) fn flush(&mut self) {
        self.checkpoint = None;
        self.changed = None;
        let c = self.controls;
        if self.saved == c {
            return;
        }
        let old = std::mem::replace(&mut self.saved, c);
        let mut changes = Settings::new();
        if old.speed != c.speed {
            changes.insert("speed".into(), json!(c.speed));
        }
        if old.quality != c.quality {
            changes.insert("preferred_quality".into(), json!(c.quality));
        }
        if old.live_quality != c.live_quality {
            changes.insert("preferred_live_quality".into(), json!(c.live_quality));
        }
        if old.audio != c.audio {
            changes.insert("preferred_audio".into(), json!(c.audio));
        }
        let style = c.style;
        if old.danmaku != c.danmaku || old.subtitles != c.subtitles || old.style != style {
            for (key, values) in [
                (
                    "danmaku",
                    json!({"enabled":c.danmaku,"opacity":style.opacity,"font_scale":style.font_scale,"scroll_seconds":style.scroll_seconds,"area_ratio":style.area_ratio}),
                ),
                (
                    "subtitle",
                    json!({"enabled":c.subtitles,"x":style.x,"y":style.y}),
                ),
            ] {
                let mut section = self
                    .fields
                    .get(key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                if let Value::Object(values) = values {
                    section.extend(values);
                }
                changes.insert(key.into(), Value::Object(section));
            }
        }
        if let Some(writer) = &self.writer {
            writer.enqueue(changes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resetting_danmaku_preserves_subtitle_position() -> anyhow::Result<()> {
        struct Panel(Style);
        impl cpui::App for Panel {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column()
                    .w_fill()
                    .gap(6)
                    .children(|ui| self.0.danmaku_sliders(ui));
            }
        }
        let mut panel = Panel(Style {
            opacity: 0.25,
            x: 0.3,
            y: 0.9,
            ..Style::default()
        });
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(210., 420., 1.)?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut panel, "恢复默认样式")?;
        assert_eq!(
            panel.0,
            Style {
                x: 0.3,
                y: 0.9,
                ..Style::default()
            }
        );
        Ok(())
    }

    #[test]
    fn live_quality_is_independent_of_video_quality() {
        let mut fields = Settings::new();
        fields.insert("preferred_quality".into(), json!(80));
        fields.insert("preferred_live_quality".into(), json!(400));
        let controls = Preferences::new(fields, None).controls;
        assert_eq!(controls.quality, Some(80));
        assert_eq!(controls.live_quality, Some(400));
    }

    #[test]
    fn legacy_settings_and_explicit_start() {
        let Value::Object(fields) = json!({"danmaku":{"opacity":-1,"enabled":false},"subtitle":{"enabled":true,"x":3},"speed":1.75,"preferred_audio":"dolby","preferred_quality":80,"last_cids":{"BV":5},"resume":{"BV/5":{"position":42}}})
        else {
            unreachable!()
        };
        let p = Preferences::new(fields, None);
        assert_eq!(p.controls.live_quality, None);
        assert_eq!((p.controls.style.opacity, p.controls.style.x), (0.05, 1.));
        assert!(!p.controls.danmaku && p.controls.subtitles);
        assert_eq!(
            (p.controls.speed, p.controls.audio, p.controls.quality),
            (1.75, Some("dolby"), Some(80))
        );
        let mut source = Source {
            bvid: "BV".into(),
            cid: 5,
            duration: 100.,
            start: Some(8.),
            ..Default::default()
        };
        let video = |start| Target::Video {
            bvid: "BV".into(),
            cid: 5,
            start,
        };
        assert_eq!(p.start(&source, &video(None)), Some(42.));
        assert_eq!(p.start(&source, &video(Some(8.))), Some(8.));
        source.duration = 51.;
        assert_eq!(p.start(&source, &video(None)), None);
        source.cid = 6;
        assert_eq!(p.start(&source, &video(None)), None);
    }

    #[test]
    fn history_is_bounded_and_excludes_previews_and_local_files() {
        let mut p = Preferences::default();
        let mut source = Source::default();
        let status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            time_pos: 12.,
            ..Default::default()
        };
        p.remember(&source, &status, true);
        assert!(p.fields.is_empty());
        source.cid = 1;
        source.bvid = "BV".into();
        p.remember(&source, &status, true);
        assert!(p.fields.is_empty());
        source.duration = 100.;
        for i in 0..=LIMIT {
            source.bvid = format!("BV{i}");
            p.remember(&source, &status, true);
        }
        for key in ["last_cids", "resume"] {
            assert_eq!(p.fields[key].as_object().map(Map::len), Some(LIMIT));
        }
        assert_eq!(p.last_cid(&source.bvid), Some(1));
    }
}

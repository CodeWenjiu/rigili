rigili_macro::mod_prv!(atlas, common, interaction, raster, vk, worker);

use std::{
    cell::LazyCell,
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};

use cpui::{Color, Font, Frame, Rect};
use rigili_bilibili::{Danmaku, DanmakuMode};
use rigili_player::{PlaybackPhase, PlayerStatus};
use wayland_client::{Connection, protocol::wl_surface::WlSurface};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::preferences::Style;
use crate::timed::{Batch, FIXED_SECONDS, Timed};
use common::{DanmakuClock, outline_color_rgb, scroll_x};
use interaction::Hit;
use worker::{DanmakuWorkerHandle, Startup};

#[derive(Clone)]
struct Item {
    uid: u64,
    id: u64,
    likes: u32,
    pinned_at: Option<f64>,
    text: Arc<str>,
    font_size: f32,
    color: u32,
    top: f32,
    width: f32,
    start: f64,
    duration: f64,
    mode: DanmakuMode,
}

impl Item {
    fn scrolling(&self) -> bool {
        matches!(self.mode, DanmakuMode::Scroll | DanmakuMode::Reverse)
    }

    fn x(&self, width: f32, text_width: f32, now: f64) -> f32 {
        if !self.scrolling() {
            return (width - text_width) * 0.5;
        }
        let time = self.pinned_at.unwrap_or(now);
        let x = scroll_x(width, text_width, self.start, time, self.duration);
        if self.mode == DanmakuMode::Reverse {
            width - x - text_width
        } else {
            x
        }
    }

    fn conflicts(&self, next: &Danmaku, width: f32, next_width: impl FnOnce() -> f32) -> bool {
        if self.pinned_at.is_some() {
            return true;
        }
        let elapsed = next.time - self.start;
        if elapsed >= self.duration {
            return false;
        }
        if !self.scrolling() || self.mode != next.mode {
            return true;
        }
        // 入口还没让开时，连下一条的字宽都不必测量。
        let gap = |w: f32| self.duration * f64::from((w + 10.) / (width + w));
        elapsed < gap(self.width) || elapsed < gap(next_width())
    }
}

fn draw_items(items: &[Item], opacity: f32, mut draw: impl FnMut(&Item, f32)) {
    let mut focused = None;
    for item in items {
        if item.pinned_at.is_some() {
            focused = Some(item);
        } else {
            draw(item, opacity);
        }
    }
    if let Some(item) = focused {
        draw(item, 1.);
    }
}

fn uid(item: &Danmaku) -> u64 {
    let mut key = DefaultHasher::new();
    (
        item.id,
        item.time.to_bits(),
        item.mode as u8,
        item.color,
        &item.text,
    )
        .hash(&mut key);
    key.finish()
}

#[derive(Clone, Copy, PartialEq)]
struct Layout {
    font: f32,
    line: f32,
    rows: usize,
    width: f32,
    height: f32,
    duration: f64,
}

impl Layout {
    fn new(area: Rect, style: &Style) -> Self {
        let scale = style.font_scale.clamp(0.5, 2.);
        let line = 26. * scale;
        Self {
            font: 18. * scale,
            line,
            rows: ((area.h * style.area_ratio.clamp(0.1, 1.) / line) as usize).max(1),
            width: area.w,
            height: area.h,
            duration: style.scroll_seconds.max(0.01),
        }
    }

    fn overlay_height(&self, bottom: bool) -> f32 {
        if bottom {
            return self.height;
        }
        self.height.min(((self.rows + 1) as f32 * self.line).ceil())
    }

    fn place(
        &self,
        active: &[Item],
        item: &Danmaku,
        uid: u64,
        measure: impl FnOnce() -> f32,
    ) -> Option<Item> {
        let width = LazyCell::new(measure);
        let (duration, scrolling) = match item.mode {
            DanmakuMode::Scroll | DanmakuMode::Reverse => (self.duration, true),
            DanmakuMode::Top | DanmakuMode::Bottom => (FIXED_SECONDS, false),
            _ => return None,
        };
        let inset = (self.line - self.font * raster::LINE_HEIGHT) * 0.5;
        let top = (0..self.rows)
            .map(|row| {
                let offset = row as f32 * self.line;
                let lane = if item.mode == DanmakuMode::Bottom {
                    (self.height - self.line * 2. - offset).max(0.)
                } else {
                    offset
                };
                lane + inset
            })
            .find(|&top| {
                !active.iter().any(|old| {
                    old.scrolling() == scrolling
                        && (old.top - top).abs() < self.line - 0.01
                        && old.conflicts(item, self.width, || *width)
                })
            })?;
        Some(Item {
            uid,
            id: item.id,
            likes: item.likes,
            pinned_at: None,
            text: Arc::from(item.text.as_str()),
            font_size: self.font,
            color: item.color,
            top,
            width: *width,
            start: item.time,
            duration,
            mode: item.mode,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CpuBands {
    pub(crate) scrolling: Option<Rect>,
    top: Option<Rect>,
    bottom: Option<Rect>,
}

impl CpuBands {
    pub(crate) fn rects(self) -> impl Iterator<Item = Rect> {
        [self.scrolling, self.top, self.bottom]
            .into_iter()
            .flatten()
    }
}

#[derive(Default)]
pub(crate) struct Scene {
    source: Option<(u64, u64)>,
    sample: Option<Instant>,
    clock: DanmakuClock,
    seconds: f64,
    layout: Option<Layout>,
    batch: Option<Batch>,
    active: Vec<Item>,
    pin: Option<Hit>,
    like_bounds: Option<Rect>,
    pointer: Option<(f32, f32)>,
    seen: HashSet<u64>,
    current: HashSet<u64>,
    revision: u64,
}

impl Scene {
    pub(crate) fn advance(&mut self, status: &PlayerStatus, now: Instant) -> f64 {
        let source = (status.stream_id, status.seek_id);
        let playing =
            status.phase == PlaybackPhase::Playing && !status.paused && status.clock_speed > 0.;
        let speed = status.clock_speed.max(0.01);
        let mut time = status.time_pos;
        if playing && let Some(at) = status.sampled_at {
            time += now.saturating_duration_since(at).as_secs_f64() * speed;
        }
        if self.source != Some(source) {
            self.source = Some(source);
            self.layout = None;
            self.clock.anchor(time, speed, playing, now);
        } else if status.phase == PlaybackPhase::Ended {
            self.clock.anchor(time, speed, false, now);
        } else if self.sample != status.sampled_at
            || self.clock.playing() != playing
            || self.clock.speed() != speed
        {
            self.clock.follow(time, speed, playing, now);
        }
        self.sample = status.sampled_at;
        let seconds = self.clock.time_at(now);
        if seconds < self.seconds {
            self.layout = None;
        }
        self.seconds = seconds;
        self.seconds
    }

    pub(crate) fn update(
        &mut self,
        area: Rect,
        style: &Style,
        timed: &Timed,
        fonts: &cpui::FontSystem,
    ) -> bool {
        let revision = self.revision;
        let layout = Layout::new(area, style);
        let (batch, messages) = timed.visible(self.seconds);
        self.expire();
        if self.batch != Some(batch) || self.layout != Some(layout) {
            self.batch = Some(batch);
            self.arrange(layout, messages, |font, text| fonts.measure(font, text));
        }
        self.revision != revision
    }

    fn expire(&mut self) {
        let len = self.active.len();
        self.active
            .retain(|item| item.pinned_at.is_some() || self.seconds < item.start + item.duration);
        if len != self.active.len() {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    fn arrange<'a>(
        &mut self,
        layout: Layout,
        messages: impl Iterator<Item = &'a Danmaku>,
        measure: impl Fn(Font, &str) -> f32,
    ) {
        let mut changed = self.layout != Some(layout);
        if changed {
            self.layout = Some(layout);
            self.active.clear();
            self.pin = None;
            self.seen.clear();
        }
        self.current.clear();
        for message in messages {
            let id = uid(message);
            if !self.current.insert(id) || self.seen.contains(&id) {
                continue;
            }
            if let Some(item) = layout.place(&self.active, message, id, || {
                measure(Font::ui(layout.font), &message.text)
            }) {
                self.active.push(item);
                changed = true;
            }
        }
        std::mem::swap(&mut self.current, &mut self.seen);
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(crate) fn visible(&self) -> bool {
        !self.active.is_empty()
    }

    pub(crate) fn animating(&self) -> bool {
        self.clock.playing() && self.scroll_time().is_some()
    }

    pub(crate) fn scroll_time(&self) -> Option<f64> {
        self.active
            .iter()
            .any(|item| item.pinned_at.is_none() && item.scrolling())
            .then_some(self.seconds)
    }

    pub(crate) fn cpu_bands(&self, fonts: &cpui::FontSystem) -> CpuBands {
        let mut bands = CpuBands::default();
        let Some(layout) = self.layout else {
            return bands;
        };
        let metrics = fonts.metrics(Font::ui(layout.font));
        let pad = layout.font + raster::stroke_radius(layout.font) + 1.;
        let half = (metrics.ascent + metrics.descent) * 0.5 + pad;
        for item in &self.active {
            let center = item.top + item.font_size * raster::LINE_HEIGHT * 0.5;
            let band = match item.mode {
                DanmakuMode::Bottom => &mut bands.bottom,
                DanmakuMode::Top => &mut bands.top,
                _ => &mut bands.scrolling,
            };
            let top = band.map_or(center - half, |r| r.y.min(center - half));
            let bottom = band.map_or(center + half, |r| r.bottom().max(center + half));
            *band = Some(Rect::new(0., top, layout.width, bottom - top));
        }
        bands
    }

    pub(crate) fn paint(&self, frame: &mut Frame<'_>, area: Rect, style: &Style) {
        let opacity = style.opacity.clamp(0., 1.);
        draw_items(&self.active, opacity, |item, opacity| {
            let x = area.x + item.x(area.w, item.width, self.seconds);
            let font = Font::ui(item.font_size);
            let metrics = frame.metrics(font);
            let y = area.y
                + item.top
                + (item.font_size * raster::LINE_HEIGHT + metrics.ascent - metrics.descent) * 0.5;
            let outline =
                Color::hex(outline_color_rgb(item.color)).alpha(1. - (1. - opacity).sqrt());
            let color = Color::hex(item.color & 0xffffff).alpha(opacity);
            let r = raster::stroke_radius(item.font_size) * std::f32::consts::FRAC_1_SQRT_2;
            for (dx, dy) in [(-r, -r), (r, -r), (-r, r), (r, r)] {
                frame.text(font, (x + dx, y + dy), &item.text, outline, area);
            }
            frame.text(font, (x, y), &item.text, color, area);
        });
    }
}

pub(crate) struct Renderer {
    worker: DanmakuWorkerHandle,
    startup: Option<Startup>,
    source: Option<(u64, u64)>,
    revision: Option<u64>,
    last_bottom: Option<Instant>,
}

impl Renderer {
    pub(crate) fn new(
        connection: Connection,
        surface: WlSurface,
        viewport: WpViewport,
    ) -> Result<Self, String> {
        let (worker, startup) = DanmakuWorkerHandle::spawn(connection, surface, viewport)?;
        Ok(Self {
            worker,
            startup: Some(startup),
            source: None,
            revision: None,
            last_bottom: None,
        })
    }

    pub(crate) fn ready(&mut self) -> Result<bool, String> {
        if let Some(startup) = &self.startup {
            match startup.try_recv() {
                Ok(result) => result?,
                Err(TryRecvError::Empty) => return Ok(false),
                Err(TryRecvError::Disconnected) => return Err("danmaku worker stopped".into()),
            }
            self.startup = None;
        }
        if self.worker.failed() {
            return Err("danmaku output unavailable".into());
        }
        Ok(true)
    }

    pub(crate) fn clear(&mut self) {
        if self.source.take().is_some() {
            self.revision = None;
            self.last_bottom = None;
            self.worker.clear();
        }
    }

    pub(crate) fn sync(&mut self, scene: &Scene, style: &Style, scale: f32) {
        let Some(layout) = scene.layout else {
            self.clear();
            return;
        };
        if self.source.map(|s| s.0) != scene.source.map(|s| s.0) {
            self.clear();
        }
        let jumped = self.source != scene.source;
        self.source = scene.source;
        let items_changed = self.revision.replace(scene.revision) != Some(scene.revision) || jumped;
        let signal = &self.worker.signal;
        let mut state = signal.state.lock().unwrap_or_else(|e| e.into_inner());
        let playing_changed = state.clock.playing() != scene.clock.playing();
        state.clock = scene.clock;
        if items_changed {
            let old_pin = state
                .items
                .iter()
                .find(|i| i.pinned_at.is_some())
                .map(|i| i.uid);
            state.immediate |= old_pin != scene.pin.map(|hit| hit.uid);
            state.items.clone_from(&scene.active);
            state.items_revision = state.items_revision.wrapping_add(1);
        }
        if state.items.is_empty() && !items_changed {
            return;
        }
        if state
            .items
            .iter()
            .any(|item| item.mode == DanmakuMode::Bottom)
        {
            self.last_bottom = Some(Instant::now());
        }
        // Resizing the Vulkan surface drains the queue and recreates its buffers.
        let bottom = self
            .last_bottom
            .is_some_and(|at| at.elapsed() < Duration::from_secs(5));
        let height = layout.overlay_height(bottom);
        let size = (
            (layout.width * scale).round().max(1.) as u32,
            (height * scale).round().max(1.) as u32,
        );
        let opacity = style.opacity.clamp(0., 1.);
        let resized = state.logical_size != (layout.width, height)
            || state.surface_size != size
            || state.scale != scale;
        if !items_changed && !resized && !playing_changed && state.opacity == opacity {
            return;
        }
        state.logical_size = (layout.width, height);
        state.surface_size = size;
        state.scale = scale;
        state.opacity = opacity;
        state.visible = true;
        state.dirty = true;
        if jumped || resized {
            state.presented.clear();
        }
        state.immediate |= jumped || resized || playing_changed;
        drop(state);
        signal.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(time: f64, mode: DanmakuMode, text: &str) -> Danmaku {
        Danmaku {
            id: 0,
            time,
            mode,
            font_size: 25,
            color: 0xffffff,
            likes: 0,
            mid_hash: None,
            text: text.into(),
        }
    }

    #[test]
    fn overlay_covers_the_last_lane_and_expands_for_bottom_messages() {
        let mut style = Style {
            area_ratio: 0.5,
            ..Style::default()
        };
        let pane = Rect::new(0., 0., 800., 520.);
        let layout = Layout::new(pane, &style);
        assert_eq!(layout.overlay_height(false), 286.);
        assert_eq!(layout.overlay_height(true), 520.);
        style.area_ratio = 1.;
        assert_eq!(Layout::new(pane, &style).overlay_height(false), 520.);
        assert_eq!(
            Layout::new(Rect::new(0., 0., 32., 10.), &style).overlay_height(false),
            10.
        );
    }

    #[test]
    fn simultaneous_live_messages_have_stable_distinct_strips() {
        let layout = Layout::new(Rect::new(0., 0., 800., 400.), &Style::default());
        let messages = [
            message(5., DanmakuMode::Reverse, "第一条"),
            message(5., DanmakuMode::Reverse, "第二条"),
            message(5., DanmakuMode::Bottom, "底部"),
        ];
        let mut scene = Scene::default();
        scene.arrange(layout, messages.iter(), |_, _| 100.);
        assert_eq!(scene.active.len(), 3);
        let first = &scene.active[0];
        assert_eq!(first.x(800., 100., 7.), 125.);
        assert!(first.top >= raster::stroke_radius(first.font_size));
        assert_eq!(scene.active[1].top, first.top + 26.);
        assert_eq!(scene.active[2].top, first.top + 348.);
        let second_top = scene.active[1].top;
        assert!(!scene.active[2].scrolling());
        let revision = scene.revision;
        scene.arrange(layout, messages.iter(), |_, _| panic!("already measured"));
        assert_eq!(scene.revision, revision);
        scene.arrange(layout, messages[1..].iter(), |_, _| {
            panic!("already measured")
        });
        assert_eq!(scene.active.len(), 3);
        assert_eq!(scene.active[1].top, second_top);
        scene.seconds = 9.;
        scene.expire();
        assert_eq!(scene.active.len(), 2);
        scene.seconds = 13.;
        scene.expire();
        assert!(!scene.visible());
    }

    #[test]
    fn scrolling_and_fixed_messages_share_a_row_but_reserve_it_within_their_group() {
        use DanmakuMode::{Bottom, Reverse, Scroll, Top};

        let layout = Layout::new(Rect::new(0., 0., 800., 26.), &Style::default());
        for (first, second) in [
            (Scroll, Top),
            (Top, Reverse),
            (Reverse, Bottom),
            (Bottom, Scroll),
        ] {
            let messages = [
                message(0., first, "first"),
                message(0., second, "second"),
                message(0., first, "extra first"),
                message(0., second, "extra second"),
            ];
            let mut scene = Scene::default();
            scene.arrange(layout, messages.iter(), |_, _| 100.);
            assert_eq!(scene.active.len(), 2, "{first:?} and {second:?}");
            assert_eq!(scene.active[0].mode, first);
            assert_eq!(scene.active[1].mode, second);
            assert_eq!(scene.active[0].top, scene.active[1].top);
        }
    }

    #[test]
    fn saturated_lanes_do_not_shape_every_incoming_message() {
        let layout = Layout::new(Rect::new(0., 0., 800., 26.), &Style::default());
        let mut scene = Scene::default();
        let first = message(0., DanmakuMode::Scroll, "first");
        scene.arrange(layout, [&first].into_iter(), |_, _| 100.);
        let burst: Vec<_> = (0..500)
            .map(|n| message(0.1, DanmakuMode::Scroll, &n.to_string()))
            .collect();
        scene.arrange(layout, burst.iter(), |_, _| panic!("entrance is occupied"));
        assert_eq!(scene.active.len(), 1);
        assert_eq!(scene.active[0].text.as_ref(), "first");
    }

    #[test]
    fn a_rejected_strip_cannot_reappear_halfway_across_the_screen() {
        let layout = Layout::new(Rect::new(0., 0., 800., 26.), &Style::default());
        let messages = [
            message(0., DanmakuMode::Scroll, "short"),
            message(1., DanmakuMode::Scroll, "long"),
            message(2., DanmakuMode::Reverse, "reverse"),
            message(3., DanmakuMode::Scroll, "next"),
        ];
        let mut scene = Scene::default();
        scene.arrange(layout, messages.iter(), |_, text| {
            if text == "long" { 400. } else { 60. }
        });
        assert_eq!(scene.active.len(), 2);
        assert_eq!(scene.active[1].text.as_ref(), "next");
        scene.seconds = 8.;
        scene.expire();
        scene.arrange(layout, messages[1..].iter(), |_, _| {
            panic!("already considered")
        });
        assert_eq!(scene.active.len(), 1);
        assert_eq!(scene.active[0].text.as_ref(), "next");
    }

    #[test]
    fn irregular_sampling_and_late_delivery_keep_scrolling_continuous() {
        let start = Instant::now();
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            sampled_at: Some(start),
            time_pos: 10.,
            ..PlayerStatus::default()
        };
        let mut scene = Scene::default();
        let mut previous = 10.;
        for frame in 1..=120 {
            let at = start + Duration::from_millis(frame * 16);
            if frame % 5 == 0 {
                let sampled = at - Duration::from_millis(28);
                status.sampled_at = Some(sampled);
                status.time_pos = 10. + (sampled - start).as_secs_f64();
                if frame == 25 {
                    status.time_pos += 0.7;
                }
            }
            let now = scene.advance(&status, at);
            assert!(
                (0.014..0.018).contains(&(now - previous)),
                "frame {frame}: {previous} -> {now}"
            );
            previous = now;
        }
        assert!((previous - 11.92).abs() < 0.012);
    }

    #[test]
    fn a_late_end_notification_freezes_at_media_time_until_seek() {
        let start = Instant::now();
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            time_pos: 59.9,
            sampled_at: Some(start),
            ..PlayerStatus::default()
        };
        let mut scene = Scene::default();
        scene.advance(&status, start);
        let layout = Layout::new(Rect::new(0., 0., 640., 360.), &Style::default());
        let item = message(55., DanmakuMode::Scroll, "片尾弹幕");
        scene.arrange(layout, std::iter::once(&item), |_, _| 80.);
        assert!(scene.animating());
        status.phase = PlaybackPhase::Ended;
        status.paused = true;
        status.time_pos = 60.;
        status.sampled_at = Some(start + Duration::from_millis(100));
        for delay in [5, 30] {
            assert_eq!(
                scene.advance(&status, start + Duration::from_secs(delay)),
                60.
            );
            scene.expire();
            assert!(scene.visible() && !scene.animating());
        }
        status.seek_id += 1;
        status.phase = PlaybackPhase::Playing;
        status.time_pos = 48.;
        assert_eq!(scene.advance(&status, start + Duration::from_secs(31)), 48.);
        assert!(scene.layout.is_none());
    }

    #[test]
    fn pause_buffering_and_short_seeks_are_distinct_from_clock_drift() {
        let start = Instant::now();
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            sampled_at: Some(start),
            time_pos: 5.,
            ..PlayerStatus::default()
        };
        let mut scene = Scene::default();
        let at = start + Duration::from_millis(80);
        assert_eq!(scene.advance(&status, at), 5.08);
        status.phase = PlaybackPhase::Buffering;
        assert_eq!(scene.advance(&status, at), 5.08);
        status.paused = true;
        status.phase = PlaybackPhase::Playing;
        let later = at + Duration::from_secs(2);
        assert_eq!(scene.advance(&status, later), 5.08);
        status.seek_id += 1;
        status.time_pos = 4.9;
        assert_eq!(scene.advance(&status, later), 4.9);
        status.paused = false;
        status.sampled_at = Some(later);
        status.clock_speed = 0.;
        assert_eq!(scene.advance(&status, later), 4.9);
        let later = later + Duration::from_millis(290);
        assert_eq!(scene.advance(&status, later), 4.9);
        status.sampled_at = Some(later);
        status.clock_speed = 2.;
        assert_eq!(scene.advance(&status, later), 4.9);
        assert_eq!(
            scene.advance(&status, later + Duration::from_millis(50)),
            5.
        );
        status.stream_id += 1;
        status.time_pos = 1.;
        status.sampled_at = Some(later + Duration::from_millis(50));
        assert_eq!(
            scene.advance(&status, later + Duration::from_millis(50)),
            1.
        );
    }
}

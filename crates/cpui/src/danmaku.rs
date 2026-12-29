rigili_macro::mod_prv!(atlas, common, raster, vk, worker);

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::mpsc::TryRecvError,
    time::Instant,
};

use cpui::{Color, Font, Frame, Rect};
use rigili_bilibili::{Danmaku, DanmakuMode};
use rigili_player::{PlaybackPhase, PlayerStatus};
use wayland_client::{Connection, protocol::wl_surface::WlSurface};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::{preferences::Style, timed::Timed};
use common::{Lanes, MAX_LANES, outline_color_rgb, scroll_x};
use worker::{DanmakuWorkerHandle, NativeItem, Startup};

struct Placement<'a> {
    item: &'a Danmaku,
    uid: u64,
    lane: usize,
    top: f32,
    scroll: bool,
    reverse: bool,
}

struct Layout {
    font: f32,
    line: f32,
    rows: usize,
    height: f32,
    duration: f64,
}

impl Layout {
    fn new(height: f32, style: &Style) -> Self {
        let scale = style.font_scale.clamp(0.5, 2.);
        let line = 26. * scale;
        Self {
            font: 18. * scale,
            line,
            rows: ((height * style.area_ratio.clamp(0.1, 1.) / line) as usize).clamp(1, MAX_LANES),
            height,
            duration: style.scroll_seconds.max(0.01),
        }
    }

    fn overlay_height(&self, mut tops: impl Iterator<Item = f32>) -> f32 {
        let last_lane = (self.rows - 1) as f32 * self.line;
        if tops.any(|top| top > last_lane) {
            return self.height;
        }
        // One extra line covers the glyph outline without resizing for each new message.
        self.height.min((last_lane + 2. * self.line).ceil())
    }

    fn place<'a>(&self, item: &'a Danmaku, seconds: f64) -> Option<Placement<'a>> {
        let scroll = match item.mode {
            DanmakuMode::Scroll | DanmakuMode::Reverse => true,
            DanmakuMode::Top | DanmakuMode::Bottom if seconds - item.time < 4. => false,
            _ => return None,
        };
        // Live messages can share both id (zero) and timestamp. Only identical strips may share a cache entry.
        let mut key = DefaultHasher::new();
        (
            item.id,
            item.time.to_bits(),
            item.mode as u8,
            item.color,
            &item.text,
        )
            .hash(&mut key);
        let uid = key.finish();
        let lane_key = if item.id == 0 { uid } else { item.id };
        let lane = (lane_key % self.rows as u64) as usize;
        let offset = lane as f32 * self.line;
        let top = if item.mode == DanmakuMode::Bottom {
            (self.height - self.line * 2. - offset).max(0.)
        } else {
            offset
        };
        Some(Placement {
            item,
            uid,
            lane,
            top,
            scroll,
            reverse: item.mode == DanmakuMode::Reverse,
        })
    }

    fn update(&self, items: &mut Vec<NativeItem>, timed: &Timed, seconds: f64) -> bool {
        let mut len = 0;
        let mut changed = false;
        for p in timed
            .visible(seconds)
            .filter_map(|item| self.place(item, seconds))
        {
            let index = len;
            len += 1;
            if let Some(old) = items.get_mut(index)
                && old.uid == p.uid
            {
                if old.top != p.top
                    || old.font_size != self.font
                    || old.scroll_seconds != self.duration
                    || old.lane != p.lane
                {
                    old.top = p.top;
                    old.font_size = self.font;
                    old.scroll_seconds = self.duration;
                    old.lane = p.lane;
                    changed = true;
                }
                continue;
            }
            let item = NativeItem {
                uid: p.uid,
                text: p.item.text.clone(),
                font_size: self.font,
                color: p.item.color,
                is_up: false,
                top: p.top,
                start: p.item.time,
                scroll_seconds: self.duration,
                scroll: p.scroll,
                reverse: p.reverse,
                lane: p.lane,
            };
            if index == items.len() {
                items.push(item);
            } else {
                items[index] = item;
            }
            changed = true;
        }
        changed |= len != items.len();
        items.truncate(len);
        changed
    }
}

pub(crate) fn paint(frame: &mut Frame<'_>, area: Rect, timed: &Timed, seconds: f64, style: &Style) {
    let layout = Layout::new(area.h, style);
    let mut lanes = Lanes::default();
    let font = Font::ui(layout.font);
    let opacity = style.opacity.clamp(0., 1.);
    for p in timed
        .visible(seconds)
        .filter_map(|item| layout.place(item, seconds))
    {
        let width = frame.measure(font, &p.item.text);
        let x = if p.scroll {
            scroll_x(area.w, width, p.item.time, seconds, layout.duration)
        } else {
            (area.w - width) * 0.5
        };
        let Some(x) = lanes.place(p.lane, area.w, width, x, p.reverse) else {
            continue;
        };
        let x = area.x + x;
        let y = area.y + p.top + layout.font * 1.2;
        let outline = Color::hex(outline_color_rgb(p.item.color)).alpha(opacity);
        let color = Color::hex(p.item.color & 0xffffff).alpha(opacity);
        frame.text(font, (x + 1., y + 1.), &p.item.text, outline, area);
        frame.text(font, (x, y), &p.item.text, color, area);
    }
}

pub(crate) struct Renderer {
    worker: DanmakuWorkerHandle,
    startup: Option<Startup>,
    stream: Option<u64>,
    sample: Option<f64>,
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
            stream: None,
            sample: None,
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
        if self.stream.take().is_some() {
            self.sample = None;
            self.worker.clear();
        }
    }

    pub(crate) fn sync(
        &mut self,
        status: &PlayerStatus,
        timed: &Timed,
        style: &Style,
        area: Rect,
        scale: f32,
    ) {
        if self.stream != Some(status.stream_id) {
            self.clear();
            self.stream = Some(status.stream_id);
        }
        let signal = &self.worker.signal;
        let mut state = signal.state.lock().unwrap_or_else(|e| e.into_inner());
        let seconds = status.time_pos;
        let layout = Layout::new(area.h, style);
        let items_changed = layout.update(&mut state.items, timed, seconds);
        if items_changed {
            state.items_revision = state.items_revision.wrapping_add(1);
        }
        if state.items.is_empty() && !items_changed {
            return;
        }
        let playing = status.phase == PlaybackPhase::Playing && !status.paused;
        let speed = status.clock_speed.max(0.01);
        let now = Instant::now();
        let new_sample = self.sample.replace(seconds) != Some(seconds);
        let clock_changed = if !state.visible
            || new_sample && (!playing || (seconds - state.clock.time_at(now)).abs() > 0.5)
        {
            state.clock.anchor(seconds, speed, playing, now);
            true
        } else if new_sample || state.clock.playing() != playing || state.clock.speed() != speed {
            state.clock.follow(seconds, speed, playing, now)
        } else {
            false
        };
        let height = layout.overlay_height(state.items.iter().map(|item| item.top));
        let size = (
            (area.w * scale).round().max(1.) as u32,
            (height * scale).round().max(1.) as u32,
        );
        let opacity = style.opacity.clamp(0., 1.);
        let resized = state.logical_size != (area.w, height)
            || state.surface_size != size
            || state.scale != scale;
        if !items_changed && !resized && !clock_changed && state.opacity == opacity {
            return;
        }
        state.logical_size = (area.w, height);
        state.surface_size = size;
        state.scale = scale;
        state.opacity = opacity;
        state.visible = true;
        state.dirty = true;
        state.immediate = true;
        drop(state);
        signal.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_covers_the_last_lane_and_expands_for_bottom_messages() {
        let mut style = Style {
            area_ratio: 0.5,
            ..Style::default()
        };
        let layout = Layout::new(520., &style);
        let height = |tops: &[f32]| layout.overlay_height(tops.iter().copied());
        assert_eq!(height(&[0.]), 286.);
        assert_eq!(height(&[26., 234.]), 286.);
        assert_eq!(height(&[26., 468.]), 520.);
        style.area_ratio = 1.;
        assert_eq!(
            Layout::new(520., &style).overlay_height([0.].into_iter()),
            520.
        );
        assert_eq!(
            Layout::new(10., &style).overlay_height([0.].into_iter()),
            10.
        );
    }

    #[test]
    fn simultaneous_live_messages_have_stable_distinct_strips() {
        let layout = Layout {
            font: 18.,
            line: 26.,
            rows: 8,
            height: 400.,
            duration: 8.,
        };
        let mut item = Danmaku {
            id: 0,
            time: 5.,
            mode: DanmakuMode::Reverse,
            font_size: 25,
            color: 0xffffff,
            likes: 0,
            mid_hash: None,
            text: "第一条".into(),
        };
        let first = layout.place(&item, 5.).expect("reverse message");
        assert!(first.reverse && first.scroll && first.lane < layout.rows);
        let uid = first.uid;
        assert_eq!(layout.place(&item, 6.).map(|p| p.uid), Some(uid));
        item.text = "第二条".into();
        assert_ne!(layout.place(&item, 6.).map(|p| p.uid), Some(uid));
        item.mode = DanmakuMode::Bottom;
        let bottom = layout.place(&item, 8.99).expect("fixed message");
        assert!(!bottom.scroll && bottom.top > 0.);
        assert!(layout.place(&item, 9.).is_none());
    }
}

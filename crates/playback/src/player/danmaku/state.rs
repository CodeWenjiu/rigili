use std::sync::Arc;

use gpui_kit::*;
use rigili_bilibili::{Danmaku, DanmakuMode, hash_mid};

use crate::settings::DanmakuSettings;

const FIXED_SECONDS: f64 = 4.5;
const ACTIVE_PER_LANE: usize = 4;
const MIN_ACTIVE: usize = 16;
const MAX_ACTIVE: usize = 120;
const MAX_SPAWN_PER_UPDATE: usize = 4;
const SPAWN_GRACE: f64 = 0.5;
const SEEK_BACK: f64 = 1.0;
const SEEK_FORWARD: f64 = 1.0;
const TIME_EPSILON: f64 = 0.001;
const FONT_SIZE_FACTOR: f32 = 0.7;
// Fingers are not precise, and a frozen danmaku is easier to grab than to miss.
const PIN_PADDING: f32 = 4.;
// A pinned danmaku carries the like affordance after its text, so the pointer
// may travel past the last glyph and still be considered on it.
const PIN_SLACK: f32 = 64.;

#[derive(Default)]
pub(super) struct DanmakuState {
    items: Arc<Vec<Danmaku>>,
    cursor: usize,
    last_time: Option<f64>,
    area: Option<(f32, f32)>,
    lane_height: f32,
    lanes: Vec<f64>,
    active: Vec<ActiveDanmaku>,
    settings: DanmakuSettings,
    font_family: SharedString,
    up_hash: Option<u32>,
    dirty: bool,
    next_uid: u64,
    revision: u64,
}

pub(super) struct ActiveDanmaku {
    pub(super) uid: u64,
    pub(super) id: u64,
    pub(super) text: SharedString,
    pub(super) font_size: f32,
    pub(super) color: u32,
    pub(super) likes: u32,
    pub(super) liked: bool,
    pub(super) is_up: bool,
    pub(super) position: (f32, f32),
    pub(super) width: f32,
    pub(super) start: f64,
    pub(super) scroll_seconds: f64,
    pub(super) expires: f64,
    pub(super) scroll: bool,
    pub(super) lane: usize,
    pub(super) bottom: bool,
    pub(super) frozen: Option<f64>,
}

pub(super) struct Pinned<'a> {
    pub(super) uid: u64,
    pub(super) id: u64,
    pub(super) text: &'a str,
    pub(super) font_family: &'a SharedString,
    pub(super) color: u32,
    pub(super) likes: u32,
    pub(super) liked: bool,
    pub(super) is_up: bool,
    pub(super) font_size: f32,
    pub(super) position: (f32, f32),
    pub(super) width: f32,
}

impl DanmakuState {
    pub(super) fn with_settings(settings: DanmakuSettings, font_family: SharedString) -> Self {
        Self {
            settings,
            font_family,
            ..Self::default()
        }
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn set_sorted(&mut self, items: Arc<Vec<Danmaku>>) {
        self.items = items;
        let time = self.last_time.unwrap_or(0.);
        self.cursor = self.items.partition_point(|item| item.time < time);
        self.dirty = true;
        self.bump_revision();
    }

    pub(super) fn set_up_mid(&mut self, mid: u64) {
        self.up_hash = (mid != 0).then(|| hash_mid(mid));
    }

    pub(super) fn clear(&mut self) {
        self.items = Arc::new(Vec::new());
        self.cursor = 0;
        self.last_time = None;
        self.active.clear();
        self.lanes.fill(0.);
        self.up_hash = None;
        self.dirty = true;
        self.bump_revision();
    }

    pub(super) fn seek(&mut self, time: f64) {
        self.reset_at(time);
        self.dirty = true;
        self.bump_revision();
    }

    fn active_limit(&self) -> usize {
        active_limit(self.lanes.len())
    }

    pub(super) fn settings(&self) -> DanmakuSettings {
        self.settings
    }

    pub(super) fn active(&self) -> &[ActiveDanmaku] {
        &self.active
    }

    pub(super) fn active_count(&self) -> usize {
        self.active.len()
    }

    pub(super) fn pinned(&self) -> Option<Pinned<'_>> {
        let item = self.active.iter().find(|item| item.frozen.is_some())?;
        Some(Pinned {
            uid: item.uid,
            id: item.id,
            text: item.text.as_str(),
            font_family: &self.font_family,
            color: item.color,
            likes: item.likes,
            liked: item.liked,
            is_up: item.is_up,
            font_size: item.font_size,
            position: item.position,
            width: item.width,
        })
    }

    /// Freezes the topmost danmaku under the pointer, or releases the current
    /// one when the pointer is not over it. Returns whether the pin changed.
    pub(super) fn pin_at(&mut self, x: f32, y: f32, time: f64, hold: bool) -> bool {
        let mut changed = false;
        if let Some(item) = self.active.iter().find(|item| item.frozen.is_some()) {
            // A drag that leaves the text must keep it frozen, or the selection
            // would be cut off mid-gesture.
            if pinned_hit(item, x, y) || hold {
                return false;
            }
            changed = self.unpin(time);
        }

        let Some(item) = self.active.iter_mut().rev().find(|item| hit(item, x, y)) else {
            return changed;
        };
        item.frozen = Some(time);
        rigili_monitor::monitor!("danmaku", "pin {} at {time:.3}s", item.id);
        // The lane stays blocked while the danmaku hangs in place, otherwise a
        // new comment would fly straight through it.
        if let Some(slot) = self.lanes.get_mut(item.lane) {
            *slot = f64::INFINITY;
        }
        self.dirty = true;
        self.bump_revision();
        true
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn set_pinned_geometry(&mut self, id: u64, x: f32, width: f32) {
        if let Some(item) = self
            .active
            .iter_mut()
            .find(|item| item.id == id && item.frozen.is_some())
        {
            item.position.0 = x;
            item.width = width;
            self.dirty = true;
            self.bump_revision();
        }
    }

    pub(super) fn set_pinned_geometry_by_uid(&mut self, uid: u64, x: f32, width: f32) {
        if let Some(item) = self
            .active
            .iter_mut()
            .find(|item| item.uid == uid && item.frozen.is_some())
        {
            item.position.0 = x;
            item.width = width;
            self.dirty = true;
            self.bump_revision();
        }
    }

    pub(super) fn set_liked(&mut self, id: u64, liked: bool, likes: u32) {
        if let Some(item) = self.active.iter_mut().find(|item| item.id == id) {
            item.liked = liked;
            item.likes = likes;
            self.dirty = true;
            self.bump_revision();
        }
    }

    pub(super) fn unpin(&mut self, time: f64) -> bool {
        let width = self.area.map_or(0., |(width, _)| width);
        let Some(item) = self.active.iter_mut().find(|item| item.frozen.is_some()) else {
            return false;
        };
        let Some(frozen_at) = item.frozen.take() else {
            return false;
        };
        let shift = (time - frozen_at).max(0.);
        rigili_monitor::monitor!(
            "danmaku",
            "unpin {} after {shift:.3}s",
            item.id
        );
        item.start += shift;
        item.expires += shift;
        let free_at = lane_free_at(item, width);
        for slot in &mut self.lanes {
            if slot.is_infinite() {
                *slot = free_at;
            }
        }
        self.dirty = true;
        self.bump_revision();
        true
    }

    pub(super) fn update_settings(&mut self, settings: DanmakuSettings, time: f64) {
        if self.settings == settings {
            return;
        }
        let previous = self.settings;
        self.settings = settings;

        let re_enabled = !previous.enabled && settings.enabled;
        if self.last_time.is_none() || re_enabled {
            self.cursor = self.items.partition_point(|item| item.time < time);
        }
        self.last_time = Some(time);

        let font_changed = (previous.font_scale - settings.font_scale).abs() > 1e-4;
        let area_changed = (previous.area_ratio - settings.area_ratio).abs() > 1e-4;
        if font_changed || area_changed {
            self.rebuild_lanes(!font_changed);
        }

        self.dirty = true;
        if previous.enabled != settings.enabled {
            self.bump_revision();
        }
    }

    pub(super) fn lane_height(&self) -> f32 {
        self.lane_height
    }

    fn apply_metrics(&mut self) {
        let Some((_, height)) = self.area else {
            return;
        };
        self.lane_height = (FONT_SIZE_FACTOR * self.settings.font_scale * 25. * 1.5).max(1.);
        let lanes = (height * self.settings.area_ratio / self.lane_height).floor() as usize;
        self.lanes = vec![0.; lanes.max(1)];
    }

    fn rebuild_lanes(&mut self, preserve_existing: bool) {
        let Some((width, height)) = self.area else {
            return;
        };
        let lane_height = (FONT_SIZE_FACTOR * self.settings.font_scale * 25. * 1.5).max(1.);
        self.lane_height = lane_height;
        let count = ((height * self.settings.area_ratio / lane_height).floor() as usize).max(1);
        if preserve_existing {
            self.lanes.resize(count, 0.);
            return;
        }
        self.lanes = vec![0.; count];
        for item in &self.active {
            let item_top = item.position.1;
            let item_bottom = item_top + item.font_size * 1.2;
            let free_at = if item.frozen.is_some() {
                f64::INFINITY
            } else {
                lane_free_at(item, width)
            };
            for (lane, slot) in self.lanes.iter_mut().enumerate() {
                let top = if item.bottom {
                    height - (lane as f32 + 1.) * lane_height
                } else {
                    lane as f32 * lane_height
                };
                let bottom = top + lane_height;
                if item_top < bottom && item_bottom > top {
                    *slot = slot.max(free_at);
                }
            }
        }
    }

    fn lane_y(&self, lane: usize, bottom: bool) -> f32 {
        if bottom {
            let height = self.area.map_or(0., |(_, height)| height);
            height - (lane as f32 + 1.) * self.lane_height
        } else {
            lane as f32 * self.lane_height
        }
    }

    fn font_size(&self, base: u8) -> f32 {
        (f32::from(base.max(18)) * FONT_SIZE_FACTOR * self.settings.font_scale).clamp(14., 64.)
    }

    fn layout_active(&mut self, active: &mut Vec<ActiveDanmaku>, time: f64, width: f32) {
        let count = self.lanes.len();
        active.retain(|item| item.lane < count);

        for item in active.iter_mut() {
            if item.frozen.is_some() {
                continue;
            }
            let y = self.lane_y(item.lane, item.bottom);
            let x = if item.scroll {
                let elapsed = (time - item.start).max(0.) as f32;
                width - elapsed / item.scroll_seconds as f32 * (width + item.width)
            } else {
                (width - item.width) / 2.
            };
            item.position = (x, y);

            let free_at = lane_free_at(item, width);
            if let Some(slot) = self.lanes.get_mut(item.lane) {
                *slot = slot.max(free_at);
            }
        }
    }

    pub(super) fn update(&mut self, time: f64, width: f32, height: f32) -> bool {
        if width <= 0. || height <= 0. {
            return false;
        }

        let resized = self.area.is_none_or(|last| last != (width, height));
        self.area = Some((width, height));

        let mut active = std::mem::take(&mut self.active);
        let mut changed = std::mem::take(&mut self.dirty);
        let mut structural = false;

        if resized {
            for item in active.iter_mut() {
                item.frozen = None;
            }
            self.apply_metrics();
            self.layout_active(&mut active, time, width);
            changed = true;
            structural = true;
        }

        let previous = self.last_time;
        if let Some(last) = previous {
            let backlog = self
                .items
                .get(self.cursor)
                .is_some_and(|item| item.time <= time);
            if !resized && (time - last).abs() < TIME_EPSILON && !backlog {
                self.active = active;
                return changed;
            }
            if is_discontinuity(last, time) {
                rigili_monitor::monitor!("danmaku", "discontinuity {last:.3} -> {time:.3}");
                self.reset_at(time);
                active.clear();
                changed = true;
                structural = true;
            }
        }
        self.last_time = Some(time);

        let mut spawned = 0;
        for item in active.iter_mut() {
            if item.scroll && item.frozen.is_none() {
                let elapsed = (time - item.start).max(0.) as f32;
                item.position.0 = width - elapsed / item.scroll_seconds as f32 * (width + item.width);
            }
        }
        let before = active.len();
        active.retain(|item| item.frozen.is_some() || time < item.expires);
        if active.len() != before {
            changed = true;
            structural = true;
        }
        if previous.is_some_and(|last| (time - last).abs() >= TIME_EPSILON)
            && active
                .iter()
                .any(|item| item.scroll && item.frozen.is_none())
        {
            changed = true;
        }

        while let Some(item) = self.items.get(self.cursor) {
            if item.time > time {
                break;
            }
            self.cursor += 1;
            if item.time < time - SPAWN_GRACE
                || !matches!(
                    item.mode,
                    DanmakuMode::Scroll
                        | DanmakuMode::Reverse
                        | DanmakuMode::Top
                        | DanmakuMode::Bottom
                )
                || active.len() >= self.active_limit()
                || !self.has_free_lane(time)
            {
                continue;
            }
            let item = item.clone();
            if self.spawn(&item, time, width, &mut active) {
                changed = true;
                structural = true;
                spawned += 1;
                if spawned >= MAX_SPAWN_PER_UPDATE {
                    break;
                }
            }
        }

        if structural {
            self.bump_revision();
        }
        self.active = active;
        changed
    }

    fn reset_at(&mut self, time: f64) {
        self.active.clear();
        self.lanes.fill(0.);
        self.cursor = self.items.partition_point(|item| item.time < time);
        self.last_time = Some(time);
    }

    fn spawn(
        &mut self,
        item: &Danmaku,
        now: f64,
        width: f32,
        active: &mut Vec<ActiveDanmaku>,
    ) -> bool {
        let font_size = self.font_size(item.font_size);
        let is_up = self.up_hash.is_some_and(|hash| item.mid_hash == Some(hash));
        let text_width =
            estimate_width(&item.text, font_size) + if is_up { font_size * 2. } else { 0. };
        let scrolling = !matches!(item.mode, DanmakuMode::Top | DanmakuMode::Bottom);
        let scroll_seconds = self.settings.scroll_seconds.max(0.1);

        let free_for = if scrolling {
            f64::from(text_width) * scroll_seconds / f64::from(width + text_width) + 0.15
        } else {
            FIXED_SECONDS + 0.15
        };
        let Some(lane) = self.take_lane(now, free_for, item.mode == DanmakuMode::Bottom) else {
            return false;
        };
        let bottom = item.mode == DanmakuMode::Bottom;
        let y = self.lane_y(lane, bottom);

        let x = match item.mode {
            DanmakuMode::Top | DanmakuMode::Bottom => (width - text_width) / 2.,
            _ => {
                let elapsed = (now - item.time).max(0.) as f32;
                width - elapsed / scroll_seconds as f32 * (width + text_width)
            }
        };

        self.next_uid = self.next_uid.wrapping_add(1);
        active.push(ActiveDanmaku {
            uid: self.next_uid,
            id: item.id,
            text: item.text.replace(['\n', '\r'], " ").into(),
            font_size,
            color: item.color,
            likes: item.likes,
            liked: false,
            is_up,
            position: (x, y),
            width: text_width,
            start: item.time,
            scroll_seconds,
            expires: item.time
                + if scrolling {
                    scroll_seconds
                } else {
                    FIXED_SECONDS
                },
            scroll: scrolling,
            lane,
            bottom,
            frozen: None,
        });
        true
    }

    fn has_free_lane(&self, now: f64) -> bool {
        self.lanes.iter().any(|free_at| *free_at <= now)
    }

    fn take_lane(&mut self, now: f64, free_for: f64, from_bottom: bool) -> Option<usize> {
        let count = self.lanes.len();
        let lane = if from_bottom {
            (0..count).rev().find(|lane| self.lanes[*lane] <= now)
        } else {
            (0..count).find(|lane| self.lanes[*lane] <= now)
        }?;
        self.lanes[lane] = now + free_for;
        Some(lane)
    }
}

fn is_discontinuity(last: f64, time: f64) -> bool {
    time < last - SEEK_BACK || time > last + SEEK_FORWARD
}

fn lane_free_at(item: &ActiveDanmaku, width: f32) -> f64 {
    if item.scroll {
        item.start + f64::from(item.width) * item.scroll_seconds / f64::from(width + item.width)
            + 0.15
    } else {
        item.expires
    }
}

fn hit(item: &ActiveDanmaku, x: f32, y: f32) -> bool {
    let height = item.font_size * 1.5;
    let (left, top) = item.position;
    x >= left - PIN_PADDING
        && x <= left + item.width + PIN_PADDING
        && y >= top - PIN_PADDING
        && y <= top + height + PIN_PADDING
}

fn pinned_hit(item: &ActiveDanmaku, x: f32, y: f32) -> bool {
    let height = item.font_size * 1.5;
    let (left, top) = item.position;
    x >= left - PIN_PADDING
        && x <= left + item.width + PIN_SLACK
        && y >= top - PIN_PADDING
        && y <= top + height + PIN_PADDING
}

fn active_limit(lanes: usize) -> usize {
    (lanes * ACTIVE_PER_LANE).clamp(MIN_ACTIVE, MAX_ACTIVE)
}

// The simulation needs a width before the view shapes the text; a cheap estimate
// keeps the model independent of the text system.
fn estimate_width(text: &str, font_size: f32) -> f32 {
    let units: f32 = text.chars().map(char_units).sum();
    units * font_size / 2.
}

fn char_units(ch: char) -> f32 {
    if is_wide(ch) { 2. } else { 1. }
}

fn is_wide(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
mod tests {
    use super::{DanmakuState, MAX_ACTIVE, MIN_ACTIVE, active_limit, is_discontinuity};
    use crate::settings::DanmakuSettings;
    use rigili_bilibili::{Danmaku, DanmakuMode, hash_mid};
    use std::sync::Arc;

    #[test]
    fn detects_only_real_seeks() {
        assert!(!is_discontinuity(10.0, 9.5));
        assert!(!is_discontinuity(10.0, 11.0));
        assert!(is_discontinuity(10.0, 8.0));
        assert!(is_discontinuity(10.0, 12.0));
    }

    #[test]
    fn applying_settings_resets_the_clock() {
        let mut state = DanmakuState::default();
        let settings = DanmakuSettings {
            font_scale: 1.5,
            ..state.settings()
        };
        state.update_settings(settings, 42.0);

        assert_eq!(state.settings(), settings);
        assert_eq!(state.last_time, Some(42.0));
        assert!(state.cursor <= state.items.len());
    }

    #[test]
    fn disabling_keeps_the_active_layer_hidden() {
        let mut state = state_with_one_danmaku();
        let settings = DanmakuSettings {
            enabled: false,
            ..state.settings()
        };
        state.update_settings(settings, 0.0);
        assert_eq!(state.active_count(), 1);
        assert!(!state.settings.enabled);
    }

    #[test]
    fn hidden_danmaku_finish_their_run_and_disappear() {
        let mut state = state_with_one_danmaku();
        let settings = DanmakuSettings {
            enabled: false,
            ..state.settings()
        };
        state.update_settings(settings, 0.0);

        for step in 1..=8 {
            state.update(f64::from(step) * 0.5, 640., 360.);
        }
        assert_eq!(state.active_count(), 1, "still running while hidden");

        for step in 9..=18 {
            state.update(f64::from(step) * 0.5, 640., 360.);
        }
        assert_eq!(state.active_count(), 0, "expired while hidden");
    }

    #[test]
    fn disabled_danmaku_still_spawn() {
        let item = |time| Danmaku {
            id: 0,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "hello".into(),
        };
        let mut state = DanmakuState {
            area: Some((640., 360.)),
            ..DanmakuState::default()
        };
        state.apply_metrics();
        state.set_sorted(Arc::new(vec![item(1.0), item(2.0)]));
        let settings = DanmakuSettings {
            enabled: false,
            ..state.settings()
        };
        state.update_settings(settings, 0.0);

        state.update(2.0, 640., 360.);
        assert_eq!(state.active_count(), 1, "a hidden state still emits");
        assert_eq!(state.cursor, 2);
    }

    #[test]
    fn re_enabling_resumes_from_the_current_time() {
        let item = |time| Danmaku {
            id: 0,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "hello".into(),
        };
        let mut state = DanmakuState {
            area: Some((640., 360.)),
            ..DanmakuState::default()
        };
        state.apply_metrics();
        state.set_sorted(Arc::new(vec![item(1.0), item(6.0)]));
        let disabled = DanmakuSettings {
            enabled: false,
            ..state.settings()
        };
        state.update_settings(disabled, 0.0);

        let enabled = DanmakuSettings {
            enabled: true,
            ..state.settings()
        };
        state.update_settings(enabled, 5.0);
        assert_eq!(state.active_count(), 0);
        state.update(5.5, 640., 360.);
        assert_eq!(state.active_count(), 0, "past danmaku must not replay");
        state.update(6.0, 640., 360.);
        assert_eq!(state.active_count(), 1, "upcoming danmaku resumes");
    }

    #[test]
    fn a_backward_clock_step_redraws_scrolling_danmaku() {
        let mut state = state_with_one_danmaku();
        state.update(1.0, 640., 360.);
        assert!(state.update(0.5, 640., 360.));
    }

    #[test]
    fn caps_active_danmaku_by_display_area() {
        assert_eq!(active_limit(1), MIN_ACTIVE);
        assert_eq!(active_limit(6), 24);
        assert_eq!(active_limit(21), 84);
        assert_eq!(active_limit(128), MAX_ACTIVE);
    }

    #[test]
    fn keeps_the_cursor_when_items_are_replaced() {
        let item = |time| Danmaku {
            id: 0,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: String::new(),
        };
        let mut state = DanmakuState {
            last_time: Some(5.0),
            ..DanmakuState::default()
        };
        state.set_sorted(Arc::new(vec![item(0.0), item(1.0), item(6.0), item(9.0)]));

        assert_eq!(state.cursor, 2);
        assert_eq!(state.active_count(), 0);
    }

    #[test]
    fn seeking_requests_one_redraw() {
        let mut state = DanmakuState {
            area: Some((1280., 720.)),
            last_time: Some(3.),
            ..DanmakuState::default()
        };
        state.apply_metrics();
        state.seek(3.);

        assert!(state.update(3., 1280., 720.));
        assert!(!state.update(3., 1280., 720.));
    }

    #[test]
    fn font_size_only_follows_the_danmaku_settings() {
        let mut state = DanmakuState::default();
        assert!((state.font_size(25) - 17.5).abs() < 0.01);
        assert!((state.font_size(18) - 14.).abs() < 0.01);
        assert!((state.font_size(4) - 14.).abs() < 0.01);

        state.settings.font_scale = 1.5;
        assert!((state.font_size(25) - 26.25).abs() < 0.01);
        assert!((state.font_size(64) - 64.).abs() < 0.01);
    }

    fn state_with_one_danmaku() -> DanmakuState {
        let mut state = DanmakuState {
            area: Some((640., 360.)),
            ..DanmakuState::default()
        };
        state.apply_metrics();
        let item = Danmaku {
            id: 7,
            time: 0.0,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_0000,
            likes: 9,
            mid_hash: None,
            text: "hello".into(),
        };
        let mut active = Vec::new();
        assert!(state.spawn(&item, 0.0, 640., &mut active));
        state.active = active;
        state
    }

    fn another_danmaku() -> Danmaku {
        Danmaku {
            id: 8,
            time: 0.0,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "world".into(),
        }
    }

    #[test]
    fn marks_only_the_uploaders_danmaku() {
        let mut state = DanmakuState {
            area: Some((640., 360.)),
            ..DanmakuState::default()
        };
        state.apply_metrics();
        state.set_up_mid(123_456_789);
        let item = |id, mid| Danmaku {
            id,
            time: 0.0,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: Some(hash_mid(mid)),
            text: format!("danmaku {id}"),
        };
        state.set_sorted(Arc::new(vec![item(1, 123_456_789), item(2, 42)]));
        state.update(0.0, 640., 360.);

        assert!(state.active.iter().any(|item| item.id == 1 && item.is_up));
        assert!(state.active.iter().any(|item| item.id == 2 && !item.is_up));
    }

    #[test]
    fn pins_the_danmaku_under_the_pointer() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        let width = state.active[0].width;

        assert!(state.pin_at(x + width / 2., y + 2., 0.0, false));
        let pinned = state.pinned().expect("pinned");
        assert_eq!(pinned.id, 7);
        assert_eq!(pinned.text, "hello");
        assert_eq!(pinned.likes, 9);
        assert_eq!(state.lanes[state.active[0].lane], f64::INFINITY);
    }

    #[test]
    fn a_pinned_danmaku_holds_still_and_outlives_its_expiry() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        let lifetime = state.active[0].expires - state.active[0].start;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        for step in 1..=10 {
            state.update(f64::from(step) * 0.5, 640., 360.);
        }
        assert_eq!(state.active[0].position.0, x);
        assert!(state.pinned().is_some(), "a pinned danmaku must not expire");

        assert!(state.unpin(5.0));
        assert!(state.pinned().is_none());
        let item = &state.active[0];
        assert_eq!(item.start, 5.0);
        assert!((item.expires - item.start - lifetime).abs() < 0.001);
    }

    #[test]
    fn a_pin_adopts_the_rendered_geometry() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        state.set_pinned_geometry(7, 123., 42.);
        let pinned = state.pinned().expect("pinned");
        assert_eq!(pinned.position.0, 123.);
        assert_eq!(pinned.width, 42.);

        state.set_pinned_geometry(999, 5., 6.);
        let pinned = state.pinned().expect("pinned");
        assert_eq!(pinned.position.0, 123.);
        assert_eq!(pinned.width, 42.);
    }

    #[test]
    fn a_successful_like_updates_the_pinned_state() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        state.set_liked(7, true, 10);
        let pinned = state.pinned().expect("pinned");
        assert!(pinned.liked);
        assert_eq!(pinned.likes, 10);
    }

    #[test]
    fn the_topmost_danmaku_wins_and_the_previous_pin_is_released() {
        let mut state = state_with_one_danmaku();
        let mut active = std::mem::take(&mut state.active);
        assert!(state.spawn(&another_danmaku(), 0.0, 640., &mut active));
        active[1].position = active[0].position;
        state.active = active;

        let (x, y) = state.active[0].position;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));
        assert_eq!(state.pinned().expect("pinned").id, 8);

        assert!(state.unpin(3.0));
        assert_eq!(state.active[0].start, 0.0);
        assert_eq!(state.active[1].start, 3.0);
    }

    #[test]
    fn the_like_affordance_belongs_to_the_pinned_area() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        let width = state.active[0].width;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        assert!(!state.pin_at(x + width + 40., y + 2., 0.5, false));
        assert!(state.pinned().is_some());

        assert!(state.pin_at(x + width + 200., y + 2., 1.0, false));
        assert!(state.pinned().is_none());
    }

    #[test]
    fn a_pointer_drag_keeps_the_pin_alive() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        // Dragging the selection past the text must not unfreeze it.
        assert!(!state.pin_at(x - 400., y + 2., 0.5, true));
        assert!(state.pinned().is_some());

        assert!(state.pin_at(x - 400., y + 2., 1.0, false));
        assert!(state.pinned().is_none());
    }

    #[test]
    fn unpinning_without_a_pin_does_nothing() {
        let mut state = state_with_one_danmaku();
        assert!(!state.unpin(1.0));
    }

    #[test]
    fn resizing_releases_the_pin() {
        let mut state = state_with_one_danmaku();
        let (x, y) = state.active[0].position;
        assert!(state.pin_at(x + 2., y + 2., 0.0, false));

        state.update(0.0, 1280., 720.);
        assert!(state.pinned().is_none());
    }

    #[test]
    fn revision_stays_stable_while_scrolling_and_live_uids_remain_unique() {
        let mut state = DanmakuState::with_settings(DanmakuSettings::default(), "sans".into());
        state.set_sorted(Arc::new(vec![
            Danmaku {
                id: 0,
                time: 0.0,
                mode: DanmakuMode::Scroll,
                font_size: 25,
                color: 0x00ff_ffff,
                likes: 0,
                mid_hash: None,
                text: "live one".into(),
            },
            Danmaku {
                id: 0,
                time: 0.0,
                mode: DanmakuMode::Scroll,
                font_size: 25,
                color: 0x00ff_ffff,
                likes: 0,
                mid_hash: None,
                text: "live two".into(),
            },
        ]));
        state.update(0.1, 640., 360.);
        assert_eq!(state.active().len(), 2);
        assert_ne!(state.active()[0].uid, state.active()[1].uid);

        let rev = state.revision();
        state.update(0.5, 640., 360.);
        state.update(1.0, 640., 360.);
        assert_eq!(state.revision(), rev);

        let (x, y) = state.active()[0].position;
        assert!(state.pin_at(x + 2., y + 2., 1.0, false));
        assert_ne!(state.revision(), rev);
    }

    #[test]
    fn opacity_change_keeps_active_without_bumping_revision() {
        let mut state = state_with_one_danmaku();
        let uid = state.active[0].uid;
        let rev = state.revision();

        let settings = DanmakuSettings {
            opacity: 0.4,
            ..state.settings()
        };
        state.update_settings(settings, 0.5);

        assert_eq!(state.active_count(), 1);
        assert_eq!(state.active[0].uid, uid);
        assert_eq!(state.revision(), rev);
        assert!((state.settings().opacity - 0.4).abs() < 1e-6);
    }

    #[test]
    fn area_ratio_change_keeps_active_and_limits_future_spawns() {
        let item = |id, time| Danmaku {
            id,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: format!("line {id}"),
        };
        let mut state = DanmakuState::with_settings(
            DanmakuSettings {
                area_ratio: 1.0,
                ..DanmakuSettings::default()
            },
            "sans".into(),
        );
        state.set_sorted(Arc::new(vec![
            item(1, 0.0),
            item(2, 0.0),
            item(3, 0.0),
            item(4, 0.0),
            item(5, 1.0),
            item(6, 1.0),
        ]));
        state.update(0.1, 640., 360.);
        assert_eq!(state.active_count(), 4);
        let original_lanes = state.lanes.len();
        let lane0_free = state.lanes[0];

        let shrunk = DanmakuSettings {
            area_ratio: 0.25,
            ..state.settings()
        };
        state.update_settings(shrunk, 0.5);

        assert_eq!(state.active_count(), 4, "in-flight danmaku stay visible");
        assert!(state.lanes.len() < original_lanes);
        assert_eq!(
            state.lanes[0], lane0_free,
            "surviving lane keeps its occupancy"
        );

        let new_limit = state.lanes.len();
        state.update(1.0, 640., 360.);
        for spawned in state.active.iter().filter(|d| d.id >= 5) {
            assert!(spawned.lane < new_limit);
        }
    }

    #[test]
    fn font_scale_change_keeps_active_and_avoids_vertical_overlap() {
        let item = |id, time| Danmaku {
            id,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "long danmaku text".into(),
        };
        let mut state = DanmakuState::with_settings(DanmakuSettings::default(), "sans".into());
        state.set_sorted(Arc::new(vec![item(1, 0.0), item(2, 0.2)]));
        state.update(0.1, 640., 360.);
        assert_eq!(state.active_count(), 1);
        let first_size = state.active[0].font_size;
        let first_top = state.active[0].position.1;

        let larger = DanmakuSettings {
            font_scale: 1.5,
            ..state.settings()
        };
        state.update_settings(larger, 0.15);

        assert_eq!(state.active_count(), 1);
        assert!((state.active[0].font_size - first_size).abs() < 1e-4);
        assert!((state.active[0].position.1 - first_top).abs() < 1e-4);
        assert!(
            state.lanes[0] > 0.2,
            "overlapping new lane must be seeded from in-flight danmaku"
        );

        state.update(0.2, 640., 360.);
        assert_eq!(state.active_count(), 2);
        let second = state.active.iter().find(|d| d.id == 2).expect("spawned");
        assert!(second.font_size > first_size);
        assert!(second.lane > 0, "must not collide with active lane 0");
    }

    #[test]
    fn scroll_seconds_change_keeps_existing_speed_for_in_flight_danmaku() {
        let item = |id, time| Danmaku {
            id,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "hello".into(),
        };
        let mut state = DanmakuState::with_settings(
            DanmakuSettings {
                scroll_seconds: 8.0,
                ..DanmakuSettings::default()
            },
            "sans".into(),
        );
        state.set_sorted(Arc::new(vec![item(1, 0.0), item(2, 1.0)]));
        state.update(0.5, 640., 360.);
        assert_eq!(state.active_count(), 1);
        let first_width = state.active[0].width;

        let faster = DanmakuSettings {
            scroll_seconds: 4.0,
            ..state.settings()
        };
        state.update_settings(faster, 0.5);

        state.update(1.0, 640., 360.);
        assert_eq!(state.active_count(), 2);
        let first = state.active.iter().find(|d| d.id == 1).expect("first");
        let second = state.active.iter().find(|d| d.id == 2).expect("second");

        assert!((first.scroll_seconds - 8.0).abs() < 1e-6);
        assert!((second.scroll_seconds - 4.0).abs() < 1e-6);
        let expected_first_x = 640. - (1.0 / 8.0) * (640. + first_width);
        assert!((first.position.0 - expected_first_x).abs() < 1e-3);
    }
}

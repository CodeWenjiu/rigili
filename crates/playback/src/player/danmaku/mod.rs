rigili_macro::mod_prv!(native, state, view);
rigili_macro::mod_pub!(super, bar, feed, live);

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::base::SelectableText;
use gpui_kit::component::Icon;
use gpui_kit::component::input::InputEvent;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{Client, Danmaku};
use rigili_core::api_task_error_message;
use rigili_core::runtime::spawn_api;
use rigili_core::toast;

use crate::player::surface::{OVERLAY_FOREGROUND, PlayerView};
use crate::settings::DanmakuSettings;

use self::native::NativeDanmaku;
use self::state::DanmakuState;
use self::view::DanmakuFrame;

const DANMAKU_MAX_LEN: usize = 100;
const THUMBS_UP_FILLED: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="currentColor" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M15 5.88 14 10h5.83a2 2 0 0 1 1.92 2.56l-2.33 8A2 2 0 0 1 17.5 22H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2h2.76a2 2 0 0 0 1.79-1.11L12 2a3.13 3.13 0 0 1 3 3.88Z"/><path d="M7 10v12"/></svg>"#;
// The like affordance trails the text, so a danmaku close to the right edge
// would hang it outside the video.
const DANMAKU_LIKE_SPACE: f32 = 88.;
const DANMAKU_LIKE_GAP: f32 = 6.;
const DARK_OUTLINE_LUMA_THRESHOLD: f32 = 45.;

fn outline_color_rgb(color_rgb: u32) -> u32 {
    let r = f32::from(((color_rgb >> 16) & 0xff) as u8);
    let g = f32::from(((color_rgb >> 8) & 0xff) as u8);
    let b = f32::from((color_rgb & 0xff) as u8);
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luminance < DARK_OUTLINE_LUMA_THRESHOLD {
        0x00ff_ffff
    } else {
        0x0000_0000
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LikeSide {
    After,
    Before,
    RightEdge,
}

fn like_side(left: f32, width: f32, video_width: f32) -> LikeSide {
    if left + width + DANMAKU_LIKE_SPACE <= video_width {
        LikeSide::After
    } else if left >= DANMAKU_LIKE_SPACE + DANMAKU_LIKE_GAP {
        LikeSide::Before
    } else {
        LikeSide::RightEdge
    }
}

pub(crate) struct DanmakuDemand {
    enabled: AtomicBool,
    playing: AtomicBool,
    position: AtomicU64,
    changed: Notify,
}

impl DanmakuDemand {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            playing: AtomicBool::new(false),
            position: AtomicU64::new(0),
            changed: Notify::new(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn should_load(&self) -> bool {
        self.enabled() && self.playing.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        if self.enabled.swap(enabled, Ordering::Relaxed) != enabled {
            self.changed.notify_one();
        }
    }

    pub(crate) fn set_playing(&self, playing: bool) {
        if self.playing.swap(playing, Ordering::Relaxed) != playing {
            self.changed.notify_one();
        }
    }

    pub(crate) fn set_position(&self, time: f64) {
        self.position
            .store((time.max(0.) * 1000.) as u64, Ordering::Relaxed);
    }

    pub(crate) fn position(&self) -> f64 {
        self.position.load(Ordering::Relaxed) as f64 / 1000.
    }

    pub(crate) async fn wait_for_load(&self) {
        while !self.should_load() {
            self.changed.notified().await;
        }
    }

    pub(crate) async fn wait_for_enabled(&self) {
        while !self.enabled() {
            self.changed.notified().await;
        }
    }

    pub(crate) async fn wait_for_disabled(&self) {
        while self.enabled() {
            self.changed.notified().await;
        }
    }
}

#[derive(Clone)]
pub(super) struct DanmakuSource {
    client: Arc<Client>,
    aid: u64,
    bvid: String,
    cid: u64,
}

impl DanmakuSource {
    pub(super) fn online_target(&self) -> (Arc<Client>, u64, String, u64) {
        (self.client.clone(), self.aid, self.bvid.clone(), self.cid)
    }
}

pub(super) struct DanmakuPin {
    dmid: u64,
    likes: Option<u32>,
    liked: bool,
    pending: bool,
}

pub(super) struct DanmakuLayer {
    state: DanmakuState,
    frame: Rc<RefCell<DanmakuFrame>>,
    native: Option<NativeDanmaku>,
    font_family: SharedString,
    playing: bool,
    speed: f64,
    allow_native_visible: bool,
    badge_bg: Hsla,
    badge_fg: Hsla,
}

impl DanmakuLayer {
    pub(super) fn new(settings: DanmakuSettings, font_family: SharedString) -> Self {
        let frame = Rc::new(RefCell::new(DanmakuFrame::new(font_family.clone())));
        Self {
            state: DanmakuState::with_settings(settings, font_family.clone()),
            frame,
            native: None,
            font_family,
            playing: false,
            speed: 1.,
            allow_native_visible: true,
            badge_bg: rgb(0xfb7299).into(),
            badge_fg: rgb(0xffffff).into(),
        }
    }

    pub(super) fn attach_native(
        &mut self,
        window: &mut Window,
        video_surface: Option<CompositionSurfaceId>,
        badge_bg: Hsla,
        badge_fg: Hsla,
        refresh_interval: Option<Duration>,
    ) {
        self.badge_bg = badge_bg;
        self.badge_fg = badge_fg;
        self.native = NativeDanmaku::new(
            window,
            video_surface,
            self.font_family.clone(),
            badge_bg,
            badge_fg,
            refresh_interval,
        );
    }

    pub(super) fn set_theme(&mut self, badge_bg: Hsla, badge_fg: Hsla) {
        self.badge_bg = badge_bg;
        self.badge_fg = badge_fg;
    }

    pub(super) fn set_native_allowed(&mut self, allowed: bool) -> bool {
        self.allow_native_visible = allowed;
        if !allowed
            && let Some(native) = &mut self.native
        {
            return native.set_visible(false);
        }
        false
    }

    pub(super) fn pending_native_map(&self) -> bool {
        self.native.as_ref().is_some_and(NativeDanmaku::pending_map)
    }

    pub(super) fn sync_native_bounds(
        &mut self,
        area: Option<Bounds<Pixels>>,
        scale: f32,
        refresh_interval: Option<Duration>,
    ) -> bool {
        let Some(native) = &mut self.native else {
            return false;
        };
        native.set_frame_interval(refresh_interval);
        native.sync_bounds(
            area,
            scale,
            self.state.settings().area_ratio,
            self.state.lane_height(),
        )
    }

    pub(super) fn update(&mut self, time: f64, width: f32, height: f32) -> bool {
        let visible = self.state.settings().enabled;
        let changed = self.state.update(time, width, height);
        if self.native.as_ref().is_some_and(NativeDanmaku::failed) {
            self.native = None;
            self.frame
                .borrow_mut()
                .sync(&self.state, time, self.speed, self.playing);
            return visible;
        }
        if let Some(native) = &mut self.native {
            return native.sync(
                &self.state,
                time,
                self.speed,
                self.playing,
                self.allow_native_visible,
                self.badge_bg,
                self.badge_fg,
                false,
            );
        }
        self.sync_view(time);
        visible && changed
    }

    pub(super) fn set_clock(&mut self, playing: bool, speed: f64) {
        self.playing = playing;
        self.speed = speed;
    }

    pub(super) fn refresh(&mut self, time: f64) {
        self.sync_view(time);
    }

    pub(super) fn view(&self) -> Option<AnyElement> {
        if self.native.is_some() {
            return None;
        }
        self.state
            .settings()
            .enabled
            .then(|| DanmakuFrame::element(self.frame.clone()))
    }

    fn sync_view(&mut self, time: f64) {
        if let Some(native) = &mut self.native {
            native.sync(
                &self.state,
                time,
                self.speed,
                self.playing,
                self.allow_native_visible,
                self.badge_bg,
                self.badge_fg,
                true,
            );
            return;
        }
        self.frame
            .borrow_mut()
            .sync(&self.state, time, self.speed, self.playing);
    }

    pub(super) fn clear(&mut self) {
        self.state.clear();
        if let Some(native) = &mut self.native {
            native.clear();
        }
        self.frame.borrow_mut().clear();
    }

    pub(super) fn set_sorted(&mut self, items: Arc<Vec<Danmaku>>, time: f64) {
        self.state.set_sorted(items);
        self.sync_view(time);
    }

    pub(super) fn set_up_mid(&mut self, mid: u64) {
        self.state.set_up_mid(mid);
    }

    pub(super) fn seek(&mut self, time: f64) {
        self.state.seek(time);
        if let Some(native) = &mut self.native {
            native.jump_to(time);
        }
        self.frame.borrow_mut().jump_to(time);
        self.sync_view(time);
    }

    pub(super) fn settings(&self) -> DanmakuSettings {
        self.state.settings()
    }

    pub(super) fn active_count(&self) -> usize {
        self.state.active_count()
    }

    pub(super) fn set_settings(&mut self, settings: DanmakuSettings, time: f64) {
        self.state.update_settings(settings, time);
        self.sync_view(time);
    }

    fn pin_at(&mut self, x: f32, y: f32, time: f64, hold: bool) -> bool {
        let changed = self.state.pin_at(x, y, time, hold);
        if changed {
            let pinned = self.state.pinned().map(|pin| pin.uid);
            if let Some(uid) = pinned {
                let geometry = self
                    .native
                    .as_ref()
                    .and_then(|native| native.rendered_geometry(&self.state, uid))
                    .or_else(|| self.frame.borrow().rendered_geometry(uid));
                if let Some((x, width)) = geometry {
                    self.state.set_pinned_geometry_by_uid(uid, x, width);
                }
            }
            self.sync_view(time);
        }
        changed
    }

    fn unpin(&mut self, time: f64) -> bool {
        let changed = self.state.unpin(time);
        if changed {
            self.sync_view(time);
        }
        changed
    }

    fn set_liked(&mut self, id: u64, liked: bool, likes: u32) {
        self.state.set_liked(id, liked, likes);
    }

    fn pinned(&self) -> Option<state::Pinned<'_>> {
        self.state.pinned()
    }
}

impl PlayerView {
    pub(crate) fn clear_danmaku(&mut self, cx: &mut Context<Self>) {
        self.danmaku_demand.set_position(0.);
        self.danmaku_pin = None;
        self.pin_bounds.set(None);
        self.like_bounds.set(None);
        self.danmaku_layer.clear();
        cx.notify();
    }

    pub(crate) fn set_danmaku(&mut self, items: Arc<Vec<Danmaku>>, cx: &mut Context<Self>) {
        let time = self.playback_time();
        self.danmaku_layer.set_sorted(items, time);
        cx.notify();
    }

    pub(crate) fn set_danmaku_owner(&mut self, mid: u64) {
        self.danmaku_layer.set_up_mid(mid);
    }

    pub(super) fn update_danmaku(&mut self, time: f64, width: f32, height: f32) -> bool {
        self.danmaku_layer.update(time, width, height)
    }

    pub(super) fn seek_danmaku(&mut self, time: f64, cx: &mut Context<Self>) {
        self.danmaku_demand.set_position(time);
        self.danmaku_layer.seek(time);
        cx.notify();
    }

    pub(crate) fn danmaku_demand(&self) -> Arc<DanmakuDemand> {
        self.danmaku_demand.clone()
    }

    pub(crate) fn danmaku_settings(&self) -> DanmakuSettings {
        self.danmaku_layer.settings()
    }

    pub(crate) fn toggle_danmaku(&mut self, cx: &mut Context<Self>) {
        let mut settings = self.danmaku_settings();
        settings.enabled = !settings.enabled;
        self.apply_danmaku_settings(settings, cx);
    }

    pub(crate) fn apply_danmaku_settings(
        &mut self,
        settings: DanmakuSettings,
        cx: &mut Context<Self>,
    ) {
        let time = self.playback_time();
        self.danmaku_demand.set_enabled(settings.enabled);
        if !settings.enabled {
            self.danmaku_layer.unpin(time);
            self.danmaku_pin = None;
        }
        self.danmaku_layer.set_settings(settings, time);
        crate::settings::update(cx, |persisted| persisted.danmaku = settings);
        self.last_activity = Instant::now();
        cx.notify();
    }

    pub(crate) fn set_danmaku_source(
        &mut self,
        client: Arc<Client>,
        aid: u64,
        bvid: String,
        cid: u64,
        cx: &mut Context<Self>,
    ) {
        self.reset_online();
        self.danmaku_source = Some(DanmakuSource {
            client,
            aid,
            bvid,
            cid,
        });
        self.danmaku_sending = false;
        cx.notify();
    }

    pub(crate) fn clear_danmaku_source(&mut self, cx: &mut Context<Self>) {
        self.reset_online();
        if self.danmaku_source.take().is_some() {
            self.danmaku_sending = false;
            cx.notify();
        }
    }

    pub(super) fn on_danmaku_input(
        &mut self,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => self.submit_danmaku(window, cx),
            InputEvent::Focus => {
                self.danmaku_input_focused = true;
                self.last_activity = Instant::now();
                cx.notify();
            }
            InputEvent::Blur => {
                self.danmaku_input_focused = false;
                self.last_activity = Instant::now();
                cx.notify();
            }
            InputEvent::Change => cx.notify(),
        }
    }

    pub(crate) fn submit_danmaku(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.danmaku_sending {
            return;
        }
        let Some(source) = self.danmaku_source.clone() else {
            toast::push(window, cx, Notification::error("当前视频暂不支持发送弹幕"));
            return;
        };
        let content = self
            .danmaku_input
            .read(cx)
            .value()
            .trim()
            .replace(['\n', '\r'], " ");
        if content.is_empty() {
            return;
        }
        if content.chars().count() > DANMAKU_MAX_LEN {
            toast::push(
                window,
                cx,
                Notification::error(format!("弹幕不能超过 {DANMAKU_MAX_LEN} 字")),
            );
            return;
        }

        let progress = self.playback_time();
        let input = self.danmaku_input.clone();
        let window_handle = window.window_handle();
        let aid = source.aid;
        let cid = source.cid;
        self.danmaku_sending = true;
        cx.notify();

        spawn_api(
            cx,
            async move {
                source
                    .client
                    .post_danmaku(cid, &source.bvid, &content, progress)
                    .await
            },
            move |this, result, cx| {
                if !this
                    .danmaku_source
                    .as_ref()
                    .is_some_and(|current| current.cid == cid && current.aid == aid)
                {
                    return;
                }
                this.danmaku_sending = false;
                match result {
                    Ok(()) => {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            input.update(cx, |state, cx| state.set_value("", window, cx));
                            toast::push(window, cx, Notification::success("弹幕已发送"));
                        });
                    }
                    Err(error) => {
                        let message = api_task_error_message(error, cx);
                        let _ = window_handle.update(cx, |_, window, cx| {
                            toast::push(window, cx, Notification::error(message));
                        });
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn hover_danmaku(
        &mut self,
        position: Point<Pixels>,
        held: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.danmaku_layer.settings().enabled {
            return;
        }
        let Some(bounds) = self.video_bounds.get() else {
            return;
        };
        let x = f32::from(position.x - bounds.left());
        let y = f32::from(position.y - bounds.top());
        if self.danmaku_layer.pin_at(x, y, self.playback_time(), held) {
            self.sync_danmaku_like(cx);
            self.pump_danmaku();
            cx.notify();
        }
    }

    pub(super) fn leave_danmaku(&mut self, cx: &mut Context<Self>) {
        if self.danmaku_layer.unpin(self.playback_time()) {
            self.sync_danmaku_like(cx);
            self.pump_danmaku();
            cx.notify();
        }
    }

    /// Keeps the like state in step with whatever the pointer is hovering.
    pub(super) fn sync_danmaku_like(&mut self, cx: &mut Context<Self>) {
        let pin = self.danmaku_layer.pinned();
        let pinned = pin
            .as_ref()
            .filter(|pin| pin.id != 0)
            .map(|pin| (pin.id, pin.likes, pin.liked));
        if pinned.map(|(dmid, _, _)| dmid) == self.danmaku_pin.as_ref().map(|pin| pin.dmid) {
            return;
        }
        self.danmaku_pin = pinned.map(|(dmid, likes, liked)| DanmakuPin {
            dmid,
            likes: Some(likes),
            liked,
            pending: false,
        });
        cx.notify();
    }

    pub(super) fn like_danmaku(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.danmaku_source.clone() else {
            return;
        };
        if self.danmaku_pin.is_none() {
            let fallback = self
                .danmaku_layer
                .pinned()
                .filter(|pin| pin.id != 0)
                .map(|pin| (pin.id, pin.likes, pin.liked));
            if let Some((dmid, likes, liked)) = fallback {
                self.danmaku_pin = Some(DanmakuPin {
                    dmid,
                    likes: Some(likes),
                    liked,
                    pending: false,
                });
            }
        }
        let Some(pin) = self.danmaku_pin.as_mut() else {
            return;
        };
        if pin.pending {
            return;
        }
        let dmid = pin.dmid;
        let liked = !pin.liked;
        let likes = pin.likes.unwrap_or_default();
        pin.pending = true;
        cx.notify();

        let cid = source.cid;
        let window_handle = window.window_handle();
        spawn_api(
            cx,
            async move { source.client.danmaku_thumbup(cid, dmid, liked).await },
            move |this, result, cx| {
                if let Some(pin) = this.danmaku_pin.as_mut().filter(|pin| pin.dmid == dmid) {
                    pin.pending = false;
                }
                match result {
                    Ok(()) => {
                        let likes = if liked {
                            likes.saturating_add(1)
                        } else {
                            likes.saturating_sub(1)
                        };
                        this.danmaku_layer.set_liked(dmid, liked, likes);
                        if let Some(pin) =
                            this.danmaku_pin.as_mut().filter(|pin| pin.dmid == dmid)
                        {
                            pin.liked = liked;
                            pin.likes = Some(likes);
                        }
                    }
                    Err(error) => {
                        let message = api_task_error_message(error, cx);
                        let _ = window_handle.update(cx, |_, window, cx| {
                            toast::push(window, cx, Notification::error(message));
                        });
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn pinned_danmaku(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Some(pin) = self.danmaku_layer.pinned() else {
            self.pin_bounds.set(None);
            self.like_bounds.set(None);
            return None;
        };
        let line_height = px(pin.font_size * 1.2);
        let style = TextStyleRefinement {
            font_family: Some(pin.font_family.clone()),
            font_size: Some(px(pin.font_size).into()),
            line_height: Some(line_height.into()),
            color: Some(rgb(pin.color).into()),
            white_space: Some(WhiteSpace::Nowrap),
            ..Default::default()
        };
        let (left, top) = pin.position;
        let id = ElementId::NamedInteger("danmaku-pinned".into(), pin.uid);
        let text_bounds = self.pin_bounds.clone();
        let mut text = div()
            .absolute()
            .left(px(left))
            .top(px(top))
            .h(line_height)
            .flex()
            .items_center()
            .font_family(pin.font_family.clone())
            .on_prepaint(move |bounds, _, _| text_bounds.set(Some(bounds)));
        if pin.is_up {
            let theme = cx.theme();
            text = text.child(
                div()
                    .flex_shrink_0()
                    .h(line_height)
                    .flex()
                    .items_center()
                    .bg(theme.primary)
                    .text_color(theme.primary_foreground)
                    .font_family(pin.font_family.clone())
                    .text_size(px(pin.font_size))
                    .child(" UP "),
            );
        }
        let text = text.child(
            div()
                .cursor(CursorStyle::IBeam)
                .flex_shrink_0()
                .child(SelectableText::new(id, pin.text.to_owned()).text_style(style)),
        );
        let mut overlay = div().absolute().inset_0().overflow_hidden().child(text);

        if pin.id != 0 {
            let like_state = self.danmaku_pin.as_ref().filter(|like| like.dmid == pin.id);
            let liked = like_state.map_or(pin.liked, |like| like.liked);
            let likes = like_state
                .and_then(|like| like.likes)
                .unwrap_or(pin.likes);
            let color = if liked {
                cx.theme().accent
            } else {
                OVERLAY_FOREGROUND
            };
            let icon = if liked {
                Icon::default().data(THUMBS_UP_FILLED)
            } else {
                Icon::new(IconName::ThumbsUp)
            };
            let video_width = self
                .video_bounds
                .get()
                .map_or(f32::MAX, |bounds| f32::from(bounds.size.width));
            let gap = px(DANMAKU_LIKE_GAP);
            let like_bounds = self.like_bounds.clone();
            let mut like_row = div()
                .id("danmaku-like")
                .absolute()
                .top(px(top))
                .h(line_height)
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .px_1()
                .line_height(relative(1.))
                .cursor_pointer()
                .text_xs()
                .text_color(color)
                .on_prepaint(move |bounds, _, _| like_bounds.set(Some(bounds)))
                .on_click(cx.listener(|this, _, window, cx| this.like_danmaku(window, cx)))
                .child(icon.size(px(16.)).text_color(color))
                .child(likes.to_string());

            like_row = match like_side(left, pin.width, video_width) {
                LikeSide::After => like_row.left(px(left + pin.width) + gap),
                LikeSide::Before => like_row.right(px(video_width - left) + gap),
                LikeSide::RightEdge => like_row.right_0(),
            };
            overlay = overlay.child(like_row);
        } else {
            self.like_bounds.set(None);
        }

        Some(overlay.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::{DanmakuDemand, DanmakuLayer, LikeSide, like_side};

    #[test]
    fn places_the_like_control_on_the_side_with_room() {
        assert_eq!(like_side(100., 200., 800.), LikeSide::After);
        assert_eq!(like_side(600., 100., 700.), LikeSide::Before);
        assert_eq!(like_side(50., 600., 700.), LikeSide::RightEdge);
    }

    #[test]
    fn loads_only_while_playing_and_enabled() {
        let demand = DanmakuDemand::new(true);
        assert!(!demand.should_load());

        demand.set_playing(true);
        assert!(demand.should_load());

        demand.set_enabled(false);
        assert!(!demand.should_load());

        demand.set_enabled(true);
        demand.set_playing(false);
        assert!(!demand.should_load());
    }

    #[test]
    fn a_disabled_layer_keeps_its_danmaku_hidden_until_they_expire() {
        use std::sync::Arc;

        use rigili_bilibili::{Danmaku, DanmakuMode};

        use crate::settings::DanmakuSettings;

        let mut layer = DanmakuLayer::new(DanmakuSettings::default(), "sans".into());
        layer.set_sorted(
            Arc::new(vec![Danmaku {
                id: 1,
                time: 0.0,
                mode: DanmakuMode::Scroll,
                font_size: 25,
                color: 0x00ff_ffff,
                likes: 0,
                mid_hash: None,
                text: "hello".into(),
            }]),
            0.0,
        );
        assert!(layer.update(0.0, 640., 360.));
        assert_eq!(layer.active_count(), 1);

        let settings = DanmakuSettings {
            enabled: false,
            ..layer.settings()
        };
        layer.set_settings(settings, 0.0);
        assert_eq!(layer.active_count(), 1);
        assert!(!layer.update(0.5, 640., 360.), "a hidden layer draws nothing");
        assert_eq!(layer.active_count(), 1);

        for step in 1..=18 {
            layer.update(f64::from(step) * 0.5, 640., 360.);
        }
        assert_eq!(layer.active_count(), 0, "hidden danmaku still expire");
    }

    #[test]
    fn a_hidden_layer_keeps_emitting_loaded_danmaku() {
        use std::sync::Arc;

        use rigili_bilibili::{Danmaku, DanmakuMode};

        use crate::settings::DanmakuSettings;

        let mut layer = DanmakuLayer::new(DanmakuSettings::default(), "sans".into());
        layer.set_sorted(
            Arc::new(vec![Danmaku {
                id: 1,
                time: 1.0,
                mode: DanmakuMode::Scroll,
                font_size: 25,
                color: 0x00ff_ffff,
                likes: 0,
                mid_hash: None,
                text: "hello".into(),
            }]),
            0.0,
        );
        let settings = DanmakuSettings {
            enabled: false,
            ..layer.settings()
        };
        layer.set_settings(settings, 1.0);

        assert!(!layer.update(1.0, 640., 360.), "a hidden layer draws nothing");
        assert_eq!(layer.active_count(), 1, "a hidden layer still emits");
    }
}

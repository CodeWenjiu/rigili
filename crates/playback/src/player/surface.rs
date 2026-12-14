rigili_macro::mod_prv!(input, native, online, overlays, poll, render);

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::slider::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{Chapter, SubtitleFile, SubtitleTrack, VideoPage, VideoShot};
use rigili_player::{PlaybackPhase, Player, PlayerStatus};

use super::cdn;
use super::controls::VolumePopup;
use super::danmaku;
use crate::request::{AudioKind, AudioTrack, Streams, VideoQuality};
use crate::settings::DEFAULT_VOLUME;
use native::{NativeSurface, create_native_surface};
pub(super) use overlays::{BarOverlay, BarOverlays};

const PREVIEW_WIDTH: f32 = 200.;
const STORYBOARD_IDLE: Duration = Duration::from_secs(8);

// Video overlays stay light-on-dark regardless of the app theme so they stay
// readable over arbitrary frames.
const OVERLAY_SCRIM: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.,
    a: 0.5,
};
const OVERLAY_SCRIM_STRONG: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.,
    a: 0.62,
};
pub(super) const OVERLAY_FOREGROUND: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 1.,
    a: 1.,
};

const POLL_INTERVAL: Duration = Duration::from_millis(16);
const PAUSED_POLL_INTERVAL: Duration = Duration::from_millis(120);
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CONTROLS_IDLE: Duration = Duration::from_secs(3);
const SPEED_NOTICE: Duration = Duration::from_millis(1200);
const VOLUME_NOTICE: Duration = Duration::from_millis(900);
const SPEEDS: [f64; 10] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0];
const WHEEL_VOLUME_STEP: f32 = 5.0;
const PRECISE_VOLUME_STEP: f32 = 2.0;
const HOLD_SPEED: f64 = 4.0;
const HOLD_DELAY: Duration = Duration::from_millis(250);
const SEEK_STEP: f64 = 5.0;
const LOADING_SWITCH_AFTER: Duration = Duration::from_millis(1200);
const LOADING_FAILOVER: Duration = Duration::from_secs(5);
const STALL_GRACE: Duration = Duration::from_millis(2500);
const AUDIO_GRACE: Duration = Duration::from_millis(2500);
const SWITCH_COOLDOWN: Duration = Duration::from_secs(5);
const FAILOVER_MEMORY: Duration = Duration::from_secs(20);
const STABLE_WINDOW: Duration = Duration::from_secs(30);
const MAX_CDN_SWITCHES: u8 = 4;
const MAX_AUDIO_ATTEMPTS: u8 = 3;
const AUDIO_NOTICE: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
enum Notice {
    Speed(f64),
    Volume(f64),
    Audio,
    AudioFallback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failover {
    Video,
    Audio,
}

struct SpeedHold {
    previous: f64,
    active: bool,
}

pub(super) struct PlayerView {
    player: Player,
    progress: Entity<SliderState>,
    volume: Entity<SliderState>,
    volume_popup: Entity<VolumePopup>,
    frame: Option<Arc<RenderImage>>,
    retired_frames: Vec<Arc<RenderImage>>,
    status: PlayerStatus,
    status_source: Arc<PlayerStatus>,
    native: Option<NativeSurface>,
    native_requested: bool,
    native_failed: bool,
    native_bounds: Option<Bounds<DevicePixels>>,
    pub(super) video_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    qualities: Vec<VideoQuality>,
    selected_quality: u32,
    audio_tracks: Vec<AudioTrack>,
    selected_audio: Option<AudioKind>,
    bar_overlays: BarOverlays,
    subtitles: Vec<SubtitleTrack>,
    subtitle_files: Vec<Option<SubtitleFile>>,
    subtitle_x: f32,
    subtitle_y: f32,
    subtitle_drag: Option<Point<Pixels>>,
    subtitle_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(super) pin_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(super) like_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    subtitle_cue: Option<usize>,
    subtitle: usize,
    subtitle_enabled: bool,
    pages: Vec<VideoPage>,
    selected_cid: Option<u64>,
    seeking: Option<f64>,
    volume_dragging: bool,
    volume_dirty: bool,
    progress_max: f64,
    live: bool,
    controls_visible: bool,
    controls_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    controls_bounds_seen: Option<Bounds<Pixels>>,
    pointer_in_video: bool,
    pub(super) last_activity: Instant,
    title: SharedString,
    chapters: Vec<Chapter>,
    previews: Option<VideoShot>,
    preview_time: Option<f64>,
    preview_hovered: bool,
    storyboard_clear: Option<Task<()>>,
    progress_bounds: Option<Bounds<Pixels>>,
    focus: FocusHandle,
    speed_hold: Option<SpeedHold>,
    speed_hold_generation: u64,
    cdn: Option<cdn::Session>,
    cdn_enabled: bool,
    cdn_scores: cdn::Scores,
    cdn_switches: u8,
    last_cdn_switch: Option<Instant>,
    loading_since: Option<Instant>,
    buffering_since: Option<Instant>,
    audio_missing_since: Option<Instant>,
    stable_since: Option<Instant>,
    last_stall_failover: Option<(Failover, Instant)>,
    audio_attempts: u8,
    audio_given_up: bool,
    pub(super) danmaku_layer: danmaku::DanmakuLayer,
    pub(super) danmaku_input: Entity<gpui_kit::component::input::InputState>,
    pub(super) danmaku_source: Option<danmaku::DanmakuSource>,
    pub(super) danmaku_demand: Arc<danmaku::DanmakuDemand>,
    pub(super) danmaku_sending: bool,
    pub(super) danmaku_input_focused: bool,
    pub(super) danmaku_pin: Option<danmaku::DanmakuPin>,
    online: online::OnlineState,
    last_pump: Instant,
    pump_ticks: u32,
    pump_since: Instant,
    play_anchor: Option<(f64, Instant)>,
    speed_target: Option<f64>,
    notice: Option<(Notice, Instant)>,
    _progress_sub: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _poll_task: Task<()>,
}

pub(super) enum PlayerEvent {
    SelectPage(u64),
    RequestSubtitle(usize),
    Ended,
}

impl EventEmitter<PlayerEvent> for PlayerView {}

impl PlayerView {
    pub(super) fn set_video_enabled(&mut self, enabled: bool) {
        self.player.set_video_enabled(enabled);
    }

    pub(super) fn set_rendering(&mut self, enabled: bool) {
        self.player.set_rendering(enabled);
    }

    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let persisted = crate::settings::current(cx);
        let progress = cx.new(|_| SliderState::new().min(0.0).max(1.0).step(0.1));
        let volume = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(DEFAULT_VOLUME as f32)
        });
        let subtitle_settings = persisted.subtitle;

        let mut subscriptions = vec![cx.subscribe_in(
            &volume,
            window,
            |this, _, event: &SliderEvent, window, cx| this.on_volume(event, window, cx),
        )];
        let volume_popup = cx.new(|cx| VolumePopup::new(volume.clone(), cx));
        let (font_family, badge_bg, badge_fg) = {
            let theme = cx.theme();
            (
                theme.font_family.clone(),
                theme.primary,
                theme.primary_foreground,
            )
        };
        let mut danmaku_layer = danmaku::DanmakuLayer::new(persisted.danmaku, font_family);

        let progress_sub = Some(cx.subscribe_in(
            &progress,
            window,
            |this, _, event: &SliderEvent, window, cx| this.on_progress(event, window, cx),
        ));

        let danmaku_input = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx)
                .placeholder("发个友善的弹幕见证当下")
                .submit_on_enter(true)
        });
        subscriptions.push(cx.subscribe_in(
            &danmaku_input,
            window,
            |this, _, event: &gpui_kit::component::input::InputEvent, window, cx| {
                this.on_danmaku_input(event, window, cx)
            },
        ));

        let focus = cx.focus_handle();
        let deferred_focus = focus.clone();
        window.defer(cx, move |window, cx| deferred_focus.focus(window, cx));
        subscriptions.push(cx.on_blur(&focus, window, |this, _, cx| this.cancel_speed_hold(cx)));

        let poll_task = cx.spawn_in(window, async move |weak, async_cx| {
            let mut interval = POLL_INTERVAL;
            let mut failures = 0u32;
            loop {
                async_cx.background_executor().timer(interval).await;
                match weak.update_in(async_cx, |this, window, cx| {
                    this.pump(window, cx);
                    this.poll_interval()
                }) {
                    Ok(next) => {
                        failures = 0;
                        interval = next;
                    }
                    Err(error) => {
                        if weak.update(async_cx, |_, _| ()).is_err() {
                            break;
                        }
                        failures = failures.saturating_add(1);
                        if failures == 1 || failures.is_multiple_of(100) {
                            rigili_monitor::monitor!("ui", "pump retry {failures}: {error}");
                        }
                        interval = IDLE_POLL_INTERVAL;
                    }
                }
            }
        });

        let player = Player::new();
        let speed = SPEEDS
            .iter()
            .copied()
            .find(|value| (value - persisted.speed).abs() < 1e-3)
            .unwrap_or(1.0);
        player.set_speed(speed);
        let status_source = player.status();
        let mut status = (*status_source).clone();
        status.speed = speed;
        let native = create_native_surface(window);
        if let Some(surface) = &native {
            player.set_hdr_capabilities(surface.output.hdr_capabilities());
            danmaku_layer.attach_native(
                window,
                Some(surface.composition.id()),
                badge_bg,
                badge_fg,
                window.refresh_interval(cx),
            );
        }

        Self {
            player,
            progress,
            volume,
            volume_popup,
            frame: None,
            retired_frames: Vec::new(),
            status,
            status_source,
            native,
            native_requested: false,
            native_failed: false,
            native_bounds: None,
            video_bounds: Rc::new(Cell::new(None)),
            qualities: Vec::new(),
            selected_quality: 0,
            audio_tracks: Vec::new(),
            selected_audio: None,
            bar_overlays: BarOverlays::default(),
            subtitles: Vec::new(),
            subtitle_files: Vec::new(),
            subtitle_x: subtitle_settings.x,
            subtitle_y: subtitle_settings.y,
            subtitle_drag: None,
            subtitle_bounds: Rc::new(Cell::new(None)),
            pin_bounds: Rc::new(Cell::new(None)),
            like_bounds: Rc::new(Cell::new(None)),
            subtitle_cue: None,
            subtitle: 0,
            subtitle_enabled: false,
            pages: Vec::new(),
            selected_cid: None,
            seeking: None,
            volume_dragging: false,
            volume_dirty: false,
            progress_max: 0.0,
            live: false,
            controls_visible: false,
            controls_bounds: Rc::new(Cell::new(None)),
            controls_bounds_seen: None,
            pointer_in_video: false,
            last_activity: Instant::now(),
            title: SharedString::default(),
            chapters: Vec::new(),
            previews: None,
            preview_time: None,
            preview_hovered: false,
            storyboard_clear: None,
            progress_bounds: None,
            focus,
            speed_hold: None,
            speed_hold_generation: 0,
            cdn: None,
            cdn_enabled: false,
            cdn_scores: cdn::Scores::default(),
            cdn_switches: 0,
            last_cdn_switch: None,
            loading_since: None,
            buffering_since: None,
            audio_missing_since: None,
            stable_since: None,
            last_stall_failover: None,
            audio_attempts: 0,
            audio_given_up: false,
            danmaku_layer,
            danmaku_input,
            danmaku_source: None,
            danmaku_demand: Arc::new(danmaku::DanmakuDemand::new(persisted.danmaku.enabled)),
            danmaku_sending: false,
            danmaku_input_focused: false,
            danmaku_pin: None,
            online: online::OnlineState::default(),
            last_pump: Instant::now(),
            pump_ticks: 0,
            pump_since: Instant::now(),
            play_anchor: None,
            speed_target: None,
            notice: None,
            _progress_sub: progress_sub,
            _subscriptions: subscriptions,
            _poll_task: poll_task,
        }
    }

    pub(super) fn focus_player(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    pub(super) fn status(&self) -> &PlayerStatus {
        &self.status
    }

    pub(super) fn text_input_focused(&self, window: &Window, cx: &App) -> bool {
        self.danmaku_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    }

    pub(super) fn load_streams(
        &mut self,
        streams: Streams,
        live: bool,
        start: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        self.load_streams_at(streams, live, start, false, cx);
    }

    pub(super) fn load_streams_at(
        &mut self,
        streams: Streams,
        live: bool,
        start: Option<f64>,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(hold) = self.speed_hold.take() {
            self.status.speed = hold.previous;
            self.player.set_speed(hold.previous);
        }
        if let Some(frame) = self.frame.take() {
            self.retired_frames.push(frame);
        }
        self.suspend_cdn();
        self.live = live;
        self.seeking = None;
        self.chapters.clear();
        self.previews = None;
        self.preview_time = None;
        self.release_storyboards(cx);
        self.notice = None;
        self.progress_max = 0.0;
        self.bar_overlays.close_all();
        self.subtitles.clear();
        self.subtitle_files.clear();
        self.subtitle = 0;
        self.subtitle_enabled = false;
        self.subtitle_drag = None;
        self.subtitle_cue = None;
        self.subtitle_bounds.set(None);
        self.clear_danmaku(cx);
        self.danmaku_source = None;
        self.danmaku_sending = false;
        self.play_anchor = None;
        self.speed_target = None;
        self.selected_quality = streams.video_id;
        self.audio_tracks = streams.audio_tracks.clone();
        self.selected_audio = streams.audio_kind;
        let audio = streams.audio_url().map(str::to_owned);
        self.qualities = streams.qualities;
        self.status = PlayerStatus {
            phase: PlaybackPhase::Loading,
            time_pos: start.unwrap_or_default(),
            paused,
            volume: self.status.volume,
            muted: self.status.muted,
            speed: self.status.speed,
            ..PlayerStatus::default()
        };
        self.player.switch_video(
            &streams.video,
            audio.as_deref(),
            start.unwrap_or_default(),
            paused,
        );
        self.native_requested = self.native.is_some() && !self.native_failed;
        self.native_bounds = None;
        if self.native_requested {
            self.player.set_native_output(true);
            if let Some(native) = &mut self.native {
                if let Ok(surface) = native.composition.platform_surface() {
                    let _ = surface.set_visible(false);
                }
                native.visible = false;
            }
        }
        self.start_cdn(cx);
        cx.notify();
    }

    pub(super) fn reload_streams(&mut self, streams: Streams, cx: &mut Context<Self>) {
        let start = if self.status.phase == PlaybackPhase::Ended {
            0.
        } else {
            self.seeking.unwrap_or(self.status.time_pos).max(0.)
        };
        let paused = self.status.paused;
        if let Some(hold) = self.speed_hold.take() {
            self.status.speed = hold.previous;
            self.player.set_speed(hold.previous);
        }
        self.suspend_cdn();
        self.seeking = None;
        self.notice = None;
        self.bar_overlays.close_all();
        self.play_anchor = Some((start, Instant::now()));
        self.speed_target = None;
        self.seek_danmaku(start, cx);
        self.selected_quality = streams.video_id;
        self.audio_tracks = streams.audio_tracks.clone();
        self.selected_audio = streams.audio_kind;
        let audio = streams.audio_url().map(str::to_owned);
        self.qualities = streams.qualities;
        self.status.phase = PlaybackPhase::Loading;
        self.status.error = None;
        self.player
            .switch_video(&streams.video, audio.as_deref(), start, paused);
        self.last_activity = Instant::now();
        self.start_cdn(cx);
        cx.notify();
    }

    pub(super) fn selected_quality(&self) -> u32 {
        self.selected_quality
    }

    pub(super) fn switch_quality(&mut self, id: u32, cx: &mut Context<Self>) {
        if self.live || id == self.selected_quality {
            return;
        }
        let Some(quality) = self
            .qualities
            .iter()
            .find(|quality| quality.id == id)
            .cloned()
        else {
            return;
        };
        let start = self.seeking.unwrap_or(self.status.time_pos).max(0.0);
        let paused = self.status.paused;
        let audio = self.audio_to_load().map(str::to_owned);
        self.suspend_cdn();
        self.selected_quality = id;
        self.bar_overlays.close_all();
        crate::settings::update(cx, |settings| settings.preferred_quality = Some(id));
        self.play_anchor = Some((start, Instant::now()));
        self.speed_target = None;
        self.seek_danmaku(start, cx);
        self.status.phase = PlaybackPhase::Loading;
        self.status.error = None;
        self.player
            .switch_video(&quality.url, audio.as_deref(), start, paused);
        self.start_cdn(cx);
        cx.notify();
    }

    pub(super) fn switch_audio(&mut self, kind: AudioKind, cx: &mut Context<Self>) {
        if self.live || (self.selected_audio == Some(kind) && !self.audio_given_up) {
            return;
        }
        let Some(track) = self.audio_tracks.iter().find(|track| track.kind == kind) else {
            return;
        };
        self.player.replace_audio(&track.url);
        self.selected_audio = Some(kind);
        self.audio_given_up = false;
        self.audio_attempts = 0;
        self.audio_missing_since = None;
        self.last_cdn_switch = None;
        self.cdn_switches = 0;
        self.bar_overlays.set(BarOverlay::Audio, false);
        crate::settings::update(cx, |settings| settings.preferred_audio = kind);
        self.restart_cdn(cx);
        cx.notify();
    }

    pub(super) fn set_bar_overlay(
        &mut self,
        overlay: BarOverlay,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        if self.bar_overlays.set(overlay, open) {
            if open {
                self.last_activity = Instant::now();
            }
            cx.notify();
        }
    }

    pub(super) fn set_pages(&mut self, pages: Vec<VideoPage>, cid: u64, cx: &mut Context<Self>) {
        self.pages = pages;
        self.selected_cid = Some(cid);
        self.bar_overlays.set(BarOverlay::Pages, false);
        cx.notify();
    }

    pub(super) fn clear_pages(&mut self, cx: &mut Context<Self>) {
        if !self.pages.is_empty() || self.selected_cid.is_some() {
            self.pages.clear();
            self.selected_cid = None;
            self.bar_overlays.set(BarOverlay::Pages, false);
            cx.notify();
        }
    }

    pub(super) fn set_selected_page(&mut self, cid: u64, cx: &mut Context<Self>) {
        if self.selected_cid != Some(cid) {
            self.selected_cid = Some(cid);
            cx.notify();
        }
    }

    pub(super) fn adjacent_page(&self, delta: isize) -> Option<u64> {
        let selected = self.selected_cid?;
        let index = self.pages.iter().position(|page| page.cid == selected)?;
        let index = index.checked_add_signed(delta)?;
        self.pages.get(index).map(|page| page.cid)
    }

    pub(super) fn request_page(&mut self, cid: u64, cx: &mut Context<Self>) {
        self.bar_overlays.set(BarOverlay::Pages, false);
        if self.selected_cid != Some(cid) {
            cx.emit(PlayerEvent::SelectPage(cid));
        }
        cx.notify();
    }

    pub(super) fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        self.anchor_clock();
        self.player.toggle_pause();
        self.status.paused = !self.status.paused;
        let playing = self.status.phase == PlaybackPhase::Playing && !self.status.paused;
        self.danmaku_layer.set_clock(playing, self.status.speed);
        self.danmaku_layer.refresh(self.playback_time());
        cx.notify();
    }

    pub(super) fn toggle_playback(&mut self, cx: &mut Context<Self>) {
        if self.status.phase == PlaybackPhase::Ended {
            self.restart(cx);
        } else {
            self.toggle_pause(cx);
        }
    }

    pub(super) fn restart(&mut self, cx: &mut Context<Self>) {
        if self.live || self.status.duration <= 0. {
            return;
        }
        self.anchor_clock();
        self.seeking = None;
        self.status.time_pos = 0.;
        self.status.paused = false;
        self.play_anchor = Some((0., Instant::now()));
        self.speed_target = None;
        self.seek_danmaku(0., cx);
        self.player.restart();
        cx.notify();
    }

    pub(super) fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        if self.status.paused != paused {
            self.toggle_pause(cx);
        }
    }

    /// Moves the playback handle into another tab's player, returning the
    /// previous one so the caller can keep it warm for that tab.
    pub(super) fn swap_player(
        &mut self,
        incoming: Player,
        volume: f64,
        muted: bool,
        cx: &mut Context<Self>,
    ) -> Player {
        if self.native_requested {
            self.player.set_native_output(false);
        }
        let outgoing = std::mem::replace(&mut self.player, incoming);
        self.reset_for_session(volume, muted, cx);
        outgoing
    }

    pub(super) fn reuse_player(&mut self, volume: f64, muted: bool, cx: &mut Context<Self>) {
        self.player.stop();
        self.player.set_video_enabled(true);
        self.player.set_rendering(true);
        self.reset_for_session(volume, muted, cx);
    }

    fn reset_for_session(&mut self, volume: f64, muted: bool, cx: &mut Context<Self>) {
        if let Some(hold) = self.speed_hold.take() {
            self.status.speed = hold.previous;
        }
        self.player.set_volume(volume);
        self.player.set_muted(muted);
        self.player.set_speed(self.status.speed);
        self.status_source = self.player.status();
        self.status = (*self.status_source).clone();
        self.status.volume = volume;
        self.status.muted = muted;
        self.volume_dirty = true;
        if let Some(frame) = self.frame.take() {
            self.retired_frames.push(frame);
        }
        self.live = false;
        self.seeking = None;
        self.play_anchor = None;
        self.speed_target = None;
        self.notice = None;
        self.previews = None;
        self.preview_time = None;
        self.preview_hovered = false;
        self.release_storyboards(cx);
        self.bar_overlays.close_all();
        self.subtitles.clear();
        self.subtitle_files.clear();
        self.subtitle = 0;
        self.subtitle_enabled = false;
        self.subtitle_drag = None;
        self.subtitle_cue = None;
        self.subtitle_bounds.set(None);
        self.clear_danmaku(cx);
        self.native_bounds = None;
        self.native_requested = self.native.is_some() && !self.native_failed;
        if self.native_requested {
            self.player.set_native_output(true);
        }
        if let Some(native) = &mut self.native {
            if let Ok(surface) = native.composition.platform_surface() {
                let _ = surface.set_visible(false);
            }
            native.visible = false;
        }
        self.player.redraw();
        self.last_pump = Instant::now();
        cx.notify();
    }

    pub(super) fn adopt_streams(&mut self, streams: &Streams, cx: &mut Context<Self>) {
        self.suspend_cdn();
        self.qualities.clone_from(&streams.qualities);
        self.selected_quality = streams.video_id;
        self.audio_tracks.clone_from(&streams.audio_tracks);
        self.selected_audio = streams.audio_kind;
        if self.status.audio_codec.is_none()
            && let Some(audio) = self.audio_to_load().map(str::to_owned)
        {
            self.player.replace_audio(&audio);
        }
        self.start_cdn(cx);
        cx.notify();
    }

    pub(super) fn sync_streams(&self, streams: &mut Streams) {
        if self.qualities.is_empty() {
            return;
        }
        streams.video_id = self.selected_quality;
        streams.audio_kind = self.selected_audio;
        streams.audio_tracks.clone_from(&self.audio_tracks);
        streams.qualities.clone_from(&self.qualities);
        if let Some(quality) = self
            .qualities
            .iter()
            .find(|quality| quality.id == self.selected_quality)
        {
            streams.video.clone_from(&quality.url);
        }
    }

    pub(super) fn suspend_cdn(&mut self) {
        self.cdn = None;
        self.cdn_enabled = false;
        self.cdn_scores.clear();
        self.cdn_switches = 0;
        self.last_cdn_switch = None;
        self.loading_since = None;
        self.buffering_since = None;
        self.audio_missing_since = None;
        self.stable_since = None;
        self.last_stall_failover = None;
        self.audio_attempts = 0;
        self.audio_given_up = false;
    }

    fn restart_cdn(&mut self, cx: &mut Context<Self>) {
        self.suspend_cdn();
        self.start_cdn(cx);
    }

    fn start_cdn(&mut self, cx: &mut Context<Self>) {
        self.cdn = None;
        self.cdn_scores.clear();
        if self.live {
            self.cdn_enabled = false;
            return;
        }
        self.cdn_enabled = true;
        let Ok(client) = rigili_core::client::get(cx) else {
            return;
        };
        let plan = self.cdn_plan();
        self.cdn = cdn::Session::start(&*cx, client, plan);
    }

    fn cdn_plan(&self) -> cdn::Plan {
        let video = self
            .qualities
            .iter()
            .find(|quality| quality.id == self.selected_quality)
            .map(|quality| {
                cdn::candidates(&quality.candidates, |url| {
                    cdn::Candidate::video(url, quality.bandwidth)
                })
            })
            .unwrap_or_default();
        let audio = if self.audio_given_up {
            Vec::new()
        } else {
            self.selected_audio
                .and_then(|kind| self.audio_tracks.iter().find(|track| track.kind == kind))
                .map(|track| {
                    cdn::candidates(&track.candidates, |url| {
                        cdn::Candidate::audio(url, track.bandwidth)
                    })
                })
                .unwrap_or_default()
        };
        cdn::Plan { video, audio }
    }

    fn video_candidates(&self) -> Vec<cdn::Candidate> {
        self.qualities
            .iter()
            .find(|quality| quality.id == self.selected_quality)
            .map(|quality| {
                cdn::candidates(&quality.candidates, |url| {
                    cdn::Candidate::video(url, quality.bandwidth)
                })
            })
            .unwrap_or_default()
    }

    fn audio_candidates(&self) -> Vec<cdn::Candidate> {
        self.selected_audio
            .and_then(|kind| self.audio_tracks.iter().find(|track| track.kind == kind))
            .map(|track| {
                cdn::candidates(&track.candidates, |url| {
                    cdn::Candidate::audio(url, track.bandwidth)
                })
            })
            .unwrap_or_default()
    }

    fn current_video_url(&self) -> Option<&str> {
        self.qualities
            .iter()
            .find(|quality| quality.id == self.selected_quality)
            .map(|quality| quality.url.as_str())
    }

    fn current_audio_url(&self) -> Option<&str> {
        let kind = self.selected_audio?;
        self.audio_tracks
            .iter()
            .find(|track| track.kind == kind)
            .map(|track| track.url.as_str())
    }

    fn audio_to_load(&self) -> Option<&str> {
        if self.audio_given_up {
            None
        } else {
            self.current_audio_url()
        }
    }

    fn can_switch(&self) -> bool {
        self.cdn_switches < MAX_CDN_SWITCHES
            && self
                .last_cdn_switch
                .is_none_or(|at| at.elapsed() >= SWITCH_COOLDOWN)
    }

    fn switch_to_best_video(&mut self, cx: &mut Context<Self>) {
        if !self.can_switch() {
            return;
        }
        let Some(current) = self.current_video_url().map(str::to_owned) else {
            return;
        };
        let Some(best) = self
            .cdn_scores
            .best(cdn::Kind::Video, Some(&current))
            .cloned()
        else {
            return;
        };
        let Some(candidate) = self
            .video_candidates()
            .into_iter()
            .find(|candidate| candidate.url == best.url)
        else {
            return;
        };
        if !self.cdn_scores.should_switch(
            cdn::Kind::Video,
            &current,
            &best,
            candidate.required_rate,
        ) {
            return;
        }
        self.switch_video_to(&best.url, cx);
    }

    fn failover_playback(&mut self, cx: &mut Context<Self>) {
        if !self.can_switch() {
            return;
        }
        let audio_stalled = matches!(
            self.status.phase,
            PlaybackPhase::Loading | PlaybackPhase::Playing | PlaybackPhase::Buffering
        ) && self.selected_audio.is_some()
            && !self.audio_given_up
            && self.status.audio_codec.is_none();
        if audio_stalled && self.failover_audio(cx) {
            self.last_stall_failover = Some((Failover::Audio, Instant::now()));
            return;
        }
        let prefer_audio = matches!(
            self.last_stall_failover,
            Some((Failover::Video, at)) if at.elapsed() < FAILOVER_MEMORY
        );
        let order = if prefer_audio {
            [Failover::Audio, Failover::Video]
        } else {
            [Failover::Video, Failover::Audio]
        };
        for action in order {
            let switched = match action {
                Failover::Video => self.failover_video(cx),
                Failover::Audio => self.failover_audio(cx),
            };
            if switched {
                self.last_stall_failover = Some((action, Instant::now()));
                return;
            }
        }
    }

    fn failover_video(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.can_switch() {
            return false;
        }
        let candidates = self.video_candidates();
        let Some(current) = self.current_video_url().map(str::to_owned) else {
            return false;
        };
        let Some(next) = cdn::next_url(
            &candidates,
            &current,
            &self.cdn_scores,
            cdn::Kind::Video,
        )
        .map(str::to_owned)
        else {
            return false;
        };
        self.switch_video_to(&next, cx);
        true
    }

    fn failover_audio(&mut self, cx: &mut Context<Self>) -> bool {
        if self.audio_given_up || self.selected_audio.is_none() || !self.can_switch() {
            return false;
        }
        self.audio_attempts = self.audio_attempts.saturating_add(1);
        let candidates = self.audio_candidates();
        let current = self.current_audio_url().map(str::to_owned);
        let next = current
            .as_deref()
            .and_then(|current| {
                cdn::next_url(&candidates, current, &self.cdn_scores, cdn::Kind::Audio)
            })
            .map(str::to_owned);
        let Some(next) = next else {
            self.give_up_audio(cx);
            return true;
        };
        if self.audio_attempts > MAX_AUDIO_ATTEMPTS {
            self.give_up_audio(cx);
            return true;
        }
        self.switch_audio_to(&next, cx);
        true
    }

    fn give_up_audio(&mut self, cx: &mut Context<Self>) {
        if self.selected_audio != Some(AudioKind::Regular)
            && let Some(track) = self
                .audio_tracks
                .iter()
                .find(|track| track.kind == AudioKind::Regular)
                .cloned()
        {
            self.selected_audio = Some(AudioKind::Regular);
            self.audio_given_up = false;
            self.audio_attempts = 0;
            self.audio_missing_since = None;
            self.player.replace_audio(&track.url);
            self.notice = Some((Notice::AudioFallback, Instant::now() + AUDIO_NOTICE));
            self.restart_cdn(cx);
            cx.notify();
            return;
        }
        self.audio_given_up = true;
        self.audio_missing_since = None;
        self.player.clear_audio();
        self.notice = Some((Notice::Audio, Instant::now() + AUDIO_NOTICE));
        cx.notify();
    }

    fn switch_video_to(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(quality) = self
            .qualities
            .iter_mut()
            .find(|quality| quality.id == self.selected_quality)
        else {
            return;
        };
        if quality.url == url {
            return;
        }
        let previous = rigili_monitor::host(&quality.url).to_owned();
        quality.url = url.to_owned();
        rigili_monitor::monitor!(
            "cdn",
            "switch Video host={previous} -> {}",
            rigili_monitor::host(url)
        );
        let start = self.seeking.unwrap_or(self.status.time_pos).max(0.0);
        let paused = self.status.paused;
        let audio = self.audio_to_load().map(str::to_owned);
        self.play_anchor = Some((start, Instant::now()));
        self.speed_target = None;
        self.seek_danmaku(start, cx);
        self.status.phase = PlaybackPhase::Loading;
        self.status.error = None;
        self.loading_since = None;
        self.buffering_since = None;
        self.audio_missing_since = None;
        self.audio_attempts = 0;
        self.player.switch_video(url, audio.as_deref(), start, paused);
        self.cdn = None;
        self.cdn_switches = self.cdn_switches.saturating_add(1);
        self.last_cdn_switch = Some(Instant::now());
        cx.notify();
    }

    fn switch_audio_to(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(kind) = self.selected_audio else {
            return;
        };
        let Some(track) = self
            .audio_tracks
            .iter_mut()
            .find(|track| track.kind == kind)
        else {
            return;
        };
        if track.url == url {
            return;
        }
        let previous = rigili_monitor::host(&track.url).to_owned();
        track.url = url.to_owned();
        rigili_monitor::monitor!(
            "cdn",
            "switch Audio host={previous} -> {}",
            rigili_monitor::host(url)
        );
        self.player.replace_audio(url);
        self.cdn = None;
        self.audio_missing_since = None;
        self.cdn_switches = self.cdn_switches.saturating_add(1);
        self.last_cdn_switch = Some(Instant::now());
        cx.notify();
    }

    // Switching a healthy stream reloads the demuxer, so probes only steer a slow
    // load; playback keeps its host until it actually stalls.
    fn maintain_cdn(&mut self, cx: &mut Context<Self>) {
        if !self.cdn_enabled {
            return;
        }
        while let Some(update) = self.cdn.as_ref().and_then(cdn::Session::try_recv) {
            rigili_monitor::monitor!(
                "cdn",
                "update {:?} host={} {:.0}KiB/s",
                update.kind,
                rigili_monitor::host(&update.measurement.url),
                update.measurement.bytes_per_second / 1024.0
            );
            self.cdn_scores.record(update.kind, update.measurement);
        }

        if self.live {
            return;
        }
        let now = Instant::now();
        let active = !self.status.paused;

        if self.status.phase == PlaybackPhase::Loading && active {
            let since = *self.loading_since.get_or_insert(now);
            if now.duration_since(since) >= LOADING_FAILOVER {
                self.failover_playback(cx);
                if self.status.phase == PlaybackPhase::Loading {
                    self.loading_since = Some(now);
                }
            } else if now.duration_since(since) >= LOADING_SWITCH_AFTER {
                self.switch_to_best_video(cx);
            }
        } else {
            self.loading_since = None;
        }

        if self.status.phase == PlaybackPhase::Buffering && active {
            let since = *self.buffering_since.get_or_insert(now);
            if now.duration_since(since) >= STALL_GRACE {
                self.failover_playback(cx);
                if self.status.phase == PlaybackPhase::Buffering {
                    self.buffering_since = Some(now);
                }
            }
        } else {
            self.buffering_since = None;
        }

        let audio_missing = self.selected_audio.is_some()
            && !self.audio_given_up
            && self.status.audio_codec.is_none()
            && active
            && matches!(
                self.status.phase,
                PlaybackPhase::Playing | PlaybackPhase::Buffering
            );
        if audio_missing {
            let since = *self.audio_missing_since.get_or_insert(now);
            if now.duration_since(since) >= AUDIO_GRACE {
                self.audio_missing_since = None;
                self.failover_audio(cx);
            }
        } else {
            self.audio_missing_since = None;
            if self.status.audio_codec.is_some() {
                self.audio_attempts = 0;
            }
        }

        if self.status.phase == PlaybackPhase::Playing && active {
            let since = *self.stable_since.get_or_insert(now);
            if now.duration_since(since) >= STABLE_WINDOW {
                self.cdn_switches = 0;
                self.last_stall_failover = None;
                self.stable_since = Some(now);
            }
        } else {
            self.stable_since = None;
        }
    }

    pub(super) fn playback_time(&self) -> f64 {
        let Some((position, anchor)) = self.play_anchor else {
            return self.status.time_pos;
        };
        let time = if self.status.phase == PlaybackPhase::Playing && !self.status.paused {
            position + anchor.elapsed().as_secs_f64() * self.status.speed
        } else {
            position
        };
        if self.status.duration > 0. {
            time.min(self.status.duration)
        } else {
            time
        }
    }

    pub(super) fn anchor_clock(&mut self) {
        self.play_anchor = Some((self.playback_time(), Instant::now()));
    }

    pub(super) fn select_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        if self.live {
            return;
        }
        self.bar_overlays.set(BarOverlay::Speed, false);
        if (self.speed_target.unwrap_or(self.status.speed) - speed).abs() < 1e-3 {
            cx.notify();
            return;
        }
        self.show_speed_notice(speed);
        if self.speed_hold.is_some() {
            self.apply_speed(speed, true, cx);
        } else {
            self.apply_speed_smooth(speed, true, cx);
        }
    }

    pub(super) fn begin_speed_hold(&mut self, cx: &mut Context<Self>) {
        if self.live || self.status.duration <= 0. || self.speed_hold.is_some() {
            return;
        }
        let generation = self.speed_hold_generation.wrapping_add(1);
        self.speed_hold_generation = generation;
        self.speed_hold = Some(SpeedHold {
            previous: self.speed_target.unwrap_or(self.status.speed),
            active: false,
        });
        self.player.set_hold_mode(true);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOLD_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if this.speed_hold_generation != generation {
                    return;
                }
                let Some(hold) = this.speed_hold.as_mut() else {
                    return;
                };
                if hold.active {
                    return;
                }
                hold.active = true;
                this.apply_hold_speed(HOLD_SPEED, cx);
            });
        })
        .detach();
    }

    pub(super) fn end_speed_hold(&mut self, cx: &mut Context<Self>) {
        let Some(hold) = self.speed_hold.take() else {
            return;
        };
        if hold.active {
            self.apply_speed(hold.previous, false, cx);
        } else {
            self.player.set_hold_mode(false);
            self.seek_by(SEEK_STEP, cx);
        }
    }

    fn cancel_speed_hold(&mut self, cx: &mut Context<Self>) {
        if let Some(hold) = self.speed_hold.take() {
            if hold.active {
                self.apply_speed(hold.previous, false, cx);
            } else {
                self.player.set_hold_mode(false);
            }
        }
    }

    fn apply_speed(&mut self, speed: f64, remember: bool, cx: &mut Context<Self>) {
        self.change_speed(speed, remember, false, cx);
    }

    fn apply_speed_smooth(&mut self, speed: f64, remember: bool, cx: &mut Context<Self>) {
        if self.live {
            return;
        }
        self.anchor_clock();
        self.player.set_speed_smooth(speed);
        self.speed_target = Some(speed);
        if remember {
            crate::settings::update(cx, |settings| settings.speed = speed);
        }
        self.last_activity = Instant::now();
        cx.notify();
    }

    fn apply_hold_speed(&mut self, speed: f64, cx: &mut Context<Self>) {
        self.change_speed(speed, false, true, cx);
    }

    fn change_speed(
        &mut self,
        speed: f64,
        remember: bool,
        hold: bool,
        cx: &mut Context<Self>,
    ) {
        if self.live {
            return;
        }
        self.anchor_clock();
        self.status.speed = speed;
        self.speed_target = Some(speed);
        if hold {
            self.player.set_hold_speed(speed);
        } else {
            self.player.set_speed(speed);
        }
        if remember {
            crate::settings::update(cx, |settings| settings.speed = speed);
        }
        self.last_activity = Instant::now();
        cx.notify();
    }

    pub(super) fn seek_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        if self.live || self.status.duration <= 0. {
            return;
        }
        let current = self.seeking.unwrap_or(self.status.time_pos);
        let target = (current + delta).clamp(0., self.status.duration);
        self.seeking = None;
        self.status.time_pos = target;
        self.play_anchor = Some((target, Instant::now()));
        self.seek_danmaku(target, cx);
        self.player.seek(target);
        self.last_activity = Instant::now();
        cx.notify();
    }

    pub(super) fn adjust_speed(&mut self, faster: bool, cx: &mut Context<Self>) {
        if self.live {
            return;
        }
        let current = self.speed_target.unwrap_or(self.status.speed);
        let index = SPEEDS
            .iter()
            .position(|speed| (speed - current).abs() < 1e-3)
            .unwrap_or(SPEEDS.len() - 1);
        let next = if faster {
            (index + 1).min(SPEEDS.len() - 1)
        } else {
            index.saturating_sub(1)
        };
        let speed = SPEEDS[next];
        if (speed - current).abs() > 1e-3 {
            self.last_activity = Instant::now();
            self.show_speed_notice(speed);
            if self.speed_hold.is_some() {
                self.apply_speed(speed, true, cx);
            } else {
                self.apply_speed_smooth(speed, true, cx);
            }
        }
    }

    fn show_speed_notice(&mut self, speed: f64) {
        self.notice = Some((Notice::Speed(speed), Instant::now() + SPEED_NOTICE));
    }

    fn show_volume_notice(&mut self, volume: f64) {
        self.notice = Some((Notice::Volume(volume), Instant::now() + VOLUME_NOTICE));
    }

    pub(super) fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        let muted = !self.status.muted;
        self.status.muted = muted;
        self.player.set_muted(muted);
        self.last_activity = Instant::now();
        cx.notify();
    }

    pub(super) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.toggle_fullscreen();
        cx.notify();
    }

    pub(super) fn set_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        if self.title != title {
            self.title = title;
            cx.notify();
        }
    }

    fn release_storyboards(&mut self, cx: &mut Context<Self>) {
        self.storyboard_clear = None;
        rigili_core::image_cache::clear_storyboards(cx);
    }

    fn schedule_storyboard_clear(&mut self, cx: &mut Context<Self>) {
        if self.storyboard_clear.is_some() {
            return;
        }
        let cache = rigili_core::image_cache::storyboards(cx);
        self.storyboard_clear = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(STORYBOARD_IDLE).await;
            cache.update(cx, |cache, cx| cache.clear(cx));
        }));
    }

    pub(super) fn set_previews(&mut self, previews: VideoShot, cx: &mut Context<Self>) {
        self.previews = Some(previews);
        cx.notify();
    }

    pub(super) fn set_chapters(&mut self, chapters: Vec<Chapter>, cx: &mut Context<Self>) {
        self.chapters = chapters;
        cx.notify();
    }

    pub(super) fn set_subtitles(
        &mut self,
        subtitles: Vec<SubtitleTrack>,
        selected: Option<usize>,
        files: Vec<Option<SubtitleFile>>,
        cx: &mut Context<Self>,
    ) {
        self.subtitles = subtitles;
        self.subtitle = selected
            .or_else(|| SubtitleTrack::default_index(&self.subtitles))
            .unwrap_or_default()
            .min(self.subtitles.len().saturating_sub(1));
        self.subtitle_enabled = selected.is_some() && !self.subtitles.is_empty();
        self.subtitle_files = files;
        self.subtitle_cue = None;
        self.subtitle_drag = None;
        self.bar_overlays.set(BarOverlay::Subtitle, false);
        cx.notify();
    }

    pub(super) fn set_subtitle_file(
        &mut self,
        index: usize,
        file: SubtitleFile,
        cx: &mut Context<Self>,
    ) {
        if self.subtitle_files.len() <= index {
            self.subtitle_files.resize(index + 1, None);
        }
        self.subtitle_files[index] = Some(file);
        self.subtitle_cue = self.active_subtitle_index();
        cx.notify();
    }

    pub(super) fn subtitle_selection(&self) -> Option<usize> {
        self.subtitle_enabled.then_some(self.subtitle)
    }

    pub(super) fn toggle_subtitles(&mut self, cx: &mut Context<Self>) {
        if self.subtitles.is_empty() {
            return;
        }
        let selected = (!self.subtitle_enabled).then_some(self.subtitle);
        self.select_subtitle(selected, cx);
    }

    pub(super) fn select_subtitle(&mut self, selected: Option<usize>, cx: &mut Context<Self>) {
        self.bar_overlays.set(BarOverlay::Subtitle, false);
        match selected {
            Some(index) if index < self.subtitles.len() => {
                self.subtitle = index;
                self.subtitle_enabled = true;
            }
            Some(_) => return,
            None => self.subtitle_enabled = false,
        }
        crate::settings::update(cx, |settings| {
            settings.subtitle.enabled = self.subtitle_enabled;
        });
        if self.subtitle_enabled
            && self
                .subtitle_files
                .get(self.subtitle)
                .and_then(Option::as_ref)
                .is_none()
        {
            cx.emit(PlayerEvent::RequestSubtitle(self.subtitle));
        }
        cx.notify();
    }

    pub(super) fn begin_subtitle_drag(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(bounds) = self.subtitle_bounds.get() else {
            return;
        };
        self.subtitle_drag = Some(point(pointer.x - bounds.left(), pointer.y - bounds.top()));
        self.last_activity = Instant::now();
        cx.notify();
    }

    pub(super) fn drag_subtitle(&mut self, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(offset) = self.subtitle_drag else {
            return;
        };
        let Some(video) = self.video_bounds.get() else {
            return;
        };
        let Some(bounds) = self.subtitle_bounds.get() else {
            return;
        };
        let width = f32::from(video.size.width);
        let height = f32::from(video.size.height);
        let box_width = f32::from(bounds.size.width);
        let box_height = f32::from(bounds.size.height);
        if width <= 0. || height <= 0. {
            return;
        }
        let left = (f32::from(pointer.x - video.left()) - f32::from(offset.x))
            .clamp(0.0, (width - box_width).max(0.0));
        let top = (f32::from(pointer.y - video.top()) - f32::from(offset.y))
            .clamp(0.0, (height - box_height).max(0.0));
        self.last_activity = Instant::now();
        self.set_subtitle_position((left + box_width / 2.0) / width, top / height, cx);
    }

    pub(super) fn end_subtitle_drag(&mut self, cx: &mut Context<Self>) {
        if self.subtitle_drag.take().is_some() {
            self.last_activity = Instant::now();
            cx.notify();
        }
    }

    fn set_subtitle_position(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        self.subtitle_x = x.clamp(0.0, 1.0);
        self.subtitle_y = y.clamp(0.0, 1.0);
        let (x, y) = (self.subtitle_x, self.subtitle_y);
        crate::settings::update(cx, |settings| {
            settings.subtitle.x = x;
            settings.subtitle.y = y;
        });
        cx.notify();
    }

    pub(super) fn active_subtitle_index(&self) -> Option<usize> {
        if !self.subtitle_enabled {
            return None;
        }
        let file = self.subtitle_files.get(self.subtitle)?.as_ref()?;
        file.cue_index_at(self.playback_time())
    }

    pub(super) fn set_progress_bounds(&mut self, bounds: Bounds<Pixels>) {
        self.progress_bounds = Some(bounds);
    }
}

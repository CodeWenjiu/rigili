use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{
    Color, Container, Frame, Gradient, IconName, Key, Place, Rect, Shortcut, Side, Sizing, Ui,
};
use rigili_bilibili::Client;
use rigili_player::{AudioState, PlaybackPhase, Player, PlayerStatus, TabMode, TransferKind};

use crate::tooltip::{self, Hint};
use crate::{
    Action, Target,
    comments::Comments,
    details::Details,
    info::{Group, Rows, Selection},
    preferences::{Preferences, Style},
    queue::{Queue, Sound},
    request::{Job, Stream},
    source::{self, LiveStream, Source},
    timed::Timed,
    video::Video,
};

const SPEEDS: [f64; 10] = [0.5, 0.75, 1., 1.25, 1.5, 2., 2.5, 3., 3.5, 4.];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum Panel {
    #[default]
    Details,
    Comments,
    Playlist,
}

const SIDEBAR_WIDTH: f32 = 340.;
const TITLE_HEIGHT: f32 = 34.;
pub(crate) const SIDEBAR_FOCUS_WIDTH: f32 = 2.;

pub(crate) fn sidebar_card<'u, 'a>(
    ui: &'u mut Ui<'a>,
    outline: Option<Color>,
) -> Container<'u, 'a> {
    ui.column()
        .w_fill()
        .p(8)
        .rounded(6)
        .when_some(outline, |card, color| {
            card.border(SIDEBAR_FOCUS_WIDTH, color)
        })
}

pub(crate) fn sidebar_expand(ui: &mut Ui<'_>, subject: &str, expanded: bool) -> bool {
    let style = cpui::Theme {
        control_height_sm: 20.,
        accent: Color::hex(0x00aeec),
        accent_hover: Color::hex(0x40c5f1),
        ..ui.theme()
    };
    let (label, icon) = if expanded {
        ("收起", IconName::ChevronUp)
    } else {
        ("展开", IconName::ChevronDown)
    };
    ui.with_theme(style, |ui| {
        ui.button(label)
            .link()
            .small()
            .icon_end(icon)
            .aria_label(format_args!("{label}{subject}"))
            .response()
            .hint(ui, format_args!("展开或收起{subject}  E"))
            .clicked()
    })
}

#[derive(Clone, Copy)]
struct PlayerLayout {
    width: f32,
    height: f32,
    video_width: f32,
}

impl PlayerLayout {
    fn new((width, height): (f32, f32), fullscreen: bool, expanded: bool) -> Self {
        let sidebar = expanded && width >= SIDEBAR_WIDTH + 300.;
        Self {
            width,
            height: if fullscreen {
                height
            } else {
                (height - TITLE_HEIGHT).max(0.)
            },
            video_width: if sidebar {
                width - SIDEBAR_WIDTH
            } else {
                width
            },
        }
    }

    fn sidebar_visible(self) -> bool {
        self.video_width < self.width
    }

    fn body<'u, 'a>(self, ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
        ui.row()
            .size(self.width, self.height)
            .min_w(0)
            .min_h(0)
            .gap(0)
            .overflow_hidden()
    }

    fn video<'u, 'a>(self, ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
        ui.stack()
            .size(self.video_width, self.height)
            .min_w(0)
            .min_h(0)
            .gap(0)
            .overflow_hidden()
    }

    fn controls<'u, 'a>(self, ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
        let background = ui.theme().background;
        ui.overlay(Place::Edge(Side::Bottom))
            .w(self.video_width)
            .min_w(0)
            .px(12)
            .pb(8)
            .gap(6)
            .bg_gradient(Gradient::linear(
                180.,
                background.alpha(0.),
                background.alpha(0.94),
            ))
    }

    fn sidebar<'u, 'a>(self, ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
        let background = ui.theme().background;
        ui.column()
            .size(SIDEBAR_WIDTH, self.height)
            .min_w(0)
            .min_h(0)
            .overflow_hidden()
            .gap(0)
            .bg(background)
    }
}

#[derive(Default)]
struct Sidebar {
    collapsed: bool,
    narrow_open: bool,
}

impl Sidebar {
    fn visible(&self, narrow: bool) -> bool {
        if narrow {
            self.narrow_open
        } else {
            !self.collapsed
        }
    }

    fn set_visible(&mut self, narrow: bool, visible: bool) {
        if narrow {
            self.narrow_open = visible;
        } else {
            self.collapsed = !visible;
        }
    }
}

fn narrow_window(width: f32, fullscreen: bool) -> bool {
    !fullscreen && width < 1000.
}

fn icon(ui: &mut Ui<'_>, label: &str, name: IconName) -> bool {
    tooltip::icon(ui, label, name).clicked()
}

#[derive(Default)]
struct PanelHeader {
    comments: u64,
    future: usize,
    later: Option<crate::watch_later::Button>,
    refreshing: bool,
    can_refresh: bool,
    group: Option<Group>,
    has_related: bool,
}

enum HeaderAction {
    Later,
    Refresh,
    Jump(Selection),
}

impl PanelHeader {
    fn show(&self, ui: &mut Ui<'_>, panel: &mut Panel) -> Option<HeaderAction> {
        let tabs = [
            (Panel::Details, "简介", 0),
            (Panel::Comments, "评论", self.comments),
            (Panel::Playlist, "播放列表", self.future as u64),
        ];
        let theme = ui.theme();
        let mut action = None;
        ui.row()
            .w_fill()
            .h(31)
            .px(16)
            .gap(4)
            .items_center()
            .children(|ui| {
                ui.scroll()
                    .flex_row()
                    .w_fill()
                    .min_w(0)
                    .h_fill()
                    .gap(12)
                    .scrollbar(cpui::Scrollbar::Never)
                    .children(|ui| {
                        for (next, label, count) in tabs {
                            let selected = next == *panel;
                            let (_, response) = ui
                                .column()
                                .h_fill()
                                .gap(0)
                                .hover(|s| s.bg(theme.surface))
                                .children_with_response(|ui| {
                                    ui.row()
                                        .h_fill()
                                        .items_center()
                                        .gap(if count == 0 { 0 } else { 4 })
                                        .children(|ui| {
                                            let color = if selected {
                                                theme.foreground
                                            } else {
                                                theme.foreground.alpha(0.85)
                                            };
                                            ui.text(label).text_size(14).text_color(color);
                                            let count = if count > 0 {
                                                crate::feed::format_count(count)
                                            } else {
                                                String::new()
                                            };
                                            ui.text(count).text_size(12).muted();
                                        });
                                    ui.column()
                                        .w_fill()
                                        .h(2)
                                        .when(selected, |line| line.bg(theme.accent))
                                        .children(|_| {});
                                });
                            if response.hovered() {
                                ui.set_cursor(cpui::CursorIcon::Pointer);
                            }
                            if next == Panel::Details && (self.group.is_some() || self.has_related)
                            {
                                crate::back::context_menu(ui, &response, |ui| {
                                    if let Some(group) = self.group
                                        && ui.menu_item("选集").clicked()
                                    {
                                        action =
                                            Some(HeaderAction::Jump(Selection::Group(group, None)));
                                    }
                                    if self.has_related && ui.menu_item("相关推荐").clicked() {
                                        action = Some(HeaderAction::Jump(Selection::Related(0)));
                                    }
                                });
                            }
                            if response.clicked() {
                                *panel = next;
                                ui.request_repaint();
                            }
                        }
                    });
                let style = cpui::Theme {
                    control_height: 31.,
                    ..theme
                };
                if let Some(later) = self.later {
                    let clock = cpui::Theme {
                        foreground: if later == crate::watch_later::Button::Remove {
                            theme.accent
                        } else {
                            theme.foreground
                        },
                        ..style
                    };
                    if ui.with_theme(clock, |ui| {
                        tooltip::button(ui, later.label(), IconName::Clock, |b| {
                            b.disabled(later.busy()).response()
                        })
                        .hint(ui, later.label())
                        .clicked()
                    }) {
                        action = Some(HeaderAction::Later);
                    }
                }
                if self.can_refresh
                    && matches!(panel, Panel::Details | Panel::Comments)
                    && ui.with_theme(style, |ui| {
                        tooltip::button(ui, "重新加载", IconName::Refresh, |b| {
                            b.disabled(self.refreshing).response()
                        })
                        .hint(ui, "重新加载")
                        .clicked()
                    })
                {
                    action = Some(HeaderAction::Refresh);
                }
            });
        ui.separator();
        action
    }
}

#[derive(Default)]
struct Controls {
    pointer: Option<(f32, f32)>,
    until: Option<Instant>,
    interacting: bool,
    notice: Option<(String, Instant)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlState {
    Visible,
    Idle,
    Outside,
}

impl Controls {
    fn notify(&mut self, message: impl Into<String>) {
        self.notice = Some((message.into(), Instant::now() + Duration::from_millis(1500)));
    }

    fn feedback(&mut self, now: Instant, accelerating: bool) -> Option<&str> {
        self.notice.take_if(|(_, until)| now >= *until);
        self.notice
            .as_ref()
            .map(|(text, _)| text.as_str())
            .or_else(|| accelerating.then_some("4× 加速中 · 松开恢复"))
    }

    fn toggle_mute(&mut self, player: &Player, muted: bool) {
        player.set_muted(!muted);
        self.notify(if muted {
            "已取消静音"
        } else {
            "已静音"
        });
    }

    fn set_speed(&mut self, player: &Player, saved: &mut f64, speed: f64) {
        *saved = speed;
        player.set_speed(speed);
        self.notify(format!("播放速度 {speed}×"));
    }

    fn update(
        &mut self,
        now: Instant,
        pointer: Option<(f32, f32)>,
        layout: PlayerLayout,
        input: &cpui::Input,
    ) -> ControlState {
        let pointer = pointer
            .filter(|&(x, y)| x >= 0. && x < layout.video_width && y >= 0. && y < layout.height);
        if pointer.is_none() {
            self.until = None;
        } else if self.pointer != pointer
            || input.down
            || input.pressed
            || input.secondary
            || input.middle_down
            || input.middle_pressed
            || input.scroll != 0.
            || input.scroll_x != 0.
        {
            self.until = Some(now + Duration::from_secs(3));
        }
        self.pointer = pointer;
        if std::mem::take(&mut self.interacting) || self.until.is_some_and(|end| now < end) {
            ControlState::Visible
        } else if pointer.is_some() {
            ControlState::Idle
        } else {
            ControlState::Outside
        }
    }
}

struct Background {
    tab: u64,
    warm_until: Option<Instant>,
    player: Player,
    source: Source,
    quality: usize,
    audio: usize,
}

impl Background {
    fn mode(&self) -> TabMode {
        if self.warm_until.is_some() {
            TabMode::Warm
        } else {
            TabMode::AudioOnly
        }
    }

    fn keep_audio_only(&mut self) {
        self.warm_until = None;
        self.player.set_tab_mode(TabMode::AudioOnly);
    }
}

struct TabView {
    tab: u64,
    metadata: Source,
    comments: Comments,
    details: Details,
    panel: Panel,
}

type Loading = Stream<Source, Result<Source, String>>;

struct LiveSwitch {
    room: u64,
    qn: u32,
    stream: Job<Result<Source, String>>,
}

fn keep_background(live: bool, status: &PlayerStatus, mode: TabMode) -> bool {
    !live
        && status.error.is_none()
        && matches!(
            status.phase,
            PlaybackPhase::Playing | PlaybackPhase::Buffering
        )
        && if status.paused {
            mode == TabMode::Warm && status.video_size.is_some()
        } else {
            matches!(status.audio_state, AudioState::Ready | AudioState::Loading)
        }
}

fn reopen_tracks(
    player: &Player,
    source: &Source,
    quality: usize,
    audio: usize,
    status: &PlayerStatus,
) {
    player.switch_video(
        &source.videos[quality].1,
        source.audios.get(audio).map(|a| a.1.as_str()),
        if source.live.is_some() {
            0.
        } else {
            status.time_pos
        },
        status.paused,
    );
}

#[derive(Default)]
pub(crate) struct Playback {
    background: Vec<Background>,
    reap_at: Option<Instant>,
    queue: Queue,
    engine: Option<Player>,
    video: Video,
    scrub: Option<f64>,
    loading: Option<Loading>,
    live_switch: Option<LiveSwitch>,
    source: Option<Source>,
    pending: Option<Source>,
    previous_view: Option<Box<TabView>>,
    changing_part: bool,
    error: Option<String>,
    resume: Option<f64>,
    suspended: bool,
    fullscreen: bool,
    panel: Panel,
    sidebar: Sidebar,
    controls: Controls,
    comments: Comments,
    details: Details,
    timed: Timed,
    quality: usize,
    audio: usize,
    preferences: Preferences,
    finished: Option<(u64, u64)>,
    restore_part: bool,
    retry_after: Option<Instant>,
}

impl Playback {
    pub(crate) const START_FULLSCREEN: bool = true;

    pub(crate) fn load() -> Self {
        Self::with_preferences(Preferences::load())
    }

    fn with_preferences(preferences: Preferences) -> Self {
        let mut playback = Self {
            fullscreen: Self::START_FULLSCREEN,
            ..Self::default()
        };
        playback.timed.danmaku = preferences.controls.danmaku;
        playback.timed.subtitles = preferences.controls.subtitles;
        playback.preferences = preferences;
        playback
    }

    pub(crate) fn reset_session(&mut self) {
        *self = Self::with_preferences(std::mem::take(&mut self.preferences));
    }

    fn save(&mut self) {
        if let (Some(source), Some(player)) = (&self.source, &self.engine) {
            self.preferences.remember(source, &player.status(), true);
        }
        self.preferences.flush();
    }

    pub(crate) fn has_tab(&self) -> bool {
        self.queue.current().is_some()
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self.queue.current(), Some(Target::Live(_)))
    }

    pub(crate) fn media_details(&self) -> String {
        self.engine
            .as_ref()
            .map_or_else(String::new, |player| media_details(&player.status()))
    }

    fn seconds(&self) -> Option<f64> {
        if self.source.as_ref()?.live.is_some() {
            return None;
        }
        Some(self.engine.as_ref()?.status().time_pos)
    }

    fn remember_sound(&mut self) -> Option<u64> {
        if self.source.is_some()
            && let Some(player) = &self.engine
        {
            let status = player.status();
            self.queue.set_sound(Sound {
                volume: status.volume,
                muted: status.muted,
                paused: status.paused && !(self.is_live() && status.phase == PlaybackPhase::Ended),
            });
        }
        self.queue.id()
    }

    fn change_view(&mut self, previous: Option<u64>) {
        let current = self.queue.id();
        let source = self.source.as_ref().or(self.pending.as_ref());
        self.changing_part = false;
        if current == previous
            && let Some(target) = self.queue.current()
            && let Some(part) = source.and_then(|s| s.part_metadata(target))
        {
            self.changing_part = true;
            self.pending = Some(part);
            self.details.change_part();
            return;
        }

        let restore = if self
            .previous_view
            .as_ref()
            .is_some_and(|v| Some(v.tab) == current)
        {
            self.previous_view.take()
        } else {
            None
        };
        if let Some(tab) = previous
            && current != previous
            && self.queue.contains(tab)
            && let Some(source) = source
            && source.aid != 0
        {
            self.comments.leave_tab();
            self.details.change_part();
            self.previous_view = Some(Box::new(TabView {
                tab,
                metadata: source.metadata(),
                comments: std::mem::take(&mut self.comments),
                details: std::mem::take(&mut self.details),
                panel: self.panel,
            }));
        }
        if let Some(view) = restore {
            self.pending = Some(view.metadata);
            self.comments = view.comments;
            self.details = view.details;
            self.panel = view.panel;
        } else {
            self.pending = None;
            self.comments = Comments::default();
            self.details = Details::default();
        }
    }

    fn foreground_mode(&self) -> TabMode {
        if self.background.iter().any(|bg| bg.mode() == TabMode::Warm) {
            TabMode::SharedForeground
        } else {
            TabMode::Foreground
        }
    }

    fn retire_background(&mut self, bg: Background, status: &PlayerStatus) {
        self.preferences.remember(&bg.source, status, true);
        self.queue.finish_background(
            bg.tab,
            (status.phase != PlaybackPhase::Ended).then_some(status.time_pos),
        );
        bg.player.stop();
        tokio::task::spawn_blocking(move || drop(bg));
    }

    fn release_warm_slot(&mut self) {
        let Some(index) = self
            .background
            .iter()
            .position(|bg| bg.mode() == TabMode::Warm)
        else {
            return;
        };
        let bg = &mut self.background[index];
        let status = bg.player.status();
        if self.queue.contains(bg.tab) && keep_background(false, &status, TabMode::AudioOnly) {
            bg.keep_audio_only();
        } else {
            let retired = self.background.swap_remove(index);
            self.retire_background(retired, &status);
        }
    }

    fn switch(&mut self, previous: Option<u64>) {
        self.change_view(previous);
        let restore = self
            .background
            .iter()
            .position(|bg| Some(bg.tab) == self.queue.id())
            .map(|index| self.background.swap_remove(index));
        if let Some(tab) = previous
            && self.queue.id() != previous
            && let Some(target) = self.queue.target(tab)
            && let Some(player) = &self.engine
            && self.source.is_some()
            && keep_background(
                matches!(target, Target::Live(_)),
                &player.status(),
                TabMode::Warm,
            )
        {
            self.save();
            if let (Some(player), Some(source)) = (self.engine.take(), self.source.take()) {
                self.video.detach(&player);
                self.release_warm_slot();
                player.set_tab_mode(TabMode::Warm);
                self.background.push(Background {
                    tab,
                    warm_until: Some(Instant::now() + Duration::from_secs(8)),
                    player,
                    source,
                    quality: self.quality,
                    audio: self.audio,
                });
            }
        }
        self.reset_stream();
        if let Some(bg) = restore {
            let status = bg.player.status();
            if keep_background(false, &status, bg.mode()) {
                if let Some(retired) = self.engine.replace(bg.player) {
                    tokio::task::spawn_blocking(move || drop(retired));
                }
                self.source = Some(bg.source);
                self.pending = None;
                self.quality = bg.quality;
                self.audio = bg.audio;
                self.suspended = true;
            } else {
                self.retire_background(bg, &status);
            }
        }
        self.reap_at = None;
    }

    pub(crate) fn poll_background(&mut self, ui: &mut Ui<'_>) {
        if self.background.is_empty() && !self.suspended {
            return;
        }
        let now = Instant::now();
        if let Some(left) = self.reap_at.and_then(|at| at.checked_duration_since(now)) {
            ui.request_repaint_after(left);
            return;
        }
        let mut next = now + Duration::from_secs(5);
        let previous = self.foreground_mode();
        if self.suspended
            && let (Some(source), Some(player)) = (&self.source, &self.engine)
        {
            self.preferences.remember(source, &player.status(), false);
        }
        for i in (0..self.background.len()).rev() {
            let bg = &mut self.background[i];
            let status = bg.player.status();
            if self.queue.contains(bg.tab) && keep_background(false, &status, bg.mode()) {
                if !status.paused
                    && let Some(deadline) = bg.warm_until
                {
                    if now >= deadline {
                        bg.keep_audio_only();
                    } else {
                        next = next.min(deadline);
                    }
                }
                continue;
            }
            let retired = self.background.swap_remove(i);
            self.retire_background(retired, &status);
        }
        if previous != self.foreground_mode()
            && !self.suspended
            && let Some(player) = &self.engine
        {
            player.set_tab_mode(TabMode::Foreground);
        }
        self.reap_at = Some(next);
        ui.request_repaint_after(next - now);
    }

    pub(crate) fn open(&mut self, target: Target, new_tab: bool) {
        let previous = self.remember_sound();
        let metadata = self.source.as_ref().or(self.pending.as_ref());
        let restore_part = !metadata.is_some_and(|s| Rows::new(s).contains(&target));
        if self
            .queue
            .open_or_select(target, new_tab, self.seconds(), metadata)
        {
            self.switch(previous);
            self.restore_part = restore_part;
        }
    }

    pub(crate) fn enqueue(&mut self, title: String, target: Target) {
        self.queue.enqueue(title, target);
    }

    pub(crate) fn reload(&mut self) {
        self.remember_sound();
        let seconds = self.seconds();
        if let Some(source) = &self.source {
            self.pending = Some(source.metadata());
        }
        self.changing_part = false;
        self.details.change_part();
        self.reset_stream();
        self.resume = seconds;
    }

    fn reset_stream(&mut self) {
        self.save();
        self.finished = None;
        self.scrub = None;
        self.controls.interacting = false;
        self.controls.notice = None;
        self.retry_after = None;
        self.restore_part = false;
        if let Some(player) = &self.engine {
            player.stop();
            player.set_tab_mode(self.foreground_mode());
            self.video.detach(player);
        }
        self.suspended = false;
        self.loading = None;
        self.live_switch = None;
        self.source = None;
        self.error = None;
        self.resume = None;
        self.quality = 0;
        self.audio = 0;
        let (danmaku, subtitles) = (self.timed.danmaku, self.timed.subtitles);
        self.timed = Timed::default();
        self.timed.danmaku = danmaku;
        self.timed.subtitles = subtitles;
    }

    pub(crate) fn close(&mut self) {
        for bg in self.background.drain(..) {
            self.preferences
                .remember(&bg.source, &bg.player.status(), true);
            bg.player.stop();
            tokio::task::spawn_blocking(move || drop(bg));
        }
        self.reset_stream();
        self.comments = Comments::default();
        self.details = Details::default();
        self.previous_view = None;
        self.pending = None;
        self.changing_part = false;
        self.controls = Controls::default();
        self.video = Video::default();
        if let Some(player) = self.engine.take() {
            tokio::task::spawn_blocking(move || drop(player));
        }
    }

    fn remembered_part(&self, target: &Target) -> Option<u64> {
        match target {
            Target::History { bvid, .. } => self.preferences.last_cid(bvid),
            Target::Video { bvid, .. } if self.restore_part => self.preferences.last_cid(bvid),
            _ => None,
        }
    }

    fn resolve(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>) {
        if self.source.is_some() || self.error.is_some() {
            return;
        }
        if self.loading.is_none() {
            let Some(target) = self.queue.current().cloned() else {
                return;
            };
            let client = client.clone();
            let last = self.remembered_part(&target);
            let part = self
                .pending
                .as_ref()
                .filter(|_| self.changing_part)
                .cloned();
            let live_quality = self.preferences.controls.live_quality;
            self.loading = Some(Stream::new(ui, 1, |updates| async move {
                match (part, &target) {
                    (Some(source), Target::Video { start, .. }) => {
                        source.resolve_part(&client, *start).await
                    }
                    _ => {
                        source::resolve(&client, &target, last, live_quality, |source| {
                            updates.publish([source.metadata()]);
                        })
                        .await
                    }
                }
            }));
        }
        let Some(loading) = &mut self.loading else {
            return;
        };
        let result = loading.poll();
        if let Some(source) = loading.drain().next() {
            self.queue.title(&source.title);
            self.pending = Some(source);
        }
        let Some(result) = result else { return };
        self.loading = None;
        self.changing_part = false;
        match result {
            Ok(mut source) if !source.videos.is_empty() => {
                if let Some(metadata) = self.pending.take()
                    && source.episode.is_none()
                    && source.aid != 0
                    && (source.aid, source.cid) == (metadata.aid, metadata.cid)
                    && source.bvid == metadata.bvid
                {
                    source.title = metadata.title;
                    source.parts = metadata.parts;
                    source.detail = metadata.detail;
                    source.next_related = metadata.next_related;
                }
                self.queue.title(&source.title);
                let mode = self.foreground_mode();
                let player = self.engine.get_or_insert_with(Player::new);
                self.video.attach(ui, player);
                player.set_tab_mode(mode);
                let start = self
                    .resume
                    .take()
                    .or(self.queue.resume())
                    .or_else(|| self.preferences.start(&source, self.queue.current()?));
                self.queue.resolved(&source);
                let controls = self.preferences.controls;
                (self.quality, self.audio) =
                    source.preferred_tracks(controls.quality, controls.audio);
                let sound = self.queue.sound();
                player.set_volume(sound.volume);
                player.set_muted(sound.muted);
                let live = source.live.is_some();
                player.set_speed(if live { 1. } else { controls.speed });
                player.switch_video(
                    &source.videos[self.quality].1,
                    source.audios.get(self.audio).map(|a| a.1.as_str()),
                    if live { 0. } else { start.unwrap_or_default() },
                    sound.paused,
                );
                self.source = Some(source);
            }
            result => {
                self.error = Some(result.err().unwrap_or_else(|| "没有可播放的视频流".into()));
                self.queue.load_failed();
            }
        }
        ui.request_repaint();
    }

    fn title_bar(&mut self, ui: &mut Ui<'_>, interactive: bool) -> (bool, bool) {
        let seconds = self.seconds();
        let switched = interactive && self.queue.tab_shortcuts(ui, seconds);
        if self.fullscreen {
            return (false, switched);
        }
        let mut back = false;
        let theme = ui.theme();
        let changed = ui
            .row()
            .w_fill()
            .h(TITLE_HEIGHT - 1.)
            .min_w(0)
            .gap(2)
            .items_center()
            .bg(theme.background)
            .pl(12)
            .pr(6)
            .drag_window()
            .children(|ui| {
                let changed = self.queue.tabs(ui, seconds, |id| {
                    self.background.iter().any(|bg| {
                        bg.tab == id
                            && keep_background(false, &bg.player.status(), TabMode::AudioOnly)
                    })
                });
                ui.row().w(36).h(32).children(|_| {});
                back = icon(ui, "返回主界面  S", IconName::ArrowLeft);
                if icon(ui, "最小化", IconName::Minus) {
                    ui.minimize_window();
                }
                let maximized = ui.window_maximized();
                let (label, name) = if maximized {
                    ("还原", IconName::WindowRestore)
                } else {
                    ("最大化", IconName::WindowMaximize)
                };
                if tooltip::button(ui, label, name, |b| b.maximize_button().response())
                    .hint(ui, label)
                    .clicked()
                {
                    ui.set_window_maximized(!maximized);
                }
                if icon(ui, "关闭播放器窗口", IconName::Close) {
                    ui.request_close();
                }
                changed
            });
        ui.separator();
        (back, changed || switched)
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut crate::Covers,
        later: &mut crate::watch_later::WatchLater,
        interactive: bool,
    ) -> Option<Action> {
        let interactive = interactive && !self.comments.preview_open(ui);
        let mut action = None;
        if interactive {
            if ui.shortcut_pressed(Shortcut::new('s')) {
                action = Some(Action::Back);
            } else if ui.shortcut_pressed(Shortcut::new('/').shift()) {
                action = Some(Action::Help);
            }
            if ui.shortcut_pressed(Shortcut::new('r')) {
                self.reload();
            }
            if ui.shortcut_pressed(Shortcut::new('f')) {
                self.toggle_fullscreen(ui);
            }
        } else {
            self.scrub = None;
            self.details.cancel_press();
        }
        let previous = self.remember_sound();
        let (back, changed) = self.title_bar(ui, interactive);
        if back {
            action = Some(Action::Back);
        }
        if changed {
            if !self.has_tab() {
                self.close();
                return Some(Action::Back);
            }
            self.switch(previous);
        } else if !self.background.is_empty()
            && self
                .background
                .iter()
                .any(|bg| !self.queue.contains(bg.tab))
        {
            self.reap_at = None;
            self.poll_background(ui);
        }
        if self
            .previous_view
            .as_ref()
            .is_some_and(|view| !self.queue.contains(view.tab))
        {
            self.previous_view = None;
        }
        self.resolve(ui, client);
        if let Some(title) = self.queue.active_title() {
            ui.set_title(title);
        }
        let live = self.is_live();
        let (width, height) = ui.window_size();
        let narrow = narrow_window(width, self.fullscreen);
        let mut expanded = !live && self.sidebar.visible(narrow);
        let status = self.update_stream(ui, client);
        let danmaku_before = self.timed.danmaku;
        if let Some(source) = self.source.as_mut().or(self.pending.as_mut()) {
            self.details
                .tick(ui, client, source, &mut self.queue, status.as_deref());
        }
        let mut next = None;
        if interactive && action.is_none() {
            if let Some(status) = &status {
                action = self.shortcuts(ui, client, status, &mut expanded);
                if !live
                    && status.phase == PlaybackPhase::Ended
                    && status.error.is_none()
                    && !ui.input().down
                    && let Some(source) = &self.source
                {
                    let end = (status.stream_id, status.seek_id);
                    if self.finished.replace(end) != Some(end)
                        && self.scrub.is_none()
                        && !ui.shortcut_pressed(Shortcut::new(Key::Left))
                        && !ui.shortcut_pressed(Shortcut::new('0'))
                    {
                        next = self.queue.step(source, true, true);
                    }
                }
            } else {
                let empty = Source::default();
                let metadata = self.pending.as_ref().unwrap_or(&empty);
                action = self.queue.step_shortcut(ui, metadata).or_else(|| {
                    self.queue
                        .panel_shortcuts(ui, client, metadata, &mut self.panel, &mut expanded)
                });
            }
        }
        let playing = self
            .engine
            .as_ref()
            .zip(self.source.as_ref())
            .zip(status.as_ref());
        let metadata = self.source.as_ref().or(self.pending.as_ref());
        let group = metadata.and_then(|source| Rows::new(source).group());
        let mut panel = self.panel;
        let requested = expanded;
        let layout = PlayerLayout::new((width, height), self.fullscreen, expanded);
        let visible = layout.sidebar_visible();
        let video_width = layout.video_width;
        if interactive && ui.shortcut_pressed(Shortcut::new('/')) {
            if visible && panel == Panel::Comments && self.comments.navigating() {
                self.comments.focus_composer();
            } else if playing.is_some() {
                self.timed.focus_composer(ui, client);
            }
        }
        let inline = video_width >= if live { 700. } else { 840. };
        let composing = self.timed.composing();
        let seekable = !live
            && status
                .as_ref()
                .is_some_and(|s| s.duration.is_finite() && s.duration > 0.);
        if !seekable {
            self.scrub = None;
        }
        let now = Instant::now();
        let pointer = ui
            .pointer()
            .filter(|_| interactive && ui.window_focused())
            .map(|(x, y)| (x, y - (height - layout.height)));
        self.controls.interacting |= composing
            || self.scrub.is_some()
            || self.live_switch.is_some()
            || status.as_ref().is_some_and(|s| s.error.is_some());
        let controls = if interactive {
            self.controls.update(now, pointer, layout, ui.input())
        } else if self.controls.until.is_some_and(|until| now < until) {
            ControlState::Visible
        } else {
            ControlState::Outside
        };
        let mut fullscreen = false;
        let mut show_controls = false;
        layout.body(ui).children(|ui| {
            layout.video(ui).children(|ui| {
                let Some(((player, _), status)) = playing else {
                    self.video.idle(ui);
                    video_indicators(ui, layout, None, false, false, None);
                    return;
                };
                let was_accelerating = self.video.accelerating();
                let video = self.video.ui(
                    ui,
                    player,
                    status,
                    &self.timed,
                    &mut self.preferences.controls.style,
                    interactive,
                );
                fullscreen = video.fullscreen;
                if interactive
                    && action.is_none()
                    && (video.toggle_playback || ui.shortcut_pressed(Shortcut::new(Key::Space)))
                {
                    if live && status.phase == PlaybackPhase::Ended {
                        action = Some(Action::Reload);
                    } else {
                        next = None;
                        toggle(player, status);
                    }
                }
                if let Some((id, likes)) = video.like {
                    self.timed.toggle_like(ui, client, id, likes);
                }
                let dragging = self.video.dragging_caption();
                self.video
                    .update_cursor(ui, controls == ControlState::Idle && !dragging);
                show_controls = controls == ControlState::Visible && !dragging;
                let accelerating = self.video.accelerating();
                if accelerating && !was_accelerating {
                    self.controls.notice = None;
                }
                video_indicators(
                    ui,
                    layout,
                    Some(status),
                    self.video.has_frame(),
                    show_controls,
                    self.controls.feedback(now, accelerating),
                );
            });
            if interactive && visible && panel == Panel::Details && metadata.is_some() {
                self.details.like_key(
                    ui,
                    client,
                    ui.shortcut_pressed(Shortcut::new('u')),
                    self.video.like_down(),
                );
            } else {
                self.details.cancel_press();
            }
            if visible {
                layout.sidebar(ui).children(|ui| {
                    let empty = Source::default();
                    let source = metadata.unwrap_or(&empty);
                    let pending_video = metadata.is_none()
                        && self.queue.current().and_then(Target::video_ids).is_some();
                    let later_button = if pending_video {
                        Some(crate::watch_later::Button::Loading)
                    } else if !source.bvid.is_empty() {
                        later.ensure(ui, client);
                        Some(later.button(&source.bvid))
                    } else {
                        None
                    };
                    let header = PanelHeader {
                        comments: self
                            .comments
                            .count(source.aid)
                            .unwrap_or_else(|| source.comment_count()),
                        future: self.queue.future_len(),
                        later: later_button,
                        group,
                        has_related: !source.related().is_empty(),
                        can_refresh: pending_video
                            || (!source.bvid.is_empty()
                                && (panel != Panel::Comments || source.aid != 0)),
                        refreshing: pending_video
                            || if panel == Panel::Comments {
                                self.comments.refreshing()
                            } else {
                                self.details.refreshing()
                            },
                    };
                    match header.show(ui, &mut panel) {
                        Some(HeaderAction::Jump(selection)) => {
                            panel = Panel::Details;
                            if let Some((browser, _)) = self.queue.info() {
                                browser.jump(selection);
                            }
                            ui.request_repaint();
                        }
                        Some(HeaderAction::Later) => {
                            action = Some(Action::Later(source.bvid.clone()))
                        }
                        Some(HeaderAction::Refresh) => {
                            if panel == Panel::Comments {
                                self.comments.reload();
                            } else {
                                self.details.refresh(ui, client);
                            }
                            ui.request_repaint();
                        }
                        None => {}
                    }
                    match panel {
                        Panel::Details | Panel::Comments if metadata.is_none() => {
                            ui.column().fill().p(16).children(|ui| {
                                ui.text(self.queue.active_title().unwrap_or_default())
                                    .muted();
                            });
                        }
                        Panel::Comments => {
                            if let Some(target) = self.comments.ui(
                                ui,
                                client,
                                source.aid,
                                covers,
                                source.author(),
                                interactive,
                            ) {
                                action = Some(Action::Open(target));
                            }
                        }
                        Panel::Playlist => {
                            if let Some(selected) = self.queue.playlist_ui(ui, interactive) {
                                action = Some(selected);
                            }
                        }
                        Panel::Details => {
                            if let Some(selected) = self.details.ui(
                                ui,
                                client,
                                source,
                                covers,
                                &mut self.queue,
                                interactive,
                            ) {
                                action = Some(selected);
                            }
                        }
                    }
                });
            }
        });
        // CPUI compares paints by index. Keep variable overlays after the sidebar.
        if let Some(((player, source), status)) = playing {
            if !show_controls {
                if seekable {
                    ui.overlay(Place::Edge(Side::Bottom))
                        .w(video_width)
                        .gap(0)
                        .children(|ui| {
                            paint_progress(ui, status, status.time_pos, true);
                        });
                }
            } else {
                layout.controls(ui).children(|ui| {
                    if status.error.is_some() {
                        ui.row().w_fill().items_center().children(|ui| {
                            ui.text(if self.retry_after.is_some_and(|until| until > now) {
                                "正在重新连接…"
                            } else {
                                "播放失败，请重试或切换清晰度"
                            })
                            .w_fill()
                            .truncate();
                            if ui.button("重新加载").clicked() {
                                action = Some(Action::Reload);
                            }
                        });
                    }
                    if seekable {
                        let (seek, preview) = progress_bar(ui, status, &mut self.scrub);
                        self.controls.interacting |= preview;
                        if let Some(seconds) = seek {
                            next = None;
                            player.seek(seconds);
                        }
                    }
                    let compact = video_width < if live { 420. } else { 700. };
                    let mut tracks = |ui: &mut Ui<'_>,
                                      controls: &mut Controls,
                                      timed: &mut Timed,
                                      style: &mut Style| {
                        if let Some(stream) = &source.live {
                            if let Some(qn) =
                                controls.live_quality(ui, stream, self.live_switch.is_some())
                            {
                                if qn == stream.current_qn && status.error.is_none() {
                                    self.preferences.controls.live_quality = Some(qn);
                                } else {
                                    let client = client.clone();
                                    let room = stream.room;
                                    self.live_switch = Some(LiveSwitch {
                                        room,
                                        qn,
                                        stream: Job::new(ui, async move {
                                            source::resolve_live(&client, room, qn).await
                                        }),
                                    });
                                    ui.request_repaint();
                                }
                            }
                            return;
                        }
                        if let Some(choice) = controls.track(
                            ui,
                            "画质",
                            source.quality_short_label(self.quality),
                            self.quality,
                            &source.videos,
                            self.preferences.controls.quality.is_none(),
                        ) {
                            self.preferences.controls.quality =
                                choice.index().and_then(|i| source.quality_id(i));
                            let quality = choice
                                .index()
                                .unwrap_or_else(|| source.preferred_tracks(None, None).0);
                            if quality != self.quality || status.error.is_some() {
                                self.quality = quality;
                                reopen_tracks(player, source, self.quality, self.audio, status);
                            }
                        }
                        if let Some(choice) = controls.track(
                            ui,
                            "音质",
                            source.audio_short_label(self.audio),
                            self.audio,
                            &source.audios,
                            self.preferences.controls.audio.is_none(),
                        ) {
                            self.preferences.controls.audio =
                                choice.index().and_then(|i| source.audio_kind(i));
                            let audio = choice
                                .index()
                                .unwrap_or_else(|| source.preferred_tracks(None, None).1);
                            if status.error.is_some() {
                                self.audio = audio;
                                reopen_tracks(player, source, self.quality, self.audio, status);
                            } else if audio != self.audio {
                                self.audio = audio;
                                player.replace_audio(&source.audios[self.audio].1);
                            }
                        }
                        if let Some(speed) = controls.speed(ui, status.speed) {
                            controls.set_speed(player, &mut self.preferences.controls.speed, speed);
                            ui.request_repaint();
                        }
                        controls.interacting |= timed.subtitle_button(ui, style);
                    };
                    ui.row().w_fill().items_center().gap(4).children(|ui| {
                        if live && status.phase == PlaybackPhase::Ended {
                            if icon(ui, "重新连接直播  R", IconName::Refresh) {
                                action = Some(Action::Reload);
                            }
                        } else if play_button(ui, status) {
                            next = None;
                            toggle(player, status);
                        }
                        if live {
                            let accent = ui.theme().accent;
                            let label = if status.phase == PlaybackPhase::Ended {
                                "直播结束"
                            } else {
                                "直播中"
                            };
                            ui.text(label).text_size(14).text_color(accent);
                        } else {
                            ui.text(format_args!(
                                "{} / {}",
                                clock(self.scrub.unwrap_or(status.time_pos)),
                                clock(status.duration)
                            ))
                            .text_size(if compact { 12 } else { 14 })
                            .muted();
                        }
                        self.controls.interacting |= self.timed.bar(
                            ui,
                            &mut self.preferences.controls.style,
                            inline.then_some((client, source, status.time_pos)),
                        );
                        self.controls.volume_button(ui, player, status);
                        if !compact {
                            tracks(
                                ui,
                                &mut self.controls,
                                &mut self.timed,
                                &mut self.preferences.controls.style,
                            );
                        }
                        if !live
                            && let Some(group) = group
                            && icon(ui, "选集", IconName::List)
                        {
                            expanded = true;
                            panel = Panel::Details;
                            if let Some((browser, _)) = self.queue.info() {
                                browser.jump(Selection::Group(group, None));
                            }
                        }
                        let (label, name) = if self.fullscreen {
                            ("退出全屏  F", IconName::Shrink)
                        } else {
                            ("全屏  F", IconName::Expand)
                        };
                        fullscreen |= icon(ui, label, name);
                    });
                    if compact {
                        ui.row()
                            .w_fill()
                            .gap(4)
                            .items_center()
                            .justify_center()
                            .children(|ui| {
                                tracks(
                                    ui,
                                    &mut self.controls,
                                    &mut self.timed,
                                    &mut self.preferences.controls.style,
                                )
                            });
                    }
                    if (live || composing) && !inline {
                        self.timed.composer_row(ui, client, source, status.time_pos);
                    }
                });
            }
        } else {
            let w = video_width.min(320.);
            let h = layout.height.min(96.);
            ui.overlay(Place::At(
                (video_width - w) / 2.,
                height - (layout.height + h) / 2.,
            ))
            .size(w, h)
            .center()
            .children(|ui| {
                if let Some(error) = &self.error {
                    ui.text(error);
                    if ui.button("重试").clicked() {
                        action = Some(Action::Reload);
                    }
                } else {
                    ui.text("正在获取播放地址…").muted();
                }
            });
        }
        if !live {
            self.panel = panel;
            self.sidebar.set_visible(narrow, expanded);
        }
        if expanded != requested {
            ui.request_repaint();
        }
        if fullscreen {
            self.toggle_fullscreen(ui);
        }
        if self.timed.danmaku != danmaku_before {
            self.controls.notify(if self.timed.danmaku {
                "弹幕已开启"
            } else {
                "弹幕已关闭"
            });
            ui.request_repaint();
        }
        self.preferences.controls.danmaku = self.timed.danmaku;
        self.preferences.controls.subtitles = self.timed.subtitles;
        self.preferences.tick(ui);
        if action.is_none()
            && let Some(target) = next
            && self
                .engine
                .as_ref()
                .is_some_and(|player| player.status().phase == PlaybackPhase::Ended)
        {
            self.open(target, false);
            self.resume = Some(0.);
            ui.request_repaint();
        }
        action
    }

    fn update_stream(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
    ) -> Option<Arc<PlayerStatus>> {
        self.poll_live_switch(ui);
        if self.live_switch.is_none() {
            self.recover(ui);
        }
        let player = self.engine.as_ref()?;
        let target = self.queue.current()?;
        if self.suspended {
            self.video.attach(ui, player);
            player.set_tab_mode(self.foreground_mode());
            self.suspended = false;
        }
        let source = self.source.as_mut()?;
        let status = player.status();
        self.preferences.remember(source, &status, false);
        self.timed.scroll_seconds = self.preferences.controls.style.scroll_seconds;
        self.timed.tick(ui, client, source, target, &status);
        Some(status)
    }

    fn poll_live_switch(&mut self, ui: &mut Ui<'_>) {
        let Some(switch) = &mut self.live_switch else {
            return;
        };
        let Some(result) = switch.stream.poll() else {
            return;
        };
        let (room, qn) = (switch.room, switch.qn);
        self.live_switch = None;
        if self.queue.current() != Some(&Target::Live(room)) {
            return;
        }
        let Ok(source) = result else {
            ui.toast("切换直播清晰度失败，已保留当前线路").danger();
            return;
        };
        let (Some(live), Some(player)) = (&source.live, &self.engine) else {
            return;
        };
        if live.room != room {
            return;
        }
        let status = player.status();
        if live.current_qn == qn {
            self.preferences.controls.live_quality = Some(qn);
        } else if live.current_qn != 0 {
            ui.toast(format!("所选清晰度不可用，直播间返回了{}", live.label()));
            if status.error.is_none()
                && self
                    .source
                    .as_ref()
                    .and_then(|s| s.live.as_ref())
                    .is_some_and(|current| current.current_qn == live.current_qn)
            {
                return;
            }
        }
        self.retry_after = None;
        self.timed.restart_live_clock();
        reopen_tracks(player, &source, 0, 0, &status);
        self.source = Some(source);
    }

    fn recover(&mut self, ui: &mut Ui<'_>) {
        let (Some(player), Some(source)) = (&self.engine, &mut self.source) else {
            return;
        };
        let status = player.status();
        if status.error.is_none() {
            return;
        }
        let now = Instant::now();
        if let Some(left) = self
            .retry_after
            .and_then(|at| at.checked_duration_since(now))
        {
            ui.request_repaint_after(left);
            return;
        }
        if source.live.is_none() && status.audio_state == AudioState::Failed {
            let Some(audio) = source.retry_audio(self.audio) else {
                return;
            };
            self.audio = audio;
        } else {
            let Some(quality) = source.retry_video(self.quality) else {
                return;
            };
            self.quality = quality;
            if source.live.is_some() {
                self.timed.restart_live_clock();
            }
        }
        // Audio errors also release the video session, so replace_audio alone cannot recover.
        reopen_tracks(player, source, self.quality, self.audio, &status);
        self.retry_after = Some(now + Duration::from_secs(1));
    }

    fn toggle_fullscreen(&mut self, ui: &mut Ui<'_>) {
        self.fullscreen = !self.fullscreen;
        self.controls.pointer = None;
        ui.set_fullscreen(self.fullscreen);
        ui.request_repaint();
    }

    fn shortcuts(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        status: &PlayerStatus,
        expanded: &mut bool,
    ) -> Option<Action> {
        let key = |key| ui.shortcut_pressed(Shortcut::new(key));
        let player = self.engine.as_ref()?;
        let source = self.source.as_ref()?;

        if key('m') {
            self.controls.toggle_mute(player, status.muted);
        }
        if key('d') {
            self.timed.toggle_danmaku();
        }
        if source.live.is_some() {
            return self.queue.step_shortcut(ui, source);
        }
        if ui.shortcut_pressed(Shortcut::new(Key::Left)) {
            player.seek(status.time_pos - 5.);
        }

        for (arrow, faster) in [(Key::Left, false), (Key::Right, true)] {
            if ui.shortcut_pressed(Shortcut::new(arrow).shift()) {
                let speed = if faster {
                    SPEEDS.into_iter().find(|v| *v > status.speed)
                } else {
                    SPEEDS.into_iter().rev().find(|v| *v < status.speed)
                };
                if let Some(speed) = speed {
                    self.controls
                        .set_speed(player, &mut self.preferences.controls.speed, speed);
                }
            }
        }
        if key('0') {
            player.restart();
        }
        if key('t') && self.timed.has_subtitles() {
            self.timed.subtitles = !self.timed.subtitles;
        }
        if *expanded && self.panel == Panel::Details && key('e') {
            self.details.expanded_description = !self.details.expanded_description;
        }
        if *expanded
            && self.panel == Panel::Comments
            && Queue::previous_pressed(ui)
            && self.comments.back_before_previous_video()
        {
            ui.request_repaint();
            return None;
        }
        if let Some(action) = self.queue.step_shortcut(ui, source) {
            return Some(action);
        }
        self.queue
            .panel_shortcuts(ui, client, source, &mut self.panel, expanded)
    }

    pub(crate) fn paint(&self, frame: &mut Frame<'_>, rect: Rect) {
        self.video.paint(frame, rect);
    }
}

// CPUI 0.4.3 maps the slider's endpoints to the centers of its 16px thumb.
const THUMB_RADIUS: f32 = 8.;
const SEEK_HEIGHT: f32 = 24.;

fn seek_time(rect: Rect, x: f32, duration: f64) -> f64 {
    let span = (rect.w - 2. * THUMB_RADIUS).max(1.);
    f64::from(((x - rect.x - THUMB_RADIUS) / span).clamp(0., 1.)) * duration
}

fn buffered_fractions(status: &PlayerStatus) -> impl Iterator<Item = (f32, f32)> + '_ {
    let duration = status.duration;
    status.buffered.iter().filter_map(move |range| {
        if !duration.is_finite()
            || duration <= 0.
            || !range.start.is_finite()
            || !range.end.is_finite()
        {
            return None;
        }
        let start = (range.start / duration).clamp(0., 1.) as f32;
        let end = (range.end / duration).clamp(0., 1.) as f32;
        (start < end).then_some((start, end))
    })
}

fn loading_label(status: &PlayerStatus, has_frame: bool) -> Option<&'static str> {
    if status.error.is_some() || matches!(status.phase, PlaybackPhase::Idle | PlaybackPhase::Ended)
    {
        None
    } else if status.audio_state == AudioState::Loading {
        Some("正在加载音频")
    } else if !has_frame
        || matches!(
            status.phase,
            PlaybackPhase::Loading | PlaybackPhase::Buffering
        )
    {
        Some("正在加载视频")
    } else {
        None
    }
}

fn video_indicators(
    ui: &mut Ui<'_>,
    layout: PlayerLayout,
    status: Option<&PlayerStatus>,
    has_frame: bool,
    controls: bool,
    feedback: Option<&str>,
) {
    let loading = status.and_then(|status| loading_label(status, has_frame));
    let paused = status.is_some_and(|status| status.paused && status.error.is_none());
    let scrim = Color::hex(0).alpha(0.6);
    let white = Color::hex(0xffffff);
    let font = cpui::Font::ui(14.);
    let metrics = ui.font_system().metrics(font);
    let line_height = metrics.ascent + metrics.descent;
    let label = |ui: &mut Ui<'_>, message: Option<&str>| {
        ui.canvas(240, 40).pointer_events_none().paint(|p| {
            let Some(label) = message else { return };
            let width = p.measure(font, label);
            let (w, h) = p.size();
            let x = (w - width) / 2.;
            let y = (h - line_height) / 2.;
            p.rounded(
                Rect::new(x - 16., h / 2. - 18., width + 32., 36.),
                6.,
                scrim,
            );
            p.text(font, (x, y), label, white);
        });
    };
    ui.column()
        .fill()
        .items_center()
        .pt(16)
        .children(|ui| label(ui, feedback));
    ui.column()
        .fill()
        .center()
        .children(|ui| label(ui, loading));
    ui.column().fill().items_end().justify_end().children(|ui| {
        ui.canvas(96, 194).pointer_events_none().paint(|p| {
            if !paused {
                return;
            }
            let bottom = if !controls {
                16.
            } else if layout.video_width < 640. {
                114.
            } else {
                84.
            };
            let (w, h) = p.size();
            let x = w - 96.;
            let y = h - bottom - 80.;
            p.rounded(Rect::new(x, y, 80., 80.), 40., scrim);
            for left in [x + 29.5, x + 43.] {
                let right = left + 7.5;
                let (top, bottom) = (y + 26.5, y + 53.5);
                p.line((left, top), (right, top), 3., white);
                p.line((left, bottom), (right, bottom), 3., white);
                p.line((left, top), (left, bottom), 3., white);
                p.line((right, top), (right, bottom), 3., white);
            }
        });
    });
}

fn paint_progress(ui: &mut Ui<'_>, status: &PlayerStatus, time: f64, mini: bool) {
    let height = if mini { 2. } else { SEEK_HEIGHT };
    ui.canvas(Sizing::FILL, height)
        .pointer_events_none()
        .paint(|p| {
            let (width, _) = p.size();
            let inset = if mini { 0. } else { THUMB_RADIUS };
            let span = width - 2. * inset;
            if span <= 0. {
                return;
            }
            let played = (time / status.duration).clamp(0., 1.) as f32 * span;
            let thickness = if mini { height } else { 4. };
            let y = (height - thickness) / 2.;
            let theme = *p.theme();
            let buffered = theme.muted.mix(theme.foreground, 0.38);
            for (start, end) in buffered_fractions(status) {
                let left = (start * span).max(played + inset);
                let right = end * span;
                if right > left {
                    p.rect(
                        Rect::new(inset + left, y, right - left, thickness),
                        buffered,
                    );
                }
            }
            if mini && played > 0. {
                p.rect(Rect::new(0., 0., played, height), theme.accent);
            }
        });
}

fn progress_bar(
    ui: &mut Ui<'_>,
    status: &PlayerStatus,
    scrub: &mut Option<f64>,
) -> (Option<f64>, bool) {
    let mut time = scrub.unwrap_or(status.time_pos).clamp(0., status.duration);
    ui.row()
        .w_fill()
        .min_w(0)
        .gap(6)
        .items_center()
        .children(|ui| {
            let response = ui.stack().w_fill().min_w(0).h(SEEK_HEIGHT).children(|ui| {
                let response = ui
                    .slider(&mut time, 0.0..=status.duration)
                    .w_fill()
                    .min_h(SEEK_HEIGHT)
                    .aria_label("播放进度")
                    .response();
                paint_progress(ui, status, time, false);
                response
            });
            let rect = response.rect();
            let pointer = ui.pointer().map(|(x, _)| x);
            if (response.hovered() || response.pressed())
                && rect.w > 0.
                && let Some(x) = pointer
            {
                let preview = seek_time(rect, x, status.duration);
                let left = (x - 40.).clamp(rect.x, rect.x + (rect.w - 80.).max(0.));
                ui.overlay(Place::At(left, rect.y - 36.))
                    .w(80)
                    .py(4)
                    .items_center()
                    .rounded_md()
                    .bg_surface()
                    .bordered()
                    .children(|ui| {
                        ui.text(clock(preview)).text_sm().font_semibold();
                    });
                ui.request_repaint_after(Duration::from_millis(33));
            }
            if response.released() {
                let pending = scrub.take();
                if ui.input().cancel {
                    return (None, false);
                }
                return (
                    pointer
                        .map(|x| seek_time(rect, x, status.duration))
                        .or(pending),
                    response.hovered(),
                );
            }
            *scrub = response.pressed().then_some(time);
            (
                (response.changed() && !response.pressed()).then_some(time),
                response.hovered(),
            )
        })
}

fn play_button(ui: &mut Ui<'_>, status: &PlayerStatus) -> bool {
    let (label, name) = if status.phase == PlaybackPhase::Ended {
        ("重播  0", IconName::RotateCcw)
    } else if status.paused {
        ("播放  Space", IconName::Play)
    } else {
        ("暂停  Space", IconName::Pause)
    };
    icon(ui, label, name)
}

fn toggle(player: &Player, status: &PlayerStatus) {
    if status.phase == PlaybackPhase::Ended {
        player.restart();
    } else {
        player.toggle_pause();
    }
}

#[derive(Clone, Copy)]
enum TrackChoice {
    Auto,
    Manual(usize),
}

impl TrackChoice {
    fn index(self) -> Option<usize> {
        match self {
            Self::Auto => None,
            Self::Manual(i) => Some(i),
        }
    }
}

impl Controls {
    fn volume_button(&mut self, ui: &mut Ui<'_>, player: &Player, status: &PlayerStatus) {
        let (label, name) = if status.muted {
            ("恢复声音  M", IconName::VolumeOff)
        } else if status.volume < 50. {
            ("静音  M", IconName::Volume)
        } else {
            ("静音  M", IconName::VolumeHigh)
        };
        let button = tooltip::button(ui, label, name, |b| b.response());
        if button.clicked() {
            self.toggle_mute(player, status.muted);
            ui.request_repaint();
        }
        self.interacting |= ui
            .hover_card(&button)
            .side(Side::Top)
            .w(176)
            .children(|ui| {
                let mut volume = status.volume;
                ui.text(format_args!("音量 {volume:.0}% · {label}"))
                    .text_sm();
                if ui
                    .slider(&mut volume, 0.0..=100.)
                    .w_fill()
                    .aria_label("音量")
                    .changed()
                {
                    player.set_volume(volume);
                }
            })
            .is_some();
    }

    fn live_quality(&mut self, ui: &mut Ui<'_>, live: &LiveStream, busy: bool) -> Option<u32> {
        if live.qualities.is_empty() {
            return None;
        }
        let label = if busy { "切换中…" } else { live.label() };
        let trigger = ui
            .button(label)
            .ghost()
            .aria_label("直播清晰度")
            .disabled(busy || live.qualities.len() == 1)
            .response();
        if busy || live.qualities.len() == 1 {
            return None;
        }
        let mut choice = None;
        let menu = crate::back::popup(ui, |ui| {
            ui.popover(&trigger).side(Side::Top).children(|ui| {
                for quality in &live.qualities {
                    if ui
                        .button(&quality.label)
                        .w_fill()
                        .ghost()
                        .when(quality.qn == live.current_qn, |b| b.icon(IconName::Check))
                        .clicked()
                    {
                        choice = Some(quality.qn);
                        ui.close_popover();
                    }
                }
            })
        });
        self.interacting |= menu.is_some();
        choice
    }

    fn track(
        &mut self,
        ui: &mut Ui<'_>,
        label: &str,
        short_label: Option<&str>,
        selected: usize,
        tracks: &[(String, String)],
        automatic: bool,
    ) -> Option<TrackChoice> {
        if tracks.len() < 2 {
            return None;
        }
        let (current, _) = tracks.get(selected)?;
        let visible = short_label.unwrap_or(current);
        let trigger = ui.button(visible).ghost().aria_label(label).response();
        if visible != current {
            trigger.hint(ui, format_args!("{label} · {current}"));
        }
        let mut choice = None;
        let menu = crate::back::popup(ui, |ui| {
            ui.popover(&trigger).side(Side::Top).children(|ui| {
                if ui
                    .button("自动")
                    .w_fill()
                    .ghost()
                    .when(automatic, |b| b.icon(IconName::Check))
                    .clicked()
                {
                    choice = Some(TrackChoice::Auto);
                    ui.close_popover();
                }
                for (index, (name, _)) in tracks.iter().enumerate() {
                    if ui
                        .button(name)
                        .w_fill()
                        .ghost()
                        .when(!automatic && index == selected, |b| b.icon(IconName::Check))
                        .clicked()
                    {
                        choice = Some(TrackChoice::Manual(index));
                        ui.close_popover();
                    }
                }
            })
        });
        self.interacting |= menu.is_some();
        choice
    }

    fn speed(&mut self, ui: &mut Ui<'_>, current: f64) -> Option<f64> {
        let trigger = ui
            .button(format_args!("{current}×"))
            .ghost()
            .aria_label("倍速")
            .response();
        let mut speed = None;
        let menu = crate::back::popup(ui, |ui| {
            ui.popover(&trigger).side(Side::Top).w(108).children(|ui| {
                for value in SPEEDS {
                    if ui
                        .button(format_args!("{value}×"))
                        .w_fill()
                        .small()
                        .ghost()
                        .when(value == current, |b| b.icon(IconName::Check))
                        .clicked()
                    {
                        speed = (value != current).then_some(value);
                        ui.close_popover();
                    }
                }
            })
        });
        self.interacting |= menu.is_some();
        speed
    }
}

fn media_details(status: &PlayerStatus) -> String {
    fn codec(name: &str) -> String {
        match name {
            "eac3" => "E-AC-3".into(),
            "ac3" => "AC-3".into(),
            "h264" => "H.264".into(),
            _ => name.to_ascii_uppercase(),
        }
    }
    fn rate(hz: u32) -> String {
        format!("{} kHz", f64::from(hz) / 1000.)
    }
    let mut lines = Vec::new();
    if let Some(signal) = status.video_signal {
        let mut video = Vec::new();
        if let Some(size) = status.video_size {
            video.push(format!("{}×{}", size.width, size.height));
        }
        if let Some(name) = &status.video_codec {
            video.push(codec(name));
        }
        let format = match (signal.source, signal.output) {
            (TransferKind::Pq, TransferKind::Sdr) => "HDR (PQ) → SDR 色调映射",
            (TransferKind::Hlg, TransferKind::Sdr) => "HDR (HLG) → SDR 色调映射",
            (_, TransferKind::Pq) => "10 位 HDR (PQ) 输出",
            (_, TransferKind::Hlg) => "10 位 HDR (HLG) 输出",
            _ => "SDR",
        };
        video.push(format.into());
        lines.push(format!("视频  {}", video.join(" · ")));
    }
    if status.audio_state == AudioState::Ready {
        let mut audio = Vec::new();
        if let Some(name) = &status.audio_codec {
            audio.push(codec(name));
        }
        if let Some(hz) = status.audio_source_rate {
            audio.push(rate(hz));
        }
        if let Some(bits) = status.audio_bit_depth {
            audio.push(format!("{bits} 位"));
        }
        if let Some(channels) = status.audio_channels {
            audio.push(format!("{channels} 声道"));
        }
        if !audio.is_empty() {
            lines.push(format!("音轨  {}", audio.join(" · ")));
        }
        if let Some(hz) = status.audio_output_rate {
            let mix = if status.audio_channels.is_some_and(|n| n > 2) {
                "下混为立体声"
            } else {
                "立体声"
            };
            lines.push(format!("应用音频输出  {} · 32 位浮点 · {mix}", rate(hz)));
        }
    }
    lines.join("\n")
}

fn clock(seconds: f64) -> String {
    let t = seconds as u64;
    if t >= 3600 {
        format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
    } else {
        format!("{:02}:{:02}", t / 60, t % 60)
    }
}

#[cfg(test)]
pub(crate) fn assert_sidebar_card_focus(
    screen: &cpui::Offscreen,
    scale: f32,
) -> std::ops::Range<f64> {
    let shot = screen.snapshot();
    let width = shot.width as usize;
    let rows = shot.pixels.chunks_exact(width);
    let edges: Vec<_> = rows
        .clone()
        .enumerate()
        .filter_map(|(y, row)| {
            row[width / 4..width * 3 / 4]
                .iter()
                .all(|p| p & 0xffffff == 0xfb7299)
                .then_some(y)
        })
        .collect();
    let thickness = (2. * scale).floor() as usize;
    assert_eq!(edges.len(), 2 * thickness, "{scale}× focus thickness");
    let top = edges[0];
    let bottom = edges[edges.len() - 1] + 1;
    assert_eq!(edges[thickness - 1] + 1, top + thickness);
    assert_eq!(edges[thickness], bottom - thickness);
    let corner = (6. * scale).ceil() as usize;
    let left = (16. * scale) as usize + 1;
    assert!(bottom > top + 2 * corner);
    for row in rows.take(bottom - corner - 1).skip(top + corner + 1) {
        assert_eq!(row[left] & 0xffffff, 0xfb7299, "{scale}× left");
        assert_eq!(row[width - 1 - left] & 0xffffff, 0xfb7299, "{scale}× right");
    }
    top as f64 / f64::from(scale)..bottom as f64 / f64::from(scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rigili_player::BufferedRange;

    #[test]
    fn buffered_ranges_preserve_gaps_and_ignore_invalid_data() {
        let mut status = PlayerStatus {
            duration: 100.,
            buffered: vec![
                BufferedRange {
                    start: -3.,
                    end: 25.,
                },
                BufferedRange {
                    start: 40.,
                    end: 40.,
                },
                BufferedRange {
                    start: 60.,
                    end: 55.,
                },
                BufferedRange {
                    start: f64::NAN,
                    end: 70.,
                },
                BufferedRange {
                    start: 0.,
                    end: f64::INFINITY,
                },
                BufferedRange {
                    start: 75.,
                    end: 130.,
                },
                BufferedRange {
                    start: 125.,
                    end: 150.,
                },
            ],
            ..PlayerStatus::default()
        };
        assert_eq!(
            buffered_fractions(&status).collect::<Vec<_>>(),
            [(0., 0.25), (0.75, 1.)]
        );
        for duration in [0., -1., f64::INFINITY, f64::NAN] {
            status.duration = duration;
            assert_eq!(buffered_fractions(&status).next(), None);
        }
    }

    #[test]
    fn seek_preview_matches_thumb_centers_and_clamps_outside_drag() {
        let rect = Rect::new(50., 80., 216., 24.);
        for (x, seconds) in [
            (0., 0.),
            (58., 0.),
            (108., 900.),
            (158., 1800.),
            (258., 3600.),
            (500., 3600.),
        ] {
            assert_eq!(seek_time(rect, x, 3600.), seconds);
        }
    }

    #[test]
    fn fullscreen_mini_track_distinguishes_played_buffered_and_empty() -> anyhow::Result<()> {
        struct Mini(PlayerStatus);
        impl cpui::App for Mini {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.overlay(Place::Edge(Side::Bottom))
                    .w(200)
                    .gap(0)
                    .children(|ui| {
                        paint_progress(ui, &self.0, self.0.time_pos, true);
                    });
            }
        }
        let mut app = Mini(PlayerStatus {
            duration: 100.,
            time_pos: 25.,
            buffered: vec![
                BufferedRange {
                    start: 10.,
                    end: 50.,
                },
                BufferedRange {
                    start: 75.,
                    end: 90.,
                },
            ],
            ..PlayerStatus::default()
        });
        let mut screen = cpui::Offscreen::new(300., 60., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let row = &screen.snapshot().pixels[59 * 300..];
        assert_ne!(row[30], row[70]);
        assert_ne!(row[70], row[120]);
        assert_eq!(row[70], row[160]);
        assert_eq!(row[120], row[250]);
        Ok(())
    }

    #[test]
    fn hover_is_read_only_and_drag_commits_once_on_release() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Seek {
            scrub: Option<f64>,
            seeks: Vec<f64>,
        }
        impl cpui::App for Seek {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let status = PlayerStatus {
                    duration: 100.,
                    ..PlayerStatus::default()
                };
                ui.column().fill().gap(0).children(|ui| {
                    ui.row().w_fill().h(64).children(|_| {});
                    if let (Some(time), _) = progress_bar(ui, &status, &mut self.scrub) {
                        self.seeks.push(time);
                    }
                });
            }
        }
        let mut app = Seek::default();
        let mut screen = cpui::Offscreen::new(480., 120., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let before = screen.snapshot().pixels[..60 * 480].to_vec();
        ctx.input.pointer = Some((240., 76.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(
            before.as_slice() != &screen.snapshot().pixels[..60 * 480],
            "hover preview was not drawn above the track"
        );
        assert!(app.scrub.is_none() && app.seeks.is_empty());
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_some_and(|t| (t - 50.).abs() < 2.));
        ctx.input.pressed = false;
        ctx.input.pointer = Some((340., 76.));
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_some_and(|t| t > 70.));
        assert!(app.seeks.is_empty());
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_none());
        assert_eq!(app.seeks.len(), 1);
        assert!((70.0..85.0).contains(&app.seeks[0]));
        ctx.input.pointer = Some((150., 76.));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.down = false;
        ctx.input.cancel = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_none());
        assert_eq!(app.seeks.len(), 1);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.seeks.len(), 2);
        assert!(app.seeks[1] < 40.);
        Ok(())
    }

    #[test]
    fn controls_follow_video_activity_and_stay_visible_during_interaction() {
        use ControlState::{Idle, Outside, Visible};
        let now = Instant::now();
        let later = now + Duration::from_secs(3);
        for fullscreen in [false, true] {
            let layout = PlayerLayout::new((1120., 760.), fullscreen, true);
            let mut controls = Controls::default();
            let mut input = cpui::Input::default();
            let inside = Some((200., 350.));
            let outside = Some((900., 350.));
            assert_eq!(controls.update(now, outside, layout, &input), Outside);
            assert_eq!(controls.update(now, inside, layout, &input), Visible);
            assert_eq!(controls.update(later, inside, layout, &input), Idle);
            input.down = true;
            assert_eq!(controls.update(later, inside, layout, &input), Visible);
            input.down = false;
            assert_eq!(controls.update(later, outside, layout, &input), Outside);
            assert_eq!(controls.update(later, inside, layout, &input), Visible);
            controls.interacting = true;
            assert_eq!(controls.update(later, None, layout, &input), Visible);
            assert_eq!(controls.update(later, None, layout, &input), Outside);
        }
    }

    #[test]
    fn player_feedback_expires_but_acceleration_lasts_until_release() {
        let mut controls = Controls::default();
        let now = Instant::now();
        controls.notice = Some(("播放速度 4×".into(), now + Duration::from_millis(1500)));
        assert_eq!(controls.feedback(now, false), Some("播放速度 4×"));
        let later = now + Duration::from_millis(1500);
        assert_eq!(controls.feedback(later, false), None);
        assert_eq!(controls.feedback(later, true), Some("4× 加速中 · 松开恢复"));
        controls.notify("已静音");
        assert_eq!(controls.feedback(now, true), Some("已静音"));
        let held = now + Duration::from_secs(10);
        assert_eq!(controls.feedback(held, true), Some("4× 加速中 · 松开恢复"));
        assert_eq!(controls.feedback(held, false), None);
    }

    #[test]
    fn idle_cursor_wakes_on_motion_and_scroll_and_never_hides_outside_video() {
        use ControlState::{Idle, Outside, Visible};
        let layout = PlayerLayout::new((1120., 760.), false, true);
        let mut controls = Controls::default();
        let mut input = cpui::Input::default();
        let start = Instant::now();
        let delay = Duration::from_secs(3);
        let origin = Some((200., 350.));
        let moved = Some((201., 350.));
        assert_eq!(controls.update(start, origin, layout, &input), Visible);
        assert_eq!(controls.update(start + delay, origin, layout, &input), Idle);
        assert_eq!(
            controls.update(start + delay, moved, layout, &input),
            Visible
        );
        let later = start + delay * 2;
        assert_eq!(controls.update(later, moved, layout, &input), Idle);
        input.scroll = -1.;
        assert_eq!(controls.update(later, moved, layout, &input), Visible);
        input.scroll = 0.;
        for outside in [None, Some((42., -1.)), Some((layout.video_width, 12.))] {
            assert_eq!(controls.update(later, outside, layout, &input), Outside);
            assert_eq!(
                controls.update(later + delay, outside, layout, &input),
                Outside
            );
        }
    }

    #[test]
    fn video_loading_and_pause_are_independent_of_the_control_bar() {
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            paused: true,
            ..Default::default()
        };
        assert_eq!(loading_label(&status, false), Some("正在加载视频"));
        assert_eq!(loading_label(&status, true), None);
        status.audio_state = AudioState::Loading;
        assert_eq!(loading_label(&status, true), Some("正在加载音频"));
        status.phase = PlaybackPhase::Ended;
        assert_eq!(loading_label(&status, false), None);
    }

    #[test]
    fn feedback_and_loading_text_are_centered_in_their_backdrops() -> anyhow::Result<()> {
        struct Indicators;
        impl cpui::App for Indicators {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let layout = PlayerLayout::new(ui.window_size(), true, false);
                let status = PlayerStatus {
                    phase: PlaybackPhase::Loading,
                    ..Default::default()
                };
                layout.video(ui).bg(Color::hex(0x606060)).children(|ui| {
                    video_indicators(ui, layout, Some(&status), false, false, Some("播放速度 2×"));
                });
            }
        }
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(320., 200., scale)?;
            ctx.frame(&mut screen, &mut Indicators);
            ctx.frame(&mut screen, &mut Indicators);
            let image = screen.snapshot();
            let width = image.width as usize;
            let (feedback, loading) = image.pixels.split_at(image.height as usize / 3 * width);
            for pixels in [feedback, loading] {
                let center = |matches: fn(u8) -> bool| -> anyhow::Result<f32> {
                    let rows = pixels.chunks_exact(width);
                    let hit = |row: &[u32]| row.iter().any(|&p| matches(p as u8));
                    let top = rows
                        .clone()
                        .position(hit)
                        .ok_or_else(|| anyhow::anyhow!("missing indicator pixels"))?;
                    let bottom = rows.clone().rposition(hit).unwrap_or(top);
                    Ok((top + bottom) as f32 / 2.)
                };
                let text = center(|p| p > 160)?;
                let backdrop = center(|p| p < 72)?;
                assert!(
                    (text - backdrop).abs() <= 2. * scale,
                    "{scale}: {text} vs {backdrop}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn paused_video_and_comments_share_the_full_window_height() -> anyhow::Result<()> {
        struct Fixture {
            playback: Playback,
            client: Arc<Client>,
            covers: crate::Covers,
        }
        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let layout = PlayerLayout::new(ui.window_size(), false, true);
                ui.column().fill().gap(0).children(|ui| {
                    self.playback.title_bar(ui, true);
                    layout.body(ui).children(|ui| {
                        layout.video(ui).bg(Color::hex(0)).children(|ui| {
                            let status = PlayerStatus {
                                paused: true,
                                phase: PlaybackPhase::Playing,
                                ..Default::default()
                            };
                            video_indicators(ui, layout, Some(&status), true, false, None);
                        });
                        layout.sidebar(ui).children(|ui| {
                            let comments = &mut self.playback.comments;
                            PanelHeader {
                                comments: comments.count(7).unwrap_or(0),
                                later: Some(crate::watch_later::Button::Add),
                                can_refresh: true,
                                ..Default::default()
                            }
                            .show(ui, &mut self.playback.panel);
                            comments.ui(ui, &self.client, 7, &mut self.covers, Some(10), true);
                        });
                    });
                });
            }
        }
        let client = Arc::new(Client::with_data_dir(None)?);
        client.set_cookies([("DedeUserID".into(), "42".into())]);
        let mut covers = crate::Covers::new()?;
        let comments = Comments::fixture(&mut covers)?;
        let mut app = Fixture {
            client,
            covers,
            playback: Playback {
                comments,
                panel: Panel::Comments,
                ..Default::default()
            },
        };
        app.playback.queue.open(Target::Episode(1), false, None);
        app.playback.queue.title("Rust + GPUI 开发的视频客户端");
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(1418., 997., 1., &crate::options(true).fonts)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |text: &str| {
            nodes
                .iter()
                .find(|(_, node)| {
                    node.label() == Some(text)
                        || node.value() == Some(text)
                        || node.placeholder() == Some(text)
                })
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))
        };
        let editor = bounds("发一条友善的评论")?;
        assert!((editor.x0 - 1094.).abs() <= 1.);
        assert!((editor.y1 - editor.y0 - 58.).abs() <= 1.);
        assert!(bounds("24")?.x0 > bounds("评论")?.x0);
        assert_eq!(bounds("简介")?.x0, 1094.);
        assert!(bounds("播放列表")?.x1 < bounds("加入稍后再看")?.x0);
        assert!(bounds("加入稍后再看")?.x1 < bounds("重新加载")?.x0);
        assert!(editor.y1 < bounds("热门评论")?.y0);
        assert!(bounds("按时间")?.x0 > bounds("热门评论")?.x1);
        assert!(bounds("视频作者")?.x1 < bounds("UP")?.x0);
        assert!(bounds("UP")?.x1 < bounds("LV6")?.x0);
        let thumb = bounds("查看评论图片")?;
        assert!(
            (thumb.x0 - 1138.).abs() <= 1. && (thumb.y0 - 285.).abs() <= 2.,
            "{thumb:?}"
        );
        assert!((thumb.x1 - thumb.x0 - 240.).abs() <= 1.);
        assert!((thumb.y1 - thumb.y0 - 137.).abs() <= 1.);
        assert!((bounds("这里是楼中楼回复")?.x0 - thumb.x0 - 28.).abs() <= 1.);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "播放列表")?;
        assert!(app.playback.panel == Panel::Playlist);
        Ok(())
    }

    #[test]
    fn sidebar_keeps_narrow_requests_separate_from_wide_and_fullscreen() {
        let mut sidebar = Sidebar::default();
        let narrow = narrow_window(999., false);
        let wide = narrow_window(1000., false);
        let fullscreen = narrow_window(720., true);
        assert!(!sidebar.visible(narrow));
        assert!(sidebar.visible(wide));
        assert!(sidebar.visible(fullscreen));
        sidebar.set_visible(narrow, true);
        sidebar.set_visible(fullscreen, false);
        assert!(sidebar.visible(narrow));
        assert!(!sidebar.visible(wide));
        sidebar.set_visible(wide, true);
        assert!(sidebar.visible(fullscreen));
    }

    #[test]
    fn measured_video_and_controls_leave_room_for_the_playlist() -> anyhow::Result<()> {
        #[derive(Default)]
        struct LayoutProbe {
            playback: Playback,
            expanded: bool,
            video: Rect,
            controls: Rect,
            sidebar: Option<Rect>,
        }
        impl cpui::App for LayoutProbe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let layout =
                    PlayerLayout::new(ui.window_size(), self.playback.fullscreen, self.expanded);
                ui.column().fill().gap(0).children(|ui| {
                    self.playback.title_bar(ui, true);
                    layout.body(ui).children(|ui| {
                        layout.video(ui).children(|ui| {
                            self.video = ui
                                .custom_area(0, Sizing::FILL, Sizing::FILL)
                                .response()
                                .rect();
                            let (_, bar) = layout.controls(ui).children_with_response(|ui| {
                                let status = PlayerStatus {
                                    duration: 7200.,
                                    time_pos: 3690.,
                                    ..Default::default()
                                };
                                assert!(
                                    progress_bar(ui, &status, &mut self.playback.scrub)
                                        .0
                                        .is_none()
                                );
                                ui.row().w_fill().h(30).children(|ui| {
                                    ui.text("极长的音视频轨道名称".repeat(40))
                                        .w_fill()
                                        .truncate();
                                    icon(ui, "全屏", IconName::Expand);
                                });
                            });
                            self.controls = bar.rect();
                        });
                        self.sidebar = layout.sidebar_visible().then(|| {
                            let (_, side) = layout.sidebar(ui).children_with_response(|ui| {
                                let queue = &mut self.playback.queue;
                                let mut panel = Panel::Playlist;
                                PanelHeader {
                                    future: queue.future_len(),
                                    ..Default::default()
                                }
                                .show(ui, &mut panel);
                                assert!(queue.playlist_ui(ui, true).is_none());
                            });
                            side.rect()
                        });
                    });
                });
            }
        }
        let mut app = LayoutProbe::default();
        app.playback.queue.open(Target::Episode(1), false, None);
        app.playback.queue.title(&"很长的标题".repeat(80));
        for id in 2..=18 {
            app.playback
                .queue
                .enqueue("带有长标题的待播分支".repeat(24), Target::Episode(id));
        }
        for (width, height, scale, fullscreen, expanded) in [
            (720., 440., 1., false, false),
            (720., 440., 1., false, true),
            (999., 600., 1., false, true),
            (1000., 600., 1., false, true),
            (1120., 760., 1.25, false, true),
            (1418., 997., 1.75, false, true),
            (720., 440., 1., true, true),
            (1280., 720., 1., true, true),
            (1280., 720., 1., true, false),
        ] {
            app.playback.fullscreen = fullscreen;
            app.expanded = expanded;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(width, height, scale)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let boundary = if expanded {
                width - SIDEBAR_WIDTH
            } else {
                width
            };
            let top = if fullscreen { 0. } else { TITLE_HEIGHT };
            let near = |actual: f32, expected: f32| {
                assert!(
                    (actual - expected).abs() <= 1.,
                    "{width}×{height} fullscreen={fullscreen} expanded={expanded}: {actual} != {expected}"
                )
            };
            near(app.video.x, 0.);
            near(app.video.y, top);
            near(app.video.w, boundary);
            near(app.controls.x, 0.);
            near(app.controls.w, boundary);
            near(app.controls.y + app.controls.h, height);
            near(app.video.y + app.video.h, height);
            assert_eq!(app.sidebar.is_some(), expanded);
            if let Some(side) = app.sidebar {
                near(side.x, boundary);
                near(side.y, top);
                near(side.x + side.w, width);
                near(side.y + side.h, height);
            }
        }
        Ok(())
    }

    #[test]
    fn title_bar_routes_long_title_clicks_and_close_separately() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Fixture(Playback);
        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.title_bar(ui, true);
            }
        }
        let mut app = Fixture::default();
        for i in 1..=2 {
            app.0.queue.open(Target::Episode(i), true, None);
            app.0
                .queue
                .title(&format!("第 {i} 集 {}", "很长的中文标题".repeat(12)));
        }
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        ctx.input.pointer = Some((70., 16.));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.queue.current(), Some(&Target::Episode(1)));
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "关闭标签页")?;
        assert_eq!(app.0.queue.current(), Some(&Target::Episode(2)));
        ctx.input.push_shortcut(Shortcut::new('w').ctrl());
        ctx.frame(&mut screen, &mut app);
        assert!(app.0.queue.current().is_none());
        Ok(())
    }

    #[test]
    fn title_bar_keeps_tab_shortcuts_when_hidden() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Fixture(Playback);
        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.title_bar(ui, true);
                ui.column().w(SIDEBAR_WIDTH).children(|ui| {
                    PanelHeader::default().show(ui, &mut self.0.panel);
                });
            }
        }
        let mut app = Fixture::default();
        for i in 1..=8 {
            app.0.queue.open(Target::Episode(i), true, None);
            app.0
                .queue
                .title("离线测试 · 很长的剧集标题，用于触发标签滚动");
        }
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new(Key::Tab));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.queue.current(), Some(&Target::Episode(1)));
        app.0.fullscreen = true;
        ctx.input.push_shortcut(Shortcut::new(Key::Tab).shift());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.queue.current(), Some(&Target::Episode(8)));
        ctx.input.push_shortcut(Shortcut::new('w').ctrl());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.queue.current(), Some(&Target::Episode(7)));
        Ok(())
    }

    #[test]
    fn reopening_tracks_after_audio_failure_preserves_position_and_pause() {
        let player = Player::new_software();
        let source = Source {
            videos: vec![("1080P".into(), "/dev/null".into())],
            audios: vec![("普通".into(), "/dev/null".into())],
            ..Source::default()
        };
        let failed = PlayerStatus {
            audio_state: AudioState::Failed,
            error: Some("音频解码失败".into()),
            time_pos: 17.25,
            paused: true,
            ..PlayerStatus::default()
        };
        let previous = player.status().stream_id;
        reopen_tracks(&player, &source, 0, 0, &failed);
        let retry = player.status();
        assert_ne!(retry.stream_id, previous);
        assert_eq!(retry.time_pos, failed.time_pos);
        assert!(retry.paused);
    }

    #[test]
    fn only_warm_tabs_keep_a_paused_video() {
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            audio_state: AudioState::Ready,
            ..Default::default()
        };
        for mode in [TabMode::Warm, TabMode::AudioOnly] {
            assert!(keep_background(false, &status, mode));
            assert!(!keep_background(true, &status, mode));
        }
        status.paused = true;
        assert!(!keep_background(false, &status, TabMode::Warm));
        status.video_size = Some(rigili_player::VideoSize::new(640, 360));
        assert!(keep_background(false, &status, TabMode::Warm));
        assert!(!keep_background(false, &status, TabMode::AudioOnly));
        assert!(!keep_background(true, &status, TabMode::Warm));
        status.paused = false;
        status.audio_state = AudioState::Absent;
        assert!(!keep_background(false, &status, TabMode::Warm));
        status.audio_state = AudioState::Ready;
        status.phase = PlaybackPhase::Ended;
        assert!(!keep_background(false, &status, TabMode::Warm));
    }

    #[tokio::test]
    async fn switching_between_paused_tabs_reuses_only_the_last_video() -> anyhow::Result<()> {
        let video = format!(
            "data:video/x-yuv4mpeg,YUV4MPEG2 W64 H48 F24:1 Ip A1:1 C420jpeg\nFRAME\n{}",
            "x".repeat(64 * 48 * 3 / 2)
        );
        let mut playback = Playback::default();
        for cid in 1..=2 {
            playback.open(Target::Episode(cid), true);
            let player = Player::new_software();
            player.switch_video(&video, None, 0., true);
            tokio::time::timeout(Duration::from_secs(3), async {
                while player.status().phase == PlaybackPhase::Loading {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            assert_eq!(player.status().phase, PlaybackPhase::Playing);
            playback.engine = Some(player);
            playback.source = Some(Source {
                cid,
                ..Default::default()
            });
        }
        assert_eq!(playback.foreground_mode(), TabMode::SharedForeground);
        playback.open(Target::Episode(1), true);
        assert_eq!(playback.source.as_ref().map(|s| s.cid), Some(1));
        assert!(
            playback
                .engine
                .as_ref()
                .is_some_and(|player| player.status().paused)
        );
        assert_eq!(playback.background.len(), 1);
        assert_eq!(playback.background[0].source.cid, 2);
        playback.open(Target::Episode(3), true);
        assert_eq!(playback.background.len(), 1);
        assert_eq!(playback.background[0].source.cid, 1);
        playback.open(Target::Episode(2), true);
        assert!(playback.source.is_none());
        assert!(playback.queue.sound().paused);
        playback.open(Target::Episode(1), true);
        assert_eq!(playback.foreground_mode(), TabMode::Foreground);
        assert!(playback.background.is_empty());
        playback.close();
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires RIGILI_TEST_VIDEO with embedded audio and audio output"]
    async fn rotating_three_playing_tabs_keeps_audio_and_reuses_the_cold_tab() -> anyhow::Result<()>
    {
        let path = std::fs::canonicalize(std::env::var("RIGILI_TEST_VIDEO")?)?;
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            Playback::default(),
        )?;
        app.windows = crate::Windows::local_file();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(880., 540., 1.)?;
        let mut first = None;
        for prefix in ["", "/.", "/./.", ""] {
            app.playback
                .open(Target::Local(format!("{prefix}{}", path.display())), true);
            app.playback.queue.set_sound(Sound {
                muted: true,
                ..Default::default()
            });
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                ctx.frame(&mut screen, &mut app);
                if let Some(player) = &app.playback.engine {
                    let status = player.status();
                    anyhow::ensure!(status.error.is_none(), "{:?}", status.error);
                    if app.playback.video.has_frame() && status.time_pos > 0.15 {
                        if prefix.is_empty() {
                            if let Some((pos, seek_id)) = first {
                                assert!(status.time_pos > pos);
                                assert_eq!(status.seek_id, seek_id);
                            } else {
                                first = Some((status.time_pos, status.seek_id));
                            }
                        }
                        break;
                    }
                }
                anyhow::ensure!(Instant::now() < deadline, "waiting for tab playback");
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        }
        assert_eq!(app.playback.background.len(), 2);
        assert_eq!(
            app.playback
                .background
                .iter()
                .filter(|bg| bg.mode() == TabMode::Warm)
                .count(),
            1
        );
        for bg in &mut app.playback.background {
            if bg.mode() == TabMode::Warm {
                bg.warm_until = Some(Instant::now());
            }
        }
        app.playback.reap_at = None;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.foreground_mode(), TabMode::Foreground);
        assert_eq!(app.playback.background.len(), 2);
        app.playback.close();
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires RIGILI_TEST_VIDEO with embedded audio, Vulkan and audio output"]
    async fn local_tab_keeps_audio_and_restores_video() -> anyhow::Result<()> {
        let path = std::fs::canonicalize(std::env::var("RIGILI_TEST_VIDEO")?)?;
        anyhow::ensure!(path.is_file());
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            Playback::default(),
        )?;
        app.windows = crate::Windows::local_file();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(880., 540., 1.)?;
        app.playback
            .open(Target::Local(path.to_string_lossy().into_owned()), false);
        app.playback.queue.set_sound(Sound {
            muted: true,
            ..Default::default()
        });
        let first = app.playback.queue.id();
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            ctx.frame(&mut screen, &mut app);
            if let Some(player) = &app.playback.engine {
                let status = player.status();
                anyhow::ensure!(status.error.is_none(), "failed to open local video");
                if status.audio_state == AudioState::Ready
                    && status.time_pos > 0.2
                    && app.playback.video.has_frame()
                {
                    break;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "waiting for picture and audio");
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
        let mut wide = cpui::Offscreen::new(1120., 760., 1.)?;
        ctx.input.pointer = Some((360., 300.));
        ctx.frame(&mut wide, &mut app);
        let seek_bounds = |ctx: &cpui::Context| {
            ctx.accessibility()
                .nodes
                .into_iter()
                .find(|(_, n)| n.label() == Some("播放进度"))
                .and_then(|(_, n)| n.bounds())
        };
        let bounds = seek_bounds(&ctx).ok_or_else(|| anyhow::anyhow!("missing seek bar"))?;
        assert!((bounds.x1 - bounds.x0 - 756.).abs() <= 1.);
        ctx.input.pointer = Some((820., 250.));
        ctx.frame(&mut wide, &mut app);
        ctx.frame(&mut wide, &mut app);
        assert!(seek_bounds(&ctx).is_none());
        ctx.input.pointer = Some((360., 300.));
        ctx.frame(&mut wide, &mut app);
        assert_eq!(seek_bounds(&ctx), Some(bounds));
        let start = app.playback.seconds().unwrap_or_default();
        ctx.input.push_shortcut(Shortcut::new('/').shift());
        ctx.frame(&mut wide, &mut app);
        ctx.frame(&mut wide, &mut app);
        assert!(app.player_help);
        assert_eq!(seek_bounds(&ctx), Some(bounds));
        ctx.input.push_shortcut(Shortcut::new('p'));
        ctx.frame(&mut wide, &mut app);
        assert!(app.playback.sidebar.visible(false));
        ctx.input.push_shortcut(Shortcut::new('w').ctrl());
        assert!(!ctx.frame(&mut wide, &mut app).request_close);
        assert!(app.player_help && app.playback.video.has_frame());
        tokio::time::sleep(Duration::from_millis(200)).await;
        ctx.frame(&mut wide, &mut app);
        assert!(app.playback.seconds().is_some_and(|time| time > start));
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut wide, &mut app);
        assert!(app.player_help);
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut wide, &mut app);
        assert!(!app.player_help);
        assert_eq!(app.playback.queue.id(), first);
        let before = app.playback.seconds().unwrap_or_default();
        let before_status = app.playback.engine.as_ref().map(Player::status);
        app.playback.open(Target::Local(String::new()), true);
        assert_eq!(app.playback.background.len(), 1);
        assert_eq!(app.playback.background[0].mode(), TabMode::Warm);
        ctx.frame(&mut screen, &mut app);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = app.playback.background[0].player.status().time_pos;
        assert!(after > before + 0.2, "background clock {before} -> {after}");
        ctx.input.push_shortcut(Shortcut::new('w').ctrl());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.queue.id(), first);
        assert!(app.playback.background.is_empty());
        assert!(!app.playback.suspended);
        assert!(app.playback.queue.sound().muted);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !app.playback.video.has_frame() {
            anyhow::ensure!(Instant::now() < deadline, "waiting for restored video");
            tokio::time::sleep(Duration::from_millis(16)).await;
            ctx.frame(&mut screen, &mut app);
        }
        let restored = app.playback.engine.as_ref().map(Player::status);
        assert!(before_status.zip(restored).is_some_and(|(before, after)| {
            before.stream_id == after.stream_id && before.seek_id == after.seek_id
        }));
        assert!(
            app.playback
                .seconds()
                .is_some_and(|time| time >= after - 0.1)
        );
        app.playback.close();
        Ok(())
    }

    fn hold_stream(
        playback: &mut Playback,
    ) -> (
        std::sync::mpsc::SyncSender<Source>,
        std::sync::mpsc::Sender<Result<Source, String>>,
    ) {
        let (finish, job) = Job::controlled();
        let (info, stream) = Stream::fixture(1, job);
        playback.loading = Some(stream);
        (info, finish)
    }

    #[tokio::test]
    async fn playlist_stays_interactive_during_switch_and_failure() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.timed.danmaku = false;
        app.playback.panel = Panel::Playlist;
        app.playback.queue.title("第一段");
        for i in 2..16 {
            app.playback.enqueue(format!("第{i}段"), Target::Episode(i));
        }
        let mut ctx = cpui::Context::new(crate::theme());
        let (w, h) = (1418., 900.);
        let mut screen = cpui::Offscreen::new(w, h, 1.)?;
        let bounds = |ctx: &cpui::Context, text: &str| {
            ctx.accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some(text) || n.value() == Some(text))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))
        };
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        let header = bounds(&ctx, "播放列表")?;
        for pointer in [Some((360., 300.)), None] {
            ctx.input.pointer = pointer;
            let frame = ctx.frame(&mut screen, &mut app);
            assert!(frame.damaged > 0. && frame.damaged < w * h * 0.3);
        }
        app.playback.open(Target::Episode(2), false);
        let (_, finish) = hold_stream(&mut app.playback);
        let frame = ctx.frame(&mut screen, &mut app);
        assert!(frame.damaged < w * h * 0.4);
        assert_eq!(bounds(&ctx, "播放列表")?, header);
        assert!(bounds(&ctx, "正在获取播放地址…")?.x1 < header.x0);
        assert!(bounds(&ctx, "第3段")?.x0 >= f64::from(w - SIDEBAR_WIDTH));
        ctx.input.push_shortcut(Shortcut::new('i'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.playback.queue.navigating_playlist());
        assert!(finish.send(Err("播放地址不可用".into())).is_ok());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(bounds(&ctx, "播放列表")?, header);
        assert!(bounds(&ctx, "重试")?.x1 < header.x0);
        assert_eq!(app.playback.queue.active_title(), Some("第2段"));
        ctx.input.push_shortcut(Shortcut::new('>'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.queue.current(), Some(&Target::Episode(3)));
        assert!(app.playback.error.is_none());
        Ok(())
    }

    #[test]
    fn retrying_history_keeps_the_local_fallback_until_the_part_is_resolved() {
        let mut playback = Playback::default();
        let history = Target::History {
            bvid: "BV1".into(),
            cid: 99,
        };
        let source = Source {
            bvid: "BV1".into(),
            cid: 2,
            duration: 60.,
            ..Source::default()
        };
        playback.preferences.remember(
            &source,
            &PlayerStatus {
                phase: PlaybackPhase::Playing,
                time_pos: 12.,
                ..Default::default()
            },
            true,
        );
        playback.open(history.clone(), false);
        assert_eq!(playback.remembered_part(&history), Some(2));
        playback.reload();
        assert_eq!(playback.remembered_part(&history), Some(2));
        assert_eq!(
            playback.remembered_part(&source::video_target("BV1".into(), 1)),
            None
        );
    }

    #[tokio::test]
    async fn switching_parts_and_tabs_preserves_the_right_archive_only() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        let playback = &mut app.playback;
        let target = |cid| source::video_target("BV1".into(), cid);
        playback.queue.open(target(1), false, None);
        playback.queue.title("演示");
        playback.panel = Panel::Comments;
        playback.comments = Comments::fixture(&mut app.covers)?;
        playback.details.expanded_description = true;
        let source = playback
            .source
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no source"))?;
        source.aid = 7;
        source.bvid = "BV1".into();
        source.start = Some(21.);
        let mut detail = rigili_bilibili::VideoDetail::default();
        detail.view.aid = 7;
        detail.view.bvid = "BV1".into();
        detail.view.title = "演示".into();
        detail.view.pages = (1..=2)
            .map(|page| rigili_bilibili::VideoPage {
                page,
                cid: page.into(),
                part: format!("第{page}段"),
                duration: u64::from(page) * 60,
            })
            .collect();
        assert!(source.update_detail(detail));
        let detail = source.detail.clone();
        playback.open(target(2), false);
        assert!(playback.changing_part && playback.source.is_none());
        let pending = playback
            .pending
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no metadata"))?;
        assert_eq!((pending.cid, pending.duration), (2, 120.));
        assert!(pending.videos.is_empty() && pending.audios.is_empty());
        assert!(pending.subtitles.is_none() && pending.start.is_none());
        assert!(
            detail
                .as_ref()
                .zip(pending.detail.as_ref())
                .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        );
        assert!(pending.part_metadata(&target(99)).is_none());
        assert!(
            pending
                .part_metadata(&source::video_target("BV2".into(), 1))
                .is_none()
        );
        assert_eq!(playback.comments.count(7), Some(24));
        assert!(playback.details.expanded_description);
        let (stale_info, stale_stream) = hold_stream(playback);
        playback.open(source::video_target("BV2".into(), 3), true);
        assert!(stale_info.send(Source::default()).is_err());
        assert!(stale_stream.send(Err("late error".into())).is_err());
        assert!(!playback.changing_part && playback.pending.is_none());
        assert_eq!(playback.comments.count(7), None);
        assert!(!playback.details.expanded_description);
        playback.panel = Panel::Playlist;
        playback.open(target(2), true);
        assert_eq!(playback.panel, Panel::Comments);
        assert_eq!(playback.comments.count(7), Some(24));
        assert!(playback.details.expanded_description);
        assert_eq!(playback.pending.as_ref().map(|s| s.cid), Some(2));
        playback.reload();
        assert_eq!(playback.comments.count(7), Some(24));
        playback.open(source::video_target("BV3".into(), 1), false);
        assert!(playback.pending.is_none());
        assert_eq!(playback.comments.count(7), None);
        Ok(())
    }

    #[tokio::test]
    async fn comments_keep_their_anchor_across_panels_and_restored_tabs() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.timed.danmaku = false;
        app.playback.comments = Comments::fixture(&mut app.covers)?;
        app.playback.panel = Panel::Comments;
        let source = app
            .playback
            .source
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("no source"))?;
        source.aid = 7;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(1120., 500., 1.)?;
        let comment_y = |ctx: &cpui::Context| {
            ctx.accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.value() == Some("示例用户") || n.label() == Some("示例用户"))
                .and_then(|(_, n)| n.bounds())
                .map(|b| b.y0)
                .ok_or_else(|| anyhow::anyhow!("missing comment"))
        };
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        let initial = comment_y(&ctx).ok();
        ctx.input.pointer = Some((920., 365.));
        ctx.input.scroll = 120.;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        let y = comment_y(&ctx)?;
        assert!(initial.is_none_or(|top| y < top - 50.));
        for label in ["简介", "播放列表"] {
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, label)?;
            ctx.frame(&mut screen, &mut app);
            assert!(comment_y(&ctx).is_err());
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "评论")?;
            for _ in 0..4 {
                ctx.frame(&mut screen, &mut app);
            }
            let restored = comment_y(&ctx)?;
            assert!((restored - y).abs() < 1., "{label}: {y} -> {restored}");
        }
        for visible in [false, true] {
            ctx.input.push_shortcut(Shortcut::new('p'));
            for _ in 0..4 {
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(app.playback.sidebar.visible(false), visible);
        }
        assert!((comment_y(&ctx)? - y).abs() < 1.);
        app.playback.open(Target::Episode(2), true);
        let (info, _) = hold_stream(&mut app.playback);
        assert!(
            info.send(Source {
                aid: 8,
                cid: 2,
                title: "下一条".into(),
                ..Default::default()
            })
            .is_ok()
        );
        app.playback.panel = Panel::Playlist;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.queue.active_title(), Some("下一条"));
        assert!(app.playback.source.is_none());
        assert!(comment_y(&ctx).is_err());
        app.playback.open(Target::Episode(1), true);
        hold_stream(&mut app.playback);
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!((comment_y(&ctx)? - y).abs() < 1.);
        assert_eq!(app.playback.comments.count(7), Some(24));
        Ok(())
    }

    fn offline_player() -> anyhow::Result<crate::Desktop> {
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            Playback::default(),
        )?;
        app.client.set_cookies([("DedeUserID".into(), "42".into())]);
        app.windows = crate::Windows::local_file();
        app.playback.open(Target::Episode(1), false);
        app.playback.engine = Some(Player::new_software());
        app.playback.source = Some(Source {
            cid: 1,
            videos: vec![("1080P60".into(), String::new()), Default::default()],
            audios: vec![("杜比音轨".into(), String::new()), Default::default()],
            parts: vec![
                ("上".into(), Target::Episode(1)),
                ("下".into(), Target::Episode(2)),
            ],
            subtitles: Some(rigili_bilibili::SubtitleInfo {
                subtitles: vec![rigili_bilibili::SubtitleTrack {
                    lan_doc: "中文（简体）".into(),
                    subtitle_url: "//i0.hdslb.com/sub".into(),
                    ..Default::default()
                }],
            }),
            ..Default::default()
        });
        Ok(app)
    }

    #[test]
    fn player_feedback_follows_keys_and_buttons_inside_the_video() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(1180., 680., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert!(app.playback.controls.notice.is_none());
        for (key, message) in [
            (Shortcut::new(Key::Right).shift(), "播放速度 1.25×"),
            (Shortcut::new('m'), "已静音"),
            (Shortcut::new('d'), "弹幕已关闭"),
        ] {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            assert_eq!(
                app.playback.controls.feedback(Instant::now(), false),
                Some(message)
            );
            let snapshot = screen.snapshot();
            let visible = snapshot
                .pixels
                .chunks(snapshot.width as usize)
                .skip(TITLE_HEIGHT as usize + 16)
                .take(40)
                .any(|row| row[360..480].iter().any(|p| p & 0xff > 128));
            assert!(visible, "{message}");
        }
        ctx.input.pointer = Some((150., 200.));
        ctx.frame(&mut screen, &mut app);
        for (button, message) in [
            ("开启弹幕", "弹幕已开启"),
            ("恢复声音  M", "已取消静音"),
            ("倍速", "已取消静音"),
            ("1.5×", "播放速度 1.5×"),
        ] {
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, button)?;
            assert_eq!(
                app.playback.controls.feedback(Instant::now(), false),
                Some(message)
            );
        }
        app.playback.reset_stream();
        assert!(app.playback.controls.notice.is_none());
        Ok(())
    }

    fn play_short_video(app: &crate::Desktop) -> anyhow::Result<Player> {
        let player = app
            .playback
            .engine
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing player"))?;
        let frame = format!("FRAME\n{}", "x".repeat(32 * 24 * 3 / 2));
        let video = format!(
            "data:video/x-yuv4mpeg,YUV4MPEG2 W32 H24 F24:1 Ip A1:1 C420jpeg\n{}",
            frame.repeat(8)
        );
        player.load(&video, None, None);
        Ok(player)
    }

    async fn wait_phase(
        player: &Player,
        phase: PlaybackPhase,
    ) -> anyhow::Result<Arc<PlayerStatus>> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = player.status();
                anyhow::ensure!(status.error.is_none(), "{:?}", status.error);
                if status.phase == phase {
                    return Ok(status);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?
    }

    #[tokio::test]
    async fn finished_episode_advances_from_zero_unless_the_user_rewinds() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.enqueue("下一部".into(), Target::Episode(3));
        let player = play_short_video(&app)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(640., 480., 1.)?;
        wait_phase(&player, PlaybackPhase::Ended).await?;
        ctx.input.push_shortcut(Shortcut::new(Key::Left));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.queue.current(), Some(&Target::Episode(1)));
        assert!(wait_phase(&player, PlaybackPhase::Playing).await?.paused);
        ctx.input.push_shortcut(Shortcut::new(Key::Space));
        ctx.frame(&mut screen, &mut app);
        wait_phase(&player, PlaybackPhase::Ended).await?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.queue.current(), Some(&Target::Episode(2)));
        assert_eq!(app.playback.resume, Some(0.));
        assert!(!app.playback.restore_part && !app.playback.queue.sound().paused);
        assert_eq!(app.playback.queue.future_len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn last_episode_keeps_frame_and_danmaku_and_can_rewind_paused() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.queue.open(Target::Episode(2), false, None);
        app.playback.enqueue("下一部".into(), Target::Episode(3));
        app.playback.timed = Timed::fixture([rigili_bilibili::Danmaku {
            id: 1,
            time: 0.05,
            mode: rigili_bilibili::DanmakuMode::Top,
            font_size: 25,
            color: 0xffffff,
            likes: 0,
            mid_hash: None,
            text: "END".into(),
        }]);
        let player = play_short_video(&app)?;
        let end = wait_phase(&player, PlaybackPhase::Ended).await?;
        assert!(end.paused);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(640., 480., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.playback.queue.current(), Some(&Target::Episode(2)));
        assert!(app.playback.video.has_frame());
        let has_message = |screen: &cpui::Offscreen| {
            let snapshot = screen.snapshot();
            let width = snapshot.width as usize;
            let center = width / 2;
            snapshot
                .pixels
                .chunks_exact(width)
                .skip(TITLE_HEIGHT as usize)
                .take(26)
                .any(|row| row[center - 36..center + 36].iter().any(|p| p & 0xff > 200))
        };
        assert!(has_message(&screen));
        ctx.input.push_shortcut(Shortcut::new(Key::Left));
        ctx.frame(&mut screen, &mut app);
        let rewound = wait_phase(&player, PlaybackPhase::Playing).await?;
        assert!(rewound.paused && rewound.time_pos == 0.);
        assert_eq!(rewound.stream_id, end.stream_id);
        assert_ne!(rewound.seek_id, end.seek_id);
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(!has_message(&screen));
        ctx.input.push_shortcut(Shortcut::new(Key::Space));
        ctx.frame(&mut screen, &mut app);
        assert!(wait_phase(&player, PlaybackPhase::Ended).await?.paused);
        ctx.input.pointer = Some((300., 180.));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        let replay = wait_phase(&player, PlaybackPhase::Playing).await?;
        assert!(!replay.paused && replay.seek_id != rewound.seek_id);
        Ok(())
    }

    fn live_fixture(room: u64, current_qn: u32) -> anyhow::Result<Source> {
        use rigili_bilibili::{LivePlayback, LiveQuality};
        let mut source = source::live_source(
            room,
            LivePlayback {
                current_qn,
                qualities: [(10000, "原画"), (400, "蓝光"), (150, "高清")]
                    .into_iter()
                    .map(|(qn, label)| LiveQuality {
                        qn,
                        label: label.into(),
                    })
                    .collect(),
                urls: vec!["https://live.invalid/main".into()],
            },
        )
        .map_err(anyhow::Error::msg)?;
        source.videos[0].1 = "/dev/null".into();
        Ok(source)
    }

    #[test]
    fn live_controls_offer_quality_and_one_editor_without_speed_or_seek() -> anyhow::Result<()> {
        for width in [360., 680., 720., 1418.] {
            let mut app = offline_player()?;
            app.playback.queue.open(Target::Live(42), false, None);
            app.playback.source = Some(live_fixture(42, 400)?);
            app.playback.timed.danmaku = false;
            app.playback.preferences.controls.speed = 1.75;
            let mut ctx = cpui::Context::new(cpui::Theme {
                motion: 0.,
                ..crate::theme()
            });
            let mut screen = cpui::Offscreen::new(width, 540., 1.)?;
            ctx.input.pointer = Some((120., 120.));
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            ctx.input.push_shortcut(Shortcut::new('p'));
            ctx.frame(&mut screen, &mut app);
            let tree = ctx.accessibility();
            let fullscreen = tree
                .nodes
                .iter()
                .find(|(_, n)| n.label() == Some("全屏  F"))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing fullscreen control"))?;
            assert!(fullscreen.x1 > f64::from(width - SIDEBAR_WIDTH));
            let editor = "发一条弹幕，回车发送";
            let inputs: Vec<_> = tree
                .nodes
                .iter()
                .filter(|(_, n)| n.placeholder() == Some(editor))
                .collect();
            assert_eq!(inputs.len(), 1, "width={width}");
            let bounds = inputs[0]
                .1
                .bounds()
                .ok_or_else(|| anyhow::anyhow!("missing editor bounds"))?;
            assert!(
                bounds.x0 >= 0.
                    && bounds.x1 <= f64::from(width)
                    && bounds.x1 - bounds.x0 > 80.
                    && bounds.y1 <= 540.,
                "{bounds:?}"
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|(_, n)| matches!(n.label(), Some("倍速" | "音质" | "画质")))
            );
            for shortcut in [
                Shortcut::new(Key::Right).shift(),
                Shortcut::new(Key::Left).shift(),
                Shortcut::new('0'),
            ] {
                ctx.input.push_shortcut(shortcut);
                ctx.frame(&mut screen, &mut app);
                assert_eq!(app.playback.preferences.controls.speed, 1.75);
            }
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "直播清晰度")?;
            for label in ["原画", "蓝光", "高清"] {
                assert!(
                    ctx.accessibility()
                        .nodes
                        .iter()
                        .any(|(_, n)| n.label() == Some(label)),
                    "{label} missing at {width}"
                );
            }
            ctx.input.push_shortcut(Shortcut::new('b'));
            ctx.frame(&mut screen, &mut app);
            app.playback.controls = Controls::default();
            ctx.input.pointer = None;
            ctx.input.push_shortcut(Shortcut::new('/'));
            ctx.frame(&mut screen, &mut app);
            ctx.input.text = "直播测试".into();
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let tree = ctx.accessibility();
            assert!(
                tree.nodes
                    .iter()
                    .any(|(id, n)| *id == tree.focus && n.value() == Some("直播测试"))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_quality_uses_fresh_urls_and_ignores_stale_or_failed_requests()
    -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.queue.open(Target::Live(42), false, None);
        app.playback.source = Some(live_fixture(42, 400)?);
        app.playback.timed.danmaku = false;
        app.playback.preferences.controls.quality = Some(80);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 540., 1.)?;
        let mut deliver = |room, response| {
            let (tx, stream) = Job::controlled();
            assert!(tx.send(response).is_ok());
            app.playback.live_switch = Some(LiveSwitch {
                room,
                qn: 150,
                stream,
            });
            ctx.frame(&mut screen, &mut app);
            let live = app
                .playback
                .source
                .as_ref()
                .and_then(|s| s.live.as_ref())
                .expect("live");
            let status = app.playback.engine.as_ref().expect("player").status();
            assert_eq!(app.playback.preferences.controls.quality, Some(80));
            (
                live.current_qn,
                app.playback.preferences.controls.live_quality,
                status.stream_id,
            )
        };
        assert_eq!(deliver(42, Err("请求失败".into())), (400, None, 0));
        assert_eq!(deliver(7, Ok(live_fixture(7, 150)?)), (400, None, 0));
        assert_eq!(deliver(42, Ok(live_fixture(42, 400)?)), (400, None, 0));
        assert_eq!(deliver(42, Ok(live_fixture(42, 150)?)), (150, Some(150), 1));
        Ok(())
    }

    #[tokio::test]
    async fn live_load_ignores_saved_video_speed_and_position() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.queue.open(Target::Live(42), false, None);
        app.playback.source = None;
        app.playback.timed.danmaku = false;
        app.playback.preferences.controls.speed = 2.;
        app.playback.resume = Some(17.);
        let player = app.playback.engine.as_ref().expect("player").clone();
        player.set_speed(2.);
        let (_, finish) = hold_stream(&mut app.playback);
        assert!(finish.send(Ok(live_fixture(42, 400)?)).is_ok());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 540., 1.)?;
        ctx.frame(&mut screen, &mut app);
        for _ in 0..100 {
            if player.status().error.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let status = player.status();
        assert_eq!(status.stream_id, 1);
        assert_eq!((status.speed, status.time_pos), (1., 0.));
        assert_eq!(app.playback.preferences.controls.speed, 2.);
        Ok(())
    }

    #[test]
    fn slash_writes_danmaku_unless_navigating_visible_comments() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        app.playback.comments = Comments::fixture(&mut app.covers)?;
        app.playback.timed.danmaku = false;
        let source = app
            .playback
            .source
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing source"))?;
        source.aid = 7;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(1418., 720., 1.)?;
        ctx.frame(&mut screen, &mut app);
        let mut press = |key, expected: Option<&str>| {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let tree = ctx.accessibility();
            let focused = tree.nodes.iter().find(|(id, _)| *id == tree.focus);
            assert_eq!(focused.and_then(|(_, node)| node.placeholder()), expected);
        };
        let slash = Shortcut::new('/');
        let esc = Shortcut::new(Key::Escape);
        let danmaku = Some("发一条弹幕，回车发送");
        let comment = Some("发一条友善的评论");
        press(slash, danmaku);
        press(esc, None);
        press(Shortcut::new('c'), None);
        press(slash, danmaku);
        press(esc, None);
        press(Shortcut::new('i'), None);
        press(slash, comment);
        press(esc, None);
        press(Shortcut::new('p'), None);
        press(slash, danmaku);
        assert!(app.playback.panel == Panel::Comments);
        assert!(!app.playback.sidebar.visible(false));
        Ok(())
    }

    #[test]
    fn slash_reaches_the_danmaku_editor_without_a_visible_control_bar() -> anyhow::Result<()> {
        for (width, panel) in [
            (720., Panel::Details),
            (1120., Panel::Playlist),
            (1180., Panel::Comments),
            (1418., Panel::Details),
        ] {
            let mut app = offline_player()?;
            app.playback
                .sidebar
                .set_visible(narrow_window(width, false), true);
            app.playback.panel = panel;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(width, 540., 1.)?;
            ctx.frame(&mut screen, &mut app);
            for text in ["/", "测试", "/"] {
                if text == "/" {
                    ctx.input.push_shortcut(Shortcut::new('/'));
                }
                ctx.input.text = text.into();
                ctx.frame(&mut screen, &mut app);
                ctx.frame(&mut screen, &mut app);
            }
            let tree = ctx.accessibility();
            let input = tree
                .nodes
                .iter()
                .find(|(id, _)| *id == tree.focus)
                .map(|(_, node)| node)
                .ok_or_else(|| anyhow::anyhow!("missing focus"))?;
            assert_eq!(input.value(), Some("测试/"));
            let bounds = input
                .bounds()
                .ok_or_else(|| anyhow::anyhow!("missing input"))?;
            assert!(
                bounds.x1 > bounds.x0
                    && bounds.y1 > bounds.y0
                    && bounds.y0 >= 0.
                    && bounds.y1 <= 540.
            );
            assert!(bounds.x1 <= f64::from(width - SIDEBAR_WIDTH));
            assert!(app.playback.panel == panel);
            ctx.input.push_shortcut(Shortcut::new(Key::Escape));
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            assert!(!app.playback.timed.composing());
            assert!(
                !ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.value() == Some("测试/"))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn fullscreen_starts_once_per_player_window() -> anyhow::Result<()> {
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            Playback::with_preferences(Preferences::default()),
        )?;
        app.windows = crate::Windows::local_file();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(1120., 760., 1.)?;
        app.playback.open(Target::Local("first.mp4".into()), false);
        assert!(app.playback.fullscreen);
        assert_eq!(ctx.frame(&mut screen, &mut app).fullscreen, None);
        ctx.input.push_shortcut(Shortcut::new('b'));
        assert_eq!(ctx.frame(&mut screen, &mut app).fullscreen, None);
        assert!(app.playback.fullscreen);
        ctx.input.push_shortcut(Shortcut::new('f'));
        assert_eq!(ctx.frame(&mut screen, &mut app).fullscreen, Some(false));

        app.playback.open(Target::Local("next.mp4".into()), false);
        app.playback.open(Target::Local("tab.mp4".into()), true);
        for key in [Shortcut::new(Key::Tab), Shortcut::new('r')] {
            ctx.input.push_shortcut(key);
            assert_eq!(ctx.frame(&mut screen, &mut app).fullscreen, None);
            assert!(!app.playback.fullscreen);
        }

        assert!(cpui::App::close_requested(&mut app, cpui::Window::MAIN));
        app.playback
            .open(Target::Local("reopened.mp4".into()), false);
        ctx.input.push_shortcut(Shortcut::new('f'));
        assert_eq!(ctx.frame(&mut screen, &mut app).fullscreen, Some(false));
        Ok(())
    }

    #[test]
    fn back_dismisses_layers_without_toggling_fullscreen() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(1180., 680., 1.)?;
        ctx.input.pointer = Some((150., 200.));
        ctx.frame(&mut screen, &mut app);
        let press = |ctx: &mut cpui::Context,
                     screen: &mut cpui::Offscreen,
                     app: &mut crate::Desktop,
                     key| {
            ctx.input.push_shortcut(key);
            ctx.frame(screen, app);
            ctx.frame(screen, app);
        };
        let back = Shortcut::new('b');
        let esc = Shortcut::new(Key::Escape);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('f'));
        assert!(app.playback.fullscreen);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('/').shift());
        press(&mut ctx, &mut screen, &mut app, esc);
        assert!(app.player_help);
        press(&mut ctx, &mut screen, &mut app, back);
        assert!(!app.player_help && app.playback.fullscreen);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "弹幕设置")?;
        let popup = |ctx: &cpui::Context| {
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("精细调节"))
        };
        assert!(popup(&ctx));
        press(&mut ctx, &mut screen, &mut app, esc);
        assert!(popup(&ctx));
        press(&mut ctx, &mut screen, &mut app, back);
        assert!(!popup(&ctx) && app.playback.fullscreen);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('v'));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('i'));
        press(&mut ctx, &mut screen, &mut app, esc);
        assert!(app.playback.queue.navigating_playlist());
        press(&mut ctx, &mut screen, &mut app, back);
        assert!(!app.playback.queue.navigating_playlist());
        assert!(app.playback.fullscreen);
        press(&mut ctx, &mut screen, &mut app, esc);
        assert!(app.playback.fullscreen);
        press(&mut ctx, &mut screen, &mut app, back);
        assert!(app.playback.fullscreen);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('f'));
        assert!(!app.playback.fullscreen);
        Ok(())
    }

    #[test]
    fn danmaku_popup_keeps_the_video_and_sidebar_in_place() -> anyhow::Result<()> {
        let mut app = offline_player()?;
        for (width, sidebar, scale) in [
            (720., true, 1.75),
            (720., false, 1.),
            (1180., true, 1.),
            (1418., true, 1.75),
        ] {
            app.playback
                .sidebar
                .set_visible(narrow_window(width, false), sidebar);
            let video_width = if sidebar {
                width - SIDEBAR_WIDTH
            } else {
                width
            };
            let mut theme = crate::theme();
            theme.motion = 0.;
            let mut ctx = cpui::Context::new(theme);
            let mut screen =
                cpui::Offscreen::with_fonts(width, 440., scale, &crate::options(true).fonts)?;
            ctx.input.pointer = Some((150., 200.));
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let mut buttons = Vec::new();
            for label in [
                "关闭弹幕",
                "弹幕设置",
                "画质",
                "音质",
                "倍速",
                "字幕",
                "选集",
                "全屏  F",
            ] {
                let rect = nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label}"))?;
                assert!(
                    rect.x0 >= 0. && rect.x1 <= f64::from(video_width),
                    "{label} {rect:?}"
                );
                buttons.push((label, rect));
            }
            for (i, (a, r)) in buttons.iter().enumerate() {
                for (b, s) in &buttons[..i] {
                    assert!(
                        r.x0 >= s.x1 || r.x1 <= s.x0 || r.y0 >= s.y1 || r.y1 <= s.y0,
                        "{a} {r:?} and {b} {s:?}"
                    );
                }
            }
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "关闭弹幕")?;
            assert!(!app.playback.timed.danmaku);
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "弹幕设置")?;
            ctx.frame(&mut screen, &mut app);
            let popup = ctx.accessibility().nodes;
            assert!(!popup.iter().any(|(_, n)| n.label() == Some("弹幕列表")));
            let toggle = popup
                .iter()
                .find(|(_, n)| n.label() == Some("精细调节"))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing 精细调节"))?;
            assert!(toggle.x1 < f64::from(video_width), "{toggle:?}");
            assert_eq!(app.playback.preferences.controls.style, Style::default());
            for label in ["25%", "特大", "快", "1/2"] {
                crate::tests::click_label(&mut ctx, &mut screen, &mut app, label)?;
            }
            assert_eq!(
                app.playback.preferences.controls.style,
                Style {
                    opacity: 0.25,
                    font_scale: 1.5,
                    scroll_seconds: 5.,
                    area_ratio: 0.5,
                    ..Style::default()
                }
            );
            assert!(app.playback.controls.interacting);
            assert!(!app.playback.timed.danmaku && !app.playback.timed.subtitles);
            assert!(app.playback.panel == Panel::Details);
            assert_eq!(
                app.playback.sidebar.visible(narrow_window(width, false)),
                sidebar
            );
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "精细调节")?;
            ctx.frame(&mut screen, &mut app);
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "恢复默认样式")?;
            assert_eq!(app.playback.preferences.controls.style, Style::default());
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "常用选项")?;
            ctx.input.push_shortcut(Shortcut::new('b'));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.playback.panel, Panel::Details);
            assert_eq!(
                app.playback.sidebar.visible(narrow_window(width, false)),
                sidebar
            );
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "开启弹幕")?;
            assert!(app.playback.timed.danmaku);
        }
        Ok(())
    }

    #[test]
    fn quality_and_speed_fit_and_menu_keeps_full_names() -> anyhow::Result<()> {
        struct Bar {
            controls: Controls,
            quality: usize,
            tracks: [(String, String); 2],
            widths: [f32; 2],
        }
        impl cpui::App for Bar {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let short = ["1080P60", "1080P+"][self.quality];
                let font = cpui::Font::ui(ui.theme().font_size);
                self.widths = [short, "1.25×"].map(|s| ui.font_system().measure(font, s));
                ui.row().w_fill().gap(4).children(|ui| {
                    ui.spacer();
                    if let Some(choice) = self.controls.track(
                        ui,
                        "画质",
                        Some(short),
                        self.quality,
                        &self.tracks,
                        self.quality == 0,
                    ) {
                        self.quality = choice.index().unwrap_or_default();
                    }
                    self.controls.speed(ui, 1.25);
                });
            }
        }
        for (width, scale) in [(300., 1.), (640., 1.75)] {
            let mut app = Bar {
                controls: Controls::default(),
                quality: 0,
                tracks: [
                    ("高清 1080P60".into(), String::new()),
                    ("高清 1080P 高码率".into(), String::new()),
                ],
                widths: [0.; 2],
            };
            let mut theme = crate::theme();
            theme.motion = 0.;
            let mut ctx = cpui::Context::new(theme);
            let mut screen =
                cpui::Offscreen::with_fonts(width, 240., scale, &crate::options(true).fonts)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |label: &str| {
                nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label}"))
            };
            let quality = bounds("画质")?;
            let speed = bounds("倍速")?;
            assert!(quality.x0 >= 0. && quality.x1 < speed.x0 && speed.x1 <= f64::from(width));
            for (button, text) in [quality, speed].into_iter().zip(app.widths) {
                assert!(button.x1 - button.x0 >= f64::from(text + 2. * theme.spacing));
            }
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "画质")?;
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "高清 1080P 高码率")?;
            assert_eq!(app.quality, 1);
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "画质")?;
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "自动")?;
            assert_eq!(app.quality, 0);
        }
        Ok(())
    }

    #[test]
    fn media_details_separate_source_and_output() {
        use rigili_player::{VideoSignal, VideoSize};
        let mut status = PlayerStatus {
            video_codec: Some("hevc".into()),
            video_size: Some(VideoSize::new(3840, 2160)),
            video_signal: Some(VideoSignal {
                source: TransferKind::Pq,
                output: TransferKind::Sdr,
            }),
            audio_state: AudioState::Ready,
            audio_codec: Some("flac".into()),
            audio_source_rate: Some(96_000),
            audio_bit_depth: Some(24),
            audio_channels: Some(2),
            audio_output_rate: Some(48_000),
            ..Default::default()
        };
        let details = media_details(&status);
        assert!(details.contains("3840×2160 · HEVC · HDR (PQ) → SDR 色调映射"));
        assert!(details.contains("FLAC · 96 kHz · 24 位 · 2 声道"));
        assert!(details.contains("应用音频输出  48 kHz · 32 位浮点 · 立体声"));
        status.video_signal = Some(VideoSignal {
            source: TransferKind::Hlg,
            output: TransferKind::Hlg,
        });
        status.audio_codec = Some("eac3".into());
        status.audio_channels = Some(6);
        status.audio_source_rate = Some(48_000);
        status.audio_bit_depth = None;
        let details = media_details(&status);
        assert!(details.contains("10 位 HDR (HLG) 输出"));
        assert!(details.contains("E-AC-3 · 48 kHz · 6 声道"));
        assert!(details.contains("下混为立体声"));
        status.video_signal = None;
        status.audio_state = AudioState::Loading;
        assert!(media_details(&status).is_empty());
    }

    #[test]
    fn playback_clock() {
        assert_eq!(clock(65.9), "01:05");
        assert_eq!(clock(3662.), "1:01:02");
    }
}

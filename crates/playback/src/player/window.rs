rigili_macro::mod_prv!(info, media, render, watch);

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_player::{PlaybackPhase, Player, PlayerStatus};

use super::surface::{PlayerEvent, PlayerView};
use crate::info::{InfoEvent, InfoPanel, InfoSelections, InfoTab};
use crate::request::{
    PlaybackRequest, PlaybackSource, Resolved, Streams, resolve, resolve_streams,
};
use rigili_bilibili::{
    Chapter, Client, EpisodeId, PgcEpisode, SubtitleFile, SubtitleTrack, VideoPage,
};
use rigili_core::client;
use rigili_core::format_duration;
use rigili_core::runtime::{ApiTaskError, spawn_api};
use rigili_core::{FocusMain, OpenSearch, OpenSpace};
use rigili_core::{api_error_message, api_task_error_message};

const INFO_MIN_WINDOW: Pixels = px(1000.);

// Play URLs carry a time-limited CDN token, so a cached one is only trusted
// for a short while; past that a tab pays the resolve cost again.
const STREAMS_TTL: Duration = Duration::from_secs(600);
const BACKGROUND_REAP_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistAdd {
    Added,
    AlreadyPresent,
    Unavailable,
}

fn resume_start(cx: &App, bvid: &str, cid: u64, last_play_time: f64, duration: f64) -> Option<f64> {
    let settings = crate::settings::current(cx);
    if settings.has_resume(bvid) {
        settings
            .resume_point(bvid, cid)
            .and_then(|position| watch::resume_seconds(position, duration))
    } else {
        watch::resume_position(last_play_time, duration)
    }
}

pub struct PlayerWindow {
    player: Entity<PlayerView>,
    client: Option<Arc<Client>>,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_id: u64,
    show_info: bool,
    /// The tab whose stream is currently loaded in the shared player.
    session: Option<u64>,
    /// Bumped whenever the shared player is handed to another tab, so the
    /// watch heartbeat does not count time spent on a different video.
    epoch: u64,
    watch_task: Option<Task<()>>,
    _player_sub: Subscription,
    _focus_sub: Subscription,
}

struct Tab {
    id: u64,
    request: PlaybackRequest,
    title: SharedString,
    is_live: bool,
    loaded: bool,
    loading: bool,
    error: Option<String>,
    generation: u64,
    danmaku_task: Option<Task<()>>,
    info: Entity<InfoPanel>,
    info_focused: bool,
    _info_sub: Subscription,
    resume: Option<f64>,
    paused: bool,
    volume: f64,
    muted: bool,
    background_playing: bool,
    pages: Vec<VideoPage>,
    episodes: Vec<PgcEpisode>,
    chapters: Vec<Chapter>,
    subtitles: Vec<SubtitleTrack>,
    subtitle_files: Vec<Option<SubtitleFile>>,
    subtitle: Option<usize>,
    subtitle_loading: Option<usize>,
    subtitle_task: Option<Task<()>>,
    streams: Option<CachedStreams>,
    /// Only tabs actively playing background audio keep their own player.
    player: Option<Player>,
    background_idle_since: Option<Instant>,
}

struct CachedStreams {
    streams: Streams,
    at: Instant,
}

impl Tab {
    fn take_player(&mut self) -> Option<Player> {
        self.background_idle_since = None;
        self.player.take()
    }

    fn leave_background(&mut self, status: &PlayerStatus) {
        self.background_playing = false;
        self.resume = stash_resume(status.phase, status.time_pos, self.resume);
        self.paused = status.paused;
    }
}

struct StreamTarget {
    tab_id: u64,
    generation: u64,
    bvid: String,
    cid: u64,
    resume: Option<f64>,
    paused: bool,
}

impl EventEmitter<OpenSpace> for PlayerWindow {}
impl EventEmitter<OpenSearch> for PlayerWindow {}
impl EventEmitter<FocusMain> for PlayerWindow {}

impl PlayerWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>, request: PlaybackRequest) -> Self {
        let player = cx.new(|cx| PlayerView::new(window, cx));
        let player_sub = cx.subscribe_in(
            &player,
            window,
            |this, _, event: &PlayerEvent, window, cx| match event {
                PlayerEvent::SelectPage(cid) => this.select_page(*cid, cx),
                PlayerEvent::RequestSubtitle(index) => this.request_subtitle(*index, cx),
                PlayerEvent::Ended => this.schedule_advance(window, cx),
            },
        );
        // Key bindings are looked up along the focused node's context stack, so
        // once the focused element unmounts (the auto-hiding bar, a comment row
        // scrolled away) the stack is empty and every player shortcut silently
        // stops matching until something focuses an element again.
        let focus_sub = cx.on_focus_lost(window, |this, window, cx| {
            rigili_monitor::monitor!("player", "focus lost, returning to the video surface");
            this.player
                .update(cx, |player, cx| player.focus_player(window, cx));
        });
        let (client, error) = match client::get(cx) {
            Ok(client) => (Some(client), None),
            Err(error) => (None, Some(api_error_message(error))),
        };
        let mut view = Self {
            player,
            client,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 0,
            show_info: true,
            session: None,
            epoch: 0,
            watch_task: None,
            _player_sub: player_sub,
            _focus_sub: focus_sub,
        };
        let mut tab = view.make_tab(window, cx, request.clone());
        tab.error = error;
        view.tabs.push(tab);
        if view.client.is_some() {
            view.start_active(request, cx);
        }
        view.spawn_watch_report(window, cx);
        view.spawn_warm_reaper(window, cx);
        cx.on_release(|this: &mut Self, cx| {
            let retired = this
                .tabs
                .iter_mut()
                .filter_map(Tab::take_player)
                .collect::<Vec<_>>();
            if !retired.is_empty() {
                cx.background_spawn(async move {
                    drop(retired);
                    rigili_core::memory::reclaim();
                })
                .detach();
            }
        })
        .detach();
        view
    }

    fn make_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        request: PlaybackRequest,
    ) -> Tab {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        let selections = InfoSelections::new(window, cx);
        let info = cx.new(|cx| InfoPanel::new(selections, cx));
        let info_sub = cx.subscribe_in(
            &info,
            window,
            move |this, _, event: &InfoEvent, window, cx| {
                this.on_info_event(id, event, window, cx);
            },
        );
        let is_live = matches!(request.source, PlaybackSource::Live { .. });
        info.update(cx, |info, cx| {
            info.enable_playlist_persistence();
            info.start_playlist(request.clone(), cx);
        });
        Tab {
            id,
            title: if request.title.is_empty() {
                "加载中…".into()
            } else {
                request.title.clone().into()
            },
            request,
            is_live,
            loaded: false,
            loading: false,
            error: None,
            generation: 0,
            danmaku_task: None,
            info,
            info_focused: false,
            _info_sub: info_sub,
            resume: None,
            paused: false,
            volume: crate::settings::DEFAULT_VOLUME,
            muted: false,
            background_playing: false,
            pages: Vec::new(),
            episodes: Vec::new(),
            chapters: Vec::new(),
            subtitles: Vec::new(),
            subtitle_files: Vec::new(),
            subtitle: None,
            subtitle_loading: None,
            subtitle_task: None,
            streams: None,
            player: None,
            background_idle_since: None,
        }
    }

    fn on_info_event(
        &mut self,
        tab_id: u64,
        event: &InfoEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[self.active].id != tab_id {
            return;
        }
        match event {
            InfoEvent::SelectPage(cid) => self.select_page(*cid, cx),
            InfoEvent::SelectSeasonEpisode {
                bvid,
                cid,
                title,
                new_tab,
            } => {
                let request = PlaybackRequest::video(title.clone(), bvid.clone(), *cid);
                if *new_tab {
                    self.play(request, true, window, cx);
                } else {
                    self.switch_season_episode(request, cx);
                }
            }
            InfoEvent::PlayRelated {
                bvid,
                cid,
                title,
                new_tab,
            } => {
                let request = PlaybackRequest::video(title.clone(), bvid.clone(), Some(*cid));
                self.play(request, *new_tab, window, cx);
            }
            InfoEvent::ToggleFollow { mid, follow } => self.set_follow(*mid, *follow, cx),
            InfoEvent::ToggleLike { aid, like } => self.set_like(*aid, *like, cx),
            InfoEvent::OpenSpace { mid, name } => cx.emit(OpenSpace {
                mid: *mid,
                name: name.clone(),
            }),
            InfoEvent::Search { keyword } => cx.emit(OpenSearch {
                keyword: keyword.clone(),
            }),
            InfoEvent::PlayPlaylistEntry(request) => {
                self.start_active(request.clone(), cx);
            }
            InfoEvent::PlaylistChanged => cx.notify(),
            InfoEvent::TabChanged => cx.notify(),
            InfoEvent::Reload => self.refresh_info(cx),
        }
    }

    fn tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    fn tab_info(&self, id: u64) -> Option<Entity<InfoPanel>> {
        self.tab_index(id)
            .map(|index| self.tabs[index].info.clone())
    }

    fn is_active(&self, id: u64, generation: u64) -> bool {
        let tab = self.tab();
        tab.id == id && tab.generation == generation
    }

    fn generation_matches(&self, id: u64, generation: u64) -> bool {
        self.tab_index(id)
            .is_some_and(|index| self.tabs[index].generation == generation)
    }

    pub fn play(
        &mut self,
        request: PlaybackRequest,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if new_tab {
            self.open_tab(request, window, cx);
        } else {
            self.navigate(request, cx);
        }
    }

    fn open_tab(&mut self, request: PlaybackRequest, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| same_source(&tab.request.source, &request.source))
        {
            if index != self.active {
                self.select_tab(index, window, cx);
            }
            return;
        }
        let previous = self.active;
        self.stash_session(cx);
        if self.tabs[previous].background_playing {
            let outgoing = self.player.update(cx, |view, cx| {
                view.swap_player(
                    Self::new_player(),
                    crate::settings::DEFAULT_VOLUME,
                    false,
                    cx,
                )
            });
            self.tabs[previous].player = Some(outgoing);
        } else {
            self.player.update(cx, |view, cx| {
                view.reuse_player(crate::settings::DEFAULT_VOLUME, false, cx);
            });
        }
        let tab = self.make_tab(window, cx, request.clone());
        let index = (previous + 1).min(self.tabs.len());
        self.tabs.insert(index, tab);
        self.active = index;
        self.start_active(request, cx);
        self.evict_warm(cx);
        cx.notify();
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index == self.active || index >= self.tabs.len() {
            return;
        }
        self.remember_info_focus(window, cx);
        let previous = self.active;
        self.stash_session(cx);
        self.activate(index, Some(previous), cx);
        self.restore_info_focus(window, cx);
    }

    fn panel_visible(&self, window: &Window) -> bool {
        self.show_info
            && !self.tab().is_live
            && (window.is_fullscreen() || window.viewport_size().width >= INFO_MIN_WINDOW)
    }

    fn remember_info_focus(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.panel_visible(window) {
            return;
        }
        let info = self.tab().info.clone();
        let focused = info.update(cx, |info, cx| info.take_focus_memory(window, cx));
        self.tab_mut().info_focused = focused;
    }

    fn hide_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_info_focus(window, cx);
        self.show_info = false;
        if self.tab().info_focused {
            self.player
                .update(cx, |player, cx| player.focus_player(window, cx));
        }
    }

    fn restore_info_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        if !self.show_info
            || self.tabs[index].is_live
            || !self.tabs[index].info_focused
            || (!window.is_fullscreen() && window.viewport_size().width < INFO_MIN_WINDOW)
        {
            return;
        }
        let tab_id = self.tabs[index].id;
        let info = self.tabs[index].info.clone();
        let weak = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                if this.tab().id == tab_id && this.show_info && !this.tab().is_live {
                    info.update(cx, |info, cx| info.focus_current(window, cx));
                }
            });
        });
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.active {
            let mut removed = self.tabs.remove(index);
            if let Some(player) = removed.take_player() {
                cx.background_spawn(async move {
                    drop(player);
                    rigili_core::memory::reclaim();
                })
                .detach();
            }
            if index < self.active {
                self.active -= 1;
            }
            cx.notify();
            return;
        }
        self.stash_session(cx);
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            window.remove_window();
            return;
        }
        self.active = self.active.min(self.tabs.len() - 1);
        self.activate(self.active, None, cx);
        self.restore_info_focus(window, cx);
    }

    fn activate(&mut self, index: usize, previous: Option<usize>, cx: &mut Context<Self>) {
        let background = self.tabs[index].background_playing;
        let (volume, muted) = (self.tabs[index].volume, self.tabs[index].muted);
        let incoming = self.tabs[index].take_player();
        let keep_previous = previous.is_some_and(|prev| self.tabs[prev].background_playing);
        let mut retired = Vec::new();
        match incoming {
            Some(player) => {
                let outgoing = self
                    .player
                    .update(cx, |view, cx| view.swap_player(player, volume, muted, cx));
                if let Some(prev) = previous.filter(|_| keep_previous) {
                    self.tabs[prev].player = Some(outgoing);
                } else {
                    retired.push(outgoing);
                }
            }
            None if keep_previous => {
                let outgoing = self.player.update(cx, |view, cx| {
                    view.swap_player(Self::new_player(), volume, muted, cx)
                });
                if let Some(prev) = previous {
                    self.tabs[prev].player = Some(outgoing);
                }
            }
            None => {
                self.player
                    .update(cx, |view, cx| view.reuse_player(volume, muted, cx));
            }
        }
        if !retired.is_empty() {
            cx.background_spawn(async move {
                drop(retired);
                rigili_core::memory::reclaim();
            })
            .detach();
        }
        self.active = index;
        if background {
            self.resume_background(cx);
        } else {
            self.restore_active(cx);
        }
        self.evict_warm(cx);
        cx.notify();
    }

    fn resume_background(&mut self, cx: &mut Context<Self>) {
        let status = self.player.read(cx).status();
        let reload = status.error.is_some()
            || matches!(status.phase, PlaybackPhase::Idle | PlaybackPhase::Ended);
        self.tab_mut().leave_background(status);
        self.player.update(cx, |player, _| {
            player.set_video_enabled(true);
            player.set_rendering(true);
        });
        if reload {
            self.restore_active(cx);
            return;
        }
        let data = {
            let tab = self.tab();
            match (&tab.request.source, tab.streams.as_ref()) {
                (
                    PlaybackSource::Video {
                        bvid,
                        cid: Some(cid),
                        ..
                    },
                    Some(cached),
                ) => Some((
                    tab.id,
                    tab.generation,
                    tab.title.clone(),
                    cached.streams.clone(),
                    tab.pages.clone(),
                    bvid.clone(),
                    *cid,
                    tab.chapters.clone(),
                    tab.paused,
                )),
                _ => None,
            }
        };
        let Some((tab_id, generation, title, streams, pages, bvid, cid, chapters, paused)) = data
        else {
            self.restore_active(cx);
            return;
        };
        self.tab_mut().error = None;
        rigili_monitor::monitor!("player", "tab {tab_id}: warm resume");
        self.session = Some(tab_id);
        self.player.update(cx, |player, cx| {
            player.adopt_streams(&streams, cx);
            player.set_title(title, cx);
            player.set_pages(pages, cid, cx);
            player.set_chapters(chapters, cx);
            player.clear_danmaku_source(cx);
            player.clear_danmaku(cx);
            player.set_paused(paused, cx);
        });
        self.restore_subtitles(cx);
        self.load_media_for(tab_id, generation, bvid, cid, cx);
    }

    fn spawn_warm_reaper(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, async_cx| {
            loop {
                async_cx
                    .background_executor()
                    .timer(BACKGROUND_REAP_INTERVAL)
                    .await;
                if this
                    .update(async_cx, |this, cx| {
                        if this.evict_warm(cx) {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn evict_warm(&mut self, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let mut retired = Vec::new();
        let mut audio_changed = false;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if index == self.active || tab.loading {
                continue;
            }
            if tab.background_playing {
                let Some(player) = &tab.player else {
                    continue;
                };
                let status = player.status();
                if !background_finished(&status, &mut tab.background_idle_since, now) {
                    continue;
                }
                tab.leave_background(&status);
                audio_changed = true;
            } else if tab.player.is_none() {
                continue;
            }
            rigili_monitor::monitor!("player", "tab {}: retired background player", tab.id);
            retired.extend(tab.take_player());
        }
        if !retired.is_empty() {
            cx.background_spawn(async move {
                drop(retired);
                rigili_core::memory::reclaim();
            })
            .detach();
        }
        audio_changed
    }

    fn new_player() -> Player {
        Player::new()
    }

    fn stash_session(&mut self, cx: &mut Context<Self>) {
        let status = self.player.read(cx).status().clone();
        let session = self.session;
        let active = self.active;
        let background = session == Some(self.tabs[active].id)
            && keeps_background_audio(self.tabs[active].is_live, &status);
        rigili_monitor::monitor!(
            "player",
            "tab {}: stash (background={background}, phase={:?}, paused={}, session={})",
            self.tabs[active].id,
            status.phase,
            status.paused,
            session == Some(self.tabs[active].id)
        );
        if session == Some(self.tabs[active].id) {
            let player = self.player.clone();
            let view = player.read(cx);
            if let Some(cached) = self.tabs[active].streams.as_mut() {
                view.sync_streams(&mut cached.streams);
            }
        }
        let subtitle = self.player.read(cx).subtitle_selection();
        let interrupted = {
            let tab = &mut self.tabs[active];
            tab.background_playing = background;
            if session == Some(tab.id) {
                tab.resume = stash_resume(status.phase, status.time_pos, tab.resume);
                tab.paused = status.paused;
                tab.volume = status.volume;
                tab.muted = status.muted;
                // A stream that is currently flowing was valid a moment ago, so
                // the tab can reuse it when it comes back instead of resolving.
                if !status.paused
                    && matches!(
                        status.phase,
                        PlaybackPhase::Playing | PlaybackPhase::Buffering
                    )
                    && let Some(cached) = tab.streams.as_mut()
                {
                    cached.at = Instant::now();
                }
            }
            tab.danmaku_task = None;
            let interrupted = tab.loading;
            tab.loading = false;
            if session == Some(tab.id) {
                tab.subtitle = subtitle;
            }
            if interrupted {
                tab.loaded = false;
            }
            interrupted
        };
        if interrupted {
            let info = self.tabs[active].info.clone();
            info.update(cx, |info, cx| info.set_busy(false, cx));
        }
        if background {
            self.player.update(cx, |player, cx| {
                player.set_video_enabled(false);
                player.set_rendering(false);
                player.clear_danmaku(cx);
            });
        } else {
            self.player.update(cx, |player, cx| {
                if !status.paused {
                    player.toggle_pause(cx);
                }
                player.set_rendering(false);
                player.clear_danmaku(cx);
            });
        }
        self.player.update(cx, |player, _| player.suspend_cdn());
        self.session = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn navigate(&mut self, request: PlaybackRequest, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        let Some(request) = info.update(cx, |info, cx| info.play_now(request, cx)) else {
            return;
        };
        self.start_active(request, cx);
    }

    fn previous_video(&mut self, cx: &mut Context<Self>) {
        if self.client.is_none() {
            return;
        }
        let info = self.tab().info.clone();
        if let Some(request) = info.update(cx, |info, cx| info.previous_video(cx)) {
            self.start_active(request, cx);
        }
    }

    fn next_video(&mut self, cx: &mut Context<Self>) {
        if self.client.is_none() {
            return;
        }
        let info = self.tab().info.clone();
        if let Some(request) = info.update(cx, |info, cx| info.next_video(cx)) {
            self.start_active(request, cx);
        }
    }

    pub(crate) fn toggle_panel(
        &mut self,
        tab: InfoTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_visible = self.show_info;
        let current = self.tab().info.read(cx).tab();
        if !panel_visibility(self.show_info, current, tab) {
            self.hide_panel(window, cx);
        } else {
            self.show_info = true;
            self.tab()
                .info
                .update(cx, |info, cx| info.show_tab(tab, window, cx));
            if !was_visible {
                self.restore_info_focus(window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_panel_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_info {
            self.hide_panel(window, cx);
        } else {
            self.show_info = true;
            self.restore_info_focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn step_info_tab(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tab().is_live {
            return;
        }
        let current = self.tab().info.read(cx).tab();
        let Some(next) = current.step(delta) else {
            return;
        };
        let was_visible = self.show_info;
        self.show_info = true;
        self.tab()
            .info
            .update(cx, |info, cx| info.show_tab(next, window, cx));
        if !was_visible {
            self.restore_info_focus(window, cx);
        }
        cx.notify();
    }

    fn close_comment_thread(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let visible = self.show_info
            && !self.tab().is_live
            && (window.is_fullscreen() || window.viewport_size().width >= INFO_MIN_WINDOW);
        if !visible {
            return false;
        }
        let info = self.tab().info.clone();
        info.read(cx).tab() == InfoTab::Comments
            && info.update(cx, |info, cx| info.back_in_comments(window, cx))
    }

    fn toggle_panel_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        if info.read(cx).related_focused(window)
            || info.read(cx).comments_focused(window)
            || info.read(cx).playlist_focused(window)
        {
            self.player
                .update(cx, |player, cx| player.focus_player(window, cx));
            return;
        }
        let roomy = window.is_fullscreen() || window.viewport_size().width >= INFO_MIN_WINDOW;
        if !can_focus_panel(self.show_info, self.tab().is_live, roomy) {
            return;
        }
        match info.read(cx).tab() {
            InfoTab::Info => {
                if info.read(cx).has_related() {
                    info.update(cx, |info, cx| info.focus_related(cx));
                }
            }
            InfoTab::Comments => {
                info.update(cx, |info, cx| info.focus_comments(cx));
            }
            InfoTab::Playlist => {
                info.update(cx, |info, cx| info.focus_playlist(cx));
            }
        }
    }

    fn step_comment(&mut self, delta: isize, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.step_comment_selection(delta, cx));
    }

    fn expand_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.open_selected_thread(window, cx));
    }

    fn like_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| {
            info.toggle_selected_comment_like(window, cx)
        });
    }

    fn back_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        if !info.update(cx, |info, cx| info.back_in_comments(window, cx)) {
            self.player
                .update(cx, |player, cx| player.focus_player(window, cx));
        }
    }

    fn step_related(&mut self, delta: isize, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.step_related(delta, cx));
    }

    fn enter_season(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.enter_season(cx));
    }

    fn exit_season(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| {
            info.exit_season(cx);
        });
    }

    fn play_related(&mut self, new_tab: bool, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.play_related(new_tab, cx));
    }

    fn add_related_to_playlist(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| {
            info.add_selected_related_to_playlist(cx);
        });
    }

    pub fn add_to_playlist(
        &mut self,
        request: PlaybackRequest,
        author: String,
        duration: String,
        cx: &mut Context<Self>,
    ) -> PlaylistAdd {
        if self.tab().is_live {
            return PlaylistAdd::Unavailable;
        }
        let info = self.tab().info.clone();
        let added = info.update(cx, |info, cx| {
            info.add_to_playlist(request, author, duration, cx)
        });
        cx.notify();
        if added {
            PlaylistAdd::Added
        } else {
            PlaylistAdd::AlreadyPresent
        }
    }

    fn step_playlist_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.step_playlist_selection(delta, cx));
    }

    fn step_playlist_parent(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.step_playlist_parent(cx));
    }

    fn step_playlist_child(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.step_playlist_child(cx));
    }

    fn play_selected_playlist(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.play_selected_playlist(cx));
    }

    fn remove_selected_playlist(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.remove_selected_playlist(cx));
    }

    fn schedule_advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tab_id = self.tab().id;
        let generation = self.tab().generation;
        let weak = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.advance_after_end(tab_id, generation, cx));
        });
    }

    fn advance_after_end(&mut self, tab_id: u64, generation: u64, cx: &mut Context<Self>) {
        if !self.is_active(tab_id, generation) || self.tab().is_live {
            return;
        }
        let next_page = self.player.read(cx).adjacent_page(1);
        let info = self.tab().info.clone();
        let next_season = info.read(cx).adjacent_season_episode(1);
        match choose_advance(next_page, next_season, || {
            info.update(cx, |info, cx| info.next_video(cx))
        }) {
            Some(Advance::Page(cid)) => self.select_page(cid, cx),
            Some(Advance::SeasonEpisode(request)) => self.switch_season_episode(request, cx),
            Some(Advance::Entry(request)) => self.start_active(request, cx),
            None => {}
        }
    }

    fn open_related_author(&mut self, cx: &mut Context<Self>) {
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.open_related_author(cx));
    }

    fn open_author(&mut self, window: &Window, cx: &mut Context<Self>) {
        let visible = self.show_info
            && !self.tab().is_live
            && (window.is_fullscreen() || window.viewport_size().width >= INFO_MIN_WINDOW)
            && self.tab().info.read(cx).tab() == InfoTab::Info;
        if !visible {
            return;
        }
        let info = self.tab().info.clone();
        info.update(cx, |info, cx| info.open_author(cx));
    }

    fn exit_related(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let info = self.tab().info.clone();
        if !info.read(cx).related_focused(window) {
            return false;
        }
        if info.update(cx, |info, cx| info.exit_season(cx)) {
            return true;
        }
        self.player
            .update(cx, |player, cx| player.focus_player(window, cx));
        true
    }

    fn start_active(&mut self, request: PlaybackRequest, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let source = request.source.clone();
        let is_live = matches!(source, PlaybackSource::Live { .. });
        let (tab_id, generation, title, info) = {
            let tab = self.tab_mut();
            tab.generation = tab.generation.wrapping_add(1);
            tab.danmaku_task = None;
            tab.loaded = false;
            tab.loading = true;
            tab.error = None;
            tab.resume = None;
            tab.paused = false;
            tab.pages.clear();
            tab.episodes.clear();
            tab.chapters.clear();
            tab.subtitles.clear();
            tab.subtitle_files.clear();
            tab.subtitle = None;
            tab.subtitle_loading = None;
            tab.subtitle_task = None;
            tab.streams = None;
            tab.is_live = is_live;
            tab.request = request;
            if !tab.request.title.is_empty() {
                tab.title = tab.request.title.clone().into();
            }
            (tab.id, tab.generation, tab.title.clone(), tab.info.clone())
        };
        let resolve_title = title.to_string();
        self.session = None;
        self.player.update(cx, |player, cx| {
            player.clear_danmaku_source(cx);
            player.clear_pages(cx);
            player.clear_danmaku(cx);
            player.set_subtitles(Vec::new(), None, Vec::new(), cx);
            player.set_title(title, cx);
        });
        info.update(cx, |info, cx| {
            info.clear(cx);
            info.set_busy(true, cx);
        });
        cx.notify();

        match source {
            PlaybackSource::Video { bvid, cid, episode } => {
                let settings = crate::settings::current(cx);
                let last_cid = settings.last_cid(&bvid);
                let preferred = settings.preferred_quality;
                let preferred_audio = settings.preferred_audio;
                spawn_api(
                    cx,
                    async move {
                        resolve(
                            client,
                            resolve_title,
                            bvid,
                            cid,
                            episode,
                            last_cid,
                            preferred,
                            preferred_audio,
                        )
                        .await
                    },
                    move |this, result, cx| {
                        if !this.is_active(tab_id, generation) {
                            return;
                        }
                        this.tab_mut().loading = false;
                        match result {
                            Ok(resolved) => this.apply_resolved(tab_id, generation, resolved, cx),
                            Err(error) => this.fail_active(tab_id, generation, error, cx),
                        }
                        cx.notify();
                    },
                );
            }
            PlaybackSource::Live { room_id } => {
                self.load_live(tab_id, generation, room_id, false, cx)
            }
        }
    }

    fn restore_active(&mut self, cx: &mut Context<Self>) {
        if !self.tab().loaded {
            let request = self.tab().request.clone();
            self.start_active(request, cx);
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let (tab_id, generation, request, resume, paused, pages, chapters, title, cached) = {
            let tab = self.tab_mut();
            tab.danmaku_task = None;
            tab.error = None;
            let cached = tab.streams.as_ref().and_then(|cached| {
                let age = cached.at.elapsed();
                (age < STREAMS_TTL).then(|| (cached.streams.clone(), age))
            });
            tab.loading = cached.is_none();
            (
                tab.id,
                tab.generation,
                tab.request.clone(),
                tab.resume,
                tab.paused,
                tab.pages.clone(),
                tab.chapters.clone(),
                tab.title.clone(),
                cached,
            )
        };
        self.session = None;
        let cid = match &request.source {
            PlaybackSource::Video { cid, .. } => *cid,
            PlaybackSource::Live { .. } => None,
        };
        self.player.update(cx, |player, cx| {
            player.clear_danmaku_source(cx);
            player.clear_danmaku(cx);
            player.set_title(title, cx);
            match cid {
                Some(cid) => player.set_pages(pages, cid, cx),
                None => player.clear_pages(cx),
            }
            player.set_chapters(chapters, cx);
        });
        cx.notify();

        if let Some((mut streams, age)) = cached
            && let PlaybackSource::Video {
                bvid,
                cid: Some(cid),
                ..
            } = request.source.clone()
        {
            rigili_monitor::monitor!("stream", "tab {tab_id}: reusing streams cached {age:?} ago");
            let settings = crate::settings::current(cx);
            apply_preferred_quality(&mut streams, settings.preferred_quality);
            streams.select_audio(settings.preferred_audio);
            let target = StreamTarget {
                tab_id,
                generation,
                bvid,
                cid,
                resume,
                paused,
            };
            self.play_streams(target, streams, cx);
            self.restore_subtitles(cx);
            return;
        }

        match request.source.clone() {
            PlaybackSource::Video {
                bvid,
                cid: Some(cid),
                episode,
            } => {
                let settings = crate::settings::current(cx);
                let preferred = settings.preferred_quality;
                let preferred_audio = settings.preferred_audio;
                let request_bvid = bvid.clone();
                spawn_api(
                    cx,
                    async move {
                        resolve_streams(
                            &client,
                            &request_bvid,
                            cid,
                            episode,
                            preferred,
                            preferred_audio,
                        )
                        .await
                    },
                    move |this, result, cx| {
                        if !this.is_active(tab_id, generation) {
                            return;
                        }
                        this.tab_mut().loading = false;
                        match result {
                            Ok(resolved) => {
                                let streams = resolved.streams;
                                this.tab_mut().streams = Some(CachedStreams {
                                    streams: streams.clone(),
                                    at: Instant::now(),
                                });
                                let target = StreamTarget {
                                    tab_id,
                                    generation,
                                    bvid,
                                    cid,
                                    resume,
                                    paused,
                                };
                                this.play_streams(target, streams, cx);
                                this.restore_subtitles(cx);
                            }
                            Err(error) => this.fail_active(tab_id, generation, error, cx),
                        }
                        cx.notify();
                    },
                );
            }
            PlaybackSource::Live { room_id } => {
                self.load_live(tab_id, generation, room_id, paused, cx)
            }
            PlaybackSource::Video { cid: None, .. } => self.start_active(request, cx),
        }
    }

    fn play_streams(&mut self, target: StreamTarget, streams: Streams, cx: &mut Context<Self>) {
        let StreamTarget {
            tab_id,
            generation,
            bvid,
            cid,
            resume,
            paused,
        } = target;
        self.session = Some(tab_id);
        self.player.update(cx, |player, cx| {
            player.load_streams_at(streams, false, resume, paused, cx)
        });
        self.load_media_for(tab_id, generation, bvid, cid, cx);
    }

    fn restore_subtitles(&mut self, cx: &mut Context<Self>) {
        let (subtitles, subtitle, files, tab_id, generation) = {
            let tab = self.tab();
            (
                tab.subtitles.clone(),
                tab.subtitle,
                tab.subtitle_files.clone(),
                tab.id,
                tab.generation,
            )
        };
        let missing =
            subtitle.is_some_and(|index| files.get(index).and_then(Option::as_ref).is_none());
        self.player.update(cx, |player, cx| {
            player.set_subtitles(subtitles, subtitle, files, cx)
        });
        if let Some(index) = subtitle
            && missing
        {
            self.load_subtitle_for(tab_id, generation, index, cx);
        }
    }

    fn request_subtitle(&mut self, index: usize, cx: &mut Context<Self>) {
        let (tab_id, generation) = {
            let tab = self.tab();
            (tab.id, tab.generation)
        };
        self.load_subtitle_for(tab_id, generation, index, cx);
    }

    fn load_media_for(
        &mut self,
        tab_id: u64,
        generation: u64,
        bvid: String,
        cid: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self.tab_info(tab_id) else {
            return;
        };
        crate::settings::update(cx, |settings| settings.remember_cid(&bvid, cid));
        let (aid, duration, owner_mid) = {
            let info = info.read(cx);
            (
                info.aid().unwrap_or_default(),
                info.page_duration(cid).unwrap_or_default(),
                info.owner_mid().unwrap_or_default(),
            )
        };
        self.load_previews_for(tab_id, generation, bvid.clone(), cid, cx);
        self.load_danmaku_for(
            media::DanmakuRequest {
                tab_id,
                generation,
                bvid,
                aid,
                cid,
                duration,
                owner_mid,
            },
            cx,
        );
    }

    fn load_live(
        &mut self,
        tab_id: u64,
        generation: u64,
        room_id: u64,
        paused: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        spawn_api(
            cx,
            async move { client.live_play_url(room_id).await },
            move |this, result, cx| {
                if !this.is_active(tab_id, generation) {
                    return;
                }
                this.tab_mut().loading = false;
                match result {
                    Ok(url) => {
                        this.session = Some(tab_id);
                        {
                            let tab = this.tab_mut();
                            tab.loaded = true;
                            tab.info.update(cx, |info, cx| info.clear(cx));
                        }
                        this.player.update(cx, |player, cx| {
                            player.load_streams_at(Streams::single(url), true, None, paused, cx)
                        });
                        this.load_live_danmaku_for(tab_id, generation, room_id, cx);
                    }
                    Err(error) => this.fail_active(tab_id, generation, error, cx),
                }
                cx.notify();
            },
        );
    }

    fn apply_resolved(
        &mut self,
        tab_id: u64,
        generation: u64,
        resolved: Resolved,
        cx: &mut Context<Self>,
    ) {
        if !self.is_active(tab_id, generation) {
            return;
        }
        let Resolved {
            info: video,
            related,
            followers,
            owner_likes,
            cid,
            streams,
            player_info,
            episode,
            episodes,
            preview,
        } = resolved;
        let mut video = video;
        video.title = display_title(&video.title, preview);
        let bvid = video.bvid.clone();
        let aid = video.aid;
        let duration = video
            .pages
            .iter()
            .find(|page| page.cid == cid)
            .map(|page| page.duration)
            .unwrap_or(video.duration);
        let start = resume_start(cx, &bvid, cid, player_info.last_play_time, duration as f64);
        let chapters = player_info.chapters();
        let subtitles = player_info.subtitle.tracks().cloned().collect::<Vec<_>>();
        let subtitle = crate::settings::current(cx)
            .subtitle
            .enabled
            .then(|| player_info.subtitle.default_track())
            .flatten();
        let pages = video.pages.clone();
        let title: SharedString = video.title.clone().into();
        let owner_mid = video.owner.mid;
        {
            let tab = self.tab_mut();
            tab.loaded = true;
            tab.loading = false;
            tab.title = title.clone();
            tab.request.source = PlaybackSource::Video {
                bvid: bvid.clone(),
                cid: Some(cid),
                episode,
            };
            tab.pages = pages.clone();
            tab.episodes = episodes;
            tab.chapters = chapters.clone();
            tab.subtitles = subtitles;
            tab.subtitle_files.clear();
            tab.subtitle = subtitle;
            tab.subtitle_loading = None;
            tab.subtitle_task = None;
            tab.streams = Some(CachedStreams {
                streams: streams.clone(),
                at: Instant::now(),
            });
            tab.is_live = false;
            let source = tab.request.source.clone();
            let author = video.owner.name.clone();
            let duration = format_duration(duration);
            tab.info.update(cx, |info, cx| {
                info.set(video, cid, cx);
                info.remember_resolved(source, &title, &author, &duration, cx);
                info.set_owner_counts(followers, owner_likes, cx);
                info.set_related(related, cx);
            });
        }
        self.session = Some(tab_id);
        self.player.update(cx, |player, cx| {
            player.set_title(title, cx);
            player.set_pages(pages, cid, cx);
            player.set_chapters(chapters, cx);
            player.load_streams(streams, false, start, cx);
        });
        self.restore_subtitles(cx);
        self.load_previews_for(tab_id, generation, bvid.clone(), cid, cx);
        self.load_danmaku_for(
            media::DanmakuRequest {
                tab_id,
                generation,
                bvid,
                aid,
                cid,
                duration,
                owner_mid,
            },
            cx,
        );
        self.load_follow_status_for(tab_id, generation, owner_mid, cx);
        self.load_interactions_for(tab_id, generation, aid, cx);
        self.load_watch_later_for(tab_id, generation, aid, cx);
    }

    fn fail_active(
        &mut self,
        tab_id: u64,
        generation: u64,
        error: ApiTaskError,
        cx: &mut Context<Self>,
    ) {
        if !self.is_active(tab_id, generation) {
            return;
        }
        let message = api_task_error_message(error, cx);
        let info = {
            let tab = self.tab_mut();
            tab.loading = false;
            tab.error = Some(message);
            tab.info.clone()
        };
        info.update(cx, |info, cx| info.set_busy(false, cx));
    }

    fn step_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(cid) = self.player.read(cx).adjacent_page(delta) {
            self.select_page(cid, cx);
            return;
        }
        let info = self.tab().info.clone();
        if let Some(request) = info.read(cx).adjacent_season_episode(delta) {
            self.switch_season_episode(request, cx);
        }
    }

    fn select_page(&mut self, cid: u64, cx: &mut Context<Self>) {
        if self.tab().loading {
            return;
        }
        let playing = match &self.tab().request.source {
            PlaybackSource::Video { cid, .. } => *cid,
            PlaybackSource::Live { .. } => None,
        };
        if self.tab().episodes.iter().any(|episode| episode.cid == cid) {
            if playing != Some(cid) {
                self.switch_episode(cid, cx);
            }
            return;
        }
        if self.tab().request.source.episode().is_some() {
            return;
        }

        let Some(client) = self.client.clone() else {
            return;
        };
        let (bvid, current_cid, episode) = {
            let tab = self.tab();
            if tab.is_live || tab.loading {
                return;
            }
            let PlaybackSource::Video { bvid, cid, episode } = tab.request.source.clone() else {
                return;
            };
            (bvid, cid, episode)
        };
        if current_cid == Some(cid) {
            return;
        }

        let (tab_id, generation, info, duration) = {
            let tab = self.tab_mut();
            tab.request.source = PlaybackSource::Video {
                bvid: bvid.clone(),
                cid: Some(cid),
                episode,
            };
            tab.generation = tab.generation.wrapping_add(1);
            tab.danmaku_task = None;
            tab.loading = true;
            tab.error = None;
            tab.paused = false;
            tab.resume = None;
            tab.subtitles.clear();
            tab.subtitle_files.clear();
            tab.subtitle = None;
            tab.subtitle_loading = None;
            tab.subtitle_task = None;
            tab.streams = None;
            let duration = tab.info.read(cx).page_duration(cid).unwrap_or_default();
            (tab.id, tab.generation, tab.info.clone(), duration)
        };
        self.session = None;
        self.player.update(cx, |player, cx| {
            player.clear_danmaku_source(cx);
            player.clear_danmaku(cx);
            player.set_subtitles(Vec::new(), None, Vec::new(), cx);
        });
        info.update(cx, |info, cx| info.set_busy(true, cx));
        cx.notify();

        let media_bvid = bvid.clone();
        let settings = crate::settings::current(cx);
        let preferred = settings.preferred_quality;
        let preferred_audio = settings.preferred_audio;
        spawn_api(
            cx,
            async move {
                let (streams, player_info) = tokio::join!(
                    resolve_streams(&client, &bvid, cid, episode, preferred, preferred_audio),
                    client.player_info(&bvid, cid, episode)
                );
                streams.map(|resolved| (resolved.streams, player_info.unwrap_or_default()))
            },
            move |this, result, cx| {
                if !this.is_active(tab_id, generation) {
                    return;
                }
                this.tab_mut().loading = false;
                match result {
                    Ok((streams, player_info)) => {
                        let start = resume_start(
                            cx,
                            &media_bvid,
                            cid,
                            player_info.last_play_time,
                            duration as f64,
                        );
                        let chapters = player_info.chapters();
                        let subtitles = player_info.subtitle.tracks().cloned().collect::<Vec<_>>();
                        let subtitle = crate::settings::current(cx)
                            .subtitle
                            .enabled
                            .then(|| player_info.subtitle.default_track())
                            .flatten();
                        {
                            let tab = this.tab_mut();
                            tab.chapters = chapters.clone();
                            tab.subtitles = subtitles;
                            tab.subtitle = subtitle;
                            tab.info.update(cx, |info, _| info.remember_cid(cid));
                            tab.streams = Some(CachedStreams {
                                streams: streams.clone(),
                                at: Instant::now(),
                            });
                        }
                        info.update(cx, |info, cx| info.select(cid, cx));
                        this.session = Some(tab_id);
                        this.player.update(cx, |player, cx| {
                            player.set_selected_page(cid, cx);
                            player.set_chapters(chapters, cx);
                            player.load_streams(streams, false, start, cx);
                        });
                        this.restore_subtitles(cx);
                        this.load_media_for(tab_id, generation, media_bvid, cid, cx);
                    }
                    Err(error) => {
                        info.update(cx, |info, cx| info.set_busy(false, cx));
                        this.fail_active(tab_id, generation, error, cx);
                    }
                }
                cx.notify();
            },
        );
    }

    fn switch_episode(&mut self, cid: u64, cx: &mut Context<Self>) {
        let Some((episode, season_id)) = self
            .tab()
            .episodes
            .iter()
            .find(|episode| episode.cid == cid)
            .cloned()
            .zip(
                self.tab()
                    .request
                    .source
                    .episode()
                    .map(|episode| episode.season_id),
            )
        else {
            return;
        };
        if episode.bvid.is_empty() || episode.ep_id == 0 {
            return;
        }

        let request = PlaybackRequest::episode(
            String::new(),
            episode.bvid,
            Some(episode.cid),
            EpisodeId {
                ep_id: episode.ep_id,
                season_id,
            },
        );
        let source = request.source.clone();
        self.tab()
            .info
            .update(cx, |info, _| info.remember_source(source));
        self.start_active(request, cx);
    }

    fn switch_season_episode(&mut self, request: PlaybackRequest, cx: &mut Context<Self>) {
        if self.tab().loading {
            return;
        }
        if let (
            PlaybackSource::Video { bvid: current, .. },
            PlaybackSource::Video {
                bvid,
                cid: Some(cid),
                ..
            },
        ) = (&self.tab().request.source, &request.source)
            && bvid == current
        {
            self.select_page(*cid, cx);
            return;
        }
        let source = request.source.clone();
        self.tab()
            .info
            .update(cx, |info, _| info.remember_source(source));
        self.start_active(request, cx);
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        let request = self.tab().request.clone();
        self.start_active(request, cx);
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let (loading, is_live, episode) = {
            let tab = self.tab();
            (tab.loading, tab.is_live, tab.request.source.episode())
        };
        if loading {
            return;
        }
        if is_live {
            let request = self.tab().request.clone();
            self.start_active(request, cx);
            return;
        }
        if episode.is_some() {
            self.reload_stream(cx);
            return;
        }
        self.tab()
            .info
            .update(cx, |info, cx| info.reload_current(cx));
        self.reload_stream(cx);
    }

    fn reload_stream(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let (tab_id, generation, bvid, cid, episode) = {
            let tab = self.tab_mut();
            let PlaybackSource::Video {
                bvid,
                cid: Some(cid),
                episode,
            } = tab.request.source.clone()
            else {
                return;
            };
            tab.danmaku_task = None;
            tab.loading = true;
            tab.error = None;
            tab.streams = None;
            (tab.id, tab.generation, bvid, cid, episode)
        };
        let preferred = match self.player.read(cx).selected_quality() {
            0 => None,
            quality => Some(quality),
        };
        let preferred_audio = crate::settings::current(cx).preferred_audio;
        let request_bvid = bvid.clone();
        self.session = Some(tab_id);
        self.player
            .update(cx, |player, cx| player.clear_danmaku_source(cx));
        cx.notify();

        spawn_api(
            cx,
            async move {
                resolve_streams(
                    &client,
                    &request_bvid,
                    cid,
                    episode,
                    preferred,
                    preferred_audio,
                )
                .await
            },
            move |this, result, cx| {
                if !this.is_active(tab_id, generation) {
                    return;
                }
                this.tab_mut().loading = false;
                match result {
                    Ok(resolved) => {
                        let streams = resolved.streams;
                        this.tab_mut().streams = Some(CachedStreams {
                            streams: streams.clone(),
                            at: Instant::now(),
                        });
                        this.session = Some(tab_id);
                        this.player
                            .update(cx, |player, cx| player.reload_streams(streams, cx));
                        this.load_media_for(tab_id, generation, bvid, cid, cx);
                    }
                    Err(error) => this.fail_active(tab_id, generation, error, cx),
                }
                cx.notify();
            },
        );
    }
}

fn panel_visibility(visible: bool, current: InfoTab, target: InfoTab) -> bool {
    !(visible && current == target)
}

fn can_focus_panel(show_info: bool, is_live: bool, roomy: bool) -> bool {
    show_info && !is_live && roomy
}

enum Advance<T> {
    Page(u64),
    SeasonEpisode(T),
    Entry(T),
}

fn choose_advance<T>(
    next_page: Option<u64>,
    next_season: Option<T>,
    next_entry: impl FnOnce() -> Option<T>,
) -> Option<Advance<T>> {
    if let Some(cid) = next_page {
        return Some(Advance::Page(cid));
    }
    if let Some(episode) = next_season {
        return Some(Advance::SeasonEpisode(episode));
    }
    next_entry().map(Advance::Entry)
}

fn same_source(a: &PlaybackSource, b: &PlaybackSource) -> bool {
    match (a, b) {
        (PlaybackSource::Video { bvid: a, .. }, PlaybackSource::Video { bvid: b, .. }) => a == b,
        (PlaybackSource::Live { room_id: a }, PlaybackSource::Live { room_id: b }) => a == b,
        _ => false,
    }
}

fn display_title(title: &str, preview: bool) -> String {
    if preview {
        format!("{title}（试看）")
    } else {
        title.to_owned()
    }
}

fn stash_resume(phase: PlaybackPhase, time_pos: f64, resume: Option<f64>) -> Option<f64> {
    match phase {
        PlaybackPhase::Ended => Some(0.),
        PlaybackPhase::Playing | PlaybackPhase::Buffering => Some(time_pos.max(0.)),
        _ => resume,
    }
}

fn apply_preferred_quality(streams: &mut Streams, preferred: Option<u32>) {
    let Some((url, id)) = preferred
        .and_then(|preferred| {
            streams
                .qualities
                .iter()
                .find(|quality| quality.id == preferred)
        })
        .map(|quality| (quality.url.clone(), quality.id))
    else {
        return;
    };
    streams.video = url;
    streams.video_id = id;
}

pub fn open(
    request: PlaybackRequest,
    cx: &mut App,
) -> Result<(AnyWindowHandle, Entity<PlayerWindow>)> {
    let title = request.title.clone();
    let mut options = TitleBar::window_options();
    options.app_id = Some("rigili".into());
    options.titlebar = Some(TitlebarOptions {
        title: Some(title.into()),
        ..TitleBar::title_bar_options()
    });
    options.window_bounds = Some(WindowBounds::Windowed(Bounds::new(
        point(px(96.), px(96.)),
        size(px(1280.), px(800.)),
    )));
    options.window_min_size = Some(size(px(640.), px(360.)));

    gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| PlayerWindow::new(window, cx, request.clone()))
    })
}

fn background_finished(
    status: &PlayerStatus,
    idle_since: &mut Option<Instant>,
    now: Instant,
) -> bool {
    // Idle can be transient during a stream change. Tab switches also run the reaper.
    if status.phase == PlaybackPhase::Idle {
        return now.duration_since(*idle_since.get_or_insert(now)) >= BACKGROUND_REAP_INTERVAL;
    }
    *idle_since = None;
    status.phase == PlaybackPhase::Ended
}

fn keeps_background_audio(is_live: bool, status: &PlayerStatus) -> bool {
    !is_live
        && !status.paused
        && matches!(
            status.phase,
            PlaybackPhase::Playing | PlaybackPhase::Buffering
        )
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use rigili_player::{PlaybackPhase, PlayerStatus};

    use super::{
        Advance, InfoTab, PlaybackSource, BACKGROUND_REAP_INTERVAL, apply_preferred_quality,
        background_finished, can_focus_panel, choose_advance, display_title,
        keeps_background_audio, panel_visibility, same_source, stash_resume,
    };
    use crate::request::{Streams, VideoQuality};

    #[test]
    fn a_finished_page_advances_before_the_playlist() {
        let mut asked_playlist = false;
        let target = choose_advance(Some(2), Some("season"), || {
            asked_playlist = true;
            Some("next")
        });
        assert!(matches!(target, Some(Advance::Page(2))));
        assert!(
            !asked_playlist,
            "the playlist must not advance while a page remains"
        );

        let mut asked_playlist = false;
        let target = choose_advance(None, Some("season"), || {
            asked_playlist = true;
            Some("next")
        });
        assert!(matches!(target, Some(Advance::SeasonEpisode("season"))));
        assert!(
            !asked_playlist,
            "the playlist must not advance while a collection episode remains"
        );

        assert!(matches!(
            choose_advance(None, None, || Some("next")),
            Some(Advance::Entry("next"))
        ));
        assert!(choose_advance::<&str>(None, None, || None).is_none());
    }

    #[test]
    fn panel_navigation_requires_the_open_panel() {
        assert!(can_focus_panel(true, false, true));
        assert!(!can_focus_panel(false, false, true));
        assert!(!can_focus_panel(true, true, true));
        assert!(!can_focus_panel(true, false, false));
    }

    #[test]
    fn identifies_tabs_by_video_or_room() {
        let video = PlaybackSource::Video {
            bvid: "BV1".into(),
            cid: Some(1),
            episode: None,
        };
        let same_video = PlaybackSource::Video {
            bvid: "BV1".into(),
            cid: Some(2),
            episode: None,
        };
        let other_video = PlaybackSource::Video {
            bvid: "BV2".into(),
            cid: Some(1),
            episode: None,
        };
        let live = PlaybackSource::Live { room_id: 7 };
        assert!(same_source(&video, &same_video));
        assert!(!same_source(&video, &other_video));
        assert!(!same_source(&video, &live));
        assert!(same_source(&live, &PlaybackSource::Live { room_id: 7 }));
    }

    #[test]
    fn marks_a_preview_in_the_title() {
        assert_eq!(display_title("某剧集", false), "某剧集");
        assert_eq!(display_title("某剧集", true), "某剧集（试看）");
    }

    #[test]
    fn stashes_the_playback_position_only_while_playing() {
        assert_eq!(stash_resume(PlaybackPhase::Playing, 12.5, None), Some(12.5));
        assert_eq!(stash_resume(PlaybackPhase::Ended, 99., Some(3.)), Some(0.));
        assert_eq!(stash_resume(PlaybackPhase::Loading, 0., Some(3.)), Some(3.));
        assert_eq!(stash_resume(PlaybackPhase::Idle, 0., None), None);
    }

    #[test]
    fn applies_the_preferred_quality_to_cached_streams() {
        let quality = |id: u32, url: &str| VideoQuality {
            id,
            label: format!("{id}P"),
            short_label: format!("{id}P"),
            url: url.into(),
            candidates: Vec::new(),
            bandwidth: 0,
        };
        let mut streams = Streams {
            video: "high".into(),
            video_id: 80,
            audio_tracks: Vec::new(),
            audio_kind: None,
            qualities: vec![quality(80, "high"), quality(64, "low")],
        };

        apply_preferred_quality(&mut streams, Some(64));
        assert_eq!(streams.video_id, 64);
        assert_eq!(streams.video, "low");

        apply_preferred_quality(&mut streams, Some(32));
        assert_eq!(streams.video_id, 64);
        assert_eq!(streams.video, "low");

        apply_preferred_quality(&mut streams, None);
        assert_eq!(streams.video_id, 64);
    }

    #[test]
    fn toggles_only_the_active_panel_tab() {
        assert!(panel_visibility(false, InfoTab::Info, InfoTab::Info));
        assert!(!panel_visibility(true, InfoTab::Info, InfoTab::Info));
        assert!(panel_visibility(true, InfoTab::Comments, InfoTab::Info));
        assert!(!panel_visibility(
            true,
            InfoTab::Comments,
            InfoTab::Comments
        ));
    }

    #[test]
    fn background_audio_at_eof_is_reaped_and_restarts_at_zero() {
        let status = PlayerStatus {
            phase: PlaybackPhase::Ended,
            time_pos: 120.,
            paused: true,
            ..PlayerStatus::default()
        };
        assert!(background_finished(&status, &mut None, Instant::now()));
        assert_eq!(
            stash_resume(status.phase, status.time_pos, Some(42.)),
            Some(0.)
        );
    }

    #[test]
    fn background_audio_must_stay_idle_for_a_full_reaper_interval() {
        let now = Instant::now();
        let halfway = now + BACKGROUND_REAP_INTERVAL / 2;
        let next = now + BACKGROUND_REAP_INTERVAL;
        let idle = PlayerStatus::default();
        let mut since = None;
        assert!(!background_finished(&idle, &mut since, now));
        assert!(!background_finished(&idle, &mut since, halfway));
        assert!(background_finished(&idle, &mut since, next));
        assert_eq!(
            stash_resume(idle.phase, idle.time_pos, Some(42.)),
            Some(42.)
        );
    }

    #[test]
    fn background_audio_survives_stream_changes_and_nonfatal_errors() {
        let now = Instant::now();
        let next = now + BACKGROUND_REAP_INTERVAL;
        for (phase, paused) in [
            (PlaybackPhase::Playing, false),
            (PlaybackPhase::Playing, true),
            (PlaybackPhase::Buffering, false),
            (PlaybackPhase::Loading, false),
        ] {
            let status = PlayerStatus {
                phase,
                paused,
                error: Some("command failed".into()),
                ..PlayerStatus::default()
            };
            let mut since = Some(now);
            assert!(!background_finished(&status, &mut since, next));
            assert_eq!(since, None);
        }
    }

    #[test]
    fn background_audio_only_follows_a_playing_vod() {
        let status = |phase, paused| PlayerStatus {
            phase,
            paused,
            ..PlayerStatus::default()
        };

        assert!(keeps_background_audio(
            false,
            &status(PlaybackPhase::Playing, false)
        ));
        assert!(keeps_background_audio(
            false,
            &status(PlaybackPhase::Buffering, false)
        ));
        assert!(!keeps_background_audio(
            true,
            &status(PlaybackPhase::Playing, false)
        ));
        assert!(!keeps_background_audio(
            false,
            &status(PlaybackPhase::Playing, true)
        ));
        assert!(!keeps_background_audio(
            false,
            &status(PlaybackPhase::Loading, false)
        ));
        assert!(!keeps_background_audio(
            false,
            &status(PlaybackPhase::Ended, false)
        ));
    }
}

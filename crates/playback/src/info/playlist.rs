use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::RecommendVideo;
use rigili_core::format_duration;
use rigili_core::scroll::reveal_list_item;
use rigili_core::video::video_title;

use super::nav::{FocusNav, clamp_selection, stepped_selection};
use super::{InfoEvent, InfoPanel, InfoTab, LIST_PADDING};
use crate::request::{PlaybackRequest, PlaybackSource};
use crate::shortcuts::PLAYLIST;

const PLAYLIST_OVERDRAW: Pixels = px(240.);
const PAST_LIMIT: usize = 50;

#[derive(Clone)]
pub(super) struct PlaylistEntry {
    pub(super) request: PlaybackRequest,
    pub(super) author: SharedString,
    pub(super) duration: SharedString,
}

impl PlaylistEntry {
    pub(super) fn new(
        request: PlaybackRequest,
        author: impl Into<SharedString>,
        duration: impl Into<SharedString>,
    ) -> Self {
        Self {
            request,
            author: author.into(),
            duration: duration.into(),
        }
    }

    pub(super) fn from_recommend(video: &RecommendVideo) -> Self {
        Self::new(
            PlaybackRequest::video(video.title.clone(), video.bvid.clone(), Some(video.cid)),
            video.owner.name.clone(),
            format_duration(video.duration),
        )
    }
}

#[derive(Default)]
pub(super) struct Playlist {
    entries: Vec<PlaylistEntry>,
    cursor: usize,
}

impl Playlist {
    pub(super) fn new(entry: PlaylistEntry) -> Self {
        Self {
            entries: vec![entry],
            cursor: 0,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn current_index(&self) -> usize {
        self.cursor
    }

    pub(super) fn current(&self) -> Option<&PlaylistEntry> {
        self.entries.get(self.cursor)
    }

    pub(super) fn entry(&self, index: usize) -> Option<&PlaylistEntry> {
        self.entries.get(index)
    }

    pub(super) fn can_previous(&self) -> bool {
        self.cursor > 0
    }

    pub(super) fn can_next(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }

    pub(super) fn previous(&mut self) -> Option<PlaybackRequest> {
        if !self.can_previous() {
            return None;
        }
        self.cursor -= 1;
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn next(&mut self) -> Option<PlaybackRequest> {
        if !self.can_next() {
            return None;
        }
        self.cursor += 1;
        self.trim_past();
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn future_len(&self) -> usize {
        self.entries.len().saturating_sub(self.cursor + 1)
    }

    pub(super) fn upcoming_position(&self, source: &PlaybackSource) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .skip(self.cursor + 1)
            .position(|(_, entry)| same_video(&entry.request.source, source))
            .map(|position| position + 1)
    }

    fn contains_upcoming(&self, source: &PlaybackSource) -> bool {
        self.entries
            .iter()
            .skip(self.cursor)
            .any(|entry| same_video(&entry.request.source, source))
    }

    pub(super) fn play_now(&mut self, entry: PlaylistEntry) -> Option<PlaybackRequest> {
        if self.entries.is_empty() {
            self.entries.push(entry);
            return self.current().map(|entry| entry.request.clone());
        }
        if same_video(&self.entries[self.cursor].request.source, &entry.request.source) {
            let current = &mut self.entries[self.cursor];
            let changed = merge_source(&mut current.request.source, &entry.request.source);
            if current.request.title.is_empty() && !entry.request.title.is_empty() {
                current.request.title = entry.request.title;
                return Some(current.request.clone());
            }
            return changed.then(|| current.request.clone());
        }
        if let Some(index) = self
            .entries
            .iter()
            .enumerate()
            .skip(self.cursor + 1)
            .find(|(_, queued)| same_video(&queued.request.source, &entry.request.source))
            .map(|(index, _)| index)
        {
            self.cursor = index;
            let current = &mut self.entries[index];
            merge_source(&mut current.request.source, &entry.request.source);
            if current.request.title.is_empty() && !entry.request.title.is_empty() {
                current.request.title = entry.request.title;
            }
            self.trim_past();
            return self.current().map(|entry| entry.request.clone());
        }
        self.cursor += 1;
        self.entries.insert(self.cursor, entry);
        self.trim_past();
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn append(&mut self, entry: PlaylistEntry) -> bool {
        if self.entries.is_empty() {
            self.entries.push(entry);
            return true;
        }
        if self.contains_upcoming(&entry.request.source) {
            return false;
        }
        self.entries.push(entry);
        true
    }

    pub(super) fn jump_to(&mut self, index: usize) -> Option<PlaybackRequest> {
        if index >= self.entries.len() || index == self.cursor {
            return None;
        }
        self.cursor = index;
        self.trim_past();
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn remove_future(&mut self, index: usize) -> Option<PlaylistEntry> {
        if index <= self.cursor || index >= self.entries.len() {
            return None;
        }
        Some(self.entries.remove(index))
    }

    pub(super) fn clear_future(&mut self) {
        self.entries.truncate(self.cursor + 1);
    }

    pub(super) fn remember_source(&mut self, source: PlaybackSource) {
        if let Some(current) = self.entries.get_mut(self.cursor) {
            current.request.source = source;
        }
    }

    pub(super) fn remember_cid(&mut self, cid: u64) {
        if let Some(PlaybackSource::Video {
            cid: current_cid, ..
        }) = self
            .entries
            .get_mut(self.cursor)
            .map(|entry| &mut entry.request.source)
        {
            *current_cid = Some(cid);
        }
    }

    pub(super) fn remember_resolved(
        &mut self,
        source: PlaybackSource,
        title: &str,
        author: &str,
        duration: &str,
    ) {
        let Some(current) = self.entries.get_mut(self.cursor) else {
            return;
        };
        current.request.source = source;
        if !title.is_empty() {
            current.request.title = title.to_owned();
        }
        if !author.is_empty() {
            current.author = author.into();
        }
        if !duration.is_empty() {
            current.duration = duration.into();
        }
    }

    fn trim_past(&mut self) {
        let excess = self.cursor.saturating_sub(PAST_LIMIT);
        if excess == 0 {
            return;
        }
        self.entries.drain(..excess);
        self.cursor -= excess;
    }
}

fn same_video(left: &PlaybackSource, right: &PlaybackSource) -> bool {
    match (left, right) {
        (
            PlaybackSource::Video { bvid: left, .. },
            PlaybackSource::Video { bvid: right, .. },
        ) => left == right,
        (
            PlaybackSource::Live { room_id: left },
            PlaybackSource::Live { room_id: right },
        ) => left == right,
        _ => false,
    }
}

fn merge_source(current: &mut PlaybackSource, incoming: &PlaybackSource) -> bool {
    match (current, incoming) {
        (
            PlaybackSource::Video {
                bvid: current_bvid,
                cid: current_cid,
                episode: current_episode,
            },
            PlaybackSource::Video {
                bvid,
                cid,
                episode,
            },
        ) if current_bvid == bvid => {
            let mut changed = false;
            if let Some(cid) = cid
                && current_cid.as_ref() != Some(cid)
            {
                *current_cid = Some(*cid);
                changed = true;
            }
            if let Some(episode) = episode
                && current_episode.as_ref() != Some(episode)
            {
                *current_episode = Some(*episode);
                changed = true;
            }
            changed
        }
        _ => false,
    }
}

pub(super) struct PlaylistView {
    playlist: Playlist,
    selection: Option<usize>,
    focus: FocusNav,
    list: ListState,
}

impl PlaylistView {
    pub(super) fn new(cx: &mut Context<InfoPanel>) -> Self {
        Self {
            playlist: Playlist::default(),
            selection: None,
            focus: FocusNav::new(cx),
            list: ListState::new(1, ListAlignment::Top, PLAYLIST_OVERDRAW),
        }
    }

    pub(super) fn sync(&mut self) {
        self.list.reset(self.playlist.len().max(1));
        self.selection = clamp_selection(self.selection, self.playlist.len());
    }

    fn focused(&self, window: &Window) -> bool {
        self.focus.focused(window)
    }
}

impl InfoPanel {
    pub(crate) fn future_len(&self) -> usize {
        self.playlist_view.playlist.future_len()
    }


    pub(crate) fn playlist_focused(&self, window: &Window) -> bool {
        self.tab == InfoTab::Playlist && self.playlist_view.focused(window)
    }

    pub(super) fn observe_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playlist_view.focus.observe(window, cx);
        self.playlist_view.focus.apply_pending(window, cx);
    }

    pub(super) fn take_playlist_view(&mut self, cx: &mut Context<Self>) -> PlaylistView {
        std::mem::replace(&mut self.playlist_view, PlaylistView::new(cx))
    }

    pub(super) fn restore_playlist_view(&mut self, view: PlaylistView) {
        self.playlist_view = view;
        self.playlist_view.sync();
    }

    pub(crate) fn start_playlist(&mut self, request: PlaybackRequest, cx: &mut Context<Self>) {
        self.playlist_view.playlist = Playlist::new(PlaylistEntry::new(request, "", ""));
        self.playlist_view.selection = Some(0);
        self.playlist_view.sync();
        cx.notify();
    }

    pub(crate) fn play_now(
        &mut self,
        request: PlaybackRequest,
        cx: &mut Context<Self>,
    ) -> Option<PlaybackRequest> {
        let request = self
            .playlist_view
            .playlist
            .play_now(PlaylistEntry::new(request, "", ""))?;
        self.cursor_moved(cx);
        Some(request)
    }

    pub(crate) fn previous_video(&mut self, cx: &mut Context<Self>) -> Option<PlaybackRequest> {
        let request = self.playlist_view.playlist.previous()?;
        self.cursor_moved(cx);
        Some(request)
    }

    pub(crate) fn next_video(&mut self, cx: &mut Context<Self>) -> Option<PlaybackRequest> {
        let request = self.playlist_view.playlist.next()?;
        self.cursor_moved(cx);
        Some(request)
    }

    fn cursor_moved(&mut self, cx: &mut Context<Self>) {
        self.playlist_view.sync();
        if self.tab == InfoTab::Playlist {
            let current = self.playlist_view.playlist.current_index();
            self.playlist_view.selection = Some(current);
            reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
        }
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    pub(crate) fn playlist_position(&self, source: &PlaybackSource) -> Option<usize> {
        self.playlist_view.playlist.upcoming_position(source)
    }

    pub(crate) fn add_selected_related_to_playlist(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(video) = self
            .related_selection
            .and_then(|index| self.related.get(index))
        else {
            return false;
        };
        self.append_entry(PlaylistEntry::from_recommend(video), cx)
    }

    pub(crate) fn add_to_playlist(
        &mut self,
        request: PlaybackRequest,
        author: String,
        duration: String,
        cx: &mut Context<Self>,
    ) -> bool {
        self.append_entry(PlaylistEntry::new(request, author, duration), cx)
    }

    fn append_entry(&mut self, entry: PlaylistEntry, cx: &mut Context<Self>) -> bool {
        if !self.playlist_view.playlist.append(entry) {
            return false;
        }
        self.playlist_view.sync();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
        true
    }

    pub(crate) fn remember_source(&mut self, source: PlaybackSource) {
        self.playlist_view.playlist.remember_source(source);
    }

    pub(crate) fn remember_cid(&mut self, cid: u64) {
        self.playlist_view.playlist.remember_cid(cid);
    }

    pub(crate) fn remember_resolved(
        &mut self,
        source: PlaybackSource,
        title: &str,
        author: &str,
        duration: &str,
        cx: &mut Context<Self>,
    ) {
        self.playlist_view
            .playlist
            .remember_resolved(source, title, author, duration);
        cx.notify();
    }

    pub(crate) fn focus_playlist(&mut self, cx: &mut Context<Self>) {
        if self.tab != InfoTab::Playlist || self.playlist_view.playlist.is_empty() {
            return;
        }
        let current = self.playlist_view.playlist.current_index();
        self.playlist_view.selection = Some(current);
        reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
        self.playlist_view.focus.request_focus();
        cx.notify();
    }

    pub(super) fn show_playlist(&mut self) {
        let current = self.playlist_view.playlist.current_index();
        self.playlist_view.selection = Some(current);
        reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
    }

    pub(crate) fn step_playlist_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = stepped_selection(
            self.playlist_view.selection,
            delta,
            self.playlist_view.playlist.len(),
        );
        if next == self.playlist_view.selection {
            return;
        }
        self.playlist_view.selection = next;
        if let Some(index) = next {
            reveal_list_item(&self.playlist_view.list, index, LIST_PADDING);
        }
        cx.notify();
    }

    pub(crate) fn play_selected_playlist(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.playlist_view.selection
            && let Some(request) = self.playlist_view.playlist.jump_to(index)
        {
            self.cursor_moved(cx);
            cx.emit(InfoEvent::PlayPlaylistEntry(request));
        }
    }

    pub(crate) fn remove_selected_playlist(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.playlist_view.selection else {
            return;
        };
        if self.playlist_view.playlist.remove_future(index).is_none() {
            return;
        }
        self.playlist_view.sync();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    fn clear_future(&mut self, cx: &mut Context<Self>) {
        self.playlist_view.playlist.clear_future();
        self.playlist_view.sync();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    pub(super) fn render_playlist_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        if self.playlist_view.playlist.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::ListVideo).size(px(28.)).text_color(muted))
                .child(div().text_sm().text_color(muted).child("播放列表为空"))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("在视频卡上按 N 加入"),
                )
                .into_any_element();
        }

        let future = self.future_len();
        let active = self.playlist_view.focus.focused(window);
        let toolbar = (future > 0).then(|| {
            h_flex()
                .flex_shrink_0()
                .justify_end()
                .px_4()
                .py_2()
                .child(
                    Button::new("playlist-clear")
                        .ghost()
                        .small()
                        .label("清空后续")
                        .on_click(cx.listener(|this, _, _, cx| this.clear_future(cx))),
                )
        });
        v_flex()
            .flex_1()
            .min_h_0()
            .children(toolbar)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .track_focus(self.playlist_view.focus.handle())
                    .when(active, |this| this.key_context(PLAYLIST))
                    .child(
                        list(
                            self.playlist_view.list.clone(),
                            cx.processor(Self::render_playlist_row),
                        )
                        .p_4()
                        .pb_6()
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.playlist_view.list)),
            )
            .into_any_element()
    }

    fn render_playlist_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let accent = theme.accent;
        let muted = theme.muted_foreground;
        let primary = theme.primary;
        let radius = theme.radius;
        let Some(entry) = self.playlist_view.playlist.entry(index) else {
            return div().into_any_element();
        };
        let cursor = self.playlist_view.playlist.current_index();
        let current = index == cursor;
        let future = index > cursor;
        let selected = self.playlist_view.selection == Some(index);
        let active = self.playlist_view.focus.focused(window);
        let title = entry.request.title.clone();
        let author = entry.author.clone();
        let duration = entry.duration.clone();
        let meta = match (author.is_empty(), duration.is_empty()) {
            (false, false) => format!("{author} · {duration}"),
            (false, true) => author.to_string(),
            (true, false) => duration.to_string(),
            (true, true) => String::new(),
        };
        let title_color = if index < cursor {
            muted
        } else {
            theme.foreground
        };

        h_flex()
            .id(("playlist-row", index))
            .relative()
            .w_full()
            .items_center()
            .gap_2()
            .p_2()
            .rounded(radius)
            .cursor_pointer()
            .hover(move |this| this.bg(accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(request) = this.playlist_view.playlist.jump_to(index) {
                    this.cursor_moved(cx);
                    cx.emit(InfoEvent::PlayPlaylistEntry(request));
                }
            }))
            .child(
                div()
                    .w(px(18.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if current {
                        Icon::new(IconName::Play)
                            .size(px(12.))
                            .text_color(primary)
                            .into_any_element()
                    } else {
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child((index + 1).to_string())
                            .into_any_element()
                    }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        video_title(("playlist-title", index), title, 1)
                            .text_color(title_color),
                    )
                    .when(!meta.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(meta.clone()),
                        )
                    }),
            )
            .when(future, |this| {
                this.child(
                    Button::new(("playlist-remove", index))
                        .ghost()
                        .small()
                        .icon(IconName::Close)
                        .accessibility_label("移出播放列表")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.playlist_view.selection = Some(index);
                            this.remove_selected_playlist(cx);
                        })),
                )
            })
            .when(selected, |this| {
                let color = if active {
                    primary
                } else {
                    primary.opacity(0.4)
                };
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(radius)
                        .border_2()
                        .border_color(color),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{
        AppContext, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions, px, size,
    };
    use rigili_bilibili::EpisodeId;

    use super::{PAST_LIMIT, Playlist, PlaylistEntry};
    use crate::info::{InfoPanel, InfoSelections, InfoTab, VideoDetails};
    use crate::request::{PlaybackRequest, PlaybackSource};

    fn entry(bvid: &str) -> PlaylistEntry {
        PlaylistEntry::new(
            PlaybackRequest::video(bvid.into(), bvid.into(), Some(1)),
            "up",
            "01:00",
        )
    }

    fn source(bvid: &str) -> PlaybackSource {
        PlaybackSource::Video {
            bvid: bvid.into(),
            cid: Some(1),
            episode: None,
        }
    }

    fn open_panel(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<InfoPanel>) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(500.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| {
                        let mut panel = InfoPanel::new(selections, cx);
                        panel.details = Some(Arc::new(VideoDetails::new(Default::default())));
                        panel.tab = InfoTab::Playlist;
                        panel
                    })
                },
            )
            .expect("open info panel window")
        })
    }

    #[test]
    fn play_now_inserts_after_the_current_entry() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        assert_eq!(playlist.len(), 3);
        assert_eq!(playlist.current_index(), 2);

        playlist.previous().expect("previous");
        assert_eq!(playlist.current_index(), 1);
        playlist.play_now(entry("BV4"));
        assert_eq!(playlist.len(), 4);
        assert_eq!(playlist.current_index(), 2);
        assert_eq!(
            playlist.entry(3).map(|entry| &entry.request.source),
            Some(&source("BV3"))
        );
    }

    #[test]
    fn play_now_jumps_to_an_upcoming_entry() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.append(entry("BV2"));
        playlist.play_now(entry("BV2"));
        assert_eq!(playlist.len(), 2);
        assert_eq!(playlist.current_index(), 1);
    }

    #[test]
    fn reopening_the_current_video_merges_the_page() {
        let mut playlist = Playlist::new(entry("BV1"));
        let request = PlaybackRequest::video("Title".into(), "BV1".into(), Some(7));
        let started = playlist
            .play_now(PlaylistEntry::new(request, "", ""))
            .expect("the page should be loaded");
        assert!(matches!(
            started.source,
            PlaybackSource::Video { cid: Some(7), .. }
        ));
        assert_eq!(playlist.len(), 1);
        assert_eq!(playlist.current_index(), 0);
    }

    #[test]
    fn appending_only_deduplicates_the_current_and_future() {
        let mut playlist = Playlist::new(entry("BV1"));
        assert!(playlist.append(entry("BV2")));
        assert!(!playlist.append(entry("BV2")));
        assert!(!playlist.append(entry("BV1")));

        playlist.next().expect("next");
        assert!(playlist.append(entry("BV1")));
        assert_eq!(playlist.len(), 3);
    }

    #[test]
    fn only_future_entries_can_be_removed() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.append(entry("BV2"));
        assert!(playlist.remove_future(0).is_none());
        assert!(playlist.remove_future(1).is_some());
        assert!(playlist.remove_future(1).is_none());
    }

    #[test]
    fn clearing_future_keeps_past_and_current() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.append(entry("BV2"));
        playlist.append(entry("BV3"));
        playlist.clear_future();
        assert_eq!(playlist.len(), 1);
        assert_eq!(playlist.current_index(), 0);
    }

    #[test]
    fn walking_back_keeps_the_future_intact() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        assert!(playlist.next().is_none());
        assert_eq!(
            playlist.previous().map(|request| request.source),
            Some(source("BV2"))
        );
        assert!(playlist.can_next());
        assert_eq!(
            playlist.next().map(|request| request.source),
            Some(source("BV3"))
        );
    }

    #[test]
    fn resolved_metadata_and_pages_update_the_current_entry() {
        let mut playlist = Playlist::new(entry("BV1"));
        let episode = PlaybackSource::Video {
            bvid: "BV1".into(),
            cid: Some(9),
            episode: Some(EpisodeId {
                ep_id: 2,
                season_id: 1,
            }),
        };
        playlist.remember_cid(7);
        playlist.remember_resolved(episode.clone(), "Title", "Author", "03:00");

        let current = playlist.current().expect("current");
        assert_eq!(current.request.source, episode);
        assert_eq!(current.request.title, "Title");
        assert_eq!(current.author, "Author");
        assert_eq!(current.duration, "03:00");
    }

    #[test]
    fn trims_old_past_entries() {
        let mut playlist = Playlist::new(entry("BV0"));
        for index in 1..PAST_LIMIT + 10 {
            playlist.play_now(entry(&format!("BV{index}")));
        }
        assert_eq!(playlist.current_index(), PAST_LIMIT);
        assert_eq!(playlist.len(), PAST_LIMIT + 1);
        assert_eq!(
            playlist.current().map(|entry| entry.request.source.clone()),
            Some(source(&format!("BV{}", PAST_LIMIT + 9)))
        );
        assert_ne!(
            playlist.entry(0).map(|entry| entry.request.source.clone()),
            Some(source("BV0"))
        );
    }

    #[gpui_kit::test]
    fn clearing_a_video_keeps_the_playlist(cx: &mut TestAppContext) {
        let (_, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            panel.add_to_playlist(
                PlaybackRequest::video("B".into(), "BV2".into(), Some(1)),
                "up".into(),
                "01:00".into(),
                cx,
            );
        });

        panel.update(cx, |panel, cx| panel.clear(cx));

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.playlist_view.playlist.len(), 2);
            assert_eq!(panel.playlist_view.playlist.current_index(), 0);
        });
    }

    #[gpui_kit::test]
    fn adds_a_card_to_the_playlist(cx: &mut TestAppContext) {
        let (_, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            let request = PlaybackRequest::video("B".into(), "BV2".into(), Some(1));
            assert!(panel.add_to_playlist(request.clone(), "up".into(), "01:00".into(), cx));
            assert!(!panel.add_to_playlist(request, "up".into(), "01:00".into(), cx));
        });

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.playlist_view.playlist.len(), 2);
            assert_eq!(panel.future_len(), 1);
        });
    }

    #[gpui_kit::test]
    fn renders_the_playlist_tab(cx: &mut TestAppContext) {
        let (window, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            panel.add_to_playlist(
                PlaybackRequest::video("B".into(), "BV2".into(), Some(1)),
                "up".into(),
                "01:00".into(),
                cx,
            );
        });

        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("draw playlist tab");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.tab, InfoTab::Playlist);
            assert_eq!(panel.playlist_view.playlist.len(), 2);
        });
    }
}

rigili_macro::mod_prv!(
    coin,
    comments,
    details,
    dialog,
    favorite,
    header,
    interaction,
    nav,
    playlist,
    render,
    tags,
    triple
);

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use gpui_kit::base::{TextSelection, TextSelectionHandle};
use gpui_kit::component::input::TextareaState;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::api::comment::CommentSort;
use rigili_bilibili::{
    ArchiveRelation, Comment, RecommendVideo, UgcSeason, VideoInfo, VideoPage,
};
use rigili_core::client;
use rigili_core::runtime::spawn_api;
use rigili_core::{api_error_message, api_task_error_message, format_count, format_datetime};

use comments::CommentThread;
use details::LikePress;
use interaction::{CoinState, FlagState, ToggleState};
use nav::{FocusNav, clamp_selection};
use self::playlist::PlaylistView;
use crate::request::PlaybackRequest;

pub(crate) use details::short_label;

const INFO_WIDTH: Pixels = px(340.);
const RELATED_PAGE_SIZE: u32 = 10;
const RELATED_THUMB_WIDTH: Pixels = px(120.);
const RELATED_THUMB_HEIGHT: Pixels = px(68.);
const COMMENT_AVATAR: Pixels = px(28.);
const NESTED_COMMENT_AVATAR: Pixels = px(20.);
const COMMENT_MAX_LEN: usize = 1000;
const COMMENT_LIST_OVERDRAW: Pixels = px(480.);

/// The padding of the comment, reply, and playlist lists. `ListState` draws its
/// rows below the top padding but reports their bounds from the list's own top
/// edge, so scrolling to a row needs the padding as well.
pub(super) const LIST_PADDING: Edges<Pixels> = Edges {
    top: px(16.),
    right: px(16.),
    bottom: px(24.),
    left: px(16.),
};

pub(super) enum InfoEvent {
    SelectPage(u64),
    SelectSeasonEpisode {
        bvid: String,
        cid: Option<u64>,
        title: String,
        new_tab: bool,
    },
    PlayRelated {
        bvid: String,
        cid: u64,
        title: String,
        new_tab: bool,
    },
    ToggleFollow {
        mid: u64,
        follow: bool,
    },
    ToggleLike {
        aid: u64,
        like: bool,
    },
    OpenSpace {
        mid: u64,
        name: String,
    },
    Search {
        keyword: String,
    },
    PlayPlaylistEntry(PlaybackRequest),
    PlaylistChanged,
    TabChanged,
    Reload,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InfoTab {
    #[default]
    Info,
    Comments,
    Playlist,
}

impl InfoTab {
    const ALL: [Self; 3] = [Self::Info, Self::Comments, Self::Playlist];

    pub(super) fn index(self) -> usize {
        match self {
            Self::Info => 0,
            Self::Comments => 1,
            Self::Playlist => 2,
        }
    }

    pub(super) fn step(self, delta: isize) -> Option<Self> {
        let next = self.index().checked_add_signed(delta)?;
        Self::ALL.get(next).copied()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PanelFocus {
    #[default]
    None,
    Content,
    Composer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InfoSelection {
    Intro,
    Season { episode: Option<usize> },
    Related(usize),
}

pub(super) enum SeasonRow {
    Heading(SharedString),
    Episode(usize),
}


struct VideoDetails {
    aid: u64,
    bvid: SharedString,
    owner_mid: u64,
    owner: SharedString,
    avatar: SharedString,
    title: SharedString,
    views: SharedString,
    danmaku: SharedString,
    pubdate: SharedString,
    description: SharedString,
    no_reprint: bool,
    pages: Arc<Vec<VideoPage>>,
    ugc_season: Option<UgcSeason>,
}

impl VideoDetails {
    fn new(info: VideoInfo) -> Self {
        let VideoInfo {
            aid,
            bvid,
            title,
            pubdate,
            owner,
            stat,
            rights,
            desc,
            pages,
            ugc_season,
            ..
        } = info;
        Self {
            aid,
            bvid: bvid.into(),
            owner_mid: owner.mid,
            owner: owner.name.into(),
            avatar: owner.face.into(),
            title: title.into(),
            views: format_count(stat.view).into(),
            danmaku: format_count(stat.danmaku).into(),
            pubdate: format_datetime(pubdate).into(),
            description: desc.into(),
            no_reprint: rights.no_reprint != 0,
            pages: Arc::new(pages),
            ugc_season,
        }
    }
}

pub(super) struct InfoPanel {
    details: Option<Arc<VideoDetails>>,
    selected_cid: Option<u64>,
    busy: bool,
    info_list: ListState,
    season_list: ListState,
    season_rows: Vec<SeasonRow>,
    related: Vec<RecommendVideo>,
    info_selection: Option<InfoSelection>,
    related_focus: FocusNav,
    related_more: bool,
    related_more_loading: bool,
    related_more_error: Option<String>,
    related_page: u32,
    related_generation: u64,
    related_seen: HashSet<String>,
    description_expanded: bool,
    tags: Vec<String>,
    tags_loaded: bool,
    tags_loading: bool,
    tags_error: Option<String>,
    tags_generation: u64,
    follow: FlagState,
    followers: Option<u64>,
    owner_likes: Option<u64>,
    like: ToggleState,
    coin: CoinState,
    favorite: ToggleState,
    triple_busy: bool,
    triple_pop: Option<u64>,
    triple_pop_generation: u64,
    like_press: Option<LikePress>,
    like_hold: Option<Task<()>>,
    like_press_generation: u64,
    share_count: u64,
    tab: InfoTab,
    panel_focus: [PanelFocus; 3],
    playlist_view: PlaylistView,
    comment_count: u64,
    comments: Vec<Comment>,
    comments_selection: Option<usize>,
    expanded_comments: HashSet<u64>,
    comments_focus: FocusNav,
    comments_list: ListState,
    pending_reveal: Option<usize>,
    list_viewport: Bounds<Pixels>,
    thread: Option<CommentThread>,
    thread_generation: u64,
    thread_selection: Option<usize>,
    thread_list: ListState,
    comments_loading: bool,
    comments_loaded: bool,
    comment_sort: CommentSort,
    comments_more: bool,
    comments_page: u32,
    comments_total: u64,
    comments_error: Option<String>,
    comments_more_loading: bool,
    comments_more_error: Option<String>,
    comments_pages: VecDeque<usize>,
    comments_first_page: u32,
    comments_earlier_loading: bool,
    comments_earlier_error: Option<String>,
    draft: Option<Entity<TextareaState>>,
    _draft_sub: Option<Subscription>,
    composer_sending: bool,
    composer_error: Option<String>,
    reply_target: Option<u64>,
    emote_open: bool,
    emote_package: usize,
    watch_later: FlagState,
    refresh_busy: bool,
    refresh_error: Option<String>,
    selections: InfoSelections,
}

#[derive(Clone)]
pub(super) struct InfoSelections {
    pub(super) title: TextSelectionHandle,
    pub(super) bvid: TextSelectionHandle,
    pub(super) no_reprint: TextSelectionHandle,
    pub(super) description: TextSelectionHandle,
}

impl InfoSelections {
    pub(super) fn new(window: &Window, cx: &mut App) -> Self {
        fn selection(window: &Window, cx: &mut App) -> TextSelectionHandle {
            let handle = TextSelectionHandle::new("", cx);
            handle.refresh_window_on_change(window, cx).detach();
            handle
        }

        let selections = Self {
            title: selection(window, cx),
            bvid: selection(window, cx),
            no_reprint: selection(window, cx),
            description: selection(window, cx),
        };
        let window_handle = window.window_handle();
        for handle in [
            &selections.title,
            &selections.bvid,
            &selections.no_reprint,
            &selections.description,
        ] {
            let selections = selections.clone();
            handle
                .subscribe(
                    move |_, cx| selections.clear_spanning(window_handle, cx),
                    cx,
                )
                .detach();
        }
        selections
    }

    fn spans_blocks(&self, cx: &App) -> bool {
        let selected = [
            self.title.snapshot(cx).is_some(),
            self.bvid.snapshot(cx).is_some() || self.no_reprint.snapshot(cx).is_some(),
            self.description.snapshot(cx).is_some(),
        ];
        selected.into_iter().filter(|selected| *selected).count() > 1
    }

    fn clear_spanning(&self, window: AnyWindowHandle, cx: &mut App) {
        if self.spans_blocks(cx) {
            let _ = window.update(cx, |_, window, cx| self.clear_spanning_in(window, cx));
        }
    }

    pub(super) fn clear_spanning_in(&self, window: &mut Window, cx: &mut App) {
        if self.spans_blocks(cx) {
            TextSelection::clear(window, cx);
        }
    }
}

impl EventEmitter<InfoEvent> for InfoPanel {}

impl InfoPanel {
    pub(super) fn new(selections: InfoSelections, cx: &mut Context<Self>) -> Self {
        Self {
            selections,
            details: None,
            selected_cid: None,
            busy: false,
            info_list: ListState::new(0, ListAlignment::Top, px(240.)),
            season_list: ListState::new(0, ListAlignment::Top, px(240.)),
            season_rows: Vec::new(),
            related: Vec::new(),
            info_selection: None,
            related_focus: FocusNav::new(cx),
            related_more: false,
            related_more_loading: false,
            related_more_error: None,
            related_page: 1,
            related_generation: 0,
            related_seen: HashSet::new(),
            description_expanded: false,
            tags: Vec::new(),
            tags_loaded: false,
            tags_loading: false,
            tags_error: None,
            tags_generation: 0,
            follow: FlagState::default(),
            followers: None,
            owner_likes: None,
            like: ToggleState::default(),
            coin: CoinState::default(),
            favorite: ToggleState::default(),
            triple_busy: false,
            triple_pop: None,
            triple_pop_generation: 0,
            like_press: None,
            like_hold: None,
            like_press_generation: 0,
            share_count: 0,
            tab: InfoTab::Info,
            panel_focus: [PanelFocus::None; 3],
            playlist_view: PlaylistView::new(cx),
            comment_count: 0,
            comments: Vec::new(),
            comments_selection: None,
            expanded_comments: HashSet::new(),
            comments_focus: FocusNav::new(cx),
            comments_list: ListState::new(1, ListAlignment::Top, COMMENT_LIST_OVERDRAW),
            pending_reveal: None,
            list_viewport: Bounds::default(),
            thread: None,
            thread_generation: 0,
            thread_selection: None,
            thread_list: ListState::new(1, ListAlignment::Top, COMMENT_LIST_OVERDRAW),
            comments_loading: false,
            comments_loaded: false,
            comment_sort: CommentSort::default(),
            comments_more: false,
            comments_page: 1,
            comments_total: 0,
            comments_error: None,
            comments_more_loading: false,
            comments_more_error: None,
            comments_pages: VecDeque::new(),
            comments_first_page: 1,
            comments_earlier_loading: false,
            comments_earlier_error: None,
            draft: None,
            _draft_sub: None,
            composer_sending: false,
            composer_error: None,
            reply_target: None,
            emote_open: false,
            emote_package: 0,
            watch_later: FlagState::default(),
            refresh_busy: false,
            refresh_error: None,
        }
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        let tab = self.tab;
        let playlist_view = self.take_playlist_view(cx);
        *self = Self::new(self.selections.clone(), cx);
        self.tab = tab;
        self.restore_playlist_view(playlist_view);
        cx.notify();
    }

    pub(super) fn aid(&self) -> Option<u64> {
        self.details.as_ref().map(|details| details.aid)
    }

    pub(super) fn owner_mid(&self) -> Option<u64> {
        self.details.as_ref().map(|details| details.owner_mid)
    }

    pub(super) fn page_duration(&self, cid: u64) -> Option<u64> {
        self.details
            .as_ref()?
            .pages
            .iter()
            .find(|page| page.cid == cid)
            .map(|page| page.duration)
    }

    pub(super) fn adjacent_season_episode(&self, delta: isize) -> Option<PlaybackRequest> {
        let details = self.details.as_deref()?;
        let episode = details.ugc_season.as_ref()?.adjacent_episode(
            &details.bvid,
            details.aid,
            self.selected_cid,
            delta,
        )?;
        if episode.bvid.is_empty() {
            return None;
        }
        Some(PlaybackRequest::video(
            episode.display_title().to_owned(),
            episode.bvid.clone(),
            (episode.cid != 0).then_some(episode.cid),
        ))
    }

    pub(super) fn set(&mut self, info: VideoInfo, cid: u64, cx: &mut Context<Self>) {
        let stat = info.stat.clone();
        self.details = Some(Arc::new(VideoDetails::new(info)));
        self.selected_cid = Some(cid);
        self.busy = false;
        self.related.clear();
        self.info_selection = None;
        self.related_more = false;
        self.related_more_loading = false;
        self.related_more_error = None;
        self.related_page = 1;
        self.related_generation = self.related_generation.wrapping_add(1);
        self.related_seen.clear();
        self.info_list.reset(0);
        self.rebuild_season_rows();
        self.description_expanded = false;
        self.reset_tags();
        self.follow = FlagState::default();
        self.followers = None;
        self.owner_likes = None;
        self.like = ToggleState::with_count(stat.like);
        self.coin = CoinState::with_count(stat.coin);
        self.favorite = ToggleState::with_count(stat.favorite);
        self.share_count = stat.share;
        self.comment_count = stat.reply;
        self.refresh_busy = false;
        self.refresh_error = None;
        self.reset_comments();
        self.watch_later = FlagState::default();
        if self.tab == InfoTab::Comments {
            self.load_comments(cx);
        }
        cx.notify();
    }

    pub(super) fn refresh(
        &mut self,
        info: VideoInfo,
        related: Vec<RecommendVideo>,
        followers: u64,
        likes: u64,
        cx: &mut Context<Self>,
    ) {
        let had_season = self.has_season();
        let stat = info.stat.clone();
        let cid = info.cid;
        let details = VideoDetails::new(info);
        let pages = details.pages.clone();
        let bvid = details.bvid.clone();
        let previous_bvid = self.details.as_ref().map(|details| details.bvid.clone());
        self.details = Some(Arc::new(details));
        if previous_bvid.as_ref() != Some(&bvid) {
            self.reset_tags();
        }
        if !pages.iter().any(|page| Some(page.cid) == self.selected_cid) {
            self.selected_cid = Some(cid);
        }
        self.rebuild_season_rows();
        if had_season != self.has_season() {
            self.info_list.reset(0);
        }
        if let Some(InfoSelection::Season { episode }) = self.info_selection {
            let count = self.season_episode_count();
            if count == 0 {
                self.info_selection = Some(InfoSelection::Intro);
            } else if let Some(index) = episode {
                self.info_selection = Some(InfoSelection::Season {
                    episode: Some(index.min(count - 1)),
                });
            }
        }
        self.followers = Some(followers);
        self.owner_likes = Some(likes);
        self.set_related(related, cx);
        self.like.accept_count(stat.like);
        self.coin.accept_count(stat.coin);
        self.favorite.accept_count(stat.favorite);
        self.share_count = stat.share;
        self.comment_count = stat.reply;
        self.busy = false;
        self.refresh_busy = false;
        self.refresh_error = None;
        cx.notify();
    }

    pub(super) fn select(&mut self, cid: u64, cx: &mut Context<Self>) {
        self.selected_cid = Some(cid);
        self.busy = false;
        cx.notify();
    }

    pub(super) fn set_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if self.busy != busy {
            self.busy = busy;
            cx.notify();
        }
    }

    pub(super) fn set_owner_counts(&mut self, followers: u64, likes: u64, cx: &mut Context<Self>) {
        self.followers = Some(followers);
        self.owner_likes = Some(likes);
        cx.notify();
    }

    pub(super) fn set_follow_status(&mut self, followed: bool, cx: &mut Context<Self>) {
        self.follow.accept(followed);
        cx.notify();
    }

    pub(super) fn set_interactions(&mut self, relation: ArchiveRelation, cx: &mut Context<Self>) {
        self.like.accept(relation.like);
        self.favorite.accept(relation.favorite);
        self.coin.accept(relation.coin);
        cx.notify();
    }

    pub(super) fn set_related(&mut self, related: Vec<RecommendVideo>, cx: &mut Context<Self>) {
        self.related_generation = self.related_generation.wrapping_add(1);
        self.related_more = false;
        self.related_more_loading = false;
        self.related_more_error = None;
        self.related_page = 1;
        self.related.clear();
        self.related_seen.clear();
        let current = self
            .details
            .as_ref()
            .map(|details| details.bvid.to_string())
            .unwrap_or_default();
        append_unique_related(&mut self.related, &mut self.related_seen, related, &current);
        self.related_more = !self.related.is_empty()
            && self
                .details
                .as_ref()
                .is_some_and(|details| details.aid != 0 && !details.bvid.is_empty());
        if let Some(InfoSelection::Related(index)) = self.info_selection {
            self.info_selection =
                clamp_selection(Some(index), self.related.len()).map(InfoSelection::Related);
        }
        self.info_list.remeasure();
        cx.notify();
    }

    fn load_more_related(&mut self, cx: &mut Context<Self>) {
        if self.related_more_loading || !self.related_more || self.related_more_error.is_some() {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        if details.aid == 0 || details.bvid.is_empty() {
            return;
        }
        let client = match client::get(cx) {
            Ok(client) => client,
            Err(error) => {
                self.related_more_error = Some(api_error_message(error));
                cx.notify();
                return;
            }
        };
        let page = self.related_page;
        let generation = self.related_generation;
        let current = details.bvid.to_string();
        self.related_more_loading = true;
        self.related_more_error = None;
        cx.notify();

        spawn_api(
            cx,
            async move { client.recommend(page, RELATED_PAGE_SIZE).await },
            move |this, result, cx| {
                if this.related_generation != generation
                    || this.details.as_ref().map(|details| details.bvid.as_ref())
                        != Some(current.as_str())
                {
                    return;
                }
                this.related_more_loading = false;
                match result {
                    Ok(recommend) => {
                        let raw = recommend.item.len();
                        let added = append_unique_related(
                            &mut this.related,
                            &mut this.related_seen,
                            recommend.item,
                            &current,
                        );
                        this.related_page = page.saturating_add(1);
                        this.related_more = added > 0 && raw >= RELATED_PAGE_SIZE as usize;
                    }
                    Err(error) => {
                        this.related_more_error = Some(api_task_error_message(error, cx))
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn has_related(&self) -> bool {
        !self.related.is_empty() || self.has_season()
    }

    pub(super) fn has_season(&self) -> bool {
        self.details
            .as_deref()
            .and_then(|details| details.ugc_season.as_ref())
            .is_some_and(|season| season.has_episodes())
    }

    fn season_episode_count(&self) -> usize {
        self.details
            .as_deref()
            .and_then(|details| details.ugc_season.as_ref())
            .map_or(0, |season| season.episodes().len())
    }

    pub(super) fn related_row_start(&self) -> usize {
        if self.has_season() { 2 } else { 1 }
    }

    pub(super) fn rebuild_season_rows(&mut self) {
        self.season_rows.clear();
        let Some(details) = self.details.as_deref() else {
            self.season_list.reset(0);
            return;
        };
        let Some(season) = details.ugc_season.as_ref() else {
            self.season_list.reset(0);
            return;
        };
        let non_empty_sections = season
            .sections
            .iter()
            .filter(|section| section.episodes.iter().any(|ep| !ep.bvid.is_empty()))
            .count();
        let show_section_titles = non_empty_sections > 1;
        let mut flat_index = 0usize;
        for section in &season.sections {
            let count = section
                .episodes
                .iter()
                .filter(|episode| !episode.bvid.is_empty())
                .count();
            if count == 0 {
                continue;
            }
            if show_section_titles && !section.title.is_empty() {
                self.season_rows
                    .push(SeasonRow::Heading(section.title.clone().into()));
            }
            for _ in 0..count {
                self.season_rows.push(SeasonRow::Episode(flat_index));
                flat_index += 1;
            }
        }
        self.season_list.reset(self.season_rows.len());
        if let Some(current) =
            season.current_episode_index(&details.bvid, details.aid, self.selected_cid)
            && let Some(row) = self.season_row_for_episode(current)
            && row > 0
        {
            self.season_list.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
    }

    fn season_row_for_episode(&self, episode_index: usize) -> Option<usize> {
        self.season_rows
            .iter()
            .position(|row| matches!(row, SeasonRow::Episode(index) if *index == episode_index))
    }

    pub(super) fn related_focused(&self, window: &Window) -> bool {
        self.tab == InfoTab::Info && self.related_focus.focused(window)
    }

    pub(super) fn focus_related(&mut self, cx: &mut Context<Self>) {
        if self.tab != InfoTab::Info {
            return;
        }
        if self.info_selection.is_none() {
            self.info_selection = Some(InfoSelection::Intro);
            self.reveal_intro();
        }
        self.related_focus.request_focus();
        cx.notify();
    }

    pub(super) fn step_related(&mut self, delta: isize, cx: &mut Context<Self>) {
        let has_season = self.has_season();
        self.info_selection = match self.info_selection {
            Some(InfoSelection::Intro) => {
                if delta > 0 {
                    if has_season {
                        Some(InfoSelection::Season { episode: None })
                    } else if !self.related.is_empty() {
                        Some(InfoSelection::Related(0))
                    } else {
                        Some(InfoSelection::Intro)
                    }
                } else {
                    Some(InfoSelection::Intro)
                }
            }
            Some(InfoSelection::Season { episode: None }) => {
                if delta < 0 {
                    Some(InfoSelection::Intro)
                } else if delta > 0 && !self.related.is_empty() {
                    Some(InfoSelection::Related(0))
                } else {
                    Some(InfoSelection::Season { episode: None })
                }
            }
            Some(InfoSelection::Season {
                episode: Some(current),
            }) => {
                let count = self.season_episode_count();
                if count == 0 {
                    Some(InfoSelection::Intro)
                } else {
                    let next = (current as isize + delta).clamp(0, (count - 1) as isize) as usize;
                    Some(InfoSelection::Season {
                        episode: Some(next),
                    })
                }
            }
            Some(InfoSelection::Related(current)) => {
                let next = current as isize + delta;
                if next < 0 {
                    if has_season {
                        Some(InfoSelection::Season { episode: None })
                    } else {
                        Some(InfoSelection::Intro)
                    }
                } else if self.related.is_empty() {
                    Some(InfoSelection::Intro)
                } else if next as usize >= self.related.len() {
                    Some(InfoSelection::Related(self.related.len() - 1))
                } else {
                    Some(InfoSelection::Related(next as usize))
                }
            }
            None => Some(InfoSelection::Intro),
        };
        match self.info_selection {
            Some(InfoSelection::Intro) => self.reveal_intro(),
            Some(InfoSelection::Season { episode: None }) => self.reveal_season(),
            Some(InfoSelection::Season {
                episode: Some(index),
            }) => self.reveal_season_episode(index),
            Some(InfoSelection::Related(index)) => self.reveal_related(index),
            None => {}
        }
        cx.notify();
    }

    pub(super) fn enter_season(&mut self, cx: &mut Context<Self>) {
        if self.info_selection != Some(InfoSelection::Season { episode: None }) {
            return;
        }
        let count = self.season_episode_count();
        if count == 0 {
            return;
        }
        if self.season_rows.is_empty() {
            self.rebuild_season_rows();
        }
        let default = self
            .details
            .as_deref()
            .and_then(|details| {
                details
                    .ugc_season
                    .as_ref()?
                    .current_episode_index(&details.bvid, details.aid, self.selected_cid)
            })
            .unwrap_or(0)
            .min(count - 1);
        self.info_selection = Some(InfoSelection::Season {
            episode: Some(default),
        });
        self.reveal_season_episode(default);
        cx.notify();
    }

    pub(super) fn exit_season(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(
            self.info_selection,
            Some(InfoSelection::Season { episode: Some(_) })
        ) {
            return false;
        }
        self.info_selection = Some(InfoSelection::Season { episode: None });
        self.reveal_season();
        cx.notify();
        true
    }

    pub(super) fn play_related(&mut self, new_tab: bool, cx: &mut Context<Self>) {
        match self.info_selection {
            Some(InfoSelection::Related(index)) => {
                let Some(video) = self.related.get(index) else {
                    return;
                };
                cx.emit(InfoEvent::PlayRelated {
                    bvid: video.bvid.clone(),
                    cid: video.cid,
                    title: video.title.clone(),
                    new_tab,
                });
            }
            Some(InfoSelection::Season {
                episode: Some(index),
            }) => {
                let Some(details) = self.details.as_deref() else {
                    return;
                };
                let Some(season) = details.ugc_season.as_ref() else {
                    return;
                };
                let current =
                    season.current_episode_index(&details.bvid, details.aid, self.selected_cid);
                if current == Some(index) && !new_tab {
                    return;
                }
                let Some(episode) = season.episodes().get(index).copied() else {
                    return;
                };
                if episode.bvid.is_empty() {
                    return;
                }
                cx.emit(InfoEvent::SelectSeasonEpisode {
                    bvid: episode.bvid.clone(),
                    cid: (episode.cid != 0).then_some(episode.cid),
                    title: episode.display_title().to_owned(),
                    new_tab,
                });
            }
            _ => {}
        }
    }

    pub(super) fn open_author(&mut self, cx: &mut Context<Self>) {
        let Some(details) = self.details.as_deref() else {
            return;
        };
        if details.owner_mid == 0 {
            return;
        }
        cx.emit(InfoEvent::OpenSpace {
            mid: details.owner_mid,
            name: details.owner.to_string(),
        });
    }

    pub(super) fn open_related_author(&mut self, cx: &mut Context<Self>) {
        let Some(InfoSelection::Related(index)) = self.info_selection else {
            self.open_author(cx);
            return;
        };
        let Some(video) = self.related.get(index) else {
            self.open_author(cx);
            return;
        };
        if video.owner.mid == 0 {
            return;
        }
        cx.emit(InfoEvent::OpenSpace {
            mid: video.owner.mid,
            name: video.owner.name.clone(),
        });
    }

    fn reveal_intro(&self) {
        self.info_list.scroll_to(ListOffset::default());
    }

    fn reveal_season(&self) {
        if self.has_season() {
            rigili_core::scroll::reveal_list_item(&self.info_list, 1, Edges::default());
        }
    }

    fn reveal_season_episode(&self, episode_index: usize) {
        self.reveal_season();
        if let Some(row) = self.season_row_for_episode(episode_index) {
            rigili_core::scroll::reveal_list_item(&self.season_list, row, Edges::default());
        }
    }

    fn reveal_related(&self, index: usize) {
        rigili_core::scroll::reveal_list_item(
            &self.info_list,
            index + self.related_row_start(),
            Edges::default(),
        );
    }

    pub(super) fn clear_spanning_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selections.clear_spanning_in(window, cx);
    }

    pub(super) fn set_follow_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.follow.set_busy(busy);
        cx.notify();
    }

    pub(super) fn set_followed(&mut self, followed: bool, cx: &mut Context<Self>) {
        if self.follow.active != followed
            && let Some(followers) = self.followers.as_mut()
        {
            if followed {
                *followers = followers.saturating_add(1);
            } else {
                *followers = followers.saturating_sub(1);
            }
        }
        self.follow.apply(followed);
        cx.notify();
    }

    pub(super) fn set_like_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        self.like.set_busy(busy);
        cx.notify();
    }

    pub(super) fn set_liked(&mut self, liked: bool, cx: &mut Context<Self>) {
        self.like.apply(liked);
        cx.notify();
    }

    pub(super) fn grant_coins(&mut self, count: u32, cx: &mut Context<Self>) {
        self.coin.grant(count);
        cx.notify();
    }

    pub(super) fn set_favorited(&mut self, favorited: bool, cx: &mut Context<Self>) {
        self.favorite.apply(favorited);
        cx.notify();
    }

    pub(super) fn set_watch_later(&mut self, added: bool, cx: &mut Context<Self>) {
        self.watch_later.accept(added);
        cx.notify();
    }

    pub(super) fn set_refresh_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.refresh_busy = false;
        self.refresh_error = Some(error);
        cx.notify();
    }
}

fn append_unique_related(
    related: &mut Vec<RecommendVideo>,
    seen: &mut HashSet<String>,
    incoming: Vec<RecommendVideo>,
    current: &str,
) -> usize {
    let previous = related.len();
    for video in incoming {
        if video.bvid.is_empty() || video.cid == 0 || video.bvid == current {
            continue;
        }
        if seen.insert(video.bvid.clone()) {
            related.push(video);
        }
    }
    related.len() - previous
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{AppContext, Bounds, ScrollDelta, TestAppContext, WindowBounds, WindowOptions, point, px, size};
    use rigili_bilibili::{Owner, RecommendVideo, Stat, VideoInfo, VideoPage, VideoRights};

    use super::{InfoPanel, InfoSelection, InfoSelections, VideoDetails, append_unique_related};

    #[test]
    fn related_pages_skip_duplicates_and_the_current_video() {
        let mut related = Vec::new();
        let mut seen = HashSet::new();
        let added = append_unique_related(
            &mut related,
            &mut seen,
            vec![
                related_video("BV1"),
                related_video("BV1"),
                related_video("CURRENT"),
                RecommendVideo::default(),
                related_video("BV2"),
            ],
            "CURRENT",
        );
        assert_eq!(added, 2);
        assert_eq!(
            related
                .iter()
                .map(|video| video.bvid.as_str())
                .collect::<Vec<_>>(),
            ["BV1", "BV2"]
        );

        assert_eq!(
            append_unique_related(
                &mut related,
                &mut seen,
                vec![related_video("BV2"), related_video("BV3")],
                "CURRENT",
            ),
            1
        );
        assert_eq!(related.len(), 3);
    }

    fn related_video(bvid: &str) -> RecommendVideo {
        RecommendVideo {
            bvid: bvid.into(),
            cid: 1,
            ..Default::default()
        }
    }

    #[gpui_kit::test]
    fn steps_from_header_targets_into_related(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (_, panel) = cx
            .update(|cx| {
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
                            panel.details = Some(Arc::new(VideoDetails::new(VideoInfo {
                                bvid: "BV1".into(),
                                aid: 1,
                                cid: 1,
                                ..Default::default()
                            })));
                            panel.related = vec![related_video("BV2"), related_video("BV3")];
                            panel
                        })
                    },
                )
                .expect("open info panel window")
            });

        panel.update(cx, |panel, cx| {
            panel.focus_related(cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));

            panel.step_related(1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(0)));

            panel.step_related(1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(1)));

            panel.step_related(-1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(0)));

            panel.step_related(-1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));
        });
    }

    fn related_panel(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<InfoPanel>) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let info = VideoInfo {
            bvid: "BV1".into(),
            aid: 1,
            cid: 1,
            pic: String::new(),
            title: "title".into(),
            desc: "description".into(),
            duration: 60,
            pubdate: 0,
            owner: Owner::default(),
            stat: Stat::default(),
            rights: VideoRights::default(),
            redirect_url: String::new(),
            pages: vec![VideoPage {
                cid: 1,
                page: 1,
                part: String::new(),
                duration: 60,
            }],
            ugc_season: None,
        };
        let (window, panel) = cx.update(|cx| {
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
                        panel.details = Some(Arc::new(VideoDetails::new(info)));
                        panel.related = (0..200)
                            .map(|index| RecommendVideo {
                                bvid: format!("BV{index}"),
                                cid: index + 1,
                                title: if index % 2 == 0 {
                                    format!("related {index}")
                                } else {
                                    format!("较长的推荐视频标题，确保会换行以测试不同行高 {index}")
                                },
                                ..Default::default()
                            })
                            .collect();
                        panel.info_selection = Some(InfoSelection::Related(0));
                        panel
                    })
                },
            )
            .expect("open info panel window")
        });

        draw(cx, window);
        (window, panel)
    }

    #[gpui_kit::test]
    fn keeps_the_selected_related_row_visible(cx: &mut TestAppContext) {
        let (window, panel) = related_panel(cx);
        for _ in 0..12 {
            panel.update(cx, |panel, cx| panel.step_related(1, cx));
            draw(cx, window);
        }

        panel.read_with(cx, |panel, _| {
            let Some(InfoSelection::Related(selection)) = panel.info_selection else {
                panic!("expected related selection, got {:?}", panel.info_selection);
            };
            let row = panel
                .info_list
                .bounds_for_item(selection + panel.related_row_start())
                .expect("related row bounds");
            let viewport = panel.info_list.viewport_bounds();
            assert!(row.top() >= viewport.top(), "row starts above the panel");
            assert!(
                row.bottom() <= viewport.bottom(),
                "row ends below the panel"
            );
        });
    }

    #[gpui_kit::test]
    fn steps_into_appended_related_rows_and_back_to_intro(cx: &mut TestAppContext) {
        let (window, panel) = related_panel(cx);
        let last = panel.read_with(cx, |panel, _| panel.related.len() - 1);
        panel.update(cx, |panel, cx| panel.step_related(last as isize, cx));
        draw(cx, window);

        panel.update(cx, |panel, cx| {
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(last)));
            assert!(panel.info_list.logical_scroll_top().item_ix > 0);
            append_unique_related(
                &mut panel.related,
                &mut panel.related_seen,
                vec![related_video("BVnew1"), related_video("BVnew2")],
                "BV1",
            );
            cx.notify();
        });
        draw(cx, window);

        for index in last..=last + 2 {
            if index > last {
                panel.update(cx, |panel, cx| panel.step_related(1, cx));
                draw(cx, window);
            }
            panel.read_with(cx, |panel, _| {
                assert_eq!(panel.info_selection, Some(InfoSelection::Related(index)));
                let row = panel
                    .info_list
                    .bounds_for_item(index + panel.related_row_start())
                    .expect("selected row");
                let viewport = panel.info_list.viewport_bounds();
                assert!(row.top() >= viewport.top() && row.bottom() <= viewport.bottom());
            });
        }

        panel.update(cx, |panel, cx| panel.step_related(-((last + 2) as isize), cx));
        draw(cx, window);
        panel.update(cx, |panel, cx| {
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(0)));
            panel.step_related(-1, cx);
        });
        draw(cx, window);
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));
            assert_eq!(panel.info_list.logical_scroll_top().item_ix, 0);
            let intro = panel.info_list.bounds_for_item(0).expect("intro");
            assert_eq!(intro.top(), panel.info_list.viewport_bounds().top());
        });
    }

    #[gpui_kit::test]
    fn related_rows_follow_the_viewport_and_still_open(cx: &mut TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;

        let (window, panel) = related_panel(cx);
        let opened = Rc::new(Cell::new(None));
        let sink = opened.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &super::InfoEvent, _| {
                if let super::InfoEvent::PlayRelated { cid, .. } = event {
                    sink.set(Some(*cid));
                }
            })
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find(("related", 0usize)).visible());
            assert!(window.try_find(("related", 199usize)).is_none());
            window.scroll("info-panel", ScrollDelta::Pixels(point(px(0.), px(-2400.))), cx);
        })
        .expect("scroll info panel");
        draw(cx, window);
        let top = panel.read_with(cx, |panel, _| panel.info_list.logical_scroll_top().item_ix);
        assert!(top > 12 && top < 198, "unexpected scroll position: {top}");
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find(("related", 0usize)).is_none());
            window.click_at(("related", top), point(px(24.), px(24.)), cx);
        })
        .expect("open the first fully visible recommendation");
        assert_eq!(opened.get(), Some(top as u64 + 1));
    }

    #[gpui_kit::test]
    fn opens_the_current_video_author_or_the_selected_related_row(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use super::InfoEvent;

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let info = VideoInfo {
            bvid: "BV1".into(),
            aid: 1,
            cid: 1,
            owner: Owner {
                mid: 42,
                name: "up".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (_, panel) = cx
            .update(|cx| {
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
                            panel.details = Some(Arc::new(VideoDetails::new(info)));
                            panel
                        })
                    },
                )
            })
            .expect("open info panel window");

        let opened = Rc::new(RefCell::new(Vec::new()));
        let sink = opened.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &InfoEvent, _| {
                if let InfoEvent::OpenSpace { mid, name } = event {
                    sink.borrow_mut().push((*mid, name.clone()));
                }
            })
        });

        panel.update(cx, |panel, cx| panel.open_author(cx));

        assert_eq!(opened.borrow().as_slice(), &[(42, "up".to_owned())]);

        panel.update(cx, |panel, cx| {
            panel.related = vec![RecommendVideo {
                owner: Owner {
                    mid: 7,
                    name: "related up".into(),
                    ..Default::default()
                },
                ..Default::default()
            }];
            panel.info_selection = Some(InfoSelection::Intro);
            panel.open_related_author(cx);
        });

        assert_eq!(opened.borrow().last(), Some(&(42, "up".to_owned())));

        panel.update(cx, |panel, cx| {
            panel.info_selection = Some(InfoSelection::Related(0));
            panel.open_related_author(cx);
        });

        assert_eq!(
            opened.borrow().last(),
            Some(&(7, "related up".to_owned()))
        );
    }

    #[test]
    fn info_tabs_step_and_stop_at_edges() {
        use super::InfoTab;

        assert_eq!(InfoTab::Info.step(-1), None);
        assert_eq!(InfoTab::Info.step(1), Some(InfoTab::Comments));
        assert_eq!(InfoTab::Comments.step(-1), Some(InfoTab::Info));
        assert_eq!(InfoTab::Comments.step(1), Some(InfoTab::Playlist));
        assert_eq!(InfoTab::Playlist.step(-1), Some(InfoTab::Comments));
        assert_eq!(InfoTab::Playlist.step(1), None);
    }

    #[gpui_kit::test]
    fn switching_from_focused_comments_to_unrendered_info_stays_at_intro(cx: &mut TestAppContext) {
        use super::InfoTab;
        use rigili_bilibili::Comment;

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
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
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        let info = VideoInfo {
            bvid: "BV1".into(),
            aid: 1,
            cid: 1,
            title: "title".into(),
            desc: "description".into(),
            duration: 60,
            pages: vec![VideoPage {
                cid: 1,
                page: 1,
                part: String::new(),
                duration: 60,
            }],
            ..Default::default()
        };
        let related: Vec<RecommendVideo> = (0..40)
            .map(|index| RecommendVideo {
                bvid: format!("BVrel{index}"),
                cid: index + 1,
                title: format!("related {index}"),
                ..Default::default()
            })
            .collect();

        panel.update(cx, |panel, cx| {
            panel.set(info, 1, cx);
            panel.set_related(related, cx);
            panel.tab = InfoTab::Comments;
            panel.comments = vec![Comment {
                rpid: 1,
                ..Default::default()
            }];
            panel.comments_list.reset(2);
            panel.comments_loaded = true;
            panel.focus_comments(cx);
        });
        draw(cx, window);

        cx.update_window(window, |_, window, cx| {
            assert!(panel.read(cx).comments_focused(window));
            panel.update(cx, |panel, cx| panel.show_tab(InfoTab::Info, window, cx));
        })
        .expect("switch from comments to info");
        draw(cx, window);
        draw(cx, window);

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));
            assert_eq!(panel.info_list.logical_scroll_top().item_ix, 0);
            let intro = panel
                .info_list
                .bounds_for_item(0)
                .expect("intro row should be visible at the top");
            assert_eq!(intro.top(), panel.info_list.viewport_bounds().top());
        });
    }

    #[gpui_kit::test]
    fn enters_steps_plays_and_exits_ugc_season_with_hjkl(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use rigili_bilibili::{UgcSeason, UgcSeasonArc, UgcSeasonEpisode, UgcSeasonSection};

        use super::InfoEvent;

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        let episodes: Vec<UgcSeasonEpisode> = (0..15)
            .map(|index| UgcSeasonEpisode {
                id: index as u64 + 1,
                aid: index as u64 + 100,
                cid: index as u64 + 1000,
                title: format!("第 {} 集", index + 1),
                bvid: format!("BVep{index}"),
                arc: UgcSeasonArc {
                    duration: 180,
                    title: format!("第 {} 集", index + 1),
                },
                pages: Vec::new(),
            })
            .collect();
        let info = VideoInfo {
            bvid: "BVep10".into(),
            aid: 110,
            cid: 1010,
            title: "第 11 集".into(),
            ugc_season: Some(UgcSeason {
                id: 55,
                title: "新宿决战".into(),
                ep_count: 15,
                sections: vec![UgcSeasonSection {
                    id: 1,
                    title: "正片".into(),
                    episodes,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        let played = Rc::new(RefCell::new(Vec::new()));
        let sink = played.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &InfoEvent, _| {
                if let InfoEvent::SelectSeasonEpisode {
                    bvid,
                    cid,
                    title,
                    new_tab,
                } = event
                {
                    sink.borrow_mut()
                        .push((bvid.clone(), *cid, title.clone(), *new_tab));
                }
            })
        });

        panel.update(cx, |panel, cx| {
            panel.set(info, 1010, cx);
            panel.set_related(vec![related_video("BVrel0")], cx);
            panel.related_more = false;
            panel.focus_related(cx);
        });
        draw(cx, window);

        panel.update(cx, |panel, cx| {
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));

            panel.step_related(1, cx);
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: None })
            );

            panel.step_related(1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Related(0)));

            panel.step_related(-1, cx);
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: None })
            );

            panel.enter_season(cx);
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: Some(10) })
            );
        });
        draw(cx, window);

        panel.read_with(cx, |panel, _| {
            let row = panel
                .season_list
                .bounds_for_item(10)
                .expect("current episode visible after entering season");
            let viewport = panel.season_list.viewport_bounds();
            assert!(row.top() >= viewport.top() && row.bottom() <= viewport.bottom());
        });

        panel.update(cx, |panel, cx| {
            panel.play_related(false, cx);
            assert!(played.borrow().is_empty());

            panel.step_related(1, cx);
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: Some(11) })
            );
            panel.play_related(false, cx);

            panel.step_related(-100, cx);
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: Some(0) })
            );

            assert!(panel.exit_season(cx));
            assert_eq!(
                panel.info_selection,
                Some(InfoSelection::Season { episode: None })
            );
            assert!(!panel.exit_season(cx));

            panel.step_related(-1, cx);
            assert_eq!(panel.info_selection, Some(InfoSelection::Intro));
        });

        assert_eq!(
            played.borrow().as_slice(),
            &[("BVep11".to_owned(), Some(1011), "第 12 集".to_owned(), false)]
        );
    }

    fn draw(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("draw info panel");
        cx.run_until_parked();
    }
}

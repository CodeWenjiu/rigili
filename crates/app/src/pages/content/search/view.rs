rigili_macro::mod_prv!(cards, feed, items, list, toolbar, user);

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use gpui_kit::component::alert::Alert;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::api::search::{SearchOrder, SearchType};
use rigili_bilibili::{Client, SpaceRelationStatus};

use items::SearchItem;
use rigili_core::client;
use rigili_core::login as login_state;
use rigili_core::runtime::spawn_api;
use rigili_core::scroll::RevealItem;
use rigili_core::toast;
use rigili_core::{
    OpenLive, OpenSpace, OpenVideo, PlaylistVideo, Refresh, api_error_message, api_task_error_message,
};

use crate::pages::account::login;
use crate::shared::browse::grid::{CardGrid, CardView, CoverChrome, VideoCards};
use crate::shared::browse::open::OpenTargets;
use crate::shared::browse::paging::Paged;
use crate::shared::browse::selection::{
    CardCursor, CardMotion, CardNav, ensure_grid, step_grid,
};
use crate::shared::ui::tabs::TabNav;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SearchTab {
    #[default]
    All,
    Video,
    Bangumi,
    Film,
    Live,
    Article,
    User,
}

impl SearchTab {
    pub(crate) const ALL: [Self; 7] = [
        Self::All,
        Self::Video,
        Self::Bangumi,
        Self::Film,
        Self::Live,
        Self::Article,
        Self::User,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::All => "综合",
            Self::Video => "视频",
            Self::Bangumi => "番剧",
            Self::Film => "影视",
            Self::Live => "直播",
            Self::Article => "专栏",
            Self::User => "用户",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::All => 0,
            Self::Video => 1,
            Self::Bangumi => 2,
            Self::Film => 3,
            Self::Live => 4,
            Self::Article => 5,
            Self::User => 6,
        }
    }

    fn search_type(self) -> Option<SearchType> {
        match self {
            Self::All => None,
            Self::Video => Some(SearchType::Video),
            Self::Bangumi => Some(SearchType::Bangumi),
            Self::Film => Some(SearchType::Film),
            Self::Live => Some(SearchType::Live),
            Self::Article => Some(SearchType::Article),
            Self::User => Some(SearchType::User),
        }
    }

    fn count_key(self) -> Option<&'static str> {
        self.search_type().map(SearchType::as_str)
    }

    fn supports_order(self) -> bool {
        matches!(self, Self::All | Self::Video | Self::Article)
    }

    fn empty_label(self) -> &'static str {
        match self {
            Self::All => "内容",
            _ => self.label(),
        }
    }

    fn layout(self) -> SearchLayout {
        match self {
            Self::Article | Self::User => SearchLayout::Rows,
            _ => SearchLayout::Grid,
        }
    }

    fn list_id(self) -> &'static str {
        match self {
            Self::All => "search-all-list",
            Self::Video => "search-video-list",
            Self::Bangumi => "search-bangumi-list",
            Self::Film => "search-film-list",
            Self::Live => "search-live-list",
            Self::Article => "search-article-list",
            Self::User => "search-user-list",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchLayout {
    Grid,
    Rows,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderFocus {
    Owner,
    Preview(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderStep {
    Focus(HeaderFocus),
    Result(usize),
}

struct TabState {
    list: Paged<SearchItem, u32>,
    users: Vec<items::UserItem>,
}

#[derive(Clone, Copy, Default)]
struct FollowState {
    followed: bool,
    status_loading: bool,
    toggling: bool,
}

impl TabState {
    fn new() -> Self {
        Self {
            list: Paged::new(),
            users: Vec::new(),
        }
    }
}

impl Deref for TabState {
    type Target = Paged<SearchItem, u32>;

    fn deref(&self) -> &Self::Target {
        &self.list
    }
}

impl DerefMut for TabState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.list
    }
}

pub struct SearchView {
    client: Option<Arc<Client>>,
    keyword: String,
    tab: SearchTab,
    order: SearchOrder,
    tabs: [TabState; 7],
    counts: BTreeMap<String, u64>,
    follows: BTreeMap<u64, FollowState>,
    opening: Option<u64>,
    notice: Option<String>,
    list_width: Pixels,
    cards: CardCursor,
    header_focus: Option<HeaderFocus>,
}

impl EventEmitter<OpenVideo> for SearchView {}
impl EventEmitter<OpenLive> for SearchView {}
impl EventEmitter<OpenSpace> for SearchView {}
impl EventEmitter<PlaylistVideo> for SearchView {}
impl OpenTargets for SearchView {}

impl crate::shared::browse::list::ListWidth for SearchView {
    fn list_width(&self) -> Pixels {
        self.list_width
    }

    fn set_list_width(&mut self, width: Pixels) {
        self.list_width = width;
    }
}

impl crate::shared::browse::season::SeasonOpener for SearchView {
    fn opening(&mut self) -> &mut Option<u64> {
        &mut self.opening
    }

    fn notice(&mut self) -> &mut Option<String> {
        &mut self.notice
    }

    fn season_client(&self) -> Option<Arc<Client>> {
        self.client.clone()
    }
}

impl SearchView {
    pub fn new(card_focus: FocusHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cards = CardCursor::new(card_focus);
        cards.observe(window, cx);
        let (client, error) = match client::get(cx) {
            Ok(client) => (Some(client), None),
            Err(error) => (None, Some(api_error_message(error))),
        };
        let mut view = Self {
            client,
            keyword: String::new(),
            tab: SearchTab::default(),
            order: SearchOrder::Default,
            tabs: std::array::from_fn(|_| TabState::new()),
            counts: BTreeMap::new(),
            follows: BTreeMap::new(),
            opening: None,
            notice: None,
            list_width: px(0.),
            cards,
            header_focus: None,
        };
        if let Some(error) = error {
            view.state_mut(SearchTab::default()).error = Some(error);
        }
        view
    }

    fn state(&self, tab: SearchTab) -> &TabState {
        &self.tabs[tab.index()]
    }

    fn state_mut(&mut self, tab: SearchTab) -> &mut TabState {
        &mut self.tabs[tab.index()]
    }

    pub(crate) fn search(&mut self, keyword: String, cx: &mut Context<Self>) {
        self.keyword = keyword.trim().to_owned();
        self.tab = SearchTab::default();
        self.counts.clear();
        self.follows.clear();
        self.opening = None;
        self.notice = None;
        self.cards.clear();
        self.header_focus = None;
        self.tabs = std::array::from_fn(|_| TabState::new());

        if self.keyword.is_empty() {
            cx.notify();
            return;
        }

        self.load_tab(SearchTab::All, cx);
    }

    pub(crate) fn set_order(&mut self, order: SearchOrder, cx: &mut Context<Self>) {
        if self.order == order {
            return;
        }

        self.order = order;
        self.tabs = std::array::from_fn(|_| TabState::new());
        self.follows.clear();
        self.notice = None;
        self.cards.clear();
        self.header_focus = None;

        if self.keyword.is_empty() {
            cx.notify();
            return;
        }

        let tab = self.tab;
        self.load_tab(tab, cx);
    }

    fn show_tab(&mut self, tab: SearchTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }

        self.tab = tab;
        self.notice = None;
        self.cards.clear();
        self.header_focus = None;
        let needs_load = self.state(tab).needs_first_load();
        if needs_load {
            self.load_tab(tab, cx);
        } else {
            cx.notify();
        }
    }

    fn count(&self, tab: SearchTab) -> Option<u64> {
        tab.count_key()
            .and_then(|key| self.counts.get(key).copied())
    }

    pub(crate) fn reload(&mut self, cx: &mut Context<Self>) {
        if self.keyword.is_empty() {
            return;
        }
        self.notice = None;
        self.follows.clear();
        let tab = self.tab;
        self.load_tab(tab, cx);
    }

    fn user_content_width(&self) -> Pixels {
        px((self.list_width.as_f32() - 32.).max(0.))
    }

    fn header_offset(&self) -> usize {
        usize::from(self.tab == SearchTab::All && !self.state(self.tab).users.is_empty())
    }

    fn sync_follows(&mut self, mids: Vec<u64>, cx: &mut Context<Self>) {
        if mids.is_empty() || login_state::user(cx).is_none() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let mids = mids
            .into_iter()
            .filter(|mid| !self.follows.contains_key(mid))
            .collect::<Vec<_>>();
        if mids.is_empty() {
            return;
        }

        for &mid in &mids {
            self.follows.insert(
                mid,
                FollowState {
                    status_loading: true,
                    ..Default::default()
                },
            );
        }
        cx.notify();

        let requested = mids.clone();
        spawn_api(
            cx,
            async move { client.relation_statuses(&mids).await },
            move |this, result, cx| {
                match result {
                    Ok(statuses) => {
                        for mid in requested {
                            if let Some(state) = this.follows.get_mut(&mid)
                                && state.status_loading
                            {
                                state.followed = statuses
                                    .get(&mid)
                                    .is_some_and(SpaceRelationStatus::is_followed);
                                state.status_loading = false;
                            }
                        }
                    }
                    Err(_) => {
                        for mid in requested {
                            if let Some(state) = this.follows.get_mut(&mid)
                                && state.status_loading
                            {
                                state.status_loading = false;
                            }
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    fn toggle_follow(&mut self, mid: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if login_state::user(cx).is_none() {
            login::open(window, cx);
            return;
        }
        let follow = {
            let state = self.follows.entry(mid).or_default();
            if state.toggling || state.status_loading {
                return;
            }
            state.toggling = true;
            !state.followed
        };
        let handle = window.window_handle();
        cx.notify();

        spawn_api(
            cx,
            async move { client.modify_relation(mid, follow).await },
            move |this, result, cx| match result {
                Ok(()) => {
                    if let Some(state) = this.follows.get_mut(&mid) {
                        state.toggling = false;
                        state.followed = follow;
                    }
                    let note = Notification::success(if follow {
                        "已关注"
                    } else {
                        "已取消关注"
                    });
                    let _ = handle.update(cx, |_, window, cx| {
                        toast::push(window, cx, note);
                    });
                    cx.notify();
                }
                Err(error) => {
                    if let Some(state) = this.follows.get_mut(&mid) {
                        state.toggling = false;
                    }
                    let note = Notification::error(api_task_error_message(error, cx));
                    let _ = handle.update(cx, |_, window, cx| {
                        toast::push(window, cx, note);
                    });
                    cx.notify();
                }
            },
        );
    }

    fn header_is_visible(&self) -> bool {
        self.header_offset() == 1 && self.cards.first_row() == 0
    }

    fn preview_count(&self) -> usize {
        if self.header_offset() == 0 {
            return 0;
        }
        let columns = VideoCards::columns(self.user_content_width());
        self.state(SearchTab::All)
            .users
            .first()
            .map_or(0, |user| user.preview.len().min(columns))
    }

    fn header_above_results(&self) -> Option<HeaderFocus> {
        if !self.header_is_visible() {
            return None;
        }
        let index = self.cards.index()?;
        let columns = self.card_columns().max(1);
        if index >= columns {
            return None;
        }
        Some(header_target(index % columns, self.preview_count()))
    }

    fn select_header(&mut self, focus: HeaderFocus, cx: &mut Context<Self>) {
        self.header_focus = Some(focus);
        self.cards.deselect();
        self.reveal_header(cx);
    }

    fn reveal_header(&mut self, cx: &mut Context<Self>) {
        self.state(self.tab).scroll.reveal_item(0);
        cx.notify();
    }

    fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        let count = self.card_count();
        if count == 0 {
            return;
        }
        let index = index.min(count - 1);
        self.header_focus = None;
        self.cards.select(index, count, self.card_columns());
        self.reveal_card(index);
        cx.notify();
    }

    fn apply_header_step(
        &mut self,
        focus: HeaderFocus,
        motion: CardMotion,
        cx: &mut Context<Self>,
    ) {
        match step_header(
            focus,
            motion,
            self.preview_count(),
            self.card_count(),
            self.card_columns(),
        ) {
            Some(HeaderStep::Focus(focus)) => self.select_header(focus, cx),
            Some(HeaderStep::Result(index)) => self.select_result(index, cx),
            None => {}
        }
    }

    fn open_owner_space(&mut self, cx: &mut Context<Self>) {
        let Some(user) = self.state(SearchTab::All).users.first() else {
            return;
        };
        let mid = user.mid;
        let name = user.name.clone();
        cx.emit(OpenSpace { mid, name });
    }

    fn open_preview(&mut self, index: usize, new_tab: bool, cx: &mut Context<Self>) {
        let Some(video) = self
            .state(SearchTab::All)
            .users
            .first()
            .and_then(|user| user.preview.get(index))
        else {
            return;
        };
        let mut open = video.open();
        open.new_tab = new_tab;
        cx.emit(open);
    }

    fn card_view(&self, window: &Window, index: usize) -> CardView {
        let view = self.cards.view(window, index, CoverChrome::OnHover);
        CardView {
            selected: self.header_focus.is_none() && view.selected,
            ..view
        }
    }

    fn preview_view(&self, window: &Window, index: usize) -> CardView {
        CardView {
            chrome: CoverChrome::OnHover,
            selected: self.header_focus == Some(HeaderFocus::Preview(index)),
            active: self.cards.active(window),
        }
    }
}

impl TabNav for SearchView {
    type Tab = SearchTab;

    const TABS: &'static [SearchTab] = &SearchTab::ALL;

    fn active_tab(&self) -> SearchTab {
        self.tab
    }

    fn select_tab(&mut self, tab: SearchTab, cx: &mut Context<Self>) {
        self.show_tab(tab, cx);
    }
}

impl CardNav for SearchView {
    fn cards(&self) -> &CardCursor {
        &self.cards
    }

    fn cards_mut(&mut self) -> &mut CardCursor {
        &mut self.cards
    }

    fn card_count(&self) -> usize {
        self.state(self.tab).items.len()
    }

    fn card_columns(&self) -> usize {
        match self.tab.layout() {
            SearchLayout::Grid => self.columns(),
            SearchLayout::Rows => 1,
        }
    }

    fn card_start(&self) -> usize {
        first_card(self.cards.first_row(), self.header_offset(), self.card_columns())
    }

    fn reveal_card(&self, index: usize) {
        let row = card_row(index, self.header_offset(), self.card_columns());
        self.state(self.tab).scroll.reveal_item(row);
    }

    fn ensure_card(&mut self, cx: &mut Context<Self>) {
        if self.header_focus.is_some() {
            self.reveal_header(cx);
            return;
        }
        if self.cards.index().is_none() && self.header_is_visible() {
            self.select_header(HeaderFocus::Owner, cx);
            return;
        }
        ensure_grid(self, cx);
    }

    fn step_card(&mut self, motion: CardMotion, cx: &mut Context<Self>) {
        if let Some(focus) = self.header_focus {
            self.apply_header_step(focus, motion, cx);
            return;
        }
        if motion == CardMotion::Up
            && let Some(focus) = self.header_above_results()
        {
            self.select_header(focus, cx);
            return;
        }
        step_grid(self, motion, cx);
    }

    fn open_card(&mut self, new_tab: bool, cx: &mut Context<Self>) {
        match self.header_focus {
            Some(HeaderFocus::Owner) => self.open_owner_space(cx),
            Some(HeaderFocus::Preview(index)) => self.open_preview(index, new_tab, cx),
            None => {
                let Some(index) = self.cards.index() else {
                    return;
                };
                let Some(target) = self.state(self.tab).items.get(index).map(SearchItem::target)
                else {
                    return;
                };
                self.open_target(target, new_tab, cx);
            }
        }
    }

    fn open_card_author(&mut self, cx: &mut Context<Self>) {
        if self.header_focus.is_some() {
            self.open_owner_space(cx);
            return;
        }
        let Some(index) = self.cards.index() else {
            return;
        };
        let Some(SearchItem::Video(video)) = self.state(self.tab).items.get(index) else {
            return;
        };
        let Some(mid) = video.author_mid() else {
            return;
        };
        cx.emit(OpenSpace {
            mid,
            name: video.author().to_owned(),
        });
    }

    fn add_card_to_playlist(&mut self, cx: &mut Context<Self>) {
        match self.header_focus {
            Some(HeaderFocus::Owner) => {}
            Some(HeaderFocus::Preview(index)) => {
                if let Some(video) = self
                    .state(SearchTab::All)
                    .users
                    .first()
                    .and_then(|user| user.preview.get(index))
                {
                    cx.emit(PlaylistVideo::from_card(video));
                }
            }
            None => {
                let Some(index) = self.cards.index() else {
                    return;
                };
                let Some(SearchItem::Video(video)) = self.state(self.tab).items.get(index) else {
                    return;
                };
                cx.emit(PlaylistVideo::from_card(video));
            }
        }
    }
}

impl Refresh for SearchView {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    fn can_refresh(&self) -> bool {
        !self.keyword.is_empty()
    }
}

impl Render for SearchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let content = self.render_content(window, cx);
        let notice = self.notice.clone();
        let orders = self.tab.supports_order().then(|| self.render_orders(cx));

        v_flex()
            .size_full()
            .gap_4()
            .px_6()
            .pt_4()
            .pb_6()
            .bg(background)
            .text_color(foreground)
            .when_some(notice, |this, notice| {
                this.child(
                    Alert::error("search-notice", notice)
                        .title("打开失败")
                        .on_close(cx.listener(|this, _, _, cx| {
                            this.notice = None;
                            cx.notify();
                        })),
                )
            })
            .child(self.render_tabs(cx))
            .when_some(orders, |this, orders| this.child(orders))
            .child(content)
    }
}

fn first_card(first_row: usize, header: usize, columns: usize) -> usize {
    first_row.saturating_sub(header) * columns.max(1)
}

fn card_row(index: usize, header: usize, columns: usize) -> usize {
    index / columns.max(1) + header
}

fn header_target(column: usize, previews: usize) -> HeaderFocus {
    if previews == 0 {
        HeaderFocus::Owner
    } else {
        HeaderFocus::Preview(column.min(previews - 1))
    }
}

fn step_header(
    focus: HeaderFocus,
    motion: CardMotion,
    previews: usize,
    results: usize,
    columns: usize,
) -> Option<HeaderStep> {
    let columns = columns.max(1);
    match focus {
        HeaderFocus::Owner => match motion {
            CardMotion::Down => {
                if previews > 0 {
                    Some(HeaderStep::Focus(HeaderFocus::Preview(0)))
                } else if results > 0 {
                    Some(HeaderStep::Result(0))
                } else {
                    None
                }
            }
            CardMotion::Left | CardMotion::Right | CardMotion::Up => None,
        },
        HeaderFocus::Preview(index) => {
            let index = index.min(previews.saturating_sub(1));
            match motion {
                CardMotion::Left => (index > 0)
                    .then(|| HeaderStep::Focus(HeaderFocus::Preview(index - 1))),
                CardMotion::Right => (index + 1 < previews)
                    .then(|| HeaderStep::Focus(HeaderFocus::Preview(index + 1))),
                CardMotion::Up => Some(HeaderStep::Focus(HeaderFocus::Owner)),
                CardMotion::Down => {
                    if results == 0 {
                        None
                    } else {
                        Some(HeaderStep::Result(
                            index.min(columns - 1).min(results - 1),
                        ))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HeaderFocus, HeaderStep, SearchTab, SearchView, card_row, first_card, header_target,
        step_header,
    };
    use crate::shared::browse::selection::CardMotion;

    #[test]
    fn orders_search_tabs_like_the_reference_layout() {
        assert_eq!(
            SearchTab::ALL.map(SearchTab::label),
            ["综合", "视频", "番剧", "影视", "直播", "专栏", "用户"]
        );
        assert_eq!(SearchTab::default(), SearchTab::All);
        for (index, tab) in SearchTab::ALL.into_iter().enumerate() {
            assert_eq!(tab.index(), index);
        }
        assert!(SearchTab::All.supports_order());
        assert!(SearchTab::Video.supports_order());
        assert!(!SearchTab::Bangumi.supports_order());
        assert!(!SearchTab::User.supports_order());
    }

    #[test]
    fn accounts_for_the_user_block_above_the_results() {
        assert_eq!(first_card(0, 0, 3), 0);
        assert_eq!(first_card(4, 0, 3), 12);
        assert_eq!(first_card(0, 1, 3), 0);
        assert_eq!(first_card(4, 1, 3), 9);

        assert_eq!(card_row(0, 0, 3), 0);
        assert_eq!(card_row(7, 0, 3), 2);
        assert_eq!(card_row(0, 1, 3), 1);
        assert_eq!(card_row(7, 1, 3), 3);
    }

    #[test]
    fn walks_the_user_block_and_its_previews() {
        use HeaderFocus::{Owner, Preview};
        use HeaderStep::{Focus, Result};

        assert_eq!(header_target(0, 0), Owner);
        assert_eq!(header_target(2, 3), Preview(2));
        assert_eq!(header_target(5, 3), Preview(2));

        assert_eq!(
            step_header(Owner, CardMotion::Down, 3, 20, 3),
            Some(Focus(Preview(0)))
        );
        assert_eq!(step_header(Owner, CardMotion::Right, 3, 20, 3), None);
        assert_eq!(
            step_header(Preview(1), CardMotion::Left, 3, 20, 3),
            Some(Focus(Preview(0)))
        );
        assert_eq!(step_header(Preview(0), CardMotion::Left, 3, 20, 3), None);
        assert_eq!(
            step_header(Preview(0), CardMotion::Right, 3, 20, 3),
            Some(Focus(Preview(1)))
        );
        assert_eq!(step_header(Preview(2), CardMotion::Right, 3, 20, 3), None);
        assert_eq!(
            step_header(Preview(2), CardMotion::Up, 3, 20, 3),
            Some(Focus(Owner))
        );
        assert_eq!(
            step_header(Preview(2), CardMotion::Down, 3, 20, 3),
            Some(Result(2))
        );
    }

    #[test]
    fn the_user_block_falls_through_to_results_without_previews() {
        use HeaderFocus::Owner;
        use HeaderStep::Result;

        assert_eq!(
            step_header(Owner, CardMotion::Down, 0, 5, 3),
            Some(Result(0))
        );
        assert_eq!(step_header(Owner, CardMotion::Down, 0, 0, 3), None);
        assert_eq!(step_header(Owner, CardMotion::Left, 2, 5, 3), None);
        assert_eq!(step_header(Owner, CardMotion::Right, 2, 5, 3), None);
        assert_eq!(step_header(Owner, CardMotion::Up, 2, 5, 3), None);
    }

    #[gpui_kit::test]
    fn user_block_previews_are_part_of_card_navigation(cx: &mut gpui_kit::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
        use rigili_core::{OpenSpace, OpenVideo, PlaylistVideo};

        use crate::shared::browse::grid::VideoCard;
        use crate::shared::browse::selection::CardNav;

        use super::items::{SearchItem, UserItem};

        fn video(index: u64) -> VideoCard {
            VideoCard::from(rigili_bilibili::SearchVideo {
                bvid: format!("BV{index:04}"),
                title: format!("视频 {index}"),
                pic: String::new(),
                author: String::new(),
                mid: 1000 + index,
                duration: 60,
                pubdate: 0,
                play: 0,
                danmaku: 0,
                like: 0,
            })
        }

        fn user(previews: u64) -> UserItem {
            UserItem {
                mid: 42,
                face: String::new(),
                name: "影视飓风".into(),
                level: 6,
                fans: "1 万".into(),
                videos: "10".into(),
                description: String::new(),
                preview: (0..previews).map(video).collect(),
            }
        }

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        cx.update(|cx| rigili_core::login::set_user(None, cx));
        cx.update(crate::shared::media::watch_later::init);
        let (window, view) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(1000.), px(800.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let card_focus = cx.focus_handle();
                        cx.new(|cx| SearchView::new(card_focus, window, cx))
                    },
                )
            })
            .expect("open search window");

        view.update(cx, |view, _| {
            view.keyword = "影视飓风".into();
            view.tab = SearchTab::All;
            view.list_width = px(1000.);
            view.tabs[0].loading = false;
            view.tabs[0].loaded = true;
            view.tabs[0].error = None;
            view.tabs[0].items = (0..12).map(|index| SearchItem::Video(video(index))).collect();
            view.tabs[0].users = vec![user(4)];
        });

        let spaces = Rc::new(RefCell::new(Vec::new()));
        let opened_space = spaces.clone();
        let _space_sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, event: &OpenSpace, _| {
                opened_space.borrow_mut().push(event.mid);
            })
        });
        let videos = Rc::new(RefCell::new(Vec::new()));
        let opened_video = videos.clone();
        let _video_sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, event: &OpenVideo, _| {
                opened_video.borrow_mut().push(event.bvid.clone());
            })
        });
        let queued = Rc::new(RefCell::new(Vec::new()));
        let queued_video = queued.clone();
        let _queue_sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, event: &PlaylistVideo, _| {
                queued_video.borrow_mut().push(event.bvid.clone());
            })
        });

        view.update(cx, |view, cx| view.ensure_card(cx));
        draw(cx, window);
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Owner));
        });

        view.update(cx, |view, cx| view.step_card(CardMotion::Down, cx));
        draw(cx, window);
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Preview(0)));
        });

        view.update(cx, |view, cx| view.step_card(CardMotion::Down, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, None);
            assert_eq!(view.cards.index(), Some(0));
        });

        view.update(cx, |view, cx| view.step_card(CardMotion::Up, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Preview(0)));
        });

        view.update(cx, |view, cx| view.step_card(CardMotion::Up, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Owner));
        });
        view.update(cx, |view, cx| view.step_card(CardMotion::Right, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Owner));
        });
        view.update(cx, |view, cx| view.step_card(CardMotion::Down, cx));

        for _ in 0..3 {
            view.update(cx, |view, cx| view.step_card(CardMotion::Right, cx));
        }
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Preview(3)));
        });
        view.update(cx, |view, cx| view.step_card(CardMotion::Right, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Preview(3)));
        });
        assert!(spaces.borrow().is_empty());

        view.update(cx, |view, cx| view.open_card_author(cx));
        assert_eq!(spaces.borrow().as_slice(), &[42]);

        view.update(cx, |view, cx| view.open_card(false, cx));
        assert_eq!(videos.borrow().as_slice(), &["BV0003"]);

        view.update(cx, |view, cx| view.step_card(CardMotion::Up, cx));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Owner));
        });
        view.update(cx, |view, cx| view.open_card(false, cx));
        assert_eq!(spaces.borrow().as_slice(), &[42, 42]);
        assert_eq!(videos.borrow().as_slice(), &["BV0003"]);

        view.update(cx, |view, cx| view.open_card_author(cx));
        assert_eq!(spaces.borrow().as_slice(), &[42, 42, 42]);

        view.update(cx, |view, cx| {
            view.step_card(CardMotion::Down, cx);
            view.step_card(CardMotion::Down, cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, None);
            assert_eq!(view.cards.index(), Some(0));
        });
        view.update(cx, |view, cx| view.open_card_author(cx));
        assert_eq!(spaces.borrow().as_slice(), &[42, 42, 42, 1000]);

        view.update(cx, |view, cx| view.add_card_to_playlist(cx));
        assert_eq!(queued.borrow().as_slice(), &["BV0000"]);

        view.update(cx, |view, cx| {
            view.step_card(CardMotion::Up, cx);
            view.step_card(CardMotion::Up, cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(view.header_focus, Some(HeaderFocus::Owner));
        });
        view.update(cx, |view, cx| view.add_card_to_playlist(cx));
        assert_eq!(queued.borrow().as_slice(), &["BV0000"]);

        view.update(cx, |view, cx| view.step_card(CardMotion::Down, cx));
        view.update(cx, |view, cx| view.add_card_to_playlist(cx));
        assert_eq!(queued.borrow().as_slice(), &["BV0000", "BV0000"]);

        fn draw(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle) {
            cx.update_window(window, |_, window, cx| {
                window.draw(cx).clear(cx);
            })
            .expect("draw search view");
        }
    }

    #[test]
    fn clamps_a_stale_preview_focus_to_the_current_row() {
        use HeaderFocus::{Owner, Preview};
        use HeaderStep::{Focus, Result};

        assert_eq!(
            step_header(Preview(8), CardMotion::Left, 3, 20, 3),
            Some(Focus(Preview(1)))
        );
        assert_eq!(
            step_header(Preview(8), CardMotion::Down, 3, 20, 3),
            Some(Result(2))
        );
        assert_eq!(step_header(Preview(8), CardMotion::Right, 3, 20, 3), None);
        assert_eq!(
            step_header(Preview(8), CardMotion::Up, 3, 20, 3),
            Some(Focus(Owner))
        );
    }
}

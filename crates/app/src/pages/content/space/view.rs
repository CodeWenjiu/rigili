rigili_macro::mod_prv!(collections, dynamics, profile, videos);

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::api::space::SpaceVideoOrder;
use rigili_bilibili::{Client, DynamicItem, SeasonMeta, SeriesMeta, SpaceProfile};

use rigili_core::client;

use rigili_core::{OpenSpace, OpenVideo, PlaylistVideo, Refresh};

use super::comment;
use self::collections::CollectionState;
use crate::shared::browse::filter;
use crate::shared::browse::grid::{CardGrid, FolderCards, VideoCard, VideoCards};
use crate::shared::browse::paging::Paged;
use crate::shared::browse::selection::{CardCursor, CardNav};
use crate::shared::ui::scroll;
use crate::shared::ui::tabs::{TabNav, TabStrip};

#[derive(Clone, Copy)]
pub(crate) struct CloseSpace;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SpaceTab {
    Dynamics,
    #[default]
    Videos,
    Collections,
}

impl SpaceTab {
    const ALL: [Self; 3] = [Self::Dynamics, Self::Videos, Self::Collections];

    fn label(self) -> &'static str {
        match self {
            Self::Dynamics => "动态",
            Self::Videos => "投稿",
            Self::Collections => "合集和系列",
        }
    }
}

pub struct SpaceView {
    client: Option<Arc<Client>>,
    mid: Option<u64>,
    name: String,
    tab: SpaceTab,
    profile: Option<SpaceProfile>,
    profile_loading: bool,
    profile_error: Option<String>,
    followed: bool,
    follow_pending: bool,
    expanded_comments: Option<String>,
    comment_views: HashMap<String, Entity<comment::CommentsView>>,
    comment_trigger_key: Option<String>,
    comments_focus: FocusHandle,
    comment_trigger_focus: FocusHandle,
    dynamics: Paged<DynamicItem, String>,
    space_videos: Paged<VideoCard, VideoMeta>,
    space_order: SpaceVideoOrder,
    collections: CollectionsState,
    collection: CollectionState,
    dynamics_scroll: scroll::ScrollArea,
    collections_scroll: scroll::ScrollArea,
    list_width: Pixels,
    search: filter::Search<SpaceView>,
    cards: CardCursor,
}

impl EventEmitter<OpenVideo> for SpaceView {}
impl EventEmitter<OpenSpace> for SpaceView {}
impl EventEmitter<PlaylistVideo> for SpaceView {}
impl EventEmitter<CloseSpace> for SpaceView {}

impl crate::shared::browse::list::ListWidth for SpaceView {
    fn list_width(&self) -> Pixels {
        self.list_width
    }

    fn set_list_width(&mut self, width: Pixels) {
        self.list_width = width;
    }
}

impl SpaceView {
    pub fn new(card_focus: FocusHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = filter::Search::new(window, cx, "搜索动态、投稿、合集", |this, cx| {
            this.submit_search(cx)
        });
        let cards = CardCursor::new(card_focus);
        cards.observe(window, cx);
        let comments_focus = cx.focus_handle();
        let comment_trigger_focus = cx.focus_handle();
        let view = Self {
            client: None,
            mid: None,
            name: String::new(),
            tab: SpaceTab::default(),
            profile: None,
            profile_loading: false,
            profile_error: None,
            followed: false,
            follow_pending: false,
            expanded_comments: None,
            comment_views: HashMap::new(),
            comment_trigger_key: None,
            comments_focus,
            comment_trigger_focus,
            dynamics: Paged::new(),
            space_videos: Paged::new(),
            space_order: SpaceVideoOrder::default(),
            collections: CollectionsState::new(),
            collection: CollectionState::new(),
            dynamics_scroll: scroll::ScrollArea::new(),
            collections_scroll: scroll::ScrollArea::new(),
            list_width: px(0.),
            search,
            cards,
        };
        let weak = cx.entity().downgrade();
        {
            let weak = weak.clone();
            view.space_videos.scroll.set_scroll_handler(move |event, _, cx| {
                let _ = weak.update(cx, |this, cx| this.on_space_videos_scroll(event, cx));
            });
        }
        view.collection.videos.scroll.set_scroll_handler(move |event, _, cx| {
            let _ = weak.update(cx, |this, cx| this.on_collection_scroll(event, cx));
        });
        view
    }

    pub(crate) fn open(
        &mut self,
        mid: u64,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mid = Some(mid);
        self.name = name;
        self.tab = SpaceTab::default();
        self.profile = None;
        self.profile_loading = false;
        self.profile_error = None;
        self.followed = false;
        self.follow_pending = false;
        self.expanded_comments = None;
        self.comment_views.clear();
        self.comment_trigger_key = None;
        self.dynamics = Paged::new();
        self.space_videos = Paged::new();
        self.space_order = SpaceVideoOrder::default();
        self.collections = CollectionsState::new();
        self.collection = CollectionState::new();
        self.list_width = px(0.);
        self.cards.clear();
        self.search.clear(window, cx);
        self.load_profile(cx);
        self.load_if_needed(cx);
        cx.notify();
    }

    fn cached_client(&mut self, cx: &mut Context<Self>) -> Result<Arc<Client>, String> {
        client::cached(&mut self.client, cx)
    }

    fn load_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.mid.is_none() {
            return;
        }
        match self.tab {
            SpaceTab::Dynamics if self.dynamics.needs_first_load() => {
                self.load_dynamics(cx);
            }
            SpaceTab::Videos if self.space_videos.needs_first_load() => {
                self.load_space_videos(cx);
            }
            SpaceTab::Collections
                if !self.collections.loaded
                    && !self.collections.loading
                    && self.collections.error.is_none() =>
            {
                self.load_collections(true, cx);
            }
            _ => {}
        }
    }

    fn reload_tab(&mut self, cx: &mut Context<Self>) {
        self.cards.clear();
        if self.collection.route.is_some() {
            self.load_collection(cx);
            return;
        }
        match self.tab {
            SpaceTab::Dynamics => self.load_dynamics(cx),
            SpaceTab::Videos => self.load_space_videos(cx),
            SpaceTab::Collections => self.load_collections(true, cx),
        }
    }

    fn show_tab(&mut self, tab: SpaceTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.reset_collection();
        self.tab = tab;
        self.cards.clear();
        self.load_if_needed(cx);
        cx.notify();
    }

    fn submit_search(&mut self, cx: &mut Context<Self>) {
        if !self.search.submit(cx) {
            return;
        }
        self.expanded_comments = None;
        self.comment_trigger_key = None;
        self.reset_collection();
        self.cards.clear();
        if self.tab == SpaceTab::Videos {
            self.load_space_videos(cx);
        } else {
            self.space_videos = Paged::new();
            self.space_order = SpaceVideoOrder::default();
            self.load_if_needed(cx);
            cx.notify();
        }
    }

    pub(crate) fn search_field(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.search.field(cx)
    }

    pub(crate) fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.focus(window, cx);
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .child(
                TabStrip::new("space-tab")
                    .gap(px(16.))
                    .padding_x(px(8.))
                    .render_nav(self, cx, SpaceTab::label, |_| None),
            )
            .into_any_element()
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.collection.route.is_some() {
            return self.render_collection_detail(window, cx);
        }
        match self.tab {
            SpaceTab::Dynamics => self.render_dynamics(cx),
            SpaceTab::Videos => self.render_space_videos_content(window, cx),
            SpaceTab::Collections => self.render_collections(window, cx),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VideoMeta {
    pub(crate) page: u32,
    pub(crate) total: u64,
}

struct CollectionsState {
    seasons: Vec<SeasonMeta>,
    series: Vec<SeriesMeta>,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    generation: u64,
}

impl CollectionsState {
    fn new() -> Self {
        Self {
            seasons: Vec::new(),
            series: Vec::new(),
            loading: false,
            loaded: false,
            error: None,
            generation: 0,
        }
    }

    fn reset(&mut self) -> u64 {
        self.generation += 1;
        self.seasons.clear();
        self.series.clear();
        self.loading = true;
        self.loaded = false;
        self.error = None;
        self.generation
    }
}

impl TabNav for SpaceView {
    type Tab = SpaceTab;

    const TABS: &'static [SpaceTab] = &SpaceTab::ALL;

    fn active_tab(&self) -> SpaceTab {
        self.tab
    }

    fn select_tab(&mut self, tab: SpaceTab, cx: &mut Context<Self>) {
        self.show_tab(tab, cx);
    }
}

impl CardNav for SpaceView {
    fn cards(&self) -> &CardCursor {
        &self.cards
    }

    fn cards_mut(&mut self) -> &mut CardCursor {
        &mut self.cards
    }

    fn card_count(&self) -> usize {
        if self.collection.route.is_some() {
            return self.collection.videos.items.len();
        }
        match self.tab {
            SpaceTab::Videos => self.space_videos.items.len(),
            SpaceTab::Collections => {
                let (seasons, series) = self.filtered_collections();
                seasons.len() + series.len()
            }
            SpaceTab::Dynamics => 0,
        }
    }

    fn card_columns(&self) -> usize {
        if self.collection.route.is_some() || self.tab != SpaceTab::Collections {
            VideoCards::columns(self.list_width)
        } else {
            FolderCards::columns(self.list_width)
        }
    }

    fn reveal_card(&self, index: usize) {
        if self.collection.route.is_some() {
            let columns = VideoCards::columns(self.list_width).max(1);
            self.collection.videos.scroll.reveal_item(index / columns);
        } else if self.tab == SpaceTab::Collections {
            self.reveal_collection(index);
        } else {
            let columns = VideoCards::columns(self.list_width).max(1);
            self.space_videos.scroll.reveal_item(index / columns);
        }
    }

    fn open_card(&mut self, new_tab: bool, cx: &mut Context<Self>) {
        let Some(index) = self.cards.index() else {
            return;
        };
        if self.collection.route.is_some() {
            let Some(card) = self.collection.videos.items.get(index) else {
                return;
            };
            let mut open = card.open();
            open.new_tab = new_tab;
            cx.emit(open);
            return;
        }
        if self.tab == SpaceTab::Collections {
            self.open_collection(index, cx);
            return;
        }
        let Some(card) = self.space_videos.items.get(index) else {
            return;
        };
        let mut open = card.open();
        open.new_tab = new_tab;
        cx.emit(open);
    }

    fn open_card_author(&mut self, cx: &mut Context<Self>) {
        if self.collection.route.is_some() || self.tab != SpaceTab::Videos {
            return;
        }
        let Some(index) = self.cards.index() else {
            return;
        };
        let Some(card) = self.space_videos.items.get(index) else {
            return;
        };
        let Some(mid) = card.author_mid() else {
            return;
        };
        cx.emit(OpenSpace {
            mid,
            name: card.author().to_owned(),
        });
    }

    fn add_card_to_playlist(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.cards.index() else {
            return;
        };
        if self.collection.route.is_some() {
            if let Some(card) = self.collection.videos.items.get(index) {
                cx.emit(PlaylistVideo::from_card(card));
            }
            return;
        }
        if self.tab != SpaceTab::Videos {
            return;
        }
        let Some(card) = self.space_videos.items.get(index) else {
            return;
        };
        cx.emit(PlaylistVideo::from_card(card));
    }
}

impl Refresh for SpaceView {
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_profile(cx);
        self.reload_tab(cx);
    }

    fn can_refresh(&self) -> bool {
        self.mid.is_some()
    }
}

impl Render for SpaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.mid.is_none() {
            return div().size_full().into_any_element();
        }

        let background = cx.theme().background;
        let foreground = cx.theme().foreground;
        let profile = self.render_profile(cx);
        let collection_open = self.collection.route.is_some();
        let tabs = (!collection_open).then(|| self.render_tabs(cx));
        let toolbar =
            (self.tab == SpaceTab::Videos && !collection_open).then(|| self.render_toolbar(cx));

        v_flex()
            .size_full()
            .gap_4()
            .px_6()
            .pt_6()
            .pb_6()
            .bg(background)
            .text_color(foreground)
            .child(profile)
            .when_some(tabs, |this, tabs| this.child(tabs))
            .when_some(toolbar, |this, toolbar| this.child(toolbar))
            .child(self.render_body(window, cx))
            .into_any_element()
    }
}

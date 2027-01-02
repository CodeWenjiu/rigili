use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use cpui::{
    Bitmap, Color, CursorIcon, IconName, Rect, Response, ScrollMetrics, Shortcut, Spring, Ui,
};
use rigili_bilibili::Client;

use crate::covers::Covers;
use crate::feed::{self, Card, CardOverlay, CardRow, Cursor, Feed, Page, SearchTab};
use crate::preview::{Preview, Slot};
use crate::search::{self, Feature};
use crate::tooltip::Hint;
use crate::watch_later::{Button as LaterButton, WatchLater};
use crate::{Action, Target, request::Action as RequestAction};

const MIN_COVER: f32 = 176.0;
const WIDE_MIN_COVER: f32 = 200.0;
const COLUMN_GAP: f32 = 14.0;
const ROW_GAP: f32 = 16.0;
const BODY_GAP: f32 = 8.0;
const TITLE_LINE: f32 = 19.0;
const META_LINE: f32 = 16.0;
const COVER_RADIUS: f32 = 6.0;
const PINK: Color = Color::hex(0xfb7299);
const MAX_EMPTY_PAGES: u8 = 2;
const SCROLL_SETTLE: Duration = Duration::from_millis(120);
const RECOMMEND_SCROLL_MULTIPLIER: f32 = 1.25;
static NEXT_GRID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Grid {
    id: u64,
    feed: Feed,
    space_total: Option<u64>,
    items: Vec<Card>,
    filter: Option<Filter>,
    seen: HashSet<CardId>,
    next: Option<Cursor>,
    page: RequestAction<Result<feed::Fetched, String>>,
    history_refresh: HistoryRefresh,
    error: Option<String>,
    empty_pages: u8,
    position: Position,
    selection: Selection,
    preview: Preview,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryRefresh {
    Idle,
    Queued,
    Pending,
}

struct Filter {
    text: String,
    needle: String,
    indices: Vec<usize>,
}

impl Filter {
    fn extend(&mut self, feed: &Feed, items: &[Card], start: usize) {
        let needle = self.needle.as_str();
        self.indices.extend((start..items.len()).filter(|&index| {
            let card = &items[index];
            if card.title.to_lowercase().contains(needle)
                || matches!(card.row.as_deref(), Some(CardRow::Dynamic(post)) if post.matches(needle)) {
                return true;
            }
            let author = match feed {
                Feed::CollectedFolders => card.subtitle.rsplit_once(" · ").map(|(name, _)| name),
                Feed::History | Feed::WatchLater | Feed::Dynamics(_) => Some(
                    card.subtitle
                        .rsplit_once(" · ")
                        .map_or(card.subtitle.as_str(), |(name, _)| name),
                ),
                _ => None,
            };
            author.is_some_and(|name| name.to_lowercase().contains(needle))
        }));
    }
}

#[derive(Hash, PartialEq, Eq)]
enum CardId {
    Video(Box<str>),
    Live(u64),
    Season(u64),
    Space(u64),
    Folder(u64),
    UgcSeason(u64),
    Article(u64),
    Post(u64, u64),
    Dynamic(Box<str>),
}

impl CardId {
    fn of(feed: &Feed, card: &Card) -> Option<Self> {
        if let Some(CardRow::Dynamic(post)) = card.row.as_deref()
            && !post.id.is_empty()
        {
            return Some(Self::Dynamic(post.id.as_str().into()));
        }
        Some(match &card.target {
            Target::Video { bvid, .. } | Target::History { bvid, .. } => {
                Self::Video(bvid.as_str().into())
            }
            Target::Live(id) => Self::Live(*id),
            Target::Season(id) => Self::Season(*id),
            Target::Space(mid) if matches!(feed, Feed::Dynamics(_)) => {
                let mut hash = DefaultHasher::new();
                (&card.title, &card.subtitle, &card.cover).hash(&mut hash);
                Self::Post(*mid, hash.finish())
            }
            Target::Space(id) => Self::Space(*id),
            Target::Folder(id) => Self::Folder(*id),
            Target::UgcSeason(id) => Self::UgcSeason(*id),
            Target::Article(id) => Self::Article(*id),
            _ => return None,
        })
    }
}

impl Grid {
    pub(crate) fn new(feed: Feed) -> Self {
        Self {
            id: NEXT_GRID.fetch_add(1, Ordering::Relaxed),
            feed,
            space_total: None,
            items: Vec::new(),
            filter: None,
            seen: HashSet::new(),
            next: Some(Cursor::default()),
            page: RequestAction::default(),
            history_refresh: HistoryRefresh::Idle,
            error: None,
            empty_pages: 0,
            position: Position::default(),
            selection: Selection::default(),
            preview: Preview::default(),
        }
    }

    pub(crate) fn library_view<'a>(
        &'a mut self,
        viewer: Option<&'a rigili_bilibili::Nav>,
        interactive: bool,
    ) -> crate::library::View<'a> {
        crate::library::View {
            feed: &self.feed,
            viewer,
            total: self.space_total,
            keyword: if matches!(self.feed, Feed::Dynamics(_)) {
                self.filter
                    .as_ref()
                    .map_or("", |filter| filter.text.as_str())
            } else {
                self.feed.keyword()
            },
            interactive,
            scroll: &mut self.position.profile,
        }
    }

    pub(crate) fn reload(&mut self) {
        let mut fresh = Self::new(self.feed.clone());
        fresh.set_filter(self.filter());
        *self = fresh;
    }

    pub(crate) fn invalidate_history(&mut self, leaving: bool) {
        if self.feed != Feed::History {
            return;
        }
        if self.page.is_pending()
            && (self.history_refresh == HistoryRefresh::Pending || self.items.is_empty())
        {
            if !leaving {
                return;
            }
            self.page.cancel();
        }
        self.history_refresh = HistoryRefresh::Queued;
    }

    pub(crate) fn remove_later(&mut self, id: &str) {
        self.remove_card(|card| bvid(card) == Some(id));
    }

    pub(crate) fn remove_season(&mut self, id: u64) {
        self.remove_card(|card| card.target == Target::UgcSeason(id));
    }

    fn remove_card(&mut self, matches: impl Fn(&Card) -> bool) {
        if self.page.is_pending() || self.next.is_some() {
            self.reload();
            return;
        }
        let Some(removed) = self.items.iter().position(matches) else {
            return;
        };
        self.stop_preview();
        self.items.remove(removed);
        let displayed = if let Some(filter) = &mut self.filter {
            let displayed = filter.indices.binary_search(&removed).ok();
            filter.indices.retain_mut(|i| {
                if *i == removed {
                    return false;
                }
                *i -= usize::from(*i > removed);
                true
            });
            displayed
        } else {
            Some(removed)
        };
        if let Some(removed) = displayed {
            self.id = NEXT_GRID.fetch_add(1, Ordering::Relaxed);
            let len = self.displayed_len();
            if len == 0 {
                self.selection = Selection::default();
                self.position = Position::default();
            } else if let Some(index) = &mut self.selection.index {
                *index = (*index - usize::from(*index > removed)).min(len - 1);
                self.selection.column = *index % self.position.columns.max(1);
            }
        }
    }

    pub(crate) fn folder(&self, target: &Target) -> Option<feed::Folder> {
        let title = self
            .items
            .iter()
            .find(|card| &card.target == target)?
            .title
            .clone();
        Some(match *target {
            Target::UgcSeason(id) => feed::Folder::UgcSeason { id, title },
            Target::Folder(id) => feed::Folder::Named {
                id,
                title,
                collected: matches!(self.feed, Feed::CollectedFolders),
            },
            _ => return None,
        })
    }

    pub(crate) fn feed(&self) -> &Feed {
        &self.feed
    }

    pub(crate) fn filter(&self) -> &str {
        self.filter
            .as_ref()
            .map_or("", |filter| filter.text.as_str())
    }

    pub(crate) fn set_filter(&mut self, text: &str) {
        let text = text.trim();
        if self.filter() == text {
            return;
        }
        self.filter = (!text.is_empty()).then(|| {
            let mut filter = Filter {
                text: text.to_owned(),
                needle: text.to_lowercase(),
                indices: Vec::new(),
            };
            filter.extend(&self.feed, &self.items, 0);
            filter
        });
        self.stop_preview();
        self.selection = Selection::default();
        self.position = Position::default();
        // A new list key also drops CPUI's old scroll offset, hover and pending clicks.
        self.id = NEXT_GRID.fetch_add(1, Ordering::Relaxed);
    }

    fn displayed_len(&self) -> usize {
        self.filter
            .as_ref()
            .map_or(self.items.len(), |filter| filter.indices.len())
    }

    fn item_index(&self, displayed: usize) -> usize {
        self.filter
            .as_ref()
            .map_or(displayed, |filter| filter.indices[displayed])
    }

    pub(crate) fn exit_selection(&mut self) -> bool {
        std::mem::take(&mut self.selection.active)
    }

    pub(crate) fn stop_preview(&mut self) {
        self.preview.stop();
    }

    pub(crate) fn scrolling(&self, ui: &Ui<'_>) -> bool {
        ui.elapsed() < self.position.scrolling_until
    }

    fn finish(&mut self, result: Result<Page, String>) {
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        let before = self.items.len();
        for card in page.items {
            if CardId::of(&self.feed, &card).is_none_or(|id| self.seen.insert(id)) {
                self.items.push(card);
            }
        }
        if let Some(filter) = &mut self.filter {
            filter.extend(&self.feed, &self.items, before);
        }
        self.next = page.next;
        if self.next.is_none() {
            self.seen = HashSet::new();
        }
        self.empty_pages = if before == self.items.len() && self.next.is_some() {
            self.empty_pages.saturating_add(1)
        } else {
            0
        };
    }

    fn history_tail(&self, page: &Page) -> Option<usize> {
        page.next.as_ref()?;
        let last = bvid(page.items.last()?)?;
        let len = page.items.len();
        let end = self
            .items
            .iter()
            .take(len)
            .position(|card| bvid(card) == Some(last))?
            + 1;
        let overlap = &page.items[len - end..];
        if end < self.items.len()
            && overlap
                .iter()
                .map(bvid)
                .eq(self.items[..end].iter().map(bvid))
        {
            return Some(end);
        }
        if len >= self.items.len() {
            return None;
        }
        let mut ids: HashSet<_> = page.items.iter().filter_map(bvid).collect();
        self.items[..len]
            .iter()
            .all(|card| bvid(card).is_some_and(|id| ids.remove(id)))
            .then_some(len)
    }

    fn finish_history_refresh(&mut self, result: Result<Page, String>) {
        self.history_refresh = HistoryRefresh::Idle;
        let mut page = match result {
            Ok(page) => page,
            Err(error) => {
                if self.items.is_empty() {
                    self.next = Some(Cursor::default());
                    self.error = Some(error);
                }
                return;
            }
        };
        self.error = None;
        self.empty_pages = 0;
        let tail = self.history_tail(&page);
        if tail.is_some_and(|end| self.items[..end] == page.items)
            || (self.items == page.items && self.next == page.next)
        {
            return;
        }
        let anchor = |index: usize| {
            (index < self.displayed_len())
                .then(|| &self.items[self.item_index(index)])
                .and_then(bvid)
                .map(str::to_owned)
        };
        let selected = self.selection.index.and_then(anchor);
        let top = anchor(self.position.first);
        if let Some(start) = tail {
            page.items.extend(self.items.drain(start..));
            page.next = self.next.take();
        }
        let mut fresh = Self::new(Feed::History);
        fresh.set_filter(self.filter());
        fresh.finish(Ok(page));
        let len = fresh.displayed_len();
        if len > 0 {
            let locate = |id: String| {
                (0..len).find(|&i| bvid(&fresh.items[fresh.item_index(i)]) == Some(&id))
            };
            let mut position = std::mem::take(&mut self.position);
            let columns = position.columns.max(1);
            if position.first > 0 {
                if let Some(first) = top.and_then(locate) {
                    position.first = first / columns * columns;
                } else {
                    position = Position::default();
                }
            }
            if let Some(index) = selected.and_then(locate) {
                fresh.selection = Selection {
                    active: self.selection.active,
                    index: Some(index),
                    column: index % columns,
                    header: None,
                };
            }
            fresh.position = position;
        }
        *self = fresh;
    }

    fn auto_load(&self) -> bool {
        self.filter.is_none() || (self.items.is_empty() && self.empty_pages == 0)
    }

    fn request_cursor(&mut self, retry: bool) -> Option<Cursor> {
        if self.page.is_pending() {
            return None;
        }
        if self.history_refresh == HistoryRefresh::Queued {
            self.history_refresh = HistoryRefresh::Pending;
            return Some(Cursor::default());
        }
        if !retry && !self.auto_load() {
            return None;
        }
        if retry {
            self.error = None;
            self.empty_pages = 0;
            if self.filter.is_none() && self.items.is_empty() && self.next.is_none() {
                self.next = Some(Cursor::default());
            }
        }
        if self.error.is_some() || self.empty_pages >= MAX_EMPTY_PAGES {
            return None;
        }
        self.next.clone()
    }

    fn load(&mut self, ui: &Ui<'_>, client: &Arc<Client>, retry: bool) {
        let Some(cursor) = self.request_cursor(retry) else {
            return;
        };
        let feed = self.feed.clone();
        self.page.request(ui, client, |client| async move {
            feed::fetch(&client, &feed, cursor).await
        });
    }

    pub(crate) fn poll(
        &mut self,
        ui: &mut Ui<'_>,
        later: &mut WatchLater,
        subscriptions: &mut crate::subscriptions::Subscriptions,
    ) {
        if let Some(result) = self.page.poll() {
            let page = result.map(|batch| {
                if self.space_total != batch.space_total {
                    self.space_total = batch.space_total;
                    ui.request_repaint();
                }
                if let Some(items) = batch.watch_later {
                    later.replace(items);
                    ui.waker().wake();
                }
                batch.page
            });
            let collected = page.is_ok() && matches!(self.feed, Feed::CollectedFolders);
            let before = self.items.len();
            if self.history_refresh == HistoryRefresh::Pending {
                self.finish_history_refresh(page);
            } else {
                self.finish(page);
            }
            if collected {
                let ids = |card: &Card| match card.target {
                    Target::UgcSeason(id) => Some(id),
                    _ => None,
                };
                if self.next.is_none() {
                    subscriptions.replace(self.items.iter().filter_map(ids));
                } else {
                    for id in self.items[before..].iter().filter_map(ids) {
                        subscriptions.remember(id, true);
                    }
                }
                ui.waker().wake();
            }
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
        later: &WatchLater,
        feature: Option<&Feature>,
        interactive: bool,
    ) -> Option<Action> {
        let interaction = self.show(ui, covers, later, feature, interactive);
        if let Some((slot, pixels)) = interaction.hovered
            && let Some(card) = match slot {
                Slot::Item(index) => self.items.get(index),
                Slot::Upload { index, .. } => feature.and_then(|f| f.uploads.get(index)),
            }
            && card.target.video_ids().is_some()
        {
            self.preview.hover(ui, client, slot, &card.target, pixels);
        } else if self.preview.stop() {
            ui.request_repaint();
        }
        if self.feed == Feed::History && !ui.window_focused() {
            self.invalidate_history(true);
        } else if interactive
            && (self.history_refresh == HistoryRefresh::Queued || interaction.near_end)
        {
            self.load(ui, client, interaction.retry);
        }
        interaction.action
    }

    fn show(
        &mut self,
        ui: &mut Ui<'_>,
        covers: &mut Covers,
        later: &WatchLater,
        feature: Option<&Feature>,
        interactive: bool,
    ) -> Interaction {
        if !interactive {
            self.stop_preview();
        }
        let layout = Layout::for_feed(ui.available_width(), ui.theme().text_scale, &self.feed);
        ui.key(("feed-grid", self.id), |ui| {
            let mut interaction = Interaction::default();
            let len = self.displayed_len();
            if len == 0 && feature.is_none() {
                interaction.near_end = self.auto_load();
                if interaction.near_end
                    && self.next.is_some()
                    && self.error.is_none()
                    && self.empty_pages < MAX_EMPTY_PAGES
                {
                    layout.loading(ui);
                    return interaction;
                }
                interaction.retry = ui
                    .column()
                    .fill()
                    .center()
                    .gap(10)
                    .children(|ui| self.status(ui, interactive));
                interaction.near_end |= interaction.retry;
                return interaction;
            }

            let recommendations = matches!(self.feed, Feed::Recommend);
            let hovered = ui.local("hovered-card", || None::<(Slot, Hit)>);
            let mut frame = CardFrame {
                covers,
                later,
                interactive,
                scrolling: self.scrolling(ui),
                recommendations,
                hovered,
                next_hover: None,
                interaction,
            };
            let rows = len.div_ceil(layout.columns);
            let space = self.feed.space_mid().is_some();
            let header = usize::from(feature.is_some() || space);
            let count = usize::from(feature.is_some()) + rows + usize::from(self.next.is_some());
            let uploads = Layout::uploads(ui.available_width(), ui.theme().text_scale);
            let previews = feature.map(|f| f.uploads.len().min(uploads.columns));
            let mut profile = self.position.profile;
            let header_height = previews.map_or(profile.height(), |n| {
                uploads.feature_height(n == 0) + layout.style.row_gap
            });
            let visible = self.position.visible(layout, header_height);
            self.selection.constrain_header(previews);
            let combined = matches!(self.feed, Feed::Search(_, SearchTab::All, _));
            let dynamics = matches!(self.feed, Feed::Dynamics(_));
            let render = |ui: &mut Ui<'_>, row: usize| {
                if row == 0
                    && let Some(feature) = feature
                {
                    frame.feature(ui, &mut self.preview, feature, uploads, &self.selection);
                    return;
                }
                let row = row - usize::from(feature.is_some());
                if row == rows {
                    frame.interaction.near_end = dynamics && self.filter.is_none();
                    frame.interaction.retry = ui
                        .column()
                        .w_fill()
                        .h(layout.height)
                        .items_center()
                        .pt(12)
                        .gap(8)
                        .children(|ui| self.status(ui, interactive));
                    return;
                }
                let start = row * layout.columns;
                let end = (start + layout.columns).min(len);
                ui.row()
                    .w_fill()
                    .when(dynamics, |row| row.justify_center().pb(16))
                    .when(!dynamics, |row| row.h(layout.height))
                    .items_start()
                    .gap(layout.style.column_gap)
                    .children(|ui| {
                        for displayed in start..end {
                            let index = self.item_index(displayed);
                            let card = &self.items[index];
                            let selected = (self.selection.header.is_none()
                                && self.selection.index == Some(displayed))
                            .then_some(self.selection.active);
                            let footer_icon = match self.feed {
                                Feed::Search(_, SearchTab::All | SearchTab::Video, _) => {
                                    Some(IconName::Monitor)
                                }
                                Feed::Search(_, SearchTab::Bangumi | SearchTab::Film, _) => {
                                    Some(IconName::Film)
                                }
                                Feed::Search(_, SearchTab::Live, _) => Some(IconName::Video),
                                _ => None,
                            };
                            frame.draw(
                                ui,
                                &mut self.preview,
                                layout,
                                Cell {
                                    slot: Slot::Item(index),
                                    card,
                                    selected,
                                    footer_icon,
                                    profile: matches!(self.feed, Feed::Following),
                                    visible: visible.contains(&row),
                                },
                            );
                        }
                    });
            };
            let list = if space {
                let list = profile.list(ui, count, layout.height, |row| row, render);
                self.position.profile = profile;
                list
            } else if combined {
                ui.list(count)
                    .fill()
                    .estimated_row_height(layout.height)
                    .row_key(|row| row.checked_sub(header))
                    .show(render)
            } else if recommendations {
                let theme = ui
                    .theme()
                    .with_motion_effect(cpui::MotionEffect::Feedback, false);
                ui.with_theme(theme, |ui| {
                    ui.list(count)
                        .fill()
                        .scrollbar(cpui::Scrollbar::Scroll)
                        .row_height(layout.height)
                        .show(render)
                })
            } else {
                ui.list(count).fill().row_height(layout.height).show(render)
            };
            frame.covers.load_visible_gifs(ui, &list);
            let CardFrame {
                mut interaction,
                mut next_hover,
                ..
            } = frame;
            if self.position.columns != layout.columns
                && let Some(index) = self.selection.index
            {
                self.selection.column = index % layout.columns;
            }
            let previous = (self.position.first, self.position.within);
            self.position
                .update(ui, &list, layout, interactive, header, recommendations);
            if recommendations && previous != (self.position.first, self.position.within) {
                self.position.scrolling_until = ui.elapsed() + SCROLL_SETTLE;
            }
            let scrolling = self.scrolling(ui);
            if scrolling {
                ui.request_repaint_after(self.position.scrolling_until - ui.elapsed());
                interaction.hovered = None;
            }
            if scrolling || interaction.menu_open || !ui.window_focused() {
                next_hover = None;
            }
            if hovered != next_hover {
                ui.local_mut("hovered-card", || None, |hover| *hover = next_hover);
                ui.request_repaint();
            }
            let current = self.position.visible(layout, header_height);
            if current != visible {
                ui.request_repaint();
            }
            let scrolled = self.position.first > 0 || self.position.within > 0.;
            let ahead = if recommendations && scrolled { 2 } else { 0 };
            interaction.near_end |= interaction.retry
                || len == 0
                || (self.filter.is_none()
                    && self.position.viewport > 0.0
                    && current.end >= rows.saturating_sub(ahead));
            if interactive && !interaction.menu_open && interaction.action.is_none() {
                interaction.action = self.keyboard(ui, &list, layout.columns, feature, previews);
            }
            if interaction.menu_open || interaction.action.is_some() || !ui.window_focused() {
                interaction.hovered = None;
            }
            interaction
        })
    }

    fn status(&self, ui: &mut Ui<'_>, interactive: bool) -> bool {
        let label = if let Some(error) = &self.error {
            let (_, message) = ui.column().min_w(0).children_with_response(|ui| {
                ui.text(error).muted().truncate();
            });
            if interactive {
                message.hint(ui, error);
            }
            "重试"
        } else if self.filter.is_some() && !self.page.is_pending() {
            if self.displayed_len() == 0 {
                ui.text("已加载的内容中没有匹配项").muted();
            }
            if self.next.is_none() {
                return false;
            }
            "继续加载"
        } else if self.next.is_none() {
            ui.text(match &self.feed {
                Feed::SpaceSearch(_, _, query) if !query.is_empty() => "未找到匹配的投稿",
                Feed::Space(_) | Feed::SpaceSearch(..) => "暂无投稿",
                Feed::Dynamics(_) => "暂无动态",
                _ => "暂无内容",
            })
            .muted();
            "重新加载"
        } else if self.empty_pages >= MAX_EMPTY_PAGES {
            ui.text("这几页没有新内容").muted();
            "继续加载"
        } else {
            ui.text("正在加载…").muted();
            return false;
        };
        ui.button(label).outline().disabled(!interactive).clicked()
    }

    fn keyboard(
        &mut self,
        ui: &mut Ui<'_>,
        list: &Response,
        columns: usize,
        feature: Option<&Feature>,
        previews: Option<usize>,
    ) -> Option<Action> {
        for key in ['i', 'h', 'j', 'k', 'l'] {
            if ui.shortcut_pressed(Shortcut::new(key)) {
                let count = self.displayed_len();
                self.selection
                    .move_focus(key, &self.position, count, columns, previews);
                if self.selection.active {
                    if self.selection.header.is_some() {
                        ui.scroll_to_row(list, 0);
                    } else if let Some(index) = self.selection.index {
                        let header = feature.is_some() || self.feed.space_mid().is_some();
                        ui.scroll_to_row(list, index / columns + usize::from(header));
                    }
                }
                ui.request_repaint();
                return None;
            }
        }
        if !self.selection.active {
            return None;
        }
        let card = match self.selection.header {
            Some(HeaderFocus::Owner) => &feature?.owner,
            Some(HeaderFocus::Upload(index)) => feature?.uploads.get(index)?,
            None => self.items.get(self.item_index(self.selection.index?))?,
        };
        if ui.shortcut_pressed(Shortcut::new('o').shift()) {
            Some(Action::NewTab(card.target.clone()))
        } else if ui.shortcut_pressed(Shortcut::new('o')) {
            Some(Action::Open(card.target.clone()))
        } else if ui.shortcut_pressed(Shortcut::new('a')) {
            card.author.map(|mid| Action::Open(Target::Space(mid)))
        } else if ui.shortcut_pressed(Shortcut::new('n')) {
            queue(card)
        } else if let Target::UgcSeason(id) = card.target
            && ui.shortcut_pressed(Shortcut::new('z'))
        {
            Some(Action::SeasonFavorite(id, false))
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Interaction {
    action: Option<Action>,
    hovered: Option<(Slot, u32)>,
    menu_open: bool,
    near_end: bool,
    retry: bool,
}

impl Interaction {
    fn handle(
        &mut self,
        ui: &mut Ui<'_>,
        card: &Card,
        response: Response,
        mut input: CardInput,
        later: LaterButton,
    ) {
        input.observe(Hit::Body, &response);
        if let Some(hit) = input.middle_clicked.or(input.clicked) {
            let target = if hit == Hit::Meta
                && card.target.video_ids().is_some()
                && let Some(mid) = card.author
            {
                Target::Space(mid)
            } else {
                card.target.clone()
            };
            self.action = if input.middle_clicked.is_some() {
                Some(Action::NewTab(target))
            } else if hit == Hit::Later {
                bvid(card)
                    .filter(|_| !later.busy())
                    .map(|id| Action::Later(id.to_owned()))
            } else {
                Some(Action::Open(target))
            };
        }
        if let Some(choice) = crate::back::context_menu(ui, &response, |ui| menu(ui, card, later)) {
            self.menu_open = true;
            self.action = choice;
        }
    }
}

fn bvid(card: &Card) -> Option<&str> {
    let (bvid, _) = card.target.video_ids()?;
    (bvid.starts_with("BV") && bvid.len() > 2).then_some(bvid)
}

fn queue(card: &Card) -> Option<Action> {
    bvid(card)?;
    Some(Action::Queue(card.title.clone(), card.target.clone()))
}

fn menu(ui: &mut Ui<'_>, card: &Card, later: LaterButton) -> Option<Action> {
    let mut action = None;
    if ui.menu_item("在新标签页打开").clicked() {
        action = Some(Action::NewTab(card.target.clone()));
    }
    if let Some(mid) = card.author
        && ui.menu_item("打开 UP 主空间").clicked()
    {
        action = Some(Action::Open(Target::Space(mid)));
    }
    if let Some(id) = bvid(card) {
        if ui.menu_item(later.label()).disabled(later.busy()).clicked() {
            action = Some(Action::Later(id.to_owned()));
        }
        if ui.menu_item("加入播放列表").clicked() {
            action = queue(card);
        }
    }
    if let Target::UgcSeason(id) = card.target
        && ui.menu_item("取消收藏合集").clicked()
    {
        action = Some(Action::SeasonFavorite(id, false));
    }
    action
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hit {
    Cover,
    Later,
    Title,
    Meta,
    Body,
}

#[derive(Default)]
struct CardInput {
    hovered: Option<Hit>,
    clicked: Option<Hit>,
    middle_clicked: Option<Hit>,
}

impl CardInput {
    fn observe(&mut self, part: Hit, response: &Response) {
        if response.hovered() {
            self.hovered.get_or_insert(part);
        }
        if response.clicked() {
            self.clicked = Some(part);
        }
        if response.middle_clicked() {
            self.middle_clicked = Some(part);
        }
    }
}

struct Cell<'a> {
    slot: Slot,
    card: &'a Card,
    selected: Option<bool>,
    footer_icon: Option<IconName>,
    profile: bool,
    visible: bool,
}

struct CardFrame<'a> {
    covers: &'a mut Covers,
    later: &'a WatchLater,
    interactive: bool,
    scrolling: bool,
    recommendations: bool,
    hovered: Option<(Slot, Hit)>,
    next_hover: Option<(Slot, Hit)>,
    interaction: Interaction,
}

impl CardFrame<'_> {
    fn feature(
        &mut self,
        ui: &mut Ui<'_>,
        preview: &mut Preview,
        feature: &Feature,
        layout: Layout,
        selection: &Selection,
    ) {
        let t = ui.theme();
        let border = if selection.header == Some(HeaderFocus::Owner) {
            if selection.active {
                t.accent
            } else {
                t.accent.alpha(0.4)
            }
        } else {
            t.border
        };
        let empty = feature.uploads.is_empty();
        let height = layout.feature_height(empty);
        ui.column()
            .w_fill()
            .h(height + CardStyle::LARGE.row_gap)
            .pb(CardStyle::LARGE.row_gap)
            .children(|ui| {
                ui.column()
                    .w_fill()
                    .h(height)
                    .px(17)
                    .pt(17)
                    .pb(15)
                    .gap(16)
                    .rounded(6)
                    .border(1, border)
                    .children(|ui| {
                        let profile = feature.profile(ui, self.covers);
                        if !empty {
                            ui.row()
                                .w_fill()
                                .h(layout.height)
                                .gap(layout.style.column_gap)
                                .children(|ui| {
                                    for (index, card) in
                                        feature.uploads.iter().take(layout.columns).enumerate()
                                    {
                                        let mut hash = DefaultHasher::new();
                                        bvid(card).hash(&mut hash);
                                        let slot = Slot::Upload {
                                            index,
                                            video: hash.finish(),
                                        };
                                        self.draw(
                                            ui,
                                            preview,
                                            layout,
                                            Cell {
                                                slot,
                                                card,
                                                footer_icon: None,
                                                profile: false,
                                                visible: true,
                                                selected: (selection.header
                                                    == Some(HeaderFocus::Upload(index)))
                                                .then_some(selection.active),
                                            },
                                        );
                                    }
                                });
                        }
                        let more = feature.more(ui);
                        if self.interactive
                            && let Some(action) = profile.or(more)
                        {
                            self.interaction.action = Some(action);
                        }
                    });
            });
    }

    fn draw(&mut self, ui: &mut Ui<'_>, preview: &mut Preview, layout: Layout, cell: Cell<'_>) {
        let Cell {
            slot,
            card,
            selected,
            footer_icon,
            profile,
            visible,
        } = cell;
        ui.key((slot, self.interactive), |ui| {
            let later = bvid(card).map_or(LaterButton::Add, |id| self.later.button(id));
            if let Some(row) = card.row.as_deref() {
                let response = match row {
                    CardRow::Dynamic(post) => post.ui(ui, self.covers, card, selected),
                    _ => Some(search::row(
                        ui,
                        self.covers,
                        card,
                        layout.height - layout.style.row_gap,
                        selected,
                    )),
                };
                if self.interactive
                    && let Some(response) = response
                {
                    self.interaction
                        .handle(ui, card, response, CardInput::default(), later);
                }
                return;
            }
            let scale = ui.scale_factor() * ui.subtree_scale();
            let pixels = (layout.width * scale).ceil() as u32;
            let frame = preview.frame(ui, slot);
            let show_hover = self.interactive && !self.scrolling && !ui.input().touch;
            let hit = self.hovered.filter(|(i, _)| *i == slot).map(|(_, hit)| hit);
            let view = CardView {
                selected,
                later,
                profile,
                footer_icon,
                hit: hit.filter(|_| show_hover),
                interactive: show_hover,
                recommendation: self.recommendations,
                playing: frame.is_some(),
                bitmap: frame.or_else(|| {
                    if !visible {
                        return self
                            .recommendations
                            .then(|| self.covers.peek_thumbnail(&card.cover))
                            .flatten();
                    }
                    if profile {
                        self.covers.profile(ui, &card.cover, layout.avatar_size())
                    } else {
                        self.covers.get(ui, &card.cover, layout.cover_pixels(scale))
                    }
                }),
            };
            let (response, input) = layout.card(ui, card, view);
            if !self.interactive {
                return;
            }
            if let Some(part) = input.hovered {
                self.next_hover = Some((slot, part));
                if part == Hit::Cover && bvid(card).is_some() && !response.pressed() {
                    self.interaction.hovered = Some((slot, pixels));
                }
            }
            self.interaction.handle(ui, card, response, input, later);
        });
    }
}

struct CardView {
    selected: Option<bool>,
    later: LaterButton,
    profile: bool,
    interactive: bool,
    recommendation: bool,
    footer_icon: Option<IconName>,
    playing: bool,
    hit: Option<Hit>,
    bitmap: Option<Bitmap>,
}

const LATER_SIZE: f32 = 28.;
const INSET: f32 = 8.;

#[derive(Clone, Copy)]
struct CardStyle {
    column_gap: f32,
    row_gap: f32,
    title_size: f32,
    title_line: f32,
    title_lines: u32,
    meta_size: f32,
    meta_line: f32,
    meta_gap: f32,
    footer: bool,
}

impl CardStyle {
    const STANDARD: Self = Self {
        column_gap: COLUMN_GAP,
        row_gap: ROW_GAP,
        title_size: 13.,
        title_line: TITLE_LINE,
        title_lines: 2,
        meta_size: 11.,
        meta_line: META_LINE,
        meta_gap: BODY_GAP,
        footer: true,
    };

    const LARGE: Self = Self {
        column_gap: 16.,
        row_gap: 24.,
        title_size: 14.,
        title_line: 22.5,
        title_lines: 2,
        meta_size: 12.,
        meta_line: 18.,
        meta_gap: 4.,
        footer: true,
    };
}

#[derive(Clone, Copy)]
struct Layout {
    style: CardStyle,
    columns: usize,
    width: f32,
    cover_height: f32,
    title_height: f32,
    height: f32,
}

pub(crate) fn collection_layout(ui: &mut Ui<'_>, directory: bool) -> (usize, f32, f32) {
    let minimum = if directory { 260. } else { 200. };
    let layout = Layout::sized(
        ui.available_width(),
        ui.theme().text_scale,
        minimum,
        minimum,
        CardStyle::LARGE,
    );
    (layout.columns, layout.width, layout.height)
}

impl Layout {
    fn for_feed(available: f32, text_scale: f32, feed: &Feed) -> Self {
        match feed {
            Feed::Dynamics(_) => Self {
                style: CardStyle::LARGE,
                columns: 1,
                width: available.min(840.),
                cover_height: 90.,
                title_height: 45.,
                height: 224. * text_scale.max(1.),
            },
            Feed::Search(_, SearchTab::User | SearchTab::Article, _) => Self {
                style: CardStyle::LARGE,
                columns: 1,
                width: available,
                cover_height: 72.,
                title_height: 20.,
                height: 96. * text_scale.max(1.) + CardStyle::LARGE.row_gap,
            },
            _ if feed.is_mine() || feed.is_search() || feed.space_mid().is_some() => {
                Self::sized(available, text_scale, 200., 200., CardStyle::LARGE)
            }
            _ => Self::new(available, text_scale),
        }
    }

    fn uploads(available: f32, text_scale: f32) -> Self {
        Self::sized(
            (available - 34.).max(1.),
            text_scale,
            200.,
            200.,
            CardStyle {
                row_gap: 0.,
                title_lines: 1,
                title_line: 22.,
                meta_gap: 0.,
                footer: false,
                ..CardStyle::LARGE
            },
        )
    }

    fn new(available: f32, text_scale: f32) -> Self {
        Self::sized(
            available,
            text_scale,
            MIN_COVER,
            WIDE_MIN_COVER,
            CardStyle::STANDARD,
        )
    }

    fn sized(available: f32, text_scale: f32, minimum: f32, wide: f32, style: CardStyle) -> Self {
        let gap = style.column_gap;
        let count =
            |minimum: f32| ((available + gap) / (minimum * text_scale.max(1.) + gap)) as usize;
        let columns = count(minimum).clamp(1, 6).max(count(wide));
        let width = ((available - gap * (columns - 1) as f32) / columns as f32).max(1.0);
        let cover_height = (width * 9.0 / 16.0).max(1.0);
        let cover_height = if style.footer {
            cover_height.round()
        } else {
            cover_height
        };
        let title_height = (style.title_lines as f32 * style.title_line * text_scale).ceil();
        let height = cover_height
            + BODY_GAP
            + title_height
            + style.meta_gap
            + if style.footer {
                (style.meta_line * text_scale).ceil()
            } else {
                0.
            }
            + style.row_gap;
        Self {
            style,
            columns,
            width,
            cover_height,
            title_height,
            height,
        }
    }

    fn feature_height(self, empty: bool) -> f32 {
        let chrome = 2. * 16. + 64. + 16. + 28.;
        if empty {
            chrome
        } else {
            chrome + 16. + self.height
        }
    }

    fn avatar_size(self) -> f32 {
        self.cover_height.min(96.)
    }

    fn cover_pixels(self, scale: f32) -> u32 {
        // CPUI caches a second bitmap if either edge exceeds the drawn pixel bounds.
        let width = (self.width * scale) as u32;
        let height = (self.cover_height * scale) as u32;
        width.min((height * 16).div_ceil(9))
    }

    #[cfg(test)]
    fn title_range(self) -> std::ops::Range<f32> {
        let top = self.cover_height + BODY_GAP;
        top..top + self.title_height
    }

    fn title_overflows(self, ui: &Ui<'_>, title: &str) -> bool {
        let font = cpui::Font::ui(ui.theme().text_size(self.style.title_size));
        let measure = |line: &str| ui.font_system().measure(font, line.trim_end());
        let width = self.width + 0.5;
        let mut remaining = self.style.title_lines;
        for paragraph in title.trim_end().split('\n') {
            let mut line = paragraph;
            while !line.is_empty() && remaining > 1 && measure(line) > width {
                let Some((end, _)) = unicode_linebreak::linebreaks(line)
                    .take_while(|&(end, _)| measure(&line[..end]) <= width)
                    .last()
                else {
                    break;
                };
                line = &line[end..];
                remaining -= 1;
            }
            let needed = (measure(line) / width).ceil().max(1.) as u32;
            if needed > remaining {
                return true;
            }
            remaining -= needed;
        }
        false
    }

    fn loading(self, ui: &mut Ui<'_>) {
        ui.column()
            .fill()
            .overflow_hidden()
            .gap(self.style.row_gap)
            .children(|ui| {
                for _ in 0..2 {
                    ui.row()
                        .w_fill()
                        .h(self.height - self.style.row_gap)
                        .gap(self.style.column_gap)
                        .children(|ui| {
                            for _ in 0..self.columns {
                                ui.column().w(self.width).gap(BODY_GAP).children(|ui| {
                                    for (width, height) in [
                                        (self.width, self.cover_height),
                                        (self.width * 0.75, 16.),
                                        (self.width / 3., 12.),
                                    ] {
                                        ui.skeleton()
                                            .size(width, height)
                                            .rounded(COVER_RADIUS)
                                            .children(|_| {});
                                    }
                                });
                            }
                        });
                }
            });
    }

    fn card(self, ui: &mut Ui<'_>, card: &Card, view: CardView) -> (Response, CardInput) {
        let CardView {
            selected,
            later,
            profile,
            interactive,
            recommendation,
            footer_icon,
            playing,
            hit,
            bitmap,
        } = view;
        let title_color = if hit == Some(Hit::Title) {
            PINK
        } else {
            ui.theme().foreground
        };
        let mut input = CardInput::default();
        let (_, response) = ui
            .column()
            .size(self.width, self.height - self.style.row_gap)
            .gap(0)
            .children_with_response(|ui| {
                let (_, cover) = ui
                    .stack()
                    .size(self.width, self.cover_height)
                    .rounded(COVER_RADIUS)
                    .overflow_hidden()
                    // CPUI reuses scrolled pixels on shadowed cards with no floating controls.
                    .when(recommendation, |s| s.shadow_sm())
                    .bg_muted()
                    .children_with_response(|ui| {
                        if profile {
                            ui.column().fill().center().children(|ui| {
                                let avatar = ui.avatar(&card.title).size(self.avatar_size());
                                if let Some(bitmap) = &bitmap {
                                    avatar.image(bitmap);
                                }
                            });
                        } else if let Some(bitmap) = bitmap {
                            ui.image(&bitmap)
                                .size(self.width, self.cover_height)
                                .alt(&card.title);
                        } else if recommendation {
                            // Keep subsequent paint indices stable when this bitmap arrives.
                            ui.column().size(0, 0);
                        }
                        let over_cover = matches!(hit, Some(Hit::Cover | Hit::Later));
                        if over_cover && !playing && !profile {
                            ui.column()
                                .fill()
                                .center()
                                .bg(Color::hex(0).alpha(0.28))
                                .children(|ui| {
                                    if matches!(card.target, Target::Season(_) | Target::Live(_)) {
                                        ui.column()
                                            .size(40, 40)
                                            .rounded_full()
                                            .center()
                                            .bg(Color::hex(0xffffff).alpha(0.92))
                                            .children(|ui| {
                                                ui.icon(IconName::Play)
                                                    .size(18)
                                                    .text_color(Color::hex(0).alpha(0.72));
                                            });
                                    }
                                });
                        }
                        if let Some(overlay) = &card.overlay {
                            cover_overlay(ui, overlay, self);
                        }
                        if bvid(card).is_some() {
                            let button = later_button(ui, later, hit);
                            let part = if interactive { Hit::Later } else { Hit::Cover };
                            input.observe(part, &button);
                            if interactive && button.hovered() {
                                button.hint(ui, later.label());
                            }
                        }
                        if let Some(active) = selected {
                            let color = if active { PINK } else { PINK.alpha(0.4) };
                            ui.column()
                                .fill()
                                .rounded(COVER_RADIUS)
                                .border(1.5, color)
                                .children(|_| {});
                        }
                    });
                input.observe(Hit::Cover, &cover);
                let (_, title) = ui
                    .column()
                    .w_fill()
                    .h(self.title_height)
                    .mt(BODY_GAP)
                    .mb(self.style.meta_gap)
                    .overflow_hidden()
                    .children_with_response(|ui| {
                        let title = ui
                            .text(&card.title)
                            .w_fill()
                            .text_size(self.style.title_size)
                            .line_height(self.style.title_line)
                            .text_color(title_color)
                            .line_clamp(self.style.title_lines)
                            .response();
                        if hit == Some(Hit::Title) && self.title_overflows(ui, &card.title) {
                            title.hint(ui, &card.title);
                        }
                    });
                input.observe(Hit::Title, &title);
                if !self.style.footer || card.subtitle.is_empty() {
                    return;
                }
                let color = if hit == Some(Hit::Meta) {
                    PINK
                } else {
                    ui.theme().muted_foreground
                };
                let (_, meta) = ui
                    .row()
                    .fill()
                    .gap(4)
                    .items_center()
                    .text_color(color)
                    .children_with_response(|ui| {
                        if let Some(icon) = footer_icon {
                            if icon == IconName::Monitor {
                                ui.stack().size(12, 12).center().children(|ui| {
                                    ui.icon(IconName::Monitor).size(12);
                                    ui.icon(IconName::Play).size(5);
                                });
                            } else {
                                ui.icon(icon).size(12);
                            }
                        }
                        ui.text(&card.subtitle)
                            .w_fill()
                            .text_size(self.style.meta_size)
                            .line_height(self.style.meta_line)
                            .truncate();
                    });
                input.observe(Hit::Meta, &meta);
            });
        if interactive && response.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        (response, input)
    }
}

fn later_button(ui: &mut Ui<'_>, later: LaterButton, hit: Option<Hit>) -> Response {
    let visible = matches!(hit, Some(Hit::Cover | Hit::Later));
    ui.key("watch-later", |ui| {
        let (_, button) = ui
            .column()
            .absolute()
            .top(INSET)
            .right(INSET)
            .size(LATER_SIZE, LATER_SIZE)
            .rounded(COVER_RADIUS)
            .center()
            .when(visible, |button| button.bg(Color::hex(0).alpha(0.55)))
            .children_with_response(|ui| {
                if visible {
                    let color = if hit == Some(Hit::Later) || later == LaterButton::Remove {
                        PINK
                    } else {
                        Color::hex(0xffffff)
                    };
                    ui.icon(later.icon()).size(18).text_color(color);
                }
            });
        button
    })
}

fn cover_gradient(ui: &mut Ui<'_>, width: f32, height: f32) {
    // Binary fractions keep adjacent bands on the same pixel edge after scroll translation.
    let scale = ui.scale_factor() * ui.subtree_scale();
    let step = if scale <= 1. {
        1.
    } else if scale <= 2. {
        0.5
    } else {
        0.25
    };
    ui.row().w_fill().self_end().children(|ui| {
        ui.canvas(width, height).pointer_events_none().paint(|p| {
            for row in 0..(height / step).ceil() as u32 {
                let top = row as f32 * step;
                let band = step.min(height - top);
                let alpha = 0.75 * (top + band * 0.5) / height;
                p.rect(Rect::new(0., top, width, band), Color::hex(0).alpha(alpha));
            }
        });
    });
}

fn cover_overlay(ui: &mut Ui<'_>, overlay: &CardOverlay, layout: Layout) {
    if let Some(badge) = &overlay.badge {
        ui.row()
            .self_start()
            .justify_self_start()
            .pt(INSET)
            .pl(INSET)
            .children(|ui| {
                ui.row()
                    .bg(PINK)
                    .rounded(COVER_RADIUS)
                    .px(7)
                    .py(3)
                    .children(|ui| {
                        ui.text(badge)
                            .text_size(11)
                            .text_color(Color::hex(0xffffff))
                            .truncate();
                    });
            });
    }
    if overlay.leading.is_none() && overlay.secondary.is_none() && overlay.trailing.is_empty() {
        return;
    }
    const TOP: f32 = 14.;
    const BOTTOM: f32 = 4.;
    const ICON: f32 = 12.;
    let style = layout.style;
    let line = (style.meta_line * ui.theme().text_scale).max(ICON);
    cover_gradient(ui, layout.width, TOP + line + BOTTOM);
    ui.row()
        .w_fill()
        .self_end()
        .px(7)
        .pt(TOP)
        .pb(BOTTOM)
        .gap(4)
        .text_color(Color::hex(0xffffff))
        .text_size(style.meta_size)
        .line_height(style.meta_line)
        .children(|ui| {
            ui.row().w_fill().gap(8).overflow_hidden().children(|ui| {
                for (icon, label) in overlay.leading.iter().chain(&overlay.secondary) {
                    ui.row().gap(3).children(|ui| {
                        ui.icon(*icon).size(ICON);
                        ui.text(label).truncate();
                    });
                }
            });
            if !overlay.trailing.is_empty() {
                ui.text(&overlay.trailing).truncate();
            }
        });
}

#[derive(Default)]
struct Position {
    scrolling_until: Duration,
    wheel_target: Option<f32>,
    profile: crate::space::ProfileScroll,
    viewport: f32,
    first: usize,
    within: f32,
    on_header: bool,
    columns: usize,
    height: f32,
}

impl Position {
    fn accelerate_scroll(&mut self, ui: &mut Ui<'_>, list: &Response, metrics: ScrollMetrics) {
        let input = ui.input();
        let delta = input.scroll;
        if input.touch_scroll
            || input.down
            || input.pressed
            || input.secondary
            || !input.shortcuts.is_empty()
        {
            self.wheel_target = None;
            return;
        }
        if delta == 0. && self.wheel_target.is_none() {
            return;
        }
        let previous = (self.first / self.columns) as f32 * self.height + self.within;
        if delta != 0. && !input.scroll_notches {
            self.wheel_target = None;
            if (metrics.offset - previous) * delta > 0. {
                let extra = delta * (RECOMMEND_SCROLL_MULTIPLIER - 1.);
                ui.set_scroll_offset(list, metrics.offset + extra);
            }
            return;
        }
        // Setting an offset cancels CPUI's wheel glide. Keep one spring across successive notches.
        const WHEEL: &str = "recommendation-wheel";
        if delta != 0. && list.hovered() {
            let from = match self.wheel_target {
                Some(end) if (end - previous) * delta > 0. => end,
                _ => ui.snap_spring(WHEEL, previous),
            };
            self.wheel_target =
                Some((from + delta * RECOMMEND_SCROLL_MULTIPLIER).clamp(0., metrics.max_offset()));
        }
        if let Some(target) = self.wheel_target {
            let offset = if ui.theme().motion_enabled(cpui::MotionEffect::Scroll) {
                ui.spring_with(WHEEL, target, Spring::critically_damped().frequency(60.))
            } else {
                target
            };
            if (target - offset).abs() < 0.1 {
                self.wheel_target = None;
                ui.set_scroll_offset(list, target);
            } else {
                ui.set_scroll_offset(list, offset);
            }
        }
    }

    fn visible(&self, layout: Layout, header_height: f32) -> std::ops::Range<usize> {
        let start = self.first / layout.columns;
        let header = if self.on_header { header_height } else { 0. };
        let rows = ((self.viewport + self.within - header) / layout.height).ceil() as usize;
        start..start + rows.max(usize::from(header == 0.))
    }

    fn update(
        &mut self,
        ui: &mut Ui<'_>,
        list: &Response,
        layout: Layout,
        interactive: bool,
        header: usize,
        recommendations: bool,
    ) {
        // CPUI discards scroll state when the list is absent from a layout pass.
        let metrics = ui.scroll_metrics(list);
        if self.columns == 0 {
            self.on_header = header > 0;
        }
        self.viewport = metrics.map_or(0., |m| m.viewport);
        if metrics.is_none() {
            ui.request_repaint();
        }
        // CPUI still accepts wheel input in disabled scopes; keep the saved anchor under overlays.
        if let Some(metrics) = metrics
            && interactive
            && self.columns == layout.columns
            && self.height == layout.height
        {
            if recommendations {
                self.accelerate_scroll(ui, list, metrics);
            }
            let (row, within) = ui.top_row(list);
            self.on_header = row < header;
            self.first = row.saturating_sub(header) * layout.columns;
            self.within = within;
        } else {
            self.wheel_target = None;
            if self.columns != 0 {
                if self.height != layout.height && !(self.on_header && self.profile.height() > 0.) {
                    self.within *= layout.height / self.height;
                }
                let row = if self.on_header {
                    0
                } else {
                    self.first / layout.columns + header
                };
                ui.set_top_row(list, row, self.within);
            }
        }
        self.columns = layout.columns;
        self.height = layout.height;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderFocus {
    Owner,
    Upload(usize),
}

impl HeaderFocus {
    fn above(column: usize, uploads: usize) -> Self {
        match uploads.checked_sub(1) {
            Some(last) => Self::Upload(column.min(last)),
            None => Self::Owner,
        }
    }
}

#[derive(Default)]
struct Selection {
    active: bool,
    header: Option<HeaderFocus>,
    index: Option<usize>,
    column: usize,
}

impl Selection {
    fn constrain_header(&mut self, previews: Option<usize>) {
        match (self.header, previews) {
            (Some(_), None) => self.header = None,
            (Some(HeaderFocus::Upload(i)), Some(n)) if i >= n => {
                self.header = Some(HeaderFocus::above(i, n));
            }
            _ => {}
        }
    }

    fn move_focus(
        &mut self,
        key: char,
        position: &Position,
        count: usize,
        columns: usize,
        previews: Option<usize>,
    ) {
        if let Some(uploads) = previews {
            if key == 'i' && (self.header.is_some() || (self.index.is_none() && position.on_header))
            {
                self.active = !self.active;
                self.header.get_or_insert(HeaderFocus::Owner);
                return;
            }
            if self.active {
                if let Some(focus) = self.header {
                    match (focus, key) {
                        (HeaderFocus::Owner, 'j') if uploads > 0 => {
                            self.header = Some(HeaderFocus::Upload(0))
                        }
                        (HeaderFocus::Upload(i), 'h') if i > 0 => {
                            self.header = Some(HeaderFocus::Upload(i - 1))
                        }
                        (HeaderFocus::Upload(i), 'l') if i + 1 < uploads => {
                            self.header = Some(HeaderFocus::Upload(i + 1))
                        }
                        (HeaderFocus::Upload(_), 'k') => self.header = Some(HeaderFocus::Owner),
                        (_, 'j') if count > 0 => {
                            let col = match focus {
                                HeaderFocus::Owner => 0,
                                HeaderFocus::Upload(i) => i,
                            };
                            self.header = None;
                            self.column = col.min(columns - 1);
                            self.index = Some(self.column.min(count - 1));
                        }
                        _ => {}
                    }
                    return;
                }
                if key == 'k'
                    && let Some(i) = self.index.filter(|i| *i < columns)
                {
                    self.header = Some(HeaderFocus::above(i, uploads));
                    self.index = None;
                    return;
                }
            }
        }
        self.navigate(key, position.first, count, columns);
    }

    fn navigate(&mut self, key: char, first: usize, count: usize, columns: usize) {
        let Some(last) = count.checked_sub(1) else {
            *self = Self::default();
            return;
        };
        if key == 'i' {
            self.active = !self.active;
        }
        if !self.active {
            return;
        }
        let Some(index) = self.index.filter(|&index| index < count) else {
            let index = first.min(last);
            self.index = Some(index);
            self.column = index % columns;
            return;
        };
        let row = index / columns;
        let col = index % columns;
        let next = match key {
            'h' if col > 0 => index - 1,
            'l' if col + 1 < columns && index < last => index + 1,
            'j' if row < last / columns => ((row + 1) * columns + self.column).min(last),
            'k' if row > 0 => (row - 1) * columns + self.column,
            _ => return,
        };
        if matches!(key, 'h' | 'l') {
            self.column = next % columns;
        }
        self.index = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(title: &str, target: Target) -> Card {
        Card {
            title: title.into(),
            subtitle: String::new(),
            cover: String::new(),
            target,
            author: None,
            row: None,
            overlay: None,
        }
    }

    fn video(id: &str, cid: u64) -> Card {
        card(
            "视频",
            Target::Video {
                bvid: id.into(),
                cid,
                start: None,
            },
        )
    }

    fn more(items: Vec<Card>) -> Page {
        Page {
            items,
            next: Some(Cursor::default()),
        }
    }

    #[test]
    fn deduplicates_the_first_page_and_appends_in_order() {
        let mut grid = Grid::new(Feed::Recommend);
        let first = video("BV1", 7);
        let second = video("BV2", 8);
        grid.finish(Ok(more(vec![first.clone(), video("BV1", 0)])));
        assert_eq!(grid.items.len(), 1);
        grid.finish(Ok(Page {
            items: vec![video("BV1", 9), second.clone(), second.clone()],
            next: None,
        }));
        assert_eq!(grid.items, [first, second]);
        assert!(grid.seen.is_empty());
        assert!(grid.request_cursor(false).is_none());
    }

    #[test]
    fn history_refresh_keeps_the_matching_tail_and_updates_rewatched_parts() {
        let mut grid = Grid::new(Feed::History);
        grid.finish(Ok(Page {
            items: (1..=5).map(|i| video(&format!("BV{i}"), i)).collect(),
            next: None,
        }));
        grid.set_filter("视频");
        grid.position.columns = 1;
        grid.position.first = 2;
        grid.position.within = 8.;
        grid.selection.active = true;
        grid.selection.index = Some(3);
        grid.invalidate_history(true);
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        let new = more(vec![video("BV4", 42), video("BV1", 1), video("BV2", 2)]);
        grid.finish_history_refresh(Ok(new.clone()));
        assert_eq!(grid.filter(), "视频");
        assert_eq!(grid.displayed_len(), 5);
        assert_eq!(grid.items[0].target.video_ids(), Some(("BV4", 42)));
        assert_eq!(grid.items[4].target.video_ids(), Some(("BV5", 5)));
        assert_eq!(grid.position.first, 3);
        assert_eq!(grid.position.within, 8.);
        assert!(grid.selection.active);
        assert_eq!(grid.selection.index, Some(0));
        assert!(grid.next.is_none());
        let id = grid.id;
        grid.finish_history_refresh(Ok(new));
        assert_eq!(grid.id, id);
        grid.finish_history_refresh(Ok(more(vec![video("BV6", 6), video("BV5", 5)])));
        assert_eq!(grid.items.len(), 2);
        assert!(grid.next.is_some());
        assert_eq!(grid.position.first, 0);
        assert_eq!(grid.selection.index, None);
        grid.finish_history_refresh(Ok(Page::default()));
        assert!(grid.items.is_empty() && grid.next.is_none());
    }

    #[test]
    fn history_refresh_keeps_filtered_tail_after_first_page_reorder() {
        let mut grid = Grid::new(Feed::History);
        let first = more(vec![video("BV1", 1), video("BV2", 2), video("BV3", 3)]);
        grid.finish(Ok(first));
        let mut last = video("BV5", 5);
        last.title = "后页命中".into();
        grid.finish(Ok(Page {
            items: vec![video("BV4", 4), last],
            next: None,
        }));
        grid.set_filter("后页");
        grid.selection.active = true;
        grid.selection.index = Some(0);

        let reordered = more(vec![video("BV2", 22), video("BV1", 1), video("BV3", 3)]);
        grid.finish_history_refresh(Ok(reordered));
        assert_eq!(grid.displayed_len(), 1);
        assert_eq!(grid.item_index(0), 4);
        assert_eq!(grid.items[0].target.video_ids(), Some(("BV2", 22)));
        assert!(grid.selection.active);
        assert_eq!(grid.selection.index, Some(0));
        assert!(grid.next.is_none());

        let gap = more(vec![video("BV6", 6), video("BV1", 1), video("BV3", 3)]);
        grid.finish_history_refresh(Ok(gap));
        assert_eq!(grid.displayed_len(), 0);
        assert!(grid.next.is_some());
    }

    #[test]
    fn history_refresh_waits_for_pagination_and_keeps_cached_items_on_failure() {
        let mut grid = Grid::new(Feed::History);
        let first = video("BV1", 1);
        grid.finish(Ok(more(vec![first.clone()])));
        grid.page = RequestAction::controlled().1;
        grid.invalidate_history(true);
        assert!(grid.request_cursor(false).is_none());
        grid.page.cancel();
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        grid.finish_history_refresh(Err("刷新失败".into()));
        assert_eq!(grid.items, [first]);
        assert!(grid.error.is_none());
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        grid.finish(Ok(more(vec![video("BV1", 2), video("BV2", 2)])));
        assert_eq!(grid.items.len(), 2);
    }

    #[test]
    fn filtering_matches_titles_and_authors_and_only_pages_on_request() {
        let mut grid = Grid::new(Feed::History);
        let mut title = video("BV1", 1);
        title.title = "Rust 入门".into();
        let mut author = video("BV3", 3);
        author.subtitle = "学习 RUST · 11-9".into();
        grid.finish(Ok(more(vec![title.clone(), video("BV2", 2)])));
        let cursor = grid.next.clone();
        grid.set_filter("  RuSt  ");
        assert_eq!(grid.filter(), "RuSt");
        assert_eq!(grid.displayed_len(), 1);
        assert_eq!(grid.item_index(0), 0);
        assert!(grid.request_cursor(false).is_none());
        assert_eq!(grid.request_cursor(true), cursor);
        grid.finish(Ok(more(vec![title, author])));
        assert_eq!(grid.displayed_len(), 2);
        assert_eq!(grid.item_index(1), 2);
        assert!(grid.request_cursor(false).is_none());
        grid.set_filter("11-9");
        assert_eq!(grid.displayed_len(), 0);
        assert!(grid.request_cursor(false).is_none());
        assert_eq!(grid.request_cursor(true), cursor);
        grid.finish(Err("失败".into()));
        assert!(grid.request_cursor(false).is_none());
        assert_eq!(grid.request_cursor(true), cursor);
        grid.finish(Ok(more(vec![video("BV4", 4)])));
        assert!(grid.request_cursor(false).is_none());
        grid.set_filter("  ");
        assert_eq!(grid.filter(), "");
        assert_eq!(grid.displayed_len(), 4);
        assert_eq!(grid.item_index(1), 1);
        assert_eq!(grid.request_cursor(false), cursor);
    }

    #[test]
    fn removing_watch_later_rows_keeps_the_filtered_selection_on_the_same_video() {
        let mut grid = Grid::new(Feed::WatchLater);
        let mut hidden = video("BV2", 2);
        hidden.title = "未匹配".into();
        grid.finish(Ok(Page {
            items: vec![video("BV1", 1), hidden, video("BV3", 3)],
            next: None,
        }));
        grid.set_filter("视频");
        grid.selection.navigate('i', 1, 2, 3);
        for id in ["BV2", "BV1"] {
            grid.remove_later(id);
            let selected = grid.selection.index.unwrap_or_default();
            assert_eq!(bvid(&grid.items[grid.item_index(selected)]), Some("BV3"));
            assert!(grid.selection.active && grid.next.is_none());
        }
        grid.remove_later("BV3");
        assert_eq!(grid.displayed_len(), 0);
        assert_eq!(grid.filter(), "视频");
        assert!(!grid.selection.active);
    }

    #[test]
    fn reloading_a_filtered_feed_fetches_only_the_first_page_automatically() {
        let mut grid = Grid::new(Feed::History);
        grid.finish(Ok(more(vec![video("BV1", 1)])));
        grid.set_filter("新内容");
        grid.reload();
        assert_eq!(grid.filter(), "新内容");
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        grid.finish(Ok(more(vec![])));
        assert!(grid.request_cursor(false).is_none());
        assert!(grid.request_cursor(true).is_some());
    }

    #[test]
    fn local_filters_skip_folder_counts_and_following_signatures() {
        for (feed, target, title, meta, expected) in [
            (Feed::Folders, Target::Folder(1), "收藏", "42 个内容", 0),
            (
                Feed::CollectedFolders,
                Target::Folder(1),
                "收藏",
                "作者42 · 5 个内容",
                1,
            ),
            (Feed::Following, Target::Space(2), "UP42", "签名", 1),
            (Feed::Following, Target::Space(2), "UP", "签名42", 0),
            (
                Feed::Dynamics(2),
                Target::Space(2),
                "动态",
                "作者42 · 今天",
                1,
            ),
            (
                Feed::WatchLater,
                video("BV42", 3).target,
                "稍后再看",
                "作者42",
                1,
            ),
        ] {
            let mut grid = Grid::new(feed);
            let mut item = card(title, target);
            item.subtitle = meta.into();
            grid.set_filter("42");
            grid.finish(Ok(Page {
                items: vec![item],
                next: None,
            }));
            assert_eq!(grid.displayed_len(), expected, "{:?}", grid.feed());
            assert!(grid.request_cursor(true).is_none());
        }
    }

    #[test]
    fn distinct_posts_can_link_to_the_same_author() {
        let mut grid = Grid::new(Feed::Dynamics(42));
        let first = card("第一条", Target::Space(42));
        let second = card("第二条", Target::Space(42));
        grid.finish(Ok(more(vec![first.clone(), first.clone(), second.clone()])));
        assert_eq!(grid.items, [first, second]);
    }

    #[test]
    fn errors_and_repeated_empty_pages_wait_for_explicit_retry() {
        let mut grid = Grid::new(Feed::History);
        let item = video("BV1", 1);
        grid.finish(Ok(more(vec![item.clone()])));
        let cursor = grid.next.clone();
        grid.finish(Err("失败".into()));
        assert!(grid.request_cursor(false).is_none());
        assert_eq!(grid.request_cursor(true), cursor);
        assert!(grid.error.is_none());
        grid.finish(Ok(more(vec![])));
        assert!(grid.request_cursor(false).is_some());
        grid.finish(Ok(more(vec![item.clone()])));
        assert!(grid.request_cursor(false).is_none());
        assert_eq!(grid.items, [item]);
        assert!(grid.request_cursor(true).is_some());
        grid.finish(Ok(more(vec![video("BV2", 2)])));
        assert!(grid.request_cursor(false).is_some());
    }

    #[test]
    fn only_bv_videos_can_be_queued_or_saved() {
        let item = video("BV42", 99);
        assert!(matches!(queue(&item), Some(Action::Queue(title, target))
            if title == item.title && target == item.target));
        for other in [card("用户", Target::Space(42)), video("av42", 0)] {
            assert!(bvid(&other).is_none());
            assert!(queue(&other).is_none());
        }
    }

    #[test]
    fn geometry_fills_the_row_and_keeps_a_widescreen_cover() {
        assert_eq!(Layout::new(0.0, 1.0).columns, 1);
        assert_eq!(Layout::new(365.0, 1.0).columns, 1);
        assert_eq!(Layout::new(366.0, 1.0).columns, 2);
        let layout = Layout::new(1134.0, 1.0);
        assert_eq!(layout.columns, 6);
        assert_eq!(Layout::new(1425., 1.).columns, 6);
        assert_eq!(Layout::new(1500., 1.).columns, 7);
        assert!((layout.width * 6.0 + COLUMN_GAP * 5.0 - 1134.0).abs() < 0.01);
        assert_eq!(layout.cover_height, 100.0);
        assert_eq!(layout.title_range(), 108.0..146.0);
        assert_eq!(layout.height, 186.0);
        assert!(Layout::new(1134.0, 1.5).height > layout.height);
    }

    #[test]
    fn visible_rows_exclude_virtual_list_overscan() {
        let layout = Layout::new(1134., 1.);
        let mut position = Position {
            first: 12,
            viewport: layout.height * 2.,
            ..Position::default()
        };
        assert_eq!(position.visible(layout, 0.), 2..4);
        position.within = 1.;
        assert_eq!(position.visible(layout, 0.), 2..5);
        assert_eq!(Layout::for_feed(1134., 1., &Feed::Folders).columns, 5);
        assert_eq!(Layout::for_feed(1134., 1., &Feed::Popular).columns, 6);
        assert!(Layout::new(1134., 1.5).columns < layout.columns);
    }

    struct TestGrid {
        grid: Grid,
        search: search::Summary,
        covers: Covers,
        interactive: bool,
        interaction: Interaction,
        actions: Vec<Action>,
        retries: usize,
    }

    impl TestGrid {
        fn new(grid: Grid) -> anyhow::Result<Self> {
            Ok(Self {
                grid,
                search: search::Summary::default(),
                covers: Covers::new()?,
                interactive: true,
                interaction: Interaction::default(),
                actions: Vec::new(),
                retries: 0,
            })
        }
    }

    impl cpui::App for TestGrid {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.interaction = self.grid.show(
                ui,
                &mut self.covers,
                &WatchLater::default(),
                self.search.feature(self.grid.feed()),
                self.interactive,
            );
            // CPUI may rebuild after consuming the click in an earlier pass of this frame.
            self.actions.extend(self.interaction.action.take());
            if self.interaction.retry {
                assert!(self.interaction.near_end);
                self.retries += 1;
            }
        }
    }

    #[test]
    fn watch_later_removal_keeps_a_scrolled_grid_and_its_selection() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::WatchLater);
        grid.finish(Ok(Page {
            items: (0..60).map(|i| video(&format!("BV{i}"), i)).collect(),
            next: None,
        }));
        grid.set_filter("视频");
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(1134.4, 320., 1.25)?;
        ctx.frame(&mut screen, &mut app);
        for key in ['i', 'j', 'j', 'j', 'l'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        let first = app.grid.position.first;
        assert!(first > 0);
        let selected = 3 * app.grid.position.columns + 1;
        assert_eq!(app.grid.selection.index, Some(selected));
        let target = app.grid.items[selected].target.clone();
        app.grid.remove_later("BV0");
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.grid.position.first, first);
        ctx.input.push_shortcut(Shortcut::new('o'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.actions, [Action::Open(target)]);
        Ok(())
    }

    #[test]
    fn filtered_footer_and_empty_state_only_load_on_explicit_click() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::WatchLater);
        grid.finish(Ok(more(vec![video("BV1", 1)])));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(1134.4, 320., 1.25)?;
        let row = Layout::for_feed(1134.4, 1., &Feed::WatchLater).height;
        for (filter, y) in [("视频", row + 28.), ("无匹配", 175.)] {
            app.grid.set_filter(filter);
            app.retries = 0;
            ctx.input.pointer = Some((567., y));
            for interactive in [false, true] {
                app.interactive = interactive;
                ctx.frame(&mut screen, &mut app);
                ctx.frame(&mut screen, &mut app);
                assert!(!app.interaction.near_end);
                assert_eq!(app.retries, 0);
                ctx.input.pressed = true;
                ctx.input.down = true;
                ctx.frame(&mut screen, &mut app);
                ctx.input.pressed = false;
                ctx.input.down = false;
                ctx.input.released = true;
                ctx.frame(&mut screen, &mut app);
                assert_eq!(app.retries, usize::from(interactive), "{filter}");
                assert!(app.actions.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn filtered_grid_uses_source_indices_and_ignores_overlay_input() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::History);
        let mut items: Vec<_> = (0..60).map(|i| video(&format!("BV{i}"), i)).collect();
        items[7].title = "匹配一".into();
        items[25].subtitle = "匹配二 · 12-28".into();
        let second = items[25].target.clone();
        grid.finish(Ok(more(items)));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(1134.4, 320., 1.25)?;
        ctx.frame(&mut screen, &mut app);
        for key in ['i', 'j', 'j'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        assert!(app.grid.position.first > 0);
        app.grid.set_filter("匹配");
        assert!(!app.grid.exit_selection());
        assert_eq!(app.grid.selection.index, None);
        ctx.input.pointer = Some((50., 50.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.grid.position.first, 0);
        let layout = Layout::for_feed(1134.4, 1., &Feed::History);
        let pixels = (layout.width * 1.25).ceil() as u32;
        assert_eq!(app.interaction.hovered, Some((Slot::Item(7), pixels)));
        assert!(!app.interaction.near_end);
        for key in ['i', 'l', 'o'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.actions, [Action::Open(second)]);
        app.actions.clear();
        app.grid.set_filter(" 匹配 ");
        assert_eq!(app.grid.selection.index, Some(1));
        app.interactive = false;
        for key in ['h', 'o', 'n'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.interaction.hovered, None);
        }
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.actions.is_empty());
        assert_eq!(app.grid.selection.index, Some(1));
        assert!(app.grid.exit_selection());
        assert!(!app.grid.exit_selection());
        app.interactive = true;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.interaction.hovered, Some((Slot::Item(7), pixels)));
        app.grid.set_filter("不存在");
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.interaction.hovered, None);
        assert!(!app.interaction.near_end);
        assert_eq!(app.retries, 0);
        Ok(())
    }

    #[test]
    fn cached_recommendation_cover_is_visible_on_the_first_scroll_frame() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::Recommend);
        let mut second = video("BV2", 2);
        second.cover = "image".into();
        grid.finish(Ok(more(vec![video("BV1", 1), second, video("BV3", 3)])));
        let mut app = TestGrid::new(grid)?;
        let bitmap = Bitmap::from_rgba(208, 117, [0, 255, 0, 255].repeat(208 * 117))
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        app.covers.seed_thumbnail("image", bitmap);
        let mut ctx = cpui::Context::new(crate::theme());
        let height = Layout::new(208., 1.).height;
        let mut screen = cpui::Offscreen::new(208., height, 1.)?;
        ctx.input.pointer = Some((50., 5.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let index = (height as usize - 30) * 208 + 104;
        assert_ne!(screen.snapshot().pixels[index] & 0xffffff, 0x00ff00);
        ctx.input.scroll = 60.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(screen.snapshot().pixels[index] & 0xffffff, 0x00ff00);
        Ok(())
    }

    #[test]
    fn scrolling_recommendations_match_full_repaints_and_restore_controls() -> anyhow::Result<()> {
        let desktop = || -> anyhow::Result<_> {
            let mut app = crate::Desktop::with_state(
                Client::with_data_dir(None)?,
                crate::Navigation::default(),
                crate::Playback::default(),
            )?;
            let mut items = Vec::new();
            for i in 0..24 {
                let mut item = card(&format!("推荐视频 {i}"), Target::Local(i.to_string()));
                item.subtitle = "作者 · 12-28".into();
                item.overlay = Some(CardOverlay::video("123".into(), "4".into(), "01:20".into()));
                item.cover = format!("cover-{}", i % 4);
                if i < 4 {
                    let pixels = [i as u8 * 64, 128, 80, 255].repeat(480 * 270);
                    let bitmap = Bitmap::from_rgba(480, 270, pixels)
                        .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
                    app.covers.seed_thumbnail(&item.cover, bitmap);
                }
                if i == 3 {
                    item.cover.clear();
                }
                items.push(item);
            }
            app.history[0].finish(Ok(Page { items, next: None }));
            Ok((app, cpui::Context::new(crate::theme())))
        };
        let (mut app, mut ctx) = desktop()?;
        let (mut reference, mut full) = desktop()?;
        let (width, height) = (724., 445.);
        let mut screen = cpui::Offscreen::new(width, height, 1.75)?.with_buffers(3);
        let mut expected = cpui::Offscreen::new(width, height, 1.75)?;
        let mut now = std::time::Instant::now();
        let mut partial = 0;
        for (step, delta) in [
            0., 0., 15., 19.5, 21., 94., 55., 27., -31., -13., -17., 0., 0.,
        ]
        .into_iter()
        .enumerate()
        {
            if step == 4 {
                for desktop in [&mut app, &mut reference] {
                    desktop.history[0].items[3].cover = "cover-3".into();
                }
            }
            now += if delta == 0. {
                SCROLL_SETTLE
            } else {
                Duration::from_millis(8)
            };
            for context in [&mut ctx, &mut full] {
                context.input.pointer = Some((160., 125.));
                context.input.time = Some(now);
                context.input.scroll = delta;
            }
            let out = ctx.frame(&mut screen, &mut app);
            expected.invalidate();
            full.frame(&mut expected, &mut reference);
            if delta != 0. && out.damaged > 0. && out.damaged < width * height * 0.3 {
                partial += 1;
            }
            if step == 4 {
                assert!(out.damaged < width * height * 0.3);
            }
            assert_eq!(top(&ctx, "刷新  R").is_ok(), delta == 0.);
            let actual = screen.snapshot();
            let difference = actual
                .pixels
                .iter()
                .zip(&expected.snapshot().pixels)
                .position(|(a, b)| a != b);
            assert_eq!(difference, None, "delta {delta}");
        }
        assert!(partial >= 3);
        Ok(())
    }

    #[test]
    fn recommendation_covers_stay_identical_when_scrolling_settles() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::Recommend);
        let items = (0..12)
            .map(|i| {
                let mut card = video(&format!("BV{i}"), i);
                card.cover = "cover".into();
                card
            })
            .collect();
        grid.finish(Ok(more(items)));
        let mut app = TestGrid::new(grid)?;
        let bitmap = Bitmap::from_rgba(208, 117, [0, 255, 0, 255].repeat(208 * 117))
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        app.covers.seed_thumbnail("cover", bitmap);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(430., 420., 1.)?.with_buffers(3);
        let start = std::time::Instant::now();
        ctx.input.pointer = Some((215., 100.));
        for (ms, delta) in [(0, 0.), (8, 0.), (16, 16.), (24, 16.), (96, 0.)] {
            ctx.input.time = Some(start + Duration::from_millis(ms));
            ctx.input.scroll = delta;
            ctx.frame(&mut screen, &mut app);
        }
        assert!(app.grid.position.within > 0.);
        let before = screen.snapshot().pixels.clone();
        ctx.input.time = Some(start + Duration::from_millis(24) + SCROLL_SETTLE);
        let out = ctx.frame(&mut screen, &mut app);
        assert_eq!(out.damaged, 0.);
        assert!(screen.snapshot().pixels == before);
        Ok(())
    }

    #[test]
    fn hovering_a_recommendation_repaints_only_its_card() -> anyhow::Result<()> {
        let (width, scale) = (652., 1.75);
        let layout = Layout::new(width, 1.);
        let w = layout.cover_pixels(scale);
        let h = w * 9 / 16;
        let bitmap = Bitmap::from_rgba(w, h, [0, 255, 0, 255].repeat((w * h) as usize))
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        let mut app = TestGrid::new(Grid::new(Feed::Recommend))?;
        let mut items = Vec::new();
        for i in 0..6 {
            let mut card = video(&format!("BV{i}"), i);
            card.cover = format!("cover-{i}");
            card.overlay = Some(CardOverlay::video("123".into(), "4".into(), "01:20".into()));
            app.covers.seed_thumbnail(&card.cover, bitmap.clone());
            items.push(card);
        }
        app.grid.finish(Ok(more(items)));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(width, layout.height * 2., scale)?;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);

        ctx.input.pointer = Some((layout.width / 2., layout.cover_height / 2.));
        let right = ((layout.width + COLUMN_GAP) * scale).ceil() as u32;
        let bottom = (layout.height * scale).ceil() as u32;
        let mut painted_cover = false;
        for _ in 0..2 {
            let out = ctx.frame(&mut screen, &mut app);
            for rect in out.damaged_rects() {
                assert!(rect.x + rect.width <= right, "{rect:?}");
                assert!(rect.y + rect.height <= bottom, "{rect:?}");
                painted_cover |= rect.x < w && rect.y < h && rect.width > 0 && rect.height > 0;
            }
        }
        assert!(painted_cover);
        Ok(())
    }

    #[test]
    fn only_recommendations_boost_precise_vertical_scrolling() -> anyhow::Result<()> {
        for (feed, distance) in [(Feed::Recommend, 50.), (Feed::Popular, 40.)] {
            let mut grid = Grid::new(feed);
            grid.finish(Ok(more(vec![video("BV1", 1), video("BV2", 2)])));
            let mut app = TestGrid::new(grid)?;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(208., 182., 1.75)?;
            ctx.input.pointer = Some((60., 30.));
            ctx.frame(&mut screen, &mut app);
            for (delta, expected) in [(40., distance), (-20., distance / 2.), (-40., 0.)] {
                ctx.input.scroll = delta;
                ctx.frame(&mut screen, &mut app);
                assert_eq!(app.grid.position.within, expected);
            }
            app.interactive = false;
            ctx.input.scroll = 40.;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.grid.position.within, 0.);
            app.interactive = true;
            ctx.input.touch_scroll = true;
            ctx.input.scroll = 40.;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.grid.position.within, 40.);
        }
        Ok(())
    }

    #[test]
    fn recommendation_wheel_notches_glide_and_accumulate() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::Recommend);
        grid.finish(Ok(more(vec![video("BV1", 1), video("BV2", 2)])));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(208., 182., 1.75)?;
        let start = std::time::Instant::now();
        ctx.input.pointer = Some((60., 30.));
        let mut step = |ms, delta| {
            ctx.input.time = Some(start + Duration::from_millis(ms));
            ctx.input.scroll = delta;
            ctx.input.scroll_notches = delta != 0.;
            ctx.frame(&mut screen, &mut app);
            app.grid.position.within
        };
        step(0, 0.);
        let first = step(16, 40.);
        assert!(first > 0. && first < 50.);
        assert!(step(32, 40.) > first);
        for ms in (48..=320).step_by(16) {
            step(ms, 0.);
        }
        assert!((step(336, 0.) - 100.).abs() < 0.01);
        step(352, 40.);
        let turning = step(368, 0.);
        step(384, -40.);
        for ms in (400..=640).step_by(16) {
            step(ms, 0.);
        }
        assert!((step(656, 0.) - (turning - 50.)).abs() < 0.01);
        Ok(())
    }

    #[test]
    fn recommendation_previews_wait_until_scrolling_settles() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::Recommend);
        grid.finish(Ok(more(vec![video("BV1", 1), video("BV2", 2)])));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(208., 182., 1.)?;
        let start = std::time::Instant::now();
        ctx.input.pointer = Some((60., 30.));
        for (ms, delta, hovering) in [
            (0, 0., true),
            (16, 10., false),
            (96, 10., false),
            (180, 0., false),
            (216, 0., true),
        ] {
            ctx.input.time = Some(start + Duration::from_millis(ms));
            ctx.input.scroll = delta;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.interaction.hovered.is_some(), hovering, "at {ms} ms");
        }
        Ok(())
    }

    #[test]
    fn only_scrolled_recommendations_request_the_next_page_two_rows_early() -> anyhow::Result<()> {
        for feed in [Feed::Recommend, Feed::Popular] {
            let mut grid = Grid::new(feed);
            grid.finish(Ok(more(
                (0..30).map(|i| video(&format!("BV{i}"), i)).collect(),
            )));
            let mut app = TestGrid::new(grid)?;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(1134., 320., 1.)?;
            ctx.input.pointer = Some((20., 20.));
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            assert!(!app.interaction.near_end);
            ctx.input.scroll = 80.;
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let layout = Layout::new(1134., 1.);
            assert_eq!(app.grid.position.visible(layout, 0.), 0..3);
            assert_eq!(
                app.interaction.near_end,
                matches!(app.grid.feed(), Feed::Recommend)
            );
            app.grid.finish(Ok(more(
                (30..60).map(|i| video(&format!("BV{i}"), i)).collect(),
            )));
            ctx.frame(&mut screen, &mut app);
            assert!(!app.interaction.near_end);
        }
        Ok(())
    }

    #[test]
    fn moving_within_a_card_notifies_each_actionable_area() -> anyhow::Result<()> {
        let mut item = video("BV1", 1);
        item.author = Some(42);
        item.subtitle = "作者 · 12-28".into();
        let mut app = TestGrid::new(Grid::new(Feed::Recommend))?;
        app.grid.finish(Ok(Page {
            items: vec![item],
            next: None,
        }));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(430., 280., 1.75)?;
        let layout = Layout::new(430., 1.);
        let title = layout.title_range();
        let left = layout.width - INSET - LATER_SIZE;
        ctx.frame(&mut screen, &mut app);
        for (from, to, area) in [
            ((40., title.end + 3.), (40., title.end + 12.), "author"),
            ((40., title.start - 3.), (40., 60.), "cover"),
            (
                (left - 5., INSET + 2.),
                (left + 2., INSET + 2.),
                "watch later",
            ),
        ] {
            ctx.input.pointer = Some(from);
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            ctx.input.pointer = Some(to);
            assert!(ctx.pointer_moved(), "entering {area}");
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.interaction.hovered.is_some(), area == "cover", "{area}");
        }
        Ok(())
    }

    #[test]
    fn card_hints_only_explain_clipped_titles_and_watch_later() -> anyhow::Result<()> {
        let mut first = video("BV1", 1);
        first.title = "这是一条长到需要截断的标题".repeat(4);
        first.subtitle = "示例作者 · 12-22".into();
        let mut second = video("BV2", 2);
        second.title = "Git 2.98 发布，接近 Git 3.0".into();
        let mut grid = Grid::new(Feed::Recommend);
        grid.finish(Ok(Page {
            items: vec![first, second],
            next: None,
        }));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(430., 280., 1.75)?;
        let mut now = std::time::Instant::now();
        ctx.input.time = Some(now);
        ctx.frame(&mut screen, &mut app);
        for (point, visible) in [
            ((40., 40.), false),
            ((40., 177.), false),
            ((40., 120.), false),
            ((260., 130.), false),
            ((40., 130.), true),
            ((40., 40.), false),
            ((185., 18.), true),
            ((40., 40.), false),
            ((40., 130.), true),
        ] {
            ctx.input.pointer = Some(point);
            for _ in 0..4 {
                now += Duration::from_millis(300);
                ctx.input.time = Some(now);
                ctx.frame(&mut screen, &mut app);
            }
            let shown = ctx
                .accessibility()
                .nodes
                .iter()
                .any(|(_, node)| node.role() == cpui::accesskit::Role::Tooltip);
            assert_eq!(shown, visible, "at {point:?}");
        }
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.middle_pressed = true;
        ctx.input.middle_down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.middle_down = false;
        ctx.input.middle_released = true;
        ctx.frame(&mut screen, &mut app);
        let target = &app.grid.items[0].target;
        assert_eq!(
            app.actions,
            [Action::Open(target.clone()), Action::NewTab(target.clone())]
        );
        ctx.input.secondary = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.interaction.menu_open);
        Ok(())
    }

    #[test]
    fn card_controls_do_not_open_the_video_or_trigger_premature_paging() -> anyhow::Result<()> {
        let mut grid = Grid::new(Feed::Recommend);
        let mut first = video("BV1", 1);
        first.author = Some(42);
        first.subtitle = "作者 · 12-28".into();
        let mut items = vec![first];
        items.extend((2..=18).map(|i| video(&format!("BV{i}"), i)));
        grid.finish(Ok(more(items)));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(1134.4, 320., 1.25)?;
        ctx.frame(&mut screen, &mut app);
        let target = app.grid.items[0].target.clone();
        for (point, touch, expected) in [
            ((50., 160.), false, Action::Open(Target::Space(42))),
            ((155., 20.), false, Action::Later("BV1".into())),
            ((50., 118.), false, Action::Open(target.clone())),
            ((155., 20.), true, Action::Open(target)),
        ] {
            ctx.input.touch = touch;
            ctx.input.pointer = Some(point);
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.interaction.hovered, None);
            ctx.input.pressed = true;
            ctx.input.down = true;
            ctx.frame(&mut screen, &mut app);
            assert!(app.actions.is_empty());
            ctx.input.pressed = false;
            ctx.input.down = false;
            ctx.input.released = true;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.actions, [expected], "click at {point:?}");
            app.actions.clear();
            assert!(!app.interaction.near_end);
        }
        ctx.input.touch = false;
        ctx.input.pointer = None;
        for key in ['i', 'j', 'j'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        assert!(app.interaction.near_end);
        Ok(())
    }

    #[test]
    fn selection_stays_in_row_and_remembers_the_preferred_column() {
        let mut selection = Selection::default();
        for (key, index) in [
            ('j', None),
            ('i', Some(3)),
            ('h', Some(3)),
            ('l', Some(4)),
            ('l', Some(5)),
            ('l', Some(5)),
            ('j', Some(7)),
            ('j', Some(7)),
            ('k', Some(5)),
            ('i', Some(5)),
            ('h', Some(5)),
        ] {
            selection.navigate(key, 3, 8, 3);
            assert_eq!(selection.index, index);
        }
        assert!(!selection.active);
        selection.navigate('i', 0, 0, 1);
        assert_eq!(selection.index, None);
    }

    fn signed_in_browser(feeds: impl IntoIterator<Item = Feed>) -> anyhow::Result<crate::Desktop> {
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            crate::Playback::default(),
        )?;
        app.client.set_cookies([("DedeUserID".into(), "42".into())]);
        app.navigation.mine = crate::mine::Mine::fixture(42)?;
        app.later = WatchLater::fixture(42);
        app.subscriptions = crate::subscriptions::Subscriptions::fixture(42, []);
        app.messages = crate::Messages::fixture(42);
        for feed in feeds {
            let directory = matches!(feed, Feed::Folders | Feed::CollectedFolders);
            app.browse(feed);
            let grid = app
                .history
                .back_mut()
                .ok_or_else(|| anyhow::anyhow!("missing feed"))?;
            let items = (0..42)
                .map(|i| {
                    if directory {
                        card(&format!("收藏夹 {}", i + 1), Target::Folder(i + 1))
                    } else {
                        Card {
                            title: format!(
                                "第 {} 期：视频标题足够长时最多显示两行，保留作者信息",
                                i + 1
                            ),
                            subtitle: format!("示例作者 {} · 12-28", i + 1),
                            cover: String::new(),
                            target: Target::Local(format!("{i}.mp4")),
                            author: Some(i + 1),
                            row: None,
                            overlay: Some(CardOverlay::video(
                                "1.2万".into(),
                                "48".into(),
                                "03:15".into(),
                            )),
                        }
                    }
                })
                .collect();
            grid.finish(Ok(Page { items, next: None }));
        }
        Ok(app)
    }

    #[test]
    fn search_creator_can_arrive_after_videos_without_replacing_duplicate_results()
    -> anyhow::Result<()> {
        let feed = Feed::Search(
            "示例q".into(),
            SearchTab::All,
            rigili_bilibili::api::search::SearchOrder::Default,
        );
        let mut grid = Grid::new(feed);
        let first = video("BVmock0", 0);
        let mut items = vec![first.clone()];
        items.extend((1..25).map(|i| video(&format!("BVresult{i}"), 0)));
        grid.finish(Ok(Page { items, next: None }));
        let mut app = TestGrid::new(grid)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1316., 680., 1., &crate::options(false).fonts)?;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(!app.grid.position.on_header);
        app.search = search::Summary::fixture("示例q", 8, &mut app.covers)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(app.grid.position.on_header);
        assert_eq!(app.grid.items[0], first);
        assert_eq!(app.grid.items.len(), 25);
        let upload = video("BVmock1", 0).target;
        for (point, expected) in [
            ((48., 48.), Action::Open(Target::Space(7))),
            ((1250., 48.), Action::SearchFollow(7)),
            ((280., 150.), Action::Open(upload.clone())),
            ((658., 268.), Action::Open(Target::Space(7))),
            ((45., 365.), Action::Open(first.target.clone())),
        ] {
            ctx.input.pointer = Some(point);
            ctx.frame(&mut screen, &mut app);
            (ctx.input.pressed, ctx.input.down) = (true, true);
            ctx.frame(&mut screen, &mut app);
            (ctx.input.released, ctx.input.down) = (true, false);
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.actions, [expected], "click at {point:?}");
            app.actions.clear();
        }
        ctx.input.pointer = None;
        for key in ['i', 'j', 'l', 'o', 'a', 'n'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert!(
            matches!(&app.actions[..], [Action::Open(video), Action::Open(Target::Space(7)), Action::Queue(_, queued)] if *video == upload && *queued == upload)
        );
        Ok(())
    }

    #[test]
    fn creator_without_uploads_is_reachable_even_if_video_search_fails() -> anyhow::Result<()> {
        let feed = Feed::Search(
            "示例q".into(),
            SearchTab::All,
            rigili_bilibili::api::search::SearchOrder::Default,
        );
        let mut grid = Grid::new(feed);
        grid.finish(Err("视频请求失败".into()));
        let mut app = TestGrid::new(grid)?;
        app.search = search::Summary::fixture("示例q", 0, &mut app.covers)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(740., 430., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        for label in ["查看TA的所有稿件", "重试"] {
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(label))
            );
        }
        for key in ['i', 'j', 'o'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.actions, [Action::Open(Target::Space(7))]);
        Ok(())
    }

    #[test]
    fn search_user_and_article_tabs_show_rows_and_keep_the_selected_order() -> anyhow::Result<()> {
        use rigili_bilibili::api::search::SearchOrder;
        let feed = |tab, order| Feed::Search("示例q".into(), tab, order);
        let mut app = signed_in_browser([])?;
        let mut user: serde_json::Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search_users.json"))?;
        let mut article: serde_json::Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search_articles.json"))?;
        let user = feed::user_card(serde_json::from_value(user["data"]["result"][0].take())?);
        let article =
            feed::article_card(serde_json::from_value(article["data"]["result"][0].take())?);
        for (tab, card) in [(SearchTab::User, user), (SearchTab::Article, article)] {
            let mut item = card.ok_or_else(|| anyhow::anyhow!("invalid fixture"))?;
            item.cover.clear();
            app.browse(feed(tab, SearchOrder::Newest));
            if let Some(grid) = app.history.back_mut() {
                grid.finish(Ok(Page {
                    items: vec![item],
                    next: None,
                }));
            }
        }
        app.search = search::Summary::fixture("示例q", 8, &mut app.covers)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(960., 640., 1., &crate::options(false).fonts)?;
        for (tab, values) in [
            (
                SearchTab::Article,
                &["专栏标题", "专栏摘要", "1.2万", "678", "90"][..],
            ),
            (
                SearchTab::User,
                &[
                    "安东森",
                    "LV4",
                    "粉丝: 2.5万  ·  视频: 32",
                    "丹麦羽毛球运动员安东森",
                ][..],
            ),
        ] {
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let grid = app
                .history
                .back()
                .ok_or_else(|| anyhow::anyhow!("missing tab"))?;
            assert_eq!(grid.feed(), &feed(tab, SearchOrder::Newest));
            assert_eq!(grid.position.columns, 1);
            let nodes = ctx.accessibility().nodes;
            assert_eq!(
                nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some("最新发布")),
                tab == SearchTab::Article
            );
            for &label in values {
                assert!(
                    nodes.iter().any(|(_, node)| node.value() == Some(label)),
                    "missing {label}"
                );
            }
            assert!(
                !nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some("查看TA的所有稿件"))
            );
            if tab == SearchTab::Article {
                click_control(&mut ctx, &mut screen, &mut app, "用户")?;
            }
        }
        Ok(())
    }

    #[test]
    fn search_feature_scrolls_with_results_and_keeps_keyboard_columns() -> anyhow::Result<()> {
        use rigili_bilibili::api::search::SearchOrder;
        let feed = Feed::Search("示例q".into(), SearchTab::All, SearchOrder::Default);
        let mut app = signed_in_browser([
            Feed::Search("示例q".into(), SearchTab::Video, SearchOrder::Default),
            feed,
        ])?;
        app.search = search::Summary::fixture("示例q", 8, &mut app.covers)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1419., 998., 1.75, &crate::options(false).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |label: &str| {
            nodes
                .iter()
                .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))
        };
        let avatar = bounds("示例Q")?;
        assert!((avatar.width() - 64.).abs() < 1.);
        assert!((avatar.y0 - 191.).abs() < 2.);
        let shot = screen.snapshot();
        let x = ((avatar.x0 + 32.) * 1.75) as usize;
        let y = ((avatar.y0 + 32.) * 1.75) as usize;
        assert_eq!(
            shot.pixels[y * shot.width as usize + x] & 0x00ff_ffff,
            0x00ff00
        );
        assert!(bounds("LV6")?.x0 > avatar.x1);
        assert!(bounds("已关注")?.x0 > 1200.);
        assert!(bounds("bilibili 知名游戏UP主")?.y1 < bounds("17:56")?.y0);
        let more = bounds("查看TA的所有稿件")?;
        let title = bounds("第 1 期：视频标题足够长时最多显示两行，保留作者信息")?;
        assert!((title.y0 - 621.).abs() < 2.);
        assert!(more.y1 < title.y0);
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, node)| node.value() == Some("17:56"))
                .count(),
            6
        );
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, node)| node.value() == Some("99+"))
                .count(),
            2
        );
        let grid = app
            .history
            .back()
            .ok_or_else(|| anyhow::anyhow!("missing search"))?;
        assert_eq!(grid.position.columns, 6);
        assert!(grid.position.on_header);
        for (key, header, index) in [
            ('i', Some(HeaderFocus::Owner), None),
            ('j', Some(HeaderFocus::Upload(0)), None),
            ('l', Some(HeaderFocus::Upload(1)), None),
            ('j', None, Some(1)),
            ('k', Some(HeaderFocus::Upload(1)), None),
            ('k', Some(HeaderFocus::Owner), None),
        ] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
            let selection = &app.history[2].selection;
            assert_eq!((selection.header, selection.index), (header, index));
        }
        let mut screen = cpui::Offscreen::with_fonts(720., 440., 1., &crate::options(false).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(
            ctx.accessibility()
                .nodes
                .iter()
                .filter(|(_, node)| node.value() == Some("17:56"))
                .count(),
            2
        );
        for _ in 0..5 {
            ctx.input.push_shortcut(Shortcut::new('j'));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        assert!(app.history[2].position.first > 0);
        assert!(!app.history[2].position.on_header);
        ctx.input.push_shortcut(Shortcut::new(']'));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(matches!(
            app.history[2].feed,
            Feed::Search(_, SearchTab::Video, _)
        ));
        assert!(app.search.feature(app.history[2].feed()).is_none());
        Ok(())
    }

    #[test]
    fn cover_pixels_fit_both_edges_at_fractional_scales() {
        for available in [920., 1220., 1315., 1440., 1880.] {
            let layout = Layout::new(available, 1.);
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                let width = layout.cover_pixels(scale);
                let drawn = (layout.width * scale) as u32;
                assert!(width <= drawn && drawn - width <= 2);
                assert!(width * 9 / 16 <= (layout.cover_height * scale) as u32);
            }
        }
    }

    #[test]
    fn mine_grid_fits_six_video_cards_at_desktop_width() {
        let layout = Layout::for_feed(1316., 1., &Feed::FAVORITES);
        assert_eq!(layout.columns, 6);
        assert_eq!(layout.width, 206.);
        assert_eq!(layout.cover_height, 116.);
        assert_eq!(layout.height, 215.);
    }

    #[test]
    fn favorite_directories_keep_the_video_grid_when_resized() {
        for (width, scale) in [
            (648., 1.),
            (631., 1.),
            (632., 1.),
            (1316., 1.),
            (1316., 1.25),
        ] {
            let videos = Layout::for_feed(width, scale, &Feed::FAVORITES);
            for feed in [Feed::Folders, Feed::CollectedFolders] {
                let folders = Layout::for_feed(width, scale, &feed);
                assert_eq!(folders.columns, videos.columns);
                assert_eq!(folders.width, videos.width);
                assert_eq!(folders.cover_height, videos.cover_height);
                assert_eq!(folders.title_range(), videos.title_range());
                assert_eq!(folders.height, videos.height);
            }
        }
    }

    fn click_control(
        ctx: &mut cpui::Context,
        screen: &mut cpui::Offscreen,
        app: &mut impl cpui::App,
        label: &str,
    ) -> anyhow::Result<()> {
        ctx.frame(screen, app);
        let bounds = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
            .and_then(|(_, node)| node.bounds())
            .ok_or_else(|| anyhow::anyhow!("missing {label}"))?;
        assert!(bounds.x0 >= 0. && bounds.x1 <= f64::from(screen.snapshot().width));
        ctx.input.pointer = Some((
            ((bounds.x0 + bounds.x1) / 2.) as f32,
            ((bounds.y0 + bounds.y1) / 2.) as f32,
        ));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(screen, app);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(screen, app);
        ctx.input.pointer = None;
        Ok(())
    }

    fn space_browser(mid: u64) -> anyhow::Result<crate::Desktop> {
        use rigili_bilibili::{SpaceProfile, api::space::SpaceVideoOrder};
        let feed = Feed::Space(mid);
        let mut app = signed_in_browser([
            Feed::Popular,
            Feed::Dynamics(mid),
            Feed::SpaceSearch(mid, SpaceVideoOrder::Plays, String::new()),
            feed.clone(),
        ])?;
        let mut info = SpaceProfile {
            user: serde_json::from_value(serde_json::json!({
                "mid": mid, "face": "fixture/face", "name": "示例用户_example",
                "sign": "示例签名", "level": 6, "top_photo": "fixture/banner",
                "official": {"title": if mid == 42 { "" } else { "bilibili 知名游戏UP主" }},
            }))?,
            relation: Some(serde_json::from_value(
                serde_json::json!({"following": 2828, "follower": 507}),
            )?),
            up: Some(serde_json::from_value(serde_json::json!({"likes": 3275}))?),
            viewer: Some(serde_json::from_value(
                serde_json::json!({"mid": mid, "attribute": 2}),
            )?),
        };
        if mid == 9 {
            info.user.name = "用户名很长的创作者".repeat(5);
            info.user.official.title = "较长的机构认证信息".repeat(5);
            info.user.vip.status = 1;
            info.user.vip.label.text = "年度大会员".into();
        }
        app.library.seed_space(&feed, Some(42), info);
        for grid in &mut app.history {
            if matches!(grid.feed(), Feed::Space(_) | Feed::SpaceSearch(..)) {
                grid.space_total = Some(123);
            } else if matches!(grid.feed(), Feed::Dynamics(_)) {
                let posts: Vec<rigili_bilibili::DynamicItem> = serde_json::from_value(
                    serde_json::json!([
                        {"id_str": "101", "modules": {
                            "module_author": {"mid": mid, "face": "fixture/face", "name": "示例作者", "pub_time": "两小时前", "pub_action": "投稿了视频"},
                            "module_dynamic": {"desc": {"text": "分享一段 Rust 实验"}, "major": {"archive": {"bvid": "BV42", "title": "视频稿件", "duration_text": "07:32"}}},
                            "module_stat": {"comment": {"count": 16}, "like": {"count": 21}}
                        }},
                        {"id_str": "102", "modules": {
                            "module_author": {"mid": mid, "face": "fixture/face", "name": "示例作者"},
                            "module_dynamic": {"desc": {"text": "第二条动态"}}
                        }},
                        {"id_str": "103", "modules": {
                            "module_author": {"mid": mid, "face": "fixture/face", "name": "示例作者"},
                            "module_dynamic": {"desc": {"text": "第三条动态"}}
                        }}
                    ]),
                )?;
                *grid = Grid::new(Feed::Dynamics(mid));
                grid.finish(Ok(Page {
                    items: posts
                        .iter()
                        .filter_map(|post| feed::dynamic_card(post, mid))
                        .collect(),
                    next: None,
                }));
            }
        }
        let photo = cpui::Bitmap::from_rgba(160, 160, [0, 255, 0, 255].repeat(160 * 160))
            .ok_or_else(|| anyhow::anyhow!("avatar"))?;
        app.covers.seed_avatar("fixture/face", photo);
        let mut pixels = [255, 0, 0, 255].repeat(1200 * 200);
        pixels[1200 * 40 * 4..1200 * 160 * 4]
            .copy_from_slice(&[50, 90, 150, 255].repeat(1200 * 120));
        let banner =
            cpui::Bitmap::from_rgba(1200, 200, pixels).ok_or_else(|| anyhow::anyhow!("banner"))?;
        app.covers.seed_banner("fixture/banner", banner);
        Ok(app)
    }

    fn top(ctx: &cpui::Context, label: &str) -> anyhow::Result<f64> {
        ctx.accessibility()
            .nodes
            .into_iter()
            .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .map(|b| b.y0)
            .ok_or_else(|| anyhow::anyhow!("missing {label}"))
    }

    #[test]
    fn space_profile_scrolls_with_content_and_stops_at_tabs() -> anyhow::Result<()> {
        let mut app = space_browser(42)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1419., 800., 1., &crate::options(false).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let tab = top(&ctx, "投稿")?;
        let first = top(&ctx, "示例作者 1 · 12-28")?;
        ctx.input.pointer = Some((670., 655.));
        ctx.input.scroll = 60.;
        ctx.frame(&mut screen, &mut app);
        let delta = tab - top(&ctx, "投稿")?;
        assert!((delta - 60.).abs() < 1., "{delta}");
        assert!((first - top(&ctx, "示例作者 1 · 12-28")? - delta).abs() < 1.);
        ctx.frame(&mut screen, &mut app);
        assert!(top(&ctx, "返回")? < 65.);
        ctx.input.scroll = 260.;
        ctx.frame(&mut screen, &mut app);
        let pinned = top(&ctx, "投稿")?;
        assert!(pinned < 110. && pinned > top(&ctx, crate::space::SEARCH)?);
        ctx.input.scroll = 300.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(pinned, top(&ctx, "投稿")?);
        ctx.input.scroll = -1000.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(tab, top(&ctx, "投稿")?);
        assert_eq!(first, top(&ctx, "示例作者 1 · 12-28")?);
        ctx.frame(&mut screen, &mut app);
        assert!(top(&ctx, "返回")? > 65.);
        ctx.input.pointer = None;
        for key in ['i', 'j', 'j'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        assert_eq!(pinned, top(&ctx, "投稿")?);
        assert!(top(&ctx, "示例作者 13 · 12-28")? < 760.);
        Ok(())
    }

    #[test]
    fn space_dynamics_restore_scroll_and_reset_on_filter() -> anyhow::Result<()> {
        let mut app = space_browser(7)?;
        app.browse(Feed::Dynamics(7));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1419., 660., 1., &crate::options(false).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let tab = top(&ctx, "动态")?;
        let caption = top(&ctx, "分享一段 Rust 实验")?;
        ctx.input.pointer = Some((700., 520.));
        ctx.input.scroll = 85.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(tab - top(&ctx, "动态")?, 85.);
        assert_eq!(caption - top(&ctx, "分享一段 Rust 实验")?, 85.);
        ctx.input.scroll = 500.;
        ctx.frame(&mut screen, &mut app);
        let pinned = top(&ctx, "动态")?;
        assert!(pinned < 110., "{pinned}");
        let post = top(&ctx, "第二条动态")?;
        click_control(&mut ctx, &mut screen, &mut app, "投稿")?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(tab, top(&ctx, "动态")?);
        click_control(&mut ctx, &mut screen, &mut app, "动态")?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(pinned, top(&ctx, "动态")?);
        assert_eq!(post, top(&ctx, "第二条动态")?);
        app.history
            .back_mut()
            .ok_or_else(|| anyhow::anyhow!("missing space"))?
            .set_filter("无匹配");
        ctx.frame(&mut screen, &mut app);
        assert_eq!(tab, top(&ctx, "动态")?);
        Ok(())
    }

    #[test]
    fn personal_space_layout_and_actions() -> anyhow::Result<()> {
        for mid in [42, 7] {
            let mut app = space_browser(mid)?;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(1419., 998., 1.75, &crate::options(false).fonts)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |label: &str| {
                nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label}"))
            };
            let avatar = nodes
                .iter()
                .find(|(_, n)| n.label() == Some("示例用户_example"))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing avatar"))?;
            assert!((avatar.width() - 72.).abs() < 1.);
            assert!((avatar.y0 - 201.).abs() < 1.);
            assert!((bounds("返回")?.x0 - 91.).abs() < 1.);
            assert!(bounds(crate::space::SEARCH)?.y1 < bounds("返回")?.y0);
            let shot = screen.snapshot();
            let pixel = |x: f32, y: f32| {
                shot.pixels[(y * 1.75) as usize * shot.width as usize + (x * 1.75) as usize]
                    & 0x00ff_ffff
            };
            assert_eq!(pixel(135., 238.), 0x00ff00);
            for y in [95., 155., 215.] {
                assert_eq!(pixel(600., y), 0x325a96, "banner crop at {y}");
            }
            assert!(bounds("LV6")?.x0 > avatar.x1);
            assert!(bounds("示例签名")?.y1 < bounds("投稿")?.y0);
            for (count, label) in [("2828", "关注数"), ("507", "粉丝数"), ("3275", "获赞数")]
            {
                assert!(bounds(count)?.y1 < bounds(label)?.y0);
            }
            assert!(bounds("合集和系列")?.y1 < bounds("最新发布")?.y0);
            assert!(bounds("共 123 个投稿")?.x0 > bounds("最多播放")?.x1);
            let title = bounds("第 1 期：视频标题足够长时最多显示两行，保留作者信息")?;
            assert!((title.width() - 206.).abs() < 1.);
            assert!((title.y0 - 520.).abs() < 2.);
            assert_eq!(
                app.history.back().map(|grid| grid.position.columns),
                Some(6)
            );
            assert_eq!(bounds("年度大会员").is_ok(), mid == 42);
            for label in ["已关注", "发消息", "bilibili 知名游戏UP主"] {
                assert_eq!(bounds(label).is_ok(), mid != 42, "{label}");
            }
            if mid == 7 {
                click_control(&mut ctx, &mut screen, &mut app, "已关注")?;
                click_control(&mut ctx, &mut screen, &mut app, "取消")?;
                click_control(&mut ctx, &mut screen, &mut app, "发消息")?;
                assert!(matches!(app.page, crate::Page::Messages));
            } else {
                click_control(&mut ctx, &mut screen, &mut app, "最多播放")?;
                let plays = Feed::SpaceSearch(
                    42,
                    rigili_bilibili::api::space::SpaceVideoOrder::Plays,
                    String::new(),
                );
                assert_eq!(app.history.back().map(Grid::feed), Some(&plays));
                for (key, expected) in [('[', Feed::Dynamics(42)), (']', plays)] {
                    ctx.frame(&mut screen, &mut app);
                    ctx.input.push_shortcut(Shortcut::new(key));
                    ctx.frame(&mut screen, &mut app);
                    assert_eq!(app.history.back().map(Grid::feed), Some(&expected));
                }
                struct WithCollections(crate::Desktop);
                impl cpui::App for WithCollections {
                    fn ui(&mut self, ui: &mut Ui<'_>) {
                        self.0.ui(ui);
                        self.0.library.seed_collections();
                    }
                }
                let mut fixture = WithCollections(app);
                click_control(&mut ctx, &mut screen, &mut fixture, "合集和系列")?;
                let mut app = fixture.0;
                assert!(app.library.in_collections());
                ctx.frame(&mut screen, &mut app);
                let directory = ctx.accessibility().nodes;
                for label in ["示例合集", "示例系列"] {
                    assert!(
                        directory.iter().any(|(_, n)| n.value() == Some(label)),
                        "{label}"
                    );
                }
                let mut screen =
                    cpui::Offscreen::with_fonts(1419., 920., 1., &crate::options(false).fonts)?;
                ctx.frame(&mut screen, &mut app);
                let expanded = top(&ctx, "合集和系列")?;
                ctx.input.pointer = Some((700., 500.));
                ctx.input.scroll = 2000.;
                ctx.frame(&mut screen, &mut app);
                let bottom = top(&ctx, "合集和系列")?;
                assert!(bottom > 110. && bottom < expanded, "{bottom} {expanded}");
                for _ in 0..3 {
                    ctx.frame(&mut screen, &mut app);
                    assert_eq!(bottom, top(&ctx, "合集和系列")?);
                }
                click_control(&mut ctx, &mut screen, &mut app, "返回")?;
                assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Popular));
                assert!(!app.library.in_collections());
            }
        }
        Ok(())
    }

    #[test]
    fn space_dynamics_center_posts_and_filter_the_caption_of_a_video() -> anyhow::Result<()> {
        let mut app = space_browser(7)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1419., 998., 1., &crate::options(false).fonts)?;
        click_control(&mut ctx, &mut screen, &mut app, "动态")?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |label: &str| {
            nodes
                .iter()
                .find(|(_, n)| n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))
        };
        let caption = bounds("分享一段 Rust 实验")?;
        assert!((caption.width() - 808.).abs() < 2., "{caption:?}");
        assert!((caption.x0 - 333.).abs() < 2., "{caption:?}");
        assert!(bounds("两小时前")?.y1 < caption.y0);
        assert!(caption.y1 < bounds("视频稿件")?.y0);
        assert!(bounds("07:32")?.y1 < bounds("第二条动态")?.y0);
        assert!(!nodes.iter().any(|(_, n)| n.label() == Some("最多播放")));
        let grid = app
            .history
            .back_mut()
            .ok_or_else(|| anyhow::anyhow!("missing dynamics"))?;
        assert_eq!(grid.position.columns, 1);
        grid.set_filter("rust");
        assert_eq!(grid.displayed_len(), 1);
        assert_eq!(grid.items[grid.item_index(0)].title, "视频稿件");
        Ok(())
    }

    #[test]
    fn long_space_names_leave_room_for_visitor_actions() -> anyhow::Result<()> {
        let mut app = space_browser(9)?;
        let mut ctx = cpui::Context::new(crate::theme());
        for width in [1419., 900., 720.] {
            let mut screen =
                cpui::Offscreen::with_fonts(width, 760., 1., &crate::options(false).fonts)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |label: &str| {
                nodes
                    .iter()
                    .find(|(_, n)| n.value() == Some(label) || n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label} at {width}"))
            };
            let vip = bounds("年度大会员")?;
            assert!(vip.height() <= 21. && vip.width() >= 59., "{vip:?}");
            assert!(bounds("LV6")?.x1 < vip.x0);
            assert!(vip.x1 < bounds("2828")?.x0);
            assert!(bounds("3275")?.x1 < bounds("已关注")?.x0);
            assert!(bounds("发消息")?.x1 < f64::from(width));
            if width >= 900. {
                let official = bounds(&"较长的机构认证信息".repeat(5))?;
                assert!(official.height() <= 21. && official.x1 < bounds("2828")?.x0);
            }
        }
        Ok(())
    }

    #[test]
    fn small_space_keeps_controls_and_uploads_visible() -> anyhow::Result<()> {
        for mid in [42, 7] {
            let mut app = space_browser(mid)?;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(720., 440., 1., &crate::options(false).fonts)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            for label in [
                "返回",
                "关注数",
                "获赞数",
                "投稿",
                "最多播放",
                "共 123 个投稿",
            ] {
                let b = nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label}"))?;
                assert!(b.x0 >= 48. && b.x1 < 720. && b.y1 < 360., "{label}: {b:?}");
            }
            assert!(nodes.iter().any(
                |(_, n)| n.value() == Some("03:15") && n.bounds().is_some_and(|b| b.y1 < 440.)
            ));
        }
        Ok(())
    }

    #[test]
    fn mine_shows_default_videos_and_switches_to_created_folders() -> anyhow::Result<()> {
        let mut app = signed_in_browser([
            Feed::Following,
            Feed::Folders,
            Feed::FAVORITES,
            Feed::Popular,
        ])?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen =
            cpui::Offscreen::with_fonts(1419., 998., 1., &crate::options(false).fonts)?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new('2'));
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::FAVORITES));
        assert_eq!(app.history.back().map(|g| g.position.columns), Some(6));
        let profile = ctx.accessibility().nodes;
        for name in [
            "我的关注",
            "个人空间 >",
            "默认收藏夹",
            "我的收藏与订阅",
            "我的追番",
            "我的追剧",
        ] {
            assert!(
                profile.iter().any(|(_, node)| node.label() == Some(name)),
                "missing {name}"
            );
        }
        click_control(&mut ctx, &mut screen, &mut app, "我的关注")?;
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Following));
        click_control(&mut ctx, &mut screen, &mut app, "我的收藏")?;
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::FAVORITES));
        click_control(&mut ctx, &mut screen, &mut app, "我创建的收藏夹")?;
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Folders));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history.back().map(|g| g.position.columns), Some(6));
        let mut screen = cpui::Offscreen::with_fonts(720., 440., 1., &crate::options(false).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.history.back().map(|g| g.position.columns), Some(3));
        click_control(&mut ctx, &mut screen, &mut app, "+ 新建收藏夹")?;
        click_control(&mut ctx, &mut screen, &mut app, "取消")?;
        ctx.input.push_shortcut(Shortcut::new('[').shift());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::FAVORITES));
        click_control(&mut ctx, &mut screen, &mut app, "离线缓存")?;
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Offline));
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::FAVORITES));
        Ok(())
    }

    #[test]
    fn folder_details_open_and_return_to_the_correct_directory() -> anyhow::Result<()> {
        for (directory, collected) in [(Feed::Folders, false), (Feed::CollectedFolders, true)] {
            let detail = Feed::Folder(
                feed::Folder::Named {
                    id: 1,
                    title: "收藏夹 1".into(),
                    collected,
                },
                String::new(),
            );
            let mut app = signed_in_browser([detail.clone(), directory.clone()])?;
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(980., 660., 1.)?;
            ctx.frame(&mut screen, &mut app);
            for key in ['i', 'o'] {
                ctx.input.push_shortcut(Shortcut::new(key));
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(app.history.back().map(Grid::feed), Some(&detail));
            click_control(&mut ctx, &mut screen, &mut app, "← 返回")?;
            assert_eq!(app.history.back().map(Grid::feed), Some(&directory));
        }
        Ok(())
    }

    #[test]
    fn subscribed_season_opens_its_own_grid_and_returns_to_subscriptions() -> anyhow::Result<()> {
        let detail = Feed::Folder(
            feed::Folder::UgcSeason {
                id: 1,
                title: "测试合集".into(),
            },
            String::new(),
        );
        let mut app = signed_in_browser([detail.clone(), Feed::CollectedFolders])?;
        let grid = app.history.back_mut().expect("subscriptions");
        grid.items.clear();
        grid.finish(Ok(Page {
            items: vec![
                card("测试合集", Target::UgcSeason(1)),
                card("普通收藏夹", Target::Folder(1)),
                card("重复合集", Target::UgcSeason(1)),
            ],
            next: None,
        }));
        assert_eq!(grid.items.len(), 2);
        assert_eq!(
            grid.folder(&Target::Folder(1)),
            Some(feed::Folder::Named {
                id: 1,
                title: "普通收藏夹".into(),
                collected: true,
            })
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(980., 660., 1.)?;
        ctx.frame(&mut screen, &mut app);
        for key in ['i', 'o'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.history.back().map(Grid::feed), Some(&detail));
        ctx.frame(&mut screen, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("取消收藏合集"))
        );
        app.subscriptions.respond(1, false, Ok(()));
        ctx.frame(&mut screen, &mut app);
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("收藏合集"))
        );
        click_control(&mut ctx, &mut screen, &mut app, "← 返回")?;
        assert_eq!(
            app.history.back().map(Grid::feed),
            Some(&Feed::CollectedFolders)
        );
        let grid = app.history.back().expect("subscription directory");
        assert_eq!(grid.items.len(), 1);
        assert_eq!(grid.items[0].target, Target::Folder(1));
        assert_eq!(grid.selection.index, Some(0));
        Ok(())
    }

    #[test]
    fn guest_mine_offers_login_without_loading_a_private_grid() -> anyhow::Result<()> {
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            crate::Playback::default(),
        )?;
        app.browse(Feed::FAVORITES);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        click_control(&mut ctx, &mut screen, &mut app, "扫码登录")?;
        assert!(matches!(app.page, crate::Page::Account(_)));
        assert!(!app.history[1].page.is_pending());
        Ok(())
    }

    #[test]
    fn cached_history_refreshes_on_reentry_and_focus_but_not_every_frame() -> anyhow::Result<()> {
        let mut app = signed_in_browser([Feed::History, Feed::Popular])?;
        app.back();
        let grid = app
            .history
            .back_mut()
            .ok_or_else(|| anyhow::anyhow!("missing history"))?;
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        let (tx, page) = RequestAction::controlled();
        grid.page = page;
        app.browse(Feed::History);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history[1].items.len(), 42);
        let latest = card(
            "刚刚看过",
            Target::History {
                bvid: "BV2".into(),
                cid: 8,
            },
        );
        assert!(
            tx.send(Ok(feed::Fetched {
                page: Page {
                    items: vec![latest.clone()],
                    next: None
                },
                space_total: None,
                watch_later: None,
            }))
            .is_ok()
        );
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.history[1].items, [latest]);
        assert!(app.history[1].request_cursor(false).is_none());
        ctx.set_window_focused(false);
        ctx.frame(&mut screen, &mut app);
        ctx.set_window_focused(true);
        assert_eq!(
            app.history[1].request_cursor(false),
            Some(Cursor::default())
        );
        let (stale, page) = RequestAction::controlled();
        app.history[1].page = page;
        app.browse(Feed::Popular);
        assert!(stale.send(Err("过期".into())).is_err());
        app.browse(Feed::History);
        let grid = app
            .history
            .back_mut()
            .ok_or_else(|| anyhow::anyhow!("missing history"))?;
        assert_eq!(grid.request_cursor(false), Some(Cursor::default()));
        Ok(())
    }

    #[test]
    fn browser_panels_and_local_filters_preserve_the_underlying_grid() -> anyhow::Result<()> {
        let mut app = signed_in_browser([Feed::Popular, Feed::History])?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new('/'));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        ctx.input.text = "第 12 期".into();
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new(cpui::Key::Enter));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history[2].filter(), "第 12 期");
        assert_eq!(app.history[2].displayed_len(), 1);
        let id = app.history[2].id;
        let press = |ctx: &mut cpui::Context,
                     screen: &mut cpui::Offscreen,
                     app: &mut crate::Desktop,
                     key| {
            ctx.input.push_shortcut(key);
            ctx.frame(screen, app);
            ctx.frame(screen, app);
        };
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('i'));
        assert!(app.history[2].selection.active);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('2').shift());
        assert!(matches!(app.page, crate::Page::Messages));

        press(&mut ctx, &mut screen, &mut app, Shortcut::new('o'));
        assert!(!app.playback.has_tab());
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert!(matches!(app.page, crate::Page::Grid));
        assert_eq!(app.history[2].id, id);
        assert!(app.history[2].selection.active);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert!(!app.history[2].selection.active);
        assert_eq!(app.history[2].filter(), "第 12 期");
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert!(app.history[2].filter().is_empty());
        assert_eq!(app.history[2].displayed_len(), 42);
        app.client = Arc::new(Client::with_data_dir(None)?);
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('1').shift());
        assert!(matches!(app.page, crate::Page::Account(_)));

        press(
            &mut ctx,
            &mut screen,
            &mut app,
            Shortcut::new(cpui::Key::Escape),
        );
        assert!(matches!(app.page, crate::Page::Account(_)));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert!(matches!(app.page, crate::Page::Grid));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Popular));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('/').shift());
        assert!(matches!(app.page, crate::Page::Help));
        press(
            &mut ctx,
            &mut screen,
            &mut app,
            Shortcut::new(cpui::Key::Escape),
        );
        assert!(matches!(app.page, crate::Page::Help));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('b'));
        assert!(matches!(app.page, crate::Page::Grid));
        press(&mut ctx, &mut screen, &mut app, Shortcut::new('/').shift());
        for (point, inside) in [((110., 42.), true), ((690., 28.), false)] {
            ctx.input.pointer = Some(point);
            (ctx.input.pressed, ctx.input.down) = (true, true);
            ctx.frame(&mut screen, &mut app);
            (ctx.input.released, ctx.input.down) = (true, false);
            assert!(!ctx.frame(&mut screen, &mut app).request_close);
            assert_eq!(matches!(app.page, crate::Page::Help), inside);
        }
        assert!(matches!(app.page, crate::Page::Grid));
        assert_eq!(app.history.back().map(Grid::feed), Some(&Feed::Popular));
        Ok(())
    }

    #[tokio::test]
    async fn desktop_opens_a_separate_player_and_keeps_the_grid() -> anyhow::Result<()> {
        use cpui::{App, Window};
        let mut app = crate::Desktop::with_state(
            Client::with_data_dir(None)?,
            crate::Navigation::default(),
            crate::Playback::default(),
        )?;
        let grid = app
            .history
            .back_mut()
            .ok_or_else(|| anyhow::anyhow!("missing home"))?;
        let id = grid.id;
        let items = (0..60)
            .map(|i| Card {
                title: format!(
                    "第 {} 期：视频标题足够长时最多显示两行，保留作者信息",
                    i + 1
                ),
                subtitle: "示例作者 · 12-28".into(),
                cover: String::new(),
                target: Target::Local(format!("{i}.mp4")),
                author: None,
                row: None,
                overlay: Some(CardOverlay::video(
                    "1.2万".into(),
                    "48".into(),
                    "03:15".into(),
                )),
            })
            .collect();
        grid.finish(Ok(Page { items, next: None }));
        let mut ctx = cpui::Context::new(crate::theme());

        let mut screen = cpui::Offscreen::new(1222.4, 859.2, 1.25)?;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.history[0].position.columns, 6);
        assert_eq!(app.history[0].position.height, 186.);

        ctx.input.pointer = Some((1150., 110.));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        let clicked = ctx.frame(&mut screen, &mut app);
        assert_eq!(clicked.open_windows.len(), 1);
        assert_eq!(clicked.open_windows[0].0, app.windows.player);
        assert!(clicked.open_windows[0].1.fullscreen);
        assert!(app.playback.has_tab());
        ctx.set_windows(Window::MAIN, &[Window::MAIN, app.windows.player]);
        ctx.input.pointer = None;
        ctx.input.push_shortcut(Shortcut::new('i'));
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new('o').shift());
        let output = ctx.frame(&mut screen, &mut app);
        let player = app.windows.player;
        assert_ne!(player, Window::MAIN);
        assert_eq!(output.open_windows.len(), 1);
        assert_eq!(output.open_windows[0].0, player);
        assert!(matches!(app.page, crate::Page::Grid));
        assert!(app.playback.has_tab());
        let mut other = cpui::Context::new(crate::theme());
        other.set_windows(player, &[Window::MAIN, player]);
        other.input.push_shortcut(Shortcut::new('s'));
        let output = other.frame(&mut screen, &mut app);
        assert_eq!(output.open_windows[0].0, Window::MAIN);
        assert!(!output.open_windows[0].1.fullscreen);
        assert!(!output.request_close && app.playback.has_tab());
        other.input.push_shortcut(Shortcut::new('w').ctrl());
        assert!(!other.frame(&mut screen, &mut app).request_close);
        other.input.push_shortcut(Shortcut::new('w').ctrl());
        assert!(other.frame(&mut screen, &mut app).request_close);
        assert!(app.close_requested(player));
        assert!(!app.playback.has_tab());
        assert_eq!(app.history[0].id, id);
        assert_eq!(app.history[0].selection.index, Some(0));
        ctx.set_windows(Window::MAIN, &[Window::MAIN]);
        let mut compact = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.frame(&mut compact, &mut app);
        assert_eq!(app.history[0].position.columns, 3);
        ctx.input.pointer = Some((689., 28.));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut compact, &mut app);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        assert!(ctx.frame(&mut compact, &mut app).request_close);
        Ok(())
    }

    #[test]
    fn cover_stats_fade_smoothly_at_fractional_scales() -> anyhow::Result<()> {
        struct CoverStats;
        impl cpui::App for CoverStats {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let layout = Layout::new(208., 1.);
                let stats = CardOverlay::video("42".into(), String::new(), "01:23".into());
                ui.stack()
                    .size(layout.width, layout.cover_height)
                    .bg(Color::hex(0xffffff))
                    .children(|ui| cover_overlay(ui, &stats, layout));
            }
        }

        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(208., 117., scale)?;
            ctx.frame(&mut screen, &mut CoverStats);
            let shot = screen.snapshot();
            for (y, row) in shot.pixels.chunks_exact(shot.width as usize).enumerate() {
                let position = ((y as f32 + 0.5) / scale - 83.) / 34.;
                let expected = 255. * (1. - 0.75 * position.clamp(0., 1.));
                let actual = (row[row.len() / 2] & 255) as f32;
                assert!(
                    (expected - actual).abs() < 5.,
                    "{scale}× row {y}: {actual} vs {expected}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn home_grid_hits_only_video_covers_and_highlights_the_title_separately() -> anyhow::Result<()>
    {
        struct Gallery {
            grid: Grid,
            covers: Covers,
            hovered: Option<(Slot, u32)>,
        }

        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.hovered = self
                    .grid
                    .show(ui, &mut self.covers, &WatchLater::default(), None, true)
                    .hovered;
            }
        }

        let mut grid = Grid::new(Feed::Recommend);
        let mut first = video("BV1", 1);
        first.title = "Home video".into();
        first.overlay = Some(CardOverlay::video(
            "1234".into(),
            "56".into(),
            "01:23".into(),
        ));
        let mut items = vec![first, card("直播", Target::Live(42))];
        items.extend((3..=7).map(|i| video(&format!("BV{i}"), i)));
        grid.finish(Ok(Page { items, next: None }));
        let mut app = Gallery {
            grid,
            covers: Covers::new()?,
            hovered: None,
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(1134.4, 320.0, 1.25)?;
        ctx.frame(&mut target, &mut app);
        let snapshot = target.snapshot();
        let pixel = |x: usize, y: usize| snapshot.pixels[y * snapshot.width as usize + x] & 0xff;
        assert!(pixel(110, 97) < pixel(110, 50));
        let title_is_pink = |snapshot: &cpui::Snapshot| {
            snapshot
                .pixels
                .chunks_exact(snapshot.width as usize)
                .skip(135)
                .take(46)
                .any(|row| {
                    row[..220]
                        .iter()
                        .any(|&p| ((p >> 16) & 255) > ((p >> 8) & 255) + 40)
                })
        };
        assert!(!title_is_pink(snapshot));
        let title = Layout::new(1134.4, 1.).title_range();
        for gap in [title.start - 3., title.end + 3.] {
            ctx.input.pointer = Some((50., gap));
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            assert!(!title_is_pink(target.snapshot()));
            ctx.input.pointer = Some((50., title.start + 7.));
            assert!(ctx.pointer_moved(), "entering title from y={gap}");
            ctx.frame(&mut target, &mut app);
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.hovered, None);
            assert!(title_is_pink(target.snapshot()));
            ctx.input.pointer = Some((55., title.start + 7.));
            assert!(!ctx.pointer_moved());
        }
        for (pointer, expected) in [
            (Some((50.0, 50.0)), Some((Slot::Item(0), 222))),
            (Some((50.0, 92.0)), Some((Slot::Item(0), 222))),
            (Some((50.0, 155.0)), None),
            (Some((183.0, 50.0)), None),
            (Some((300.0, 50.0)), None),
            (Some((1100.0, 50.0)), Some((Slot::Item(5), 222))),
            (Some((50.0, 180.0)), None),
            (Some((50.0, 190.0)), Some((Slot::Item(6), 222))),
            (None, None),
            (Some((50.0, 50.0)), Some((Slot::Item(0), 222))),
        ] {
            ctx.input.pointer = pointer;
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.hovered, expected);
        }
        assert!(!title_is_pink(target.snapshot()));
        ctx.set_window_focused(false);
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.hovered, None);
        Ok(())
    }

    #[test]
    fn offscreen_grid_restores_scroll_and_respects_text_focus() -> anyhow::Result<()> {
        struct Gallery {
            grid: Grid,
            covers: Covers,
            hidden: bool,
            input: Option<String>,
        }

        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(text) = &mut self.input {
                    ui.text_input(text).autofocus();
                }
                if !self.hidden {
                    let interaction =
                        self.grid
                            .show(ui, &mut self.covers, &WatchLater::default(), None, true);
                    assert!(!interaction.near_end);
                }
            }
        }

        let mut grid = Grid::new(Feed::Popular);
        assert_ne!(grid.id, Grid::new(Feed::Popular).id);
        grid.finish(Ok(more(
            (1..=100).map(|i| video(&format!("BV{i}"), i)).collect(),
        )));
        let mut app = Gallery {
            grid,
            covers: Covers::new()?,
            hidden: false,
            input: None,
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(496.0, 320.0, 1.0)?;
        ctx.frame(&mut target, &mut app);
        for key in ['i', 'j', 'j', 'j'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut app);
        }
        ctx.frame(&mut target, &mut app);
        let first = app.grid.position.first;
        let within = app.grid.position.within;
        assert!(first > 0);
        app.hidden = true;
        ctx.frame(&mut target, &mut app);
        app.hidden = false;
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.grid.position.first, first);
        assert!((app.grid.position.within - within).abs() < 1.0);
        app.input = Some(String::new());
        ctx.frame(&mut target, &mut app);
        let selected = app.grid.selection.index;
        ctx.input.push_shortcut(Shortcut::new('j'));
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.grid.selection.index, selected);
        Ok(())
    }
}

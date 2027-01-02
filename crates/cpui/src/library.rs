use std::{collections::HashSet, sync::Arc};

use cpui::{CursorIcon, Shortcut, Ui};
use rigili_bilibili::api::space::SpaceVideoOrder;
use rigili_bilibili::{ApiError, Client, CollectionArchives, FavFolder, Nav, SpaceCollections};

use crate::{
    Action, Target,
    covers::Covers,
    feed::{Feed, Folder},
    navigation::{self, inset},
    request::{ApiAction, Load},
    space::{self, Profile, Tab},
    subscriptions::{Button as SeasonButton, Subscriptions},
    tooltip::Hint,
    watch_later::{Button as LaterButton, WatchLater},
};

pub(crate) struct View<'a> {
    pub(crate) feed: &'a Feed,
    pub(crate) viewer: Option<&'a Nav>,
    pub(crate) total: Option<u64>,
    pub(crate) keyword: &'a str,
    pub(crate) interactive: bool,
    pub(crate) scroll: &'a mut space::ProfileScroll,
}

struct Media<'a> {
    covers: &'a mut Covers,
    later: &'a WatchLater,
    subscriptions: &'a mut Subscriptions,
}

#[derive(Default)]
pub(crate) struct Library {
    feed: Option<Feed>,

    account: Option<u64>,
    profile: Profile,
    pub(crate) toolbar_back: bool,
    order: SpaceVideoOrder,
    browser: Option<Browser>,
    folders: Folders,
}

impl Library {
    pub(crate) fn folder_actions(&mut self, ui: &mut Ui<'_>) {
        if self.folders.editor.is_some() {
            return;
        }
        if ui.button("+ 新建收藏夹").small().primary().clicked() {
            self.folders.editor = Some(Editor::Create {
                title: String::new(),
                private: false,
            });
            ui.request_repaint();
        }
        if ui.button("收藏夹排序").small().ghost().clicked() {
            self.folders.editor = Some(Editor::Sort(Load::Idle));
            ui.request_repaint();
        }
    }

    pub(crate) fn in_collections(&self) -> bool {
        self.browser.is_some()
    }

    pub(crate) fn back(&mut self) -> bool {
        if std::mem::take(&mut self.profile.confirming) {
            return true;
        }
        if self.folders.editor.is_some() {
            if !self.folders.saving.is_pending() {
                self.folders = Folders::default();
            }
            return true;
        }
        let Some(browser) = &mut self.browser else {
            return false;
        };
        let listing = match &mut browser.detail {
            Some((_, _, detail)) => detail,
            None => &mut browser.directory,
        };
        if listing.selected.take().is_none() {
            self.leave_collection();
        }
        true
    }

    fn leave_collection(&mut self) {
        if let Some(browser) = &mut self.browser
            && browser.detail.take().is_some()
        {
            browser.directory.reset_scroll = true;
        } else {
            self.browser = None;
        }
    }

    pub(crate) fn reload_space(&mut self) {
        self.profile.reload();
        if let Some(browser) = &mut self.browser {
            browser.reload();
        }
    }

    pub(crate) fn collection_search(&mut self, ui: &mut Ui<'_>, focus: bool) {
        if let Some(browser) = &mut self.browser {
            browser.search(ui, focus);
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_space(
        &mut self,
        feed: &Feed,
        account: Option<u64>,
        info: rigili_bilibili::SpaceProfile,
    ) {
        self.sync(feed, account);
        self.profile = Profile::fixture(info);
    }

    #[cfg(test)]
    pub(crate) fn seed_collections(&mut self) {
        if let Some(browser) = &mut self.browser
            && browser.directory.page == 0
        {
            let mut response = SpaceCollections::default();
            let mut season = rigili_bilibili::SeasonEntry::default();
            season.meta.season_id = 1;
            season.meta.name = "示例合集".into();
            let mut series = rigili_bilibili::SeriesEntry::default();
            series.meta.series_id = 2;
            series.meta.name = "示例系列".into();
            response.items_lists.seasons_list.push(season);
            response.items_lists.series_list.push(series);
            browser.directory.append(Batch::directory(response));
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        view: View<'_>,
        covers: &mut Covers,
        later: &WatchLater,
        subscriptions: &mut Subscriptions,
    ) -> (bool, Option<Action>) {
        let feed = view.feed;
        let scope = match feed {
            Feed::Space(mid) | Feed::SpaceSearch(mid, ..) | Feed::Dynamics(mid) => *mid,
            Feed::Folder(Folder::Named { id, .. } | Folder::UgcSeason { id, .. }, _) => *id,
            Feed::Folders => 0,
            _ => {
                if self.feed.is_some() {
                    *self = Self::default();
                }
                return (false, None);
            }
        };
        let account = client.account_uid().ok().filter(|&id| id != 0);
        self.sync(feed, account);
        let key = ("library", std::mem::discriminant(feed), scope, account);
        ui.key(key, |ui| match feed {
            Feed::Folders => ui.with_theme(ui.theme().compact(), |ui| {
                self.folders.ui(ui, client, account)
            }),
            Feed::Folder(folder, _) => ui.with_theme(ui.theme().compact(), |ui| {
                (false, toolbar(ui, folder, client, subscriptions))
            }),
            _ => self.space(
                ui,
                client,
                scope,
                view,
                Media {
                    covers,
                    later,
                    subscriptions,
                },
            ),
        })
    }

    fn sync(&mut self, feed: &Feed, account: Option<u64>) {
        if self.feed.as_ref() == Some(feed) && self.account == account {
            return;
        }
        let same_space = feed.space_mid().is_some()
            && self.feed.as_ref().and_then(Feed::space_mid) == feed.space_mid();
        if !same_space || self.account != account {
            *self = Self::default();
        } else {
            self.browser = None;
            self.profile.confirming = false;
        }
        if matches!(feed, Feed::Space(_) | Feed::SpaceSearch(..)) {
            self.order = feed.space_order();
        }
        self.feed = Some(feed.clone());
        self.account = account;
    }

    fn space(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        mid: u64,
        view: View<'_>,
        media: Media<'_>,
    ) -> (bool, Option<Action>) {
        let View {
            feed,
            viewer,
            total,
            keyword,
            interactive,
            scroll,
        } = view;
        let (width, height) = ui.window_size();
        let pad = inset(width);
        let (top, gap) = if height < 620. { (8., 8.) } else { (pad, 16.) };
        let tab = if self.browser.is_some() {
            Tab::Collections
        } else if matches!(feed, Feed::Dynamics(_)) {
            Tab::Dynamics
        } else {
            Tab::Videos
        };
        let (scroll, detail) = match &mut self.browser {
            Some(browser) => match &mut browser.detail {
                Some((_, _, detail)) => (&mut detail.profile, true),
                None => (&mut browser.directory.profile, false),
            },
            None => (scroll, false),
        };
        let mut next = None;
        let mut action = ui.column().w_fill().px(pad).gap(gap).children(|ui| {
            let action = scroll.header(ui, interactive, top, gap, |ui| {
                self.profile.ui(
                    ui,
                    client,
                    media.covers,
                    space::Header {
                        mid,
                        account: self.account,
                        viewer,
                        toolbar_back: self.toolbar_back,
                    },
                )
            });
            let toolbar_back = scroll.toolbar_back(top);
            if self.toolbar_back != toolbar_back {
                self.toolbar_back = toolbar_back;
                ui.request_repaint();
            }
            if !detail {
                next = tab.ui(ui);
            }
            if tab == Tab::Videos {
                action.or(space::order(ui, feed, total))
            } else {
                action
            }
        });
        if let Some(tab) = next
            && interactive
        {
            ui.request_repaint();
            match tab {
                Tab::Collections => {
                    let mut browser = Browser::default();
                    browser.directory.filter(keyword.to_owned());
                    browser.directory.draft = keyword.to_owned();
                    self.browser = Some(browser);
                    return (true, action);
                }
                Tab::Videos | Tab::Dynamics => {
                    let query = self
                        .browser
                        .take()
                        .map_or_else(|| keyword.to_owned(), |browser| browser.directory.query);
                    action = Some(if tab == Tab::Dynamics {
                        Action::SpaceDynamics(mid, query)
                    } else {
                        Action::Browse(uploads(mid, self.order, &query))
                    });
                }
            }
        }
        let Some(browser) = &mut self.browser else {
            return (false, action);
        };
        let result = browser.ui(ui, client, mid, Some(media), interactive);
        if matches!(result, Some(Action::Open(Target::Space(_)))) {
            self.browser = None;
        }
        (true, action.or(result))
    }
}

pub(crate) fn filtered_feed(feed: &Feed, keyword: &str, order: SpaceVideoOrder) -> Option<Feed> {
    let keyword = keyword.trim();
    let next = match feed {
        Feed::Folder(folder, _) => Feed::Folder(folder.clone(), keyword.to_owned()),
        Feed::Space(mid) | Feed::SpaceSearch(mid, ..) => uploads(*mid, order, keyword),
        _ => return None,
    };
    (next != *feed).then_some(next)
}

fn uploads(mid: u64, order: SpaceVideoOrder, keyword: &str) -> Feed {
    if keyword.is_empty() && order == SpaceVideoOrder::Latest {
        Feed::Space(mid)
    } else {
        Feed::SpaceSearch(mid, order, keyword.to_owned())
    }
}

fn toolbar(
    ui: &mut Ui<'_>,
    folder: &Folder,
    client: &Arc<Client>,
    subscriptions: &mut Subscriptions,
) -> Option<Action> {
    let (title, button) = match folder {
        Folder::Default => return None,
        Folder::Named { title, .. } => (title, None),
        Folder::UgcSeason { id, title } => (
            title,
            (*id != 0).then(|| subscriptions.button(ui, client, *id, None)),
        ),
    };
    let pad = inset(ui.window_size().0);
    let action = ui
        .row()
        .w_fill()
        .px(pad)
        .py(6)
        .gap(8)
        .items_center()
        .children(|ui| {
            let back = ui
                .button("← 返回")
                .ghost()
                .response()
                .hint(ui, "返回上一页  B")
                .clicked()
                .then_some(Action::Back);
            ui.text(title).w_fill().truncate();
            back.or(button.and_then(|button| button.ui(ui)))
        });
    ui.separator();
    action
}

pub(crate) fn failure(error: &ApiError) -> &'static str {
    if error.is_login_required() {
        "请重新登录"
    } else if error.is_risk_control() || error.is_captcha_required() {
        "请求受限，请稍后重试或在网页端完成验证"
    } else {
        "请求失败，请稍后重试"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Collection {
    Season(u64),
    Series(u64),
}

impl Collection {
    fn button(
        self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        media: Option<&mut Media<'_>>,
    ) -> Option<SeasonButton> {
        match self {
            Self::Season(id) if id != 0 => Some(media?.subscriptions.button(ui, client, id, None)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ItemId {
    Collection(Collection),
    Video(String),
}

struct Item {
    id: ItemId,
    title: String,
    cover: String,
    meta: String,
}

impl Item {
    fn ui(
        &self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        width: f32,
        selected: bool,
        mut media: Option<&mut Media<'_>>,
        menu_open: &mut bool,
    ) -> Option<Intent> {
        let button = match self.id {
            ItemId::Collection(kind) => kind.button(ui, client, media.as_deref_mut()),
            ItemId::Video(_) => None,
        };
        let pixels = (width * ui.scale_factor() * ui.subtree_scale()).ceil() as u32;
        let bitmap = media
            .as_mut()
            .and_then(|m| m.covers.get(ui, &self.cover, pixels));
        let response = self.card(
            ui,
            width,
            bitmap,
            selected,
            button.is_some_and(SeasonButton::active),
        );
        if response.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
            response.hint(ui, &self.title);
        }
        let menu = match &self.id {
            ItemId::Video(bvid) => crate::back::context_menu(ui, &response, |ui| {
                video_menu(ui, media.map(|m| m.later.button(bvid)).unwrap_or_default())
            }),
            ItemId::Collection(_) => button.and_then(|button| {
                crate::back::context_menu(ui, &response, |ui| season_menu(ui, button))
            }),
        };
        if let Some(intent) = menu {
            *menu_open = true;
            intent
        } else if response.clicked() {
            Some(Intent::Open)
        } else if response.middle_clicked() {
            Some(Intent::NewTab)
        } else {
            None
        }
    }

    fn card(
        &self,
        ui: &mut Ui<'_>,
        width: f32,
        bitmap: Option<cpui::Bitmap>,
        selected: bool,
        subscribed: bool,
    ) -> cpui::Response {
        let theme = ui.theme();
        let height = (width * 9.0 / 16.0).round();
        let (_, response) = ui
            .column()
            .w(width)
            .gap(8)
            .rounded(6)
            .hover(|s| s.bg(theme.muted))
            .children_with_response(|ui| {
                ui.stack()
                    .size(width, height)
                    .rounded(6)
                    .overflow_hidden()
                    .bg_muted()
                    .children(|ui| {
                        if let Some(bitmap) = bitmap {
                            ui.image(&bitmap).size(width, height).alt(&self.title);
                        } else {
                            let label = match self.id {
                                ItemId::Collection(Collection::Season(_)) => "合集",
                                ItemId::Collection(Collection::Series(_)) => "系列",
                                ItemId::Video(_) => "视频",
                            };
                            ui.column().fill().center().children(|ui| {
                                ui.text(label).muted();
                            });
                        }
                        if selected {
                            ui.column()
                                .fill()
                                .rounded(6)
                                .border(2, theme.accent)
                                .children(|_| {});
                        }
                    });
                ui.column()
                    .w_fill()
                    .h((45. * theme.text_scale).ceil())
                    .overflow_hidden()
                    .children(|ui| {
                        ui.text(&self.title)
                            .w_fill()
                            .text_size(14)
                            .line_height(22.5)
                            .line_clamp(2);
                    });
                ui.row().w_fill().items_center().gap(4).children(|ui| {
                    if subscribed {
                        ui.icon(cpui::IconName::Star)
                            .size(14)
                            .text_color(theme.accent);
                    }
                    ui.text(&self.meta)
                        .w_fill()
                        .text_size(12)
                        .line_height(18)
                        .muted()
                        .truncate();
                });
            });
        response
    }
}

#[derive(Clone, Copy)]
struct Rows {
    columns: usize,
    split: usize,
    len: usize,
}

impl Rows {
    fn count(self) -> usize {
        self.split.div_ceil(self.columns) + (self.len - self.split).div_ceil(self.columns)
    }

    fn row(self, position: usize) -> usize {
        if position >= self.len {
            self.count()
        } else if position < self.split {
            position / self.columns
        } else {
            self.split.div_ceil(self.columns) + (position - self.split) / self.columns
        }
    }

    fn range(self, row: usize) -> std::ops::Range<usize> {
        let first = self.split.div_ceil(self.columns);
        let (start, limit) = if row < first {
            (row * self.columns, self.split)
        } else {
            (self.split + (row - first) * self.columns, self.len)
        };
        start.min(limit)..(start + self.columns).min(limit)
    }

    fn step(self, position: usize, key: char) -> usize {
        let row = self.row(position);
        let next = match key {
            'h' => return position.saturating_sub(1),
            'l' => return (position + 1).min(self.len - 1),
            'j' if row + 1 < self.count() => row + 1,
            'k' if row > 0 => row - 1,
            _ => return position,
        };
        let target = self.range(next);
        (target.start + (position - self.range(row).start)).min(target.end - 1)
    }
}

struct Batch {
    items: Vec<Item>,
    number: u32,
    size: u32,
    total: u64,
}

impl Batch {
    fn directory(response: SpaceCollections) -> Self {
        let lists = response.items_lists;
        let seasons = lists.seasons_list.into_iter().map(|entry| Item {
            id: ItemId::Collection(Collection::Season(entry.meta.season_id)),
            title: entry.meta.name,
            cover: entry.meta.cover,
            meta: format!("合集  ·  {} 个视频", entry.meta.total),
        });
        let series = lists.series_list.into_iter().map(|entry| Item {
            id: ItemId::Collection(Collection::Series(entry.meta.series_id)),
            title: entry.meta.name,
            cover: entry.meta.cover,
            meta: format!("系列  ·  {} 个视频", entry.meta.total),
        });
        Self {
            items: seasons.chain(series).collect(),
            number: lists.page.page_num,
            size: lists.page.page_size,
            total: lists.page.total,
        }
    }

    fn videos(response: CollectionArchives) -> Self {
        let items = response.archives.into_iter().map(|video| Item {
            id: ItemId::Video(video.bvid),
            title: video.title,
            cover: video.pic,
            meta: format!(
                "{}  ·  {} 播放  ·  {} 弹幕",
                duration(video.duration),
                video.stat.view,
                video.stat.danmaku
            ),
        });
        Self {
            items: items.collect(),
            number: response.page.number,
            size: response.page.size,
            total: response.page.total,
        }
    }
}

fn duration(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        format!("{}:{:02}:{:02}", minutes / 60, minutes % 60, seconds % 60)
    } else {
        format!("{minutes:02}:{:02}", seconds % 60)
    }
}

#[derive(Default)]
struct Browser {
    directory: Listing,
    detail: Option<(Collection, String, Listing)>,
}

impl Browser {
    fn search(&mut self, ui: &mut Ui<'_>, focus: bool) {
        let listing = &mut self.directory;
        if navigation::filter_input(ui, &mut listing.draft, &listing.query, space::SEARCH, focus) {
            let query = listing.draft.trim().to_owned();
            if query != listing.query {
                listing.filter(query);
                self.detail = None;
                ui.request_repaint();
            }
        }
    }

    fn reload(&mut self) {
        let listing = match &mut self.detail {
            Some((_, _, detail)) => detail,
            None => &mut self.directory,
        };
        *listing = Listing {
            query: std::mem::take(&mut listing.query),
            draft: std::mem::take(&mut listing.draft),
            ..Default::default()
        };
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        mid: u64,
        mut media: Option<Media<'_>>,
        interactive: bool,
    ) -> Option<Action> {
        let (route, title, listing) = match &mut self.detail {
            Some((route, title, listing)) => (Some(*route), title.as_str(), listing),
            None => (None, "合集和系列", &mut self.directory),
        };

        let pad = inset(ui.window_size().0);
        let mut action = None;
        if let Some(kind) = route {
            let back = ui
                .row()
                .w_fill()
                .px(pad)
                .pt(16)
                .items_center()
                .gap(12)
                .children(|ui| {
                    let back =
                        crate::tooltip::icon(ui, "返回合集列表", cpui::IconName::ChevronLeft);
                    let (_, heading) = ui.column().w_fill().min_w(0).children_with_response(|ui| {
                        ui.text(title)
                            .w_fill()
                            .text_size(18)
                            .font_semibold()
                            .truncate();
                    });
                    heading.hint(ui, title);
                    let label = match kind {
                        Collection::Season(_) => "合集",
                        Collection::Series(_) => "系列",
                    };
                    if listing.page != 0 {
                        ui.text(format_args!("{label} · {} 个视频", listing.total))
                            .muted();
                    }
                    if let Some(button) = kind.button(ui, client, media.as_mut()) {
                        action = button.ui(ui);
                    }
                    back.clicked()
                });
            if back {
                self.detail = None;
                ui.request_repaint();
                return None;
            }
        }
        let mut picked = None;
        let refresh = ui
            .stack()
            .fill()
            .min_h(0)
            .pt(16)
            .px(pad)
            .pb(pad)
            .overflow_hidden()
            .children(|ui| {
                picked = ui.key(route, |ui| {
                    listing.ui(ui, client, mid, route, media.as_mut(), interactive)
                });
                navigation::refresh(ui)
            });
        if action.is_some() || refresh.is_some() {
            return action.or(refresh);
        }
        let (index, intent) = picked?;
        let item = listing.items.get(index)?;
        match &item.id {
            ItemId::Collection(id) => {
                if matches!(intent, Intent::Favorite) {
                    return id.button(ui, client, media.as_mut())?.action();
                }
                listing.selected = None;
                self.detail = Some((*id, item.title.clone(), Listing::default()));
                ui.request_repaint();
                None
            }
            ItemId::Video(bvid) => {
                let target = Target::Video {
                    bvid: bvid.clone(),
                    cid: 0,
                    start: None,
                };
                Some(match intent {
                    Intent::Open => Action::Open(target),
                    Intent::NewTab => Action::NewTab(target),
                    Intent::Queue => Action::Queue(item.title.clone(), target),
                    Intent::Author => Action::Open(Target::Space(mid)),
                    Intent::Later => Action::Later(bvid.clone()),
                    Intent::Favorite => return None,
                })
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Intent {
    Open,
    NewTab,
    Queue,
    Author,
    Later,
    Favorite,
}

#[derive(Default)]
struct Listing {
    profile: space::ProfileScroll,
    on_profile: bool,
    items: Vec<Item>,
    seen: HashSet<ItemId>,
    visible: Vec<usize>,
    seasons: usize,
    total: u64,
    query: String,
    draft: String,
    reset_scroll: bool,
    columns: usize,
    page: u32,
    done: bool,
    loading: ApiAction<Batch>,
    error: Option<&'static str>,
    top: (usize, f32),
    selected: Option<usize>,
}

impl Listing {
    fn append(&mut self, batch: Batch) {
        let requested = self.page + 1;
        if batch.number != 0 && batch.number != requested {
            self.error = Some("返回页码不匹配");
            return;
        }
        let size = if batch.size == 0 {
            batch.items.len() as u64
        } else {
            u64::from(batch.size)
        };
        let before = self.items.len();
        for item in batch.items {
            match &item.id {
                ItemId::Collection(Collection::Season(0) | Collection::Series(0)) => continue,
                ItemId::Video(id) if !id.starts_with("BV") || id.len() <= 2 => continue,
                _ => {}
            }
            if self.seen.insert(item.id.clone()) {
                self.items.push(item);
            }
        }
        self.error = None;
        self.page = requested;
        self.total = batch.total.max(self.items.len() as u64);
        self.index_new(before);
        self.done = self.items.len() == before
            || self.page == u32::MAX
            || u64::from(self.page).saturating_mul(size) >= batch.total;
    }

    fn filter(&mut self, query: String) {
        self.query = query;
        self.visible.clear();
        self.seasons = 0;
        self.selected = None;
        self.top = (0, 0.0);
        self.on_profile = true;
        self.profile = space::ProfileScroll::default();
        self.reset_scroll = true;
        self.index_new(0);
    }

    fn index_new(&mut self, start: usize) {
        let needle = self.query.to_lowercase();
        let anchored_series = (self.seasons..self.visible.len()).contains(&self.top.0);
        let mut seasons = Vec::new();
        for index in start..self.items.len() {
            let item = &self.items[index];
            if !needle.is_empty() && !item.title.to_lowercase().contains(&needle) {
                continue;
            }
            if matches!(item.id, ItemId::Collection(Collection::Season(_))) {
                seasons.push(index);
            } else {
                self.visible.push(index);
            }
        }
        let split = self.seasons;
        if anchored_series && !seasons.is_empty() {
            self.top.0 += seasons.len();
            self.reset_scroll = true;
        }
        self.seasons += seasons.len();
        self.visible.splice(split..split, seasons);
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        mid: u64,
        route: Option<Collection>,
        mut media: Option<&mut Media<'_>>,
        interactive: bool,
    ) -> Option<(usize, Intent)> {
        if let Some(result) = self.loading.poll() {
            match result {
                Ok(batch) => self.append(batch),
                Err(error) => self.error = Some(failure(&error)),
            }
        }
        let mut load = self.page == 0 && self.error.is_none();
        let mut choice = None;
        let mut menu_open = false;
        let (columns, width, height) = crate::grid::collection_layout(ui, route.is_none());
        let rows = Rows {
            columns,
            split: self.seasons,
            len: self.visible.len(),
        };
        let count = rows.count();
        let list = self.profile.list(
            ui,
            count + usize::from(!self.done || count == 0),
            height,
            |row| {
                self.visible
                    .get(rows.range(row).start)
                    .map(|&i| &self.items[i].id)
            },
            |ui, row| {
                load |= row + 1 >= count && self.error.is_none() && self.query.is_empty();
                if row == count {
                    ui.row().w_fill().h(80).center().gap(8).children(|ui| {
                        if let Some(message) = self.error {
                            ui.text(message).muted();
                            load = ui.button("重试").outline().clicked();
                        } else if self.done {
                            ui.text(if route.is_some() {
                                "暂无视频"
                            } else if self.query.is_empty() {
                                "暂无合集或系列"
                            } else {
                                "未找到匹配的合集或系列"
                            })
                            .muted();
                        } else if !self.query.is_empty()
                            && self.page > 0
                            && !self.loading.is_pending()
                        {
                            if self.visible.is_empty() {
                                ui.text("已加载内容中没有匹配项").muted();
                            }
                            load = ui.button("搜索下一页").outline().clicked();
                        } else {
                            ui.text("正在加载…").muted();
                        }
                    });
                    return;
                };
                let range = rows.range(row);
                ui.column().w_fill().gap(16).children(|ui| {
                    if route.is_none() && (range.start == 0 || range.start == rows.split) {
                        let (label, count) = if range.start < rows.split {
                            ("合集", rows.split)
                        } else {
                            ("系列", rows.len - rows.split)
                        };
                        ui.row().items_center().gap(8).children(|ui| {
                            ui.text(label).font_medium();
                            ui.text(count).text_size(12).muted();
                        });
                    }
                    ui.row()
                        .w_fill()
                        .h(height)
                        .items_start()
                        .gap(16)
                        .children(|ui| {
                            for &index in &self.visible[range] {
                                let item = &self.items[index];
                                if let Some(intent) = ui.key(&item.id, |ui| {
                                    item.ui(
                                        ui,
                                        client,
                                        width,
                                        self.selected == Some(index),
                                        media.as_deref_mut(),
                                        &mut menu_open,
                                    )
                                }) {
                                    choice = Some((index, intent));
                                }
                            }
                        });
                });
            },
        );
        if !interactive
            || self.page == 0
            || self.reset_scroll
            || self.columns != columns
            || ui.scroll_metrics(&list).is_none()
        {
            if self.columns == 0 {
                self.on_profile = true;
            }
            let row = if self.on_profile {
                0
            } else {
                rows.row(self.top.0) + 1
            };
            ui.set_top_row(&list, row, self.top.1);
            self.columns = columns;
            self.reset_scroll = false;
        } else {
            let (row, offset) = ui.top_row(&list);
            self.on_profile = row == 0;
            self.top = (rows.range(row.saturating_sub(1).min(count)).start, offset);
        }
        if load && !self.done && !self.loading.is_pending() {
            self.error = None;
            let page = self.page + 1;
            self.loading.request(ui, client, |client| async move {
                match route {
                    None => client.collections(mid, page).await.map(Batch::directory),
                    Some(Collection::Season(id)) => client
                        .season_archives(mid, id, page)
                        .await
                        .map(Batch::videos),
                    Some(Collection::Series(id)) => client
                        .series_archives(mid, id, page)
                        .await
                        .map(Batch::videos),
                }
            });
        }
        if interactive && !menu_open && choice.is_none() && !self.visible.is_empty() {
            choice = self.keyboard(ui, &list, route.is_some(), rows);
        }
        choice
    }

    fn keyboard(
        &mut self,
        ui: &mut Ui<'_>,
        list: &cpui::Response,
        videos: bool,
        rows: Rows,
    ) -> Option<(usize, Intent)> {
        let pressed = |key: char| ui.shortcut_pressed(Shortcut::new(key));
        if pressed('i') {
            self.selected = self
                .selected
                .is_none()
                .then_some(self.visible[self.top.0.min(rows.len - 1)]);
        } else {
            let index = self.selected?;
            let intent =
                if let Some(key) = ['h', 'j', 'k', 'l'].into_iter().find(|&key| pressed(key)) {
                    let position = self.visible.iter().position(|&i| i == index)?;
                    self.selected = Some(self.visible[rows.step(position, key)]);
                    None
                } else if pressed('o') {
                    Some(Intent::Open)
                } else if ui.shortcut_pressed(Shortcut::new('o').shift()) {
                    Some(Intent::NewTab)
                } else if videos && pressed('n') {
                    Some(Intent::Queue)
                } else if videos && pressed('a') {
                    Some(Intent::Author)
                } else if !videos && pressed('z') {
                    Some(Intent::Favorite)
                } else {
                    return None;
                };
            if let Some(intent) = intent {
                return Some((index, intent));
            }
        }
        if let Some(index) = self.selected {
            let position = self.visible.iter().position(|&i| i == index)?;
            ui.scroll_to_row(list, rows.row(position) + 1);
        }
        ui.request_repaint();
        None
    }
}

fn season_menu(ui: &mut Ui<'_>, button: SeasonButton) -> Option<Intent> {
    let label = if button.active() && !button.busy() {
        "取消收藏合集"
    } else {
        button.label()
    };
    ui.menu_item(label)
        .shortcut(Shortcut::new('z'))
        .disabled(button.busy())
        .clicked()
        .then_some(Intent::Favorite)
}

fn video_menu(ui: &mut Ui<'_>, later: LaterButton) -> Option<Intent> {
    let mut choice = None;
    for (label, intent) in [
        ("在新标签页打开", Intent::NewTab),
        ("打开 UP 主空间", Intent::Author),
        (later.label(), Intent::Later),
        ("加入播放列表", Intent::Queue),
    ] {
        if ui
            .menu_item(label)
            .disabled(matches!(intent, Intent::Later) && later.busy())
            .clicked()
        {
            choice = Some(intent);
        }
    }
    choice
}

#[derive(Default)]
struct Folders {
    editor: Option<Editor>,
    saving: ApiAction<()>,
    error: Option<&'static str>,
}

enum Editor {
    Create { title: String, private: bool },
    Sort(Load<Order>),
}

impl Folders {
    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        account: Option<u64>,
    ) -> (bool, Option<Action>) {
        if let Some(result) = self.saving.poll() {
            match result {
                Ok(()) => {
                    *self = Self::default();
                    ui.toast("收藏夹已保存").success();
                    return (false, Some(Action::Reload));
                }
                Err(error) => self.error = Some(failure(&error)),
            }
        }
        let Some(editor) = &mut self.editor else {
            return (false, None);
        };
        let busy = self.saving.is_pending();
        let pad = inset(ui.window_size().0);
        let mut cancel = false;
        let mut action = None;
        ui.row()
            .w_fill()
            .items_center()
            .px(pad)
            .py(8)
            .gap(8)
            .children(|ui| {
                let Some(account) = account else {
                    if ui.button("登录后管理收藏夹").outline().clicked() {
                        action = Some(Action::Account);
                    }
                    return;
                };
                match editor {
                    Editor::Create { title, private } => {
                        let input = ui
                            .text_input(title)
                            .w_fill()
                            .placeholder("收藏夹名称")
                            .aria_label("收藏夹名称")
                            .autofocus()
                            .disabled(busy)
                            .response();
                        ui.checkbox(private, "私密收藏夹").disabled(busy);
                        let name = title.trim();
                        let label = if *private {
                            "创建私密收藏夹"
                        } else {
                            "创建公开收藏夹"
                        };
                        let enabled = !busy && !name.is_empty() && ui.input().preedit.is_empty();
                        let create = ui.button(label).primary().disabled(!enabled).clicked();
                        if enabled && (create || input.submitted()) {
                            let title = name.to_owned();
                            let private = *private;
                            self.saving.request(ui, client, |client| async move {
                                client.create_folder(&title, private).await.map(|_| ())
                            });
                        }
                    }
                    Editor::Sort(load) => {
                        ui.text("收藏夹排序").font_semibold();
                        match load.load(ui, client, |client| async move {
                            Order::new(client.fav_folders(account).await?.into_items())
                        }) {
                            Load::Failed(error) => {
                                ui.text(failure(error)).w_fill().muted().truncate();
                                if ui.button("重试").outline().clicked() {
                                    load.invalidate();
                                    ui.request_repaint();
                                }
                            }
                            Load::Idle | Load::Pending(_) => {
                                ui.text("正在加载…").w_fill().muted();
                            }
                            Load::Ready(order) => {
                                ui.text(if order.folders.len() < 2 {
                                    "没有可调整的顺序"
                                } else {
                                    "使用上移、下移调整顺序，默认收藏夹固定在首位"
                                })
                                .w_fill()
                                .text_sm()
                                .muted()
                                .truncate();
                                if ui
                                    .button("确认保存排序")
                                    .primary()
                                    .disabled(busy || !order.changed())
                                    .clicked()
                                {
                                    let ids = order.ids();
                                    self.saving.request(ui, client, |client| async move {
                                        client.sort_folders(&ids).await
                                    });
                                }
                            }
                        }
                    }
                }
                if self.saving.is_pending() {
                    self.error = None;
                    ui.text("保存中…").muted();
                } else {
                    cancel = ui.button("取消").ghost().clicked();
                }
            });
        if cancel {
            *self = Self::default();
            ui.request_repaint();
        }
        if let Some(message) = self.error {
            ui.text(message).muted();
        }
        ui.separator();
        if let Some(Editor::Sort(Load::Ready(order))) = &mut self.editor {
            order.ui(ui, self.saving.is_pending());
        }
        (matches!(self.editor, Some(Editor::Sort(_))), action)
    }
}

struct Order {
    default_id: Option<u64>,
    folders: Vec<FavFolder>,
    original: Vec<u64>,
}

impl Order {
    fn new(mut folders: Vec<FavFolder>) -> Result<Self, ApiError> {
        let mut seen = HashSet::new();
        if folders.iter().any(|f| f.id == 0 || !seen.insert(f.id))
            || folders.iter().filter(|f| f.is_default()).count() > 1
        {
            return Err(ApiError::InvalidResponse("收藏夹列表异常".into()));
        }
        let default_id = folders
            .iter()
            .position(FavFolder::is_default)
            .map(|i| folders.remove(i).id);
        let original = folders.iter().map(|f| f.id).collect();
        Ok(Self {
            default_id,
            folders,
            original,
        })
    }

    fn changed(&self) -> bool {
        self.folders
            .iter()
            .map(|f| f.id)
            .ne(self.original.iter().copied())
    }

    fn ids(&self) -> Vec<u64> {
        self.default_id
            .into_iter()
            .chain(self.folders.iter().map(|f| f.id))
            .collect()
    }

    fn ui(&mut self, ui: &mut Ui<'_>, busy: bool) {
        let count = self.folders.len();
        let pad = inset(ui.window_size().0);
        let height = (42.0 * ui.theme().text_scale).ceil();
        let mut movement = None;
        let list = ui
            .list(count)
            .row_height(height)
            .fill()
            .scrollbar_gutter()
            .row_key(|i| self.folders[i].id)
            .show(|ui, i| {
                let folder = &self.folders[i];
                let theme = ui.theme();
                let (title, row) = ui
                    .row()
                    .fill()
                    .px(pad)
                    .items_center()
                    .gap(8)
                    .hover(|s| s.bg(theme.muted))
                    .children_with_response(|ui| {
                        ui.text(i + 1).w(36).text_sm().muted();
                        let title = ui.text(&folder.title).w_fill().truncate().response();
                        ui.text(format_args!("{} 个内容", folder.media_count))
                            .text_sm()
                            .muted();
                        if folder.is_private() {
                            ui.text("私密").text_sm().muted();
                        }
                        if ui
                            .button("上移")
                            .outline()
                            .disabled(busy || i == 0)
                            .clicked()
                        {
                            movement = Some((i, i - 1));
                        }
                        if ui
                            .button("下移")
                            .outline()
                            .disabled(busy || i + 1 == count)
                            .clicked()
                        {
                            movement = Some((i, i + 1));
                        }
                        title
                    });
                title.hint_for(ui, &row, &folder.title);
            });
        if let Some((from, to)) = movement {
            self.folders.swap(from, to);
            ui.scroll_to_row(&list, to);
            ui.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::Key;
    use rigili_bilibili::{CollectionArchive, SeasonEntry, SeriesEntry};

    #[test]
    fn switching_tabs_or_accounts_discards_local_state() {
        let mut library = Library::default();
        library.sync(&Feed::Space(7), Some(1));
        library.browser = Some(Browser::default());
        library.profile.confirming = true;
        library.profile.followed = Some(true);
        library.sync(&Feed::Space(7), Some(1));
        assert!(library.browser.is_some());
        library.sync(&Feed::Dynamics(7), Some(1));
        assert!(library.browser.is_none());
        assert!(!library.profile.confirming);
        assert_eq!(library.profile.followed, Some(true));
        library.sync(&Feed::Dynamics(7), Some(2));
        assert_eq!(library.profile.followed, None);
        library.sync(&Feed::Folders, Some(1));
        library.folders.editor = Some(Editor::Sort(Load::Idle));
        library.sync(&Feed::Folders, Some(2));
        assert!(library.folders.editor.is_none());
    }

    #[test]
    fn scoped_search_trims_queries_and_restores_base_feeds() {
        use SpaceVideoOrder::{Latest, Plays};
        let folder = Feed::Folder(Folder::Default, "测试".into());
        assert_eq!(
            filtered_feed(&Feed::FAVORITES, " 测试 ", Latest),
            Some(folder.clone())
        );
        assert_eq!(filtered_feed(&folder, "测试", Latest), None);
        assert_eq!(filtered_feed(&folder, "  ", Latest), Some(Feed::FAVORITES));
        let uploads = Feed::SpaceSearch(8, Plays, "测试".into());
        assert_eq!(
            filtered_feed(&Feed::Space(8), " 测试 ", Plays),
            Some(uploads.clone())
        );
        assert_eq!(
            filtered_feed(&uploads, "", uploads.space_order()),
            Some(Feed::SpaceSearch(8, Plays, String::new()))
        );
        assert_eq!(filtered_feed(&uploads, "", Latest), Some(Feed::Space(8)));
        let mut library = Library::default();
        library.sync(&Feed::Space(8), Some(1));
        library.profile.followed = Some(true);
        library.sync(&uploads, Some(1));
        assert_eq!(library.profile.followed, Some(true));
        assert_eq!(
            filtered_feed(&uploads, uploads.keyword(), Latest),
            Some(Feed::SpaceSearch(8, Latest, "测试".into()))
        );
        library.sync(&Feed::Space(9), Some(1));
        assert_eq!(library.profile.followed, None);
    }

    #[test]
    fn back_exits_confirmation_then_selection_then_collection_before_history() {
        let mut library = Library::default();
        assert!(!library.back());
        let detail = Listing {
            selected: Some(0),
            ..Default::default()
        };
        library.browser = Some(Browser {
            detail: Some((Collection::Series(7), "系列".into(), detail)),
            ..Default::default()
        });
        library.profile.confirming = true;
        assert!(library.back());
        assert!(!library.profile.confirming);
        assert_eq!(
            library
                .browser
                .as_ref()
                .and_then(|b| b.detail.as_ref()?.2.selected),
            Some(0)
        );
        assert!(library.in_collections());
        assert!(library.back());
        assert!(library.browser.as_ref().is_some_and(|b| b.detail.is_some()));
        assert!(library.back());
        let Some(browser) = &mut library.browser else {
            panic!("应返回合集目录")
        };
        assert!(browser.detail.is_none());
        assert!(browser.directory.reset_scroll);
        browser.directory.selected = Some(0);
        assert!(library.back());
        assert!(library.in_collections());
        assert!(library.back());
        assert!(!library.in_collections());
        assert!(!library.back());
    }

    #[test]
    fn escape_leaves_the_folder_name_intact_until_back_closes_the_editor() -> anyhow::Result<()> {
        struct View(Library, Arc<Client>);
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                crate::back::begin(ui);
                let back = crate::back::page(ui);
                self.0.folders.ui(ui, &self.1, Some(1));
                if back {
                    self.0.back();
                }
            }
        }
        let mut view = View(Library::default(), Arc::new(Client::with_data_dir(None)?));
        view.0.folders.editor = Some(Editor::Create {
            title: "草稿".into(),
            private: true,
        });
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(720., 200., 1.)?;
        ctx.frame(&mut screen, &mut view);
        for key in [
            Shortcut::new('b'),
            Shortcut::new(Key::Escape),
            Shortcut::new(Key::Escape),
        ] {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut screen, &mut view);
            assert!(matches!(
                &view.0.folders.editor,
                Some(Editor::Create { title, private: true }) if title == "草稿"
            ));
        }
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut view);
        assert!(view.0.folders.editor.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn back_does_not_cancel_an_in_flight_folder_save() {
        let mut library = Library::default();
        library.folders.editor = Some(Editor::Sort(Load::Idle));
        library.folders.saving = ApiAction::pending();
        assert!(library.back());
        assert!(library.folders.saving.is_pending());
        assert!(library.folders.editor.is_some());
        library.folders.saving.cancel();
        library.folders.error = Some("保存失败");
        assert!(library.back());
        assert!(library.folders.editor.is_none());
        assert!(library.folders.error.is_none());
        assert!(!library.back());
    }

    #[test]
    fn directory_keeps_both_kinds_and_stops_on_repeated_pages() {
        let mut response = SpaceCollections::default();
        let lists = &mut response.items_lists;
        lists.page.page_size = 2;
        lists.page.total = 5;
        let mut season = SeasonEntry::default();
        season.meta.season_id = 7;
        let mut series = SeriesEntry::default();
        series.meta.series_id = 7;
        lists.seasons_list = vec![season.clone(), season, SeasonEntry::default()];
        lists.series_list = vec![series];
        let mut listing = Listing::default();
        listing.append(Batch::directory(response.clone()));
        assert_eq!(listing.items.len(), 2);
        assert!(!listing.done);
        response.items_lists.page.page_num = 1;
        listing.append(Batch::directory(response.clone()));
        assert!(listing.error.is_some());
        assert_eq!(listing.page, 1);
        response.items_lists.page.page_num = 2;
        listing.append(Batch::directory(response));
        assert!(listing.error.is_none());
        assert!(listing.done);
        assert_eq!(listing.items.len(), 2);
    }

    #[test]
    fn directory_groups_pages_and_keeps_the_selected_series() {
        let page = |number: u32| {
            let mut response = SpaceCollections::default();
            let lists = &mut response.items_lists;
            lists.page.page_num = number;
            lists.page.page_size = 2;
            lists.page.total = 4;
            let mut season = SeasonEntry::default();
            season.meta.season_id = number.into();
            season.meta.name = format!("Rust 合集 {number}");
            let mut series = SeriesEntry::default();
            series.meta.series_id = number.into();
            series.meta.name = format!("系列 {number}");
            lists.seasons_list.push(season);
            lists.series_list.push(series);
            Batch::directory(response)
        };
        let mut listing = Listing::default();
        listing.append(page(1));
        listing.selected = Some(1);
        listing.top = (1, 12.0);
        listing.append(page(2));
        assert_eq!(listing.visible, [0, 2, 1, 3]);
        assert_eq!(listing.seasons, 2);
        assert_eq!(listing.top, (2, 12.0));
        assert_eq!(listing.selected, Some(listing.visible[2]));
        listing.filter("rUSt".into());
        assert_eq!(listing.visible, [0, 2]);
        assert_eq!(listing.selected, None);
        assert_eq!(listing.top, (0, 0.0));
        listing.filter("系列 2".into());
        assert_eq!(listing.visible, [3]);
        assert_eq!(listing.seasons, 0);
        listing.filter(String::new());
        assert_eq!(listing.visible, [0, 2, 1, 3]);
    }

    #[test]
    fn directory_search_opens_the_matching_series_not_the_first_item() -> anyhow::Result<()> {
        for shortcut in [Shortcut::new('f').ctrl(), Shortcut::new('/')] {
            search_and_open_series(shortcut)?;
        }
        Ok(())
    }

    #[test]
    fn season_favorites_are_independent_of_series_with_the_same_id() -> anyhow::Result<()> {
        struct View {
            browser: Browser,
            client: Arc<Client>,
            covers: Covers,
            subscriptions: Subscriptions,
            action: Option<Action>,
        }
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                crate::back::begin(ui);
                let media = Media {
                    covers: &mut self.covers,
                    later: &WatchLater::default(),
                    subscriptions: &mut self.subscriptions,
                };
                if let Some(action) = self.browser.ui(ui, &self.client, 42, Some(media), true) {
                    self.action = Some(action);
                }
            }
        }
        let mut app = View {
            browser: Browser::default(),
            client: Arc::new(Client::with_data_dir(None)?),
            covers: Covers::new()?,
            subscriptions: Subscriptions::fixture(9, [7]),
            action: None,
        };
        let mut response = SpaceCollections::default();
        let mut season = SeasonEntry::default();
        season.meta.season_id = 7;
        season.meta.name = "已收藏的课程".into();
        let mut series = SeriesEntry::default();
        series.meta.series_id = 7;
        series.meta.name = "普通系列".into();
        response.items_lists.seasons_list.push(season);
        response.items_lists.series_list.push(series);
        app.browser.directory.append(Batch::directory(response));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(640., 820., 1.)?;
        ctx.frame(&mut screen, &mut app);
        for key in ['i', 'z'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.action.take(), Some(Action::SeasonFavorite(7, false)));
        for key in ['j', 'z'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.browser.directory.selected, Some(1));
        assert!(app.action.is_none());
        assert!(app.browser.detail.is_none());

        let bounds = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.value() == Some("已收藏的课程"))
            .and_then(|(_, node)| node.bounds())
            .ok_or_else(|| anyhow::anyhow!("未找到合集卡片"))?;
        ctx.input.pointer = Some(((bounds.x0 + 4.) as f32, (bounds.y0 + 4.) as f32));
        ctx.input.secondary = true;
        ctx.frame(&mut screen, &mut app);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "取消收藏合集")?;
        assert_eq!(app.action.take(), Some(Action::SeasonFavorite(7, false)));
        assert!(app.browser.detail.is_none());

        app.subscriptions.remember(7, false);
        app.browser.detail = Some((
            Collection::Season(7),
            "课程".into(),
            Listing {
                page: 1,
                done: true,
                ..Default::default()
            },
        ));
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "收藏合集")?;
        assert_eq!(app.action.take(), Some(Action::SeasonFavorite(7, true)));
        Ok(())
    }

    #[test]
    fn subscribed_season_toolbar_keeps_actions_visible_and_scoped() -> anyhow::Result<()> {
        struct View(Folder, Arc<Client>, Subscriptions, Option<Action>);
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(action) = toolbar(ui, &self.0, &self.1, &mut self.2) {
                    self.3 = Some(action);
                }
            }
        }
        let mut app = View(
            Folder::UgcSeason {
                id: 7,
                title: "很长的合集标题".repeat(20),
            },
            Arc::new(Client::with_data_dir(None)?),
            Subscriptions::fixture(42, [7]),
            None,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(360., 110., 1.)?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "取消收藏合集")?;
        assert_eq!(app.3.take(), Some(Action::SeasonFavorite(7, false)));
        app.2.remember(7, false);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "收藏合集")?;
        assert_eq!(app.3.take(), Some(Action::SeasonFavorite(7, true)));
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "← 返回")?;
        assert_eq!(app.3.take(), Some(Action::Back));
        app.0 = Folder::Named {
            id: 7,
            title: "普通收藏夹".into(),
            collected: true,
        };
        ctx.frame(&mut screen, &mut app);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("收藏合集"))
        );
        Ok(())
    }

    fn search_and_open_series(shortcut: Shortcut) -> anyhow::Result<()> {
        struct View(Browser, Arc<Client>);
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if self.0.detail.is_none() {
                    let focus = ui.shortcut_pressed(Shortcut::new('f').ctrl())
                        || ui.shortcut_pressed(Shortcut::new('/'));
                    self.0.search(ui, focus);
                    assert!(self.0.ui(ui, &self.1, 42, None, true).is_none());
                }
            }
        }
        let mut response = SpaceCollections::default();
        let mut season = SeasonEntry::default();
        season.meta.season_id = 1;
        season.meta.name = "合集".into();
        let mut series = SeriesEntry::default();
        series.meta.series_id = 2;
        series.meta.name = "Rust 系列".into();
        response.items_lists.seasons_list.push(season);
        response.items_lists.series_list.push(series);
        let mut view = View(Browser::default(), Arc::new(Client::with_data_dir(None)?));
        view.0.directory.append(Batch::directory(response));
        assert!(view.0.directory.done);
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(720.0, 440.0, 1.0)?;
        ctx.frame(&mut target, &mut view);
        ctx.input.push_shortcut(shortcut);
        ctx.frame(&mut target, &mut view);
        ctx.input.push_shortcut(Shortcut::new('i'));
        ctx.frame(&mut target, &mut view);
        assert!(view.0.directory.selected.is_none());
        view.0.directory.draft = " rust ".into();
        for key in [
            Shortcut::new(Key::Enter),
            Shortcut::new('i'),
            Shortcut::new('o'),
        ] {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut target, &mut view);
        }
        assert_eq!(view.0.directory.visible, [1]);
        assert!(matches!(view.0.detail, Some((Collection::Series(2), ..))));
        Ok(())
    }

    #[test]
    fn grid_navigation_skips_empty_cells_and_the_footer() {
        let rows = Rows {
            columns: 3,
            split: 4,
            len: 9,
        };
        assert_eq!(rows.count(), 4);
        assert_eq!(rows.range(1), 3..4);
        assert_eq!(rows.range(2), 4..7);
        assert_eq!(rows.range(4), 9..9);
        assert_eq!(rows.step(2, 'j'), 3);
        assert_eq!(rows.step(3, 'l'), 4);
        assert_eq!(rows.step(4, 'h'), 3);
        assert_eq!(rows.step(6, 'k'), 3);
        assert_eq!(rows.step(6, 'j'), 8);
        assert_eq!(rows.step(8, 'j'), 8);
        for split in 0..=9 {
            let rows = Rows { split, ..rows };
            for i in 0..9 {
                assert!(rows.range(rows.row(i)).contains(&i));
            }
            assert!(rows.range(rows.count()).is_empty());
        }
        assert_eq!(duration(65), "01:05");
        assert_eq!(duration(3661), "1:01:01");
    }

    #[test]
    fn archive_pages_use_server_size_and_ignore_invalid_or_repeated_videos() {
        let mut listing = Listing::default();
        let mut response = CollectionArchives::default();
        response.page.total = 4;
        response.page.size = 2;
        response.archives = vec![
            CollectionArchive {
                bvid: "BV1".into(),
                ..Default::default()
            },
            CollectionArchive::default(),
        ];
        listing.append(Batch::videos(response.clone()));
        assert!(!listing.done);
        assert_eq!(listing.items.len(), 1);
        response.page.number = 2;
        response.archives[1].bvid = "BV2".into();
        listing.append(Batch::videos(response));
        assert!(listing.done);
        assert_eq!(listing.items.len(), 2);
        assert_eq!(listing.items[1].id, ItemId::Video("BV2".into()));
    }

    #[test]
    fn browsing_does_not_play_until_open_and_respects_text_focus() -> anyhow::Result<()> {
        struct View {
            client: Arc<Client>,
            browser: Browser,
            input: Option<String>,
            action: Option<Action>,
        }
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(text) = &mut self.input {
                    ui.text_input(text).autofocus();
                }
                if let Some(action) = self.browser.ui(ui, &self.client, 42, None, true) {
                    self.action = Some(action);
                }
            }
        }
        let mut archives = CollectionArchives::default();
        archives.page.total = 100;
        archives.archives = (1..=100)
            .map(|i| CollectionArchive {
                bvid: format!("BV{i}"),
                ..Default::default()
            })
            .collect();
        let mut listing = Listing::default();
        listing.append(Batch::videos(archives));
        assert!(listing.done);
        let mut app = View {
            client: Arc::new(Client::with_data_dir(None)?),
            browser: Browser {
                detail: Some((Collection::Series(1), "系列".into(), listing)),
                ..Default::default()
            },
            input: None,
            action: None,
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(360.0, 440.0, 1.0)?;
        ctx.frame(&mut target, &mut app);
        for key in ['i', 'j'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut app);
        }
        assert!(app.action.is_none());
        ctx.input.push_shortcut(Shortcut::new('o'));
        ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.action.take(),
            Some(Action::Open(Target::Video {
                bvid: "BV2".into(),
                cid: 0,
                start: None,
            }))
        );
        let mut wide = cpui::Offscreen::new(720.0, 440.0, 1.0)?;
        ctx.frame(&mut wide, &mut app);
        for key in ['l', 'o'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut wide, &mut app);
        }
        assert_eq!(
            app.action.take(),
            Some(Action::Open(Target::Video {
                bvid: "BV3".into(),
                cid: 0,
                start: None,
            }))
        );
        app.input = Some(String::new());
        ctx.frame(&mut target, &mut app);
        ctx.input.push_shortcut(Shortcut::new('o'));
        ctx.frame(&mut target, &mut app);
        assert!(app.action.is_none());
        Ok(())
    }

    #[test]
    fn sorting_pins_the_default_and_rejects_ambiguous_ids() -> Result<(), ApiError> {
        let folder = |id, attr| FavFolder {
            id,
            attr,
            ..Default::default()
        };
        let mut order = Order::new(vec![folder(2, 22), folder(1, 0), folder(3, 23)])?;
        assert!(!order.changed());
        order.folders.swap(0, 1);
        assert!(order.changed());
        assert_eq!(order.ids(), [1, 3, 2]);
        assert!(Order::new(vec![folder(1, 0), folder(1, 22)]).is_err());
        assert!(Order::new(vec![folder(1, 0), folder(2, 0)]).is_err());
        Ok(())
    }
}

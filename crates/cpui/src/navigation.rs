use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::preferences::{Settings, Writer};
use crate::tooltip::{self, Hint};
use cpui::{
    Color, CursorIcon, Edges, FillRule, IconName, Key, Path, Place, Response, Shortcut, Theme, Ui,
};
use rigili_bilibili::Client;
use rigili_bilibili::api::search::{SearchOrder, SearchType};
use serde_json::Value;

use crate::{
    Action, Library, Target,
    feed::{Feed, SearchTab},
    mine::Mine,
    request::Load,
};

const HOME: &[(Feed, &str)] = &[
    (Feed::Live, "直播"),
    (Feed::Recommend, "推荐"),
    (Feed::Popular, "热门"),
    (Feed::Bangumi, "追番"),
    (Feed::Cinema, "影视"),
];

const SEARCH: &[(SearchTab, &str)] = &[
    (SearchTab::All, "综合"),
    (SearchTab::Video, "视频"),
    (SearchTab::Bangumi, "番剧"),
    (SearchTab::Film, "影视"),
    (SearchTab::Live, "直播"),
    (SearchTab::Article, "专栏"),
    (SearchTab::User, "用户"),
];
const ORDERS: &[(SearchOrder, &str)] = &[
    (SearchOrder::Default, "综合排序"),
    (SearchOrder::Clicks, "最多点击"),
    (SearchOrder::Newest, "最新发布"),
    (SearchOrder::Danmaku, "最多弹幕"),
    (SearchOrder::Favorites, "最多收藏"),
];

#[derive(Clone, Copy)]
enum Page<'a> {
    Home(&'a Feed),
    Mine(&'a Feed),
    Space(&'a Feed, u64),
    Search(&'a str, SearchTab),
}

impl<'a> From<&'a Feed> for Page<'a> {
    fn from(feed: &'a Feed) -> Self {
        match feed {
            Feed::Recommend | Feed::Popular | Feed::Live | Feed::Bangumi | Feed::Cinema => {
                Self::Home(feed)
            }
            Feed::History
            | Feed::Offline
            | Feed::WatchLater
            | Feed::Following
            | Feed::Folders
            | Feed::CollectedFolders
            | Feed::Folder(..)
            | Feed::FollowedBangumi
            | Feed::FollowedCinema => Self::Mine(feed),
            Feed::Space(mid) | Feed::SpaceSearch(mid, ..) | Feed::Dynamics(mid) => {
                Self::Space(feed, *mid)
            }
            Feed::Search(q, tab, _) => Self::Search(q, *tab),
        }
    }
}

impl Feed {
    pub(crate) fn is_search(&self) -> bool {
        matches!(Page::from(self), Page::Search(..))
    }

    pub(crate) fn is_mine(&self) -> bool {
        matches!(Page::from(self), Page::Mine(_))
    }
}

impl SearchTab {
    fn count(self, results: &crate::search::Summary, query: &str) -> Option<String> {
        let kind = match self {
            Self::All => return None,
            Self::Video => SearchType::Video,
            Self::Bangumi => SearchType::Bangumi,
            Self::Film => SearchType::Film,
            Self::Live => SearchType::Live,
            Self::Article => SearchType::Article,
            Self::User => SearchType::User,
        };
        let count = results.count(query, kind.as_str())?;
        Some(if count > 99 {
            "99+".into()
        } else {
            count.to_string()
        })
    }

    fn toolbar(
        self,
        ui: &mut Ui<'_>,
        query: &str,
        order: SearchOrder,
        results: &crate::search::Summary,
    ) -> Option<Feed> {
        let width = ui.window_size().0;
        let t = ui.theme();
        let available = (width - rail_width(width) - inset(width) * 2.) / t.text_scale;
        let mut next =
            step(SEARCH, &self, direction(ui, false)).map(|tab| search_feed(query, tab, order));
        ui.column()
            .w_fill()
            .px(inset(width))
            .pt(16)
            .gap(0)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(if available < 660. { 6 } else { 16 })
                    .children(|ui| {
                        if available < 390. {
                            if let Some(tab) = choice_menu(ui, "内容分类", SEARCH, &self) {
                                next = Some(search_feed(query, tab, order));
                            }
                            return;
                        }
                        for &(tab, label) in SEARCH {
                            let count = if available >= 550. {
                                tab.count(results, query)
                            } else {
                                None
                            };
                            if search_tab(ui, label, tab == self, count.as_deref()) {
                                next = Some(search_feed(query, tab, order));
                            }
                        }
                    });
                ui.separator();
                if matches!(self, Self::All | Self::Video | Self::Article) {
                    ui.row()
                        .w_fill()
                        .pt(16)
                        .items_center()
                        .gap(8)
                        .children(|ui| {
                            if let Some(value) = search_order(ui, order, available) {
                                next = Some(search_feed(query, self, value));
                            }
                            ui.spacer();
                            more_filters(ui);
                        });
                }
            });
        next
    }
}

fn search_tab(ui: &mut Ui<'_>, label: &str, selected: bool, count: Option<&str>) -> bool {
    let t = ui.theme();
    let color = if selected {
        t.accent
    } else {
        t.muted_foreground
    };
    let (_, response) = ui
        .column()
        .items_center()
        .gap(4)
        .rounded(5)
        .hover(|s| s.bg(t.surface))
        .children_with_response(|ui| {
            ui.row()
                .px(8)
                .h(25. * t.text_scale)
                .gap(4)
                .items_center()
                .children(|ui| {
                    ui.text(label).text_color(color).text_size(14);
                    if let Some(count) = count {
                        ui.text(count)
                            .text_size(12)
                            .text_color(t.muted_foreground.alpha(0.8));
                    }
                });
            ui.column()
                .size(24, 2)
                .rounded_full()
                .when(selected, |line| line.bg(t.accent))
                .children(|_| {});
        });
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

fn more_filters(ui: &mut Ui<'_>) {
    let t = ui.theme();
    let (_, response) = ui
        .row()
        .h(30. * t.text_scale)
        .px(12)
        .gap(4)
        .items_center()
        .rounded(6)
        .border(1, t.border)
        .text_color(t.muted_foreground)
        .children_with_response(|ui| {
            ui.canvas(12, 12).pointer_events_none().paint(|p| {
                for (x, y) in [(1., 3.), (3., 6.), (4.5, 9.)] {
                    p.line((x, y), (12. - x, y), 1., t.muted_foreground);
                }
            });
            ui.text("更多筛选").text_size(12);
        });
    response.hint(ui, "暂未支持更多筛选");
}

fn search_order(ui: &mut Ui<'_>, order: SearchOrder, available: f32) -> Option<SearchOrder> {
    let mut next = step(ORDERS, &order, direction(ui, true));
    if available < 520. {
        return choice_menu(ui, "搜索排序", ORDERS, &order).or(next);
    }
    let t = ui.theme();
    ui.with_theme(
        Theme {
            spacing: 4.5,
            control_height: 24. * t.text_scale,
            foreground: t.muted_foreground,
            accent_foreground: Color::hex(0xffffff),
            ..t
        },
        |ui| {
            for &(value, label) in ORDERS {
                let button = ui.button(label);
                let button = if value == order {
                    button.primary()
                } else {
                    button.ghost()
                };
                if button.clicked() {
                    next = Some(value);
                }
            }
        },
    );
    next
}

fn search_feed(query: &str, kind: SearchTab, order: SearchOrder) -> Feed {
    Feed::Search(query.to_owned(), kind, order)
}

pub(crate) fn choice_menu<T: Clone + PartialEq>(
    ui: &mut Ui<'_>,
    label: &str,
    choices: &[(T, &str)],
    current: &T,
) -> Option<T> {
    let (_, title) = choices.iter().find(|(value, _)| value == current)?;
    let trigger = ui
        .button(title)
        .small()
        .outline()
        .icon_end(IconName::ChevronDown)
        .aria_label(label)
        .response();
    let open = crate::back::popup(ui, |ui| {
        ui.dropdown_menu(&trigger).children(|ui| {
            let mut selected = None;
            for (value, title) in choices {
                if ui
                    .menu_item(title)
                    .when(value == current, |item| item.icon(IconName::Check))
                    .clicked()
                    && value != current
                {
                    selected = Some(value.clone());
                }
            }
            selected
        })
    });
    if let Some(selected) = open {
        return selected;
    }
    if !trigger.focused() {
        return None;
    }
    let delta = isize::from(ui.key_pressed(Key::Down)) - isize::from(ui.key_pressed(Key::Up));
    step(choices, current, delta)
}

pub(crate) fn direction(ui: &Ui<'_>, shifted: bool) -> isize {
    let pressed = |key: char| {
        let key = Shortcut::new(key);
        ui.shortcut_pressed(if shifted { key.shift() } else { key })
    };
    isize::from(pressed(']')) - isize::from(pressed('['))
}

pub(crate) fn step<T: Clone + PartialEq>(
    tabs: &[(T, &str)],
    current: &T,
    delta: isize,
) -> Option<T> {
    if delta == 0 {
        return None;
    }
    let index = tabs.iter().position(|(value, _)| value == current)?;
    tabs.get(index.checked_add_signed(delta)?)
        .map(|(value, _)| value.clone())
}

const PREFERENCES: &str = "preferences.json";
const HISTORY_LIMIT: usize = 20;

#[derive(Default)]
struct Preferences {
    history: Vec<String>,
    mine: Option<Feed>,
    home: Option<Feed>,
    changes: Settings,
}

impl Preferences {
    fn from_settings(settings: &Settings) -> Self {
        let mine = match settings.get("mine_tab").and_then(Value::as_str) {
            Some("history") => Some(Feed::History),
            Some("favorites") => Some(Feed::FAVORITES),
            Some("offline") => Some(Feed::Offline),
            Some("watch_later") => Some(Feed::WatchLater),
            _ => None,
        };
        let terms = settings
            .get("search_history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        Self {
            history: unique_words(terms, HISTORY_LIMIT),
            mine,
            home: None,
            changes: Settings::new(),
        }
    }

    fn home_feed(&self) -> Feed {
        self.home.clone().unwrap_or(Feed::Recommend)
    }

    fn mine_feed(&self) -> Feed {
        self.mine.clone().unwrap_or(Feed::FAVORITES)
    }

    fn remember_mine(&mut self, feed: &Feed) {
        let (tab, name) = match Page::from(feed) {
            Page::Mine(Feed::Offline) => (Feed::Offline, "offline"),
            Page::Mine(Feed::History) => (Feed::History, "history"),
            Page::Mine(Feed::WatchLater) => (Feed::WatchLater, "watch_later"),
            Page::Mine(Feed::Following) => return,
            Page::Mine(_) => (Feed::FAVORITES, "favorites"),
            _ => return,
        };
        if self.mine.as_ref() == Some(&tab) {
            return;
        }
        self.mine = Some(tab);
        self.changes.insert("mine_tab".into(), Value::from(name));
    }

    fn record(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() || self.history.first().is_some_and(|word| word == query) {
            return;
        }
        self.history.retain(|word| word != query);
        self.history.insert(0, query.to_owned());
        self.history.truncate(HISTORY_LIMIT);
        self.save_history();
    }

    fn remove(&mut self, index: usize) {
        if index < self.history.len() {
            self.history.remove(index);
            self.save_history();
        }
    }

    fn clear(&mut self) {
        if !self.history.is_empty() {
            self.history.clear();
            self.save_history();
        }
    }

    fn save_history(&mut self) {
        self.changes
            .insert("search_history".into(), Value::from(self.history.clone()));
    }
}

pub(crate) struct Bar<'a> {
    pub(crate) feed: Option<&'a Feed>,
    pub(crate) search: &'a crate::search::Summary,
    pub(crate) filter: &'a str,
    pub(crate) library: &'a mut Library,
    pub(crate) has_player: bool,
    pub(crate) interactive: bool,
}

#[derive(Default)]
struct FilterBox {
    feed: Option<Feed>,
    applied: String,
    draft: String,
}

impl FilterBox {
    fn ui(&mut self, ui: &mut Ui<'_>, feed: &Feed, local: &str, focus: bool) -> Option<Action> {
        let (label, remote) = match feed {
            Feed::Folder(crate::feed::Folder::UgcSeason { .. }, _) => {
                ("筛选已加载的合集视频", false)
            }
            Feed::Folder(..) => ("搜索收藏、历史与追番", true),
            Feed::Space(_) | Feed::SpaceSearch(..) => (crate::space::SEARCH, true),
            Feed::Following => ("筛选已加载的关注", false),
            Feed::Dynamics(_) => (crate::space::SEARCH, false),
            _ => ("搜索收藏、历史与追番", false),
        };
        let applied = if remote { feed.keyword() } else { local };
        if self.feed.as_ref() != Some(feed) || self.applied != applied {
            self.feed = Some(feed.clone());
            applied.clone_into(&mut self.applied);
            applied.clone_into(&mut self.draft);
        }
        if !filter_input(ui, &mut self.draft, applied, label, focus) {
            return None;
        }
        let text = self.draft.trim();
        if remote {
            crate::library::filtered_feed(feed, text, feed.space_order()).map(Action::Browse)
        } else {
            (text != applied).then(|| Action::Filter(text.into()))
        }
    }
}

pub(crate) fn filter_input(
    ui: &mut Ui<'_>,
    draft: &mut String,
    applied: &str,
    label: &str,
    focus: bool,
) -> bool {
    let ((input, submit), _) = ui.with_theme(ui.theme().with_font_size(16), |ui| {
        search_field(ui, draft, label, 44.)
    });
    if focus {
        ui.focus(&input);
        ui.select_text(&input, 0..draft.len());
    }
    if !ui.input().preedit.is_empty() {
        return false;
    }
    if input.focused() && ui.take_key(Key::Escape) {
        applied.clone_into(draft);
        ui.clear_focus();
        return false;
    }
    let clear = input.changed() && draft.is_empty() && !applied.is_empty();
    if input.submitted() || submit || clear {
        ui.clear_focus();
        return true;
    }
    false
}

#[derive(Default)]
pub(crate) struct Navigation {
    preferences: Preferences,
    writer: Option<Arc<Writer>>,
    search: SearchBox,
    filter: FilterBox,
    from_mine: bool,
    pub(crate) mine: Mine,
}

impl Navigation {
    pub(crate) fn load() -> Self {
        let (settings, writer) = Writer::load(PREFERENCES);
        Self {
            preferences: Preferences::from_settings(&settings),
            writer,
            ..Self::default()
        }
    }

    pub(crate) fn reset_session(&mut self) {
        self.search = SearchBox::default();
        self.filter = FilterBox::default();
        self.preferences.home = None;
        self.from_mine = false;
        self.mine = Mine::default();
    }

    pub(crate) fn focus_search(&mut self) {
        self.search.focus = true;
    }

    pub(crate) fn panel_shortcut(&self, ui: &Ui<'_>, has_player: bool) -> Option<Action> {
        shortcut(ui, None, self.mine.uid(), has_player, &self.preferences)
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        bar: Bar<'_>,
    ) -> Option<Action> {
        let Bar {
            feed,
            search,
            filter,
            library,
            has_player,
            interactive,
        } = bar;
        let page = feed.map(Page::from);
        if let Some(Page::Home(current)) = page {
            self.preferences.home = Some(current.clone());
        }
        if !matches!(page, Some(Page::Space(..))) {
            self.from_mine = matches!(page, Some(Page::Mine(_)));
        }
        if !interactive {
            self.search.panel = None;
            self.search.focus = false;
        }
        if let Some(Feed::Search(_, _, order)) = feed {
            self.search.order = Some(*order);
        }
        self.search.sync(page);
        let uid = self.mine.uid();
        let show_filter = match page {
            Some(Page::Mine(Feed::Offline)) => false,
            Some(Page::Mine(_)) => uid.is_some(),
            _ => true,
        };
        let mut action = None;
        let width = ui.window_size().0;
        let pad = inset(width);
        ui.key("navigation", |ui| {
            ui.row()
                .w_fill()
                .h(bar_height(width))
                .items_center()
                .gap(12)
                .px(pad)
                .drag_window()
                .children(|ui| {
                    if matches!(page, Some(Page::Home(_) | Page::Search(..))) {
                        let current = self.preferences.home_feed();
                        if let Some(next) =
                            home_tabs(ui, &current, width, matches!(page, Some(Page::Home(_))))
                        {
                            action = Some(Action::Browse(next));
                        }
                    } else if matches!(page, Some(Page::Mine(_) | Page::Space(..))) {
                        ui.row().w(home_tabs_width(width)).children(|ui| {
                            if matches!(page, Some(Page::Space(..)))
                                && library.toolbar_back
                                && icon_button(ui, "返回", IconName::ArrowLeft)
                            {
                                action = Some(Action::CloseSpace);
                            }
                        });
                    } else if icon_button(ui, "返回  B", IconName::ArrowLeft) {
                        action = Some(Action::Back);
                    }
                    let search = ui.row().w_fill().justify_center().children(|ui| {
                        ui.row()
                            .w_fill()
                            .max_w(if width >= 1340. { 420 } else { 364 })
                            .items_center()
                            .children(|ui| match page {
                                Some(Page::Mine(_)) if !show_filter => None,
                                Some(Page::Mine(feed) | Page::Space(feed, _)) => {
                                    let focus = interactive
                                        && (std::mem::take(&mut self.search.focus)
                                            || ui.shortcut_pressed(Shortcut::new('f').ctrl()));
                                    if feed.space_mid().is_some() && library.in_collections() {
                                        ui.key("collection-filter", |ui| {
                                            library.collection_search(ui, focus)
                                        });
                                        None
                                    } else {
                                        ui.key("filter", |ui| {
                                            self.filter.ui(ui, feed, filter, focus)
                                        })
                                    }
                                }
                                _ => self.search.ui(ui, client, &mut self.preferences),
                            })
                    });
                    if search.is_some() {
                        action = search;
                    }
                    if icon_button(ui, "关闭窗口", IconName::Close) {
                        ui.request_close();
                    }
                });
            ui.separator();
            if let Some(Page::Mine(current)) = page {
                if let Some(next) = self.mine.header(ui, current, library)
                    && interactive
                {
                    if let Action::Browse(feed) = &next {
                        self.preferences.remember_mine(feed);
                    }
                    action = Some(next);
                }
            } else if let Some(Page::Search(query, tab)) = page {
                let order = self.search.order.unwrap_or(SearchOrder::Default);
                if let Some(next) = tab.toolbar(ui, query, order, search)
                    && interactive
                {
                    action = Some(Action::Browse(next));
                }
            }
        });
        if !self.preferences.changes.is_empty() {
            let fields = std::mem::take(&mut self.preferences.changes);
            if let Some(writer) = &self.writer {
                writer.enqueue(fields);
            }
        }
        if !interactive {
            return None;
        }
        let action = action.or_else(|| shortcut(ui, page, uid, has_player, &self.preferences));
        if matches!(action, Some(Action::FocusSearch)) {
            if !show_filter {
                return None;
            }
            ui.request_repaint();
        }
        action
    }

    pub(crate) fn rail(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut crate::Covers,
        screen: &crate::Page,
        feed: Option<&Feed>,
    ) -> Option<Action> {
        let page = feed.map(Page::from);
        self.mine
            .sync(ui, client, covers, matches!(page, Some(Page::Mine(_))));
        let uid = self.mine.uid();
        let width = rail_width(ui.window_size().0);
        ui.column()
            .w(width)
            .h_fill()
            .items_center()
            .bg_surface()
            .gap(4)
            .py(10)
            .children(|ui| {
                let mut action = None;
                let (_, mark) = ui
                    .column()
                    .w_fill()
                    .h(if width >= 55. { 46 } else { 40 })
                    .center()
                    .children_with_response(logo);
                if mark.clicked() {
                    action = Some(Action::Help);
                }
                mark.hint(ui, "快捷键  ?");
                if rail_item(
                    ui,
                    "首页",
                    IconName::Home,
                    matches!(page, Some(Page::Home(_))),
                    matches!(page, Some(Page::Search(..)))
                        || (!self.from_mine && matches!(page, Some(Page::Space(..)))),
                ) {
                    action = Some(Action::Browse(self.preferences.home_feed()));
                }
                ui.column().h(6).children(|_| {});
                if rail_item(
                    ui,
                    "我的",
                    IconName::User,
                    matches!(page, Some(Page::Mine(_))),
                    self.from_mine && matches!(page, Some(Page::Space(..))),
                ) {
                    action = Some(Action::Browse(self.preferences.mine_feed()));
                }
                ui.spacer();
                if uid.is_some() {
                    let hover = ui.theme().muted;
                    let (_, avatar) = ui
                        .column()
                        .size(40, 40)
                        .center()
                        .rounded_full()
                        .hover(|s| s.bg(hover))
                        .children_with_response(|ui| self.mine.avatar(ui, 32.));
                    avatar.hint(ui, "个人空间  Shift+1 · 右键管理账号");
                    if avatar.clicked() {
                        action = Some(my_space(page, uid));
                    }
                    if crate::back::context_menu(ui, &avatar, |ui| {
                        ui.menu_item("账号管理").clicked()
                    }) == Some(true)
                    {
                        action = Some(Action::Account);
                    }
                } else if icon_button(ui, "扫码登录", IconName::LogIn) {
                    action = Some(Action::Account);
                }
                if rail_item(
                    ui,
                    "消息",
                    IconName::Mail,
                    matches!(screen, crate::Page::Messages),
                    false,
                ) {
                    action = Some(Action::Messages);
                }
                action
            })
    }
}

pub(crate) fn bar_height(width: f32) -> f32 {
    if width >= 1340. { 64. } else { 56. }
}

pub(crate) fn rail_width(width: f32) -> f32 {
    if width >= 1340. { 55. } else { 48. }
}

pub(crate) fn inset(width: f32) -> f32 {
    if width >= 1340. {
        24.
    } else if width >= 900. {
        20.
    } else {
        14.
    }
}

pub(crate) fn grid_padding(ui: &Ui<'_>, feed: &Feed) -> Edges {
    let (width, height) = ui.window_size();
    let pad = inset(width);
    if matches!(feed, Feed::Recommend) {
        // Fractional clip edges can merge CPUI's exposed scroll strips into a full redraw.
        let scale = ui.scale_factor();
        let snap = |edge: f32| (edge * scale).round() / scale;
        let x = rail_width(width);
        let y = bar_height(width) + 1.;
        return Edges {
            left: snap(x + pad) - x,
            top: snap(y + pad) - y,
            right: width - snap(width - pad),
            bottom: height - snap(height - pad),
        };
    }
    let top = if feed.is_mine() {
        12.
    } else if feed.space_mid().is_some() {
        14.
    } else if feed.is_search() {
        16.
    } else {
        pad
    };
    Edges {
        top,
        ..Edges::all(pad)
    }
}

fn logo(ui: &mut Ui<'_>) {
    ui.canvas(32, 32).pointer_events_none().paint(|p| {
        let mut mark = Path::new();
        mark.move_to(6.5, 28.)
            .line_to(8.6, 5.2)
            .quad_to(8.7, 3.9, 10., 4.)
            .line_to(14., 4.2)
            .cubic_to(20., 3.5, 25.2, 7., 25.4, 11.8)
            .cubic_to(25.6, 16., 21.5, 19., 16., 19.)
            .line_to(25.2, 28.2)
            .line_to(19.1, 28.5)
            .line_to(13.4, 20.6)
            .line_to(13., 27.9)
            .quad_to(12.9, 29.1, 11.6, 29.)
            .line_to(7.8, 28.8)
            .close()
            .move_to(15.4, 8.3)
            .line_to(21.4, 11.7)
            .line_to(15.8, 15.)
            .close();
        p.fill_path(&mark, FillRule::EvenOdd, p.theme().accent);
    });
}

fn rail_item(ui: &mut Ui<'_>, label: &str, icon: IconName, active: bool, returning: bool) -> bool {
    let t = ui.theme();
    let color = if active { t.accent } else { t.foreground };
    let height = if ui.window_size().0 >= 1340. { 60 } else { 54 };
    let (_, response) = ui
        .column()
        .w_fill()
        .h(height)
        .center()
        .gap(3)
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            if icon == IconName::User {
                ui.column()
                    .size(21, 21)
                    .rounded_full()
                    .border(1.8, color)
                    .center()
                    .children(|ui| {
                        ui.icon(icon).size(16).text_color(color);
                    });
            } else {
                ui.icon(icon).size(22).text_color(color);
            }
            ui.text(label)
                .text_size(14)
                .line_height(20)
                .text_color(color);
            ui.column()
                .size(4, 4)
                .rounded_full()
                .when(returning, |dot| dot.bg(t.accent))
                .children(|_| {});
        });
    if returning {
        response.hint(ui, "返回上一级");
    }
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response.clicked()
}

fn home_tab_size(width: f32) -> (f32, f32) {
    if width < 820. {
        (44., 0.)
    } else if width >= 1340. {
        (58., 6.)
    } else {
        (50., 6.)
    }
}

fn home_tabs_width(width: f32) -> f32 {
    let (tab, gap) = home_tab_size(width);
    (tab + gap) * HOME.len() as f32 - gap
}

fn home_tabs(ui: &mut Ui<'_>, current: &Feed, width: f32, on_home: bool) -> Option<Feed> {
    let t = ui.theme();
    let mut next = None;
    let (tab, gap) = home_tab_size(width);
    ui.row().items_center().gap(gap).children(|ui| {
        for (feed, label) in HOME {
            let active = current == feed;
            let color = if active { t.accent } else { t.muted_foreground };
            let (_, response) = ui
                .column()
                .w(tab)
                .h(40)
                .center()
                .gap(5)
                .rounded_md()
                .hover(|s| s.bg(t.surface))
                .children_with_response(|ui| {
                    ui.text(label)
                        .text_color(color)
                        .text_size(if width >= 1340. { 16 } else { 14 })
                        .line_height(22);
                    ui.column()
                        .size(24, 2)
                        .rounded_full()
                        .when(active, |c| c.bg(t.accent))
                        .children(|_| {});
                });
            if response.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if response.clicked() {
                next = Some(feed.clone());
            }
        }
    });
    next.or_else(|| {
        if on_home {
            step(HOME, current, direction(ui, false))
        } else {
            None
        }
    })
}

fn icon_button(ui: &mut Ui<'_>, label: &str, icon: IconName) -> bool {
    tooltip::icon(ui, label, icon).clicked()
}

pub(crate) fn refresh(ui: &mut Ui<'_>) -> Option<Action> {
    let pad = if ui.window_size().0 >= 1340. { 6 } else { 3 };
    ui.column()
        .self_end()
        .justify_self_end()
        .bg_surface()
        .rounded(12)
        .p(pad)
        .children(|ui| icon_button(ui, "刷新  R", IconName::Refresh).then_some(Action::Reload))
}

fn my_space(page: Option<Page<'_>>, uid: Option<u64>) -> Action {
    match uid {
        None => Action::Account,
        Some(mid) if matches!(page, Some(Page::Space(_, id)) if id == mid) => Action::CloseSpace,
        Some(mid) => Action::Open(Target::Space(mid)),
    }
}

fn shortcut(
    ui: &Ui<'_>,
    page: Option<Page<'_>>,
    uid: Option<u64>,
    has_player: bool,
    preferences: &Preferences,
) -> Option<Action> {
    let plain = |key: char| ui.shortcut_pressed(Shortcut::new(key));
    let shifted = |key: char| ui.shortcut_pressed(Shortcut::new(key).shift());
    Some(if plain('1') {
        Action::Browse(preferences.home_feed())
    } else if plain('2') {
        Action::Browse(preferences.mine_feed())
    } else if shifted('1') {
        my_space(page, uid)
    } else if shifted('2') {
        Action::Messages
    } else if plain('/') {
        Action::FocusSearch
    } else if shifted('/') {
        Action::Help
    } else if crate::back::page(ui) {
        Action::Back
    } else if plain('r') {
        Action::Reload
    } else if has_player && plain('s') {
        Action::Player
    } else {
        return None;
    })
}

fn search_field(
    ui: &mut Ui<'_>,
    value: &mut String,
    label: &str,
    height: f32,
) -> ((Response, bool), Response) {
    let theme = ui.theme();
    ui.row()
        .w_fill()
        .h(height)
        .pl(10)
        .pr(2)
        .gap(0)
        .items_center()
        .bg(theme.surface)
        .border(1, theme.border_strong)
        .rounded(6)
        .focus_within(|s| s.ring(1, theme.accent))
        .children_with_response(|ui| {
            let input = ui
                .text_input(value)
                .w_fill()
                .unframed()
                .clearable()
                .placeholder(label)
                .aria_label(label)
                .response();
            (input, icon_button(ui, "搜索  Enter", IconName::Search))
        })
}

#[derive(Default)]
struct SearchBox {
    value: String,
    committed: Option<String>,
    order: Option<SearchOrder>,
    focus: bool,
    panel: Option<Suggestions>,
    hot: Option<(Instant, Vec<SearchWord>)>,
    composing: bool,
}

impl SearchBox {
    fn sync(&mut self, page: Option<Page<'_>>) {
        let query = match page {
            Some(Page::Search(query, _)) => Some(query),
            _ => None,
        };
        if query != self.committed.as_deref() {
            self.committed = query.map(str::to_owned);
            self.value = query.unwrap_or_default().to_owned();
            self.panel = None;
        }
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        prefs: &mut Preferences,
    ) -> Option<Action> {
        let composing = !ui.input().preedit.is_empty();
        let ime = composing || self.composing;
        let typing = !ui.input().text.is_empty();
        if let Some(panel) = &mut self.panel {
            if ime || typing {
                panel.active = None;
            } else if !ui.input().command
                && !ui.input().shift
                && panel.handle_keys(ui, prefs, self.value.is_empty())
            {
                self.panel = None;
                ui.clear_focus();
            }
        }
        let ((input, submit), anchor) = if ui.window_size().0 >= 1340. {
            ui.with_theme(ui.theme().with_font_size(16), |ui| {
                search_field(ui, &mut self.value, "搜索视频、番剧、用户", 44.)
            })
        } else {
            search_field(ui, &mut self.value, "搜索视频、番剧、用户", 38.)
        };
        if std::mem::take(&mut self.focus) {
            ui.focus(&input);
            ui.select_text(&input, 0..self.value.len());
        }
        self.composing = input.focused() && composing;
        let term = self.value.trim();
        if (input.submitted() || submit) && !ime {
            let selected = self
                .panel
                .as_ref()
                .filter(|p| input.submitted() && p.term == term)
                .and_then(|panel| panel.selected(prefs));
            let query = selected.unwrap_or(term).to_owned();
            return Some(self.submit(ui, prefs, query));
        }
        if input.focused() && !composing && self.panel.as_ref().is_none_or(|p| p.term != term) {
            self.panel = Some(Suggestions {
                term: term.to_owned(),
                ..Default::default()
            });
        }
        let panel = self.panel.as_mut()?;
        panel.load(ui, client, &mut self.hot);
        if self.composing {
            return None;
        }
        let response = panel.overlay(ui, &anchor, prefs);
        if let Some(action) = response.action {
            match action {
                PanelAction::Search(query) => return Some(self.submit(ui, prefs, query)),
                PanelAction::History(change) => panel.change_history(prefs, change),
            }
            ui.focus(&input);
            ui.request_repaint();
            return None;
        }
        // A pointer press can blur the field before the row receives its release.
        if !input.focused() {
            if response.pressed {
                ui.focus(&input);
            } else {
                self.panel = None;
                ui.request_repaint();
            }
        }
        None
    }

    fn submit(&mut self, ui: &mut Ui<'_>, prefs: &mut Preferences, query: String) -> Action {
        self.panel = None;
        self.value.clone_from(&query);
        ui.clear_focus();
        if query.is_empty() {
            return Action::Browse(prefs.home_feed());
        }
        prefs.record(&query);
        Action::Browse(Feed::Search(
            query,
            SearchTab::All,
            self.order.unwrap_or(SearchOrder::Default),
        ))
    }
}

const HISTORY_COLLAPSED: usize = 10;

enum PanelAction {
    Search(String),
    History(HistoryChange),
}

enum HistoryChange {
    Remove(usize),
    Clear,
    Toggle,
}

#[derive(Default)]
struct PanelResponse {
    action: Option<PanelAction>,
    pressed: bool,
}

impl PanelResponse {
    fn control(&mut self, response: Response, change: HistoryChange) {
        self.pressed |= response.pressed();
        if response.clicked() {
            self.action = Some(PanelAction::History(change));
        }
    }

    fn pick(&mut self, ui: &mut Ui<'_>, response: Response, value: &str, reveal: bool) {
        if reveal {
            ui.scroll_into_view(&response);
        }
        if response.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        self.pressed |= response.pressed();
        if response.clicked() {
            self.action = Some(PanelAction::Search(value.to_owned()));
        }
    }
}

#[derive(Clone, Debug)]
struct SearchWord {
    value: String,
    name: String,
    badge: Option<rigili_bilibili::HotBadge>,
    segments: Vec<rigili_bilibili::SuggestionSegment>,
}

impl From<rigili_bilibili::HotWord> for SearchWord {
    fn from(item: rigili_bilibili::HotWord) -> Self {
        Self {
            value: item.keyword,
            name: item.name,
            badge: item.badge,
            segments: Vec::new(),
        }
    }
}

impl From<rigili_bilibili::SearchSuggestion> for SearchWord {
    fn from(item: rigili_bilibili::SearchSuggestion) -> Self {
        Self {
            value: item.value,
            name: String::new(),
            badge: None,
            segments: item.segments,
        }
    }
}

#[derive(Default)]
struct Suggestions {
    term: String,
    results: Load<Vec<SearchWord>>,
    expanded: bool,
    chips: Vec<cpui::Rect>,
    content_height: f32,
    split: usize,
    active: Option<usize>,
    reveal: bool,
}

impl Suggestions {
    fn load(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        hot: &mut Option<(Instant, Vec<SearchWord>)>,
    ) {
        if !matches!(self.results, Load::Idle | Load::Pending(_)) {
            return;
        }
        if self.term.is_empty()
            && let Some((at, words)) = hot.as_ref()
            && at.elapsed() < Duration::from_secs(300)
        {
            self.results = Load::Ready(words.clone());
            return;
        }
        self.results.load(ui, client, |client| {
            let query = self.term.clone();
            async move {
                if query.is_empty() {
                    let hot = client.hot_words().await?;
                    Ok(words(hot.items.into_iter()))
                } else {
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    let suggestions = client.search_suggestions(&query).await?;
                    Ok(words(suggestions.items.into_iter()))
                }
            }
        });
        if !self.results.is_pending() {
            if self.term.is_empty() && !self.words().is_empty() {
                *hot = Some((Instant::now(), self.words().to_vec()));
            }
            ui.request_repaint();
        }
    }

    fn words(&self) -> &[SearchWord] {
        self.results.value().map_or(&[], Vec::as_slice)
    }

    fn recent<'a>(&self, prefs: &'a Preferences) -> &'a [String] {
        if !self.term.is_empty() {
            &[]
        } else if self.expanded {
            &prefs.history
        } else {
            &prefs.history[..prefs.history.len().min(HISTORY_COLLAPSED)]
        }
    }

    fn selected<'a>(&'a self, prefs: &'a Preferences) -> Option<&'a str> {
        self.recent(prefs)
            .iter()
            .chain(self.words().iter().map(|word| &word.value))
            .nth(self.active?)
            .map(String::as_str)
    }

    fn move_selection(&mut self, down: bool, prefs: &Preferences) {
        let count = self.recent(prefs).len();
        let len = count + self.words().len();
        self.reveal = true;

        if let Some(i) = self.active
            && i < count
            && self.chips.len() == count
            && self.chips[i].h > 0.0
        {
            self.active = self
                .vertical_chip(i, down)
                .or_else(|| (down && count < len).then_some(count));
            return;
        }
        self.active = match (self.active, down) {
            _ if len == 0 => None,
            (None, true) => Some(0),
            (None, false) => Some(len - 1),
            (Some(i), true) if i + 1 < len => Some(i + 1),
            (Some(i), false) if i > 0 => Some(i - 1),
            _ if self.term.is_empty() => None,
            _ => self.active,
        };
    }

    fn change_history(&mut self, prefs: &mut Preferences, change: HistoryChange) {
        match change {
            HistoryChange::Remove(index) => prefs.remove(index),
            HistoryChange::Clear => prefs.clear(),
            HistoryChange::Toggle => self.expanded = !self.expanded,
        }
        self.expanded &= prefs.history.len() > HISTORY_COLLAPSED;
        self.active = None;
        self.chips.clear();
    }

    fn handle_keys(&mut self, ui: &mut Ui<'_>, prefs: &mut Preferences, empty: bool) -> bool {
        if ui.take_key(Key::Escape) {
            return !self.term.is_empty() || self.active.take().is_none();
        }
        let before = self.active;
        if ui.take_key(Key::Down) {
            self.move_selection(true, prefs);
        } else if ui.take_key(Key::Up) {
            self.move_selection(false, prefs);
        } else if empty && let Some(index) = self.active {
            let count = self.recent(prefs).len();
            if index < count {
                if ui.take_key(Key::Delete) {
                    self.change_history(prefs, HistoryChange::Remove(index));
                } else if ui.take_key(Key::Left) {
                    self.active = Some(index.saturating_sub(1));
                } else if ui.take_key(Key::Right) {
                    self.active = Some((index + 1).min(count - 1));
                }
            } else if self.split > 0 && self.split < self.words().len() {
                if index >= count + self.split && ui.take_key(Key::Left) {
                    self.active = Some(index - self.split);
                } else if index < count + self.split && ui.take_key(Key::Right) {
                    self.active = Some((index + self.split).min(count + self.words().len() - 1));
                }
            }
        }
        self.reveal |= before != self.active;
        false
    }

    fn vertical_chip(&self, index: usize, down: bool) -> Option<usize> {
        let current = self.chips.get(index)?;
        let center = |r: &cpui::Rect| r.x + r.w / 2.0;
        let distance = |r: &cpui::Rect| (r.y - current.y).abs();
        let offset = |r: &cpui::Rect| (center(r) - center(current)).abs();
        self.chips
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                if down {
                    r.y > current.y
                } else {
                    r.y < current.y
                }
            })
            .min_by(|(_, a), (_, b)| {
                distance(a)
                    .total_cmp(&distance(b))
                    .then_with(|| offset(a).total_cmp(&offset(b)))
            })
            .map(|(index, _)| index)
    }

    fn history(
        &mut self,
        ui: &mut Ui<'_>,
        prefs: &Preferences,
        width: f32,
        result: &mut PanelResponse,
    ) {
        let theme = ui.theme();
        ui.row().w_fill().items_center().children(|ui| {
            ui.text("搜索历史").font_semibold();
            ui.spacer();
            let clear = ui
                .button("清空")
                .small()
                .ghost()
                .tab_stop(false)
                .aria_label("清空搜索历史")
                .response();
            result.control(clear, HistoryChange::Clear);
        });
        self.chips.clear();
        ui.flow().w_fill().gap(8).children(|ui| {
            for (index, word) in self.recent(prefs).iter().enumerate() {
                let selected = self.active == Some(index);
                let chip = ui
                    .row()
                    .max_w(width)
                    .h(theme.control_height)
                    .pl(10)
                    .pr(2)
                    .gap(2)
                    .items_center()
                    .rounded_md();
                let chip = if selected {
                    chip.bg(theme.accent).hover(|s| s.bg(theme.accent_hover))
                } else {
                    chip.bg(theme.muted).hover(|s| s.bg(theme.secondary))
                };
                let (remove, response) = chip.children_with_response(|ui| {
                    let color = if selected {
                        theme.accent_foreground
                    } else {
                        theme.foreground
                    };
                    ui.text(word).text_color(color).truncate();
                    tooltip::small_button(
                        ui,
                        format_args!("删除搜索历史：{word}"),
                        IconName::Close,
                        |b| b.tab_stop(false).response(),
                    )
                    .hint(ui, "删除  Delete")
                });
                self.chips.push(response.rect());
                result.pick(ui, response, word, selected && self.reveal);
                result.control(remove, HistoryChange::Remove(index));
            }
        });
        if prefs.history.len() > HISTORY_COLLAPSED {
            ui.row().w_fill().justify_center().children(|ui| {
                let (label, icon) = if self.expanded {
                    ("收起", IconName::ChevronUp)
                } else {
                    ("展开更多", IconName::ChevronDown)
                };
                let toggle = ui
                    .button(label)
                    .icon_end(icon)
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .response();
                result.control(toggle, HistoryChange::Toggle);
            });
        }
    }

    fn rows(
        &self,
        ui: &mut Ui<'_>,
        range: std::ops::Range<usize>,
        offset: usize,
        result: &mut PanelResponse,
    ) {
        let theme = ui.theme();
        let hot = self.term.is_empty();
        ui.column()
            .w_fill()
            .gap(if hot { 0 } else { 4 })
            .children(|ui| {
                for index in range {
                    let word = &self.words()[index];
                    let selected = self.active == Some(offset + index);
                    let row = ui
                        .row()
                        .w_fill()
                        .h(if hot { 36 } else { 40 })
                        .px(if hot { 6 } else { 12 })
                        .gap(6)
                        .items_center()
                        .rounded_md();
                    let row = if selected {
                        row.bg(theme.secondary)
                    } else {
                        row.hover(|s| s.bg(theme.muted))
                    };
                    let (_, response) = row.children_with_response(|ui| {
                        if hot {
                            let color = if index < 3 {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            };
                            ui.text(index + 1).w(20).font_semibold().text_color(color);
                        }
                        if word.segments.is_empty() {
                            let label = if word.name.is_empty() {
                                &word.value
                            } else {
                                &word.name
                            };
                            ui.text(label).w_fill().truncate();
                        } else {
                            ui.rich_text::<()>(|text| {
                                for segment in &word.segments {
                                    let color = if segment.highlight {
                                        theme.accent
                                    } else {
                                        theme.foreground
                                    };
                                    text.text(&segment.text).text_color(color);
                                }
                            })
                            .w_fill()
                            .truncate();
                        }
                        match word.badge {
                            Some(rigili_bilibili::HotBadge::Hot) => {
                                ui.badge("热").primary();
                            }
                            Some(rigili_bilibili::HotBadge::New) => {
                                ui.badge("新").warning();
                            }
                            None => {}
                        }
                    });
                    result.pick(ui, response, &word.value, selected && self.reveal);
                }
            });
    }

    fn content(
        &mut self,
        ui: &mut Ui<'_>,
        prefs: &Preferences,
        width: f32,
        result: &mut PanelResponse,
    ) {
        let count = self.recent(prefs).len();
        if count > 0 {
            self.history(ui, prefs, width, result);
        }
        let hot = self.term.is_empty();
        if hot {
            ui.text("热搜").font_semibold();
        }
        if self.words().is_empty() {
            let hint = match &self.results {
                Load::Pending(_) if hot => "正在加载热搜…",
                Load::Pending(_) => "正在加载建议…",
                Load::Failed(_) => "暂时无法加载",
                _ => "暂无结果",
            };
            ui.text(hint).text_sm().muted();
            return;
        }
        let len = self.words().len();

        ui.row().w_fill().gap(12).items_start().children(|ui| {
            self.rows(ui, 0..self.split, count, result);
            if self.split < len {
                self.rows(ui, self.split..len, count, result);
            }
        });
    }

    fn overlay(
        &mut self,
        ui: &mut Ui<'_>,
        anchor: &Response,
        prefs: &Preferences,
    ) -> PanelResponse {
        let rect = anchor.rect();
        let (window_w, window_h) = ui.window_size();
        let width = rect.w.max(240.0).min((window_w - 24.0).max(1.0));
        let room = (window_h - rect.bottom() - 40.0).clamp(1.0, 534.0);
        let inner = (width - 42.0).max(1.0);
        let previous_split = self.split;
        self.split = if self.term.is_empty() && inner >= 300.0 {
            self.words().len().div_ceil(2)
        } else {
            self.words().len()
        };
        if self.split != previous_split {
            ui.request_repaint();
        }
        let estimate = if self.term.is_empty() {
            let history = self.recent(prefs).len();
            32.0 + self.split.max(1) as f32 * 36.0
                + history.div_ceil(3) as f32 * 40.0
                + if history > 0 { 36.0 } else { 0.0 }
        } else {
            (self.words().len().max(1) * 44 - 4) as f32
        };
        let height = if self.content_height > 0.0 {
            self.content_height
        } else {
            estimate
        }
        .min(room);
        let mut result = PanelResponse::default();
        let (measured, overlay) = ui
            .overlay_for(anchor, Place::Below(rect))
            .w(width)
            .p(12)
            .bg_surface()
            .bordered()
            .rounded_md()
            .shadow_md()
            .children_with_response(|ui| {
                ui.key(self.term.is_empty(), |ui| {
                    ui.scroll()
                        .w_fill()
                        .h(height)
                        .gap(0)
                        .scrollbar_gutter()
                        .children(|ui| {
                            let (_, content) =
                                ui.column().w_fill().gap(8).children_with_response(|ui| {
                                    self.content(ui, prefs, inner, &mut result);
                                });
                            content.rect().h
                        })
                })
            });
        if measured <= 0.0 || measured != self.content_height {
            self.content_height = measured;
            ui.request_repaint();
        }
        result.pressed |= overlay.pressed()
            || (ui.input().down
                && ui
                    .input()
                    .pointer
                    .is_some_and(|(x, y)| overlay.rect().contains(x, y)));
        self.reveal = false;
        result
    }
}

fn words(items: impl Iterator<Item = impl Into<SearchWord>>) -> Vec<SearchWord> {
    let mut result = Vec::new();
    for mut item in items.map(Into::<SearchWord>::into) {
        let value = item.value.trim();
        if value.is_empty() || result.iter().any(|word: &SearchWord| word.value == value) {
            continue;
        }
        item.value = value.to_owned();
        result.push(item);
    }
    result
}

fn unique_words(items: impl Iterator<Item = impl AsRef<str>>, limit: usize) -> Vec<String> {
    let mut words = Vec::new();
    for item in items {
        let word = item.as_ref().trim();
        if !word.is_empty() && !words.iter().any(|value| value == word) {
            words.push(word.to_owned());
            if words.len() == limit {
                break;
            }
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_history_preserves_unrelated_settings_and_unsupported_tabs() -> serde_json::Result<()>
    {
        let mut settings: Settings = serde_json::from_str(
            r#"{
            "mine_tab": "offline",
            "search_history": [" 甲 ", "", "乙", "甲", 7],
            "other": {"theme": "light", "flags": [true, null, 3]}
        }"#,
        )?;
        let mut prefs = Preferences::from_settings(&settings);
        assert_eq!(prefs.history, ["甲", "乙"]);
        assert!(prefs.changes.is_empty());
        prefs.record(" 乙 ");
        prefs.remember_mine(&Feed::Following);
        settings.insert("new_setting".into(), Value::from(42));
        settings.extend(prefs.changes);
        assert_eq!(settings["mine_tab"], "offline");
        assert_eq!(settings["search_history"], serde_json::json!(["乙", "甲"]));
        assert_eq!(
            settings["other"],
            serde_json::json!({"theme":"light", "flags":[true, null, 3]})
        );
        assert_eq!(settings["new_setting"], 42);
        Ok(())
    }

    #[test]
    fn mine_tabs_round_trip_without_saving_folder_ids_or_touching_history() {
        let mut settings = Settings::new();
        let mut prefs = Preferences::default();
        assert_eq!(prefs.mine_feed(), Feed::FAVORITES);
        for (feed, name, restored) in [
            (Feed::History, "history", Feed::History),
            (Feed::Offline, "offline", Feed::Offline),
            (Feed::Folders, "favorites", Feed::FAVORITES),
            (Feed::WatchLater, "watch_later", Feed::WatchLater),
            (
                Feed::Folder(
                    crate::feed::Folder::Named {
                        id: 31,
                        title: "个人收藏".into(),
                        collected: false,
                    },
                    "私有关键词".into(),
                ),
                "favorites",
                Feed::FAVORITES,
            ),
            (Feed::History, "history", Feed::History),
            (Feed::FollowedCinema, "favorites", Feed::FAVORITES),
        ] {
            prefs.remember_mine(&feed);
            assert_eq!(prefs.changes.len(), 1);
            assert_eq!(prefs.changes["mine_tab"], name);
            settings.extend(std::mem::take(&mut prefs.changes));
            prefs = Preferences::from_settings(&settings);
            assert_eq!(prefs.mine_feed(), restored);
            prefs.remember_mine(&feed);
            assert!(prefs.changes.is_empty());
        }
    }

    #[test]
    fn in_memory_recents_are_bounded_removable_and_clearable() {
        let mut nav = Navigation::default();
        assert!(nav.writer.is_none());
        let prefs = &mut nav.preferences;
        for i in 0..25 {
            prefs.record(&format!("词{i}"));
        }
        assert_eq!(prefs.history.len(), 20);
        assert_eq!(prefs.history[0], "词24");
        assert_eq!(prefs.history[19], "词5");
        prefs.changes.clear();
        prefs.record(" 词24  ");
        prefs.record(" ");
        prefs.remove(20);
        assert!(prefs.changes.is_empty());
        prefs.remove(0);
        assert_eq!(prefs.history[0], "词23");
        assert_eq!(
            Preferences::from_settings(&prefs.changes).history,
            prefs.history
        );
        prefs.clear();
        assert!(prefs.history.is_empty());
        assert_eq!(prefs.changes["search_history"], serde_json::json!([]));
    }

    #[test]
    fn resetting_the_session_keeps_local_preferences_but_drops_the_draft() {
        let mut nav = Navigation::default();
        nav.preferences.record("已搜索");
        nav.preferences.remember_mine(&Feed::WatchLater);
        nav.search.value = "未提交".into();
        nav.focus_search();
        nav.reset_session();
        assert!(nav.search.value.is_empty());
        assert!(!nav.search.focus);
        assert_eq!(nav.preferences.history, ["已搜索"]);
        assert_eq!(nav.preferences.mine_feed(), Feed::WatchLater);
        assert!(nav.writer.is_none());
    }

    #[test]
    fn recent_selection_precedes_hot_words_only_when_the_query_is_empty() {
        let mut prefs = Preferences::default();
        prefs.record("已搜");
        let mut panel = Suggestions {
            results: Load::Ready(vec!["热词".into()]),
            ..Default::default()
        };
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("已搜"));
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("热词"));
        panel.term = "热".into();
        panel.active = None;
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("热词"));
    }

    #[test]
    fn search_tabs_round_trip_the_committed_query_and_order() {
        let order = SearchOrder::Newest;
        for &(kind, _) in SEARCH {
            let feed = search_feed("原始关键词", kind, order);
            assert!(matches!(Page::from(&feed), Page::Search("原始关键词", tab) if tab == kind));
            assert_eq!(feed, Feed::Search("原始关键词".into(), kind, order));
        }
        let mut search = SearchBox::default();
        let first = Feed::Search("原始关键词".into(), SearchTab::User, order);
        search.sync(Some(Page::from(&first)));
        assert_eq!(search.value, "原始关键词");
        search.value = "未提交".into();
        search.sync(Some(Page::from(&first)));
        assert_eq!(search.value, "未提交");
        search.sync(Some(Page::Search("原始关键词", SearchTab::Live)));
        assert_eq!(search.value, "未提交");
        search.sync(Some(Page::from(&Feed::Search(
            "返回的搜索".into(),
            SearchTab::Live,
            order,
        ))));
        assert_eq!(search.value, "返回的搜索");
        search.sync(None);
        assert!(search.value.is_empty());
    }

    #[test]
    fn tab_boundaries_and_personal_space_follow_the_current_page() {
        assert_eq!(step(HOME, &Feed::Live, -1), None);
        assert_eq!(step(HOME, &Feed::Recommend, 1), Some(Feed::Popular));
        assert!(matches!(my_space(None, None), Action::Account));
        for feed in [Feed::Space(9), Feed::Dynamics(9)] {
            let page = Some(Page::from(&feed));
            assert!(matches!(my_space(page, Some(9)), Action::CloseSpace));
            assert!(matches!(
                my_space(page, Some(4)),
                Action::Open(Target::Space(4))
            ));
        }
    }

    #[test]
    fn suggestions_clamp_at_both_ends() {
        let prefs = Preferences::default();
        let mut panel = Suggestions {
            term: "词".into(),
            ..Default::default()
        };
        panel.move_selection(false, &prefs);
        assert_eq!(panel.active, None);
        panel.results = Load::Ready(vec!["词一".into(), "词二".into()]);
        for (down, expected) in [(false, 1), (true, 1), (false, 0), (false, 0), (true, 1)] {
            panel.move_selection(down, &prefs);
            assert_eq!(panel.active, Some(expected));
        }
    }

    #[test]
    fn hot_words_skip_empty_and_duplicate_words_and_return_to_free_text() {
        let prefs = Preferences::default();
        let mut panel = Suggestions::default();
        panel.move_selection(false, &prefs);
        assert_eq!(panel.selected(&prefs), None);
        panel.results = Load::Ready(words(
            ["  ", " 甲", "甲 ", "乙"].into_iter().map(String::from),
        ));
        assert_eq!(panel.words(), ["甲", "乙"]);
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("甲"));
        panel.move_selection(false, &prefs);
        assert_eq!(panel.selected(&prefs), None);
        panel.move_selection(false, &prefs);
        assert_eq!(panel.selected(&prefs), Some("乙"));
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), None);
    }

    impl From<&str> for SearchWord {
        fn from(value: &str) -> Self {
            Self::from(value.to_owned())
        }
    }

    impl From<String> for SearchWord {
        fn from(value: String) -> Self {
            rigili_bilibili::HotWord {
                keyword: value,
                name: String::new(),
                badge: None,
            }
            .into()
        }
    }

    impl PartialEq<&str> for SearchWord {
        fn eq(&self, other: &&str) -> bool {
            self.value == *other
        }
    }

    #[test]
    fn folded_history_excludes_hidden_items_and_resets_selection_on_changes() {
        let mut prefs = Preferences::default();
        for i in 0..=HISTORY_COLLAPSED {
            prefs.record(&format!("记录{i}"));
        }
        let mut panel = Suggestions {
            active: Some(HISTORY_COLLAPSED),
            results: Load::Ready(vec!["热搜".into()]),
            ..Default::default()
        };
        assert_eq!(panel.selected(&prefs), Some("热搜"));
        panel.change_history(&mut prefs, HistoryChange::Toggle);
        assert_eq!(panel.active, None);
        panel.active = Some(HISTORY_COLLAPSED);
        assert_eq!(panel.selected(&prefs), Some("记录0"));
        panel.change_history(&mut prefs, HistoryChange::Toggle);
        assert_eq!(panel.recent(&prefs).len(), HISTORY_COLLAPSED);
        assert_eq!(panel.active, None);
        panel.change_history(&mut prefs, HistoryChange::Toggle);
        panel.change_history(&mut prefs, HistoryChange::Remove(0));
        assert!(!panel.expanded);
        assert_eq!(panel.recent(&prefs).len(), HISTORY_COLLAPSED);
        panel.change_history(&mut prefs, HistoryChange::Clear);
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("热搜"));
    }

    #[test]
    fn history_arrows_choose_nearest_chip_in_adjacent_row_then_hot_words() {
        let mut prefs = Preferences::default();
        for word in ["甲", "乙", "丙", "丁"] {
            prefs.record(word);
        }
        let mut panel = Suggestions {
            chips: vec![
                cpui::Rect::new(0., 0., 80., 32.),
                cpui::Rect::new(88., 0., 100., 32.),
                cpui::Rect::new(0., 40., 52., 32.),
                cpui::Rect::new(60., 40., 140., 32.),
            ],
            active: Some(1),
            results: Load::Ready(vec!["热词".into()]),
            ..Default::default()
        };
        panel.move_selection(true, &prefs);
        assert_eq!(panel.active, Some(3));
        panel.move_selection(false, &prefs);
        assert_eq!(panel.active, Some(1));
        panel.move_selection(true, &prefs);
        panel.move_selection(true, &prefs);
        assert_eq!(panel.selected(&prefs), Some("热词"));
    }

    #[test]
    fn search_words_keep_display_metadata_and_submit_the_canonical_value() -> anyhow::Result<()> {
        let hot: rigili_bilibili::HotWords = serde_json::from_value(serde_json::json!({"list": [
            {"keyword":" 关键词 ", "show_name":"展示名", "word_type":5}, {"keyword":"关键词"}, {"keyword":" "}
        ]}))?;
        let mut panel = Suggestions {
            results: Load::Ready(words(hot.items.into_iter())),
            active: Some(0),
            ..Default::default()
        };
        assert_eq!(panel.words().len(), 1);
        assert_eq!(panel.words()[0].name, "展示名");
        assert_eq!(panel.words()[0].badge, Some(rigili_bilibili::HotBadge::Hot));
        let prefs = Preferences::default();
        assert_eq!(panel.selected(&prefs), Some("关键词"));
        let item: rigili_bilibili::SearchSuggestion = serde_json::from_value(serde_json::json!({
            "value":"完整词", "name":"<em class=\"suggest_high_light\">完整</em>词"
        }))?;
        panel.term = "完整".into();
        panel.results = Load::Ready(words(std::iter::once(item)));
        assert!(panel.words()[0].segments[0].highlight);
        assert_eq!(panel.selected(&prefs), Some("完整词"));
        Ok(())
    }

    struct Header {
        nav: Navigation,
        client: Arc<Client>,
        feed: Option<Feed>,
        action: Option<Action>,
    }

    impl cpui::App for Header {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let bar = Bar {
                feed: self.feed.as_ref(),
                search: &crate::search::Summary::default(),
                filter: "",
                has_player: true,
                library: &mut Library::default(),
                interactive: true,
            };
            if let Some(action) = self.nav.ui(ui, &self.client, bar) {
                self.action = Some(action);
            }
        }
    }

    struct SearchFixture {
        search: SearchBox,
        prefs: Preferences,
        client: Arc<Client>,
        action: Option<Action>,
    }

    impl SearchFixture {
        fn new() -> anyhow::Result<Self> {
            Ok(Self {
                search: SearchBox {
                    focus: true,
                    hot: Some((
                        Instant::now(),
                        words(["一", "二", "三", "四", "五"].into_iter()),
                    )),
                    ..Default::default()
                },
                prefs: Preferences::default(),
                client: Arc::new(Client::with_data_dir(None)?),
                action: None,
            })
        }
    }

    impl cpui::App for SearchFixture {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = self.search.ui(ui, &self.client, &mut self.prefs) {
                self.action = Some(action);
            }
        }
    }

    #[test]
    fn failed_suggestions_wait_for_a_new_query_across_redraws() -> anyhow::Result<()> {
        let mut app = SearchFixture::new()?;
        let mut target = cpui::Offscreen::new(420., 220., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        for _ in 0..3 {
            ctx.frame(&mut target, &mut app);
        }
        app.search.value = "新词".into();
        app.search.panel = Some(Suggestions {
            term: app.search.value.clone(),
            results: Load::Failed(rigili_bilibili::ApiError::InvalidResponse(
                "请求失败".into(),
            )),
            ..Default::default()
        });
        for _ in 0..3 {
            ctx.frame(&mut target, &mut app);
            assert!(matches!(
                app.search.panel.as_ref().map(|panel| &panel.results),
                Some(Load::Failed(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn hot_columns_follow_width_and_keep_rank_order() -> anyhow::Result<()> {
        for (width, split, picked) in [(420., 3, "四"), (230., 5, "一")] {
            let mut target = cpui::Offscreen::new(width, 220., 1.)?;
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            let mut app = SearchFixture::new()?;
            for _ in 0..4 {
                ctx.frame(&mut target, &mut app);
            }
            assert_eq!(app.search.panel.as_ref().map(|p| p.split), Some(split));
            for key in [Key::Down, Key::Right, Key::Enter] {
                ctx.input.push_shortcut(Shortcut::new(key));
                ctx.frame(&mut target, &mut app);
            }
            assert_eq!(
                app.action,
                Some(Action::Browse(Feed::Search(
                    picked.into(),
                    SearchTab::All,
                    SearchOrder::Default
                )))
            );
        }
        Ok(())
    }

    #[test]
    fn escape_clears_history_selection_but_dismisses_suggestions() -> anyhow::Result<()> {
        let mut target = cpui::Offscreen::new(360., 260., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = SearchFixture::new()?;
        app.prefs.record("历史");
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        for key in [Key::Down, Key::Escape] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut app);
        }
        assert!(
            app.search
                .panel
                .as_ref()
                .is_some_and(|p| p.active.is_none())
        );
        app.search.value = "草稿".into();
        app.search.panel = Some(Suggestions {
            term: "草稿".into(),
            results: Load::Ready(vec!["建议".into()]),
            active: Some(0),
            ..Default::default()
        });
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        assert!(app.search.panel.is_none());
        assert_eq!(app.search.value, "草稿");
        assert!(app.action.is_none());
        Ok(())
    }

    #[test]
    fn empty_enter_returns_to_remembered_home_without_recording() -> anyhow::Result<()> {
        let mut target = cpui::Offscreen::new(360., 260., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = SearchFixture::new()?;
        app.prefs.home = Some(Feed::Popular);
        app.prefs.record("历史");
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
        ctx.input.push_shortcut(Shortcut::new(Key::Enter));
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.action, Some(Action::Browse(Feed::Popular)));
        assert!(app.search.panel.is_none());
        assert_eq!(app.prefs.history, ["历史"]);
        Ok(())
    }

    #[test]
    fn selected_history_preserves_typing_and_ime_commit() -> anyhow::Result<()> {
        for (text, ime) in [("hjklo", false), ("中文", true)] {
            let mut target = cpui::Offscreen::new(360., 260., 1.)?;
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            let mut app = SearchFixture::new()?;
            app.prefs.record("历史");
            for _ in 0..4 {
                ctx.frame(&mut target, &mut app);
            }
            ctx.input.push_shortcut(Shortcut::new(Key::Down));
            ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.search
                    .panel
                    .as_ref()
                    .and_then(|p| p.selected(&app.prefs)),
                Some("历史")
            );
            if ime {
                ctx.input.preedit = "zhong".into();
                ctx.input.push_shortcut(Shortcut::new(Key::Delete));
                ctx.frame(&mut target, &mut app);
                assert_eq!(app.prefs.history, ["历史"]);
                ctx.input.preedit.clear();
            } else {
                ctx.input.push_shortcut(Shortcut::new('h'));
            }
            // Preload the response for the committed text so no request is spawned.
            app.search.panel = Some(Suggestions {
                term: text.into(),
                results: Load::Ready(vec!["候选词".into()]),
                active: Some(0),
                ..Default::default()
            });
            ctx.input.text = text.into();
            if ime {
                ctx.input.push_shortcut(Shortcut::new(Key::Enter));
            }
            ctx.frame(&mut target, &mut app);
            assert_eq!(app.search.value, text);
            assert!(app.action.is_none());
            assert_eq!(app.search.panel.as_ref().and_then(|p| p.active), None);
            ctx.input.push_shortcut(Shortcut::new(Key::Down));
            ctx.frame(&mut target, &mut app);
            ctx.input.push_shortcut(Shortcut::new(Key::Enter));
            ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.action,
                Some(Action::Browse(Feed::Search(
                    "候选词".into(),
                    SearchTab::All,
                    SearchOrder::Default
                )))
            );
        }
        Ok(())
    }

    #[test]
    fn folder_and_upload_filters_keep_global_history_and_home_tab() -> anyhow::Result<()> {
        let mut header = Header {
            nav: Navigation::default(),
            client: Arc::new(Client::with_data_dir(None)?),
            feed: Some(Feed::Popular),
            action: None,
        };
        header.nav.mine = Mine::fixture(42)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.frame(&mut screen, &mut header);
        let order = rigili_bilibili::api::space::SpaceVideoOrder::Plays;
        for (original, expected) in [
            (
                Feed::FAVORITES,
                Feed::Folder(crate::feed::Folder::Default, "投稿".into()),
            ),
            (
                Feed::SpaceSearch(8, order, String::new()),
                Feed::SpaceSearch(8, order, "投稿".into()),
            ),
        ] {
            header.feed = Some(original);
            ctx.frame(&mut screen, &mut header);
            ctx.input.push_shortcut(Shortcut::new('f').ctrl());
            ctx.frame(&mut screen, &mut header);
            ctx.input.text = "投稿".into();
            ctx.frame(&mut screen, &mut header);
            ctx.input.push_shortcut(Shortcut::new(Key::Enter));
            ctx.frame(&mut screen, &mut header);
            assert_eq!(header.action.take(), Some(Action::Browse(expected)));
            assert!(header.nav.preferences.history.is_empty());
            assert!(header.nav.search.panel.is_none());
        }
        ctx.input.push_shortcut(Shortcut::new('1'));
        ctx.frame(&mut screen, &mut header);
        assert_eq!(header.action, Some(Action::Browse(Feed::Popular)));
        Ok(())
    }

    #[test]
    fn compact_header_routes_shortcuts_and_keeps_typing_in_search() -> anyhow::Result<()> {
        let mut target = cpui::Offscreen::new(720.0, 480.0, 1.0)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut header = Header {
            nav: Navigation::default(),
            client: Arc::new(Client::with_data_dir(None)?),
            feed: Some(Feed::CollectedFolders),
            action: None,
        };
        header.nav.mine = Mine::fixture(42)?;
        header.nav.search.hot = Some((Instant::now(), vec!["测试热词".into()]));
        ctx.frame(&mut target, &mut header);
        let mut press = |header: &mut Header, key| {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut target, header);
            header.action.take()
        };
        assert_eq!(press(&mut header, Shortcut::new('s')), Some(Action::Player));
        assert!(matches!(
            press(&mut header, Shortcut::new(']').shift()),
            Some(Action::Browse(Feed::FollowedBangumi))
        ));
        assert!(matches!(
            press(&mut header, Shortcut::new(']')),
            Some(Action::Browse(Feed::WatchLater))
        ));
        assert_eq!(header.nav.preferences.mine_feed(), Feed::WatchLater);
        assert!(matches!(
            press(&mut header, Shortcut::new('2')),
            Some(Action::Browse(Feed::WatchLater))
        ));
        header.feed = Some(Feed::Folder(crate::feed::Folder::Default, "关键词".into()));
        assert_eq!(
            press(&mut header, Shortcut::new(']').shift()),
            Some(Action::Browse(Feed::Folders))
        );
        header.feed = Some(Feed::Search(
            "查询".into(),
            SearchTab::All,
            SearchOrder::Clicks,
        ));
        assert_eq!(
            press(&mut header, Shortcut::new(']').shift()),
            Some(Action::Browse(Feed::Search(
                "查询".into(),
                SearchTab::All,
                SearchOrder::Newest
            )))
        );
        assert_eq!(
            press(&mut header, Shortcut::new(']')),
            Some(Action::Browse(Feed::Search(
                "查询".into(),
                SearchTab::Video,
                SearchOrder::Clicks
            )))
        );
        header.feed = Some(Feed::Search(
            "查询".into(),
            SearchTab::Video,
            SearchOrder::Clicks,
        ));
        assert!(
            matches!(press(&mut header, Shortcut::new(']').shift()), Some(Action::Browse(Feed::Search(q, SearchTab::Video, SearchOrder::Newest))) if q == "查询")
        );
        header.feed = None;
        assert!(matches!(
            press(&mut header, Shortcut::new('/').shift()),
            Some(Action::Help)
        ));
        assert!(matches!(
            press(&mut header, Shortcut::new('2').shift()),
            Some(Action::Messages)
        ));
        assert!(matches!(
            press(&mut header, Shortcut::new('/')),
            Some(Action::FocusSearch)
        ));
        header.nav.preferences.record("可删除的历史");
        header.nav.focus_search();
        assert!(press(&mut header, Shortcut::new(Key::End)).is_none());
        assert!(press(&mut header, Shortcut::new('r')).is_none());
        assert!(press(&mut header, Shortcut::new('2')).is_none());
        assert!(press(&mut header, Shortcut::new('1').shift()).is_none());
        assert!(press(&mut header, Shortcut::new(Key::Down)).is_none());
        assert!(press(&mut header, Shortcut::new(Key::Delete)).is_none());
        assert!(header.nav.preferences.history.is_empty());
        assert!(press(&mut header, Shortcut::new(Key::Down)).is_none());
        assert!(
            matches!(press(&mut header, Shortcut::new(Key::Enter)), Some(Action::Browse(Feed::Search(q, SearchTab::All, SearchOrder::Clicks))) if q == "测试热词")
        );
        assert_eq!(header.nav.preferences.history, ["测试热词"]);
        Ok(())
    }
}

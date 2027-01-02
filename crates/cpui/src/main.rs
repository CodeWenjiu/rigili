rigili_macro::mod_prv!(
    account,
    activation,
    back,
    clipboard,
    comments,
    covers,
    cursor,
    danmaku,
    details,
    diagnostics,
    dynamics,
    feed,
    grid,
    image_cache,
    info,
    library,
    messages,
    mine,
    native,
    navigation,
    player,
    preferences,
    preview,
    queue,
    request,
    search,
    source,
    space,
    subscriptions,
    surface,
    timed,
    tooltip,
    video,
    watch_later,
);

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{App, Color, Frame, Options, Rect, Shortcut, Theme, Ui, Window};
use rigili_bilibili::Client;
use tokio::runtime::Builder;

use account::Account;
use covers::Covers;
use feed::Feed;
use grid::Grid;
use library::Library;
use messages::Messages;
use navigation::Navigation;
use player::{Panel, Playback};
use tooltip::Hint;

#[derive(Debug, Clone, PartialEq)]
enum Target {
    Video {
        bvid: String,
        cid: u64,
        start: Option<f64>,
    },
    History {
        bvid: String,
        cid: u64,
    },
    Live(u64),
    Season(u64),
    Episode(u64),
    Space(u64),
    Folder(u64),
    UgcSeason(u64),
    Article(u64),
    Local(String),
}

impl Target {
    fn video_ids(&self) -> Option<(&str, u64)> {
        match self {
            Self::Video { bvid, cid, .. } | Self::History { bvid, cid } => Some((bvid, *cid)),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    Open(Target),
    NewTab(Target),
    Browse(Feed),
    Filter(String),
    Queue(String, Target),
    Later(String),
    SeasonFavorite(u64, bool),
    RetrySubscriptions,
    SearchFollow(u64),
    Compose(u64, String),
    SpaceDynamics(u64, String),
    CloseSpace,
    Player,
    Account,
    Messages,
    Help,
    Back,
    Reload,
    FocusSearch,
}

#[derive(Default)]
enum Page {
    #[default]
    Grid,
    Account(Box<Account>),
    Messages,
    Help,
}

struct Windows {
    browser: Window,
    player: Window,
    pending: Option<activation::Activation>,
    focus: Option<(Window, Option<String>)>,
    quitting: bool,
}

impl Windows {
    fn desktop() -> Self {
        Self {
            browser: Window::MAIN,
            player: Window::named("player"),
            pending: None,
            focus: None,
            quitting: false,
        }
    }

    fn local_file() -> Self {
        Self {
            browser: Window::named("browser"),
            player: Window::MAIN,
            ..Self::desktop()
        }
    }

    fn raise(&mut self, ui: &mut Ui<'_>, window: Window) {
        if self.quitting || ui.window() == window {
            return;
        }
        self.pending = if ui.is_window_open(window) && ui.window_focused() {
            activation::Activation::request(ui, window)
        } else {
            None
        };
        if self.pending.is_none() {
            ui.open_window(window, options(window == self.player));
        }
        ui.waker().wake();
    }
}

fn theme() -> Theme {
    let surface = Color::hex(0x212227);
    let foreground = Color::hex(0xe3e5e7);
    Theme {
        background: Color::hex(0x18191c),
        surface,
        foreground,
        tooltip: surface,
        tooltip_foreground: foreground,
        muted: Color::hex(0x232427),
        muted_foreground: Color::hex(0x9499a0),
        border: Color::hex(0x2b2c30),
        border_strong: Color::hex(0x3a3c40),
        ..Theme::dark().with_accent(Color::hex(0xfb7299))
    }
}

fn options(player: bool) -> Options {
    let options = if player {
        Options::new("Rigili · 播放器")
            .size(1120, 760)
            .fullscreen(Playback::START_FULLSCREEN)
            .transparent(true)
    } else {
        Options::new("Rigili").size(1224, 840)
    };
    options
        .pause_loading_when_unfocused(true)
        .app_id("rigili")
        .decorations(false)
        .min_size(720, 440)
        .theme(theme())
}

struct Desktop {
    client: Arc<Client>,
    covers: Covers,
    navigation: Navigation,
    library: Library,
    messages: Messages,
    history: VecDeque<Grid>,
    search: search::Summary,
    page: Page,
    playback: Playback,
    notice: Option<(Window, &'static str, Instant)>,
    later: watch_later::WatchLater,
    subscriptions: subscriptions::Subscriptions,
    windows: Windows,
    player_help: bool,
}

impl Desktop {
    fn new(client: Client) -> anyhow::Result<Self> {
        Self::with_state(client, Navigation::load(), Playback::load())
    }

    fn with_state(
        client: Client,
        navigation: Navigation,
        playback: Playback,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            client: Arc::new(client),
            covers: Covers::new()?,
            navigation,
            library: Library::default(),
            messages: Messages::default(),
            history: VecDeque::from([Grid::new(Feed::Recommend)]),
            search: search::Summary::default(),
            page: Page::Grid,
            playback,
            notice: None,
            later: watch_later::WatchLater::default(),
            subscriptions: subscriptions::Subscriptions::default(),
            windows: Windows::desktop(),
            player_help: false,
        })
    }

    fn notify(&mut self, window: Window, text: &'static str) {
        self.notice = Some((window, text, Instant::now() + Duration::from_secs(3)));
    }

    fn browse(&mut self, feed: Feed) {
        self.page = Page::Grid;
        visit(&mut self.history, feed);
    }

    fn reset_account(&mut self) {
        self.covers.clear();
        self.history = VecDeque::from([Grid::new(Feed::Recommend)]);
        self.close_player();
        self.navigation.reset_session();
        self.search = search::Summary::default();
        self.library = Library::default();
        self.messages = Messages::default();
        self.later = watch_later::WatchLater::default();
        self.subscriptions = subscriptions::Subscriptions::default();
        self.notice = None;
    }

    fn close_player(&mut self) {
        self.covers.close_window(self.windows.player);
        self.playback.close();
        self.playback.reset_session();
        self.player_help = false;
    }

    fn dispatch(&mut self, ui: &mut Ui<'_>, action: Action) {
        ui.request_repaint();
        let playing = ui.window() == self.windows.player;
        if !playing && let Some(grid) = self.history.back_mut() {
            grid.stop_preview();
        }
        if matches!(action, Action::FocusSearch) {
            self.page = Page::Grid;
            self.navigation.focus_search();
            return;
        }
        ui.clear_focus();
        match action {
            Action::Browse(feed) => {
                self.browse(feed);
                if playing {
                    self.windows.raise(ui, self.windows.browser);
                }
            }
            Action::SpaceDynamics(mid, query) => {
                self.browse(Feed::Dynamics(mid));
                if let Some(grid) = self.history.back_mut() {
                    grid.set_filter(&query);
                }
            }
            Action::Filter(text) => {
                if let Some(grid) = self.history.back_mut() {
                    grid.set_filter(&text);
                }
            }
            Action::Account => {
                self.page = if matches!(self.page, Page::Account(_)) {
                    Page::Grid
                } else {
                    Page::Account(Box::default())
                }
            }
            Action::Compose(mid, name) => {
                if let Some(account) = self.navigation.mine.uid() {
                    if !self.messages.compose(account, mid, name) {
                        self.notify(ui.window(), "请先处理当前私信草稿");
                    }
                    self.page = Page::Messages;
                } else {
                    self.page = Page::Account(Box::default());
                }
            }
            Action::Messages => {
                self.page = if matches!(self.page, Page::Messages) {
                    Page::Grid
                } else {
                    Page::Messages
                }
            }
            Action::Help if playing => self.player_help = !self.player_help,
            Action::Help if matches!(self.page, Page::Help) => self.back(),
            Action::Help => self.page = Page::Help,
            Action::Player => {
                if self.playback.has_tab() {
                    self.windows.raise(ui, self.windows.player);
                }
            }
            Action::Back if playing && !self.playback.has_tab() => ui.request_close(),
            Action::Back if playing => self.windows.raise(ui, self.windows.browser),
            Action::Back => self.back(),
            Action::CloseSpace => self.close_space(),
            Action::Reload if playing => self.playback.reload(),
            Action::Reload => match &mut self.page {
                Page::Grid => {
                    if let Some(grid) = self.history.back_mut() {
                        if matches!(
                            grid.feed(),
                            Feed::CollectedFolders
                                | Feed::Folder(feed::Folder::UgcSeason { .. }, _)
                        ) || self.library.in_collections()
                        {
                            self.subscriptions.refresh();
                        }
                        if grid.feed().space_mid().is_some() {
                            self.library.reload_space();
                            if self.library.in_collections() {
                                return;
                            }
                        }
                        if grid.feed().is_mine() {
                            self.navigation.mine.refresh(ui, &self.client);
                        }
                        if matches!(grid.feed(), Feed::Search(_, feed::SearchTab::All, _)) {
                            self.search.reload();
                        }
                        grid.reload();
                    }
                }
                Page::Messages => self.messages.reload(),
                Page::Account(account) => **account = Account::default(),
                Page::Help => {}
            },
            Action::SearchFollow(mid) => self.search.toggle(ui, &self.client, mid),
            Action::Later(bvid) => {
                if let Some(message) = self.later.toggle(ui, &self.client, bvid) {
                    self.notify(ui.window(), message);
                }
            }
            Action::SeasonFavorite(id, add) => {
                if let Some(message) = self.subscriptions.set(ui, &self.client, id, add) {
                    self.notify(ui.window(), message);
                }
            }
            Action::RetrySubscriptions => self.subscriptions.retry(),
            Action::Queue(title, target) => {
                self.playback.enqueue(title, target);
                self.notify(ui.window(), "已加入播放列表");
            }
            Action::Open(Target::Space(mid)) | Action::NewTab(Target::Space(mid)) => {
                self.browse(Feed::Space(mid));
                self.windows.raise(ui, self.windows.browser);
            }
            Action::Open(target @ (Target::Folder(_) | Target::UgcSeason(_)))
            | Action::NewTab(target @ (Target::Folder(_) | Target::UgcSeason(_))) => {
                if let Some(folder) = self.history.back().and_then(|grid| grid.folder(&target)) {
                    if let Target::UgcSeason(id) = target {
                        self.subscriptions.remember(id, true);
                    }
                    self.browse(Feed::Folder(folder, String::new()));
                    self.windows.raise(ui, self.windows.browser);
                }
            }
            Action::Open(Target::Article(id)) | Action::NewTab(Target::Article(id)) => {
                let url = format!("https://www.bilibili.com/read/cv{id}");
                tokio::task::spawn_blocking(move || {
                    std::process::Command::new("xdg-open").arg(url).status()
                });
            }
            Action::Open(target) => self.play(ui, target, false),
            Action::NewTab(target) => self.play(ui, target, true),
            Action::FocusSearch => unreachable!(),
        }
    }

    fn play(&mut self, ui: &mut Ui<'_>, target: Target, new_tab: bool) {
        self.player_help = false;
        self.playback.open(target, new_tab);
        self.windows.raise(ui, self.windows.player);
    }

    fn close_space(&mut self) {
        let Some(mid) = self.history.back().and_then(|grid| grid.feed().space_mid()) else {
            return;
        };
        while self
            .history
            .back()
            .is_some_and(|grid| grid.feed().space_mid() == Some(mid))
        {
            self.history.pop_back();
        }
        if self.history.is_empty() {
            self.history.push_back(Grid::new(Feed::Recommend));
        }
        self.library = Library::default();
    }

    fn back(&mut self) {
        if matches!(self.page, Page::Grid) {
            if self.library.back() || self.history.back_mut().is_some_and(Grid::exit_selection) {
                return;
            }
            if let Some(grid) = self.history.back_mut()
                && !grid.filter().is_empty()
            {
                grid.set_filter("");
            } else if self.history.len() > 1 {
                self.history.pop_back();
            }
        }
        self.page = Page::Grid;
    }

    fn browser(&mut self, ui: &mut Ui<'_>) -> Option<Action> {
        let interactive = matches!(self.page, Page::Grid);
        let feed = self.history.back().map(|grid| grid.feed().clone());
        let feed = feed.as_ref();
        self.search.update(ui, &self.client, feed);
        let content = ui
            .row()
            .fill()
            .gap(0)
            .disabled(!interactive)
            .children(|ui| {
                let rail =
                    self.navigation
                        .rail(ui, &self.client, &mut self.covers, &self.page, feed);
                let width = ui.window_size().0;
                let content = ui
                    .column()
                    .w(width - navigation::rail_width(width))
                    .h_fill()
                    .min_w(0)
                    .gap(0)
                    .children(|ui| {
                        let bar = navigation::Bar {
                            feed,
                            search: &self.search,
                            filter: self.history.back().map_or("", Grid::filter),
                            library: &mut self.library,
                            has_player: self.playback.has_tab(),
                            interactive,
                        };
                        let header = self.navigation.ui(ui, &self.client, bar);
                        let body = if feed.and_then(Feed::space_mid).is_some() {
                            ui.column()
                                .fill()
                                .min_h(0)
                                .gap(0)
                                .overflow_hidden()
                                .children(|ui| self.pages(ui, interactive))
                        } else {
                            self.pages(ui, interactive)
                        };
                        header.or(body)
                    });
                rail.or(content)
            });
        if interactive {
            content
        } else {
            self.overlay(ui)
        }
    }

    fn pages(&mut self, ui: &mut Ui<'_>, interactive: bool) -> Option<Action> {
        let grid = self.history.back_mut()?;
        if grid.feed().is_mine() && self.navigation.mine.uid().is_none() {
            grid.stop_preview();
            return mine::login_prompt(ui);
        }
        if interactive && !matches!(grid.feed(), Feed::WatchLater) {
            self.later.ensure(ui, &self.client);
        }
        grid.poll(ui, &mut self.later, &mut self.subscriptions);
        let (hidden, action) = self.library.ui(
            ui,
            &self.client,
            grid.library_view(self.navigation.mine.profile(), interactive),
            &mut self.covers,
            &self.later,
            &mut self.subscriptions,
        );
        if hidden || matches!(grid.feed(), Feed::Offline) {
            grid.stop_preview();
            if matches!(grid.feed(), Feed::Offline) {
                let pad = navigation::inset(ui.window_size().0);
                ui.column().px(pad).pt(12).children(|ui| {
                    ui.text("离线缓存暂未支持").muted();
                });
            }
            action
        } else {
            let padding = navigation::grid_padding(ui, grid.feed());
            let body = ui
                .stack()
                .fill()
                .min_w(0)
                .min_h(0)
                .overflow_hidden()
                .padding(padding)
                .children(|ui| {
                    let content = grid.ui(
                        ui,
                        &self.client,
                        &mut self.covers,
                        &self.later,
                        self.search.feature(grid.feed()),
                        interactive,
                    );
                    if grid.scrolling(ui) {
                        content
                    } else {
                        navigation::refresh(ui).or(content)
                    }
                });
            action.or(body)
        }
    }

    fn overlay(&mut self, ui: &mut Ui<'_>) -> Option<Action> {
        let (width, height) = ui.window_size();
        let playing = ui.window() == self.windows.player;
        let page = if playing {
            &mut Page::Help
        } else {
            &mut self.page
        };
        let messages = matches!(page, Page::Messages);
        let confirming = (messages && self.messages.confirming_discard(ui))
            || (matches!(page, Page::Account(_)) && ui.is_dialog_open(account::LOGOUT));
        let nested = (messages && self.messages.composing())
            || matches!(page, Page::Account(account) if account.logging_in());
        let help_open = matches!(page, Page::Help);
        let close = || if playing { Action::Help } else { Action::Back };
        let (x, y, w, h, label) = if messages {
            let x = navigation::rail_width(width) + 8.;
            let y = navigation::bar_height(width) + 8.;
            (x, y, (width - x - 8.).min(600.), height - y - 8., "消息")
        } else {
            let (w, h, label) = if let Page::Account(account) = page {
                let signed_in = self.client.account_uid().is_ok_and(|id| id != 0);
                (
                    if signed_in { 600. } else { 420. },
                    account.panel_height(),
                    "账号",
                )
            } else if playing {
                (560., 720., "播放器快捷键")
            } else {
                (560., 600., "主界面快捷键")
            };
            let w = (width - 40.).min(w);
            let h = (height - 40.).min(h);
            ((width - w) * 0.5, (height - h) * 0.5, w, h, label)
        };
        let (_, scrim) = ui
            .overlay(cpui::Place::At(0., 0.))
            .size(width, height)
            .bg(Color::hex(0).alpha(if messages { 0.08 } else { 0.32 }))
            .children_with_response(|_| {});
        let mut changed = false;
        let action = ui.key(label, |ui| {
            ui.overlay(cpui::Place::At(x, y))
                .size(w, h)
                .min_w(0)
                .min_h(0)
                .gap(0)
                .bg_surface()
                .bordered()
                .rounded_lg()
                .shadow_md()
                .overflow_hidden()
                .children(|ui| {
                    let closed = ui
                        .row()
                        .w_fill()
                        .items_center()
                        .px(10)
                        .py(4)
                        .children(|ui| {
                            ui.text(label).font_semibold();
                            ui.spacer();
                            tooltip::button(ui, "关闭", cpui::IconName::Close, |b| b.response())
                                .hint(ui, "关闭  B")
                                .clicked()
                        });
                    ui.separator();
                    if closed {
                        return Some(close());
                    }
                    match page {
                        Page::Account(account) => {
                            changed = account.ui(ui, &self.client, &mut self.covers);
                            account.action.take()
                        }
                        Page::Messages => self.messages.ui(ui, &self.client, &mut self.covers),
                        Page::Help => {
                            let media = playing.then(|| self.playback.media_details());
                            help(
                                ui,
                                media.as_deref(),
                                playing && self.playback.is_live(),
                                &diagnostics::memory_label(),
                            );
                            None
                        }
                        Page::Grid => None,
                    }
                })
        });
        if changed {
            self.reset_account();
            ui.waker().wake();
            ui.request_repaint();
        }
        action.or_else(|| {
            if confirming || (nested && back::pressed(ui)) {
                return None;
            }
            if scrim.clicked()
                || back::pressed(ui)
                || (help_open && ui.shortcut_pressed(Shortcut::new('/').shift()))
            {
                Some(close())
            } else if messages {
                self.navigation.panel_shortcut(ui, self.playback.has_tab())
            } else {
                None
            }
        })
    }
}

impl App for Desktop {
    fn update(&mut self, app: &mut cpui::AppControl<'_>) {
        if self.windows.quitting || app.windows().is_empty() {
            app.quit();
        } else if let Some((window, token)) = self.windows.focus.take() {
            app.focus_window_with_token(window, token.as_deref());
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        back::begin(ui);
        clipboard::feedback(ui);
        if let Some(request) = &mut self.windows.pending
            && let Some(result) = request.poll(ui)
        {
            self.windows.pending = None;
            self.windows.focus = Some(result);
            ui.waker().wake();
        }
        self.covers.poll();
        if let Some((window, result)) = self.subscriptions.poll(ui, &self.client) {
            let directory = self
                .history
                .iter_mut()
                .find(|grid| grid.feed() == &Feed::CollectedFolders);
            let message = match result {
                Ok(subscriptions::Update::Added) => {
                    if let Some(grid) = directory {
                        grid.reload();
                    }
                    "已收藏合集"
                }
                Ok(subscriptions::Update::Removed(id)) => {
                    if let Some(grid) = directory {
                        grid.remove_season(id);
                    }
                    "已取消收藏合集"
                }
                Err(message) => message,
            };
            self.notify(window, message);
        }
        if let Some((window, result)) = self.later.poll(ui, &self.client) {
            let grid = self
                .history
                .iter_mut()
                .find(|grid| grid.feed() == &Feed::WatchLater);
            let message = match result {
                Ok(watch_later::Change::Added) => {
                    if let Some(grid) = grid {
                        grid.reload();
                    }
                    "已加入稍后再看"
                }
                Ok(watch_later::Change::Removed(id)) => {
                    if let Some(grid) = grid {
                        grid.remove_later(&id);
                    }
                    "已从稍后再看移除"
                }
                Err(message) => message,
            };
            self.notify(window, message);
        }
        let action = if ui.window() == self.windows.player {
            if !self.playback.has_tab() {
                ui.request_close();
                return;
            }

            self.playback.poll_background(ui);
            let content = ui
                .column()
                .fill()
                .gap(0)
                .disabled(self.player_help)
                .children(|ui| {
                    self.playback.ui(
                        ui,
                        &self.client,
                        &mut self.covers,
                        &mut self.later,
                        &mut self.subscriptions,
                        !self.player_help,
                    )
                });
            if self.player_help {
                self.overlay(ui)
            } else {
                content
            }
        } else {
            if let Some(notice) = self.messages.poll_send(&self.client) {
                self.notify(ui.window(), notice);
            }
            self.browser(ui)
        };
        if let Some((window, notice, expiry)) = self.notice
            && ui.window() == window
        {
            if let Some(left) = expiry.checked_duration_since(Instant::now()) {
                let (w, h) = ui.window_size();
                ui.overlay(cpui::Place::At((w - 220.) / 2., h - 76.))
                    .w(220)
                    .bg_surface()
                    .rounded_md()
                    .p(10)
                    .items_center()
                    .children(|ui| {
                        ui.text(notice).text_sm();
                    });
                ui.request_repaint_after(left);
            } else {
                self.notice = None;
            }
        }
        self.covers.finish_frame(ui);
        if let Some(action) = action {
            self.dispatch(ui, action);
        }
    }

    fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
        if tag == video::PAINT_TAG {
            self.playback.paint(frame, rect);
        }
    }

    fn close_requested(&mut self, window: Window) -> bool {
        self.windows.pending = None;
        self.windows.focus = None;
        if window == self.windows.browser {
            self.windows.quitting = true;
            if let Some(grid) = self.history.back_mut() {
                grid.stop_preview();
            }
        }
        if window == self.windows.browser || window == self.windows.player {
            self.close_player();
        }
        true
    }
}

fn visit(history: &mut VecDeque<Grid>, feed: Feed) {
    if let Some(current) = history.back_mut() {
        let leaving = current.feed() != &feed;
        current.invalidate_history(leaving);
        if !leaving {
            return;
        }
    }
    let cached = history
        .iter()
        .position(|grid| grid.feed() == &feed)
        .and_then(|i| history.remove(i));
    if history.len() == 8 {
        history.pop_front();
    }
    history.push_back(cached.unwrap_or_else(|| Grid::new(feed)));
}

fn help(ui: &mut Ui<'_>, media: Option<&str>, live: bool, memory: &str) {
    const BROWSER: &[(&str, &str)] = &[
        ("搜索或筛选当前页面", "/"),
        ("在个人列表、投稿或合集中查找", "Ctrl+F"),
        ("首页 / 我的", "1 / 2"),
        ("个人空间 / 消息", "Shift+1 / Shift+2"),
        ("切换分类", "[ / ]"),
        ("切换子分类", "Shift+[ / Shift+]"),
        ("开始或退出键盘选择", "I"),
        ("向左、下、上、右移动", "H / J / K / L"),
        ("打开 / 在新标签播放", "O / Shift+O"),
        ("打开 UP 主空间", "A"),
        ("加入播放列表", "N"),
        ("收藏或取消收藏选中的合集", "Z"),
        ("切换到播放器", "S"),
        ("刷新当前页面", "R"),
        ("退出选择或返回上一级", "B"),
    ];
    const PLAYER: &[(&str, &str)] = &[
        ("切换到主界面", "S"),
        ("退出选择或返回上一级", "B"),
        ("播放 / 暂停", "Space"),
        ("快退 / 快进 5 秒", "← / →"),
        ("临时 4 倍速，松开恢复", "长按 →"),
        ("降低 / 提高倍速", "Shift+← / Shift+→"),
        ("从头播放 / 重新加载", "0 / R"),
        ("静音 / 全屏", "M / F"),
        ("弹幕 / 字幕", "D / T"),
        ("CDN 线路", "G"),
        ("上一分 P 或上一集 / 下一分 P 或下一集", "Shift+[ / Shift+]"),
        ("播放列表上一项 / 下一项", "< / >"),
        ("下一标签 / 上一标签", "Tab / Shift+Tab"),
        ("关闭当前标签", "Ctrl+W"),
        ("简介 / 评论 / 播放列表 / 侧栏", "X / C / V / P"),
        ("切换侧栏标签", "[ / ]"),
        ("侧栏键盘导航 / 下移 / 上移", "I / J / K"),
        ("播放选中项 / 在新标签播放", "O / Shift+O"),
        ("将选中的分集、合集视频或推荐加入播放列表", "N"),
        ("选中合集卡片时收藏或取消收藏", "Z"),
        ("打开 UP 主空间 / 展开简介", "A / E"),
        ("点赞 / 三连（最多投 2 枚硬币）", "U / 长按 U 2 秒"),
        ("发弹幕（聚焦评论区时写评论）", "/"),
        ("逐层进入合集、分 P 或回复 / 返回上一级", "L / H"),
        ("展开评论 / 点赞 / 看图", "E / U / O"),
        ("收起 / 展开播放列表分支", "H / L"),
        ("删除选中的分支", "Delete"),
    ];
    const LIVE: &[(&str, &str)] = &[
        ("切换到主界面", "S"),
        ("关闭弹窗或返回上一级", "B"),
        ("播放 / 暂停", "Space"),
        ("重新连接直播", "R"),
        ("静音 / 全屏", "M / F"),
        ("显示或隐藏直播弹幕", "D"),
        ("CDN 线路", "G"),
        ("发送直播弹幕", "/"),
        ("下一标签 / 上一标签", "Tab / Shift+Tab"),
        ("关闭当前标签", "Ctrl+W"),
    ];
    let player = media.is_some();
    let rows = if live {
        LIVE
    } else if player {
        PLAYER
    } else {
        BROWSER
    };
    ui.scroll().fill().p(12).gap(2).children(|ui| {
        if let Some(details) = media.filter(|s| !s.is_empty()) {
            for line in details.lines() {
                ui.text(line).w_fill().text_sm().tabular_nums(true);
            }
            ui.separator();
        }
        for &(label, keys) in rows {
            ui.row()
                .w_fill()
                .min_h(if player { 23 } else { 25 })
                .items_center()
                .gap(16)
                .children(|ui| {
                    ui.text(label).w_fill().text_sm();
                    ui.kbd(keys);
                });
        }
    });
    ui.separator();
    ui.column().w_fill().px(16).py(8).gap(2).children(|ui| {
        ui.text("按 B 或 ? 返回").text_sm().muted();
        for line in memory.lines() {
            ui.text(line).w_fill().text_sm().muted().tabular_nums(true);
        }
    });
    ui.request_repaint_after(Duration::from_secs(1));
}

fn main() -> anyhow::Result<()> {
    let _diagnostics = diagnostics::init();
    let runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .enable_all()
        .build()?;
    let _entered = runtime.enter();
    let mut app = Desktop::new(Client::new()?)?;
    let mut args = std::env::args().skip(1);
    if let Some(option) = args.next() {
        anyhow::ensure!(option == "--file", "用法：rigili [--file 本地视频路径]");
        let path = args
            .next()
            .ok_or_else(|| anyhow::anyhow!("请提供视频路径"))?;
        app.windows = Windows::local_file();
        app.playback.open(Target::Local(path), false);
    }
    let options = options(app.windows.player == Window::MAIN);
    cpui::run(options, app).map_err(|e| anyhow::anyhow!("无法打开窗口：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_memory_rows_stay_visible_below_the_scroll_area() -> anyhow::Result<()> {
        const MIB: u64 = 1024 * 1024;
        let memory = rigili_monitor::MemorySnapshot {
            rss_bytes: 220 * MIB,
            rss_peak_bytes: 230 * MIB,
            pss_bytes: Some(153 * MIB),
            pss_peak_bytes: Some(160 * MIB),
            private_bytes: Some(104 * MIB),
            gpu_resident_bytes: Some(148 * MIB),
            gpu_peak_bytes: Some(150 * MIB),
            gpu_shared_bytes: Some(94 * MIB),
            ..Default::default()
        }
        .details()
        .expect("memory statistics");
        const MEDIA: &str = "视频  3840×2160 · HEVC · HDR (PQ) → SDR 色调映射\n音轨  FLAC · 96 kHz · 24 位 · 2 声道\n应用音频输出  96 kHz · 32 位浮点 · 立体声";
        struct Help(bool, String);
        impl App for Help {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column()
                    .fill()
                    .gap(0)
                    .children(|ui| help(ui, self.0.then_some(MEDIA), false, &self.1));
            }
        }
        for (player, width) in [(false, 560.), (true, 340.)] {
            let mut ctx = cpui::Context::new(theme());
            let mut screen = cpui::Offscreen::new(width, 350., 1.)?;
            let mut app = Help(player, memory.clone());
            ctx.frame(&mut screen, &mut app);
            let nodes = ctx.accessibility().nodes;
            let mut bottom = 0.;
            for line in MEDIA
                .lines()
                .filter(|_| player)
                .chain(std::iter::once("按 B 或 ? 返回"))
                .chain(memory.lines())
            {
                let bounds = nodes
                    .iter()
                    .find(|(_, n)| n.value() == Some(line) || n.label() == Some(line))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {line}"))?;
                assert!(bounds.x0 >= 0. && bounds.x1 <= f64::from(width), "{line}");
                assert!(bounds.y0 >= bottom && bounds.y1 <= 350., "{line}");
                bottom = bounds.y1;
            }
        }
        Ok(())
    }

    pub(crate) fn click_label(
        ctx: &mut cpui::Context,
        screen: &mut cpui::Offscreen,
        app: &mut impl cpui::App,
        label: &str,
    ) -> anyhow::Result<cpui::FrameOutput> {
        ctx.frame(screen, app);
        let bounds = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .ok_or_else(|| anyhow::anyhow!("missing {label}"))?;
        assert!(bounds.x0 >= 0. && bounds.x1 <= f64::from(screen.snapshot().width));
        ctx.input.pointer = Some((
            ((bounds.x0 + bounds.x1) / 2.) as f32,
            ((bounds.y0 + bounds.y1) / 2.) as f32,
        ));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(screen, app);
        (ctx.input.released, ctx.input.down) = (true, false);
        Ok(ctx.frame(screen, app))
    }

    #[tokio::test]
    async fn closing_home_clears_all_tabs_and_cannot_reopen_home() -> anyhow::Result<()> {
        let mut app = Desktop::with_state(
            Client::with_data_dir(None)?,
            Navigation::default(),
            Playback::default(),
        )?;
        app.playback.open(Target::Local("a.mp4".into()), false);
        app.playback.open(Target::Local("b.mp4".into()), true);
        let player = app.windows.player;
        let browser = app.windows.browser;
        app.windows.focus = Some((player, None));
        assert!(app.close_requested(browser));
        assert!(app.windows.quitting);
        assert!(app.windows.focus.is_none());
        assert!(!app.playback.has_tab());
        let mut ctx = cpui::Context::new(theme());
        ctx.set_windows(player, &[player]);
        let mut screen = cpui::Offscreen::new(880., 540., 1.)?;
        ctx.input.push_shortcut(Shortcut::new('s'));
        let output = ctx.frame(&mut screen, &mut app);
        assert!(output.open_windows.is_empty());
        assert!(output.request_close);
        Ok(())
    }

    #[tokio::test]
    async fn local_file_can_open_home_and_player_close_leaves_home_running() -> anyhow::Result<()> {
        let mut app = Desktop::with_state(
            Client::with_data_dir(None)?,
            Navigation::default(),
            Playback::default(),
        )?;
        app.windows = Windows::local_file();
        app.playback.open(Target::Local(String::new()), false);
        let player = app.windows.player;
        let browser = app.windows.browser;
        let mut ctx = cpui::Context::new(theme());
        ctx.set_windows(player, &[player]);
        let mut screen = cpui::Offscreen::new(880., 540., 1.)?;
        ctx.input.push_shortcut(Shortcut::new('s'));
        let output = ctx.frame(&mut screen, &mut app);
        assert_eq!(output.open_windows.len(), 1);
        assert_eq!(output.open_windows[0].0, browser);
        assert!(!output.request_close && app.playback.has_tab());
        assert!(app.close_requested(player));
        assert!(!app.playback.has_tab());
        assert!(!app.windows.quitting);
        app.playback.open(Target::Local("next.mp4".into()), false);
        assert!(app.close_requested(browser));
        assert!(app.windows.quitting);
        assert!(!app.playback.has_tab());
        Ok(())
    }

    #[test]
    fn revisiting_a_feed_reuses_its_grid_without_growing_history() {
        let mut history = VecDeque::new();
        for feed in [
            Feed::Recommend,
            Feed::Popular,
            Feed::Recommend,
            Feed::Recommend,
        ] {
            visit(&mut history, feed);
        }
        assert_eq!(history.len(), 2);
        assert_eq!(history.front().map(Grid::feed), Some(&Feed::Popular));
        assert_eq!(history.back().map(Grid::feed), Some(&Feed::Recommend));
        for id in 1..=12 {
            visit(&mut history, Feed::Space(id));
        }
        assert_eq!(history.len(), 8);
        assert_eq!(history.front().map(Grid::feed), Some(&Feed::Space(5)));
    }
}

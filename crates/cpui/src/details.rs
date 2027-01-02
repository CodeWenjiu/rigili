use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpui::{CursorIcon, IconName, Ui};
use rigili_bilibili::{
    ApiError, ArchiveRelation, Client, FavFolder, Owner, RecommendVideo, VideoDetail, VideoInfo,
    WatchReport,
};
use rigili_player::{PlaybackPhase, PlayerStatus};

use crate::info::{Browser, Group, Rows, Selection};
use crate::player::{SIDEBAR_FOCUS_WIDTH, sidebar_card, sidebar_expand};
use crate::queue::{Queue, sync_scroll};
use crate::request::{ApiAction, Load, ensure_account};
use crate::source::{Source, video_target};
use crate::subscriptions::{Button, Subscriptions};
use crate::tooltip::{self, Hint};
use crate::{Covers, Target};

const RELATED_PAGE_SIZE: u32 = 10;

pub(crate) struct View<'a> {
    pub(crate) source: &'a Source,
    pub(crate) covers: &'a mut Covers,
    pub(crate) queue: &'a mut Queue,
    pub(crate) subscriptions: &'a mut Subscriptions,
    pub(crate) interactive: bool,
}

#[derive(Default)]
pub(crate) struct Details {
    aid: u64,
    bvid: String,
    account: Option<u64>,
    top: Option<(usize, f32)>,
    refresh: ApiAction<VideoDetail>,
    refresh_failed: bool,
    more: ApiAction<Vec<RecommendVideo>>,
    more_failed: bool,
    tags: Load<Vec<String>>,
    relation: Load<ArchiveRelation>,
    following: Load<bool>,
    folders: Load<Vec<FavFolder>>,
    picker: Option<Picker>,
    pending_like: bool,
    keyboard: LikePress,
    pointer: LikePress,
    triple: ApiAction<ArchiveRelation>,
    pub(crate) expanded_description: bool,
    action: ApiAction<Action>,
    message: Option<&'static str>,
    history: History,
}

#[derive(Clone, Copy, PartialEq)]
enum Picker {
    Coins,
    Folders,
}

enum Action {
    Like(bool),
    Coin(u32),
    Favorite(u64, bool),
    Follow(u64, bool),
}

const TAP_LIMIT: Duration = Duration::from_millis(300);
const TRIPLE_HOLD: Duration = Duration::from_secs(2);

#[derive(Default)]
struct LikePress {
    since: Option<Instant>,
    fired: bool,
}

#[derive(Debug, PartialEq)]
enum LikeIntent {
    Toggle,
    Triple,
}

impl LikePress {
    fn update(&mut self, now: Instant, start: bool, held: bool, valid: bool) -> Option<LikeIntent> {
        if !valid {
            *self = Self::default();
            return None;
        }
        if start && self.since.is_none() {
            self.since = Some(now);
        }
        let elapsed = now.saturating_duration_since(self.since?);
        let result = if self.fired {
            None
        } else if elapsed >= TRIPLE_HOLD {
            self.fired = true;
            Some(LikeIntent::Triple)
        } else if !held && elapsed < TAP_LIMIT {
            Some(LikeIntent::Toggle)
        } else {
            None
        };
        if !held {
            *self = Self::default();
        }
        result
    }
}

async fn triple(
    client: &Client,
    account: u64,
    aid: u64,
    bvid: &str,
) -> Result<ArchiveRelation, ApiError> {
    let current = || client.account_uid().ok() == Some(account);
    ensure_account(client, account)?;
    let mut state = client.archive_relation(aid).await?;
    if !state.like && current() {
        client.set_like(aid, true).await?;
        state.like = true;
    }
    if !state.favorite
        && current()
        && let Ok(folders) = client.fav_folders_with_state(account, aid).await
        && let Some(folder) = folders
            .into_items()
            .into_iter()
            .find(|f| f.is_default() && f.is_valid())
        && current()
    {
        state.favorite =
            folder.is_favorited() || client.set_favorite(aid, folder.id, true).await.is_ok();
    }
    let coins = 2u32.saturating_sub(state.coin);
    if coins > 0 && current() && client.add_coin(aid, bvid, coins, false).await.is_ok() {
        state.coin += coins;
    }
    Ok(state)
}

impl Details {
    fn sync_identity(&mut self, client: &Client, source: &Source) {
        let account = client.account_uid().ok().filter(|id| *id != 0);
        if self.bvid != source.bvid || self.aid != source.aid || self.account != account {
            *self = Self {
                aid: source.aid,
                bvid: source.bvid.clone(),
                account,
                ..Self::default()
            };
        }
    }

    pub(crate) fn change_part(&mut self) {
        self.history = History::default();
        self.cancel_press();
        self.picker = None;
        self.message = None;
    }

    pub(crate) fn tick(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        source: &mut Source,
        queue: &mut Queue,
        status: Option<&PlayerStatus>,
    ) {
        self.sync_identity(client, source);
        if source.bvid.trim().is_empty() {
            return;
        }
        if let Some(result) = self.more.poll() {
            self.more_failed = result.is_err();
            if let Ok(items) = result {
                source.append_related(items, RELATED_PAGE_SIZE);
            }
        }
        if let Some(result) = self.refresh.poll() {
            self.refresh_failed = match (result, queue.info()) {
                (Ok(detail), Some((browser, _))) => !browser.refresh(source, detail),
                _ => true,
            };
        }
        if source.detail.is_none() && !self.refresh.is_pending() && !self.refresh_failed {
            let bvid = self.bvid.clone();
            self.refresh.request(ui, client, |client| async move {
                Ok(VideoDetail {
                    view: client.view(&bvid).await?,
                    ..Default::default()
                })
            });
        }
        let (Some(account), Some(target)) = (self.account, queue.current()) else {
            return;
        };
        if let Some(status) = status {
            self.history
                .tick(ui, client, source, target, status, account);
        }
        if let Some(result) = self.action.poll() {
            self.message = match result {
                Ok(action) => {
                    self.apply(action);
                    None
                }
                Err(_) => Some("操作失败，请检查登录状态后重试"),
            };
        }
        if let Some(result) = self.triple.poll() {
            self.finish_triple(result);
        }
        self.relation.poll();
        if self.pending_like && !self.relation.is_pending() {
            self.pending_like = false;
            if matches!(self.relation, Load::Ready(_)) {
                self.like(ui, client, source.aid);
            } else {
                self.message = Some("无法获取点赞状态，请重试");
            }
        }
    }

    pub(crate) fn refreshing(&self) -> bool {
        self.refresh.is_pending()
    }

    pub(crate) fn refresh(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        subscriptions: &mut Subscriptions,
    ) {
        if self.refresh.is_pending() || self.bvid.is_empty() {
            return;
        }
        self.refresh_failed = false;
        self.more.cancel();
        self.more_failed = false;
        self.tags.invalidate();
        if !self.busy() && Rows::new(source).subscription_id().is_some() {
            self.relation.invalidate();
            subscriptions.refresh();
        }
        let bvid = self.bvid.clone();
        self.refresh.request(ui, client, |client| async move {
            client.video_detail(&bvid).await
        });
    }

    fn load_relation(&mut self, ui: &Ui<'_>, client: &Arc<Client>) {
        let aid = self.aid;
        self.relation.load(ui, client, |client| async move {
            client.archive_relation(aid).await
        });
    }

    pub(crate) fn cancel_press(&mut self) {
        self.keyboard = LikePress::default();
        self.pointer = LikePress::default();
    }

    pub(crate) fn like_key(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        pressed: bool,
        held: bool,
    ) {
        let intent = self
            .keyboard
            .update(Instant::now(), pressed, held, ui.window_focused());
        self.handle_press(ui, client, intent);
    }

    fn handle_press(&mut self, ui: &Ui<'_>, client: &Arc<Client>, intent: Option<LikeIntent>) {
        let Some(account) = self.account else { return };
        if self.busy() || self.aid == 0 {
            return;
        }
        match intent {
            Some(LikeIntent::Toggle) => self.like(ui, client, self.aid),
            Some(LikeIntent::Triple) => {
                let aid = self.aid;
                let bvid = self.bvid.clone();
                self.message = None;
                self.picker = None;
                self.triple.request(ui, client, |client| async move {
                    triple(&client, account, aid, &bvid).await
                });
            }
            None => {}
        }
    }

    fn finish_triple(&mut self, result: Result<ArchiveRelation, ApiError>) {
        let Ok(state) = result else {
            self.message = Some("三连失败，请检查登录状态后重试");
            self.relation.invalidate();
            return;
        };
        self.message = Some(if state.like && state.favorite && state.coin >= 2 {
            "已完成三连"
        } else {
            "三连未全部完成，请检查投币和收藏状态"
        });
        self.relation = Load::Ready(state);
        self.folders.invalidate();
    }

    fn like(&mut self, ui: &Ui<'_>, client: &Arc<Client>, aid: u64) {
        if aid == 0 || aid != self.aid || self.account.is_none() || self.busy() {
            return;
        }
        if let Some(relation) = self.relation.value() {
            self.submit(ui, client, Action::Like(!relation.like));
        } else {
            if !self.relation.is_pending() {
                self.relation.invalidate();
                self.load_relation(ui, client);
            }
            self.pending_like = true;
        }
    }

    fn busy(&self) -> bool {
        self.pending_like || self.action.is_pending() || self.triple.is_pending()
    }

    fn submit(&mut self, ui: &Ui<'_>, client: &Arc<Client>, action: Action) {
        let Some(account) = self.account else { return };
        if self.busy() || self.aid == 0 {
            return;
        }
        let aid = self.aid;
        let bvid = self.bvid.clone();
        self.message = None;
        self.action.request(ui, client, |client| async move {
            ensure_account(&client, account)?;
            match action {
                Action::Like(on) => client.set_like(aid, on).await,
                Action::Coin(count) => client.add_coin(aid, &bvid, count, false).await,
                Action::Favorite(id, on) => client.set_favorite(aid, id, on).await,
                Action::Follow(mid, on) => client.modify_relation(mid, on).await,
            }?;
            Ok(action)
        });
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Like(on) => {
                if let Load::Ready(relation) = &mut self.relation {
                    relation.like = on;
                }
            }
            Action::Coin(count) => {
                if let Load::Ready(relation) = &mut self.relation {
                    relation.coin = relation.coin.saturating_add(count).min(2);
                }
                self.picker = None;
            }
            Action::Favorite(id, on) => {
                if let Load::Ready(folders) = &mut self.folders {
                    for folder in folders.iter_mut().filter(|folder| folder.id == id) {
                        folder.fav_state = u64::from(on);
                    }
                    if let Load::Ready(relation) = &mut self.relation {
                        relation.favorite = folders.iter().any(FavFolder::is_favorited);
                    }
                }
            }
            Action::Follow(_, on) => self.following = Load::Ready(on),
        }
    }

    fn picking(&self) -> bool {
        self.picker.is_some()
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        view: View<'_>,
    ) -> Option<crate::Action> {
        let View {
            source,
            covers,
            queue,
            subscriptions,
            interactive,
        } = view;
        let tab = queue.id()?;
        let (browser, playlist) = queue.info()?;
        let rows = Rows::new(source);
        if self.account.is_some() && self.aid != 0 && !source.bvid.trim().is_empty() {
            self.load_relation(ui, client);
        }
        let subscription = rows.subscription_id().map(|id| {
            let known = match &mut self.relation {
                Load::Pending(_) => return subscriptions.cached(id).unwrap_or(Button::Loading),
                Load::Ready(relation) => relation.season_fav.take(),
                _ => None,
            };
            subscriptions.button(ui, client, id, known)
        });
        let cancel_picker = interactive && self.picking() && crate::back::page(ui);
        if cancel_picker && !self.busy() {
            self.picker = None;
            ui.request_repaint();
        }
        let mut action = browser.input(ui, &rows, subscription, interactive && !cancel_picker);
        let selection = browser.selected();
        let reveal = browser.take_reveal();
        let outline = browser.color(ui, interactive);
        ui.key(
            (
                "video-details",
                tab,
                source.aid,
                source.bvid.as_str(),
                self.account,
            ),
            |ui| {
                let list = ui
                    .list(rows.len() + 1)
                    .estimated_row_height(80)
                    .fill()
                    .row_key(|row| (row < rows.len()).then(|| rows.at(row)))
                    .show(|ui, row| {
                        ui.column().w_fill().px(16).gap(0).children(|ui| {
                            if row == rows.len() {
                                self.footer(ui);
                                return;
                            }
                            let item = rows.at(row);
                            let selected = (selection == Some(item)).then_some(outline);
                            let clicked = match item {
                                Selection::Intro => {
                                    let clicked = ui.column().w_fill().py(8).children(|ui| {
                                        sidebar_card(ui, selected).gap(12).children(|ui| {
                                            self.overview(ui, client, source, covers, subscriptions)
                                        })
                                    });
                                    ui.separator();
                                    clicked
                                }
                                Selection::Group(group, _) => {
                                    let focus = EpisodeFocus {
                                        selection,
                                        outline,
                                        reveal,
                                    };
                                    let clicked = ui.key(source.cid, |ui| {
                                        episode_list(
                                            ui,
                                            source,
                                            &rows,
                                            group,
                                            browser,
                                            focus,
                                            subscription,
                                        )
                                    });
                                    ui.separator();
                                    clicked
                                }
                                Selection::Part(..) => unreachable!("分 P 在合集内显示"),
                                Selection::Related(index) => {
                                    let video = &source.related()[index];
                                    let target = video_target(video.bvid.clone(), video.cid);
                                    let queued = playlist.upcoming_position(&target);
                                    ui.column()
                                        .w_fill()
                                        .when(row + 1 < rows.len(), |c| c.pb(4))
                                        .children(|ui| {
                                            related_video(
                                                ui, covers, video, &target, selected, queued,
                                            )
                                        })
                                }
                            };
                            if let Some(clicked) = clicked {
                                action = Some(clicked);
                            }
                        });
                    });
                sync_scroll(
                    ui,
                    &list,
                    &mut self.top,
                    reveal,
                    selection.map(|s| rows.index(s)),
                );
                if let Some(page) = source.next_related
                    && !self.more.is_pending()
                    && !self.more_failed
                    && !self.refresh.is_pending()
                    && let Some(scroll) = ui.scroll_metrics(&list)
                    && scroll.offset > 0.
                    && scroll.max_offset() - scroll.offset <= 160. * ui.theme().text_scale
                {
                    self.more.request(ui, client, |client| async move {
                        client
                            .recommend(page, RELATED_PAGE_SIZE)
                            .await
                            .map(|r| r.item)
                    });
                }
            },
        );
        action
    }

    fn footer(&mut self, ui: &mut Ui<'_>) {
        ui.column().w_fill().pb(24).items_center().children(|ui| {
            if self.more.is_pending() {
                ui.text("正在加载推荐…").text_size(12).muted();
            } else if self.more_failed {
                ui.text("推荐加载失败").text_size(12).muted();
                if ui.button("重试").small().outline().clicked() {
                    self.more_failed = false;
                    ui.request_repaint();
                }
            }
        });
    }

    fn overview(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        covers: &mut Covers,
        subscriptions: &mut Subscriptions,
    ) -> Option<crate::Action> {
        if source.bvid.trim().is_empty() {
            ui.text(&source.title).w_fill().text_size(16).selectable();
            ui.text("当前内容暂无视频详情").muted();
            return None;
        }
        let mut action = None;
        let detail = source.detail.as_deref();
        if let Some(mid) = source.author()
            && let Some(info) = detail
        {
            let meta = match (info.card.follower, info.card.like_num) {
                (0, 0) => format!("UID {mid}"),
                (fans, 0) => format!("{}粉丝", compact_count(fans)),
                (fans, likes) => {
                    format!("{}粉丝 · {}点赞", compact_count(fans), compact_count(likes))
                }
            };
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                if author_row(ui, covers, &info.view.owner, &meta) {
                    action = Some(crate::Action::Open(Target::Space(mid)));
                }
                if self.account != Some(mid) && ui.available_width() >= 220. {
                    let theme = cpui::Theme {
                        font_size_sm: 14.,
                        spacing: 5.5,
                        accent_foreground: cpui::Color::hex(0xffffff),
                        ..ui.theme()
                    };
                    ui.with_theme(theme, |ui| self.follow_button(ui, client, mid));
                }
            });
        }
        if self.refresh_failed {
            if ui.button("详情加载失败，重试").small().outline().clicked() {
                self.refresh(ui, client, source, subscriptions);
            }
        } else if detail.is_none() {
            ui.text("正在加载详情…").text_sm().muted();
        }
        let view = detail.map(|info| &info.view);
        intro(ui, source, view, &mut self.expanded_description);
        if self.expanded_description
            && let Some(tag) = self.tags(ui, client, &source.bvid)
        {
            action = Some(crate::Action::Browse(crate::Feed::Search(
                tag,
                crate::feed::SearchTab::All,
                rigili_bilibili::api::search::SearchOrder::Default,
            )));
        }
        self.actions(ui, client, view);
        action
    }

    fn tags(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, bvid: &str) -> Option<String> {
        self.tags.load(ui, client, |client| {
            let bvid = bvid.to_owned();
            async move {
                let mut seen = std::collections::HashSet::new();
                Ok(client
                    .video_tags(&bvid)
                    .await?
                    .into_iter()
                    .map(|tag| tag.tag_name.trim().to_owned())
                    .filter(|tag| !tag.is_empty() && seen.insert(tag.clone()))
                    .collect())
            }
        });
        let mut search = None;
        match &self.tags {
            Load::Ready(tags) if !tags.is_empty() => {
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.text("相关词条").text_size(12).muted();
                    ui.flow().w_fill().gap(8).overflow_hidden().children(|ui| {
                        let width = ui.available_width();
                        for tag in tags {
                            if tag_button(ui, tag, width) {
                                search = Some(tag.clone());
                            }
                        }
                    });
                });
            }
            Load::Pending(_) => {
                ui.text("正在加载相关词条…").text_size(12).muted();
            }
            Load::Failed(_)
                if ui
                    .button("相关词条加载失败，点击重试")
                    .small()
                    .ghost()
                    .clicked() =>
            {
                self.tags.invalidate();
                ui.request_repaint();
            }
            _ => {}
        }
        search
    }

    fn follow_button(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, mid: u64) {
        if self.account.is_some() {
            self.following.load(ui, client, |client| async move {
                Ok(client.relation_status(mid).await?.is_followed())
            });
        }
        if matches!(self.following, Load::Failed(_)) {
            if ui.button("重试关注状态").small().ghost().clicked() {
                self.following.invalidate();
                ui.request_repaint();
            }
            return;
        }
        let on = self.following.value() == Some(&true);
        let button = if on {
            ui.button("已关注")
                .icon(IconName::Check)
                .small()
                .ghost()
                .aria_label("取消关注")
        } else {
            ui.button("关注").icon(IconName::Plus).small().primary()
        };
        let button = button
            .disabled(self.busy() || self.following.is_pending())
            .response();
        if on {
            button.hint(ui, "取消关注");
        }
        if button.clicked() {
            if self.account.is_some() {
                self.submit(ui, client, Action::Follow(mid, !on));
            } else {
                ui.toast("请先登录");
            }
        }
    }

    fn actions(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, view: Option<&VideoInfo>) {
        let busy = self.busy();
        let relation = self.relation.value();
        let disabled = busy || relation.is_none();
        let liked = relation.is_some_and(|r| r.like);
        let coins = relation.map_or(0, |r| r.coin.min(2));
        let favorite = relation.is_some_and(|r| r.favorite);
        let stats = view.map(|view| &view.stat);
        ui.row().w_fill().gap(0).children(|ui| {
            let like = if liked { "取消点赞" } else { "点赞" };
            let (clicked, held) = video_action(
                ui,
                ActionIcon::Named(IconName::ThumbsUp),
                like,
                stats.map(|s| s.like),
                liked,
                disabled,
                "短按点赞或取消，长按 2 秒三连（最多投 2 枚硬币）  U",
            );
            let intent = self.pointer.update(
                Instant::now(),
                (held && ui.input().pressed) || clicked,
                held,
                ui.window_focused() && (held || clicked),
            );
            self.handle_press(ui, client, intent);
            if video_action(
                ui,
                ActionIcon::Coins,
                "投币",
                stats.map(|s| s.coin),
                coins > 0,
                disabled || coins == 2,
                ["投币", "已投 1 枚，还可投 1 枚", "已投 2 枚"][coins as usize],
            )
            .0
            {
                self.toggle(Picker::Coins);
            }
            if video_action(
                ui,
                ActionIcon::Named(IconName::Star),
                "收藏",
                stats.map(|s| s.favorite),
                favorite,
                disabled,
                if favorite {
                    "已收藏，管理收藏夹"
                } else {
                    "收藏到收藏夹"
                },
            )
            .0
            {
                self.toggle(Picker::Folders);
            }
            video_action(
                ui,
                ActionIcon::Named(IconName::Download),
                "缓存",
                None,
                false,
                true,
                "暂不支持离线缓存",
            );
            if video_action(
                ui,
                ActionIcon::Named(IconName::Share),
                "复制链接",
                stats.map(|s| s.share),
                false,
                false,
                "复制视频链接以分享",
            )
            .0
            {
                copy_link(ui, &self.bvid);
            }
        });
        match self.picker {
            Some(Picker::Coins) => {
                ui.key("confirm-coins", |ui| {
                    ui.text("投币后无法撤回").text_sm().muted();
                    ui.row().w_fill().flex_wrap().gap(6).children(|ui| {
                        for count in 1..=2 - coins {
                            let label = format!("确认投 {count} 枚");
                            if ui.button(label).small().outline().disabled(busy).clicked() {
                                self.submit(ui, client, Action::Coin(count));
                            }
                        }
                        if ui.button("取消").small().ghost().disabled(busy).clicked() {
                            self.picker = None;
                        }
                    });
                });
            }
            Some(Picker::Folders) => self.folder_picker(ui, client),
            None => {}
        }
        if matches!(self.relation, Load::Failed(_))
            && action_button(ui, "互动状态加载失败，重试", busy)
        {
            self.relation.invalidate();
            self.load_relation(ui, client);
        }

        if self.busy() {
            ui.text("处理中…").text_sm().muted();
        } else if let Some(start) = self.keyboard.since.or(self.pointer.since) {
            let elapsed = start.elapsed();
            if let Some(wait) = TAP_LIMIT.checked_sub(elapsed) {
                ui.request_repaint_after(wait);
            } else if elapsed < TRIPLE_HOLD {
                ui.progress(
                    (elapsed - TAP_LIMIT).as_secs_f64() / (TRIPLE_HOLD - TAP_LIMIT).as_secs_f64(),
                );
                ui.text("继续按住三连，最多投 2 枚硬币 · 松开取消")
                    .w_fill()
                    .text_sm();
                ui.request_repaint_after(Duration::from_millis(32));
            }
        } else if let Some(message) = self.message {
            ui.text(message).w_fill().text_sm();
        }
    }

    fn toggle(&mut self, picker: Picker) {
        self.picker = (self.picker != Some(picker)).then_some(picker);
    }

    fn folder_picker(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>) {
        let Some(mid) = self.account else { return };
        let aid = self.aid;
        self.folders.load(ui, client, |client| async move {
            let folders = client.fav_folders_with_state(mid, aid).await?;
            Ok(folders
                .into_items()
                .into_iter()
                .filter(|f| f.id != 0 && f.is_valid())
                .collect())
        });
        let mut change = None;
        match &self.folders {
            Load::Ready(folders) if folders.is_empty() => {
                ui.text("暂无可用收藏夹").text_sm().muted();
            }
            Load::Ready(folders) => {
                let height = ui.theme().row_height * folders.len().min(6) as f32;
                ui.list(folders.len())
                    .h(height)
                    .scrollbar(cpui::Scrollbar::Auto)
                    .scrollbar_gutter()
                    .row_key(|i| folders[i].id)
                    .show(|ui, i| {
                        let folder = &folders[i];
                        ui.row().fill().items_center().gap(6).children(|ui| {
                            ui.text(&folder.title).w_fill().text_sm().truncate();
                            let on = folder.is_favorited();
                            let label = if on { "移除" } else { "加入" };
                            if ui
                                .button(label)
                                .small()
                                .outline()
                                .disabled(self.busy())
                                .clicked()
                            {
                                change = Some(Action::Favorite(folder.id, !on));
                            }
                        });
                    });
            }
            Load::Failed(_) => {
                if action_button(ui, "收藏夹加载失败，重试", false) {
                    self.folders.invalidate();
                    ui.request_repaint();
                }
            }
            _ => {
                ui.text("正在加载收藏夹…").text_sm().muted();
            }
        }
        if let Some(action) = change {
            self.submit(ui, client, action);
        }
    }
}

enum ActionIcon {
    Named(IconName),
    Coins,
}

fn coin_icon(ui: &mut Ui<'_>, color: cpui::Color) {
    ui.canvas(22, 22).pointer_events_none().paint(|p| {
        let mut rim = cpui::Path::new();
        rim.move_to(6.5, 8.8)
            .cubic_to(2.2, 9.7, 0.6, 15., 3.6, 18.2)
            .cubic_to(6.6, 21.4, 12.3, 20., 13.3, 15.6)
            .move_to(6.4, 12.6)
            .line_to(8.7, 15.);
        p.stroke_path(
            &rim,
            cpui::StrokeStyle::new(1.9).cap(cpui::LineCap::Round),
            color,
        );
        p.circle((14.6, 7.4), 5.5, 1.9, color);
        p.line((14.6, 5.5), (14.6, 9.3), 1.9, color);
    });
}

fn video_action(
    ui: &mut Ui<'_>,
    icon: ActionIcon,
    label: &str,
    count: Option<u64>,
    active: bool,
    disabled: bool,
    hint: &str,
) -> (bool, bool) {
    let t = ui.theme();
    let color = if active { t.accent } else { t.muted_foreground };
    let (button, area) = ui
        .column()
        .w_fill()
        .min_w(0)
        .items_center()
        .gap(4)
        .py(8)
        .rounded(6)
        .when(!disabled, |c| c.hover(|s| s.bg(t.surface)))
        .children_with_response(|ui| {
            let button = ui.with_theme(
                cpui::Theme {
                    foreground: color,
                    font_size: 20.,
                    control_height: 22.,
                    ..t
                },
                |ui| match icon {
                    ActionIcon::Named(name) => {
                        tooltip::button(ui, label, name, |b| b.disabled(disabled).response())
                    }
                    ActionIcon::Coins => ui.stack().size(22, 22).children(|ui| {
                        let button = ui
                            .button("")
                            .w_fill()
                            .ghost()
                            .aria_label(label)
                            .disabled(disabled)
                            .response();
                        coin_icon(ui, if disabled { color.alpha(0.45) } else { color });
                        button
                    }),
                },
            );
            button.hint(ui, hint);
            let text = count.map(compact_count);
            ui.text(text.as_deref().unwrap_or(label))
                .text_size(12)
                .line_height(19)
                .text_color(if disabled { color.alpha(0.45) } else { color })
                .truncate();
            button
        });
    if !disabled && area.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    (
        !disabled && (button.clicked() || area.clicked()),
        !disabled && (button.pressed() || area.pressed()) && (button.hovered() || area.hovered()),
    )
}

fn copy_link(ui: &mut Ui<'_>, bvid: &str) {
    crate::clipboard::Text::VideoLink
        .copy(ui, format_args!("https://www.bilibili.com/video/{bvid}"));
}

struct EpisodeFocus {
    selection: Option<Selection>,
    outline: cpui::Color,
    reveal: bool,
}

enum SeasonRow<'a> {
    Heading(&'a str),
    Episode(usize, &'a rigili_bilibili::UgcSeasonEpisode),
    Part(usize, usize, &'a rigili_bilibili::VideoPage),
}

fn episode_position(
    entries: &[SeasonRow<'_>],
    current: Option<usize>,
    selected: Option<Selection>,
    cid: u64,
) -> Option<usize> {
    if entries.is_empty() {
        return match selected {
            Some(Selection::Group(Group::Parts, index)) => index,
            _ => current,
        };
    }
    let mut parent = None;
    for (row, entry) in entries.iter().enumerate() {
        match *entry {
            SeasonRow::Heading(_) => {}
            SeasonRow::Episode(i, _) => {
                if selected == Some(Selection::Group(Group::Season, Some(i))) {
                    return Some(row);
                }
                if current == Some(i) {
                    parent = Some(row);
                }
            }
            SeasonRow::Part(i, part, page) => {
                if selected == Some(Selection::Part(i, part))
                    || (selected.is_none() && current == Some(i) && page.cid == cid)
                {
                    return Some(row);
                }
            }
        }
    }
    parent
}

fn season_rows<'a>(rows: &Rows<'a>, expanded: Option<usize>) -> (Vec<SeasonRow<'a>>, usize) {
    let mut entries = Vec::new();
    let mut count = 0;
    let sections = rows
        .season
        .into_iter()
        .flat_map(|s| &s.sections)
        .filter(|s| s.episodes.iter().any(|ep| !ep.bvid.is_empty()));
    let headings = sections.clone().nth(1).is_some();
    for section in sections {
        if headings && !section.title.is_empty() {
            entries.push(SeasonRow::Heading(&section.title));
        }
        for ep in section.episodes.iter().filter(|ep| !ep.bvid.is_empty()) {
            entries.push(SeasonRow::Episode(count, ep));
            if expanded == Some(count) && rows.pages(ep).nth(1).is_some() {
                entries.extend(
                    rows.pages(ep)
                        .enumerate()
                        .map(|(part, page)| SeasonRow::Part(count, part, page)),
                );
            }
            count += 1;
        }
    }
    (entries, count)
}

fn episode_list(
    ui: &mut Ui<'_>,
    source: &Source,
    rows: &Rows<'_>,
    group: Group,
    browser: &mut Browser,
    focus: EpisodeFocus,
    subscription: Option<Button>,
) -> Option<crate::Action> {
    let t = ui.theme();
    let current = rows.current(group);
    let expanded = browser.expanded(current);
    let (heading, entries, count, unit) = match group {
        Group::Parts => ("选集".to_owned(), Vec::new(), source.parts.len(), "P"),
        Group::Season => {
            let season = rows.season?;
            let heading = if season.title.is_empty() {
                "合集".to_owned()
            } else {
                format!("合集 · {}", season.title)
            };
            let (entries, count) = season_rows(rows, expanded);
            (heading, entries, count, "集")
        }
    };
    let length = if group == Group::Parts {
        count
    } else {
        entries.len()
    };
    let selected = focus.selection == Some(Selection::Group(group, None));
    let entered = focus
        .selection
        .filter(|s| matches!(s, Selection::Group(_, Some(_)) | Selection::Part(..)));
    let mut action = None;
    ui.column().w_fill().py(8).children(|ui| {
        sidebar_card(ui, selected.then_some(focus.outline))
            .gap(8)
            .when(entered.is_some(), |c| c.border(1, t.accent.alpha(0.35)))
            .children(|ui| {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.text(&heading)
                        .w_fill()
                        .truncate()
                        .text_size(14)
                        .font_medium();
                    let label = current.map_or_else(
                        || format!("共 {count} {unit}"),
                        |i| format!("{}/{count}", i + 1),
                    );
                    ui.text(label).text_size(12).muted();
                    if let Some(button) = subscription {
                        action = button.ui(ui);
                    }
                });
                let row_height = 34. * t.text_scale;
                let list = ui
                    .list(length)
                    .w(cpui::Sizing::FILL)
                    .h((row_height * length as f32).min(240.))
                    .row_height(row_height)
                    .scrollbar_gutter()
                    .show(|ui, row| {
                        let entry = match entries.get(row) {
                            Some(SeasonRow::Heading(title)) => {
                                ui.row().fill().items_center().px(8).children(|ui| {
                                    ui.text(title).w_fill().text_size(12).muted().truncate();
                                });
                                return;
                            }
                            Some(SeasonRow::Episode(i, ep)) => {
                                let count = rows.pages(ep).count();
                                EpisodeRow {
                                    item: Selection::Group(group, Some(*i)),
                                    label: ep.display_title().into(),
                                    duration: ep.duration(),
                                    playing: current == Some(*i),
                                    branch: (count > 1).then_some((
                                        *i,
                                        expanded == Some(*i),
                                        count,
                                    )),
                                }
                            }
                            Some(SeasonRow::Part(i, part, page)) => EpisodeRow {
                                item: Selection::Part(*i, *part),
                                label: crate::source::part_label(page),
                                duration: page.duration,
                                playing: current == Some(*i) && source.cid == page.cid,
                                branch: None,
                            },
                            None => EpisodeRow::standalone(source, row, current),
                        };
                        if let Some(clicked) = entry.show(ui, rows, browser, &focus, row_height) {
                            action = Some(clicked);
                        }
                    });
                if (focus.reveal || ui.scroll_metrics(&list).is_none())
                    && let Some(index) = episode_position(
                        &entries,
                        current,
                        entered.filter(|_| focus.reveal),
                        source.cid,
                    )
                {
                    ui.scroll_to_row(&list, index);
                }
            });
    });
    action
}

struct EpisodeRow<'a> {
    item: Selection,
    label: std::borrow::Cow<'a, str>,
    duration: u64,
    playing: bool,
    branch: Option<(usize, bool, usize)>,
}

impl<'a> EpisodeRow<'a> {
    fn standalone(source: &'a Source, row: usize, current: Option<usize>) -> Self {
        let (label, target) = &source.parts[row];
        let duration = source
            .detail
            .as_ref()
            .and_then(|d| d.view.pages.get(row))
            .filter(|page| matches!(target, Target::Video { cid, .. } if *cid == page.cid))
            .map_or(0, |page| page.duration);
        Self {
            item: Selection::Group(Group::Parts, Some(row)),
            label: label.as_str().into(),
            duration,
            playing: current == Some(row),
            branch: None,
        }
    }

    fn show(
        &self,
        ui: &mut Ui<'_>,
        rows: &Rows<'_>,
        browser: &mut Browser,
        focus: &EpisodeFocus,
        height: f32,
    ) -> Option<crate::Action> {
        let t = ui.theme();
        let nested = matches!(self.item, Selection::Part(..));
        let (toggle, response) = ui
            .row()
            .w_fill()
            .h(height - 4.)
            .items_center()
            .gap(6)
            .pl(if nested { 32 } else { 8 })
            .pr(8)
            .rounded(6)
            .when(self.playing && self.branch.is_none(), |s| {
                s.bg(t.accent.alpha(0.1))
            })
            .when(focus.selection == Some(self.item), |s| {
                s.border(SIDEBAR_FOCUS_WIDTH, focus.outline)
            })
            .hover(|s| s.bg(t.surface))
            .children_with_response(|ui| {
                let toggle = self.branch.is_some_and(|(_, open, _)| {
                    let (label, icon) = if open {
                        ("收起分 P", IconName::ChevronDown)
                    } else {
                        ("展开分 P", IconName::ChevronRight)
                    };
                    tooltip::small_button(ui, label, icon, |b| b.response()).clicked()
                });
                ui.text(self.label.as_ref())
                    .text_size(if nested { 13 } else { 14 })
                    .text_color(if self.playing { t.accent } else { t.foreground })
                    .w_fill()
                    .truncate();
                if let Some((i, _, count)) = self.branch {
                    let progress = rows
                        .current_part(i)
                        .map_or_else(|| format!("{count}P"), |p| format!("P{}/{count}", p + 1));
                    ui.text(progress).text_size(12).muted();
                }
                if self.duration > 0 {
                    ui.text(crate::feed::format_duration(self.duration))
                        .text_size(12)
                        .muted();
                }
                toggle
            });
        if response.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
            response.hint(ui, self.label.as_ref());
        }
        if response.middle_clicked() || (response.clicked() && ui.input().shift) {
            return Some(crate::Action::NewTab(rows.item(self.item)?.1));
        }
        if let Some((i, open, _)) = self.branch
            && (toggle || (response.clicked() && self.playing))
        {
            browser.toggle_parts(i, !open);
            ui.request_repaint();
            return None;
        }
        if response.clicked() && !self.playing {
            return Some(crate::Action::Open(rows.item(self.item)?.1));
        }
        crate::back::context_menu(ui, &response, |ui| {
            if ui.menu_item("加入播放列表").clicked() {
                let (label, target) = rows.item(self.item)?;
                return Some(crate::Action::Queue(label, target));
            }
            None
        })
        .flatten()
    }
}

fn related_video(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    video: &rigili_bilibili::RecommendVideo,
    target: &Target,
    outline: Option<cpui::Color>,
    queued: Option<usize>,
) -> Option<crate::Action> {
    let t = ui.theme();
    let ((title, author), row) = ui
        .row()
        .w_fill()
        .items_start()
        .gap(8)
        .p(4)
        .rounded(6)
        .when_some(outline, |row, color| row.border(SIDEBAR_FOCUS_WIDTH, color))
        .hover(|s| s.bg(t.surface))
        .children_with_response(|ui| {
            ui.stack()
                .size(120, 68)
                .rounded(6)
                .overflow_hidden()
                .bg_muted()
                .children(|ui| {
                    if let Some(cover) = covers.get(ui, &video.pic, 240) {
                        ui.image(&cover).size(120, 68).alt(&video.title);
                    }
                    ui.row()
                        .absolute()
                        .right(4)
                        .bottom(4)
                        .px(4)
                        .rounded(2)
                        .bg(cpui::Color::hex(0).alpha(0.65))
                        .children(|ui| {
                            ui.text(crate::feed::format_duration(video.duration))
                                .text_size(10)
                                .line_height(16)
                                .text_color(cpui::Color::hex(0xffffff));
                        });
                });
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                let hovered = ui.local("related-hover", || (false, false));
                let title = ui
                    .text(&video.title)
                    .w_fill()
                    .text_size(14)
                    .line_height(23)
                    .when(hovered.0, |s| s.text_color(t.accent))
                    .line_clamp(2)
                    .response();
                let (name, author) = ui
                    .row()
                    .w_fill()
                    .items_center()
                    .gap(4)
                    .children_with_response(|ui| {
                        ui.row()
                            .px(4)
                            .rounded(2)
                            .border(1, t.muted_foreground.alpha(0.4))
                            .children(|ui| {
                                ui.text("UP").text_size(9).line_height(16).muted();
                            });
                        let name = ui
                            .text(&video.owner.name)
                            .w_fill()
                            .text_size(12)
                            .line_height(19)
                            .text_color(if hovered.1 {
                                t.accent
                            } else {
                                t.muted_foreground
                            })
                            .truncate()
                            .response();
                        if let Some(position) = queued {
                            ui.row()
                                .items_center()
                                .gap(2)
                                .px(3)
                                .rounded(3)
                                .bg(t.muted_foreground.alpha(0.12))
                                .children(|ui| {
                                    ui.icon(IconName::List)
                                        .size(10)
                                        .text_color(t.muted_foreground);
                                    ui.text(position).text_size(10).muted();
                                });
                        }
                        name
                    });
                if author.hovered()
                    && ui
                        .font_system()
                        .measure(cpui::Font::ui(t.text_size(12)), &video.owner.name)
                        > name.rect().w
                {
                    author.hint(ui, &video.owner.name);
                }
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    stat(ui, IconName::Play, &compact_count(video.stat.view));
                    stat(
                        ui,
                        IconName::MessageCircle,
                        &compact_count(video.stat.danmaku),
                    );
                });
                let over_title = ui
                    .pointer()
                    .is_some_and(|(x, y)| title.rect().contains(x, y));
                let next = (over_title, author.hovered() && video.owner.mid != 0);
                if next != hovered {
                    ui.local_mut("related-hover", || (false, false), |value| *value = next);
                    ui.request_repaint();
                }
                (title, author)
            })
        });
    title.hint_for(ui, &row, &video.title);
    if row.hovered() || (author.hovered() && video.owner.mid != 0) {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if author.clicked() && video.owner.mid != 0 {
        return Some(crate::Action::Open(Target::Space(video.owner.mid)));
    }
    if row.middle_clicked() || (row.clicked() && ui.input().shift) {
        return Some(crate::Action::NewTab(target.clone()));
    }
    if row.clicked() {
        return Some(crate::Action::Open(target.clone()));
    }
    crate::back::context_menu(ui, &row, |ui| {
        if ui.menu_item("在新标签页打开").clicked() {
            Some(crate::Action::NewTab(target.clone()))
        } else if ui.menu_item("加入播放列表").clicked() {
            Some(crate::Action::Queue(video.title.clone(), target.clone()))
        } else {
            None
        }
    })
    .flatten()
}

fn stat(ui: &mut Ui<'_>, icon: IconName, value: &str) {
    let color = ui.theme().muted_foreground;
    ui.row().gap(4).items_center().children(|ui| {
        ui.icon(icon).size(14).text_color(color);
        ui.text(value)
            .text_size(12)
            .line_height(19)
            .text_color(color);
    });
}

fn tag_button(ui: &mut Ui<'_>, tag: &str, width: f32) -> bool {
    let theme = ui.theme();
    let font = cpui::Font::ui(theme.font_size_sm);
    let fonts = ui.font_system();
    let available = width - 2.5 * theme.spacing;
    if fonts.measure(font, tag).ceil() <= available {
        return ui.button(tag).small().clicked();
    }
    let end = fonts.index_at(
        font,
        tag,
        cpui::TextDirection::Ltr,
        available - fonts.measure(font, "…") - font.size / 2.,
    );
    ui.button(format_args!("{}…", &tag[..end]))
        .small()
        .aria_label(tag)
        .response()
        .hint(ui, tag)
        .clicked()
}

fn author_row(ui: &mut Ui<'_>, covers: &mut Covers, owner: &Owner, meta: &str) -> bool {
    let name = owner.name.trim();
    let name = if name.is_empty() { "UP 主" } else { name };
    const AVATAR_SIZE: f32 = 38.;
    let face = covers.profile(ui, owner.face.trim(), AVATAR_SIZE);
    let hover = ui.theme().muted;
    let (nickname, row) = ui
        .row()
        .w_fill()
        .items_center()
        .gap(12)
        .min_w(0)
        .rounded(6)
        .hover(|s| s.bg(hover))
        .children_with_response(|ui| {
            let border = ui.theme().border_strong;
            ui.column()
                .rounded_full()
                .p(1)
                .border(1, border)
                .children(|ui| {
                    let avatar = ui.avatar(name).size(AVATAR_SIZE);
                    if let Some(face) = &face {
                        avatar.image(face);
                    }
                });
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                let nickname = ui
                    .text(name)
                    .w_fill()
                    .text_size(14)
                    .line_height(22)
                    .truncate()
                    .selectable()
                    .response();
                ui.text(meta)
                    .w_fill()
                    .text_size(12)
                    .line_height(19)
                    .muted()
                    .truncate()
                    .selectable();
                nickname
            })
        });
    if row.hovered() || nickname.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
        let target = if nickname.hovered() { nickname } else { row };
        target.hint(
            ui,
            format_args!("打开 {name} 的个人空间 · UID {}", owner.mid),
        );
    }
    row.clicked() || nickname.clicked()
}

fn published_at(timestamp: i64) -> Option<String> {
    if timestamp <= 0 {
        return None;
    }
    let local = timestamp.saturating_add(8 * 3600);
    let date = cpui::Date::new(1970, 1, 1)?.add_days(local / 86_400);
    Some(format!(
        "{date} {:02}:{:02}",
        local / 3600 % 24,
        local / 60 % 60
    ))
}

fn intro(ui: &mut Ui<'_>, source: &Source, view: Option<&VideoInfo>, expanded: &mut bool) {
    let title = ui
        .text(&source.title)
        .w_fill()
        .text_size(16)
        .line_height(26)
        .font_medium()
        .selectable()
        .when(!*expanded, |title| title.line_clamp(2))
        .response();
    if !*expanded {
        title.hint(ui, &source.title);
    }
    ui.column().w_fill().gap(4).children(|ui| {
        ui.row()
            .w_fill()
            .flex_wrap()
            .items_center()
            .gap(8)
            .children(|ui| {
                if let Some(view) = view {
                    stat(ui, IconName::Play, &compact_count(view.stat.view));
                    stat(
                        ui,
                        IconName::MessageCircle,
                        &compact_count(view.stat.danmaku),
                    );
                    if let Some(date) = published_at(view.pubdate) {
                        stat(ui, IconName::Calendar, &date);
                    }
                }
                if sidebar_expand(ui, "简介", *expanded) {
                    *expanded = !*expanded;
                    ui.request_repaint();
                }
            });
        if *expanded {
            ui.row()
                .w_fill()
                .flex_wrap()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text(&source.bvid).text_size(12).muted().selectable();
                    if view.is_some_and(|view| view.rights.no_reprint != 0) {
                        let danger = ui.theme().danger;
                        ui.icon(IconName::Ban).size(12).text_color(danger);
                        ui.text("未经作者授权，禁止转载")
                            .text_size(12)
                            .muted()
                            .selectable();
                    }
                });
        }
    });
    if *expanded && let Some(desc) = view.map(|v| v.desc.trim()).filter(|s| !s.is_empty()) {
        ui.text(desc)
            .w_fill()
            .text_size(14)
            .line_height(22)
            .muted()
            .selectable();
    }
}

fn compact_count(count: u64) -> String {
    match count {
        100_000_000.. => format!("{:.1}亿", count as f64 / 100_000_000.),
        10_000.. => format!("{:.1}万", count as f64 / 10_000.),
        _ => count.to_string(),
    }
}

fn action_button(ui: &mut Ui<'_>, label: &str, disabled: bool) -> bool {
    ui.button(label)
        .small()
        .outline()
        .w_fill()
        .disabled(disabled)
        .clicked()
}

#[derive(Default)]
struct History {
    started_at: Option<u64>,
    progress: Progress,
    sending: ApiAction<u64>,
}

fn can_report(source: &Source, target: &Target) -> bool {
    if source.skip_history || source.cid == 0 || source.bvid.trim().is_empty() {
        return false;
    }
    match (target, source.episode) {
        (Target::Episode(id), Some(episode)) => {
            *id != 0 && *id == episode.ep_id && episode.season_id != 0
        }
        (Target::Video { bvid, cid, .. }, None) => {
            source.aid != 0 && *bvid == source.bvid && *cid == source.cid
        }
        _ => false,
    }
}

impl History {
    fn tick(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        target: &Target,
        status: &PlayerStatus,
        account: u64,
    ) {
        if !can_report(source, target) {
            return;
        }
        if let Some(Ok(played)) = self.sending.poll() {
            self.progress.last = played;
        }
        let report = self
            .progress
            .sample(status, Instant::now(), self.sending.is_pending());
        if self.progress.playing_at.is_some() {
            self.started_at.get_or_insert_with(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
            });
        }
        let (Some(mut report), Some(started_at)) = (report, self.started_at) else {
            return;
        };
        report.started_at = started_at;
        report.aid = source.aid;
        report.bvid = source.bvid.clone();
        report.cid = source.cid;
        report.episode = source.episode;
        self.sending.request(ui, client, |client| async move {
            ensure_account(&client, account)?;
            client.report_history(&report).await?;
            Ok(report.played)
        });
    }
}

#[derive(Default)]
struct Progress {
    playing_at: Option<Instant>,
    elapsed: Duration,
    attempted: u64,
    last: u64,
    max: u64,
}

impl Progress {
    fn sample(&mut self, status: &PlayerStatus, now: Instant, busy: bool) -> Option<WatchReport> {
        let previous = self.playing_at.take();
        if status.error.is_some()
            || !matches!(status.phase, PlaybackPhase::Playing | PlaybackPhase::Ended)
            || !status.duration.is_finite()
            || status.duration < 1.
            || !status.time_pos.is_finite()
            || status.time_pos < 0.
        {
            return None;
        }
        let stopped = status.paused || status.phase == PlaybackPhase::Ended;
        if !stopped {
            self.playing_at = Some(now);
        }
        if let Some(previous) = previous {
            self.elapsed += now.saturating_duration_since(previous);
        }
        if stopped && self.elapsed.is_zero() {
            return None;
        }
        let duration = status.duration.round() as u64;
        let played = (status.time_pos.round() as u64).min(duration);
        self.max = self.max.max(played);
        let interval = if self.attempted == 0 { 3 } else { 10 };
        if busy
            || status.time_pos < 1.
            || played == self.attempted
            || (!stopped && self.elapsed.as_secs() < interval)
        {
            return None;
        }
        self.attempted = played;
        let realtime = std::mem::take(&mut self.elapsed).as_secs();
        Some(WatchReport {
            duration,
            played,
            realtime,
            last: self.last,
            max: self.max,
            ..WatchReport::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::click_label;
    use rigili_bilibili::EpisodeId;

    #[test]
    fn compact_stats_use_chinese_units() {
        assert_eq!(compact_count(9999), "9999");
        assert_eq!(compact_count(10_000), "1.0万");
        assert_eq!(compact_count(123_000_000), "1.2亿");
    }

    struct Fixture {
        details: Details,
        source: Source,
        client: Arc<Client>,
        covers: Covers,
        queue: Queue,
        subscriptions: Subscriptions,
        action: Option<crate::Action>,
    }

    impl Fixture {
        fn new(mut source: Source) -> anyhow::Result<Self> {
            source.next_related = None;
            let mut queue = Queue::default();
            queue.open(video_target(source.bvid.clone(), source.cid), false, None);
            let client = Arc::new(Client::with_data_dir(None)?);
            client.set_cookies([("DedeUserID".into(), "42".into())]);
            Ok(Self {
                details: Details {
                    aid: source.aid,
                    bvid: source.bvid.clone(),
                    account: Some(42),
                    relation: Load::Ready(ArchiveRelation {
                        season_fav: Some(false),
                        ..Default::default()
                    }),
                    following: Load::Ready(false),
                    tags: Load::Ready(vec!["Rust".into()]),
                    ..Default::default()
                },
                source,
                client,
                covers: Covers::new()?,
                queue,
                subscriptions: Subscriptions::fixture(42, []),
                action: None,
            })
        }
    }

    impl cpui::App for Fixture {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = self.queue.panel_shortcuts(
                ui,
                &self.client,
                &self.source,
                &mut crate::player::Panel::Details,
                &mut true,
            ) {
                self.action = Some(action);
            }
            if let Some(action) = self.details.ui(
                ui,
                &self.client,
                View {
                    source: &self.source,
                    covers: &mut self.covers,
                    queue: &mut self.queue,
                    subscriptions: &mut self.subscriptions,
                    interactive: true,
                },
            ) {
                self.action = Some(action);
            }
        }
    }

    #[test]
    fn narrow_author_row_opens_only_valid_spaces() -> anyhow::Result<()> {
        let name = "很长的 UP 主昵称".repeat(5);
        let mut app = Fixture::new(Source {
            detail: Some(Arc::new(VideoDetail {
                view: VideoInfo {
                    owner: Owner {
                        mid: 123456,
                        name: name.clone(),
                        face: String::new(),
                    },
                    ..VideoInfo::default()
                },
                ..Default::default()
            })),
            ..source()
        })?;
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut screen = cpui::Offscreen::new(190., 540., 1.)?;
        click_label(&mut ctx, &mut screen, &mut app, &name)?;
        assert_eq!(
            app.action.take(),
            Some(crate::Action::Open(Target::Space(123456)))
        );
        app.source.detail = Some(Arc::new(VideoDetail::default()));
        ctx.frame(&mut screen, &mut app);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some(&name))
        );
        Ok(())
    }

    fn intro_fixture() -> anyhow::Result<Fixture> {
        let mut source = source();
        source.title =
            "Rust + GPUI开发的Desktop Shell：mandara 精致美观仿macOS，适用于niri桌面环境".into();
        let mut detail = VideoDetail::default();
        detail.view.bvid = source.bvid.clone();
        detail.view.aid = source.aid;
        detail.view.rights.no_reprint = 1;
        detail.view.desc = "这里是视频简介".into();
        detail.view.owner.mid = 18;
        detail.view.owner.name = "桌面开发者".into();
        detail.view.owner.face = "fixture/profile".into();
        detail.card.follower = 419;
        detail.card.like_num = 14_000;
        detail.view.pubdate = 1_797_992_160;
        detail.view.stat.view = 6391;
        detail.view.stat.like = 199;
        detail.view.stat.coin = 48;
        detail.view.stat.favorite = 337;
        detail.view.stat.share = 30;
        detail.related = (0..20)
            .map(|i| {
                let mut video = rigili_bilibili::RecommendVideo {
                    title: if i % 3 == 2 {
                        format!("UI设计 {i}")
                    } else {
                        format!("CPUI：一个轻到 27 MB 内存、毫秒级出帧的 Rust 桌面框架 {i}")
                    },
                    bvid: format!("BVrec{i}"),
                    cid: i + 1,
                    duration: 16,
                    owner: Owner {
                        name: format!("推荐作者 {i}"),
                        mid: 200 + i,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                video.stat.view = 34_000;
                video.stat.danmaku = 4;
                video
            })
            .collect();
        assert!(source.update_detail(detail));
        let mut app = Fixture::new(source)?;
        let face = cpui::Bitmap::from_rgba(160, 160, [0, 255, 0, 255].repeat(160 * 160))
            .ok_or_else(|| anyhow::anyhow!("avatar"))?;
        app.covers.seed_avatar("fixture/profile", face);
        Ok(app)
    }

    #[test]
    fn intro_action_icons_align_with_their_captions() -> anyhow::Result<()> {
        struct Actions(Fixture);
        impl cpui::App for Actions {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let view = self.0.source.detail.as_ref().map(|info| &info.view);
                self.0.details.actions(ui, &self.0.client, view);
            }
        }

        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            let mut app = Actions(intro_fixture()?);
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(300., 64., scale, &crate::options(true).fonts)?;
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let shot = screen.snapshot();
            let width = shot.width as usize;
            let (icons, captions) = shot.pixels.split_at((32. * scale) as usize * width);
            for column in 0..5 {
                let center = |pixels: &[u32]| -> anyhow::Result<f32> {
                    let mut ink = (column * width / 5..(column + 1) * width / 5)
                        .filter(|&x| pixels.chunks_exact(width).any(|row| row[x] & 0xff > 60));
                    let left = ink
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("empty action {column}"))?;
                    Ok((left + ink.next_back().unwrap_or(left)) as f32 / 2.)
                };
                let icon = center(icons)?;
                let caption = center(captions)?;
                assert!(
                    (icon - caption).abs() <= 2. * scale,
                    "{scale}× column {column}: {icon} vs {caption}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn failed_detail_requests_stay_failed_across_redraws() -> anyhow::Result<()> {
        let mut app = intro_fixture()?;
        let failure = || ApiError::InvalidResponse("fixture".into());
        app.details.expanded_description = true;
        app.details.picker = Some(Picker::Folders);
        app.details.relation = Load::Failed(failure());
        app.details.following = Load::Failed(failure());
        app.details.tags = Load::Failed(failure());
        app.details.folders = Load::Failed(failure());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 800., 1.)?;
        for _ in 0..2 {
            ctx.frame(&mut screen, &mut app);
            assert!(matches!(app.details.relation, Load::Failed(_)));
            assert!(matches!(app.details.following, Load::Failed(_)));
            assert!(matches!(app.details.tags, Load::Failed(_)));
            assert!(matches!(app.details.folders, Load::Failed(_)));
            assert!(!app.details.busy());
        }
        Ok(())
    }

    #[test]
    fn change_part_resets_history_and_popups_but_keeps_archive_state() -> anyhow::Result<()> {
        let mut app = intro_fixture()?;
        let details = &mut app.details;
        details.history.started_at = Some(123);
        details.history.progress.last = 15;
        details.picker = Some(Picker::Coins);
        details.keyboard.since = Some(Instant::now());
        details.pointer.since = Some(Instant::now());
        details.expanded_description = true;
        details.top = Some((2, 15.));
        details.change_part();
        app.source.cid += 1;
        details.sync_identity(&app.client, &app.source);
        assert_eq!(details.history.started_at, None);
        assert_eq!(details.history.progress.last, 0);
        assert!(!details.picking());
        assert!(details.keyboard.since.is_none() && details.pointer.since.is_none());
        assert!(details.expanded_description);
        assert!(details.relation.value().is_some());
        assert_eq!(details.top, Some((2, 15.)));
        ensure_account(&app.client, 42)?;
        app.client.set_cookies([("DedeUserID".into(), "84".into())]);
        assert!(ensure_account(&app.client, 42).is_err());
        details.sync_identity(&app.client, &app.source);
        assert_eq!(details.account, Some(84));
        assert!(details.relation.value().is_none());
        assert!(!details.expanded_description);
        assert_eq!(details.top, None);
        details.top = Some((3, 12.));
        app.source.bvid = "BV8".into();
        details.sync_identity(&app.client, &app.source);
        assert_eq!(details.top, None);
        Ok(())
    }

    #[test]
    fn details_restore_the_top_row_unless_navigation_requests_a_jump() -> anyhow::Result<()> {
        let mut app = intro_fixture()?;
        let mut other = intro_fixture()?;
        other.queue.open(video_target("BV7".into(), 42), true, None);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 420., 1.25)?;
        let mut render = |app: &mut Fixture, delta| {
            ctx.input.pointer = Some((120., 100.));
            ctx.input.scroll = delta;
            for _ in 0..4 {
                ctx.frame(&mut screen, app);
            }
        };
        render(&mut app, 0.);
        render(&mut app, 634.);
        let top = app.details.top;
        assert!(top.is_some_and(|(row, _)| row > 1));
        render(&mut other, 0.);
        render(&mut app, 0.);
        assert_eq!(app.details.top, top);
        render(&mut other, 0.);
        if let Some((browser, _)) = app.queue.info() {
            browser.jump(Selection::Intro);
        }
        render(&mut app, 0.);
        assert_eq!(app.details.top, Some((0, 0.)));
        Ok(())
    }

    #[test]
    fn intro_outline_clears_controls_and_wrapped_tags() -> anyhow::Result<()> {
        for scale in [1., 1.25, 1.5, 1.75, 2.] {
            check_intro_outline(scale)?;
        }
        Ok(())
    }

    fn check_intro_outline(scale: f32) -> anyhow::Result<()> {
        let long_tag = "特别长的相关词条".repeat(6);
        let mut screen =
            cpui::Offscreen::with_fonts(340., 660., scale, &crate::options(true).fonts)?;
        for expanded in [false, true] {
            let mut ctx = cpui::Context::new(crate::theme());
            let mut app = intro_fixture()?;
            app.details.tags = Load::Ready(vec![
                "复仇者联盟".into(),
                "电影解说".into(),
                "钢铁侠".into(),
                "漫威电影".into(),
                long_tag.clone(),
            ]);
            app.details.expanded_description = expanded;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let bounds = |ctx: &cpui::Context, label: &str| {
                ctx.accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, n)| n.value() == Some(label) || n.label() == Some(label))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {label}"))
            };
            let title = bounds(&ctx, &app.source.title)?;
            ctx.input.push_shortcut(cpui::Shortcut::new('i'));
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(title, bounds(&ctx, &app.source.title)?);
            assert!(title.x0 >= 22., "{scale}× {title:?}");
            let follow = bounds(&ctx, "关注")?;
            assert!(follow.x1 <= 318., "{expanded}: {follow:?}");
            if expanded {
                let first = bounds(&ctx, "复仇者联盟")?;
                let last = bounds(&ctx, "漫威电影")?;
                assert!(first.x0 >= 22. && last.y0 > first.y0);
                assert!(bounds(&ctx, "BV7")?.x0 >= 22.);
                let tag = bounds(&ctx, &long_tag)?;
                assert!(tag.x1 <= 318., "{tag:?}");
            }
            crate::player::assert_sidebar_card_focus(&screen, scale);
            if expanded {
                click_label(&mut ctx, &mut screen, &mut app, &long_tag)?;
                assert!(
                    matches!(app.action, Some(crate::Action::Browse(crate::Feed::Search(query, _, _))) if query == long_tag)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn intro_and_recommendations_follow_the_keyboard_in_one_list() -> anyhow::Result<()> {
        let mut app = intro_fixture()?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 930., 1., &crate::options(true).fonts)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        ctx.input.push_shortcut(cpui::Shortcut::new('i'));
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(
            app.queue.info().and_then(|(browser, _)| browser.selected()),
            Some(Selection::Intro)
        );
        let shot = screen.snapshot();
        assert_eq!(shot.pixels[8 * 340 + 100] & 0xffffff, 0xfb7299);
        assert_eq!(shot.pixels[38 * 340 + 36] & 0xffffff, 0x00ff00);
        assert_ne!(shot.pixels[20 * 340 + 18] & 0xffffff, 0x00ff00);
        let nodes = ctx.accessibility().nodes;
        let bounds = |label: &str| {
            nodes
                .iter()
                .find(|(_, node)| node.value() == Some(label) || node.label() == Some(label))
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))
        };
        let title = bounds(&app.source.title)?;
        assert_eq!(title.x0, 24.);
        assert_eq!(title.height(), 52.);
        assert_eq!(bounds("419粉丝 · 1.4万点赞")?.x0, 76.);
        assert!(bounds("2026-12-23 10:16")?.x1 < bounds("展开简介")?.x0);
        assert!(bounds("展开简介")?.y0 < bounds("6391")?.y1);
        let first = bounds(&app.source.related()[0].title)?;
        assert_eq!(first.x0, 148.);
        assert!((first.y0 - 252.).abs() <= 2., "{first:?}");
        assert!(first.y0 > bounds("复制链接")?.y1);
        for i in 0..20 {
            ctx.input.push_shortcut(cpui::Shortcut::new('j'));
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(
                app.queue.info().and_then(|(browser, _)| browser.related()),
                Some(i)
            );
            let label = &app.source.related()[i].owner.name;
            let bounds = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))?;
            assert!(bounds.y0 >= 0. && bounds.y1 <= 930., "{i}: {bounds:?}");
        }
        ctx.input.push_shortcut(cpui::Shortcut::new('a'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.action.take(),
            Some(crate::Action::Open(Target::Space(219)))
        );
        for _ in 0..20 {
            ctx.input.push_shortcut(cpui::Shortcut::new('k'));
            ctx.frame(&mut screen, &mut app);
        }
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.queue.info().and_then(|(browser, _)| browser.selected()),
            Some(Selection::Intro)
        );
        assert_eq!(screen.snapshot().pixels[8 * 340 + 100] & 0xffffff, 0xfb7299);
        ctx.input.push_shortcut(cpui::Shortcut::new('a'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.action.take(),
            Some(crate::Action::Open(Target::Space(18)))
        );
        Ok(())
    }

    fn multipart_detail(source: &Source) -> anyhow::Result<VideoDetail> {
        let mut detail = VideoDetail::default();
        detail.view.bvid = source.bvid.clone();
        detail.view.aid = source.aid;
        detail.view.pages = serde_json::from_value(serde_json::json!([
            {"cid":42,"page":1,"duration":30}, {"cid":43,"page":2,"duration":60}
        ]))?;
        Ok(detail)
    }

    #[test]
    fn favorite_targets_only_the_season_card_and_keeps_single_video_parts() -> anyhow::Result<()> {
        let mut input = source();
        let mut detail = multipart_detail(&input)?;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "id":91, "title":"课程", "sections":[{"episodes":[
                {"id":18,"bvid":"BV7","cid":42,"title":"第一讲"}
            ]}]
        }))?);
        assert!(input.update_detail(detail));
        let mut app = Fixture::new(input)?;
        let next = video_target("BV7".into(), 43);
        assert_eq!(app.queue.step(&app.source, true, true), Some(next.clone()));
        let (reply, job) = crate::request::Job::controlled();
        app.subscriptions.refresh();
        app.details.relation = Load::Pending(job);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 720., 1.)?;
        ctx.frame(&mut screen, &mut app);
        for key in ['i', 'j', 'z'] {
            ctx.input.push_shortcut(cpui::Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.action.take(), None);
        }
        reply.send(Ok(ArchiveRelation {
            favorite: true,
            season_fav: Some(false),
            ..Default::default()
        }))?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(cpui::Shortcut::new('z'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.action.take(),
            Some(crate::Action::SeasonFavorite(91, true))
        );
        click_label(&mut ctx, &mut screen, &mut app, "收藏合集")?;
        assert_eq!(
            app.action.take(),
            Some(crate::Action::SeasonFavorite(91, true))
        );
        for key in ['z', 'i', 'l', 'z', 'l', 'z', 'j'] {
            ctx.input.push_shortcut(cpui::Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.action.take(), None);
        }
        ctx.input.push_shortcut(cpui::Shortcut::new('o'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.action.take(), Some(crate::Action::Open(next)));
        assert!(
            app.details
                .relation
                .value()
                .is_some_and(|r| r.favorite && r.season_fav.is_none())
        );
        assert!(!app.details.picking());
        app.subscriptions.remember(91, true);
        click_label(&mut ctx, &mut screen, &mut app, "取消收藏合集")?;
        assert_eq!(
            app.action.take(),
            Some(crate::Action::SeasonFavorite(91, false))
        );
        Ok(())
    }

    #[test]
    fn only_identified_nonempty_ugc_seasons_can_be_favorited() -> anyhow::Result<()> {
        let mut input = source();
        let mut detail = multipart_detail(&input)?;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "id":91, "sections":[{"episodes":[{"cid":42}]}]
        }))?);
        assert!(input.update_detail(detail.clone()));
        assert_eq!(Rows::new(&input).group(), Some(Group::Parts));
        assert_eq!(Rows::new(&input).subscription_id(), None);
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "sections":[{"episodes":[{"bvid":"BV7"},{"bvid":"BV8"}]}]
        }))?);
        assert!(input.update_detail(detail.clone()));
        assert_eq!(Rows::new(&input).group(), Some(Group::Season));
        assert_eq!(Rows::new(&input).subscription_id(), None);
        detail.view.ugc_season.as_mut().expect("season").id = 91;
        input.episode = Some(EpisodeId {
            ep_id: 1,
            season_id: 91,
        });
        assert!(input.update_detail(detail));
        assert_eq!(Rows::new(&input).subscription_id(), None);
        Ok(())
    }

    #[test]
    fn keyboard_enters_current_part_and_season_before_recommendations() -> anyhow::Result<()> {
        let mut input = source();
        let mut detail = VideoDetail::default();
        detail.view.pages = (1..=42)
            .map(|page| rigili_bilibili::VideoPage {
                cid: u64::from(page),
                page,
                part: format!("分集 {page}"),
                duration: 30,
            })
            .collect();
        detail.view.bvid = input.bvid.clone();
        detail.view.aid = input.aid;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "id": 1, "title": "系列", "sections": [
                {"title":"入门","episodes":[{"bvid":"BV6","cid":6,"title":"第一期"}]},
                {"title":"进阶","episodes":[{"bvid":"BV7","cid":42,"title":"第二期"}]}
            ]
        }))?);
        detail.related = vec![rigili_bilibili::RecommendVideo {
            bvid: "BV9".into(),
            cid: 9,
            title: "新视频".into(),
            ..Default::default()
        }];
        assert!(input.update_detail(detail));
        let mut app = Fixture::new(input)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 380., 1., &crate::options(true).fonts)?;
        ctx.frame(&mut screen, &mut app);
        for (key, selected, visible) in [
            ('i', Selection::Intro, "展开简介"),
            ('j', Selection::Group(Group::Season, None), "合集 · 系列"),
            ('l', Selection::Group(Group::Season, Some(1)), "第二期"),
            ('l', Selection::Part(1, 41), "分集 42"),
            ('k', Selection::Part(1, 40), "分集 41"),
            ('h', Selection::Group(Group::Season, Some(1)), "第二期"),
            ('k', Selection::Group(Group::Season, Some(0)), "第一期"),
            ('b', Selection::Group(Group::Season, None), "进阶"),
            ('j', Selection::Related(0), "新视频"),
        ] {
            ctx.input.push_shortcut(cpui::Shortcut::new(key));
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(
                app.queue.info().and_then(|(browser, _)| browser.selected()),
                Some(selected)
            );
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| (node.value() == Some(visible)
                        || node.label() == Some(visible))
                        && node.bounds().is_some_and(|b| b.y0 >= 0. && b.y1 <= 380.)),
                "{selected:?} {visible}"
            );
            if key == 'k' {
                ctx.input.push_shortcut(cpui::Shortcut::new('o'));
                ctx.frame(&mut screen, &mut app);
                let expected = if visible == "分集 41" {
                    video_target("BV7".into(), 41)
                } else {
                    video_target("BV6".into(), 6)
                };
                assert_eq!(app.action.take(), Some(crate::Action::Open(expected)));
            }
        }
        Ok(())
    }

    #[test]
    fn browsing_another_episodes_parts_does_not_start_playback() -> anyhow::Result<()> {
        let mut input = source();
        let mut detail = VideoDetail::default();
        detail.view.bvid = input.bvid.clone();
        detail.view.aid = input.aid;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "sections":[{"episodes":[
                {"bvid":"BV7","cid":42,"title":"第一期"},
                {"bvid":"BV8","cid":51,"title":"第二期","pages":[
                    {"cid":51,"page":1,"part":"上篇","duration":31},
                    {"cid":52,"page":2,"part":"下篇","duration":32}
                ]}
            ]}]
        }))?);
        assert!(input.update_detail(detail));
        let mut app = Fixture::new(input)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 720., 1., &crate::options(true).fonts)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        click_label(&mut ctx, &mut screen, &mut app, "展开分 P")?;
        assert_eq!(app.action.take(), None);
        ctx.frame(&mut screen, &mut app);
        click_label(&mut ctx, &mut screen, &mut app, "下篇")?;
        let next = video_target("BV8".into(), 52);
        assert_eq!(app.action.take(), Some(crate::Action::Open(next.clone())));
        click_label(&mut ctx, &mut screen, &mut app, "收起分 P")?;
        ctx.frame(&mut screen, &mut app);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.value() == Some("下篇"))
        );
        for key in ['l', 'j', 'o'] {
            ctx.input.push_shortcut(cpui::Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.action.take(), Some(crate::Action::Open(next)));
        ctx.input.push_shortcut(cpui::Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.queue.info().and_then(|(browser, _)| browser.selected()),
            Some(Selection::Group(Group::Season, Some(1)))
        );
        Ok(())
    }

    #[test]
    fn nested_selection_tracks_reordered_pages_and_flattens_with_one_episode() -> anyhow::Result<()>
    {
        let mut input = source();
        let mut detail = multipart_detail(&input)?;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "sections":[{"episodes":[{"bvid":"BV7","cid":42},{"bvid":"BV8","cid":51}]}]
        }))?);
        assert!(input.update_detail(detail.clone()));
        let mut browser = Browser::default();
        browser.jump(Selection::Part(0, 1));
        detail.view.pages.swap(0, 1);
        let season = detail.view.ugc_season.as_mut().expect("season fixture");
        season.sections[0].episodes.swap(0, 1);
        assert!(browser.refresh(&mut input, detail.clone()));
        assert_eq!(browser.selected(), Some(Selection::Part(1, 0)));
        assert_eq!(browser.expanded(None), Some(1));
        detail
            .view
            .ugc_season
            .as_mut()
            .expect("season fixture")
            .sections[0]
            .episodes
            .remove(0);
        assert!(browser.refresh(&mut input, detail));
        assert_eq!(Rows::new(&input).group(), Some(Group::Parts));
        assert_eq!(
            browser.selected(),
            Some(Selection::Group(Group::Parts, Some(0)))
        );
        Ok(())
    }

    #[test]
    fn refresh_follows_the_selected_part_after_reordering() {
        let mut input = source();
        let mut detail = VideoDetail::default();
        detail.view.bvid = input.bvid.clone();
        detail.view.aid = input.aid;
        detail.view.pages = (1..=3)
            .map(|page| rigili_bilibili::VideoPage {
                cid: u64::from(page) + 41,
                page,
                part: String::new(),
                duration: 20,
            })
            .collect();
        let mut browser = crate::info::Browser::default();
        assert!(input.update_detail(detail.clone()));
        browser.jump(Selection::Group(Group::Parts, Some(2)));
        detail.view.pages.swap(1, 2);
        assert!(browser.refresh(&mut input, detail.clone()));
        assert_eq!(
            browser.selected(),
            Some(Selection::Group(Group::Parts, Some(1)))
        );
        assert_eq!(input.cid, 42);
        detail.view.pages.truncate(1);
        assert!(browser.refresh(&mut input, detail));
        assert_eq!(browser.selected(), Some(Selection::Intro));
    }

    #[test]
    fn overview_keeps_parts_series_and_related_authors_on_the_same_page() -> anyhow::Result<()> {
        let mut source = source();
        source.title = "桌面应用里的视频播放与字幕渲染".into();
        let next = Target::Video {
            bvid: "BV7".into(),
            cid: 43,
            start: None,
        };
        let mut detail = VideoDetail {
            view: VideoInfo {
                bvid: source.bvid.clone(),
                aid: source.aid,
                cid: source.cid,
                pages: vec![
                    rigili_bilibili::VideoPage {
                        cid: 42,
                        page: 1,
                        part: "介绍".into(),
                        duration: 30,
                    },
                    rigili_bilibili::VideoPage {
                        cid: 43,
                        page: 2,
                        part: "渲染".into(),
                        duration: 60,
                    },
                ],
                owner: Owner {
                    mid: 18,
                    name: "视频作者".into(),
                    face: String::new(),
                },
                pubdate: 1_798_000_000,
                ugc_season: Some(serde_json::from_value(serde_json::json!({
                    "id":1,"title":"桌面应用","sections":[{"episodes":[
                        {"bvid":"BV7","cid":42,"title":"第一期"},
                        {"bvid":"BV8","cid":60,"title":"第二期"}
                    ]}]
                }))?),
                ..Default::default()
            },
            related: vec![rigili_bilibili::RecommendVideo {
                title: "播放器窗口管理与图像渲染".into(),
                bvid: "BV9".into(),
                cid: 90,
                duration: 123,
                owner: Owner {
                    mid: 91,
                    name: "推荐作者".into(),
                    face: String::new(),
                },
                ..Default::default()
            }],
            ..Default::default()
        };
        detail.card.follower = 15600;
        detail.card.like_num = 82222;
        detail.view.stat.reply = 32;
        assert!(source.update_detail(detail));
        assert_eq!(source.comment_count(), 32);
        assert_eq!(source.author(), Some(18));
        assert!(!source.update_detail(VideoDetail::default()));
        assert_eq!(source.author(), Some(18));
        let mut app = Fixture::new(source)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 840., 1., &crate::options(true).fonts)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        for (name, target) in [
            ("渲染", next),
            (
                "第二期",
                Target::Video {
                    bvid: "BV8".into(),
                    cid: 60,
                    start: None,
                },
            ),
            ("推荐作者", Target::Space(91)),
            (
                "播放器窗口管理与图像渲染",
                Target::Video {
                    bvid: "BV9".into(),
                    cid: 90,
                    start: None,
                },
            ),
        ] {
            click_label(&mut ctx, &mut screen, &mut app, name)?;
            assert_eq!(
                app.action.take(),
                Some(crate::Action::Open(target)),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn intro_shows_details_and_tags_and_requires_coin_confirmation() -> anyhow::Result<()> {
        let mut input = source();
        input.title = "桌面应用".into();
        let mut detail = VideoDetail::default();
        detail.view.bvid = input.bvid.clone();
        detail.view.aid = input.aid;
        detail.view.desc = "这一段只在展开后显示".into();
        detail.view.rights.no_reprint = 1;
        assert!(input.update_detail(detail));
        let mut app = Fixture::new(input)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 670., 1., &crate::options(true).fonts)?;
        click_label(&mut ctx, &mut screen, &mut app, "展开简介")?;
        ctx.frame(&mut screen, &mut app);
        for label in [
            "BV7",
            "未经作者授权，禁止转载",
            "这一段只在展开后显示",
            "相关词条",
        ] {
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, n)| n.value() == Some(label)),
                "{label}"
            );
        }
        click_label(&mut ctx, &mut screen, &mut app, "Rust")?;
        assert_eq!(
            app.action.take(),
            Some(crate::Action::Browse(crate::Feed::Search(
                "Rust".into(),
                crate::feed::SearchTab::All,
                rigili_bilibili::api::search::SearchOrder::Default,
            )))
        );
        click_label(&mut ctx, &mut screen, &mut app, "投币")?;
        ctx.frame(&mut screen, &mut app);
        assert!(app.details.picker == Some(Picker::Coins));
        assert!(!app.details.action.is_pending());
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("确认投 2 枚"))
        );
        ctx.input
            .push_shortcut(cpui::Shortcut::new(cpui::Key::Escape));
        ctx.frame(&mut screen, &mut app);
        assert!(app.details.picking());
        ctx.input.push_shortcut(cpui::Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert!(!app.details.picking());
        assert!(!app.details.action.is_pending());
        Ok(())
    }

    #[test]
    fn folder_picker_scrolls_without_pushing_recommendations_away() -> anyhow::Result<()> {
        let mut app = intro_fixture()?;
        let folders = |count| {
            Load::Ready(
                (1..=count)
                    .map(|id| FavFolder {
                        id,
                        title: format!("收藏夹 {id}"),
                        fav_state: u64::from(id == count),
                        ..Default::default()
                    })
                    .collect(),
            )
        };
        app.details.folders = folders(100);
        let theme = crate::theme();
        let row = f64::from(theme.row_height);
        let mut ctx = cpui::Context::new(theme);
        let mut screen = cpui::Offscreen::new(340., 620., 1.75)?;
        let bounds = |ctx: &cpui::Context, text: &str| {
            ctx.accessibility()
                .nodes
                .into_iter()
                .find(|(_, n)| n.value() == Some(text) || n.label() == Some(text))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))
        };
        click_label(&mut ctx, &mut screen, &mut app, "收藏")?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let first = bounds(&ctx, "收藏夹 1")?;
        let related = bounds(&ctx, &app.source.related()[0].title)?;
        assert!(bounds(&ctx, "收藏夹 100").is_err());
        ctx.input.pointer = Some((100., ((first.y0 + first.y1) / 2.) as f32));
        ctx.input.scroll = 3000.;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let last = bounds(&ctx, "收藏夹 100")?;
        assert!((last.y0 - first.y0 - 5. * row).abs() < 1.);
        assert!(last.y1 < related.y0 && last.x1 < bounds(&ctx, "移除")?.x0);
        assert_eq!(related, bounds(&ctx, &app.source.related()[0].title)?);
        ctx.input.scroll_began = true;
        ctx.input.scroll = 80.;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let scrolled = bounds(&ctx, &app.source.related()[0].title)?;
        assert!(scrolled.y0 < related.y0);
        app.details.folders = folders(2);
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(bounds(&ctx, "收藏夹 1").is_ok());
        let short = bounds(&ctx, &app.source.related()[0].title)?;
        assert!((scrolled.y0 - short.y0 - 4. * row).abs() < 1.);
        ctx.input.push_shortcut(cpui::Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert!(!app.details.picking());
        Ok(())
    }

    #[test]
    fn narrow_intro_expands_and_copies_video_link() -> anyhow::Result<()> {
        let mut input = source();
        input.title = "很长的视频标题".repeat(6);
        let mut app = Fixture::new(input)?;
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut screen = cpui::Offscreen::new(180., 720., 1.)?;
        for label in ["展开简介", "复制链接", "收起简介"] {
            let output = click_label(&mut ctx, &mut screen, &mut app, label)?;
            if label == "复制链接" {
                assert!(output.copy_id.is_some());
                assert_eq!(
                    output.clipboard.as_deref(),
                    Some("https://www.bilibili.com/video/BV7")
                );
            }
            assert_eq!(app.details.expanded_description, label != "收起简介");
        }
        Ok(())
    }

    fn source() -> Source {
        Source {
            aid: 7,
            bvid: "BV7".into(),
            cid: 42,
            ..Source::default()
        }
    }

    #[test]
    fn history_uses_only_the_resolved_archive_or_episode() {
        let mut source = source();
        let video = Target::Video {
            bvid: "BV7".into(),
            cid: 42,
            start: None,
        };
        assert!(can_report(&source, &video));
        assert!(!can_report(&source, &Target::Live(7)));
        assert!(!can_report(&source, &Target::Local("clip".into())));
        assert!(!can_report(&Source::default(), &video));
        source.cid = 43;
        assert!(!can_report(&source, &video));
        source.episode = Some(EpisodeId {
            ep_id: 11,
            season_id: 3,
        });
        source.parts = vec![
            (String::new(), Target::Episode(10)),
            (String::new(), Target::Episode(11)),
        ];
        assert!(can_report(&source, &Target::Episode(11)));
        assert!(!can_report(&source, &Target::Episode(10)));
        assert!(!can_report(&source, &Target::Season(3)));
        source.cid = 42;
        assert!(!can_report(&source, &video));
        source.skip_history = true;
        assert!(!can_report(&source, &Target::Episode(11)));
    }

    #[test]
    fn invalid_or_inactive_frames_cannot_start_a_heartbeat() {
        let mut progress = Progress::default();
        let now = Instant::now();
        let mut status = PlayerStatus {
            duration: 60.,
            time_pos: 30.,
            ..PlayerStatus::default()
        };
        for phase in [
            PlaybackPhase::Idle,
            PlaybackPhase::Loading,
            PlaybackPhase::Buffering,
            PlaybackPhase::Ended,
        ] {
            status.phase = phase;
            assert!(progress.sample(&status, now, false).is_none());
        }
        status.phase = PlaybackPhase::Playing;
        status.paused = true;
        assert!(progress.sample(&status, now, false).is_none());
        status.paused = false;
        status.time_pos = f64::NAN;
        assert!(progress.sample(&status, now, false).is_none());
        status.time_pos = 15.;
        status.error = Some("error".into());
        assert!(progress.sample(&status, now, false).is_none());
        assert!(progress.playing_at.is_none());
        assert_eq!(progress.max, 0);
    }

    #[test]
    fn reports_active_seconds_preserves_peak_and_flushes_once_at_end() {
        let mut progress = Progress::default();
        let start = Instant::now();
        let at = |sec| start + Duration::from_secs(sec);
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Playing,
            duration: 100.,
            ..PlayerStatus::default()
        };
        assert!(progress.sample(&status, start, false).is_none());
        status.time_pos = 20.;
        assert!(progress.sample(&status, at(2), false).is_none());
        let first = progress
            .sample(&status, at(3), false)
            .expect("first heartbeat");
        assert_eq!((first.played, first.realtime, first.last), (20, 3, 0));
        progress.last = first.played;
        status.paused = true;
        assert!(progress.sample(&status, at(3), false).is_none());
        status.paused = false;
        status.time_pos = 6.;
        assert!(progress.sample(&status, at(60), false).is_none());
        assert!(progress.sample(&status, at(69), false).is_none());
        let next = progress
            .sample(&status, at(70), false)
            .expect("next heartbeat");
        assert_eq!(
            (next.last, next.played, next.max, next.realtime),
            (20, 6, 20, 10)
        );
        status.phase = PlaybackPhase::Ended;
        status.time_pos = 100.;
        assert!(progress.sample(&status, at(71), true).is_none());
        assert_eq!(
            progress.sample(&status, at(72), false).map(|r| r.played),
            Some(100)
        );
        assert!(progress.sample(&status, at(90), false).is_none());
    }

    #[test]
    fn like_taps_cancelled_holds_and_repeats_are_distinct() {
        let mut press = LikePress::default();
        let now = Instant::now();
        let mut event = |ms, start, held, valid| {
            press.update(now + Duration::from_millis(ms), start, held, valid)
        };
        assert_eq!(event(0, true, true, true), None);
        assert_eq!(event(299, false, false, true), Some(LikeIntent::Toggle));
        assert_eq!(event(400, true, true, true), None);
        assert_eq!(event(700, false, false, true), None);
        assert_eq!(event(800, true, true, true), None);
        assert_eq!(event(2799, true, true, true), None);
        assert_eq!(event(2800, true, true, true), Some(LikeIntent::Triple));
        assert_eq!(event(2950, true, true, true), None);
        assert_eq!(event(3000, false, false, true), None);
        assert_eq!(event(4000, true, true, true), None);
        assert_eq!(event(6100, false, false, false), None);
        assert_eq!(event(6200, false, false, true), None);
    }

    #[test]
    fn partial_triple_keeps_successful_actions_and_invalidates_folder_cache() {
        let mut details = Details {
            folders: Load::Ready(vec![]),
            ..Default::default()
        };
        details.finish_triple(Ok(ArchiveRelation {
            like: true,
            favorite: true,
            coin: 1,
            ..Default::default()
        }));
        assert!(matches!(details.folders, Load::Idle));
        assert!(
            details
                .relation
                .value()
                .is_some_and(|r| r.favorite && r.like && r.coin == 1)
        );
        assert!(
            details
                .message
                .is_some_and(|text| text.contains("未全部完成"))
        );
    }

    #[test]
    fn removing_one_folder_keeps_other_favorites_and_coins_do_not_like() {
        let mut details = Details {
            relation: Load::Ready(ArchiveRelation {
                favorite: true,
                ..ArchiveRelation::default()
            }),
            folders: Load::Ready(vec![
                FavFolder {
                    id: 1,
                    fav_state: 1,
                    ..FavFolder::default()
                },
                FavFolder {
                    id: 2,
                    fav_state: 1,
                    ..FavFolder::default()
                },
            ]),
            ..Details::default()
        };
        details.apply(Action::Favorite(1, false));
        assert!(details.relation.value().is_some_and(|r| r.favorite));
        details.apply(Action::Favorite(2, false));
        details.apply(Action::Coin(2));
        let state = details.relation.value().expect("relation");
        assert!(!state.favorite && !state.like);
        assert_eq!(state.coin, 2);
    }
}

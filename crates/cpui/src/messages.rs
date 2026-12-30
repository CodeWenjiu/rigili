use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cpui::{CursorIcon, Date, Shortcut, Ui};
use rigili_bilibili::api::message::MessageFeedKind;
use rigili_bilibili::{
    ApiError, Client, MessageCursor, MessageFeed, MessageFeedItem, MessageSessions, MessageUserInfo,
};

use crate::{
    Action, Covers, Target,
    account::profile_avatar,
    request::{Action as RequestAction, Job},
    tooltip::Hint,
};

#[derive(Default)]
pub(crate) struct Messages {
    account: Option<u64>,
    tab: Tab,
    tabs: [Inbox; 4],
    composer: Option<Composer>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum Tab {
    #[default]
    Chat,
    Reply,
    At,
    Like,
}

impl Tab {
    fn kind(self) -> Option<MessageFeedKind> {
        match self {
            Self::Chat => None,
            Self::Reply => Some(MessageFeedKind::Reply),
            Self::At => Some(MessageFeedKind::At),
            Self::Like => Some(MessageFeedKind::Like),
        }
    }
}

#[derive(Default)]
struct Inbox {
    rows: Vec<Row>,
    unread: Vec<usize>,
    unread_only: bool,
    seen: HashSet<RowKey>,
    cursors: HashSet<(i64, i64)>,
    next: Option<MessageCursor>,
    auto_more: bool,
    load: Load,
}

#[derive(Default)]
enum Load {
    #[default]
    Initial,
    Pending(Job<Result<Page, ApiError>>),
    Failed(&'static str),
    Ready,
}

struct Page {
    rows: Vec<Row>,
    cursor: MessageCursor,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RowKey {
    Session(u64, u32, u32),
    Feed(u64),
    Unnumbered(usize),
}

struct Row {
    key: RowKey,
    mid: Option<u64>,
    name: String,
    avatar: String,
    preview: String,
    timestamp: i64,
    unread: u32,
    target: Option<Target>,
}

#[derive(Default)]
struct Composer {
    uid: String,
    name: Option<String>,
    draft: String,
    send: RequestAction<Result<(), &'static str>>,
    error: Option<&'static str>,
}

fn short_panel(ui: &Ui<'_>) -> bool {
    ui.window_size().1 < 560.0 * ui.theme().text_scale
}

fn discard_key(account: u64) -> (&'static str, u64) {
    ("discard-message", account)
}

impl Messages {
    pub(crate) fn compose(&mut self, account: u64, mid: u64, name: String) -> bool {
        self.sync_account(Some(account));
        self.tab = Tab::Chat;
        let uid = mid.to_string();
        if let Some(composer) = &self.composer {
            if composer.uid == uid {
                return true;
            }
            if composer.send.is_pending() || !composer.draft.is_empty() {
                return false;
            }
        }
        self.composer = Some(Composer {
            uid,
            name: Some(name),
            ..Composer::default()
        });
        true
    }

    #[cfg(test)]
    pub(crate) fn fixture(uid: u64) -> Self {
        let mut messages = Self::default();
        messages.sync_account(Some(uid));
        for inbox in &mut messages.tabs {
            inbox.load = Load::Ready;
        }
        messages
    }

    pub(crate) fn confirming_discard(&self, ui: &Ui<'_>) -> bool {
        self.account
            .is_some_and(|account| ui.is_dialog_open(discard_key(account)))
    }

    pub(crate) fn composing(&self) -> bool {
        self.composer.is_some()
    }

    pub(crate) fn reload(&mut self) {
        self.tabs[self.tab as usize].reload();
    }

    pub(crate) fn poll_send(&mut self, client: &Client) -> Option<&'static str> {
        if !self.composer.as_ref()?.send.is_pending() {
            return None;
        }
        self.sync_account(client.account_uid().ok().filter(|&id| id != 0));
        let composer = self.composer.as_mut()?;
        let result = composer.send.poll()?;
        match result {
            Ok(()) => {
                self.composer = None;
                self.tabs[Tab::Chat as usize].reload();
                Some("消息已发送")
            }
            Err(error) => {
                composer.error = Some(error);
                Some(error)
            }
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
    ) -> Option<Action> {
        let account = client.account_uid().ok().filter(|&mid| mid != 0);
        self.sync_account(account);
        let Some(account) = account else {
            return ui
                .column()
                .fill()
                .items_center()
                .justify_center()
                .gap(12)
                .children(|ui| {
                    ui.heading("登录后查看消息");
                    ui.text("查看私信、回复、提及和收到的赞").muted();
                    ui.button("扫码登录")
                        .primary()
                        .clicked()
                        .then_some(Action::Account)
                });
        };

        ui.key(("messages", account), |ui| {
            ui.column().fill().min_h(0).gap(0).children(|ui| {
                self.toolbar(ui);
                ui.separator();
                let tab = self.tab;
                let inbox = &mut self.tabs[tab as usize];
                let target = ui.key(tab, |ui| {
                    inbox.ui(ui, client, covers, tab, account, &mut self.composer)
                });
                if let Some(composer) = &mut self.composer {
                    ui.separator();
                    if composer.ui(ui, client, account) {
                        self.composer = None;
                        ui.request_repaint();
                    }
                }
                target.map(Action::Open)
            })
        })
    }

    fn sync_account(&mut self, account: Option<u64>) {
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
    }

    fn toolbar(&mut self, ui: &mut Ui<'_>) {
        let direction = isize::from(ui.shortcut_pressed(Shortcut::new(']')))
            - isize::from(ui.shortcut_pressed(Shortcut::new('[')));
        if direction != 0
            && !self.confirming_discard(ui)
            && let Some(&tab) = [Tab::Chat, Tab::Reply, Tab::At, Tab::Like]
                .get((self.tab as usize).saturating_add_signed(direction))
        {
            self.tab = tab;
        }
        let compact = ui.available_width() < 520.0 * ui.theme().text_scale;
        let padding = if short_panel(ui) { 4 } else { 8 };
        ui.row()
            .w_fill()
            .items_center()
            .flex_wrap()
            .px(16)
            .py(padding)
            .gap(8)
            .children(|ui| {
                let inbox = &mut self.tabs[self.tab as usize];
                if self.tab == Tab::Chat {
                    ui.checkbox(
                        &mut inbox.unread_only,
                        format_args!("只看未读 ({})", inbox.unread.len()),
                    );
                }
                ui.spacer();
                if ui
                    .button("刷新")
                    .ghost()
                    .disabled(matches!(inbox.load, Load::Pending(_)))
                    .clicked()
                {
                    inbox.reload();
                }
                if ui
                    .button("写私信")
                    .primary()
                    .disabled(self.composer.is_some())
                    .clicked()
                {
                    self.composer = Some(Composer::default());
                }
            });
        ui.row().w_fill().px(16).py(padding).children(|ui| {
            ui.segmented(&mut self.tab)
                .aria_label("消息分类")
                .children(|group| {
                    group.item(Tab::Chat, if compact { "聊天" } else { "聊天列表" });
                    group.item(Tab::Reply, if compact { "回复" } else { "回复我的" });
                    group.item(Tab::At, "@我的");
                    group.item(Tab::Like, if compact { "点赞" } else { "收到的赞" });
                });
        });
    }
}

impl Inbox {
    fn reload(&mut self) {
        self.next = None;
        self.load = Load::Initial;
    }

    fn visible_row(&self, index: usize) -> Option<&Row> {
        self.rows.get(if self.unread_only {
            *self.unread.get(index)?
        } else {
            index
        })
    }

    fn fetch(&mut self, ui: &Ui<'_>, client: &Arc<Client>, tab: Tab) {
        if matches!(self.load, Load::Pending(_)) {
            return;
        }
        let client = Arc::clone(client);
        let cursor = self.next;
        self.load = Load::Pending(Job::new(ui, async move {
            load_page(&client, tab, cursor).await
        }));
    }

    fn finish(&mut self, result: Result<Page, ApiError>) {
        match result {
            Ok(page) => self.append(page),
            Err(error) => {
                if error.is_login_required() {
                    *self = Self::default();
                }
                self.load = Load::Failed(failure(error, "消息加载失败"));
            }
        }
    }

    fn append(&mut self, page: Page) {
        if self.next.is_none() {
            self.rows.clear();
            self.unread.clear();
            self.seen.clear();
            self.cursors.clear();
        }
        let before = self.rows.len();
        for mut row in page.rows {
            if row.key == RowKey::Feed(0) {
                row.key = RowKey::Unnumbered(self.rows.len());
            }
            if self.seen.insert(row.key) {
                if row.unread > 0 {
                    self.unread.push(self.rows.len());
                }
                self.rows.push(row);
            }
        }
        let cursor = page.cursor;
        self.next =
            (!cursor.is_end && cursor.id > 0 && self.cursors.insert((cursor.id, cursor.time)))
                .then_some(cursor);
        self.auto_more = self.rows.len() > before;
        self.load = Load::Ready;
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
        tab: Tab,
        account: u64,
        composer: &mut Option<Composer>,
    ) -> Option<Target> {
        let initial = matches!(self.load, Load::Initial);
        if initial {
            self.fetch(ui, client, tab);
        }
        let mut changed = false;
        if let Load::Pending(job) = &mut self.load
            && let Some(result) = job.poll()
        {
            self.finish(result);
            changed = true;
            ui.request_repaint();
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let mut target = None;
        let mut more = false;
        let len = if self.unread_only {
            self.unread.len()
        } else {
            self.rows.len()
        };
        let refreshing =
            !self.rows.is_empty() && self.next.is_none() && !matches!(self.load, Load::Ready);
        if refreshing {
            more = self.footer(ui, tab);
        }
        let compact = ui.available_width() < 580.0 * ui.theme().text_scale;
        let list = ui.key(self.unread_only, |ui| {
            ui.list(len + usize::from(!refreshing))
                .estimated_row_height(if compact { 114 } else { 86 })
                .fill()
                .scrollbar_gutter()
                .row_key(|i| self.visible_row(i).map(|row| row.key))
                .show(|ui, i| {
                    if let Some(row) = self.visible_row(i) {
                        if let Some(open) = row.ui(ui, covers, account, now, compact, composer) {
                            target = Some(open);
                        }
                    } else {
                        more = self.footer(ui, tab);
                    }
                })
        });
        if initial {
            ui.set_top_row(&list, 0, 0);
        }
        // Scroll metrics still describe the previous layout on the frame a page arrives.
        if more
            || (!changed
                && self.auto_more
                && self.next.is_some()
                && matches!(self.load, Load::Ready)
                && ui.is_scrolled_to_end(&list))
        {
            self.fetch(ui, client, tab);
            ui.request_repaint();
        }
        target
    }

    fn footer(&self, ui: &mut Ui<'_>, tab: Tab) -> bool {
        let padding = if short_panel(ui) { 4 } else { 16 };
        ui.row()
            .w_fill()
            .justify_center()
            .px(16)
            .py(padding)
            .gap(8)
            .children(|ui| {
                match &self.load {
                    Load::Initial | Load::Pending(_) => {
                        ui.spinner();
                        ui.text(if self.next.is_none() && !self.rows.is_empty() {
                            "正在刷新…"
                        } else {
                            "加载中…"
                        })
                        .muted();
                    }
                    Load::Failed(error) => {
                        ui.text(*error).muted();
                        return ui.button("重试").small().outline().clicked();
                    }
                    Load::Ready if self.next.is_some() => {
                        return ui.button("加载更多").small().outline().clicked();
                    }
                    Load::Ready if self.unread_only && self.unread.is_empty() => {
                        ui.text("暂无未读会话").muted();
                    }
                    Load::Ready if self.rows.is_empty() => {
                        ui.text(match tab {
                            Tab::Chat => "暂无聊天记录",
                            Tab::Reply => "暂时没有收到回复",
                            Tab::At => "暂时没有人提到你",
                            Tab::Like => "暂时没有收到赞",
                        })
                        .muted();
                    }
                    Load::Ready => {
                        ui.text("没有更多消息").text_sm().muted();
                    }
                }
                false
            })
    }
}

impl Row {
    fn ui(
        &self,
        ui: &mut Ui<'_>,
        covers: &mut Covers,
        account: u64,
        now: i64,
        compact: bool,
        composer: &mut Option<Composer>,
    ) -> Option<Target> {
        let mut open = None;
        ui.column().w_fill().px(12).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                let muted = ui.theme().muted;
                let mut summary = ui.row().w_fill().items_center().gap(12).p(10).rounded_md();
                if self.mid.is_some() {
                    summary = summary.hover(|s| s.bg(muted));
                }
                let (_, response) = summary.children_with_response(|ui| {
                    profile_avatar(
                        ui,
                        covers,
                        &self.name,
                        &self.avatar,
                        if compact { 36. } else { 48. },
                    );
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.row().w_fill().items_center().gap(8).children(|ui| {
                            ui.text(&self.name).font_semibold().truncate().w_fill();
                            if self.unread > 99 {
                                ui.badge("99+").danger();
                            } else if self.unread > 0 {
                                ui.badge(self.unread).danger();
                            }
                            ui.text(message_time(self.timestamp, now)).text_sm().muted();
                        });
                        ui.text(&self.preview)
                            .w_fill()
                            .text_sm()
                            .muted()
                            .line_clamp(2);
                    });
                });
                if response.hovered() {
                    response.hint(ui, &self.preview);
                    if self.mid.is_some() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                }
                if response.clicked() {
                    open = self.mid.map(Target::Space);
                }
                if !compact && let Some(target) = self.actions(ui, account, composer) {
                    open = Some(target);
                }
            });
            if compact && (self.mid.is_some() || self.target.is_some()) {
                ui.row()
                    .w_fill()
                    .justify_end()
                    .flex_wrap()
                    .gap(8)
                    .py(4)
                    .children(|ui| {
                        if let Some(target) = self.actions(ui, account, composer) {
                            open = Some(target);
                        }
                    });
            }
            ui.separator();
        });
        open
    }

    fn actions(
        &self,
        ui: &mut Ui<'_>,
        account: u64,
        composer: &mut Option<Composer>,
    ) -> Option<Target> {
        let mut open = None;
        if let Some(target) = &self.target
            && ui.button("查看内容").small().link().clicked()
        {
            open = Some(target.clone());
        }
        if let Some(mid) = self.mid {
            if ui.button("空间").small().ghost().clicked() {
                open = Some(Target::Space(mid));
            }
            if mid != account
                && ui
                    .button("发消息")
                    .small()
                    .outline()
                    .disabled(composer.is_some())
                    .clicked()
            {
                *composer = Some(Composer {
                    uid: mid.to_string(),
                    name: Some(self.name.clone()),
                    ..Composer::default()
                });
            }
        }
        open
    }
}

impl Composer {
    fn outgoing(&self, account: u64) -> Option<(u64, &str)> {
        let uid = positive_id(self.uid.trim())?;
        let text = self.draft.trim();
        (uid != account && !text.is_empty() && !self.send.is_pending()).then_some((uid, text))
    }

    fn ui(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, account: u64) -> bool {
        let sending = self.send.is_pending();
        let mut cancel = false;
        let mut submit = false;
        let short = short_panel(ui);
        let editor = ui
            .column()
            .w_fill()
            .px(12)
            .py(if short { 6 } else { 12 })
            .gap(if short { 4 } else { 8 });
        editor.children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                if let Some(name) = &self.name {
                    ui.text(format_args!("发送给 {name}")).w_fill().truncate();
                    ui.text(format_args!("UID {}", self.uid)).text_sm().muted();
                } else {
                    ui.text("收件人");
                    if ui
                        .text_input(&mut self.uid)
                        .placeholder("输入对方的 UID")
                        .disabled(sending)
                        .autofocus()
                        .changed()
                    {
                        self.error = None;
                    }
                }
            });
            let recipient = self.name.as_ref().and_then(|_| positive_id(&self.uid));
            if ui.key(("draft", recipient), |ui| {
                ui.textarea(&mut self.draft)
                    .multiline(2)
                    .when(!short, |input| input.max_rows(5))
                    .placeholder("输入私信内容")
                    .disabled(sending)
                    .when(recipient.is_some(), |input| input.autofocus())
                    .changed()
            }) {
                self.error = None;
            }
            ui.row()
                .w_fill()
                .items_center()
                .flex_wrap()
                .gap(8)
                .children(|ui| {
                    if let Some(error) = self.error {
                        ui.text(error).text_sm().muted();
                    } else if !self.uid.trim().is_empty()
                        && positive_id(self.uid.trim()).is_none_or(|uid| uid == account)
                    {
                        ui.text("请输入有效的对方 UID").text_sm().muted();
                    } else if sending {
                        ui.text("正在发送…").text_sm().muted();
                    } else {
                        ui.text(format_args!("{} 字", self.draft.trim().chars().count()))
                            .text_sm()
                            .muted();
                    }
                    ui.spacer();
                    cancel = ui.button("取消").ghost().disabled(sending).clicked();
                    submit = ui
                        .button("发送")
                        .primary()
                        .loading(sending)
                        .disabled(self.outgoing(account).is_none())
                        .clicked();
                });
        });
        let discard = discard_key(account);
        if crate::back::dialog(ui, discard) {
            return false;
        }
        cancel |= !sending && crate::back::pressed(ui);
        if cancel && !self.draft.trim().is_empty() {
            ui.open_dialog(discard);
            cancel = false;
        }
        if !sending
            && ui
                .alert_dialog(discard, "丢弃未发送的私信？")
                .description("关闭后将无法恢复这条草稿。")
                .cancel("继续编辑")
                .confirm("丢弃草稿")
                .danger()
                .confirmed()
        {
            return true;
        }
        if submit
            && !cancel
            && let Some((uid, text)) = self.outgoing(account)
        {
            let text = text.to_owned();
            self.error = None;
            self.send.request(ui, client, |client| async move {
                if client.account_uid().ok() != Some(account) {
                    return Err("登录状态已改变，请重新登录");
                }
                client
                    .send_message(uid, &text)
                    .await
                    .map_err(|error| failure(error, "发送未确认，请先核对聊天列表"))
            });
            ui.request_repaint();
        }
        cancel
    }
}

fn failure(error: ApiError, fallback: &'static str) -> &'static str {
    if error.is_login_required() {
        "登录已失效，请重新登录"
    } else if error.is_risk_control() || error.is_captcha_required() {
        "请求受限，请稍后重试或在网页端完成验证"
    } else {
        fallback
    }
}

async fn load_page(
    client: &Client,
    tab: Tab,
    cursor: Option<MessageCursor>,
) -> Result<Page, ApiError> {
    if let Some(kind) = tab.kind() {
        let feed = client.message_feed(kind, cursor).await?;
        return Ok(feed_page(kind, feed));
    }
    let sessions = client.message_sessions().await?;
    let missing = missing_profiles(&sessions);
    let infos = if missing.is_empty() {
        Vec::new()
    } else {
        client
            .message_user_infos(&missing)
            .await
            .unwrap_or_default()
    };
    Ok(session_page(sessions, infos))
}

fn missing_profiles(sessions: &MessageSessions) -> Vec<u64> {
    let mut seen = HashSet::new();
    sessions
        .session_list
        .iter()
        .filter(|s| s.system_msg_type == 0 && matches!(s.session_type, 0 | 1))
        .filter(|s| {
            s.account_info
                .as_ref()
                .is_none_or(|a| a.name.trim().is_empty() || a.pic_url.trim().is_empty())
        })
        .map(|s| s.talker_id)
        .filter(|&id| id != 0 && seen.insert(id))
        .collect()
}

fn session_page(sessions: MessageSessions, infos: Vec<MessageUserInfo>) -> Page {
    let profiles: HashMap<_, _> = infos.into_iter().map(|info| (info.uid, info)).collect();
    let rows = sessions
        .session_list
        .into_iter()
        .map(|s| {
            let id = s.talker_id;
            let mid =
                (id > 0 && s.system_msg_type == 0 && matches!(s.session_type, 0 | 1)).then_some(id);
            let profile = mid.and_then(|uid| profiles.get(&uid));
            let account = s.account_info.as_ref();
            let avatar = account
                .map(|a| a.pic_url.trim())
                .filter(|url| !url.is_empty())
                .or_else(|| profile.map(|p| p.face.trim()))
                .unwrap_or_default()
                .to_owned();
            let name = account
                .map(|a| a.name.trim())
                .filter(|name| !name.is_empty())
                .or_else(|| profile.map(|p| p.uname.trim()).filter(|n| !n.is_empty()))
                .map(str::to_owned)
                .unwrap_or_else(|| match mid {
                    Some(uid) => format!("UID {uid}"),
                    None => "系统消息".into(),
                });
            let preview = s
                .last_msg
                .as_ref()
                .map(|msg| msg.preview())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "暂无消息".into());
            Row {
                key: RowKey::Session(id, s.session_type, s.system_msg_type),
                mid,
                name,
                avatar,
                preview,
                timestamp: s.timestamp(),
                unread: s.unread_count,
                target: None,
            }
        })
        .collect();
    Page {
        rows,
        cursor: MessageCursor::default(),
    }
}

fn feed_page(kind: MessageFeedKind, feed: MessageFeed) -> Page {
    Page {
        rows: feed
            .items
            .into_iter()
            .map(|item| feed_row(kind, item))
            .collect(),
        cursor: feed.cursor,
    }
}

fn feed_row(kind: MessageFeedKind, item: MessageFeedItem) -> Row {
    let actor = item
        .users
        .first()
        .filter(|user| user.mid != 0 || item.user.mid == 0)
        .unwrap_or(&item.user);
    let mid = (actor.mid > 0).then_some(actor.mid);
    let name = match actor.nickname.trim() {
        "" if actor.mid == item.user.mid && !item.user.nickname.trim().is_empty() => {
            item.user.nickname.trim().to_owned()
        }
        "" => mid.map_or_else(|| "用户".into(), |id| format!("UID {id}")),
        name => name.to_owned(),
    };
    let avatar = match actor.avatar.trim() {
        "" if mid == Some(item.user.mid) => item.user.avatar.trim(),
        url => url,
    };
    let title = item.item.title.trim();
    let business = item.item.business.trim();
    let reply = item.reply.content.trim();
    let preview = match kind {
        MessageFeedKind::Like => match (business, title) {
            ("", "") => "赞了你的内容".into(),
            ("", title) => title.to_owned(),
            (business, "") => format!("赞了你的{business}"),
            _ => format!("赞了你的{business}：{title}"),
        },
        _ if !reply.is_empty() => reply.to_owned(),
        _ if !title.is_empty() => title.to_owned(),
        MessageFeedKind::At => "提到了你".into(),
        MessageFeedKind::Reply => "回复了你的内容".into(),
    };
    Row {
        key: RowKey::Feed(item.id),
        mid,
        name,
        avatar: avatar.to_owned(),
        preview,
        timestamp: item.timestamp(),
        unread: 0,
        target: subject_target(&item.item.uri),
    }
}

fn positive_id(value: &str) -> Option<u64> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|&id| id > 0)
}

fn subject_target(uri: &str) -> Option<Target> {
    let uri = uri.trim().split(['?', '#']).next()?.trim_end_matches('/');
    let path = if let Some(path) = uri.strip_prefix("bilibili://") {
        path
    } else if let Some(path) = uri.strip_prefix('/').filter(|s| !s.starts_with('/')) {
        path
    } else {
        let (host, path) = uri
            .strip_prefix("https://")
            .or_else(|| uri.strip_prefix("http://"))
            .or_else(|| uri.strip_prefix("//"))?
            .split_once('/')?;
        match host {
            "www.bilibili.com" | "bilibili.com" | "m.bilibili.com" => path,
            "space.bilibili.com" => return positive_id(path).map(Target::Space),
            _ => return None,
        }
    };
    if let Some(bvid) = path.strip_prefix("video/")
        && bvid.starts_with("BV")
        && bvid.len() == 12
        && bvid.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Some(Target::Video {
            bvid: bvid.to_owned(),
            cid: 0,
            start: None,
        });
    }
    let article = path
        .strip_prefix("read/cv")
        .or_else(|| path.strip_prefix("article/"))?;
    positive_id(article).map(Target::Article)
}

fn message_time(timestamp: i64, now: i64) -> String {
    if timestamp <= 0 {
        return String::new();
    }
    let local = |time: i64| time.saturating_add(8 * 3600);
    let day = local(timestamp) / 86_400;
    let today = local(now) / 86_400;
    if day == today {
        let seconds = local(timestamp) % 86_400;
        return format!("{:02}:{:02}", seconds / 3600, seconds / 60 % 60);
    }
    if day + 1 == today {
        return "昨天".into();
    }
    let Some(epoch) = Date::new(1970, 1, 1) else {
        return String::new();
    };
    let date = epoch.add_days(day);
    if date.year() == epoch.add_days(today).year() {
        format!("{}月{}日", date.month(), date.day())
    } else {
        format!("{}年{}月{}日", date.year(), date.month(), date.day())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn space_composer_keeps_a_draft_addressed_to_its_original_recipient() {
        let mut messages = Messages::default();
        assert!(messages.compose(1, 7, "作者".into()));
        let composer = messages.composer.as_mut().expect("composer");
        assert_eq!(composer.name.as_deref(), Some("作者"));
        composer.draft = "草稿".into();
        assert!(messages.compose(1, 7, "作者".into()));
        assert!(!messages.compose(1, 8, "另一位作者".into()));
        let composer = messages.composer.as_ref().expect("composer");
        assert_eq!(composer.uid, "7");
        assert_eq!(composer.draft, "草稿");
        assert!(!composer.send.is_pending());
    }

    #[test]
    fn session_previews_and_batch_names() -> serde_json::Result<()> {
        let sessions = serde_json::from_value(json!({"session_list": [
            {"talker_id": 1, "account_info": {"nickname": "本名", "face": "direct"}, "unread_count": 105,
             "last_msg": {"content": "{\"content\":\"你好\"}", "timestamp": 1700000000000_i64}},
            {"talker_id": 2, "account_info": {"name": " "}, "last_msg": {"msg_type": 2}},
            {"talker_id": 2, "system_msg_type": 3}, {"talker_id": 3}, {}
        ]}))?;
        assert_eq!(missing_profiles(&sessions), [2, 3]);
        let infos = serde_json::from_value(json!([
            {"uid": 2, "uname": "批量查询", "face": "fallback"}, {"uid": 1, "uname": "备用名", "face": "other"}
        ]))?;
        let rows = session_page(sessions, infos).rows;
        assert_eq!(rows[0].name, "本名");
        assert_eq!(rows[0].avatar, "direct");
        assert_eq!(rows[1].avatar, "fallback");
        assert!(rows[2].avatar.is_empty());
        assert_eq!(rows[0].unread, 105);
        assert_eq!(rows[0].preview, "你好");
        assert_eq!(rows[0].timestamp, 1_700_000_000);
        assert_eq!(rows[1].name, "批量查询");
        assert_eq!(rows[1].mid, Some(2));
        assert_eq!(rows[1].preview, "[图片]");
        assert_eq!(rows[2].mid, None);
        assert_eq!(rows[2].name, "系统消息");
        assert_eq!(rows[3].name, "UID 3");
        assert_eq!(rows[4].name, "系统消息");
        assert_eq!(rows[4].mid, None);
        Ok(())
    }

    #[test]
    fn feed_actor_previews_and_navigation() -> serde_json::Result<()> {
        let item: MessageFeedItem = serde_json::from_value(json!({
            "id": 7, "users": [{"mid": 42, "nickname": "小明"}], "counts": 3,
            "user": {"mid": 42, "avatar": "matching"},
            "item": {"title": "标题", "business": "评论", "uri": "//www.bilibili.com/read/cv15#reply"},
            "reply": {"content": "回复内容"}
        }))?;
        let like = feed_row(MessageFeedKind::Like, item.clone());
        assert_eq!(like.mid, Some(42));
        assert_eq!(like.name, "小明");
        assert_eq!(like.avatar, "matching");
        assert_eq!(like.preview, "赞了你的评论：标题");
        assert_eq!(like.target, Some(Target::Article(15)));
        assert_eq!(feed_row(MessageFeedKind::Reply, item).preview, "回复内容");
        let at = feed_row(
            MessageFeedKind::At,
            serde_json::from_value(json!({
                "user": {"mid": 16, "name": "昵称", "face": "direct"}, "item": {"title": "提及"}
            }))?,
        );
        assert_eq!(at.mid, Some(16));
        assert_eq!(at.name, "昵称");
        assert_eq!(at.avatar, "direct");
        assert_eq!(at.preview, "提及");
        assert_eq!(
            subject_target("https://www.bilibili.com/video/BV1TgWp6MEHJ/?p=1"),
            Some(Target::Video {
                bvid: "BV1TgWp6MEHJ".into(),
                cid: 0,
                start: None,
            })
        );
        assert!(subject_target("https://example.invalid/video/BV1TgWp6MEHJ").is_none());
        assert!(subject_target("/read/cv0").is_none());
        Ok(())
    }

    #[test]
    fn partial_actors_do_not_pair_another_users_name_with_a_recipient() -> serde_json::Result<()> {
        let item = serde_json::from_value(json!({
            "users": [{"mid": 42}], "user": {"mid": 7, "nickname": "其他用户", "avatar": "other"}
        }))?;
        let row = feed_row(MessageFeedKind::Like, item);
        assert_eq!(row.mid, Some(42));
        assert_eq!(row.name, "UID 42");
        assert!(row.avatar.is_empty());
        Ok(())
    }

    #[test]
    fn paging_deduplicates_and_stops_on_cursor_cycles_or_end() -> serde_json::Result<()> {
        let mut inbox = Inbox::default();
        let page = |ids: &[u64], id: i64, end: bool| -> serde_json::Result<Page> {
            let items: Vec<_> = ids.iter().map(|id| json!({"id": id})).collect();
            let feed = serde_json::from_value(json!({
                "items": items, "cursor": {"id": id, "time": 123, "is_end": end}
            }))?;
            Ok(feed_page(MessageFeedKind::Reply, feed))
        };
        inbox.append(page(&[1, 1, 2], 10, false)?);
        assert_eq!(inbox.next.map(|c| (c.id, c.time)), Some((10, 123)));
        inbox.append(page(&[2], 9, false)?);
        assert!(!inbox.auto_more);
        assert_eq!(inbox.next.map(|c| c.id), Some(9));
        inbox.append(page(&[2, 3], 10, false)?);
        assert_eq!(inbox.rows.len(), 3);
        assert!(inbox.next.is_none());
        let mut other = Inbox::default();
        other.append(page(&[0, 0], 10, true)?);
        assert_eq!(other.rows.len(), 2);
        assert!(other.next.is_none());
        Ok(())
    }

    struct View {
        messages: Messages,
        client: Arc<Client>,
        covers: Covers,
        action: Option<Action>,
        confirming: bool,
    }

    impl View {
        fn offline(signed_in: bool) -> anyhow::Result<Self> {
            let client = Arc::new(Client::with_data_dir(None)?);
            let mut messages = Messages::default();
            if signed_in {
                client.set_cookies([("DedeUserID".into(), "1".into())]);
                messages = Messages::fixture(1);
            }
            Ok(Self {
                messages,
                client,
                covers: Covers::new()?,
                action: None,
                confirming: false,
            })
        }
    }

    #[test]
    fn message_send_keeps_failed_drafts_and_ignores_ack_after_account_change() -> anyhow::Result<()>
    {
        let mut view = View::offline(true)?;
        assert!(view.messages.compose(1, 2, "接收者".into()));
        let Some(composer) = &mut view.messages.composer else {
            anyhow::bail!("missing composer");
        };
        composer.draft = "未发送".into();
        let (ack, send) = RequestAction::controlled();
        composer.send = send;
        assert!(composer.outgoing(1).is_none());
        assert!(ack.send(Err("发送失败")).is_ok());
        assert_eq!(view.messages.poll_send(&view.client), Some("发送失败"));
        assert_eq!(view.messages.poll_send(&view.client), None);
        let Some(composer) = &mut view.messages.composer else {
            anyhow::bail!("lost draft");
        };
        assert_eq!(composer.outgoing(1), Some((2, "未发送")));
        let (ack, send) = RequestAction::controlled();
        composer.send = send;
        assert!(ack.send(Ok(())).is_ok());
        view.client.set_cookies([("DedeUserID".into(), "3".into())]);
        assert_eq!(view.messages.poll_send(&view.client), None);
        assert!(view.messages.composer.is_none());
        assert_eq!(view.messages.account, Some(3));
        Ok(())
    }

    impl cpui::App for View {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(action) = self.messages.ui(ui, &self.client, &mut self.covers) {
                self.action = Some(action);
            }
            self.confirming = self.messages.confirming_discard(ui);
        }
    }

    fn panel_control(ctx: &cpui::Context, name: &str, disabled: bool) -> (f32, f32) {
        let (_, node) = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, n)| {
                n.label() == Some(name) || n.placeholder() == Some(name) || n.value() == Some(name)
            })
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(node.is_disabled(), disabled, "{name}");
        let b = node
            .bounds()
            .unwrap_or_else(|| panic!("missing bounds for {name}"));
        assert!(
            b.x0 >= 0. && b.x0 < b.x1 && b.x1 <= 598. && b.y0 >= 0. && b.y0 < b.y1 && b.y1 <= 326.,
            "{name}: {b:?}"
        );
        (((b.x0 + b.x1) / 2.) as f32, ((b.y0 + b.y1) / 2.) as f32)
    }

    fn click(ctx: &mut cpui::Context, target: &mut cpui::Offscreen, view: &mut View, name: &str) {
        ctx.input.pointer = Some(panel_control(ctx, name, false));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(target, view);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(target, view);
        ctx.frame(target, view);
    }

    #[test]
    fn minimum_panel_keeps_multiline_draft_through_refresh_and_back() -> anyhow::Result<()> {
        let mut view = View::offline(true)?;
        let sessions = serde_json::from_value(json!({"session_list": [{"talker_id": 2}]}))?;
        view.messages.tabs[0].append(session_page(sessions, vec![]));
        let mut theme = cpui::Theme::light();
        theme.motion = 0.;
        let mut ctx = cpui::Context::new(theme);
        let mut target = cpui::Offscreen::new(598., 326., 1.)?;
        ctx.frame(&mut target, &mut view);
        click(&mut ctx, &mut target, &mut view, "写私信");
        panel_control(&ctx, "输入对方的 UID", false);
        ctx.input.text = "42".into();
        ctx.frame(&mut target, &mut view);
        panel_control(&ctx, "发送", true);
        click(&mut ctx, &mut target, &mut view, "输入私信内容");
        let draft = "一\n二\n三\n四\n五\n六";
        for (i, line) in draft.lines().enumerate() {
            if i != 0 {
                ctx.input.push_shortcut(Shortcut::new(cpui::Key::Enter));
                ctx.frame(&mut target, &mut view);
            }
            ctx.input.text = line.into();
            ctx.frame(&mut target, &mut view);
        }
        let check_draft = |view: &View| {
            assert_eq!(
                view.messages.composer.as_ref().and_then(|c| c.outgoing(1)),
                Some((42, draft))
            );
        };
        check_draft(&view);
        view.messages.reload();
        view.messages.tabs[0].load = Load::Failed("刷新失败");
        ctx.frame(&mut target, &mut view);
        for name in [
            "只看未读 (0)",
            "消息分类",
            "刷新",
            "重试",
            "42",
            draft,
            "发送",
            "取消",
        ] {
            panel_control(&ctx, name, false);
        }
        click(&mut ctx, &mut target, &mut view, "取消");
        assert!(view.confirming);
        view.messages.reload();
        view.messages.tabs[0].finish(Ok(session_page(MessageSessions::default(), vec![])));
        ctx.frame(&mut target, &mut view);
        assert!(view.confirming);
        panel_control(&ctx, "继续编辑", false);
        ctx.input.push_shortcut(Shortcut::new(cpui::Key::Escape));
        ctx.frame(&mut target, &mut view);
        assert!(view.confirming);
        check_draft(&view);
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut target, &mut view);
        assert!(!view.confirming);
        check_draft(&view);
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut target, &mut view);
        assert!(view.confirming);
        click(&mut ctx, &mut target, &mut view, "丢弃草稿");
        assert!(!view.confirming && view.messages.composer.is_none());
        Ok(())
    }

    #[test]
    fn minimum_panel_focuses_named_recipient_draft_and_cancels_empty_message() -> anyhow::Result<()>
    {
        let mut view = View::offline(true)?;
        let sessions = serde_json::from_value(
            json!({"session_list": [{"talker_id": 42, "account_info": {"name": "长昵称".repeat(30)}}]}),
        )?;
        view.messages.tabs[0].append(session_page(sessions, vec![]));
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(598., 326., 1.)?;
        ctx.frame(&mut target, &mut view);
        click(&mut ctx, &mut target, &mut view, "发消息");
        panel_control(&ctx, "UID 42", false);
        ctx.input.text = "你好".into();
        ctx.frame(&mut target, &mut view);
        assert_eq!(
            view.messages.composer.as_ref().and_then(|c| c.outgoing(1)),
            Some((42, "你好"))
        );
        for _ in 0..2 {
            ctx.input.push_shortcut(Shortcut::new(cpui::Key::Backspace));
            ctx.frame(&mut target, &mut view);
        }
        panel_control(&ctx, "发送", true);
        click(&mut ctx, &mut target, &mut view, "取消");
        assert!(!view.confirming && view.messages.composer.is_none());
        Ok(())
    }

    #[test]
    fn guest_login_opens_account_without_fetching_messages() -> anyhow::Result<()> {
        let mut view = View::offline(false)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(420., 360., 1.)?;
        ctx.frame(&mut target, &mut view);
        assert!(view.action.is_none());
        for key in [cpui::Key::Tab, cpui::Key::Enter] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut view);
        }
        assert_eq!(view.action, Some(Action::Account));
        Ok(())
    }

    #[test]
    fn brackets_step_between_tabs_but_not_while_editing_uid() -> anyhow::Result<()> {
        let mut view = View::offline(true)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(640., 540., 1.)?;
        ctx.frame(&mut target, &mut view);
        for (key, tab) in [
            ('[', Tab::Chat),
            (']', Tab::Reply),
            (']', Tab::At),
            (']', Tab::Like),
            (']', Tab::Like),
            ('[', Tab::At),
        ] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut view);
            assert!(view.messages.tab == tab);
        }
        view.messages.composer = Some(Composer::default());
        ctx.frame(&mut target, &mut view);
        for key in ['[', ']'] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut target, &mut view);
            assert!(view.messages.tab == Tab::At);
        }
        Ok(())
    }

    #[test]
    fn changing_width_and_filter_keeps_the_open_draft() -> anyhow::Result<()> {
        let mut view = View::offline(true)?;
        view.messages.composer = Some(Composer {
            uid: "2".into(),
            name: Some("收件人".into()),
            draft: "未发送".into(),
            ..Default::default()
        });
        let sessions = serde_json::from_value(json!({"session_list": [
            {"talker_id": 2, "unread_count": 123}, {"talker_id": 3}
        ]}))?;
        view.messages.tabs[0].append(session_page(sessions, vec![]));
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        for (width, unread_only) in [(360., false), (800., true)] {
            view.messages.tabs[0].unread_only = unread_only;
            let mut target = cpui::Offscreen::new(width, 600., 1.)?;
            ctx.frame(&mut target, &mut view);
            ctx.input.push_shortcut(Shortcut::new(']'));
            ctx.frame(&mut target, &mut view);
            assert!(view.messages.tab == Tab::Chat);
            assert_eq!(
                view.messages.composer.as_ref().and_then(|c| c.outgoing(1)),
                Some((2, "未发送"))
            );
        }
        Ok(())
    }

    #[test]
    fn unread_filter_tracks_unique_sessions_and_refresh_replaces_rows() -> serde_json::Result<()> {
        let mut inbox = Inbox::default();
        let sessions = serde_json::from_value(json!({"session_list": [
            {"talker_id": 1}, {"talker_id": 2, "unread_count": 5},
            {"talker_id": 2, "unread_count": 5}, {"talker_id": 3, "system_msg_type": 1}
        ]}))?;
        assert_eq!(missing_profiles(&sessions), [1, 2]);
        inbox.append(session_page(sessions, vec![]));
        assert_eq!(inbox.visible_row(0).and_then(|r| r.mid), Some(1));
        inbox.unread_only = true;
        assert_eq!(inbox.visible_row(0).and_then(|r| r.mid), Some(2));
        assert!(inbox.visible_row(1).is_none());
        inbox.reload();
        inbox.finish(Err(ApiError::InvalidResponse("private detail".into())));
        assert!(matches!(inbox.load, Load::Failed("消息加载失败")));
        assert_eq!(inbox.visible_row(0).map(|r| r.unread), Some(5));
        let refreshed = serde_json::from_value(json!({"session_list": [{"talker_id": 2}]}))?;
        inbox.finish(Ok(session_page(refreshed, vec![])));
        assert!(inbox.unread_only);
        assert!(inbox.visible_row(0).is_none());
        assert_eq!(inbox.rows.len(), 1);
        assert_eq!(inbox.rows[0].unread, 0);
        Ok(())
    }

    #[test]
    fn refresh_restarts_pagination_and_expired_login_clears_private_rows() -> serde_json::Result<()>
    {
        let mut inbox = Inbox::default();
        let page = || -> serde_json::Result<Page> {
            Ok(feed_page(
                MessageFeedKind::Reply,
                serde_json::from_value(json!({
                    "items": [{"id": 7}], "cursor": {"id": 5, "time": 123}
                }))?,
            ))
        };
        inbox.append(page()?);
        inbox.reload();
        assert!(inbox.next.is_none());
        inbox.finish(Ok(page()?));
        assert_eq!(inbox.next.map(|c| c.id), Some(5));
        assert_eq!(inbox.rows.len(), 1);
        inbox.finish(Err(ApiError::Bilibili {
            code: -101,
            message: "private detail".into(),
        }));
        assert!(inbox.rows.is_empty());
        assert!(inbox.next.is_none());
        assert!(matches!(inbox.load, Load::Failed("登录已失效，请重新登录")));
        Ok(())
    }

    #[test]
    fn account_change_drops_private_state_and_invalid_sends_are_rejected() {
        let mut composer = Composer {
            uid: "42".into(),
            draft: "  \n".into(),
            ..Composer::default()
        };
        assert_eq!(composer.outgoing(1), None);
        composer.draft = "  你好  ".into();
        assert_eq!(composer.outgoing(1), Some((42, "你好")));
        for invalid in ["", "0", "1", "+10", "-1", "18446744073709551616"] {
            composer.uid = invalid.into();
            assert_eq!(composer.outgoing(1), None);
        }
        let mut messages = Messages {
            account: Some(1),
            tab: Tab::Like,
            composer: Some(composer),
            ..Messages::default()
        };
        messages.tabs[0].append(session_page(MessageSessions::default(), vec![]));
        messages.reload();
        assert!(messages.composer.is_some());
        messages.sync_account(Some(2));
        assert!(messages.composer.is_none());
        assert!(messages.tab == Tab::Chat);
        assert!(matches!(messages.tabs[0].load, Load::Initial));
    }

    #[test]
    fn beijing_day_boundary() {
        assert_eq!(message_time(0, 57_600), "");
        assert_eq!(message_time(57_599, 57_600), "昨天");
        assert_eq!(message_time(57_600, 57_610), "00:00");
        assert_eq!(message_time(1, 172_800), "1月1日");
        assert_eq!(message_time(1, 31_536_000), "1970年1月1日");
    }
}

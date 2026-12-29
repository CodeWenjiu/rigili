use std::sync::Arc;

use cpui::{Color, Gradient, IconName, Response, Theme, Ui};
use rigili_bilibili::{ApiError, Client, Nav, SpaceProfile, api::space::SpaceVideoOrder};

use crate::{
    Action, Job, account::profile_avatar, covers::Covers, feed::Feed, library, mine, navigation,
    tooltip::Hint,
};

pub(crate) const SEARCH: &str = "搜索动态、投稿、合集";
const BACK_INSET: f32 = 12.;

#[derive(Default, Clone, Copy)]
pub(crate) struct ProfileScroll {
    list: Option<Response>,
    height: f32,
    hidden: f32,
}

impl ProfileScroll {
    pub(crate) fn height(&self) -> f32 {
        self.height
    }

    pub(crate) fn toolbar_back(&self, padding: f32) -> bool {
        self.hidden > padding + BACK_INSET
    }

    pub(crate) fn header<R>(
        &mut self,
        ui: &mut Ui<'_>,
        interactive: bool,
        padding: f32,
        gap: f32,
        render: impl FnOnce(&mut Ui<'_>) -> R,
    ) -> R {
        if interactive
            && let Some(list) = self.list
            && let Some(metrics) = ui.scroll_metrics(&list)
        {
            self.hidden = metrics.offset.min(self.height);
        }
        let (result, profile) = ui
            .column()
            .w_fill()
            .mt(-self.hidden)
            .pt(padding)
            .gap(gap)
            .children_with_response(render);
        let height = profile.rect().h;
        if height != self.height || height == 0. {
            if height > 0. {
                self.height = height;
                self.hidden = self.hidden.min(height);
            }
            ui.request_repaint();
        }
        result
    }

    pub(crate) fn list<K: std::hash::Hash>(
        &mut self,
        ui: &mut Ui<'_>,
        count: usize,
        estimate: f32,
        key: impl Fn(usize) -> K,
        mut render: impl FnMut(&mut Ui<'_>, usize),
    ) -> Response {
        // The spacer scrolls inside a constant viewport, so the header and cards move only once.
        let height = self.height.max(1.);
        let list = ui
            .list(count + 1)
            .style(cpui::Style::column().fill().pt(self.hidden - height))
            .estimated_row_height(estimate)
            .row_key(|row| row.checked_sub(1).map(&key))
            .show(|ui, row| match row.checked_sub(1) {
                Some(index) => render(ui, index),
                None => ui.column().w_fill().h(height).children(|_| {}),
            });
        self.list = Some(list);
        list
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Tab {
    Dynamics,
    Videos,
    Collections,
}

impl Tab {
    pub(crate) fn ui(self, ui: &mut Ui<'_>) -> Option<Self> {
        let tabs = [
            (Self::Dynamics, "动态"),
            (Self::Videos, "投稿"),
            (Self::Collections, "合集和系列"),
        ];
        ui.column().pt(3).gap(0).children(|ui| {
            let next = mine::tabs(ui, &tabs, &self, true);
            ui.separator();
            next.filter(|tab| *tab != self)
        })
    }
}

pub(crate) fn order(ui: &mut Ui<'_>, feed: &Feed, total: Option<u64>) -> Option<Action> {
    let choices = [
        (SpaceVideoOrder::Latest, "最新发布"),
        (SpaceVideoOrder::Plays, "最多播放"),
    ];
    ui.row().items_center().gap(8).children(|ui| {
        let next = mine::tabs(ui, &choices, &feed.space_order(), false);
        if let Some(total) = total.filter(|&count| count > 0) {
            ui.text(format_args!("共 {total} 个投稿")).muted();
        }
        next.and_then(|order| library::filtered_feed(feed, feed.keyword(), order))
            .map(Action::Browse)
    })
}

pub(crate) struct Header<'a> {
    pub(crate) mid: u64,
    pub(crate) account: Option<u64>,
    pub(crate) viewer: Option<&'a Nav>,
    pub(crate) toolbar_back: bool,
}

#[derive(Default)]
pub(crate) struct Profile {
    info: Option<SpaceProfile>,
    loading: Option<Job<Result<SpaceProfile, ApiError>>>,
    error: Option<&'static str>,
    pub(crate) confirming: bool,
    saving: Option<Job<Result<bool, ApiError>>>,
    pub(crate) followed: Option<bool>,
}

impl Profile {
    #[cfg(test)]
    pub(crate) fn fixture(info: SpaceProfile) -> Self {
        Self {
            info: Some(info),
            ..Self::default()
        }
    }

    pub(crate) fn reload(&mut self) {
        if self.saving.is_none() {
            *self = Self::default();
        }
    }

    fn poll(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, mid: u64) {
        if let Some(result) = self.loading.as_mut().and_then(Job::poll) {
            self.loading = None;
            match result {
                Ok(info) => self.info = Some(info),
                Err(error) => self.error = Some(library::failure(error)),
            }
        }
        if self.info.is_none() && self.loading.is_none() && self.error.is_none() {
            let client = client.clone();
            self.loading = Some(Job::new(ui, async move {
                let mut info = client.space_profile(mid).await?;
                if info.user.mid != 0 && info.user.mid != mid {
                    return Err(ApiError::InvalidResponse("空间用户不匹配".into()));
                }
                info.viewer = info
                    .viewer
                    .filter(|status| status.mid == 0 || status.mid == mid);
                Ok(info)
            }));
        }
        if let Some(result) = self.saving.as_mut().and_then(Job::poll) {
            self.saving = None;
            match result {
                Ok(follow) => {
                    self.followed = Some(follow);
                    if let Some(stats) = self.info.as_mut().and_then(|info| info.relation.as_mut())
                    {
                        stats.follower = if follow {
                            stats.follower.saturating_add(1)
                        } else {
                            stats.follower.saturating_sub(1)
                        };
                    }
                    ui.toast(if follow {
                        "已关注"
                    } else {
                        "已取消关注"
                    })
                    .success();
                }
                Err(error) => {
                    ui.toast(library::failure(error)).danger();
                }
            }
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
        header: Header<'_>,
    ) -> Option<Action> {
        let Header {
            mid,
            account,
            viewer,
            toolbar_back,
        } = header;
        self.poll(ui, client, mid);
        let seed = viewer.filter(|user| account == Some(mid) && user.mid == mid);
        let info = self.info.as_ref();
        let identity = Identity::new(info, seed, self.loading.is_some());
        let (width, height) = ui.window_size();
        let t = ui.theme();
        let short = height < 620.;
        let compact = short || width < 900. * t.text_scale;
        let visitor = account != Some(mid) && mid != 0;
        let stacked = width < (if visitor { 700. } else { 580. }) * t.text_scale;
        let banner_height = if short {
            72.
        } else if compact {
            94.
        } else {
            132.
        };
        let avatar = if compact { 52. } else { 72. };
        let inset = if compact { 8. } else { 16. };
        let photo = info.map_or("", |info| info.user.top_photo.trim());
        let mut action = None;
        let mut retry = false;
        let mut intent = None;
        let mut controls = |ui: &mut Ui<'_>| {
            ui.row()
                .items_center()
                .pt(if compact { 0 } else { 12 })
                .gap(if compact { 12 } else { 24 })
                .children(|ui| {
                    stats(ui, info, compact);
                    if visitor {
                        intent = self.actions(ui, account.is_some());
                    }
                });
        };
        ui.stack().w_fill().children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                if banner(ui, covers, photo, banner_height, toolbar_back) {
                    action = Some(Action::CloseSpace);
                }
                ui.row()
                    .w_fill()
                    .pl(avatar + 8. + inset * 2.)
                    .pr(inset)
                    .gap(inset)
                    .children(|ui| {
                        identity.ui(ui, compact);
                        if !stacked {
                            controls(ui);
                        }
                    });
            });
            ui.column()
                .self_start()
                .justify_self_start()
                .pt(banner_height - 24.)
                .pl(inset)
                .children(|ui| {
                    ui.column()
                        .p(4)
                        .rounded_full()
                        .bg(t.background)
                        .children(|ui| {
                            profile_avatar(ui, covers, identity.name, identity.face, avatar);
                        });
                });
        });
        if stacked {
            ui.row().w_fill().justify_end().px(inset).children(controls);
        }
        match intent {
            Some(Intent::Login) => action = Some(Action::Account),
            Some(Intent::Message) => action = Some(Action::Compose(mid, identity.name.to_owned())),
            Some(Intent::Retry) => retry = true,
            Some(Intent::Confirm(confirm)) => {
                self.confirming = confirm;
                ui.request_repaint();
            }
            Some(Intent::Follow(follow)) => {
                let client = client.clone();
                self.saving = Some(Job::new(ui, async move {
                    client.modify_relation(mid, follow).await.map(|()| follow)
                }));
                self.confirming = false;
                ui.request_repaint();
            }
            None => {}
        }
        if let Some(error) = self.error {
            retry |= ui.row().gap(12).items_center().children(|ui| {
                ui.text(error).muted();
                ui.button("重试").small().outline().clicked()
            });
        }
        if retry {
            self.reload();
            ui.request_repaint();
        }
        action
    }

    fn actions(&self, ui: &mut Ui<'_>, signed_in: bool) -> Option<Intent> {
        let info = self.info.as_ref();
        let followed = self
            .followed
            .unwrap_or_else(|| info.is_some_and(SpaceProfile::followed));
        let unknown = signed_in && info.is_some_and(|p| p.viewer.is_none());
        let t = ui.theme();
        let theme = Theme {
            control_height: 24. * t.text_scale,
            accent_foreground: Color::hex(0xffffff),
            spacing: 4.,
            ..t
        };
        ui.with_theme(theme, |ui| {
            ui.row().gap(8).items_center().children(|ui| {
                if self.confirming {
                    let label = if followed {
                        "确认取消关注"
                    } else {
                        "确认关注"
                    };
                    if ui.key("confirm-follow", |ui| ui.button(label).primary().clicked()) {
                        return Some(Intent::Follow(!followed));
                    }
                    if ui.button("取消").ghost().clicked() {
                        return Some(Intent::Confirm(false));
                    }
                    return None;
                }
                let busy = self.saving.is_some();
                let button = if unknown {
                    ui.button("重试关注状态").ghost()
                } else if followed {
                    ui.button("已关注").icon(IconName::Check).w(84)
                } else {
                    ui.button("关注").icon(IconName::Plus).w(84).primary()
                };
                let button = button
                    .loading(busy)
                    .disabled(busy || (signed_in && info.is_none()))
                    .response();
                if followed && !unknown {
                    button.hint(ui, "取消关注");
                }
                if button.clicked() {
                    if !signed_in {
                        return Some(Intent::Login);
                    }
                    if unknown {
                        return Some(Intent::Retry);
                    }
                    return Some(Intent::Confirm(true));
                }
                ui.with_theme(
                    Theme {
                        foreground: t.accent,
                        border_strong: t.accent,
                        ..theme
                    },
                    |ui| ui.button("发消息").outline().clicked(),
                )
                .then_some(if signed_in {
                    Intent::Message
                } else {
                    Intent::Login
                })
            })
        })
    }
}

enum Intent {
    Confirm(bool),
    Follow(bool),
    Login,
    Message,
    Retry,
}

fn banner(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    url: &str,
    height: f32,
    toolbar_back: bool,
) -> bool {
    let t = ui.theme();
    let width = ui.window_size().0;
    let width = width - navigation::rail_width(width) - 2. * navigation::inset(width);
    let background = Gradient::linear(120., t.accent.alpha(0.32), t.background);
    ui.stack()
        .w_fill()
        .h(height)
        .rounded(10)
        .overflow_hidden()
        .bg_gradient(background)
        .children(|ui| {
            if let Some(photo) = covers.banner(ui, url) {
                let (w, h) = photo.size();
                let scale = (width / w as f32).max(height / h as f32);
                let (w, h) = (w as f32 * scale, h as f32 * scale);
                ui.column()
                    .self_start()
                    .justify_self_start()
                    .size(w, h)
                    .translate((width - w) / 2., (height - h) / 2.)
                    .children(|ui| {
                        ui.image(&photo).size(w, h);
                    });
            }
            if toolbar_back {
                return false;
            }
            ui.column()
                .self_start()
                .justify_self_start()
                .p(BACK_INSET)
                .children(|ui| {
                    ui.column()
                        .size(32, 32)
                        .rounded(12)
                        .bg_surface()
                        .center()
                        .children(|ui| {
                            crate::tooltip::icon(ui, "返回", IconName::ChevronLeft).clicked()
                        })
                })
        })
}

struct Identity<'a> {
    name: &'a str,
    face: &'a str,
    sign: &'a str,
    level: Option<u32>,
    vip: Option<&'a str>,
    official: Option<&'a str>,
}

impl<'a> Identity<'a> {
    fn new(info: Option<&'a SpaceProfile>, seed: Option<&'a Nav>, loading: bool) -> Self {
        let user = info.map(|info| &info.user);
        Self {
            name: user
                .map(|u| u.name.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| seed.map(|u| u.uname.as_str()))
                .unwrap_or("个人空间"),
            face: user
                .map(|u| u.face.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| seed.map(|u| u.face.as_str()))
                .unwrap_or_default(),
            sign: user
                .map(|u| u.sign.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(if loading {
                    "正在加载…"
                } else {
                    "暂无简介"
                }),
            level: user
                .map(|u| u.level)
                .filter(|&level| level > 0)
                .or_else(|| seed.and_then(Nav::level)),
            vip: info
                .and_then(SpaceProfile::vip_label)
                .or_else(|| seed.and_then(Nav::vip_label)),
            official: info.and_then(SpaceProfile::official_title),
        }
    }

    fn ui(&self, ui: &mut Ui<'_>, compact: bool) {
        let t = ui.theme();
        let ((name, sign), profile) = ui
            .column()
            .w_fill()
            .min_w(0)
            .pt(if compact { 0 } else { 8 })
            .gap(4)
            .children_with_response(|ui| {
                let name = ui.row().w_fill().items_center().gap(8).children(|ui| {
                    let name = ui
                        .text(self.name)
                        .text_size(if compact { 16 } else { 18 })
                        .line_height(26)
                        .font_medium()
                        .truncate()
                        .response();
                    if let Some(level) = self.level {
                        mine::badge(ui, &format!("LV{level}"), t.accent.alpha(0.15), t.accent);
                    }
                    if let Some(vip) = self.vip {
                        mine::badge(ui, vip, t.accent, Color::hex(0xffffff));
                    }
                    if !compact && let Some(title) = self.official {
                        let (_, badge) = ui
                            .column()
                            .max_w(220)
                            .bg(t.muted)
                            .rounded(4)
                            .px(8)
                            .py(4)
                            .children_with_response(|ui| {
                                ui.text(title)
                                    .text_size(12)
                                    .line_height(20)
                                    .muted()
                                    .truncate();
                            });
                        badge.hint(ui, title);
                    }
                    name
                });
                let sign = ui
                    .text(self.sign)
                    .w_fill()
                    .line_height(18)
                    .muted()
                    .truncate()
                    .response();
                (name, sign)
            });
        name.hint_for(ui, &profile, self.name);
        sign.hint_for(ui, &profile, self.sign);
    }
}

fn stats(ui: &mut Ui<'_>, info: Option<&SpaceProfile>, compact: bool) {
    ui.row().gap(if compact { 12 } else { 32 }).children(|ui| {
        mine::stat(ui, "关注数", info.and_then(SpaceProfile::following), None);
        mine::stat(ui, "粉丝数", info.and_then(SpaceProfile::follower), None);
        mine::stat(ui, "获赞数", info.and_then(SpaceProfile::likes), None);
    });
}

use std::sync::Arc;

use cpui::{Bitmap, Color, CursorIcon, Theme, Ui};
use rigili_bilibili::{ApiError, Client, Nav, NavStat};

use crate::{
    Action, Covers, Library, Target,
    account::balance,
    feed::{Feed, Folder, format_count},
    navigation::{choice_menu, direction, inset, step},
    request::ApiAction,
    tooltip::Hint,
};

const TABS: &[(Feed, &str)] = &[
    (Feed::History, "历史记录"),
    (Feed::Offline, "离线缓存"),
    (Feed::FAVORITES, "我的收藏"),
    (Feed::WatchLater, "稍后再看"),
];

const FAVORITES: &[(Feed, &str)] = &[
    (Feed::FAVORITES, "默认收藏夹"),
    (Feed::Folders, "我创建的收藏夹"),
    (Feed::CollectedFolders, "我的收藏与订阅"),
    (Feed::FollowedBangumi, "我的追番"),
    (Feed::FollowedCinema, "我的追剧"),
];

fn favorite_tab(feed: &Feed) -> Option<Feed> {
    match feed {
        Feed::Folder(Folder::Default, _) => Some(Feed::FAVORITES),
        Feed::Folder(Folder::UgcSeason { .. }, _) => Some(Feed::CollectedFolders),
        Feed::Folder(Folder::Named { collected, .. }, _) => Some(if *collected {
            Feed::CollectedFolders
        } else {
            Feed::Folders
        }),
        Feed::Folders | Feed::CollectedFolders | Feed::FollowedBangumi | Feed::FollowedCinema => {
            Some(feed.clone())
        }
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct Mine {
    uid: Option<u64>,
    open: bool,
    expired: bool,
    profile: Option<Nav>,
    loading: ApiAction<Nav>,
    stats: Option<NavStat>,
    counting: ApiAction<NavStat>,
    face: Option<Bitmap>,
}

impl Mine {
    pub(crate) fn uid(&self) -> Option<u64> {
        self.uid.filter(|_| !self.expired)
    }

    pub(crate) fn profile(&self) -> Option<&Nav> {
        self.profile
            .as_ref()
            .filter(|nav| Some(nav.mid) == self.uid())
    }

    pub(crate) fn sync(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
        open: bool,
    ) {
        let uid = client.account_uid().ok().filter(|&id| id != 0);
        let changed = self.uid != uid;
        if changed {
            *self = Self {
                uid,
                ..Self::default()
            };
        }
        if uid.is_none() {
            return;
        }
        let entering = open && !self.open;
        self.open = open;
        if changed || entering {
            self.load(ui, client, false);
        }
        if let Some(profile) = self.loading.poll() {
            self.accept_profile(profile);
        }
        if let Some(Ok(stats)) = self.counting.poll() {
            self.stats = Some(stats);
        }
        self.face = self
            .profile
            .as_ref()
            .and_then(|nav| covers.profile(ui, nav.face.trim(), 64.));
    }

    fn accept_profile(&mut self, result: Result<Nav, ApiError>) {
        match result {
            Ok(nav) if nav.is_login && Some(nav.mid) == self.uid => {
                self.expired = false;
                self.profile = Some(nav);
            }
            Err(error) if !error.is_login_required() => {}
            _ => {
                self.expired = true;
                self.profile = None;
                self.stats = None;
                self.counting.cancel();
                self.face = None;
            }
        }
    }

    pub(crate) fn refresh(&mut self, ui: &Ui<'_>, client: &Arc<Client>) {
        self.load(ui, client, true);
    }

    fn load(&mut self, ui: &Ui<'_>, client: &Arc<Client>, refresh: bool) {
        if self.uid.is_none() {
            return;
        }
        if refresh || self.profile.is_none() {
            self.loading
                .request(ui, client, |client| async move { client.nav().await });
        }
        if self.open && (refresh || self.stats.is_none()) {
            self.counting
                .request(ui, client, |client| async move { client.nav_stat().await });
        }
    }

    pub(crate) fn avatar(&self, ui: &mut Ui<'_>, size: f32) {
        let name = self.profile.as_ref().map_or("我", |nav| &nav.uname);
        let avatar = ui.avatar(name).size(size);
        if let Some(face) = &self.face {
            avatar.image(face);
        }
    }

    pub(crate) fn header(
        &self,
        ui: &mut Ui<'_>,
        feed: &Feed,
        library: &mut Library,
    ) -> Option<Action> {
        let uid = self.uid()?;
        let (width, height) = ui.window_size();
        let compact = height < 620. || width < 900. * ui.theme().text_scale;
        let pad = inset(width);
        let favorite = favorite_tab(feed);
        let current = if favorite.is_some() {
            &Feed::FAVORITES
        } else {
            feed
        };
        ui.column()
            .w_fill()
            .px(pad)
            .pt(if compact { 10. } else { pad })
            .gap(if compact { 8 } else { 12 })
            .children(|ui| {
                let profile = self.profile_card(ui, uid, matches!(feed, Feed::Following), compact);
                let primary = ui
                    .column()
                    .gap(0)
                    .pt(if compact { 0 } else { 4 })
                    .children(|ui| {
                        let next = tabs(ui, TABS, current, true)
                            .filter(|tab| tab != current || *tab == Feed::History);
                        ui.separator();
                        next
                    });
                let secondary =
                    favorite.and_then(|current| favorite_tabs(ui, library, feed, &current));
                profile.or_else(|| primary.or(secondary).map(Action::Browse))
            })
    }

    fn profile_card(
        &self,
        ui: &mut Ui<'_>,
        uid: u64,
        following: bool,
        compact: bool,
    ) -> Option<Action> {
        let t = ui.theme();
        let pad = if compact { 12 } else { 20 };
        let narrow = ui.window_size().0 < 900. * t.text_scale;
        ui.row()
            .w_fill()
            .items_center()
            .rounded(10)
            .bg(t.muted.alpha(0.4))
            .p(pad)
            .gap(pad)
            .children(|ui| {
                self.avatar(ui, if compact { 48. } else { 64. });
                let mut action = None;
                ui.column()
                    .w_fill()
                    .min_w(0)
                    .gap(if compact { 2 } else { 8 })
                    .children(|ui| {
                        if let Some(nav) = &self.profile {
                            identity(ui, nav, narrow);
                        } else if self.loading.is_pending() {
                            ui.skeleton().size(150, 20).rounded(4).children(|_| {});
                            ui.skeleton().size(110, 14).rounded(4).children(|_| {});
                        } else {
                            ui.row().items_center().gap(6).children(|ui| {
                                ui.text("资料加载失败").muted();
                                if ui.button("重试").small().ghost().clicked() {
                                    action = Some(Action::Reload);
                                }
                                if ui.button("账号管理").small().ghost().clicked() {
                                    action = Some(Action::Account);
                                }
                            });
                        }
                    });
                let stats = self.stats.as_ref();
                ui.row()
                    .gap(if narrow { 10 } else { 24 })
                    .items_center()
                    .children(|ui| {
                        if !narrow {
                            stat(ui, "动态", stats.map(|s| s.dynamic_count), None);
                        }
                        if stat(ui, "关注", stats.map(|s| s.following), Some(following)) {
                            action = Some(Action::Browse(Feed::Following));
                        }
                        stat(ui, "粉丝", stats.map(|s| s.follower), None);
                    });
                if ui.with_theme(
                    Theme {
                        foreground: t.muted_foreground,
                        spacing: 1.,
                        ..t
                    },
                    |ui| ui.button("个人空间 >").ghost().clicked(),
                ) {
                    action = Some(Action::Open(Target::Space(uid)));
                }
                action
            })
    }

    #[cfg(test)]
    pub(crate) fn fixture(uid: u64) -> serde_json::Result<Self> {
        Self::fixture_with_face(uid, "")
    }

    #[cfg(test)]
    pub(crate) fn fixture_with_face(uid: u64, face: &str) -> serde_json::Result<Self> {
        Ok(Self {
            uid: Some(uid),
            open: true,
            profile: Some(serde_json::from_value(serde_json::json!({
                "isLogin": true, "mid": uid, "uname": "测试用户_example", "face": face, "money": 1.7,
                "wallet": {"bcoin_balance": 0.0}, "level_info": {"current_level": 6},
                "vip": {"status": 1, "label": {"text": "年度大会员"}}
            }))?),
            stats: Some(NavStat {
                dynamic_count: 120,
                following: 1024,
                follower: 256,
            }),
            ..Self::default()
        })
    }
}

fn identity(ui: &mut Ui<'_>, nav: &Nav, narrow: bool) {
    let theme = ui.theme();
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text(&nav.uname)
            .text_size(if narrow { 16 } else { 18 })
            .line_height(26)
            .truncate();
        if let Some(level) = nav.level() {
            badge(
                ui,
                &format!("LV{level}"),
                theme.accent.alpha(0.15),
                theme.accent,
            );
        }
        if !narrow && let Some(label) = nav.vip_label() {
            badge(ui, label, theme.accent, Color::hex(0xffffff));
        }
    });
    let bcoins = nav
        .wallet
        .as_ref()
        .map_or_else(|| "—".into(), |w| balance(w.bcoin_balance));
    ui.text(format_args!("B币: {bcoins}　硬币: {}", balance(nav.money)))
        .text_size(12)
        .line_height(18)
        .muted()
        .truncate();
}

pub(crate) fn badge(ui: &mut Ui<'_>, label: &str, bg: Color, fg: Color) {
    let minimum = 16.
        + if label.is_ascii() {
            22.
        } else {
            12. * label.chars().count().min(8) as f32
        } * ui.theme().text_scale;
    let (_, badge) = ui
        .row()
        .min_w(minimum)
        .bg(bg)
        .rounded(4)
        .px(8)
        .py(4)
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(12)
                .line_height(20)
                .text_color(fg)
                .truncate();
        });
    badge.hint(ui, label);
}

pub(crate) fn stat(ui: &mut Ui<'_>, label: &str, value: Option<u64>, link: Option<bool>) -> bool {
    let t = ui.theme();
    let selected = link == Some(true);
    let (clicked, response) = ui
        .column()
        .items_center()
        .gap(4)
        .children_with_response(|ui| {
            ui.text(value.map_or_else(|| "—".into(), format_count))
                .text_size(18)
                .line_height(26)
                .text_color(if selected { t.accent } else { t.foreground });
            if link.is_some() {
                let theme = Theme {
                    foreground: if selected {
                        t.accent
                    } else {
                        t.muted_foreground
                    },
                    control_height: 18. * t.text_scale,
                    spacing: 2.,
                    ..t.with_font_size(12)
                };
                ui.with_theme(theme, |ui| {
                    ui.button(label).ghost().aria_label("我的关注").clicked()
                })
            } else {
                ui.text(label).text_size(12).line_height(18).muted();
                false
            }
        });
    if link.is_none() {
        return false;
    }
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    clicked || response.clicked()
}

fn favorite_tabs(
    ui: &mut Ui<'_>,
    library: &mut Library,
    feed: &Feed,
    current: &Feed,
) -> Option<Feed> {
    let manage = matches!(feed, Feed::Folders);
    let threshold = if manage { 840. } else { 640. };
    ui.row().w_fill().items_center().gap(8).children(|ui| {
        let next = if ui.window_size().0 < threshold * ui.theme().text_scale {
            choice_menu(ui, "收藏分类", FAVORITES, current)
                .or_else(|| step(FAVORITES, current, direction(ui, true)))
        } else {
            tabs(ui, FAVORITES, current, false)
        };
        if manage {
            ui.spacer();
            library.folder_actions(ui);
        }
        next.filter(|tab| {
            tab != current
                || matches!(
                    feed,
                    Feed::Folder(Folder::Named { .. } | Folder::UgcSeason { .. }, _)
                )
        })
    })
}

pub(crate) fn tabs<T: Clone + PartialEq>(
    ui: &mut Ui<'_>,
    tabs: &[(T, &str)],
    current: &T,
    primary: bool,
) -> Option<T> {
    let mut next = step(tabs, current, direction(ui, !primary));
    ui.row().gap(if primary { 16 } else { 8 }).children(|ui| {
        for (tab, label) in tabs {
            let selected = tab == current;
            ui.column().gap(3).items_center().children(|ui| {
                if text_button(ui, label, selected) {
                    next = Some(tab.clone());
                }
                if primary {
                    let accent = ui.theme().accent;
                    ui.column()
                        .size(24, 2)
                        .rounded_full()
                        .when(selected, |bar| bar.bg(accent))
                        .children(|_| {});
                }
            });
        }
    });
    next
}

fn text_button(ui: &mut Ui<'_>, label: &str, selected: bool) -> bool {
    let t = ui.theme();
    let theme = Theme {
        foreground: if selected {
            t.accent
        } else {
            t.muted_foreground
        },
        control_height: 26. * t.text_scale,
        spacing: 4.5,
        ..t
    };
    ui.with_theme(theme, |ui| ui.button(label).ghost().clicked())
}

pub(crate) fn login_prompt(ui: &mut Ui<'_>) -> Option<Action> {
    ui.column().fill().center().gap(12).children(|ui| {
        ui.heading("未登录");
        ui.text("登录后查看历史记录、收藏和稍后再看").muted();
        ui.button("扫码登录")
            .primary()
            .clicked()
            .then_some(Action::Account)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_profile_cannot_show_another_accounts_details() -> serde_json::Result<()> {
        let mut mine = Mine::fixture(42)?;
        let (send_stats, counting) = ApiAction::controlled();
        mine.counting = counting;
        mine.accept_profile(Err(ApiError::InvalidResponse("暂时无法刷新".into())));
        assert_eq!(mine.profile().map(|profile| profile.mid), Some(42));
        assert!(mine.stats.is_some() && mine.counting.is_pending());
        mine.accept_profile(Ok(Nav {
            mid: 9,
            is_login: true,
            ..Nav::default()
        }));
        assert!(mine.uid().is_none());
        assert!(mine.profile.is_none() && mine.stats.is_none());
        assert!(send_stats.send(Ok(NavStat::default())).is_err());
        mine.accept_profile(Ok(Nav {
            mid: 42,
            is_login: true,
            ..Nav::default()
        }));
        assert_eq!(mine.uid(), Some(42));
        mine.accept_profile(Ok(Nav::default()));
        assert!(mine.uid().is_none());
        Ok(())
    }

    #[test]
    fn favorite_search_keeps_its_parent_tab() {
        for (folder, tab) in [
            (Folder::Default, Feed::FAVORITES),
            (
                Folder::UgcSeason {
                    id: 7,
                    title: "合集".into(),
                },
                Feed::CollectedFolders,
            ),
            (
                Folder::Named {
                    id: 7,
                    title: "自建".into(),
                    collected: false,
                },
                Feed::Folders,
            ),
            (
                Folder::Named {
                    id: 9,
                    title: "订阅".into(),
                    collected: true,
                },
                Feed::CollectedFolders,
            ),
        ] {
            assert_eq!(
                favorite_tab(&Feed::Folder(folder, "关键词".into())),
                Some(tab)
            );
        }
        assert_eq!(favorite_tab(&Feed::History), None);
        assert_eq!(step(TABS, &Feed::History, 1), Some(Feed::Offline));
        assert_eq!(step(TABS, &Feed::WatchLater, 1), None);
    }
}

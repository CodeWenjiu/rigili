use std::{collections::BTreeMap, sync::Arc};

use cpui::{Color, CursorIcon, IconName, Response, Theme, Ui};
use rigili_bilibili::{Client, SearchAll, SearchUser, SpaceVideos};

use crate::{
    Action, Covers, Target,
    account::profile_avatar,
    feed::{self, Card, CardRow, Feed},
    request::{ApiAction, Load, Resource},
    tooltip::Hint,
};

#[derive(Default)]
pub(crate) struct Summary {
    results: Resource<String, Results>,
    saving: ApiAction<(u64, bool)>,
}

struct Results {
    counts: BTreeMap<String, u64>,
    feature: Option<Feature>,
}

impl Results {
    fn new(all: SearchAll, account: Option<u64>) -> Self {
        Self {
            counts: all
                .pageinfo
                .into_iter()
                .map(|(key, page)| (key, page.num_results))
                .collect(),
            feature: all
                .users
                .into_iter()
                .find_map(|user| Feature::new(user, account)),
        }
    }
}

pub(crate) struct Feature {
    pub(crate) mid: u64,
    pub(crate) owner: Card,
    pub(crate) uploads: Vec<Card>,
    latest: Load<SpaceVideos>,
    follow: Follow,
}

enum Follow {
    Guest,
    Own,
    Status(Load<bool>),
    Saving(bool),
}

impl Summary {
    fn results(&self, query: &str) -> Option<&Results> {
        self.results
            .value()
            .filter(|_| self.results.key().is_some_and(|key| key == query))
    }

    pub(crate) fn count(&self, query: &str, key: &str) -> Option<u64> {
        self.results(query)?
            .counts
            .get(key)
            .copied()
            .filter(|n| *n > 0)
    }

    pub(crate) fn feature(&self, feed: &Feed) -> Option<&Feature> {
        let Feed::Search(query, feed::SearchTab::All, _) = feed else {
            return None;
        };
        self.results(query)?.feature.as_ref()
    }

    fn feature_mut(&mut self) -> Option<&mut Feature> {
        let Load::Ready(results) = self.results.state_mut() else {
            return None;
        };
        results.feature.as_mut()
    }

    pub(crate) fn reload(&mut self) {
        self.results.invalidate();
    }

    pub(crate) fn update(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, feed: Option<&Feed>) {
        if let Some(Feed::Search(query, feed::SearchTab::All, _)) = feed {
            self.results
                .load(ui, client, query, |api, keyword| async move {
                    let all = api.search_all(&keyword).await?;
                    Ok(Results::new(
                        all,
                        api.account_uid().ok().filter(|uid| *uid != 0),
                    ))
                });
        } else {
            self.results.state_mut().poll();
        }
        if let Some(feature) = self.feature_mut() {
            feature.update(ui, client);
        }
        if let Some(result) = self.saving.poll() {
            match result {
                Ok((mid, value)) => {
                    if let Some(feature) = self.feature_mut().filter(|f| f.mid == mid) {
                        feature.follow = Follow::Status(Load::Ready(value));
                    }
                    ui.toast(if value {
                        "已关注"
                    } else {
                        "已取消关注"
                    })
                    .success();
                }
                Err(error) => {
                    if let Some(feature) = self.feature_mut()
                        && let Follow::Saving(previous) = feature.follow
                    {
                        feature.follow = Follow::Status(Load::Ready(previous));
                    }
                    ui.toast(crate::library::failure(&error)).danger();
                }
            }
        }
    }

    pub(crate) fn toggle(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, mid: u64) {
        let busy = self.saving.is_pending();
        let Some(feature) = self.feature_mut().filter(|f| f.mid == mid) else {
            return;
        };
        match feature.follow {
            Follow::Status(Load::Failed(_)) => {
                feature.follow = Follow::Status(Load::Idle);
                ui.request_repaint();
            }
            Follow::Status(Load::Ready(followed)) if !busy => {
                feature.follow = Follow::Saving(followed);
                self.saving.request(ui, client, |client| async move {
                    client.modify_relation(mid, !followed).await?;
                    Ok((mid, !followed))
                });
            }
            _ => {}
        }
    }
}

impl Feature {
    fn new(mut user: SearchUser, account: Option<u64>) -> Option<Self> {
        let mid = user.mid;
        let uploads = feed::embedded_uploads(&mut user);
        Some(Self {
            mid,
            owner: feed::user_card(user)?,
            uploads,
            latest: Load::Idle,
            follow: match account {
                None => Follow::Guest,
                Some(uid) if uid == mid => Follow::Own,
                Some(_) => Follow::Status(Load::Idle),
            },
        })
    }

    fn update(&mut self, ui: &Ui<'_>, client: &Arc<Client>) {
        let mid = self.mid;
        if let Load::Ready(videos) = self.latest.load(ui, client, |api| async move {
            api.space_preview_videos(mid).await
        }) && !videos.list.vlist.is_empty()
        {
            self.uploads = feed::latest_uploads(
                mid,
                std::mem::take(videos),
                std::mem::take(&mut self.uploads),
            );
        }
        if let Follow::Status(status) = &mut self.follow {
            status.load(ui, client, |api| async move {
                let statuses = api.relation_statuses(&[mid]).await?;
                Ok(statuses.get(&mid).is_some_and(|s| s.is_followed()))
            });
        }
    }

    pub(crate) fn profile(&self, ui: &mut Ui<'_>, covers: &mut Covers) -> Option<Action> {
        let t = ui.theme();
        ui.row()
            .w_fill()
            .h(64)
            .items_center()
            .gap(12)
            .children(|ui| {
                let (description, response) = ui
                    .row()
                    .w_fill()
                    .min_w(0)
                    .items_center()
                    .gap(12)
                    .children_with_response(|ui| user(ui, covers, &self.owner, true));
                if let Some((label, text)) = description {
                    label.hint_for(ui, &response, text);
                }
                pointer(ui, &response);
                if response.clicked() || response.middle_clicked() {
                    return Some(Action::Open(Target::Space(self.mid)));
                }
                if matches!(self.follow, Follow::Own) {
                    return None;
                }
                let theme = Theme {
                    control_height: 24. * t.text_scale,
                    accent_foreground: Color::hex(0xffffff),
                    spacing: 4.,
                    ..t
                };
                ui.with_theme(theme, |ui| {
                    let followed = matches!(
                        self.follow,
                        Follow::Status(Load::Ready(true)) | Follow::Saving(true)
                    );
                    let button = if matches!(self.follow, Follow::Status(Load::Failed(_))) {
                        ui.button("重试关注状态").ghost()
                    } else if followed {
                        ui.button("已关注").icon(IconName::Check).w(84)
                    } else {
                        ui.button("关注").icon(IconName::Plus).w(84).primary()
                    };
                    let busy = matches!(
                        self.follow,
                        Follow::Status(Load::Idle | Load::Pending(_)) | Follow::Saving(_)
                    );
                    let button = button.loading(busy).disabled(busy).response();
                    if followed {
                        button.hint(ui, "取消关注");
                    }
                    button
                        .clicked()
                        .then_some(if matches!(self.follow, Follow::Guest) {
                            Action::Account
                        } else {
                            Action::SearchFollow(self.mid)
                        })
                })
            })
    }

    pub(crate) fn more(&self, ui: &mut Ui<'_>) -> Option<Action> {
        let t = ui.theme();
        ui.row().w_fill().h(24).center().children(|ui| {
            ui.with_theme(
                Theme {
                    foreground: t.accent,
                    control_height: 28.,
                    ..t
                },
                |ui| {
                    ui.button("查看TA的所有稿件")
                        .ghost()
                        .icon_end(IconName::ChevronRight)
                        .clicked()
                        .then_some(Action::Open(Target::Space(self.mid)))
                },
            )
        })
    }
}

fn user<'a>(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    card: &'a Card,
    featured: bool,
) -> Option<(Response, &'a str)> {
    let Some(CardRow::User { level, description }) = card.row.as_deref() else {
        return None;
    };
    let t = ui.theme();
    profile_avatar(ui, covers, &card.title, &card.cover, 64.);
    ui.column()
        .w_fill()
        .min_w(0)
        .gap(if featured { 4 } else { 2 })
        .children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(&card.title)
                    .text_size(if featured { 18 } else { 14 })
                    .line_height(if featured { 26 } else { 20 })
                    .truncate();
                if *level > 0 {
                    ui.row()
                        .px(4)
                        .h(20)
                        .rounded(3)
                        .items_center()
                        .bg(t.accent.alpha(0.13))
                        .children(|ui| {
                            ui.text(format_args!("LV{level}"))
                                .text_size(12)
                                .text_color(t.accent);
                        });
                }
            });
            if featured {
                let label = ui.row().w_fill().items_center().gap(16).children(|ui| {
                    ui.text(&card.subtitle)
                        .text_size(12)
                        .line_height(18)
                        .muted()
                        .truncate();
                    ui.text(description)
                        .w_fill()
                        .text_size(12)
                        .muted()
                        .truncate()
                        .response()
                });
                Some((label, description.as_str()))
            } else {
                for line in [&card.subtitle, description] {
                    ui.text(line)
                        .w_fill()
                        .text_size(12)
                        .line_height(18)
                        .muted()
                        .truncate();
                }
                None
            }
        })
}

fn pointer(ui: &mut Ui<'_>, response: &Response) {
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
}

pub(crate) fn row(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    card: &Card,
    height: f32,
    selection: Option<bool>,
) -> Response {
    let t = ui.theme();
    let border = match selection {
        Some(true) => t.accent,
        Some(false) => t.accent.alpha(0.4),
        None => t.border,
    };
    let (_, response) = ui
        .row()
        .w_fill()
        .h(height)
        .px(if matches!(card.target, Target::Article(_)) {
            12
        } else {
            16
        })
        .items_center()
        .gap(16)
        .rounded(6)
        .border(1, border)
        .hover(|s| s.bg(t.surface))
        .children_with_response(|ui| match card.row.as_deref() {
            Some(CardRow::User { .. }) => {
                user(ui, covers, card, false);
                ui.icon(IconName::ChevronRight)
                    .size(16)
                    .text_color(t.muted_foreground);
            }
            Some(CardRow::Article {
                summary,
                views,
                likes,
                replies,
            }) => {
                ui.stack()
                    .size(128, 72)
                    .rounded(6)
                    .overflow_hidden()
                    .bg_muted()
                    .children(|ui| {
                        if let Some(image) = covers.get(ui, &card.cover, 320) {
                            ui.image(&image).size(128, 72).alt(&card.title);
                        }
                    });
                ui.column().w_fill().min_w(0).gap(3).children(|ui| {
                    ui.text(&card.title)
                        .w_fill()
                        .text_size(14)
                        .line_height(20)
                        .truncate();
                    ui.text(summary)
                        .w_fill()
                        .text_size(12)
                        .line_height(16)
                        .muted()
                        .line_clamp(2);
                    ui.row()
                        .w_fill()
                        .gap(12)
                        .items_center()
                        .text_color(t.muted_foreground)
                        .children(|ui| {
                            for (icon, value) in [
                                (IconName::Eye, views),
                                (IconName::ThumbsUp, likes),
                                (IconName::MessageCircle, replies),
                            ] {
                                ui.row().items_center().gap(4).children(|ui| {
                                    ui.icon(icon).size(12);
                                    ui.text(value).text_size(12);
                                });
                            }
                            ui.spacer();
                            ui.text(&card.subtitle).text_size(12).truncate();
                        });
                });
            }
            Some(CardRow::Dynamic(_)) | None => {}
        });
    pointer(ui, &response);
    response
}

#[cfg(test)]
impl Summary {
    pub(crate) fn fixture(query: &str, count: usize, covers: &mut Covers) -> anyhow::Result<Self> {
        use serde_json::json;
        let face = "https://i0.hdslb.com/bfs/face/fixture.jpg";
        let bitmap = cpui::Bitmap::from_rgba(160, 160, [0, 255, 0, 255].repeat(160 * 160))
            .ok_or_else(|| anyhow::anyhow!("invalid avatar fixture"))?;
        covers.seed_avatar(face, bitmap);
        let uploads = (0..count)
            .map(|i| {
                json!({
                    "bvid": format!("BVmock{i}"),
                    "title": format!("【第 {i} 期】视频标题足够长时只保留一行"),
                    "duration": "17:56",
                    "play": 77300
                })
            })
            .collect::<Vec<_>>();
        let mut result = Results::new(
            serde_json::from_value(json!({
                "pageinfo": {"video":{"numResults":101},"article":{"numResults":200},"bili_user":{"numResults":7}},
                "result": [{"result_type":"bili_user","data":[{
                    "mid": 7, "uname": "示例Q", "upic": face, "level": 6, "fans": 1365000, "videos": 702,
                    "official_verify": {"desc": "bilibili 知名游戏UP主"}, "res": uploads
                }]}]
            }))?,
            Some(1),
        );
        if let Some(feature) = &mut result.feature {
            feature.follow = Follow::Status(Load::Ready(true));
            feature.latest = Load::Ready(SpaceVideos::default());
        }
        Ok(Self {
            results: Resource::ready(query.into(), result),
            ..Self::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{feed::SearchTab, request::Job};
    use rigili_bilibili::api::search::SearchOrder;

    struct Search {
        summary: Summary,
        client: Arc<Client>,
        feed: Feed,
    }

    impl Search {
        fn new(query: &str) -> anyhow::Result<Self> {
            Ok(Self {
                summary: Summary::fixture(query, 1, &mut Covers::new()?)?,
                client: Arc::new(Client::with_data_dir(None)?),
                feed: Feed::Search(query.into(), SearchTab::All, SearchOrder::Default),
            })
        }
    }

    impl cpui::App for Search {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.summary.update(ui, &self.client, Some(&self.feed));
        }
    }

    #[test]
    fn summary_counts_arrive_after_switching_to_video_results() -> anyhow::Result<()> {
        let mut app = Search::new("示例")?;
        let (send, job) = Job::controlled();
        let Load::Ready(result) =
            std::mem::replace(app.summary.results.state_mut(), Load::Pending(job))
        else {
            anyhow::bail!("expected seeded search results");
        };
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(900., 540., 1.)?;
        ctx.frame(&mut screen, &mut app);
        app.feed = Feed::Search("示例".into(), SearchTab::Video, SearchOrder::Default);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.summary.count("示例", "video"), None);
        assert!(send.send(Ok(result)).is_ok());
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.summary.count("示例", "video"), Some(101));
        assert_eq!(app.summary.count("其他", "video"), None);
        assert!(app.summary.feature(&app.feed).is_none());
        Ok(())
    }

    #[test]
    fn reload_discards_old_results_and_scopes_follow_ack_to_user() -> anyhow::Result<()> {
        let mut app = Search::new("之前")?;
        let (old, pending) = Job::controlled();
        *app.summary.results.state_mut() = Load::Pending(pending);
        let (ack, saving) = ApiAction::controlled();
        app.summary.saving = saving;
        app.summary.reload();
        let stale = Results {
            counts: BTreeMap::new(),
            feature: None,
        };
        assert!(old.send(Ok(stale)).is_err());
        assert!(app.summary.saving.is_pending());

        app.feed = Feed::Search("示例".into(), SearchTab::All, SearchOrder::Default);
        app.summary.results = Summary::fixture("示例", 1, &mut Covers::new()?)?.results;
        assert!(ack.send(Ok((8, false))).is_ok());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(900., 540., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.summary.saving.is_pending());
        let featured = app.summary.feature(&app.feed);
        assert!(featured.is_some_and(|f| {
            f.mid == 7 && matches!(f.follow, Follow::Status(Load::Ready(true)))
        }));
        Ok(())
    }
}

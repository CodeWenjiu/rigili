use std::{collections::BTreeMap, sync::Arc};

use cpui::{Color, CursorIcon, IconName, Response, Theme, Ui};
use rigili_bilibili::{ApiError, Client, SearchAll, SearchUser, SpaceVideos};

use crate::{
    Action, Covers, Job, Target,
    account::profile_avatar,
    feed::{self, Card, CardRow, Feed},
    tooltip::Hint,
};

#[derive(Default)]
pub(crate) struct Summary {
    query: String,
    counts: BTreeMap<String, u64>,
    feature: Option<Feature>,
    pending: Option<Job<Option<SearchAll>>>,
    uploads: Option<Job<Option<SpaceVideos>>>,
    relation: Option<Job<Result<bool, ApiError>>>,
    saving: Option<(u64, Job<Result<bool, ApiError>>)>,
}

pub(crate) struct Feature {
    pub(crate) mid: u64,
    pub(crate) owner: Card,
    pub(crate) uploads: Vec<Card>,
    follow: Follow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    Guest,
    Own,
    Loading,
    Failed,
    Ready(bool),
    Saving(bool),
}

impl Summary {
    pub(crate) fn count(&self, query: &str, key: &str) -> Option<u64> {
        self.counts
            .get(key)
            .copied()
            .filter(|n| self.query == query && *n > 0)
    }

    pub(crate) fn feature(&self, feed: &Feed) -> Option<&Feature> {
        self.feature
            .as_ref()
            .filter(|_| matches!(feed, Feed::Search(query, feed::SearchTab::All, _) if *query == self.query))
    }

    pub(crate) fn reload(&mut self) {
        self.query.clear();
    }

    pub(crate) fn update(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, feed: Option<&Feed>) {
        if let Some(Feed::Search(query, feed::SearchTab::All, _)) = feed
            && *query != self.query
        {
            let client = client.clone();
            let keyword = query.clone();
            *self = Self {
                query: query.clone(),
                pending: Some(Job::new(ui, async move {
                    client.search_all(&keyword).await.ok()
                })),
                saving: self.saving.take(),
                ..Self::default()
            };
        }
        if let Some(result) = self.pending.as_mut().and_then(Job::poll) {
            self.pending = None;
            if let Some(all) = result {
                self.accept(all);
                if let Some(feature) = &mut self.feature {
                    let mid = feature.mid;
                    let space = client.clone();
                    self.uploads = Some(Job::new(ui, async move {
                        space.space_preview_videos(mid).await.ok()
                    }));
                    match client.account_uid().ok().filter(|uid| *uid != 0) {
                        None => feature.follow = Follow::Guest,
                        Some(uid) if uid == mid => feature.follow = Follow::Own,
                        Some(_) => self.load_relation(ui, client, mid),
                    }
                }
            }
        }
        if let Some(result) = self.uploads.as_mut().and_then(Job::poll) {
            self.uploads = None;
            if let (Some(feature), Some(videos)) = (&mut self.feature, result) {
                feature.uploads =
                    feed::latest_uploads(feature.mid, videos, std::mem::take(&mut feature.uploads));
            }
        }
        if let Some(result) = self.relation.as_mut().and_then(Job::poll) {
            self.relation = None;
            if let Some(feature) = &mut self.feature {
                feature.follow = result.map_or(Follow::Failed, Follow::Ready);
            }
        }
        if let Some((mid, job)) = &mut self.saving
            && let Some(result) = job.poll()
        {
            if let Some(feature) = self.feature.as_mut().filter(|feature| feature.mid == *mid) {
                self.relation = None;
                if let Ok(value) = result {
                    feature.follow = Follow::Ready(value);
                } else if let Follow::Saving(previous) = feature.follow {
                    feature.follow = Follow::Ready(previous);
                } else {
                    feature.follow = Follow::Failed;
                }
            }
            self.saving = None;
            match result {
                Ok(value) => {
                    ui.toast(if value {
                        "已关注"
                    } else {
                        "已取消关注"
                    })
                    .success();
                }
                Err(error) => {
                    ui.toast(crate::library::failure(error)).danger();
                }
            }
        }
    }

    fn accept(&mut self, all: SearchAll) {
        self.counts = all
            .pageinfo
            .into_iter()
            .map(|(key, page)| (key, page.num_results))
            .collect();
        self.feature = all.users.into_iter().find_map(Feature::new);
    }

    fn load_relation(&mut self, ui: &Ui<'_>, client: &Arc<Client>, mid: u64) {
        let client = client.clone();
        self.relation = Some(Job::new(ui, async move {
            let statuses = client.relation_statuses(&[mid]).await?;
            Ok(statuses.get(&mid).is_some_and(|s| s.is_followed()))
        }));
    }

    pub(crate) fn toggle(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>, mid: u64) {
        let Some(feature) = self.feature.as_mut().filter(|f| f.mid == mid) else {
            return;
        };
        match feature.follow {
            Follow::Failed => {
                feature.follow = Follow::Loading;
                self.load_relation(ui, client, mid);
            }
            Follow::Ready(followed) if self.saving.is_none() => {
                feature.follow = Follow::Saving(followed);
                let client = client.clone();
                self.saving = Some((
                    mid,
                    Job::new(ui, async move {
                        client
                            .modify_relation(mid, !followed)
                            .await
                            .map(|()| !followed)
                    }),
                ));
            }
            _ => {}
        }
    }
}

impl Feature {
    fn new(mut user: SearchUser) -> Option<Self> {
        let mid = user.mid;
        let uploads = feed::embedded_uploads(&mut user);
        Some(Self {
            mid,
            owner: feed::user_card(user)?,
            uploads,
            follow: Follow::Loading,
        })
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
                if self.follow == Follow::Own {
                    return None;
                }
                let theme = Theme {
                    control_height: 24. * t.text_scale,
                    accent_foreground: Color::hex(0xffffff),
                    spacing: 4.,
                    ..t
                };
                ui.with_theme(theme, |ui| {
                    let followed =
                        matches!(self.follow, Follow::Ready(true) | Follow::Saving(true));
                    let button = if self.follow == Follow::Failed {
                        ui.button("重试关注状态").ghost()
                    } else if followed {
                        ui.button("已关注").icon(IconName::Check).w(84)
                    } else {
                        ui.button("关注").icon(IconName::Plus).w(84).primary()
                    };
                    let busy = matches!(self.follow, Follow::Loading | Follow::Saving(_));
                    let button = button.loading(busy).disabled(busy).response();
                    if followed {
                        button.hint(ui, "取消关注");
                    }
                    button.clicked().then_some(if self.follow == Follow::Guest {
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
        let mut result = Self {
            query: query.into(),
            ..Self::default()
        };
        result.accept(serde_json::from_value(json!({
            "pageinfo": {"video":{"numResults":101},"article":{"numResults":200},"bili_user":{"numResults":7}},
            "result": [{"result_type":"bili_user","data":[{
                "mid": 7, "uname": "示例Q", "upic": face, "level": 6, "fans": 1365000, "videos": 702,
                "official_verify": {"desc": "bilibili 知名游戏UP主"}, "res": uploads
            }]}]
        }))?);
        if let Some(feature) = &mut result.feature {
            feature.follow = Follow::Ready(true);
        }
        Ok(result)
    }
}

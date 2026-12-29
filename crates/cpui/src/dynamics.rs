use cpui::{Color, CursorIcon, IconName, Response, Ui};
use rigili_bilibili::{DynamicAuthor, DynamicItem};

use crate::{
    Target,
    account::profile_avatar,
    covers::Covers,
    feed::{Card, format_count},
    tooltip::Hint,
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Post {
    pub(crate) id: String,
    author: DynamicAuthor,
    text: String,
    forwarded: Option<String>,
    photos: usize,
    comments: u64,
    likes: u64,
}

impl Post {
    pub(crate) fn new(item: &DynamicItem) -> Self {
        let stat = item.stat();
        let forwarded = item.forward_tip().map(str::to_owned).or_else(|| {
            let original = item.forward()?;
            Some(format!("@{}  {}", original.author().name, original.text()))
        });
        Self {
            id: item.id_str.clone(),
            author: item.author().clone(),
            text: item.text().to_owned(),
            forwarded,
            photos: item.forward().unwrap_or(item).images().len(),
            comments: stat.map_or(0, |stat| stat.comment.count),
            likes: stat.map_or(0, |stat| stat.like.count),
        }
    }

    pub(crate) fn matches(&self, needle: &str) -> bool {
        self.text.to_lowercase().contains(needle)
            || self
                .forwarded
                .as_ref()
                .is_some_and(|text| text.to_lowercase().contains(needle))
    }

    pub(crate) fn ui(
        &self,
        ui: &mut Ui<'_>,
        covers: &mut Covers,
        card: &Card,
        selected: Option<bool>,
    ) -> Option<Response> {
        let t = ui.theme();
        let border = match selected {
            Some(true) => t.accent,
            Some(false) => t.accent.alpha(0.4),
            None => t.border,
        };
        ui.column()
            .w_fill()
            .max_w(840)
            .gap(12)
            .p(16)
            .rounded(10)
            .bg(t.muted.alpha(0.25))
            .border(1, border)
            .children(|ui| {
                ui.row().w_fill().items_center().gap(12).children(|ui| {
                    let author = &self.author;
                    profile_avatar(ui, covers, &author.name, &author.face, 36.);
                    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                        ui.text(&author.name)
                            .font_medium()
                            .text_color(t.accent)
                            .truncate();
                        ui.text(&author.pub_time).text_size(12).muted();
                    });
                    if !author.pub_action.is_empty() {
                        ui.text(&author.pub_action).text_size(12).muted();
                    }
                });
                if !self.text.is_empty() {
                    ui.text(&self.text).w_fill().line_height(22.5);
                }
                if let Some(text) = &self.forwarded {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .rounded(6)
                        .border(1, t.border)
                        .children(|ui| {
                            ui.text(text).w_fill().line_height(22.5).muted();
                        });
                }
                let video = if matches!(card.target, Target::Video { .. }) {
                    Some(archive(ui, covers, card))
                } else {
                    if self.photos > 0 {
                        let width = ui.available_width().clamp(1., 808.);
                        photo(ui, covers, &card.cover, width, self.photos);
                    }
                    None
                };
                ui.separator();
                ui.row()
                    .w_fill()
                    .items_center()
                    .text_color(t.muted_foreground)
                    .children(|ui| {
                        metric(ui, IconName::Share, "转发");
                        ui.spacer();
                        metric(ui, IconName::MessageCircle, &format_count(self.comments));
                        ui.spacer();
                        metric(ui, IconName::ThumbsUp, &format_count(self.likes));
                    });
                video
            })
    }
}

fn metric(ui: &mut Ui<'_>, icon: IconName, value: &str) {
    ui.row().items_center().gap(4).children(|ui| {
        ui.icon(icon).size(16);
        ui.text(value);
    });
}

fn photo(ui: &mut Ui<'_>, covers: &mut Covers, url: &str, width: f32, count: usize) {
    let height = width * 9. / 16.;
    ui.stack()
        .size(width, height)
        .rounded(6)
        .overflow_hidden()
        .bg_muted()
        .children(|ui| {
            if let Some(bitmap) = covers.get(
                ui,
                url,
                (width * ui.scale_factor() * ui.subtree_scale()).ceil() as u32,
            ) {
                ui.image(&bitmap).size(width, height);
            }
            if count > 1 {
                ui.row()
                    .self_start()
                    .justify_self_end()
                    .p(8)
                    .children(|ui| {
                        ui.row()
                            .rounded(6)
                            .px(8)
                            .py(4)
                            .bg(Color::hex(0).alpha(0.55))
                            .children(|ui| {
                                ui.text(format_args!("共 {count} 张"))
                                    .text_size(12)
                                    .text_color(Color::hex(0xffffff));
                            });
                    });
            }
        });
}

fn archive(ui: &mut Ui<'_>, covers: &mut Covers, card: &Card) -> Response {
    let t = ui.theme();
    let (title, response) = ui
        .row()
        .w_fill()
        .items_center()
        .gap(12)
        .p(8)
        .rounded(6)
        .border(1, t.border)
        .hover(|s| s.bg(t.surface))
        .children_with_response(|ui| {
            photo(ui, covers, &card.cover, 160., 1);
            ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                let title = ui
                    .text(&card.title)
                    .w_fill()
                    .line_height(22.5)
                    .line_clamp(2)
                    .response();
                if let Some(stats) = &card.overlay {
                    ui.row()
                        .items_center()
                        .gap(12)
                        .text_color(t.muted_foreground)
                        .children(|ui| {
                            for (icon, value) in stats.leading.iter().chain(stats.secondary.iter())
                            {
                                metric(ui, *icon, value);
                            }
                            ui.text(&stats.trailing).text_size(12);
                        });
                }
                title
            })
        });
    title.hint_for(ui, &response, &card.title);
    if response.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    response
}

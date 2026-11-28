use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::*;
use gpui_kit::component::text::TextView;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{Comment, avatar};

use super::{comment_picture, user};
use crate::{format_comment_time, format_count, message_markdown};

pub type Action = user::Open;

/// The like affordance of a comment. Without an action it is a plain count.
pub struct CommentLike {
    liked: bool,
    count: u64,
    action: Option<Action>,
}

impl CommentLike {
    pub fn new(liked: bool, count: u64) -> Self {
        Self {
            liked,
            count,
            action: None,
        }
    }

    pub fn action(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }
}

/// One comment, shared by the video panel and the space feed.
///
/// Replies stay with the caller so each screen keeps its own nesting and
/// actions.
pub struct CommentCard<'a> {
    comment: &'a Comment,
    avatar_size: Pixels,
    selectable: bool,
    open: Option<user::Open>,
    like: Option<CommentLike>,
    reply: Option<Action>,
    footer: Vec<AnyElement>,
}

impl<'a> CommentCard<'a> {
    pub fn new(comment: &'a Comment) -> Self {
        Self {
            comment,
            avatar_size: px(28.),
            selectable: false,
            open: None,
            like: Some(CommentLike::new(comment.liked(), comment.like)),
            reply: None,
            footer: Vec::new(),
        }
    }

    pub fn avatar_size(mut self, size: Pixels) -> Self {
        self.avatar_size = size;
        self
    }

    pub fn selectable(mut self, selectable: bool) -> Self {
        self.selectable = selectable;
        self
    }

    pub fn open(mut self, open: Option<user::Open>) -> Self {
        self.open = open;
        self
    }

    pub fn like(mut self, like: Option<CommentLike>) -> Self {
        self.like = like;
        self
    }

    pub fn reply(mut self, reply: Option<Action>) -> Self {
        self.reply = reply;
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer.push(footer.into_any_element());
        self
    }

    pub fn render(self, cx: &App) -> AnyElement {
        let Self {
            comment,
            avatar_size,
            selectable,
            open,
            like,
            reply,
            footer,
        } = self;
        let theme = cx.theme();
        let primary = theme.primary;
        let foreground = theme.foreground;
        let muted = theme.muted_foreground;
        let member = &comment.member;
        let detail = detail_text(comment);
        let mut identity = user::Identity::new(member.uname.clone())
            .key(comment.rpid)
            .name_color(primary)
            .level(member.level_info.current_level)
            .open(open.clone());
        if !detail.is_empty() {
            identity = identity.detail(div().text_xs().text_color(muted).child(detail));
        }

        let has_emotes = comment
            .content
            .emote
            .as_ref()
            .is_some_and(|emotes| !emotes.is_empty());
        let message = if has_emotes {
            div()
                .cursor(if selectable {
                    CursorStyle::IBeam
                } else {
                    CursorStyle::Arrow
                })
                .image_cache(crate::image_cache::emotes(cx))
                .child(
                    TextView::markdown(
                        ("comment-message", comment.rpid),
                        message_markdown(&comment.content),
                    )
                    .text_sm()
                    .line_height(relative(1.5))
                    .text_color(foreground)
                    .selectable(selectable),
                )
                .into_any_element()
        } else if selectable {
            div()
                .text_sm()
                .line_height(relative(1.5))
                .cursor(CursorStyle::IBeam)
                .child(SelectableText::new(
                    ("comment-message", comment.rpid),
                    comment.content.message.clone(),
                ))
                .into_any_element()
        } else {
            div()
                .text_sm()
                .line_height(relative(1.5))
                .child(comment.content.message.clone())
                .into_any_element()
        };

        let mut actions = h_flex().items_center().gap_3().text_xs().text_color(muted);
        if let Some(like) = like {
            actions = actions.child(like_element(like, comment.rpid, primary, foreground, muted));
        }
        if let Some(reply) = reply {
            actions = actions.child(
                Button::new(("comment-reply-button", comment.rpid))
                    .text()
                    .small()
                    .label("回复")
                    .on_click(move |_, window, cx| reply(window, cx)),
            );
        }
        actions = actions.children(footer);

        h_flex()
            .items_start()
            .gap_2()
            .child(user::avatar(
                avatar(&member.avatar, 64),
                member.uname.clone(),
                avatar_size,
                comment.rpid,
                open,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(identity.render(cx))
                    .child(message)
                    .when(!comment.content.pictures.is_empty(), |this| {
                        this.child(comment_picture::grid(
                            comment.rpid,
                            &comment.content.pictures,
                            cx,
                        ))
                    })
                    .child(actions),
            )
            .into_any_element()
    }
}

fn like_element(
    like: CommentLike,
    rpid: u64,
    primary: Hsla,
    foreground: Hsla,
    muted: Hsla,
) -> AnyElement {
    let CommentLike {
        liked,
        count,
        action,
    } = like;
    let color = if liked { primary } else { muted };
    let count = format_count(count);
    match action {
        Some(action) => Button::new(("comment-like", rpid))
            .text()
            .small()
            .group("comment-like")
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .text_color(color)
                    .group_hover("comment-like", move |this| {
                        this.text_color(if liked {
                            primary.mix_oklab(foreground, 0.25)
                        } else {
                            foreground
                        })
                    })
                    .child(Icon::new(IconName::ThumbsUp).with_size(px(14.)))
                    .child(count),
            )
            .on_click(move |_, window, cx| action(window, cx))
            .into_any_element(),
        None => h_flex()
            .items_center()
            .gap_1()
            .child(
                Icon::new(IconName::ThumbsUp)
                    .with_size(px(14.))
                    .text_color(color),
            )
            .child(count)
            .into_any_element(),
    }
}

fn detail_text(comment: &Comment) -> String {
    let time = format_comment_time(comment.ctime, &comment.reply_control.time_desc);
    let location = comment.reply_control.location.trim();
    match (time.is_empty(), location.is_empty()) {
        (false, false) => format!("{time} · {location}"),
        (false, true) => time,
        (true, false) => location.to_owned(),
        (true, true) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::detail_text;
    use rigili_bilibili::{Comment, CommentControl};

    fn comment(time_desc: &str, location: &str) -> Comment {
        Comment {
            reply_control: CommentControl {
                time_desc: time_desc.to_owned(),
                location: location.to_owned(),
            },
            ..Default::default()
        }
    }

    #[test]
    fn joins_the_time_and_ip_location() {
        assert_eq!(
            detail_text(&comment("1天前发布", "IP属地：北京")),
            "1天前发布 · IP属地：北京"
        );
        assert_eq!(detail_text(&comment("1天前发布", "  ")), "1天前发布");
        assert_eq!(detail_text(&comment("", "IP属地：上海")), "IP属地：上海");
        assert_eq!(detail_text(&Comment::default()), "");
    }
}

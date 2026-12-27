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

const COLLAPSE_LINES: usize = 6;
const COMMENT_TEXT_REMS: f32 = 0.875;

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
    up: bool,
    open: Option<user::Open>,
    like: Option<CommentLike>,
    reply: Option<Action>,
    open_replies: Option<Action>,
    collapse: Option<CommentCollapse>,
    open_picture: Option<comment_picture::OpenPicture>,
    footer: Vec<AnyElement>,
}

/// Collapses a comment body to [`COLLAPSE_LINES`] lines of the given width.
pub struct CommentCollapse {
    expanded: bool,
    width: Pixels,
    action: Option<Action>,
}

impl CommentCollapse {
    pub fn new(expanded: bool, width: Pixels, action: Action) -> Self {
        Self {
            expanded,
            width,
            action: Some(action),
        }
    }

    /// Clamps just the body; the caller offers a separate detail view instead of
    /// an inline toggle, as for the reply previews under a root comment.
    pub fn preview(width: Pixels) -> Self {
        Self {
            expanded: false,
            width,
            action: None,
        }
    }
}

impl<'a> CommentCard<'a> {
    pub fn new(comment: &'a Comment) -> Self {
        Self {
            comment,
            avatar_size: px(28.),
            selectable: false,
            up: false,
            open: None,
            like: Some(CommentLike::new(comment.liked(), comment.like)),
            reply: None,
            open_replies: None,
            collapse: None,
            open_picture: None,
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

    pub fn up(mut self, up: bool) -> Self {
        self.up = up;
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

    pub fn open_replies(mut self, open_replies: Option<Action>) -> Self {
        self.open_replies = open_replies;
        self
    }

    pub fn collapse(mut self, collapse: Option<CommentCollapse>) -> Self {
        self.collapse = collapse;
        self
    }

    pub fn open_picture(mut self, open_picture: Option<comment_picture::OpenPicture>) -> Self {
        self.open_picture = open_picture;
        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer.push(footer.into_any_element());
        self
    }

    pub fn render(self, window: &Window, cx: &App) -> AnyElement {
        let Self {
            comment,
            avatar_size,
            selectable,
            up,
            open,
            like,
            reply,
            open_replies,
            collapse,
            open_picture,
            footer,
        } = self;
        let theme = cx.theme();
        let primary = theme.primary;
        let foreground = theme.foreground;
        let muted = theme.muted_foreground;
        let member = &comment.member;
        let identity = user::Identity::new(member.uname.clone())
            .key(comment.rpid)
            .name_color(primary)
            .level(member.level_info.current_level)
            .open(open.clone());
        let identity = if up {
            identity.badge(up_badge(comment.rpid, cx))
        } else {
            identity
        };

        let identity = identity.render(cx);
        let header = if let Some(open_replies) = open_replies {
            h_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0().child(identity))
                .child(
                    Button::new(("comment-open-replies", comment.rpid))
                        .text()
                        .small()
                        .label("展开回复")
                        .on_click(move |_, window, cx| open_replies(window, cx)),
                )
                .into_any_element()
        } else {
            identity
        };

        let has_emotes = comment
            .content
            .emote
            .as_ref()
            .is_some_and(|emotes| !emotes.is_empty());
        let body_width = collapse.as_ref().map(|collapse| {
            collapse.width - avatar_size - rems(0.5).to_pixels(window.rem_size())
        });
        let overflowing = body_width.is_some_and(|width| {
            overflows(&comment.content.message, width, window, cx)
        });
        let expanded = collapse.as_ref().is_some_and(|collapse| collapse.expanded);
        let collapsed = overflowing && !expanded;
        let message = if has_emotes {
            let view = TextView::markdown(
                ("comment-message", comment.rpid),
                message_markdown(&comment.content),
            )
            .text_sm()
            .line_height(relative(1.5))
            .text_color(foreground)
            .selectable(selectable);
            let view = if collapsed {
                view.max_lines(COLLAPSE_LINES)
            } else {
                view
            };
            div()
                .cursor(if selectable {
                    CursorStyle::IBeam
                } else {
                    CursorStyle::Arrow
                })
                .image_cache(crate::image_cache::emotes(cx))
                .child(view)
                .into_any_element()
        } else if selectable {
            let text = if collapsed {
                folded_message(
                    &comment.content.message,
                    body_width.unwrap_or(px(0.)),
                    window,
                    cx,
                )
            } else {
                comment.content.message.clone().into()
            };
            div()
                .text_sm()
                .line_height(relative(1.5))
                .cursor(CursorStyle::IBeam)
                .child(SelectableText::new(
                    ("comment-message", comment.rpid),
                    text,
                ))
                .into_any_element()
        } else {
            div()
                .text_sm()
                .line_height(relative(1.5))
                .when(collapsed, |this| this.line_clamp(COLLAPSE_LINES).text_ellipsis())
                .child(comment.content.message.clone())
                .into_any_element()
        };
        let collapse_toggle = match collapse {
            Some(CommentCollapse {
                expanded,
                action: Some(action),
                ..
            }) if overflowing => Some(super::expand::toggle(
                ElementId::NamedInteger("comment-collapse".into(), comment.rpid),
                expanded,
                move |window, cx| action(window, cx),
            )),
            _ => None,
        };

        let mut actions = h_flex()
            .id(ElementId::NamedInteger("comment-actions".into(), comment.rpid))
            .test_support()
            .w_full()
            .items_center()
            .gap_3()
            .text_xs()
            .text_color(muted);
        let meta = meta_text(comment);
        if !meta.is_empty() {
            actions = actions.child(div().child(meta));
        }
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
        if let Some(toggle) = collapse_toggle {
            actions = actions.child(div().flex_1()).child(
                div()
                    .id(ElementId::NamedInteger(
                        "comment-collapse-row".into(),
                        comment.rpid,
                    ))
                    .test_support()
                    .flex_shrink_0()
                    .child(toggle),
            );
        }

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
                    .child(header)
                    .child(message)
                    .when(!comment.content.pictures.is_empty(), |this| {
                        this.child(comment_picture::grid(
                            comment.rpid,
                            &comment.content.pictures,
                            open_picture,
                            cx,
                        ))
                    })
                    .child(actions),
            )
            .into_any_element()
    }
}

fn up_badge(rpid: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .id(ElementId::NamedInteger("comment-up-badge".into(), rpid))
        .test_support()
        .flex_shrink_0()
        .px_1()
        .rounded(px(3.))
        .bg(theme.primary)
        .text_color(theme.primary_foreground)
        .text_xs()
        .child("UP")
        .into_any_element()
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

fn folded_message(message: &str, width: Pixels, window: &Window, cx: &App) -> SharedString {
    if message.is_empty() {
        return SharedString::default();
    }
    let font_size = rems(COMMENT_TEXT_REMS).to_pixels(window.rem_size());
    let font = Font {
        family: cx.theme().font_family.clone(),
        weight: FontWeight::NORMAL,
        ..Default::default()
    };
    let color = cx.theme().foreground;
    if shaped_lines(message, width, &font, font_size, color, window) <= COLLAPSE_LINES {
        return message.to_owned().into();
    }

    let run = TextRun {
        len: message.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut wrapper = window.text_system().line_wrapper(font.clone(), font_size);
    let candidate = wrapper
        .truncate_wrapped_line(
            message.to_owned().into(),
            width,
            COLLAPSE_LINES,
            "…",
            &[run],
            TruncateFrom::End,
        )
        .0;
    if shaped_lines(&candidate, width, &font, font_size, color, window) == COLLAPSE_LINES {
        return candidate;
    }

    // The wrapper sums per-character advances, which can differ from the
    // shaped widths, so keep the longest prefix that actually fits.
    let mut kept = 0;
    let mut high = message.chars().count();
    while kept < high {
        let middle = kept + (high - kept).div_ceil(2);
        if shaped_lines(&fold_at(message, middle), width, &font, font_size, color, window)
            <= COLLAPSE_LINES
        {
            kept = middle;
        } else {
            high = middle - 1;
        }
    }
    fold_at(message, kept)
}

fn fold_at(message: &str, kept: usize) -> SharedString {
    let end = message
        .char_indices()
        .nth(kept)
        .map_or(message.len(), |(index, _)| index);
    let kept = message[..end]
        .trim_end_matches(|ch: char| ch.is_whitespace() || ch.is_ascii_punctuation());
    format!("{kept}…").into()
}

fn shaped_lines(
    message: &str,
    width: Pixels,
    font: &Font,
    font_size: Pixels,
    color: Hsla,
    window: &Window,
) -> usize {
    let run = TextRun {
        len: message.len(),
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_text(
            message.to_owned().into(),
            font_size,
            &[run],
            Some(width),
            None,
        )
        .map_or(usize::MAX, |lines| {
            lines
                .iter()
                .map(|line| line.wrap_boundaries().len() + 1)
                .sum()
        })
}

fn overflows(message: &str, width: Pixels, window: &Window, cx: &App) -> bool {
    if message.is_empty() {
        return false;
    }
    let theme = cx.theme();
    let font_size = rems(COMMENT_TEXT_REMS).to_pixels(window.rem_size());
    let font = Font {
        family: theme.font_family.clone(),
        weight: FontWeight::NORMAL,
        ..Default::default()
    };
    shaped_lines(message, width, &font, font_size, theme.foreground, window) > COLLAPSE_LINES
}

fn meta_text(comment: &Comment) -> String {
    let time = format_comment_time(comment.ctime, &comment.reply_control.time_desc);
    let location = location_text(&comment.reply_control.location);
    match (time.is_empty(), location.is_empty()) {
        (false, false) => format!("{time} · {location}"),
        (false, true) => time,
        (true, false) => location.to_owned(),
        (true, true) => String::new(),
    }
}

fn location_text(location: &str) -> &str {
    let location = location.trim();
    let location = location.strip_prefix("IP属地").unwrap_or(location);
    location
        .trim_start_matches(|ch: char| ch == '：' || ch == ':' || ch.is_whitespace())
        .trim()
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::{COLLAPSE_LINES, COMMENT_TEXT_REMS, CommentCard, CommentCollapse, meta_text, overflows};
    use gpui_kit::component::ActiveTheme;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        AppContext, Bounds, Context, Font, FontWeight, IntoElement, Render, TestAppContext, Window,
        WindowBounds, WindowOptions, px, rems, size,
    };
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

    #[gpui_kit::test]
    fn collapses_bodies_after_six_lines(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(600.), px(600.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| {
                        cx.new(|_| CardFixture {
                            comment: Comment::default(),
                            up: false,
                        })
                    },
                )
            })
            .expect("open comment card window");

        cx.update_window(window, |_, window, cx| {
            let width = px(280.);
            assert!(!overflows("", width, window, cx));
            assert!(!overflows("一行", width, window, cx));

            let six_lines = "评\n".repeat(5) + "评";
            let seven_lines = "评\n".repeat(6) + "评";
            assert!(!overflows(&six_lines, width, window, cx));
            assert!(overflows(&seven_lines, width, window, cx));
            assert!(overflows(&"评".repeat(1000), width, window, cx));
        })
        .expect("measure comment bodies");
    }

    #[gpui_kit::test]
    fn folded_bodies_fill_six_shaped_lines(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(600.), px(600.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| {
                        cx.new(|_| CardFixture {
                            comment: Comment::default(),
                            up: false,
                        })
                    },
                )
            })
            .expect("open comment card window");

        cx.update_window(window, |_, window, cx| {
            let sentence = "老是拿苏德互不侵犯这是说事，钢铁雄心4里，苏联有两条国策，集体安全政策和单独安全政策。现实里就是苏联先走的集体安全这条路，让各国左翼团结积极组织人民阵线，联合围剿";
            let font = Font {
                family: cx.theme().font_family.clone(),
                weight: FontWeight::NORMAL,
                ..Default::default()
            };
            let font_size = rems(COMMENT_TEXT_REMS).to_pixels(window.rem_size());

            for width in (200..=360).step_by(8).map(|width| px(width as f32)) {
                for chars in [100, 200, 300] {
                    let message = sentence.repeat(10).chars().take(chars).collect::<String>();
                    if !overflows(&message, width, window, cx) {
                        continue;
                    }
                    let folded = super::folded_message(&message, width, window, cx);
                    assert_eq!(
                        super::shaped_lines(
                            &folded,
                            width,
                            &font,
                            font_size,
                            cx.theme().foreground,
                            window
                        ),
                        COLLAPSE_LINES,
                        "{width:?} {chars}"
                    );
                }
            }
        })
        .expect("measure folded comment");
    }


    #[test]
    fn joins_the_time_and_bare_location() {
        assert_eq!(
            meta_text(&comment("1天前发布", "IP属地：北京")),
            "1天前 · 北京"
        );
        assert_eq!(
            meta_text(&comment("1天前发布", "IP属地: 上海")),
            "1天前 · 上海"
        );
        assert_eq!(meta_text(&comment("1天前发布", " 广东 ")), "1天前 · 广东");
        assert_eq!(meta_text(&comment("1天前发布", "IP属地：")), "1天前");
        assert_eq!(meta_text(&comment("", "IP属地：上海")), "上海");
        assert_eq!(meta_text(&Comment::default()), "");
    }

    struct CardFixture {
        comment: Comment,
        up: bool,
    }

    impl Render for CardFixture {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let action: super::Action = Rc::new(|_, _| {});
            CommentCard::new(&self.comment)
                .up(self.up)
                .collapse(Some(CommentCollapse::new(false, px(320.), action)))
                .render(window, cx)
        }
    }


    fn long_comment() -> Comment {
        Comment {
            rpid: 42,
            like: 7,
            content: rigili_bilibili::CommentContent {
                message: "评".repeat(400),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[gpui_kit::test]
    fn places_the_collapse_toggle_at_the_end_of_the_meta_row(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(600.), px(600.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| cx.new(|_| CardFixture {
                        comment: long_comment(),
                        up: false,
                    }),
                )
            })
            .expect("open comment card window");

        let (actions, toggle) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find(("comment-actions", 42u64)).bounds(),
                    window.find(("comment-collapse-row", 42u64)).bounds(),
                )
            })
            .expect("render comment card");

        assert!(toggle.top() >= actions.top());
        assert!(toggle.bottom() <= actions.bottom());
        assert!(toggle.right() + px(1.) >= actions.right());
    }

    #[gpui_kit::test]
    fn marks_the_uploader_badge_when_requested(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(600.), px(300.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| {
                        cx.new(|_| CardFixture {
                            comment: long_comment(),
                            up: true,
                        })
                    },
                )
            })
            .expect("open comment card window");

        let badge = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find(("comment-up-badge", 42u64)).bounds()
            })
            .expect("render uploader badge");
        assert!(badge.size.width > px(0.));
    }
}

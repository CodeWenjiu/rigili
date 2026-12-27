use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::Comment;
use rigili_bilibili::api::comment::CommentSort;
use rigili_core::client;
use rigili_core::comment_card::{Action as CardAction, CommentCard, CommentCollapse, CommentLike};
use rigili_core::format_count;

use super::super::{
    COMMENT_AVATAR, InfoEvent, InfoPanel, INFO_WIDTH, NESTED_COMMENT_AVATAR,
};
use super::{
    COMMENT_LIST_PADDING, CommentAction, CommentPlacement, PREVIEW_REPLIES, selection_outline,
};

impl InfoPanel {
    pub(crate) fn render_comments_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.thread.is_some() {
            return self.render_thread_tab(window, cx);
        }
        self.list_viewport = self.comments_list.viewport_bounds();
        self.maybe_load_earlier_comments(window, cx);
        let composer = self.render_composer(window, cx);
        let header = self.render_comments_header(cx);
        let comments_active = self.comments_focus.focused(window);
        v_flex()
            .flex_1()
            .min_h_0()
            .child(composer)
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .image_cache(rigili_core::image_cache::avatars(cx))
                    .track_focus(self.comments_focus.handle())
                    .when(comments_active, |this| {
                        this.key_context(crate::shortcuts::COMMENTS)
                    })
                    .child(
                        list(
                            self.comments_list.clone(),
                            cx.processor(Self::render_comment_row),
                        )
                        .pt(COMMENT_LIST_PADDING.top)
                        .pr(COMMENT_LIST_PADDING.right)
                        .pb(COMMENT_LIST_PADDING.bottom)
                        .pl(COMMENT_LIST_PADDING.left)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.comments_list)),
            )
            .into_any_element()
    }

    fn render_comments_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let (current, next) = match self.comment_sort {
            CommentSort::Hot => ("热门评论", CommentSort::Latest),
            CommentSort::Latest => ("最新评论", CommentSort::Hot),
        };
        let next_label = match next {
            CommentSort::Hot => "按热度",
            CommentSort::Latest => "按时间",
        };
        let loading = self.comments_loading
            || self.comments_more_loading
            || self.comments_earlier_loading;

        h_flex()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .px_4()
            .py_2()
            .child(div().text_xs().text_color(muted).child(current))
            .child(
                Button::new("comment-sort")
                    .ghost()
                    .xsmall()
                    .disabled(loading)
                    .label(next_label)
                    .child(Icon::new(IconName::ArrowUpDown).size(px(12.)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_comment_sort(next, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_comment_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border = cx.theme().border;
        let primary = cx.theme().primary;
        let radius = cx.theme().radius;
        let Some(comment) = self.comments.get(index) else {
            return self.render_comment_tail(window, cx);
        };
        let selected = self.comments_selection == Some(index);
        let active = self.comments_focus.focused(window);
        let width = INFO_WIDTH - COMMENT_LIST_PADDING.left - COMMENT_LIST_PADDING.right;
        let row = div()
            .relative()
            .w_full()
            .pb_4()
            .border_b_1()
            .border_color(border)
            .child(self.render_comment(
                comment,
                CommentPlacement::ListRoot,
                comment.rpid,
                width,
                window,
                cx,
            ))
            .when(selected, |this| {
                this.child(selection_outline(primary, radius, active))
            });
        self.reveal_on_prepaint(row, index, selected, cx)
            .into_any_element()
    }

    fn maybe_load_more_comments(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.comments_more || self.comments_more_loading || self.comments_more_error.is_some() {
            return;
        }
        let weak = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.load_more_comments(cx));
        });
    }

    fn render_comment_tail(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        self.maybe_load_more_comments(window, cx);

        if self.comments_loading {
            return h_flex()
                .w_full()
                .py_6()
                .justify_center()
                .child(Spinner::new())
                .into_any_element();
        }
        if let Some(error) = self.comments_error.clone() {
            return v_flex()
                .w_full()
                .items_center()
                .gap_2()
                .py_6()
                .child(div().text_sm().text_color(danger).child(error))
                .child(
                    Button::new("comment-retry")
                        .small()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, cx| this.load_comments(cx))),
                )
                .into_any_element();
        }
        if self.comments.is_empty() {
            return if self.comments_loaded {
                h_flex()
                    .w_full()
                    .py_6()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child("暂无评论")
                    .into_any_element()
            } else {
                div().into_any_element()
            };
        }
        if let Some(error) = self.comments_more_error.clone() {
            v_flex()
                .w_full()
                .items_center()
                .gap_2()
                .py_2()
                .child(div().text_sm().text_color(danger).child(error))
                .child(
                    Button::new("comment-more-retry")
                        .small()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, cx| this.load_more_comments(cx))),
                )
                .into_any_element()
        } else if self.comments_more || self.comments_more_loading {
            h_flex()
                .w_full()
                .py_2()
                .justify_center()
                .gap_2()
                .child(Spinner::new().small())
                .child(div().text_sm().text_color(muted).child("正在加载…"))
                .into_any_element()
        } else if self.comments_loaded {
            h_flex()
                .w_full()
                .py_2()
                .justify_center()
                .text_xs()
                .text_color(muted)
                .child("没有更多评论")
                .into_any_element()
        } else {
            div().into_any_element()
        }
    }

    pub(super) fn render_comment(
        &self,
        comment: &Comment,
        placement: CommentPlacement,
        root: u64,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rpid = comment.rpid;
        let muted = cx.theme().muted_foreground;
        let nested = placement.nested();
        let action = placement.action();
        let avatar_size = if nested {
            NESTED_COMMENT_AVATAR
        } else {
            COMMENT_AVATAR
        };
        let previews = if placement == CommentPlacement::ListRoot {
            comment
                .replies()
                .iter()
                .take(PREVIEW_REPLIES)
                .map(|reply| {
                    self.render_comment(
                        reply,
                        CommentPlacement::ListPreview,
                        comment.rpid,
                        width - px(36.),
                        window,
                        cx,
                    )
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let hidden = placement == CommentPlacement::ListRoot
            && has_hidden_replies(comment, previews.len());

        let logged_in = client::get(cx).is_ok_and(|client| client.has_session());
        let up = self.details.as_deref().is_some_and(|details| {
            details.owner_mid != 0 && details.owner_mid == comment.member.mid
        });
        let liked = comment.liked();
        let weak = cx.entity().downgrade();
        let like = match self.aid().filter(|_| logged_in) {
            Some(aid) => {
                let weak = weak.clone();
                CommentLike::new(liked, comment.like).action(std::rc::Rc::new(
                    move |window: &mut Window, cx: &mut App| {
                        let _ = weak.update(cx, |this, cx| {
                            this.toggle_comment_like(rpid, aid, !liked, window, cx);
                        });
                    },
                ))
            }
            None => CommentLike::new(liked, comment.like),
        };
        let open_replies = (placement == CommentPlacement::ThreadReply
            && self
                .thread
                .as_ref()
                .is_some_and(|thread| thread.can_open(rpid)))
        .then(|| {
            let weak = weak.clone();
            std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.open_nested_replies(rpid, cx));
            }) as CardAction
        });
        let reply: Option<CardAction> = (logged_in && !hidden).then(|| {
            let weak = weak.clone();
            let action: CardAction = std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| match action {
                    CommentAction::OpenThread => {
                        this.open_thread_by_rpid(rpid, true, None, window, cx)
                    }
                    CommentAction::OpenThreadReply => {
                        this.open_thread_by_rpid(root, true, Some(rpid), window, cx)
                    }
                    CommentAction::ReplyToRoot => {
                        this.reply_target = None;
                        this.focus_composer(window, cx);
                    }
                    CommentAction::ReplyToReply => {
                        this.reply_target = Some(rpid);
                        this.focus_composer(window, cx);
                    }
                });
            });
            action
        });
        let open: Option<rigili_core::user::Open> = if comment.member.mid > 0 {
            let weak = weak.clone();
            let uname: SharedString = comment.member.uname.clone().into();
            let mid = comment.member.mid;
            let open: rigili_core::user::Open =
                std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                    let _ = weak.update(cx, |_, cx| {
                        cx.emit(InfoEvent::OpenSpace {
                            mid,
                            name: uname.to_string(),
                        });
                    });
                });
            Some(open)
        } else {
            None
        };
        let expanded = self.expanded_comments.contains(&rpid);
        let collapse = if placement.expandable() {
            let weak = weak.clone();
            let action: CardAction = std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.toggle_comment_expand(rpid, cx));
            });
            CommentCollapse::new(expanded, width, action)
        } else {
            CommentCollapse::preview(width)
        };

        let open_picture = (!comment.content.pictures.is_empty()).then(|| {
            let weak = weak.clone();
            let open: rigili_core::comment_picture::OpenPicture =
                std::rc::Rc::new(move |rpid, index, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.open_comment_picture(rpid, index, window, cx);
                    });
                });
            open
        });

        v_flex()
            .gap_2()
            .child(
                CommentCard::new(comment)
                    .avatar_size(avatar_size)
                    .selectable(true)
                    .up(up)
                    .open(open)
                    .like(Some(like))
                    .reply(reply)
                    .open_replies(open_replies)
                    .collapse(Some(collapse))
                    .open_picture(open_picture)
                    .render(window, cx),
            )
            .when(!previews.is_empty(), |this| {
                this.child(v_flex().gap_2().pl(px(36.)).children(previews))
            })
            .when(hidden, |this| {
                this.child(
                    h_flex()
                        .items_center()
                        .gap_3()
                        .pl(px(36.))
                        .text_xs()
                        .text_color(muted)
                        .child(format!("{} 条回复", format_count(comment.rcount)))
                        .child(
                            Button::new(("comment-replies", rpid))
                                .text()
                                .small()
                                .label("展开回复")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_thread_by_rpid(rpid, false, None, window, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }
}

pub(super) fn has_hidden_replies(comment: &Comment, shown: usize) -> bool {
    comment.rcount as usize > shown
}

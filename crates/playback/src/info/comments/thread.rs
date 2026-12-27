use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::api::comment::CommentReply;
use rigili_bilibili::{Comment, CommentPage};
use rigili_core::client;
use rigili_core::runtime::spawn_api;
use rigili_core::{api_error_message, api_task_error_message, format_count};

use super::super::{INFO_WIDTH, InfoPanel};
use super::{COMMENT_LIST_PADDING, CommentPlacement, selection_outline};

pub(crate) struct CommentThread {
    pub(super) root: Comment,
    pub(super) replies: HashMap<u64, Comment>,
    order: Vec<u64>,
    children: HashMap<u64, Vec<u64>>,
    expanded: Option<ExpandedReplies>,
    page: u32,
    page_added_rows: bool,
    pub(super) total: u64,
    loading: bool,
    error: Option<String>,
}

struct ExpandedReplies {
    parent: u64,
    ids: Vec<u64>,
    included: HashSet<u64>,
}

impl ExpandedReplies {
    fn include(&mut self, id: u64) {
        if self.included.insert(id) {
            self.ids.push(id);
        }
    }
}

impl CommentThread {
    pub(super) fn new(root: Comment) -> Self {
        Self {
            total: root.rcount,
            root,
            replies: HashMap::new(),
            order: Vec::new(),
            children: HashMap::new(),
            expanded: None,
            page: 0,
            page_added_rows: false,
            loading: false,
            error: None,
        }
    }

    pub(super) fn append_page(&mut self, page: CommentPage) -> usize {
        let previous = self.visible_replies().len();
        let start = self.order.len();
        let replies = page.replies.unwrap_or_default();
        let empty = replies.is_empty();
        for reply in replies {
            self.insert_reply(reply, self.root.rpid);
        }
        self.page = page.page.num.max(self.page + 1);
        self.extend_expanded(start);
        self.page_added_rows = self.order.len() > start;
        let loaded = self.replies.len() as u64;
        let reported = page.page.count.max(page.page.acount);
        self.total = if empty {
            loaded
        } else if reported == 0 {
            self.total.max(loaded)
        } else {
            reported.max(loaded)
        };
        self.root.rcount = self.total;
        self.visible_replies().len() - previous
    }

    fn insert_reply(&mut self, mut reply: Comment, container: u64) {
        let id = reply.rpid;
        if reply.parent == 0 {
            reply.parent = container;
        }
        if id == 0 || id == self.root.rpid || id == reply.parent {
            return;
        }
        let embedded = reply.replies.take();
        self.replies.entry(id).or_insert_with(|| {
            self.order.push(id);
            self.children.entry(reply.parent).or_default().push(id);
            reply
        });
        for child in embedded.into_iter().flatten() {
            self.insert_reply(child, id);
        }
    }

    fn extend_expanded(&mut self, start: usize) {
        let Some(expanded) = &mut self.expanded else {
            return;
        };
        let mut next = expanded.ids.len();
        for &id in &self.order[start..] {
            if expanded.included.contains(&self.replies[&id].parent) {
                expanded.include(id);
            }
        }
        // A newly visible parent can connect replies from an earlier page.
        while let Some(&id) = expanded.ids.get(next) {
            if let Some(children) = self.children.get(&id) {
                for &child in children {
                    expanded.include(child);
                }
            }
            next += 1;
        }
    }

    pub(super) fn parent(&self) -> &Comment {
        match &self.expanded {
            Some(expanded) => &self.replies[&expanded.parent],
            None => &self.root,
        }
    }

    pub(super) fn reply_to(&self, target: Option<u64>) -> CommentReply {
        CommentReply {
            root: self.root.rpid,
            parent: target.unwrap_or_else(|| self.parent().rpid),
        }
    }

    pub(super) fn visible_replies(&self) -> &[u64] {
        match &self.expanded {
            Some(expanded) => &expanded.ids,
            None => &self.order,
        }
    }

    pub(super) fn row(&self, index: usize) -> Option<&Comment> {
        if index == 0 {
            Some(self.parent())
        } else {
            self.replies.get(self.visible_replies().get(index - 1)?)
        }
    }

    pub(super) fn row_of(&self, rpid: u64) -> Option<usize> {
        if self.parent().rpid == rpid {
            Some(0)
        } else {
            self.visible_replies()
                .iter()
                .position(|&id| id == rpid)
                .map(|index| index + 1)
        }
    }

    pub(super) fn can_open(&self, rpid: u64) -> bool {
        self.expanded.is_none()
            && self.replies.get(&rpid).is_some_and(|reply| {
                self.children.contains_key(&rpid) || (reply.rcount > 0 && self.more())
            })
    }

    pub(super) fn open(&mut self, rpid: u64) -> bool {
        if !self.can_open(rpid) {
            return false;
        }
        self.expanded = Some(ExpandedReplies {
            parent: rpid,
            ids: Vec::new(),
            included: HashSet::from([rpid]),
        });
        self.extend_expanded(0);
        true
    }

    pub(super) fn back(&mut self) -> Option<usize> {
        let expanded = self.expanded.take()?;
        self.row_of(expanded.parent)
    }

    pub(super) fn more(&self) -> bool {
        (self.replies.len() as u64) < self.total
    }

    fn auto_load_more(&self) -> bool {
        self.expanded.is_none() && self.page_added_rows
    }

    pub(super) fn tail_row(&self) -> usize {
        1 + self.visible_replies().len()
    }

    pub(super) fn row_count(&self) -> usize {
        self.tail_row() + 1
    }
}

impl InfoPanel {
    pub(super) fn load_thread_page(&mut self, cx: &mut Context<Self>) {
        let Some(details) = self.details.clone() else {
            return;
        };
        let Some(thread) = &self.thread else {
            return;
        };
        if thread.loading || (thread.page > 0 && !thread.more()) {
            return;
        }
        let root = thread.root.rpid;
        let page = thread.page + 1;
        let generation = self.thread_generation;
        let client = match client::get(cx) {
            Ok(client) => client,
            Err(error) => {
                if let Some(thread) = &mut self.thread {
                    thread.error = Some(api_error_message(error));
                }
                self.touch_thread_tail();
                cx.notify();
                return;
            }
        };
        if let Some(thread) = &mut self.thread {
            thread.loading = true;
            thread.error = None;
        }
        self.touch_thread_tail();
        cx.notify();

        let aid = details.aid;
        spawn_api(
            cx,
            async move { client.comment_replies(aid, root, page).await },
            move |this, result, cx| {
                if this.thread_generation != generation
                    || this.details.as_ref().map(|details| details.aid) != Some(aid)
                {
                    return;
                }
                let Some(thread) = this.thread.as_mut() else {
                    return;
                };
                if thread.root.rpid != root {
                    return;
                }
                thread.loading = false;
                match result {
                    Ok(page) => {
                        let tail = thread.tail_row();
                        let added = thread.append_page(page);
                        if added > 0 {
                            this.thread_list.splice(tail..tail, added);
                        }
                    }
                    Err(error) => thread.error = Some(api_task_error_message(error, cx)),
                }
                let total = thread.total;
                if let Some(comment) = this
                    .comments
                    .iter_mut()
                    .find(|comment| comment.rpid == root)
                {
                    comment.rcount = total;
                }
                this.touch_row_of(root);
                this.touch_thread_tail();
                cx.notify();
            },
        );
    }

    fn maybe_load_more_replies(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = &self.thread else {
            return;
        };
        if !thread.auto_load_more() || thread.loading || thread.error.is_some() || !thread.more() {
            return;
        }
        let generation = self.thread_generation;
        let weak = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| {
                if this.thread_generation == generation {
                    this.load_thread_page(cx);
                }
            });
        });
    }

    pub(super) fn render_thread_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.list_viewport = self.thread_list.viewport_bounds();
        let composer = self.render_composer(window, cx);
        let header = self.render_thread_header(cx);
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
                            self.thread_list.clone(),
                            cx.processor(Self::render_thread_row),
                        )
                        .pt(COMMENT_LIST_PADDING.top)
                        .pr(COMMENT_LIST_PADDING.right)
                        .pb(COMMENT_LIST_PADDING.bottom)
                        .pl(COMMENT_LIST_PADDING.left)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.thread_list)),
            )
            .into_any_element()
    }

    fn render_thread_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let (title, total) = match &self.thread {
            Some(thread) if thread.expanded.is_none() => ("全部回复", thread.total),
            _ => ("展开回复", 0),
        };
        h_flex()
            .w_full()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .child(
                Button::new("comment-thread-back")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .accessibility_label("返回上一级")
                    .tooltip("返回上一级")
                    .on_click(cx.listener(|this, _, window, cx| this.close_thread(window, cx))),
            )
            .child(div().text_sm().child(title))
            .when(total > 0, |this| {
                this.child(div().text_xs().text_color(muted).child(format_count(total)))
            })
            .into_any_element()
    }

    fn render_thread_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let primary = cx.theme().primary;
        let radius = cx.theme().radius;
        let selected = self.thread_selection == Some(index);
        let active = self.comments_focus.focused(window);
        let Some(thread) = &self.thread else {
            return div().into_any_element();
        };
        let width = INFO_WIDTH - COMMENT_LIST_PADDING.left - COMMENT_LIST_PADDING.right;
        if index == 0 {
            let border = cx.theme().border;
            let row = div()
                .relative()
                .w_full()
                .pb_4()
                .border_b_1()
                .border_color(border)
                .child(self.render_comment(
                    thread.parent(),
                    CommentPlacement::ThreadRoot,
                    thread.root.rpid,
                    width,
                    window,
                    cx,
                ))
                .when(selected, |this| {
                    this.child(selection_outline(primary, radius, active))
                });
            return self
                .reveal_on_prepaint(row, index, selected, cx)
                .into_any_element();
        }
        if let Some(reply) = thread.row(index) {
            let row = div()
                .relative()
                .w_full()
                .pb_2()
                .child(self.render_comment(
                    reply,
                    CommentPlacement::ThreadReply,
                    thread.root.rpid,
                    width,
                    window,
                    cx,
                ))
                .when(selected, |this| {
                    this.child(selection_outline(primary, radius, active))
                });
            return self
                .reveal_on_prepaint(row, index, selected, cx)
                .into_any_element();
        }
        self.render_thread_tail(window, cx)
    }

    fn render_thread_tail(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        self.maybe_load_more_replies(window, cx);
        let Some(thread) = &self.thread else {
            return div().into_any_element();
        };
        if thread.loading && thread.visible_replies().is_empty() {
            return h_flex()
                .w_full()
                .py_6()
                .justify_center()
                .child(Spinner::new())
                .into_any_element();
        }
        if let Some(error) = thread.error.clone() {
            return v_flex()
                .w_full()
                .items_center()
                .gap_2()
                .py_4()
                .child(div().text_sm().text_color(danger).child(error))
                .child(
                    Button::new("comment-replies-retry")
                        .small()
                        .label("重试")
                        .on_click(cx.listener(|this, _, _, cx| this.load_thread_page(cx))),
                )
                .into_any_element();
        }
        if !thread.auto_load_more() && thread.more() && !thread.loading {
            return h_flex()
                .w_full()
                .py_2()
                .justify_center()
                .child(
                    Button::new("comment-replies-more")
                        .text()
                        .small()
                        .label("加载更多回复")
                        .on_click(cx.listener(|this, _, _, cx| this.load_thread_page(cx))),
                )
                .into_any_element();
        }
        if thread.visible_replies().is_empty() && !thread.loading {
            return h_flex()
                .w_full()
                .py_4()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(if thread.total == 0 {
                    "还没有回复"
                } else {
                    "没有更多回复"
                })
                .into_any_element();
        }
        if thread.more() {
            h_flex()
                .w_full()
                .py_2()
                .justify_center()
                .gap_2()
                .child(Spinner::new().small())
                .child(div().text_sm().text_color(muted).child("正在加载…"))
                .into_any_element()
        } else {
            h_flex()
                .w_full()
                .py_2()
                .justify_center()
                .text_xs()
                .text_color(muted)
                .child("没有更多回复")
                .into_any_element()
        }
    }
}

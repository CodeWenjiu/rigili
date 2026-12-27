rigili_macro::mod_prv!(composer, list, thread);

use std::collections::VecDeque;
use std::rc::Rc;

use gpui_kit::base::ElementExt;
use gpui_kit::component::notification::Notification;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::Comment;
use rigili_bilibili::CommentPage;
#[cfg(test)]
use rigili_bilibili::CommentPicture;
use rigili_bilibili::api::comment::CommentSort;
use rigili_core::client;
use rigili_core::comment_picture::{OnGroupChange, PictureGroup};
use rigili_core::runtime::spawn_api;
use rigili_core::scroll::{list_item_is_visible, reveal_list_item};
use rigili_core::toast;
use rigili_core::{api_error_message, api_task_error_message};

pub(super) use self::thread::CommentThread;
use super::nav::{clamp_selection, stepped_selection};
use super::{InfoPanel, InfoTab, LIST_PADDING};

const COMMENT_RETAIN_PAGES: usize = 12;
const PREVIEW_REPLIES: usize = 2;
const COMMENT_LIST_PADDING: Edges<Pixels> = Edges {
    top: LIST_PADDING.top,
    // Leaves room for the outward -8px selection ring clear of the overlay scrollbar thumb.
    right: px(22.),
    bottom: LIST_PADDING.bottom,
    left: LIST_PADDING.left,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommentAction {
    OpenThread,
    OpenThreadReply,
    ReplyToRoot,
    ReplyToReply,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommentPlacement {
    ListRoot,
    ListPreview,
    ThreadRoot,
    ThreadReply,
}

impl CommentPlacement {
    fn nested(self) -> bool {
        matches!(self, Self::ListPreview | Self::ThreadReply)
    }

    fn expandable(self) -> bool {
        !matches!(self, Self::ListPreview)
    }

    fn action(self) -> CommentAction {
        match self {
            Self::ListRoot => CommentAction::OpenThread,
            Self::ListPreview => CommentAction::OpenThreadReply,
            Self::ThreadRoot => CommentAction::ReplyToRoot,
            Self::ThreadReply => CommentAction::ReplyToReply,
        }
    }
}

impl InfoPanel {
    pub(super) fn reset_comments(&mut self) {
        self.comments.clear();
        self.comments_selection = None;
        self.expanded_comments.clear();
        self.pending_reveal = None;
        self.comments_loading = false;
        self.comments_loaded = false;
        self.comments_more = false;
        self.comments_page = 1;
        self.comments_total = 0;
        self.comments_error = None;
        self.comments_more_loading = false;
        self.comments_more_error = None;
        self.comments_pages.clear();
        self.comments_first_page = 1;
        self.comments_earlier_loading = false;
        self.comments_earlier_error = None;
        self.thread = None;
        self.thread_selection = None;
        self.reply_target = None;
        self.draft = None;
        self._draft_sub = None;
        self.composer_sending = false;
        self.composer_error = None;
        self.emote_open = false;
        self.comments_list.reset(1);
        self.thread_list.reset(1);
    }

    fn touch_comment_tail(&self) {
        let index = self.comments.len();
        if index < self.comments_list.item_count() {
            self.comments_list.remeasure_items(index..index + 1);
        }
    }

    fn touch_thread_tail(&self) {
        let Some(thread) = &self.thread else {
            return;
        };
        let index = thread.tail_row();
        if index < self.thread_list.item_count() {
            self.thread_list.remeasure_items(index..index + 1);
        }
    }

    fn touch_row_of(&self, rpid: u64) {
        if let Some(row) = self.comments.iter().position(|comment| {
            comment.rpid == rpid || comment.replies().iter().any(|reply| reply.rpid == rpid)
        }) && row < self.comments_list.item_count()
        {
            self.comments_list.remeasure_items(row..row + 1);
        }
        let Some(thread) = &self.thread else {
            return;
        };
        if let Some(row) = thread.row_of(rpid)
            && row < self.thread_list.item_count()
        {
            self.thread_list.remeasure_items(row..row + 1);
        }
    }

    pub(super) fn load_comments(&mut self, cx: &mut Context<Self>) {
        if self.comments_loading {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        let client = match client::get(cx) {
            Ok(client) => client,
            Err(error) => {
                self.comments_loading = false;
                self.comments_error = Some(api_error_message(error));
                self.touch_comment_tail();
                cx.notify();
                return;
            }
        };
        let aid = details.aid;
        let sort = self.comment_sort;
        self.comments_loading = true;
        self.comments_loaded = false;
        self.comments_error = None;
        self.comments_more_error = None;
        self.comments.clear();
        self.comments_selection = None;
        self.expanded_comments.clear();
        self.pending_reveal = None;
        self.comments_more = false;
        self.comments_pages.clear();
        self.comments_first_page = 1;
        self.comments_earlier_loading = false;
        self.comments_earlier_error = None;
        self.thread = None;
        self.thread_selection = None;
        self.reply_target = None;
        self.composer_error = None;
        self.emote_open = false;
        self.comments_list.reset(1);
        self.thread_list.reset(1);
        cx.notify();

        spawn_api(
            cx,
            async move {
                client
                    .comments(1, &aid.to_string(), 1, sort)
                    .await
            },
            move |this, result, cx| {
                if this.details.as_ref().map(|details| details.aid) != Some(aid) {
                    return;
                }
                this.comments_loading = false;
                match result {
                    Ok(page) => {
                        let CommentPage {
                            page: info,
                            replies,
                        } = page;
                        this.comments = replies.unwrap_or_default();
                        this.comments_page = if info.num == 0 { 1 } else { info.num };
                        if !this.comments.is_empty() {
                            this.comments_pages.push_back(this.comments.len());
                        }
                        this.comments_total = info.count.max(info.acount);
                        this.comments_more = !this.comments.is_empty()
                            && (this.comments.len() as u64) < this.comments_total;
                        this.comments_loaded = true;
                    }
                    Err(error) => this.comments_error = Some(api_task_error_message(error, cx)),
                }
                this.comments_list.reset(this.comments.len() + 1);
                cx.notify();
            },
        );
    }

    fn set_comment_sort(&mut self, sort: CommentSort, cx: &mut Context<Self>) {
        if self.comment_sort == sort {
            return;
        }
        self.comment_sort = sort;
        self.load_comments(cx);
    }

    fn load_more_comments(&mut self, cx: &mut Context<Self>) {
        if self.comments_loading || self.comments_more_loading || !self.comments_more {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        let Ok(client) = client::get(cx) else {
            return;
        };
        let aid = details.aid;
        let requested = self.comments_page + 1;
        let sort = self.comment_sort;
        self.comments_more_loading = true;
        self.comments_more_error = None;
        self.touch_comment_tail();
        cx.notify();

        spawn_api(
            cx,
            async move {
                client
                    .comments(1, &aid.to_string(), requested, sort)
                    .await
            },
            move |this, result, cx| {
                if this.details.as_ref().map(|details| details.aid) != Some(aid) {
                    return;
                }
                this.comments_more_loading = false;
                match result {
                    Ok(page) => {
                        let CommentPage {
                            page: info,
                            replies,
                        } = page;
                        let added = replies.unwrap_or_default();
                        let count = added.len();
                        let previous = this.comments.len();
                        this.comments.extend(added);
                        if count > 0 {
                            this.comments_list.splice(previous..previous, count);
                            this.comments_pages.push_back(count);
                            this.trim_front_pages();
                        }
                        this.comments_page = if info.num == 0 { requested } else { info.num };
                        this.comments_total = this.comments_total.max(info.count.max(info.acount));
                        this.comments_more = this.comments_more
                            && count > 0
                            && (this.comments.len() as u64) < this.comments_total;
                    }
                    Err(error) => {
                        this.comments_more_error = Some(api_task_error_message(error, cx))
                    }
                }
                this.touch_comment_tail();
                cx.notify();
            },
        );
    }

    fn trim_front_pages(&mut self) {
        let (pages_dropped, dropped) = drain_front_pages(&mut self.comments_pages);
        let dropped = dropped.min(self.comments.len());
        if dropped == 0 {
            return;
        }
        let top = self.comments_list.logical_scroll_top();
        self.comments.drain(0..dropped);
        self.comments_selection = self
            .comments_selection
            .map(|index| index.saturating_sub(dropped));
        self.clamp_comments_selection();
        self.comments_first_page = self.comments_first_page.saturating_add(pages_dropped);
        self.comments_list.splice(0..dropped, 0);
        self.comments_list.scroll_to(ListOffset {
            item_ix: top.item_ix.saturating_sub(dropped),
            offset_in_item: top.offset_in_item,
        });
    }

    fn trim_back_pages(&mut self) {
        let (pages_dropped, dropped) = drain_back_pages(&mut self.comments_pages);
        let dropped = dropped.min(self.comments.len());
        if dropped == 0 {
            return;
        }
        let start = self.comments.len() - dropped;
        self.comments.truncate(start);
        self.clamp_comments_selection();
        self.comments_list.splice(start..start + dropped, 0);
        self.comments_page = self.comments_page.saturating_sub(pages_dropped);
        self.comments_more = true;
    }

    fn load_earlier_comments(&mut self, cx: &mut Context<Self>) {
        if self.comments_loading || self.comments_earlier_loading || self.comments_first_page <= 1 {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        let Ok(client) = client::get(cx) else {
            return;
        };
        let aid = details.aid;
        let requested = self.comments_first_page - 1;
        let sort = self.comment_sort;
        self.comments_earlier_loading = true;
        self.comments_earlier_error = None;
        cx.notify();

        spawn_api(
            cx,
            async move {
                client
                    .comments(1, &aid.to_string(), requested, sort)
                    .await
            },
            move |this, result, cx| {
                if this.details.as_ref().map(|details| details.aid) != Some(aid) {
                    return;
                }
                this.comments_earlier_loading = false;
                match result {
                    Ok(page) => {
                        let CommentPage {
                            page: info,
                            replies,
                        } = page;
                        let added = replies.unwrap_or_default();
                        let count = added.len();
                        this.comments_total = this.comments_total.max(info.count.max(info.acount));
                        if count > 0 {
                            let top = this.comments_list.logical_scroll_top();
                            this.comments.splice(0..0, added);
                            this.comments_selection = this
                                .comments_selection
                                .map(|index| index.saturating_add(count));
                            this.comments_pages.push_front(count);
                            this.comments_first_page = requested;
                            this.comments_list.splice(0..0, count);
                            this.comments_list.scroll_to(ListOffset {
                                item_ix: top.item_ix + count,
                                offset_in_item: top.offset_in_item,
                            });
                            this.trim_back_pages();
                        } else {
                            this.comments_first_page = requested;
                        }
                    }
                    Err(error) => {
                        this.comments_earlier_error = Some(api_task_error_message(error, cx))
                    }
                }
                cx.notify();
            },
        );
    }

    fn maybe_load_earlier_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let top = self.comments_list.logical_scroll_top();
        if top.item_ix > 0 {
            self.comments_earlier_error = None;
            return;
        }
        if self.comments_first_page <= 1
            || self.comments_loading
            || self.comments_earlier_loading
            || self.comments_earlier_error.is_some()
        {
            return;
        }
        let weak = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.load_earlier_comments(cx));
        });
    }

    fn open_thread(
        &mut self,
        index: usize,
        focus: bool,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.comments.get(index).cloned() else {
            return;
        };
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.root.rpid == root.rpid)
        {
            self.reply_target = target;
            if focus {
                self.focus_composer(window, cx);
            }
            return;
        }
        self.thread_generation = self.thread_generation.wrapping_add(1);
        self.comments_selection = Some(index);
        self.reply_target = target;
        self.composer_error = None;
        self.emote_open = false;
        self.pending_reveal = None;
        self.thread = Some(CommentThread::new(root));
        self.thread_selection = Some(0);
        self.thread_list.reset(2);
        if let Some(draft) = &self.draft {
            draft.update(cx, |state, cx| {
                state.set_placeholder("回复评论", window, cx)
            });
        }
        if focus {
            self.focus_composer(window, cx);
        } else {
            self.comments_focus.request_focus();
        }
        self.load_thread_page(cx);
        cx.notify();
    }

    fn open_thread_by_rpid(
        &mut self,
        rpid: u64,
        focus: bool,
        target: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self
            .comments
            .iter()
            .position(|comment| comment.rpid == rpid)
        {
            self.open_thread(index, focus, target, window, cx);
        }
    }

    fn close_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reply_target = None;
        self.composer_error = None;
        self.pending_reveal = None;
        self.close_emote_picker();
        self.comments_focus.request_focus();
        if let Some(thread) = &mut self.thread
            && let Some(row) = thread.back()
        {
            self.thread_selection = Some(row);
            self.thread_list.reset(thread.row_count());
            self.reveal_comment_row(&self.thread_list.clone(), row, true);
            cx.notify();
            return;
        }
        self.thread = None;
        self.thread_selection = None;
        self.thread_list.reset(1);
        if let Some(draft) = &self.draft {
            draft.update(cx, |state, cx| {
                state.set_placeholder("发一条友善的评论", window, cx)
            });
        }
        cx.notify();
    }

    pub(crate) fn back_in_comments(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.thread.is_none() {
            return false;
        }
        self.close_thread(window, cx);
        true
    }

    pub(crate) fn comments_focused(&self, window: &Window) -> bool {
        self.tab == InfoTab::Comments && self.comments_focus.focused(window)
    }

    pub(crate) fn focus_comments(&mut self, cx: &mut Context<Self>) {
        if self.tab != InfoTab::Comments || self.comments.is_empty() {
            return;
        }
        self.pending_reveal = None;
        let visible = self.comments_list.logical_scroll_top().item_ix;
        self.comments_selection = clamp_selection(
            self.comments_selection.or(Some(visible)),
            self.comments.len(),
        );
        if let Some(index) = self.comments_selection {
            reveal_list_item(&self.comments_list, index, LIST_PADDING);
        }
        self.comments_focus.request_focus();
        cx.notify();
    }

    pub(crate) fn step_comment_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.thread.is_some() {
            self.step_thread_selection(delta, cx);
            return;
        }
        let next = stepped_selection(self.comments_selection, delta, self.comments.len());
        if next == self.comments_selection {
            return;
        }
        self.comments_selection = next;
        if let Some(index) = next {
            let list = self.comments_list.clone();
            self.reveal_comment_row(&list, index, delta > 0);
        }
        cx.notify();
    }

    fn step_thread_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(thread) = &self.thread else {
            return;
        };
        let selectable = thread.row_count() - 1;
        let next = stepped_selection(self.thread_selection, delta, selectable);
        if next == self.thread_selection {
            return;
        }
        self.thread_selection = next;
        if let Some(index) = next {
            let list = self.thread_list.clone();
            self.reveal_comment_row(&list, index, delta > 0);
        }
        cx.notify();
    }

    /// A downward step may land on a row the list has not measured, or one it
    /// measured before its content settled. Scrolling lands it below the
    /// viewport for this frame; the row then asks the list to reveal it once
    /// its height is exact, which keeps its bottom and replies in view.
    fn reveal_comment_row(&mut self, list: &ListState, index: usize, downward: bool) {
        self.pending_reveal = None;
        if !downward {
            reveal_list_item(list, index, LIST_PADDING);
            return;
        }
        if list_item_is_visible(list, index, LIST_PADDING) == Some(true) {
            return;
        }
        self.pending_reveal = Some(index);
        reveal_list_item(list, index, LIST_PADDING);
    }

    fn reveal_on_prepaint(
        &self,
        row: Div,
        index: usize,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        if !selected || self.pending_reveal != Some(index) {
            return row;
        }
        let viewport_top = self.list_viewport.top();
        let panel = cx.entity().downgrade();
        row.on_prepaint(move |bounds, window, cx| {
            let reveal = panel
                .update(cx, |panel, _| {
                    if panel.pending_reveal == Some(index) {
                        panel.pending_reveal = None;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if reveal {
                // A row taller than the viewport can be revealed by its
                // bottom alone; keeping its clipped top out of the request
                // stops the list from scrolling back up to show it.
                window.request_autoscroll(Bounds::from_corners(
                    point(bounds.left(), bounds.top().max(viewport_top)),
                    point(bounds.right(), bounds.bottom()),
                ));
            }
        })
    }

    fn open_nested_replies(&mut self, rpid: u64, cx: &mut Context<Self>) {
        let Some(thread) = &mut self.thread else {
            return;
        };
        if !thread.open(rpid) {
            return;
        }
        let needs_page = thread.visible_replies().is_empty() && thread.more();
        self.thread_list.reset(thread.row_count());
        self.thread_selection = Some(0);
        self.reply_target = None;
        self.composer_error = None;
        self.pending_reveal = None;
        self.close_emote_picker();
        self.comments_focus.request_focus();
        if needs_page {
            self.load_thread_page(cx);
        }
        cx.notify();
    }

    pub(crate) fn open_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(thread) = &self.thread {
            if let Some(reply) = self.thread_selection.and_then(|row| thread.row(row)) {
                self.open_nested_replies(reply.rpid, cx);
            }
            return;
        }
        let Some(index) = self.comments_selection else {
            return;
        };
        self.open_thread(index, false, None, window, cx);
    }

    pub(crate) fn open_selected_comment_picture(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(comment) = selected_comment(
            self.thread.as_ref(),
            self.thread_selection,
            &self.comments,
            self.comments_selection,
        ) else {
            return;
        };
        if comment.content.pictures.is_empty() {
            return;
        }
        let rpid = comment.rpid;
        self.open_comment_picture(rpid, 0, window, cx);
    }

    pub(super) fn open_comment_picture(
        &mut self,
        rpid: u64,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = picture_groups(self.thread.as_ref(), &self.comments);
        let Some(group_index) = groups.iter().position(|group| group.rpid == rpid) else {
            return;
        };
        let weak = cx.entity().downgrade();
        let on_group_change: OnGroupChange = Rc::new(move |target_rpid, _, cx| {
            let _ = weak.update(cx, |this, cx| this.select_comment_by_rpid(target_rpid, cx));
        });
        rigili_core::comment_picture::open_gallery(
            groups,
            group_index,
            index,
            Some(on_group_change),
            window,
            cx,
        );
    }

    fn select_comment_by_rpid(&mut self, rpid: u64, cx: &mut Context<Self>) {
        if let Some(thread) = &self.thread {
            if let Some(row) = thread.row_of(rpid) {
                let downward = self.thread_selection.is_some_and(|prev| row > prev);
                self.thread_selection = Some(row);
                let list = self.thread_list.clone();
                self.reveal_comment_row(&list, row, downward);
                cx.notify();
            }
            return;
        }
        if let Some(row) = self.comments.iter().position(|comment| {
            comment.rpid == rpid
                || comment
                    .replies()
                    .iter()
                    .take(PREVIEW_REPLIES)
                    .any(|reply| reply.rpid == rpid)
        }) {
            let downward = self.comments_selection.is_some_and(|prev| row > prev);
            self.comments_selection = Some(row);
            let list = self.comments_list.clone();
            self.reveal_comment_row(&list, row, downward);
            cx.notify();
        }
    }

    pub(crate) fn toggle_selected_comment_like(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(aid) = self.aid() else {
            return;
        };
        if !client::get(cx).is_ok_and(|client| client.has_session()) {
            return;
        }
        let Some(comment) = selected_comment(
            self.thread.as_ref(),
            self.thread_selection,
            &self.comments,
            self.comments_selection,
        ) else {
            return;
        };
        let rpid = comment.rpid;
        let like = !comment.liked();
        self.toggle_comment_like(rpid, aid, like, window, cx);
    }

    fn toggle_comment_expand(&mut self, rpid: u64, cx: &mut Context<Self>) {
        if !self.expanded_comments.remove(&rpid) {
            self.expanded_comments.insert(rpid);
        }
        self.touch_row_of(rpid);
        self.reveal_toggled_row(rpid);
        cx.notify();
    }

    /// The measured height is stale until the next layout, so a focused row
    /// must ask to be revealed again with its expanded bounds.
    fn reveal_toggled_row(&mut self, rpid: u64) {
        if let Some(thread) = &self.thread {
            let row = thread.row_of(rpid);
            if row == self.thread_selection {
                self.pending_reveal = row;
            }
            return;
        }
        let row = self.comments.iter().position(|comment| {
            comment.rpid == rpid || comment.replies().iter().any(|reply| reply.rpid == rpid)
        });
        if row == self.comments_selection {
            self.pending_reveal = row;
        }
    }

    pub(crate) fn toggle_selected_comment_expand(&mut self, cx: &mut Context<Self>) {
        let Some(comment) = selected_comment(
            self.thread.as_ref(),
            self.thread_selection,
            &self.comments,
            self.comments_selection,
        ) else {
            return;
        };
        let rpid = comment.rpid;
        self.toggle_comment_expand(rpid, cx);
    }

    fn clamp_comments_selection(&mut self) {
        self.comments_selection = clamp_selection(self.comments_selection, self.comments.len());
    }

    /// Applies the like to every copy the views can show: the comment row in
    /// the list, its preview replies, and the thread's own root clone.
    fn set_comment_liked(&mut self, rpid: u64, like: bool) -> bool {
        let mut found = false;
        for comment in &mut self.comments {
            if comment.rpid == rpid {
                comment.set_liked(like);
                found = true;
            }
            if let Some(replies) = comment.replies.as_mut() {
                for reply in replies {
                    if reply.rpid == rpid {
                        reply.set_liked(like);
                        found = true;
                    }
                }
            }
        }
        if let Some(thread) = &mut self.thread {
            if thread.root.rpid == rpid {
                thread.root.set_liked(like);
                found = true;
            }
            if let Some(reply) = thread.replies.get_mut(&rpid) {
                reply.set_liked(like);
                found = true;
            }
        }
        found
    }

    fn toggle_comment_like(
        &mut self,
        rpid: u64,
        aid: u64,
        like: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(client) = client::get(cx) else {
            return;
        };
        if !self.set_comment_liked(rpid, like) {
            return;
        }
        self.touch_row_of(rpid);
        cx.notify();

        let window_handle = window.window_handle();
        spawn_api(
            cx,
            async move { client.like_comment(aid, rpid, like).await },
            move |this, result, cx| {
                let Err(error) = result else {
                    return;
                };
                this.set_comment_liked(rpid, !like);
                this.touch_row_of(rpid);
                let message = api_task_error_message(error, cx);
                let _ = window_handle.update(cx, |_, window, cx| {
                    toast::push(window, cx, Notification::error(message));
                });
                cx.notify();
            },
        );
    }
}

fn selected_comment<'a>(
    thread: Option<&'a CommentThread>,
    thread_selection: Option<usize>,
    comments: &'a [Comment],
    comments_selection: Option<usize>,
) -> Option<&'a Comment> {
    if let Some(thread) = thread {
        thread.row(thread_selection?)
    } else {
        comments.get(comments_selection?)
    }
}

#[cfg(test)]
fn selected_comment_pictures<'a>(
    thread: Option<&'a CommentThread>,
    thread_selection: Option<usize>,
    comments: &'a [Comment],
    comments_selection: Option<usize>,
) -> Option<&'a [CommentPicture]> {
    let comment = selected_comment(thread, thread_selection, comments, comments_selection)?;
    (!comment.content.pictures.is_empty()).then_some(comment.content.pictures.as_slice())
}

fn picture_groups(thread: Option<&CommentThread>, comments: &[Comment]) -> Vec<PictureGroup> {
    let mut groups = Vec::new();
    let mut push = |comment: &Comment| {
        if !comment.content.pictures.is_empty() {
            groups.push(PictureGroup {
                rpid: comment.rpid,
                pictures: comment.content.pictures.clone(),
            });
        }
    };
    if let Some(thread) = thread {
        for comment in (0..thread.tail_row()).filter_map(|row| thread.row(row)) {
            push(comment);
        }
    } else {
        for comment in comments {
            push(comment);
            for reply in comment.replies().iter().take(PREVIEW_REPLIES) {
                push(reply);
            }
        }
    }
    groups
}

fn selection_outline(primary: Hsla, radius: Pixels, active: bool) -> impl IntoElement {
    let color = if active {
        primary
    } else {
        primary.opacity(0.4)
    };
    div()
        .absolute()
        .top(px(-6.))
        .bottom_0()
        .left(px(-8.))
        .right(px(-8.))
        .rounded(radius)
        .border_2()
        .border_color(color)
}

fn drain_front_pages(pages: &mut VecDeque<usize>) -> (u32, usize) {
    let mut pages_dropped = 0;
    let mut items_dropped = 0;
    while pages.len() > COMMENT_RETAIN_PAGES {
        let Some(size) = pages.pop_front() else {
            break;
        };
        pages_dropped += 1;
        items_dropped += size;
    }
    (pages_dropped, items_dropped)
}

fn drain_back_pages(pages: &mut VecDeque<usize>) -> (u32, usize) {
    let mut pages_dropped = 0;
    let mut items_dropped = 0;
    while pages.len() > COMMENT_RETAIN_PAGES {
        let Some(size) = pages.pop_back() else {
            break;
        };
        pages_dropped += 1;
        items_dropped += size;
    }
    (pages_dropped, items_dropped)
}

#[cfg(test)]
mod tests {
    use super::list::has_hidden_replies;
    use super::{
        COMMENT_RETAIN_PAGES, CommentThread, drain_back_pages, drain_front_pages, picture_groups,
        selected_comment, selected_comment_pictures,
    };
    use crate::info::{InfoPanel, InfoSelections, InfoTab, LIST_PADDING};
    use gpui_kit::TestSupportExt as _;
    use gpui_kit::base::v_flex;
    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        Bounds, Entity, ListState, Pixels, TestAppContext, Window, WindowBounds, WindowOptions, div,
        point, px, size,
    };
    use rigili_bilibili::api::comment::{CommentReply, CommentSort};
    use rigili_bilibili::{
        Comment, CommentPage, CommentPicture, EmoteItem, EmotePackage, EmotePanel,
    };
    use std::collections::VecDeque;

    fn comment(rpid: u64, rcount: u64) -> Comment {
        Comment {
            rpid,
            rcount,
            ..Default::default()
        }
    }

    fn plain(rpid: u64) -> Comment {
        Comment {
            rpid,
            ..Default::default()
        }
    }

    fn reply_page(total: u64, replies: Vec<Comment>) -> CommentPage {
        let mut page = CommentPage {
            replies: Some(replies),
            ..Default::default()
        };
        page.page.count = total;
        page
    }

    fn loaded_thread(root: Comment, replies: Vec<Comment>) -> CommentThread {
        let mut thread = CommentThread::new(root);
        thread.append_page(reply_page(replies.len() as u64, replies));
        thread
    }

    #[test]
    fn finds_the_selected_comment() {
        let list = [plain(1), plain(2)];
        assert_eq!(
            selected_comment(None, None, &list, Some(1)).map(|comment| comment.rpid),
            Some(2)
        );
        assert!(selected_comment(None, None, &list, None).is_none());

        let thread = loaded_thread(plain(1), vec![plain(2), plain(3)]);
        assert_eq!(
            selected_comment(Some(&thread), Some(0), &list, None).map(|comment| comment.rpid),
            Some(1)
        );
        assert_eq!(
            selected_comment(Some(&thread), Some(2), &list, None).map(|comment| comment.rpid),
            Some(3)
        );
        assert!(selected_comment(Some(&thread), Some(3), &list, None).is_none());
        assert!(selected_comment(Some(&thread), None, &list, Some(1)).is_none());
    }

    #[test]
    fn finds_the_picture_of_the_focused_comment() {
        fn pictured(rpid: u64) -> Comment {
            let mut comment = plain(rpid);
            comment.content.pictures = vec![CommentPicture {
                img_src: "//i0.hdslb.com/bfs/new_dyn/test.png".into(),
                ..Default::default()
            }];
            comment
        }

        let list = [pictured(1), plain(2)];
        assert!(selected_comment_pictures(None, None, &list, Some(0)).is_some());
        assert!(selected_comment_pictures(None, None, &list, Some(1)).is_none());
        assert!(selected_comment_pictures(None, None, &list, None).is_none());

        let thread = loaded_thread(pictured(1), vec![plain(2), pictured(3)]);
        assert!(selected_comment_pictures(Some(&thread), Some(0), &list, None).is_some());
        assert!(selected_comment_pictures(Some(&thread), Some(1), &list, None).is_none());
        assert!(selected_comment_pictures(Some(&thread), Some(2), &list, None).is_some());
        assert!(selected_comment_pictures(Some(&thread), Some(3), &list, None).is_none());

        let mut with_reply = plain(10);
        with_reply.replies = Some(vec![plain(11), pictured(12), pictured(13)]);
        let groups = picture_groups(None, &[pictured(1), plain(2), with_reply, pictured(20)]);
        let rpids: Vec<u64> = groups.iter().map(|group| group.rpid).collect();
        assert_eq!(rpids, vec![1, 12, 20]);

        let thread_groups = picture_groups(Some(&thread), &list);
        let thread_rpids: Vec<u64> = thread_groups.iter().map(|group| group.rpid).collect();
        assert_eq!(thread_rpids, vec![1, 3]);
    }

    #[test]
    fn expands_only_when_more_replies_are_hidden() {
        let mut root = comment(1, 7);
        assert!(has_hidden_replies(&root, 2));

        root.rcount = 2;
        assert!(!has_hidden_replies(&root, 2));

        assert!(!has_hidden_replies(&comment(2, 0), 0));
        assert!(has_hidden_replies(&comment(3, 3), 2));
    }

    #[test]
    fn a_thread_keeps_one_root_row_and_one_tail_row() {
        let mut thread = CommentThread::new(comment(1, 3));
        assert!(thread.more());
        assert_eq!(thread.tail_row(), 1);
        assert_eq!(thread.row_count(), 2);

        thread.append_page(reply_page(3, vec![plain(2)]));
        assert_eq!(thread.tail_row(), 2);
        assert_eq!(thread.row_count(), 3);
        assert!(thread.more());

        thread.append_page(reply_page(3, vec![plain(3), plain(4)]));
        assert!(!thread.more());
    }

    #[test]
    fn shows_all_replies_and_flattens_only_the_selected_branch_across_pages() {
        let mut thread = CommentThread::new(comment(10, 6));
        thread.append_page(reply_page(6, vec![comment(11, 2), plain(12)]));
        assert!(!thread.open(10));
        assert!(!thread.open(12));
        assert!(thread.open(11));
        assert_eq!(thread.parent().rpid, 11);
        assert!(thread.more());

        let replies =
            serde_json::from_str(r#"[{"rpid":13,"parent":"11"},{"rpid":14,"parent":12}]"#)
                .expect("different branches on the second page");
        assert_eq!(thread.append_page(reply_page(6, replies)), 1);
        assert_eq!(thread.row_count(), 3);
        assert_eq!(thread.row_of(13), Some(1));
        assert_eq!(thread.row_of(14), None);
        assert!(!thread.open(12));
        assert!(!thread.open(13));

        let replies = serde_json::from_str(r#"[{"rpid":15,"parent":13},{"rpid":16,"parent":11}]"#)
            .expect("a grandchild and a second direct reply");
        assert_eq!(thread.append_page(reply_page(6, replies)), 2);
        assert!(!thread.more());
        assert_eq!(thread.visible_replies(), &[13, 15, 16]);
        assert!(!thread.can_open(13));
        assert!(!thread.open(13));
        assert_eq!(thread.parent().rpid, 11);
        assert_eq!(thread.back(), Some(1));
        assert_eq!(thread.parent().rpid, 10);
        assert_eq!(thread.visible_replies(), &[11, 12, 13, 14, 15, 16]);
        assert!(thread.open(13));
        assert_eq!(thread.visible_replies(), &[15]);
        assert_eq!(thread.parent().rpid, 13);
        assert_eq!(
            thread.reply_to(None),
            CommentReply {
                root: 10,
                parent: 13
            }
        );
        assert_eq!(
            thread.reply_to(Some(15)),
            CommentReply {
                root: 10,
                parent: 15
            }
        );
        assert_eq!(thread.back(), Some(3));
        assert_eq!(thread.parent().rpid, 10);
        assert_eq!(thread.row_count(), 8);
        assert_eq!(thread.row_of(13), Some(3));
        assert!(thread.open(12));
        assert_eq!(thread.row_of(14), Some(1));
        assert_eq!(thread.back(), Some(2));
        assert_eq!(thread.back(), None);
    }

    #[test]
    fn duplicate_pages_do_not_hide_later_replies() {
        let mut thread = CommentThread::new(comment(10, 3));
        assert_eq!(thread.append_page(reply_page(3, vec![plain(11)])), 1);
        assert_eq!(thread.append_page(reply_page(3, vec![plain(11)])), 0);
        assert!(thread.more());
        assert_eq!(thread.root.rcount, 3);
        assert_eq!(thread.row_count(), 3);

        let replies = serde_json::from_str(r#"[{"rpid":12,"parent":11},{"rpid":13}]"#)
            .expect("replies after the repeated page");
        thread.append_page(reply_page(3, replies));
        assert!(!thread.more());
        assert_eq!(thread.visible_replies(), &[11, 12, 13]);
        assert!(thread.open(11));
        assert_eq!(thread.row_of(12), Some(1));
    }

    #[test]
    fn replies_can_arrive_before_their_parent() {
        let mut thread = CommentThread::new(comment(10, 3));
        let replies = serde_json::from_str(r#"[{"rpid":13,"parent":11},{"rpid":14,"parent":13}]"#)
            .expect("children on the first page");
        thread.append_page(reply_page(3, replies));
        assert!(thread.more());
        assert_eq!(thread.visible_replies(), &[13, 14]);
        assert!(thread.open(13));
        assert_eq!(thread.visible_replies(), &[14]);
        assert_eq!(thread.back(), Some(1));

        thread.append_page(reply_page(3, vec![plain(11)]));
        assert!(!thread.more());
        assert_eq!(thread.visible_replies(), &[13, 14, 11]);
        assert!(thread.open(11));
        assert_eq!(thread.visible_replies(), &[13, 14]);
        assert!(!thread.open(13));
        assert_eq!(thread.back(), Some(3));
        assert!(!thread.open(14));
    }

    #[test]
    fn a_late_parent_connects_earlier_replies_without_moving_visible_rows() {
        let mut thread = CommentThread::new(comment(10, 5));
        let replies = serde_json::from_str(
            r#"[{"rpid":11},{"rpid":14,"parent":13},{"rpid":12,"parent":11}]"#,
        )
        .expect("a missing intermediate reply");
        thread.append_page(reply_page(5, replies));
        assert!(thread.open(11));
        assert_eq!(thread.visible_replies(), &[12]);
        let replies = serde_json::from_str(r#"[{"rpid":13,"parent":11},{"rpid":15}]"#)
            .expect("the intermediate reply and a sibling");
        assert_eq!(thread.append_page(reply_page(5, replies)), 2);
        assert_eq!(thread.visible_replies(), &[12, 13, 14]);
        assert_eq!(thread.back(), Some(1));
        assert_eq!(thread.visible_replies(), &[11, 14, 12, 13, 15]);
    }

    #[gpui_kit::test]
    fn opens_a_single_flat_reply_view_from_the_card_header(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(800.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        let replies: Vec<Comment> = serde_json::from_str(
            r#"[{"rpid":11,"parent":10,"member":{"mid":1,"uname":"这是一条很长很长的用户名，用来验证展开回复按钮不会被挤掉"}},
                {"rpid":12,"parent":10},{"rpid":13,"parent":"11"},{"rpid":14,"parent":13}]"#,
        )
        .expect("flat reply fixture");
        panel.update(cx, |panel, cx| {
            let mut details = crate::info::VideoDetails::new(Default::default());
            details.owner_mid = 1;
            panel.details = Some(std::sync::Arc::new(details));
            panel.tab = InfoTab::Comments;
            let mut root = comment(10, 4);
            root.replies = Some(replies[..2].to_vec());
            panel.comments = vec![root];
            panel.comments_list.reset(2);
            cx.notify();
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find(("comment-replies", 10u64)).visible());
            assert!(window.try_find(("comment-open-replies", 10u64)).is_none());
        })
        .expect("only the original footer opens the main thread");

        panel.update(cx, |panel, cx| {
            let thread = loaded_thread(panel.comments[0].clone(), replies);
            panel.thread_list.reset(thread.row_count());
            panel.thread = Some(thread);
            panel.thread_selection = Some(0);
            cx.notify();
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find(("comment-open-replies", 10u64)).is_none());
            assert!(window.try_find(("comment-open-replies", 12u64)).is_none());
            let button = window.find(("comment-open-replies", 11u64)).bounds();
            let badge = window.find(("comment-up-badge", 11u64)).bounds();
            let actions = window.find(("comment-actions", 11u64)).bounds();
            assert!(button.left() >= badge.right());
            assert!(button.top() <= badge.bottom() && button.bottom() >= badge.top());
            assert!((button.right() - actions.right()).abs() <= px(1.));
            assert!(button.bottom() <= actions.top());
            assert!(window.find(("comment-open-replies", 13u64)).visible());
            assert!(window.find(("comment-actions", 14u64)).visible());
            window.click(("comment-open-replies", 11u64), cx);
            assert!(window.try_find(("comment-open-replies", 11u64)).is_none());
            assert!(window.try_find(("comment-actions", 12u64)).is_none());
            assert!(window.find(("comment-actions", 13u64)).visible());
            assert!(window.find(("comment-actions", 14u64)).visible());
            assert!(window.try_find(("comment-open-replies", 13u64)).is_none());
            window.click("comment-thread-back", cx);
            assert!(window.find(("comment-open-replies", 11u64)).visible());
            assert_eq!(panel.read(cx).thread_selection, Some(1));
            window.click(("comment-open-replies", 13u64), cx);
            assert!(window.try_find(("comment-actions", 11u64)).is_none());
            assert!(window.find(("comment-actions", 14u64)).visible());
            window.click("comment-thread-back", cx);
            assert_eq!(panel.read(cx).thread_selection, Some(3));
        })
        .expect("open either reply from the full list and return in one step");
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            assert!(panel.read(cx).comments_focused(window));
        })
        .expect("return focus to the comment list");
    }

    #[gpui_kit::test]
    fn renders_the_first_two_preview_replies(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, _| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = crate::info::InfoTab::Comments;
            let mut root = comment(10, 7);
            root.replies = Some(vec![plain(11), plain(12), plain(13)]);
            panel.comments = vec![root];
            panel.comments_list.reset(2);
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .expect("render comments");
    }

    #[gpui_kit::test]
    fn a_thread_leaves_the_comment_list_where_it_was(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, _| {
            panel.comments = vec![comment(10, 2), comment(20, 0)];
            panel.comments_list.reset(panel.comments.len() + 1);
        });

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_thread(1, false, None, window, cx)
            });
        })
        .expect("open thread");

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                assert_eq!(
                    panel.thread.as_ref().map(|thread| thread.root.rpid),
                    Some(20)
                );
                assert_eq!(panel.thread_list.item_count(), 2);
                assert!(panel.back_in_comments(window, cx));
                assert!(panel.thread.is_none());
                assert_eq!(panel.comments_list.item_count(), 3);
                assert!(!panel.back_in_comments(window, cx));
            });
        })
        .expect("close thread");
    }

    struct EmotePickerHarness {
        panel: Entity<InfoPanel>,
    }

    impl Render for EmotePickerHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .child(div().id("emote-picker-probe").test_support().size(px(10.)))
                .child(
                    self.panel
                        .update(cx, |panel, cx| panel.render_emote_picker(cx)),
                )
        }
    }

    #[gpui_kit::test]
    fn renders_text_emotes_in_the_picker(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(|cx| {
            assert!(rigili_core::emotes::start(cx));
            rigili_core::emotes::succeed(
                cx,
                EmotePanel {
                    packages: Some(vec![EmotePackage {
                        text: "颜文字".into(),
                        url: String::new(),
                        emote: Some(vec![EmoteItem {
                            text: "(╯°□°）╯︵ ┻━┻".into(),
                            url: "(╯°□°）╯︵ ┻━┻".into(),
                        }]),
                    }]),
                },
            );
            assert_eq!(rigili_core::emotes::packages(cx).len(), 1);
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    let panel = cx.new(|cx| InfoPanel::new(selections, cx));
                    cx.new(|_| EmotePickerHarness { panel })
                },
            )
            .expect("open emote picker window")
        });

        let bounds = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.render_frame(cx);
                window.find("emote-picker-probe").bounds();
                window.find(("comment-emote-item", 0u64)).bounds()
            })
            .expect("emote item bounds");
        assert!(bounds.size.width >= px(32.));
    }

    #[gpui_kit::test]
    fn fits_eight_emotes_per_row(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(|cx| {
            assert!(rigili_core::emotes::start(cx));
            let emotes = (0..9)
                .map(|index| EmoteItem {
                    text: format!("[{index}]"),
                    url: String::new(),
                })
                .collect();
            rigili_core::emotes::succeed(
                cx,
                EmotePanel {
                    packages: Some(vec![EmotePackage {
                        text: "小黄脸".into(),
                        url: String::new(),
                        emote: Some(emotes),
                    }]),
                },
            );
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(400.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    let panel = cx.new(|cx| InfoPanel::new(selections, cx));
                    cx.new(|_| EmotePickerHarness { panel })
                },
            )
            .expect("open emote picker window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let first = window.find(("comment-emote-item", 0u64)).bounds();
            let eighth = window.find(("comment-emote-item", 7u64)).bounds();
            let ninth = window.find(("comment-emote-item", 8u64)).bounds();
            assert_eq!(first.top(), eighth.top());
            assert!(ninth.top() > first.top());
        })
        .expect("emote row bounds");
    }

    #[gpui_kit::test]
    fn opens_and_closes_the_emote_picker(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        // A loaded (empty) list keeps the picker from reaching for the network.
        cx.update(|cx| {
            assert!(rigili_core::emotes::start(cx));
            rigili_core::emotes::succeed(cx, Default::default());
        });
        let (_, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.set_emote_picker_open(true, cx);
            assert!(panel.emote_open);

            panel.set_emote_picker_open(false, cx);
            assert!(!panel.emote_open);

            panel.set_emote_picker_open(true, cx);
            panel.close_emote_picker();
            assert!(!panel.emote_open);
        });
    }

    #[test]
    fn retains_a_bounded_page_window() {
        let mut pages = VecDeque::from(vec![20; COMMENT_RETAIN_PAGES]);
        assert_eq!(drain_front_pages(&mut pages), (0, 0));
        assert_eq!(pages.len(), COMMENT_RETAIN_PAGES);

        let mut pages = VecDeque::from(vec![20; COMMENT_RETAIN_PAGES + 2]);
        assert_eq!(drain_front_pages(&mut pages), (2, 40));
        assert_eq!(pages.len(), COMMENT_RETAIN_PAGES);

        let mut pages = VecDeque::from(vec![20; COMMENT_RETAIN_PAGES + 3]);
        assert_eq!(drain_back_pages(&mut pages), (3, 60));
        assert_eq!(pages.len(), COMMENT_RETAIN_PAGES);
    }

    #[gpui_kit::test]
    fn switches_the_comment_sort(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (_, panel) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(500.), px(500.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let selections = InfoSelections::new(window, cx);
                        cx.new(|cx| InfoPanel::new(selections, cx))
                    },
                )
            })
            .expect("open info panel window");

        panel.update(cx, |panel, cx| {
            assert_eq!(panel.comment_sort, CommentSort::Hot);
            panel.set_comment_sort(CommentSort::Latest, cx);
            assert_eq!(panel.comment_sort, CommentSort::Latest);
        });
    }

    #[gpui_kit::test]
    fn keyboard_navigation_steps_and_opens_comments(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.tab = InfoTab::Comments;
            panel.comments = vec![comment(10, 2), comment(20, 0), comment(30, 0)];
            panel.comments_list.reset(4);

            panel.step_comment_selection(1, cx);
            assert_eq!(panel.comments_selection, Some(0));
            panel.step_comment_selection(1, cx);
            assert_eq!(panel.comments_selection, Some(1));
            panel.step_comment_selection(1, cx);
            assert_eq!(panel.comments_selection, Some(2));
            panel.step_comment_selection(1, cx);
            assert_eq!(panel.comments_selection, Some(2));
            panel.step_comment_selection(-3, cx);
            assert_eq!(panel.comments_selection, Some(0));
        });

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.open_selected_thread(window, cx);
                assert_eq!(
                    panel.thread.as_ref().map(|thread| thread.root.rpid),
                    Some(10)
                );
                assert_eq!(panel.thread_selection, Some(0));

                let count = {
                    let thread = panel.thread.as_mut().expect("open thread");
                    let mut first = plain(11);
                    first.rcount = 1;
                    let mut child = plain(111);
                    child.replies = Some(vec![plain(112)]);
                    first.replies = Some(vec![child]);
                    thread.append_page(reply_page(4, vec![first, plain(12)]));
                    assert_eq!(thread.visible_replies(), &[11, 111, 112, 12]);
                    thread.row_count()
                };
                panel.thread_list.reset(count);
                panel.open_selected_thread(window, cx);
                assert_eq!(panel.thread_list.item_count(), count);

                panel.step_comment_selection(1, cx);
                assert_eq!(panel.thread_selection, Some(1));
                assert_eq!(panel.comments_selection, Some(0));
                panel.open_selected_thread(window, cx);
                let thread = panel.thread.as_ref().expect("nested replies");
                assert_eq!(thread.parent().rpid, 11);
                assert_eq!(thread.visible_replies(), &[111, 112]);
                assert_eq!(panel.thread_list.item_count(), 4);
                panel.step_comment_selection(1, cx);
                panel.open_selected_thread(window, cx);
                assert_eq!(panel.thread_selection, Some(1));
                assert_eq!(panel.thread_list.item_count(), 4);
                assert!(panel.back_in_comments(window, cx));
                assert_eq!(
                    panel.thread.as_ref().map(|thread| thread.parent().rpid),
                    Some(10)
                );
                assert_eq!(panel.thread_selection, Some(1));
                panel.step_comment_selection(3, cx);
                assert_eq!(panel.thread_selection, Some(4));
                panel.step_comment_selection(-5, cx);
                assert_eq!(panel.thread_selection, Some(0));

                assert!(panel.back_in_comments(window, cx));
                assert!(panel.thread.is_none());
                assert_eq!(panel.thread_selection, None);
                assert_eq!(panel.comments_selection, Some(0));
            });
        })
        .expect("open and close the thread");
    }

    #[gpui_kit::test]
    fn toggles_the_selected_comment_expansion(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (_, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.tab = InfoTab::Comments;
            panel.comments = vec![comment(10, 0), comment(20, 2)];
            panel.comments_list.reset(3);
            panel.comments_selection = Some(1);

            panel.toggle_selected_comment_expand(cx);
            assert!(panel.expanded_comments.contains(&20));
            assert!(!panel.expanded_comments.contains(&10));

            panel.toggle_selected_comment_expand(cx);
            assert!(!panel.expanded_comments.contains(&20));

            panel.thread = Some(loaded_thread(comment(10, 1), vec![comment(30, 0)]));
            panel.thread_selection = Some(1);
            panel.toggle_selected_comment_expand(cx);
            assert!(panel.expanded_comments.contains(&30));
        });
    }

    #[gpui_kit::test]
    fn keeps_the_selected_comment_across_page_trims(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let (_, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, _| {
            panel.comments = (1..=30u64).map(plain).collect();
            panel.comments_list.reset(31);
            panel.comments_selection = Some(25);
            panel.comments_pages = VecDeque::from(vec![10; COMMENT_RETAIN_PAGES + 2]);

            panel.trim_front_pages();
            assert_eq!(panel.comments.len(), 10);
            assert_eq!(panel.comments_selection, Some(5));

            panel.comments.truncate(5);
            panel.comments_list.reset(6);
            panel.clamp_comments_selection();
            assert_eq!(panel.comments_selection, Some(4));
        });
    }

    #[gpui_kit::test]
    fn keyboard_navigation_keeps_the_selected_comment_visible(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(500.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, _| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = (1..=20u64).map(plain).collect();
            panel.comments_list.reset(21);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
        });

        draw(cx, window);
        for _ in 0..8 {
            panel.update(cx, |panel, cx| panel.step_comment_selection(1, cx));
            draw(cx, window);
        }

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.comments_selection, Some(8));
            assert!(
                panel.comments_list.logical_scroll_top().item_ix > 0,
                "the comment list did not follow the selection"
            );
        });
    }

    #[gpui_kit::test]
    fn expanding_the_selected_comment_keeps_its_bottom_visible(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(500.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = vec![long_comment(1)];
            panel.comments_list.reset(2);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
            cx.notify();
        });
        draw(cx, window);

        panel.update(cx, |panel, cx| panel.toggle_selected_comment_expand(cx));
        draw(cx, window);
        draw(cx, window);

        panel.read_with(cx, |panel, _| {
            assert!(panel.expanded_comments.contains(&1));
            assert_row_bottom_visible(&panel.comments_list, 0, "expanded");
        });
    }

    #[gpui_kit::test]
    fn comment_navigation_only_scrolls_when_a_comment_is_clipped(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(500.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, _| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = std::iter::once(tall_comment(1))
                .chain((2..=20u64).map(plain))
                .collect();
            panel.comments_list.reset(21);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
        });
        draw(cx, window);

        step_and_check(cx, window, &panel, 1);
        step_and_check(cx, window, &panel, 1);
        for _ in 0..4 {
            step_and_check(cx, window, &panel, -1);
            step_and_check(cx, window, &panel, 1);
        }
    }

    #[gpui_kit::test]
    fn stepping_through_tall_comments_keeps_their_bottom_visible(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(750.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = (1..=12u64)
                .map(|rpid| {
                    let mut comment = long_comment(rpid);
                    comment.replies = Some(vec![plain(rpid * 100)]);
                    comment.rcount = 1;
                    comment
                })
                .collect();
            panel.comments_list.reset(13);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
            cx.notify();
        });
        draw(cx, window);

        for step in 1..8 {
            panel.update(cx, |panel, cx| panel.step_comment_selection(1, cx));
            draw(cx, window);
            panel.read_with(cx, |panel, _| {
                let index = panel.comments_selection.expect("a comment is selected");
                assert_row_bottom_visible(&panel.comments_list, index, &format!("step {step}"));
            });
        }
    }

    #[gpui_kit::test]
    fn stepping_through_tall_thread_replies_keeps_their_bottom_visible(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(750.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.thread = Some(loaded_thread(
                long_comment(1),
                (2..=4u64).map(long_comment).collect(),
            ));
            panel.thread_selection = Some(0);
            panel.thread_list.reset(5);
            cx.notify();
        });
        draw(cx, window);

        for step in 1..4 {
            panel.update(cx, |panel, cx| panel.step_comment_selection(1, cx));
            draw(cx, window);
            panel.read_with(cx, |panel, _| {
                let index = panel.thread_selection.expect("a thread row is selected");
                assert_row_bottom_visible(&panel.thread_list, index, &format!("step {step}"));
            });
        }
    }

    #[gpui_kit::test]
    fn stepping_to_a_comment_remeasured_taller_keeps_its_bottom_visible(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(750.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = (1..=40u64)
                .map(|rpid| {
                    let mut comment = plain(rpid);
                    comment.content.message = "第 1 行\n第 2 行".into();
                    comment
                })
                .collect();
            panel.comments_list.reset(41);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
            cx.notify();
        });
        draw(cx, window);

        panel.update(cx, |panel, _| {
            panel.comments[5].content.message = (0..48)
                .map(|line| format!("第 {line} 行评论内容"))
                .collect::<Vec<_>>()
                .join("\n");
        });

        for _ in 0..5 {
            step_and_check(cx, window, &panel, 1);
        }
    }

    #[gpui_kit::test]
    fn stepping_to_a_picture_comment_keeps_its_bottom_border_visible(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(rigili_core::client::init);
        let (window, panel) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(750.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| InfoPanel::new(selections, cx))
                },
            )
            .expect("open info panel window")
        });

        panel.update(cx, |panel, cx| {
            panel.details = Some(std::sync::Arc::new(crate::info::VideoDetails::new(
                Default::default(),
            )));
            panel.tab = InfoTab::Comments;
            panel.comments = (1..=20u64)
                .map(|rpid| {
                    let mut comment = plain(rpid);
                    if rpid == 3 {
                        comment.content.message = "看图".into();
                        comment.content.pictures = vec![CommentPicture {
                            img_src: "//i0.hdslb.com/bfs/new_dyn/picture.png".into(),
                            img_width: 800,
                            img_height: 1200,
                        }];
                        comment.replies = Some(vec![plain(31), plain(32)]);
                        comment.rcount = 2;
                    } else {
                        comment.content.message = "第 1 行\n第 2 行".into();
                    }
                    comment
                })
                .collect();
            panel.comments_list.reset(21);
            panel.comments_loaded = true;
            panel.comments_selection = Some(0);
            cx.notify();
        });
        draw(cx, window);

        for _ in 0..3 {
            step_and_check(cx, window, &panel, 1);
        }
    }

    fn long_comment(rpid: u64) -> Comment {
        let mut comment = plain(rpid);
        comment.content.message = (0..48)
            .map(|line| format!("第 {line} 行评论内容"))
            .collect::<Vec<_>>()
            .join("\n");
        comment
    }

    fn tall_comment(rpid: u64) -> Comment {
        let mut comment = plain(rpid);
        comment.content.message = (0..24)
            .map(|line| format!("第 {line} 行评论内容"))
            .collect::<Vec<_>>()
            .join("\n");
        comment
    }

    fn step_and_check(
        cx: &mut TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        panel: &Entity<InfoPanel>,
        delta: isize,
    ) {
        let (before, target_visible) = panel.read_with(cx, |panel, _| {
            let target = panel.comments_selection.map_or(0, |index| {
                (index as isize + delta).clamp(0, panel.comments.len() as isize - 1) as usize
            });
            let viewport = panel.comments_list.viewport_bounds();
            let visible = painted_row(&panel.comments_list, target).map(|row| {
                row.top() >= viewport.top() + LIST_PADDING.top
                    && row.bottom() <= viewport.bottom() - LIST_PADDING.bottom
            });
            (panel.comments_list.logical_scroll_top(), visible)
        });

        panel.update(cx, |panel, cx| panel.step_comment_selection(delta, cx));
        draw(cx, window);

        panel.read_with(cx, |panel, _| {
            if target_visible == Some(true) {
                assert_eq!(
                    panel.comments_list.logical_scroll_top(),
                    before,
                    "stepping to a comment that is already visible must not scroll"
                );
            }
            let index = panel.comments_selection.expect("a comment is selected");
            let bounds = painted_row(&panel.comments_list, index)
                .expect("the selected comment must be rendered");
            let viewport = panel.comments_list.viewport_bounds();
            let fits =
                bounds.size.height <= viewport.size.height - LIST_PADDING.top - LIST_PADDING.bottom;
            assert!(
                bounds.bottom() <= viewport.bottom() - LIST_PADDING.bottom + px(1.)
                    && (!fits || bounds.top() >= viewport.top() + LIST_PADDING.top),
                "selected {index} at {bounds:?} in {viewport:?} with scroll {:?}",
                panel.comments_list.logical_scroll_top()
            );
        });
    }

    fn painted_row(list: &ListState, index: usize) -> Option<Bounds<Pixels>> {
        let row = list.bounds_for_item(index)?;
        Some(Bounds::new(
            row.origin + point(px(0.), LIST_PADDING.top),
            row.size,
        ))
    }

    fn assert_row_bottom_visible(list: &ListState, index: usize, what: &str) {
        let bounds = painted_row(list, index).expect("the selected row must be rendered");
        let viewport = list.viewport_bounds();
        assert!(
            bounds.bottom() <= viewport.bottom() - LIST_PADDING.bottom + px(1.),
            "{what} selected {index} at {bounds:?} in {viewport:?} with scroll {:?}",
            list.logical_scroll_top()
        );
    }

    fn draw(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("draw info panel");
        cx.run_until_parked();
    }
}

use std::collections::{HashMap, HashSet, VecDeque, hash_map::Entry};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cpui::{Bitmap, IconName, Key, Rect, Shortcut, Ui};
use rigili_bilibili::api::comment::{CommentDialogPage, CommentReply, CommentSort};
use rigili_bilibili::{ApiError, Client, Comment, CommentPage, CommentPicture, original_image};

use crate::tooltip::{self, Hint};
use crate::{
    Covers, Target, clipboard,
    covers::Picture,
    player::{sidebar_card, sidebar_expand},
    request::{ApiAction, Job},
};

const MAX_CHARS: usize = 1000;
const PREVIEWS: usize = 2;
const REPLY_BATCH: usize = 12;
const CHAIN_LIMIT: usize = 8;
const REPLY_PAGE_BUDGET: u8 = 3;
const REPLY_DWELL: Duration = Duration::from_millis(500);
const RECENT_THREADS: usize = 8;
const CACHED_REPLIES: usize = 160;
const COLLAPSED_LINES: usize = 6;
const LINE_HEIGHT: f32 = 22.0;
const EMOTE_SIZE: f32 = 20.;
const AUTHOR_LIKE: &str = "UP主觉得很赞";
const BADGE_PADDING: f32 = 4.;
const PICTURE_LIMIT: usize = 9;
const PREVIEW_MARGIN: f32 = 16.;
const PREVIEW_PADDING: f32 = 12.;
const PREVIEW_GAP: f32 = 8.;
const PREVIEW_MIN: (f32, f32) = (260., 96.);
const THUMB_LIMIT: usize = 32;

#[derive(Default)]
pub(crate) struct Comments {
    aid: u64,
    account: Option<u64>,
    sort: CommentSort,
    roots: Feed,
    thread: Option<Feed>,
    recent: VecDeque<Feed>,
    preview_counts: HashMap<u64, ReplyCount>,
    lookup: Option<ReplyLookup>,
    attempted: HashSet<(u64, PageRequest)>,
    restore: Option<(usize, f32)>,
    top: Option<(usize, f32)>,
    focus_draft: bool,
    draft_input: Option<cpui::Response>,
    navigating: bool,
    expanded: HashSet<u64>,
    reveal_card: Option<u64>,
    reveal_row: Option<(usize, u64)>,
    like: Option<Like>,
    post: ApiAction<(Option<CommentReply>, Option<Comment>)>,
    viewer: Option<Viewer>,
}

pub(crate) enum Event {
    Open(Target),
    CopyPicture {
        bitmap: Bitmap,
        gif: Option<Arc<[u8]>>,
    },
}

struct Like {
    id: u64,
    liked: bool,
    job: Job<Result<(), ApiError>>,
}

struct ReplyLookup {
    root: u64,
    request: PageRequest,
    load: ApiAction<LoadedPage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplyCount {
    Exact(u64),
    AtLeast(u64),
    Unknown,
}

impl ReplyCount {
    fn direct(count: usize, complete: bool) -> Self {
        match (count, complete) {
            (n, true) => Self::Exact(n as u64),
            (0, false) => Self::Unknown,
            (n, false) => Self::AtLeast(n as u64),
        }
    }

    fn labels(self) -> (String, String) {
        match self {
            Self::Unknown => (String::new(), "查看回复".into()),
            Self::Exact(0) => (String::new(), "进入讨论".into()),
            Self::Exact(n) => (n.to_string(), format!("{n} 条回复")),
            Self::AtLeast(n) => (format!("{n}+"), format!("至少 {n} 条回复")),
        }
    }
}

#[derive(Default)]
struct Feed {
    root: u64,
    items: HashMap<u64, Comment>,
    order: Vec<u64>,
    children: HashMap<u64, Vec<u64>>,
    dialogs: HashMap<u64, DialogCursor>,
    preview_roots: HashMap<u64, u64>,
    view: Discussion,
    history: Vec<Discussion>,
    saved_drafts: HashMap<u64, String>,
    page: u32,
    total: u64,
    more: bool,
    failed: bool,
    load: ApiAction<LoadedPage>,
}

enum DialogCursor {
    Next(u64),
    Complete(u64),
    Unavailable,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum PageRequest {
    Number(u32),
    Dialog { id: u64, min_floor: u64 },
}

impl PageRequest {
    async fn load(
        self,
        client: Arc<Client>,
        aid: u64,
        root: u64,
        sort: CommentSort,
    ) -> Result<LoadedPage, ApiError> {
        match self {
            Self::Number(page) => {
                let page = if root == 0 {
                    client.comments(1, &aid.to_string(), page, sort).await?
                } else {
                    client.comment_replies(aid, root, page).await?
                };
                Ok(LoadedPage::Numbered(page))
            }
            Self::Dialog { id, min_floor } => {
                let page = client.comment_dialog(aid, root, id, min_floor).await?;
                Ok(LoadedPage::Dialog {
                    id,
                    min_floor,
                    page,
                })
            }
        }
    }
}

enum LoadedPage {
    Numbered(CommentPage),
    Dialog {
        id: u64,
        min_floor: u64,
        page: Option<CommentDialogPage>,
    },
}

#[derive(Clone, Copy)]
struct DiscussionRow {
    id: u64,
    depth: usize,
}

#[derive(Default)]
struct Discussion {
    parent: u64,
    preview_dialog: u64,
    target: usize,
    pages_left: u8,
    position: (usize, f32),
    selected: Option<usize>,
    rows: Vec<DiscussionRow>,
    draft_parent: u64,
    draft: String,
}

impl Discussion {
    fn new(root: u64, parent: u64) -> Self {
        Self {
            parent,
            target: REPLY_BATCH,
            pages_left: REPLY_PAGE_BUDGET,
            selected: (root != 0).then_some(usize::from(parent != root)),
            rows: Self::prefix(root, parent),
            draft_parent: parent,
            ..Self::default()
        }
    }

    fn prefix(root: u64, parent: u64) -> Vec<DiscussionRow> {
        let mut rows = Vec::new();
        if root != 0 {
            rows.push(DiscussionRow { id: root, depth: 0 });
            if parent != root {
                rows.push(DiscussionRow {
                    id: parent,
                    depth: 0,
                });
            }
        }
        rows
    }

    fn replace_rows(&mut self, rows: Vec<DiscussionRow>) {
        let relocate = |mut index: usize| {
            while let Some(previous) = self.rows.get(index) {
                if let Some(current) = rows.iter().position(|row| row.id == previous.id) {
                    return current;
                }
                if previous.depth <= 1 {
                    break;
                }
                index -= 1;
            }
            index.min(rows.len().saturating_sub(1))
        };
        self.selected = self.selected.map(relocate);
        self.position.0 = relocate(self.position.0);
        self.rows = rows;
    }
}

impl Feed {
    fn thread(root: &Comment, parent: u64) -> Self {
        let mut view = Discussion::new(root.rpid, parent);
        if let Some(reply) = root.replies().iter().find(|reply| reply.rpid == parent) {
            view.preview_dialog = reply.dialog;
        }
        Self {
            root: root.rpid,
            total: root.rcount,
            view,
            ..Self::default()
        }
    }

    fn save_draft(&mut self) {
        if !self.view.draft.is_empty() {
            self.saved_drafts
                .insert(self.view.draft_parent, std::mem::take(&mut self.view.draft));
        }
    }

    fn set_draft_parent(&mut self, id: u64) {
        self.save_draft();
        self.view.draft = self.saved_drafts.remove(&id).unwrap_or_default();
        self.view.draft_parent = id;
    }

    fn switch(&mut self, mut next: Discussion) -> Discussion {
        let request = self.next_page();
        self.save_draft();
        next.draft = self
            .saved_drafts
            .remove(&next.draft_parent)
            .unwrap_or_default();
        let previous = std::mem::replace(&mut self.view, next);
        self.rebuild_rows();
        if request != self.next_page() {
            self.load.cancel();
            self.failed = false;
        }
        previous
    }

    fn dialog_id(&self) -> u64 {
        self.cached_dialog(self.view.parent, self.view.preview_dialog)
    }

    fn cached_dialog(&self, id: u64, fallback: u64) -> u64 {
        self.items
            .get(&id)
            .filter(|c| c.dialog != 0)
            .map_or(fallback, |c| c.dialog)
    }

    fn next_page(&self) -> Option<PageRequest> {
        let numbered = (self.page == 0 || self.more)
            .then_some(PageRequest::Number(self.page.saturating_add(1)));
        let id = self.dialog_id();
        match self.dialogs.get(&id) {
            Some(DialogCursor::Complete(_)) => None,
            Some(DialogCursor::Next(floor)) => Some(PageRequest::Dialog {
                id,
                min_floor: *floor,
            }),
            None if id != 0 && numbered.is_some() => Some(PageRequest::Dialog { id, min_floor: 0 }),
            _ => numbered,
        }
    }

    fn page_after_post(&mut self, dialog: u64) -> PageRequest {
        if dialog != 0 && !matches!(self.dialogs.get(&dialog), Some(DialogCursor::Unavailable)) {
            let min_floor = match self.dialogs.get(&dialog) {
                Some(DialogCursor::Complete(floor) | DialogCursor::Next(floor)) => *floor,
                _ => 0,
            };
            self.dialogs.insert(dialog, DialogCursor::Next(min_floor));
            return PageRequest::Dialog {
                id: dialog,
                min_floor,
            };
        }
        if !self.more {
            self.page = self.page.saturating_sub(1);
            self.more = true;
        }
        PageRequest::Number(self.page.saturating_add(1))
    }

    fn extend_replies(&mut self) {
        self.view.target = self.visible().len() + REPLY_BATCH;
        self.view.pages_left = REPLY_PAGE_BUDGET;
    }

    fn can_prefetch(&self) -> bool {
        self.root != 0
            && !self.failed
            && !self.load.is_pending()
            && self.visible().len() >= self.view.target
            && self.next_page().is_some()
    }

    fn take_request(&mut self, manual: bool) -> Option<PageRequest> {
        if self.load.is_pending() || (self.failed && !manual) {
            return None;
        }
        let request = self.next_page()?;
        if self.root == 0 {
            if !manual && self.page != 0 {
                return None;
            }
        } else {
            if manual {
                self.extend_replies();
            }
            if self.visible().len() >= self.view.target || self.view.pages_left == 0 {
                return None;
            }
            self.view.pages_left -= 1;
        }
        self.failed = false;
        Some(request)
    }

    fn poll(&mut self) -> bool {
        let Some(result) = self.load.poll() else {
            return false;
        };
        let Ok(page) = result else {
            self.failed = true;
            return false;
        };
        self.apply(page);
        true
    }

    fn apply(&mut self, page: LoadedPage) {
        match page {
            LoadedPage::Numbered(page) => self.append(page),
            LoadedPage::Dialog {
                id,
                min_floor,
                page,
            } => self.append_dialog(id, min_floor, page),
        }
    }

    fn append_dialog(&mut self, id: u64, min_floor: u64, page: Option<CommentDialogPage>) {
        let Some(page) = page else {
            self.dialogs.insert(id, DialogCursor::Unavailable);
            return;
        };
        for mut reply in page.replies {
            if reply.parent == 0
                || reply.parent == self.root
                || (reply.dialog != 0 && reply.dialog != id)
            {
                continue;
            }
            reply.dialog = id;
            self.insert(reply, self.root);
        }
        self.total = self.total.max(self.order.len() as u64);
        self.dialogs.insert(
            id,
            page.next_floor
                .map_or(DialogCursor::Complete(min_floor), DialogCursor::Next),
        );
        self.replies_changed();
    }

    fn append(&mut self, page: CommentPage) {
        let replies = page.replies.unwrap_or_default();
        let count = replies.len();
        let previous = self.order.len();
        for comment in replies {
            self.insert(comment, self.root);
        }
        if self.order.len() == previous {
            self.view.pages_left = 0;
        }
        self.page = self.page.saturating_add(1).max(page.page.num);
        let loaded = self.order.len() as u64;
        let reported = if self.root == 0 || page.page.count == 0 {
            page.page.count.max(page.page.acount)
        } else {
            page.page.count
        };
        if reported > 0 {
            self.total = reported;
        }
        let page_size = match page.page.size {
            0 => 20,
            size => size as usize,
        };
        let limit = if page.page.count == 0 {
            self.total
        } else {
            page.page.count
        };
        self.more = count > 0
            && self.page < u32::MAX
            && (loaded < limit || (reported == 0 && count >= page_size));
        self.total = if count == 0 {
            loaded
        } else {
            self.total.max(loaded)
        };
        self.replies_changed();
    }

    fn replies_changed(&mut self) {
        if self.root != 0 && self.page != 0 && !self.more {
            let top = self.children.entry(self.root).or_default();
            top.retain(|id| self.items[id].parent == self.root);
            top.extend(self.order.iter().copied().filter(|id| {
                let parent = self.items[id].parent;
                parent != self.root && !self.items.contains_key(&parent)
            }));
        }
        self.rebuild_rows();
    }

    fn insert(&mut self, mut comment: Comment, container: u64) {
        let id = comment.rpid;
        if comment.parent == 0 {
            comment.parent = container;
        }
        if id == 0 || id == self.root || id == comment.parent {
            return;
        }
        let embedded = if self.root != 0 {
            comment.replies.take()
        } else {
            None
        };
        let entry = self.items.entry(id).and_modify(|cached| {
            if cached.dialog == 0 {
                cached.dialog = comment.dialog;
            }
        });
        if let Entry::Vacant(slot) = entry {
            self.order.push(id);
            if self.root != 0 {
                self.children.entry(comment.parent).or_default().push(id);
            } else {
                for preview in comment.replies().iter().take(PREVIEWS) {
                    self.preview_roots.insert(preview.rpid, id);
                }
            }
            slot.insert(comment);
        }
        for child in embedded.into_iter().flatten() {
            self.insert(child, id);
        }
    }

    fn can_open(&self, id: u64) -> bool {
        id != 0
            && id != self.root
            && id != self.view.parent
            && !self.history.iter().any(|view| view.parent == id)
    }

    fn direct_count(&self, c: &Comment) -> ReplyCount {
        let dialog = self.cached_dialog(c.rpid, c.dialog);
        let complete = match self.dialogs.get(&dialog) {
            Some(DialogCursor::Complete(_)) => true,
            Some(DialogCursor::Next(_)) => false,
            _ => self.page > 0 && !self.more,
        };
        ReplyCount::direct(self.children.get(&c.rpid).map_or(0, Vec::len), complete)
    }

    fn reply_to(&self) -> Option<CommentReply> {
        (self.root != 0).then_some(CommentReply {
            root: self.root,
            parent: self.view.draft_parent,
        })
    }

    fn visible(&self) -> &[u64] {
        if self.root == 0 {
            &self.order
        } else {
            self.children
                .get(&self.view.parent)
                .map_or(&[], Vec::as_slice)
        }
    }

    fn rebuild_rows(&mut self) {
        if self.root == 0 || self.view.parent == 0 {
            return;
        }
        let mut rows = Discussion::prefix(self.root, self.view.parent);
        for &first in self.visible() {
            let mut id = first;
            for depth in 1..=CHAIN_LIMIT {
                if id == self.root || id == self.view.parent {
                    break;
                }
                rows.push(DiscussionRow { id, depth });
                let Some(&[child]) = self.children.get(&id).map(Vec::as_slice) else {
                    break;
                };
                id = child;
            }
        }
        self.view.replace_rows(rows);
    }

    fn rows(&self) -> impl Iterator<Item = u64> + '_ {
        let roots = if self.root == 0 {
            self.order.as_slice()
        } else {
            &[]
        };
        roots
            .iter()
            .copied()
            .chain(self.view.rows.iter().map(|row| row.id))
    }

    fn row_count(&self) -> usize {
        if self.root == 0 {
            self.order.len()
        } else {
            self.view.rows.len()
        }
    }

    fn step(&mut self, first: usize, delta: isize) -> Option<usize> {
        let last = self.row_count().checked_sub(1)?;
        let next = self
            .view
            .selected
            .map_or(first, |row| row.saturating_add_signed(delta))
            .min(last);
        self.view.selected = Some(next);
        Some(next)
    }

    fn selected_id(&self) -> Option<u64> {
        self.view.selected.and_then(|row| self.row_id(row))
    }

    fn row_id(&self, index: usize) -> Option<u64> {
        if self.root == 0 {
            self.order.get(index).copied()
        } else {
            self.view.rows.get(index).map(|row| row.id)
        }
    }

    fn tail(&self, ui: &mut Ui<'_>) -> bool {
        let mut fetch = false;
        ui.row()
            .w_fill()
            .justify_center()
            .py(12)
            .gap(6)
            .children(|ui| {
                if self.load.is_pending() || (self.root == 0 && self.page == 0 && !self.failed) {
                    ui.text("加载中…").text_sm().muted();
                } else if self.failed {
                    ui.text("加载失败").text_sm().muted();
                    fetch = ui.button("重试").small().outline().clicked();
                } else if self.next_page().is_some() {
                    let label = if self.root == 0 {
                        "加载更多评论"
                    } else {
                        "加载更多回复"
                    };
                    fetch = ui.button(label).small().outline().clicked();
                } else {
                    let label = match (self.root == 0, self.visible().is_empty()) {
                        (true, true) => "暂无评论",
                        (true, false) => "没有更多评论",
                        (false, true) => "暂无回复",
                        (false, false) => "没有更多回复",
                    };
                    ui.text(label).text_sm().muted();
                }
            });
        fetch
    }
}

struct Viewer {
    source: Option<Arc<str>>,
    id: u64,
    index: usize,
    view: PictureView,
}

#[derive(Default)]
struct PictureGroups {
    previous: Option<(usize, u64)>,
    next: Option<(usize, u64)>,
}

#[derive(Default)]
struct PictureView {
    zoom: Option<f32>,
    pan: (f32, f32),
    drag: Option<(f32, f32)>,
}

impl PictureView {
    const MIN: f32 = 0.05;
    const MAX: f32 = 4.0;

    fn viewport(&self, image: (u32, u32), window: (f32, f32), header: f32) -> (f32, f32) {
        let inset = 2. * (PREVIEW_MARGIN + PREVIEW_PADDING);
        let available = (
            (window.0 - inset).max(1.),
            (window.1 - inset - header - PREVIEW_GAP).max(1.),
        );
        let fit = fit_scale(image, available);
        let scale = self.scale(fit).max(fit);
        (
            (image.0 as f32 * scale).max(PREVIEW_MIN.0).min(available.0),
            (image.1 as f32 * scale).max(PREVIEW_MIN.1).min(available.1),
        )
    }

    fn scale(&self, fit: f32) -> f32 {
        self.zoom
            .unwrap_or(fit)
            .clamp(fit.min(Self::MIN), Self::MAX)
    }

    fn zoom_by(&mut self, fit: f32, factor: f32) {
        let old = self.scale(fit);
        let new = (old * factor).clamp(fit.min(Self::MIN), Self::MAX);
        self.zoom = Some(new);
        self.pan = (self.pan.0 * (new / old), self.pan.1 * (new / old));
        self.drag = None;
    }

    fn clamp_pan(&mut self, (w, h): (f32, f32), (width, height): (f32, f32)) -> bool {
        let x = (w - width).max(0.0) / 2.0;
        let y = (h - height).max(0.0) / 2.0;
        self.pan = (self.pan.0.clamp(-x, x), self.pan.1.clamp(-y, y));
        x > 0.0 || y > 0.0
    }

    fn drag_to(&mut self, (x, y): (f32, f32)) {
        if let Some((last_x, last_y)) = self.drag.replace((x, y)) {
            self.pan.0 += x - last_x;
            self.pan.1 += y - last_y;
        }
    }

    fn show(&mut self, ui: &mut Ui<'_>, picture: &Picture, bounds: (f32, f32)) {
        let (w, h) = picture.original.size();
        let fit = fit_scale((w, h), bounds);
        let scale = self.scale(fit);
        let size = ((w as f32 * scale).max(1.0), (h as f32 * scale).max(1.0));
        let movable = self.clamp_pan(size, bounds);
        let bitmap = picture.for_display(size, ui.scale_factor() * ui.subtree_scale());
        let (_, stage) = ui
            .column()
            .size(bounds.0, bounds.1)
            .overflow_hidden()
            .bg_muted()
            .children_with_response(|ui| {
                ui.image(bitmap)
                    .absolute()
                    .left((bounds.0 - size.0) / 2.0 + self.pan.0)
                    .top((bounds.1 - size.1) / 2.0 + self.pan.1)
                    .size(size.0, size.1)
                    .alt("评论图片预览");
            });
        if movable {
            ui.grab(&stage);
        }
        if let Some(pinch) = ui.pinch_on(&stage) {
            self.zoom_by(fit, pinch.factor);
            let offset = 1.0 - self.scale(fit) / scale;
            self.pan.0 += offset * (pinch.center.0 - bounds.0 / 2.0);
            self.pan.1 += offset * (pinch.center.1 - bounds.1 / 2.0);
            ui.request_repaint();
        } else if movable
            && stage.pressed()
            && let Some(pointer) = ui.pointer()
        {
            ui.set_cursor(cpui::CursorIcon::Grabbing);
            let before = self.pan;
            self.drag_to(pointer);
            self.clamp_pan(size, bounds);
            if self.pan != before {
                ui.request_repaint();
            }
        } else {
            self.drag = None;
            if movable && stage.hovered() {
                ui.set_cursor(cpui::CursorIcon::Grab);
                let input = ui.input();
                if !input.command && (input.scroll_x, input.scroll) != (0., 0.) {
                    let before = self.pan;
                    self.pan.0 -= input.scroll_x;
                    self.pan.1 -= input.scroll;
                    self.clamp_pan(size, bounds);
                    if self.pan != before {
                        ui.request_repaint();
                    }
                }
            }
        }
    }
}

fn compact_count(value: u64) -> String {
    match value {
        100_000_000.. => format!("{:.1}亿", value as f64 / 100_000_000.0),
        10_000.. => format!("{:.1}万", value as f64 / 10_000.0),
        _ => value.to_string(),
    }
}

fn metadata(c: &Comment, now: i64) -> String {
    let desc = c.reply_control.time_desc.trim();
    let mut text = if c.ctime > 0
        && (desc.is_empty() || now.saturating_sub(c.ctime) > 3 * 86_400)
        && let Some(epoch) = cpui::Date::new(1970, 1, 1)
    {
        let date = epoch.add_days(c.ctime.saturating_add(8 * 3600) / 86_400);
        format!("{}-{:02}-{:02}", date.year(), date.month(), date.day())
    } else {
        desc.strip_suffix("发布")
            .unwrap_or(desc)
            .trim_end()
            .to_owned()
    };
    let location = c.reply_control.location.trim();
    let location = location
        .strip_prefix("IP属地")
        .unwrap_or(location)
        .trim_start_matches(|ch: char| ch == ':' || ch == '：' || ch.is_whitespace());
    if !location.is_empty() {
        if !text.is_empty() {
            text.push_str(" · ");
        }
        text.push_str(location);
    }
    text
}

fn tile_bounds(available: f32, picture: &CommentPicture, single: bool) -> (f32, f32) {
    let (w, h) = match (picture.img_width, picture.img_height) {
        (0, _) | (_, 0) => (4., 3.),
        (w, h) => (w as f32, h as f32),
    };
    let (max_w, max_h) = if single {
        (240_f32, 320.)
    } else {
        (128_f32, 80.)
    };
    let width = available.max(1.).min(max_w);
    let mut scale = (width / w).min(max_h / h);
    if single && picture.img_width > 0 && picture.img_height > 0 {
        scale = scale.min(1.);
    }
    (
        (w * scale).round().max(32.).min(width),
        (h * scale).round().max(32.),
    )
}

fn picture_source(picture: &CommentPicture) -> Option<String> {
    let src = picture.img_src.trim();
    if src.len() > 2048 || src.is_empty() || src.starts_with(['?', '#', '@']) {
        return None;
    }
    let url = original_image(src);
    (url.len() <= 2048).then_some(url)
}

fn fit_scale((w, h): (u32, u32), (width, height): (f32, f32)) -> f32 {
    (width / w as f32).min(height / h as f32).min(1.0)
}

fn fit_picture((w, h): (u32, u32), bounds: (f32, f32)) -> (f32, f32) {
    let scale = fit_scale((w, h), bounds);
    ((w as f32 * scale).max(1.0), (h as f32 * scale).max(1.0))
}

fn visible_pictures(tiles: Vec<(Rect, &CommentPicture)>, view: Rect) -> Vec<String> {
    let mut visible = Vec::new();
    for (rect, picture) in tiles {
        let clipped = view.intersect(rect);
        if clipped.w > 0.0
            && clipped.h > 0.0
            && let Some(src) = picture_source(picture)
            && !visible.contains(&src)
        {
            visible.push(src);
            if visible.len() == THUMB_LIMIT {
                break;
            }
        }
    }
    visible
}

fn picture_tile(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    picture: &CommentPicture,
    single: bool,
) -> cpui::Response {
    let bounds = tile_bounds(ui.available_width(), picture, single);
    let source = picture_source(picture);
    let image = source.as_deref().and_then(|s| covers.picture(s));
    let theme = ui.theme();
    let (_, tile) = ui
        .column()
        .size(bounds.0, bounds.1)
        .center()
        .rounded(4)
        .overflow_hidden()
        .bg(theme.muted)
        .hover(|s| s.border(1, theme.accent))
        .children_with_response(|ui| match image {
            Some(Ok(bitmap)) => {
                let (width, height) = fit_picture(bitmap.size(), bounds);
                ui.image(bitmap).size(width, height).alt("查看评论图片");
            }
            Some(Err(())) => {
                ui.text("加载失败").text_sm().muted();
            }
            _ if source.is_none() => {
                ui.text("无效图片").text_sm().muted();
            }
            _ => {
                ui.text("加载中…").text_sm().muted();
            }
        });
    if tile.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    tile
}

struct CardContext<'a> {
    interactive: bool,
    covers: &'a mut Covers,
    author: Option<u64>,
    signed_in: bool,
}

impl CardContext<'_> {
    fn avatar(&mut self, ui: &mut Ui<'_>, c: &Comment, size: u32) -> cpui::Response {
        let size = size as f32 - 2.;
        let bitmap = self.covers.profile(ui, c.member.avatar.trim(), size);
        let border = ui.theme().border_strong;
        let (_, response) = ui
            .column()
            .rounded_full()
            .p(1)
            .border(1, border)
            .children_with_response(|ui| {
                let avatar = ui.avatar(&c.member.uname).size(size);
                if let Some(bitmap) = &bitmap {
                    avatar.image(bitmap);
                }
            });
        response
    }
}

fn message_parts(content: &rigili_bilibili::CommentContent) -> Vec<(&str, Option<&str>)> {
    let Some(emotes) = content.emote.as_ref().filter(|map| !map.is_empty()) else {
        return Vec::new();
    };
    let mut parts = Vec::new();
    let mut rest = content.message.trim_end();
    while !rest.is_empty() {
        let next = emotes
            .iter()
            .filter(|(key, icon)| !key.is_empty() && rigili_bilibili::is_emote_image(&icon.url))
            .filter_map(|(key, icon)| Some((rest.find(key)?, key, icon)))
            .min_by_key(|(i, key, _)| (*i, std::cmp::Reverse(key.len())));
        let Some((at, token, icon)) = next else {
            break;
        };
        if at > 0 {
            parts.push((&rest[..at], None));
        }
        parts.push((token.as_str(), Some(icon.url.as_str())));
        rest = &rest[at + token.len()..];
    }
    if !rest.is_empty() && !parts.is_empty() {
        parts.push((rest, None));
    }
    parts
}

struct MessageLines {
    starts: Vec<usize>,
    width: f32,
    used: f32,
    folded_width: f32,
    folded_end: usize,
}

impl MessageLines {
    fn wrap(
        fonts: &cpui::FontSystem,
        theme: cpui::Theme,
        parts: &[(&str, Option<&str>)],
        width: f32,
        expanded: bool,
    ) -> Self {
        let font = cpui::Font::ui(theme.text_size(14));
        let label = fonts.measure(cpui::Font::ui(theme.font_size_sm), "展开");
        let chevron = theme.font_size_sm + 2.;
        let button = label.ceil() + chevron + theme.spacing * 0.75 + 4.;
        let mut lines = Self {
            starts: vec![0],
            width,
            used: 0.,
            folded_width: width - button - 2.,
            folded_end: 0,
        };
        let mut offset = 0;
        for &(text, url) in parts {
            if url.is_some() {
                lines.push(offset..offset + text.len(), EMOTE_SIZE * theme.text_scale);
            } else {
                let mut start = 0;
                for (end, _) in unicode_linebreak::linebreaks(text) {
                    let word = &text[start..end];
                    let visible = word.trim_end();
                    let w = fonts.measure(font, visible);
                    let base = offset + start;
                    if w > width {
                        let mut clusters = Vec::new();
                        fonts.clusters(font, visible, cpui::TextDirection::Ltr, |c| {
                            clusters.push(c)
                        });
                        clusters.sort_unstable_by_key(|c| c.range.start);
                        for c in clusters {
                            lines.push(base + c.range.start..base + c.range.end, c.width);
                        }
                    } else {
                        lines.push(base..base + visible.len(), w);
                    }
                    if word.ends_with('\n') {
                        lines.new_line(offset + end);
                    } else if word.len() > visible.len() {
                        lines.used += fonts.measure(font, &word[visible.len()..]);
                    }
                    start = end;
                    if !expanded && lines.overflows() {
                        return lines;
                    }
                }
            }
            offset += text.len();
            if !expanded && lines.overflows() {
                break;
            }
        }
        lines
    }

    fn overflows(&self) -> bool {
        self.starts.len() > COLLAPSED_LINES
    }

    fn new_line(&mut self, start: usize) {
        self.starts.push(start);
        self.used = 0.;
    }

    fn push(&mut self, range: std::ops::Range<usize>, width: f32) {
        if self.used > 0. && self.used + width > self.width + 0.5 {
            self.new_line(range.start);
        }
        self.used += width;
        if self.starts.len() == COLLAPSED_LINES && self.used <= self.folded_width {
            self.folded_end = range.end;
        }
    }
}

fn message_menu(ui: &mut Ui<'_>, target: &cpui::Response, message: &str) {
    crate::back::context_menu(ui, target, |ui| {
        if ui.menu_item("复制评论").clicked() {
            clipboard::Text::Comment.copy(ui, message);
        }
    });
}

fn message_line(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    message: &str,
    parts: &[(&str, Option<&str>)],
    range: std::ops::Range<usize>,
) {
    let mut offset = 0;
    for &(text, url) in parts {
        let start = offset;
        offset += text.len();
        if start >= range.end {
            break;
        }
        if offset <= range.start {
            continue;
        }
        if let Some(url) = url {
            let size = EMOTE_SIZE * ui.theme().text_scale;
            covers.emote(ui, url, text, size);
        } else {
            let text = &text[range.start.saturating_sub(start)..range.end.min(offset) - start];
            let target = ui.text(text).selectable().response();
            message_menu(ui, &target, message);
        }
    }
}

fn message_body(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    comment: &Comment,
    preview: bool,
    expanded: bool,
) -> (Option<bool>, cpui::Response) {
    let mut parts = message_parts(&comment.content);
    let message = comment.content.message.trim_end();
    let plain = parts.is_empty();
    if plain {
        parts.push((message, None));
    }
    let theme = ui.theme();
    let width = ui.available_width().max(1.);
    let fonts = ui.font_system().clone();
    let key = (
        "message",
        &parts,
        width.to_bits(),
        theme.text_scale.to_bits(),
        fonts.revision(),
        expanded,
    );
    let lines = ui.local(key, || {
        std::rc::Rc::new(MessageLines::wrap(&fonts, theme, &parts, width, expanded))
    });
    let toggle = lines.overflows() && !preview;
    let shown = if expanded {
        lines.starts.len()
    } else {
        lines.starts.len().min(COLLAPSED_LINES)
    };
    ui.column()
        .w_fill()
        .min_w(0)
        .gap(0)
        .text_size(14)
        .line_height(LINE_HEIGHT)
        .children_with_response(|ui| {
            let mut first = 0;
            if plain {
                if !toggle {
                    let target = ui
                        .text(message)
                        .w_fill()
                        .selectable()
                        .when(preview, |t| t.line_clamp(COLLAPSED_LINES as u32))
                        .response();
                    message_menu(ui, &target, &comment.content.message);
                    return None;
                }
                first = shown - 1;
                let prefix = &message[..lines.starts[first]];
                let target = ui
                    .text(prefix.strip_suffix('\n').unwrap_or(prefix))
                    .w_fill()
                    .selectable()
                    .response();
                message_menu(ui, &target, &comment.content.message);
            }
            let mut clicked = None;
            for index in first..shown {
                let start = lines.starts[index];
                let last = toggle && index + 1 == shown;
                let end = if last && !expanded {
                    lines.folded_end.max(start)
                } else {
                    lines
                        .starts
                        .get(index + 1)
                        .copied()
                        .unwrap_or(message.len())
                };
                let end = start + message[start..end].trim_end().len();
                ui.row()
                    .w_fill()
                    .min_h(LINE_HEIGHT * theme.text_scale)
                    .overflow_hidden()
                    .items_center()
                    .gap(0)
                    .when(last && expanded, |row| row.flex_wrap())
                    .children(|ui| {
                        message_line(ui, covers, &comment.content.message, &parts, start..end);
                        if last {
                            clicked = Some(sidebar_expand(ui, "评论", expanded));
                        }
                    });
            }
            clicked
        })
}

fn comment_badge(ui: &mut Ui<'_>, label: &str, background: cpui::Color, color: cpui::Color) {
    ui.row()
        .px(BADGE_PADDING)
        .py(1)
        .rounded(3)
        .bg(background)
        .children(|ui| {
            ui.text(label)
                .text_size(12)
                .line_height(17)
                .text_color(color);
        });
}

fn author_like_badge(ui: &mut Ui<'_>) {
    let theme = ui.theme();
    comment_badge(ui, AUTHOR_LIKE, theme.muted, theme.muted_foreground);
}

fn discussion_button(ui: &mut Ui<'_>, count: ReplyCount, sending: bool) -> bool {
    let style = cpui::Theme {
        control_height_sm: 20.,
        spacing: 2.,
        foreground: ui.theme().muted_foreground,
        ..ui.theme()
    };
    ui.with_theme(style, |ui| {
        let (text, label) = count.labels();
        ui.button(text)
            .icon_end(IconName::ChevronRight)
            .small()
            .ghost()
            .aria_label(label)
            .disabled(sending)
            .clicked()
    })
}

fn profile_link(
    ui: &mut Ui<'_>,
    c: &Comment,
    response: cpui::Response,
    action: &mut Option<Action>,
) {
    if c.member.mid == 0 {
        return;
    }
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    if response.clicked() {
        *action = Some(Action::Space(c.member.mid));
    }
}

enum Action {
    Space(u64),
    Navigate,
    Step(isize),
    Back,
    Open(u64),
    Toggle(u64),
    Picture(u64, usize),
    Like(u64, bool),
    More,
}

impl Comments {
    pub(crate) fn leave_tab(&mut self) {
        self.lookup = None;
        self.restore = self.restore.or(self.top);
        self.viewer = None;
        self.focus_draft = false;
        self.draft_input = None;
    }

    pub(crate) fn count(&self, aid: u64) -> Option<u64> {
        (self.aid == aid && self.roots.page > 0).then_some(self.roots.total)
    }

    pub(crate) fn refreshing(&self) -> bool {
        self.post.is_pending()
            || self.active().load.is_pending()
            || self
                .thread
                .as_ref()
                .is_some_and(|feed| feed.view.parent != feed.root)
    }

    pub(crate) fn focus_composer(&mut self) {
        if self.post.is_pending() {
            return;
        }
        if let Some(thread) = &mut self.thread
            && let Some(id) = thread.selected_id()
            && thread.view.draft_parent != id
        {
            thread.set_draft_parent(id);
            self.draft_input = None;
        }
        self.navigating = false;
        self.focus_draft = true;
    }

    pub(crate) fn navigating(&self) -> bool {
        self.navigating || self.viewer.is_some()
    }

    pub(crate) fn preview_open(&self, ui: &Ui<'_>) -> bool {
        self.viewer.is_some() && ui.is_dialog_open(("comment-picture", self.aid))
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        aid: u64,
        covers: &mut Covers,
        author: Option<u64>,
        interactive: bool,
    ) -> Option<Event> {
        if aid == 0 {
            *self = Self {
                focus_draft: self.focus_draft,
                ..Self::default()
            };
            ui.column().fill().p(12).children(|ui| {
                ui.text("暂无评论").muted();
            });
            return None;
        }
        let account = client.account_uid().ok();
        if (self.aid, self.account) != (aid, account) {
            *self = Self {
                aid,
                account,
                focus_draft: self.focus_draft,
                ..Self::default()
            };
        }
        let position = self.restore.or(self.top);
        if let (Some(thread), Some(top)) = (&mut self.thread, position) {
            thread.view.position = top;
        }
        self.poll(ui, client);
        if let (Some(thread), Some(top)) = (&self.thread, position)
            && thread.view.position != top
        {
            self.restore = Some(thread.view.position);
        }
        let signed_in = account.is_some_and(|id| id != 0);
        if interactive && (ui.input().pressed || ui.key_pressed(Key::Tab)) {
            self.navigating = false;
        }
        if self.focus_draft && (!signed_in || self.post.is_pending()) {
            self.focus_draft = false;
            if !signed_in {
                ui.toast("请先登录再发表评论");
            }
        }
        ui.key(("video-comments", aid, account), |ui| {
            let target = ui.column().fill().min_h(0).gap(0).children(|ui| {
                if signed_in {
                    self.composer(ui, client);
                } else {
                    ui.row().px(16).py(12).children(|ui| {
                        ui.text("登录后可发表评论").text_size(14).muted();
                    });
                }
                ui.separator();
                self.header(ui);
                let sort = self.sort;
                if self.thread.is_none() || (interactive && self.viewer.is_none()) {
                    self.fetch(ui, client, false);
                }
                let target = self.list(
                    ui,
                    client,
                    &mut CardContext {
                        interactive,
                        covers,
                        author,
                        signed_in,
                    },
                );
                if let Some(lookup) = &mut self.lookup {
                    lookup.load.request(ui, client, |client| {
                        lookup.request.load(client, aid, lookup.root, sort)
                    });
                }
                target
            });
            self.preview(ui, covers).or_else(|| target.map(Event::Open))
        })
    }

    fn active(&self) -> &Feed {
        self.thread.as_ref().unwrap_or(&self.roots)
    }

    fn active_mut(&mut self) -> &mut Feed {
        self.thread.as_mut().unwrap_or(&mut self.roots)
    }

    fn adopt_lookup(&mut self) {
        if let Some(thread) = &mut self.thread
            && !thread.load.is_pending()
            && let Some(lookup) = &self.lookup
            && lookup.root == thread.root
            && thread.next_page() == Some(lookup.request)
            && let Some(lookup) = self.lookup.take()
        {
            thread.load = lookup.load;
            thread.view.pages_left = thread.view.pages_left.saturating_sub(1);
        }
    }

    fn fetch(&mut self, ui: &Ui<'_>, client: &Arc<Client>, manual: bool) {
        self.adopt_lookup();
        let (aid, sort) = (self.aid, self.sort);
        let feed = self.active_mut();
        if let Some(request) = feed.take_request(manual) {
            let root = feed.root;
            feed.load
                .request(ui, client, |client| request.load(client, aid, root, sort));
        }
    }

    fn cached_thread(&self, root: u64) -> Option<&Feed> {
        self.thread
            .iter()
            .chain(&self.recent)
            .find(|feed| feed.root == root)
    }

    fn take_thread(&mut self, root: u64, parent: u64) -> Option<Feed> {
        let mut thread = Feed::thread(self.roots.items.get(&root)?, parent);
        if let Some(index) = self.recent.iter().position(|feed| feed.root == root) {
            let mut cached = self.recent.remove(index)?;
            cached.switch(thread.view);
            thread = cached;
        }
        Some(thread)
    }

    fn remember(&mut self, mut thread: Feed) {
        if let Some(root) = self.roots.items.get_mut(&thread.root) {
            root.rcount = thread.total;
            for preview in root.replies().iter().take(PREVIEWS) {
                self.preview_counts
                    .insert(preview.rpid, thread.direct_count(preview));
            }
        }
        if thread.items.len() > CACHED_REPLIES {
            return;
        }
        thread.load.cancel();
        thread.failed = false;
        thread.save_draft();
        thread.view = Discussion::default();
        thread.history.clear();
        self.recent.push_front(thread);
        while self.recent.len() > RECENT_THREADS
            || self
                .recent
                .iter()
                .map(|feed| feed.items.len())
                .sum::<usize>()
                > CACHED_REPLIES
        {
            self.recent.pop_back();
        }
    }

    fn reply_count(&self, root: &Comment, c: &Comment) -> ReplyCount {
        if let Some(thread) = &self.thread {
            return thread.direct_count(c);
        }
        let previews = root.replies();
        if c.rpid == root.rpid {
            return ReplyCount::Exact(root.rcount.max(previews.len() as u64));
        }
        let cached = self.cached_thread(root.rpid);
        if cached.is_none()
            && let Some(count @ (ReplyCount::Exact(_) | ReplyCount::AtLeast(_))) =
                self.preview_counts.get(&c.rpid)
        {
            return *count;
        }
        let loaded = match cached.map(|feed| feed.direct_count(c)) {
            Some(exact @ ReplyCount::Exact(_)) => return exact,
            Some(ReplyCount::AtLeast(n)) => n as usize,
            _ => 0,
        };
        let mut direct = loaded;
        for (i, reply) in previews.iter().enumerate() {
            if reply.parent == c.rpid
                && reply.rpid != 0
                && reply.rpid != c.rpid
                && !cached.is_some_and(|feed| feed.items.contains_key(&reply.rpid))
                && !previews[..i].iter().any(|prev| prev.rpid == reply.rpid)
            {
                direct += 1;
            }
        }
        ReplyCount::direct(direct, root.rcount == previews.len() as u64)
    }

    fn lookup_request(&self, id: u64) -> Option<(u64, PageRequest)> {
        let c = self.comment(id)?;
        let root = self
            .thread
            .as_ref()
            .map(|feed| feed.root)
            .or_else(|| self.roots.preview_roots.get(&id).copied())?;
        let cached = self.cached_thread(root);
        let dialog = cached.map_or(c.dialog, |feed| feed.cached_dialog(id, c.dialog));
        let request = if dialog != 0 {
            if cached.is_some_and(|feed| feed.dialogs.contains_key(&dialog)) {
                return None;
            }
            PageRequest::Dialog {
                id: dialog,
                min_floor: 0,
            }
        } else if cached.is_none_or(|feed| feed.page == 0) {
            PageRequest::Number(1)
        } else {
            return None;
        };
        (!self.attempted.contains(&(root, request))).then_some((root, request))
    }

    fn poll_lookup(&mut self) {
        let Some(result) = self.lookup.as_mut().and_then(|lookup| lookup.load.poll()) else {
            return;
        };
        let (Some(lookup), Ok(page)) = (self.lookup.take(), result) else {
            return;
        };
        if let Some(thread) = &mut self.thread
            && thread.root == lookup.root
        {
            thread.apply(page);
            if let Some(root) = self.roots.items.get_mut(&thread.root) {
                root.rcount = thread.total;
            }
        } else if let Some(mut thread) = self.take_thread(lookup.root, lookup.root) {
            thread.apply(page);
            self.remember(thread);
        }
    }

    fn comment(&self, id: u64) -> Option<&Comment> {
        self.active()
            .items
            .get(&id)
            .or_else(|| self.roots.items.get(&id))
            .or_else(|| {
                self.roots
                    .items
                    .get(self.roots.preview_roots.get(&id)?)?
                    .replies()
                    .iter()
                    .take(PREVIEWS)
                    .find(|c| c.rpid == id)
            })
    }

    fn poll(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>) {
        self.poll_lookup();
        self.roots.poll();
        if let Some(thread) = &mut self.thread
            && thread.poll()
            && let Some(root) = self.roots.items.get_mut(&thread.root)
        {
            root.rcount = thread.total;
        }
        if let Some(result) = self.like.as_mut().and_then(|like| like.job.poll())
            && let Some(like) = self.like.take()
        {
            let liked = if result.is_ok() {
                like.liked
            } else {
                !like.liked
            };
            self.set_liked(like.id, liked);
            if result.is_err() {
                ui.toast("点赞操作失败，请重试").danger();
            }
        }
        let Some(result) = self.post.poll() else {
            return;
        };
        let Ok((target, reply)) = result else {
            ui.toast("发布失败，请检查登录状态后重试").danger();
            return;
        };
        if let Some(target) = target {
            if self.apply_posted_reply(target.parent, reply) {
                self.fetch(ui, client, true);
            }
            ui.toast("回复已发布").success();
        } else {
            self.roots.view.draft.clear();
            self.reload();
            ui.toast("评论已发布").success();
        }
    }

    fn apply_posted_reply(&mut self, parent: u64, reply: Option<Comment>) -> bool {
        let Some(thread) = &mut self.thread else {
            return false;
        };
        if thread.view.draft_parent == parent {
            thread.view.draft.clear();
        } else {
            thread.saved_drafts.remove(&parent);
        }
        if reply
            .as_ref()
            .is_some_and(|c| thread.items.contains_key(&c.rpid))
        {
            return false;
        }
        let loaded = thread.children.get(&parent).map_or(0, Vec::len) as u64;
        thread.total = thread.total.saturating_add(1);
        if let Some(comment) = self.roots.items.get_mut(&thread.root) {
            comment.rcount = thread.total;
        }
        let dialog = if parent == thread.view.parent {
            thread.dialog_id()
        } else {
            thread.cached_dialog(parent, 0)
        };
        let mut refresh = false;
        if let Some(mut reply) = reply {
            if reply.dialog == 0 {
                reply.dialog = dialog;
            }
            thread.insert(reply, parent);
            thread.replies_changed();
        } else {
            let request = thread.page_after_post(dialog);
            if thread.next_page() == Some(request) {
                thread.load.cancel();
                refresh = true;
            } else {
                self.lookup = Some(ReplyLookup {
                    root: thread.root,
                    request,
                    load: ApiAction::default(),
                });
            }
        }
        if parent != thread.root {
            self.update_comment(parent, |c| {
                c.rcount = c.rcount.max(loaded).saturating_add(1)
            });
        }
        refresh
    }

    fn set_liked(&mut self, id: u64, liked: bool) {
        self.update_comment(id, |c| c.set_liked(liked));
    }

    fn update_comment(&mut self, id: u64, update: impl Fn(&mut Comment)) {
        if let Some(comment) = self.roots.items.get_mut(&id) {
            update(comment);
        } else if let Some(comment) = self
            .thread
            .iter_mut()
            .chain(&mut self.recent)
            .find_map(|thread| thread.items.get_mut(&id))
        {
            update(comment);
        }
        if let Some(root) = self.roots.preview_roots.get(&id)
            && let Some(replies) = self
                .roots
                .items
                .get_mut(root)
                .and_then(|c| c.replies.as_mut())
            && let Some(preview) = replies.iter_mut().take(PREVIEWS).find(|c| c.rpid == id)
        {
            update(preview);
        }
    }

    pub(crate) fn reload(&mut self) {
        self.lookup = None;
        self.attempted.clear();
        if self.thread.is_none() {
            self.recent.clear();
            self.preview_counts.clear();
        }
        let feed = self.active_mut();
        feed.set_draft_parent(feed.root);
        *feed = Feed {
            root: feed.root,
            saved_drafts: std::mem::take(&mut feed.saved_drafts),
            view: Discussion {
                draft: std::mem::take(&mut feed.view.draft),
                ..Discussion::new(feed.root, feed.root)
            },
            total: if feed.root == 0 { 0 } else { feed.total },
            ..Feed::default()
        };
        if self.thread.is_none() {
            self.expanded.clear();
        }
        self.restore = Some((0, 0.0));
    }

    fn header(&mut self, ui: &mut Ui<'_>) {
        let sending = self.post.is_pending();
        ui.row()
            .w_fill()
            .flex_wrap()
            .items_center()
            .px(16)
            .py(7)
            .gap(6)
            .children(|ui| {
                if let Some(thread) = &self.thread {
                    let back = ui
                        .button("返回")
                        .small()
                        .ghost()
                        .disabled(sending)
                        .clicked();
                    ui.text("讨论").font_semibold();
                    let visible = thread.visible().len();
                    if visible > 0 {
                        ui.text(format!("已显示 {visible} 条直接回复"))
                            .text_size(12)
                            .muted();
                    }
                    if back {
                        self.back();
                    }
                } else {
                    let (title, next_label, next) = match self.sort {
                        CommentSort::Hot => ("热门评论", "按时间", CommentSort::Latest),
                        CommentSort::Latest => ("最新评论", "按热度", CommentSort::Hot),
                    };
                    ui.text(title).text_size(12).muted();
                    ui.spacer();
                    if ui
                        .button(next_label)
                        .small()
                        .ghost()
                        .disabled(self.refreshing())
                        .clicked()
                    {
                        self.sort = next;
                        self.reload();
                        ui.request_repaint();
                    }
                }
            });
    }

    fn open(&mut self, id: u64, position: (usize, f32)) {
        if self.post.is_pending() || !self.active().can_open(id) {
            return;
        }
        if let Some(thread) = &mut self.thread {
            let Some(row) = thread.rows().position(|row| row == id) else {
                return;
            };
            thread.view.position = position;
            thread.view.selected = Some(row);
            let next = Discussion::new(thread.root, id);
            let previous = thread.switch(next);
            thread.history.push(previous);
        } else {
            let root_id = self.roots.preview_roots.get(&id).copied().unwrap_or(id);
            let Some(thread) = self.take_thread(root_id, id) else {
                return;
            };
            self.roots.view.position = position;
            self.roots.view.selected = self.roots.order.iter().position(|&row| row == root_id);
            self.thread = Some(thread);
        }
        self.adopt_lookup();
        self.restore = None;
        self.top = None;
        self.draft_input = None;
        self.navigating = true;
    }

    pub(crate) fn back_before_previous_video(&mut self) -> bool {
        if self.thread.is_none() && self.viewer.is_none() {
            return false;
        }
        if matches!(self.shortcut('b', false), Some(Action::Back)) {
            self.back();
        }
        true
    }

    fn back(&mut self) {
        self.navigating = true;
        self.draft_input = None;
        if let Some(thread) = &mut self.thread
            && let Some(previous) = thread.history.pop()
        {
            thread.switch(previous);
        } else if let Some(thread) = self.thread.take() {
            self.remember(thread);
        }
        self.restore = Some(self.active().view.position);
    }

    fn shortcut(&self, key: char, signed_in: bool) -> Option<Action> {
        if self.focus_draft || self.viewer.is_some() {
            return None;
        }
        let feed = self.active();
        match key {
            'i' => Some(Action::Navigate),
            'b' if self.thread.is_some() && !self.post.is_pending() => Some(Action::Back),
            _ if !self.navigating() => None,
            'b' | 'h' if self.thread.is_none() => Some(Action::Navigate),
            'h' if !self.post.is_pending() => Some(Action::Back),
            'j' if (feed.next_page().is_some() || feed.failed)
                && feed.view.selected == feed.row_count().checked_sub(1) =>
            {
                (!feed.load.is_pending()).then_some(Action::More)
            }
            'j' => Some(Action::Step(1)),
            'k' => Some(Action::Step(-1)),
            'o' => {
                let id = feed.selected_id()?;
                (!self.comment(id)?.content.pictures.is_empty()).then_some(Action::Picture(id, 0))
            }
            'l' if !self.post.is_pending() => {
                let id = feed.selected_id()?;
                feed.can_open(id).then_some(Action::Open(id))
            }
            'u' if signed_in && self.like.is_none() => {
                let id = feed.selected_id()?;
                Some(Action::Like(id, !self.comment(id)?.liked()))
            }
            _ => None,
        }
    }

    fn list(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        context: &mut CardContext<'_>,
    ) -> Option<Target> {
        let feed = self.active();
        let count = feed.row_count();
        let selected = feed.view.selected;
        let mut candidate = None;
        let mut reveal_row = None;
        let mut tiles = Vec::new();
        let mut action = None;
        let key = (
            "list",
            self.sort == CommentSort::Hot,
            feed.root,
            feed.view.parent,
        );
        let list = ui.key(key, |ui| {
            ui.list(count + 1)
                .estimated_row_height(124)
                .fill()
                .row_key(|i| feed.row_id(i))
                .show(|ui, i| {
                    if let Some(id) = feed.row_id(i) {
                        if let Some(comment) = self.comment(id) {
                            let depth = feed.view.rows.get(i).map_or(0, |row| row.depth);
                            let indent = depth.min(2) as f32 * 10.;
                            let row = ui.column().w_fill().pl(16. + indent).pr(16).pt(8).gap(8);
                            row.children(|ui| {
                                if let Some(hit) =
                                    self.card(ui, comment, depth, context, &mut action, &mut tiles)
                                    && (candidate.is_none()
                                        || (self.navigating && selected == Some(i)))
                                {
                                    candidate = Some(hit);
                                }
                                ui.separator();
                            });
                            if self.reveal_card == Some(id) {
                                reveal_row = Some((i, id));
                            }
                        }
                    } else if feed.tail(ui) {
                        action = Some(Action::More);
                    }
                })
        });
        context.covers.load_visible_gifs(ui, &list);
        if let Some(viewport) = ui.scroll_viewport(&list) {
            if tiles.iter().any(|(rect, _)| rect.w == 0.0 || rect.h == 0.0) {
                ui.request_repaint();
            }
            let visible = visible_pictures(tiles, viewport);
            let preview = self
                .viewer
                .as_ref()
                .and_then(|viewer| viewer.source.as_deref());
            context
                .covers
                .retain_pictures(|src| preview == Some(src) || visible.iter().any(|s| s == src));
            for src in preview
                .into_iter()
                .chain(visible.iter().map(String::as_str))
            {
                context.covers.request_picture(ui, src);
            }
        }
        let scrolling = self.restore.is_some()
            || ui.input().scroll != 0.
            || ui.input().scroll_x != 0.
            || self.top.is_some_and(|top| ui.top_row(&list) != top);
        let prefetch = context.interactive
            && self.viewer.is_none()
            && self.restore.is_none()
            && feed.can_prefetch()
            && self.top.is_some_and(|top| ui.top_row(&list) > top)
            && ui
                .scroll_metrics(&list)
                .is_some_and(|m| m.max_offset() - m.offset < 300.);
        // scroll_to_row uses the last measured height, so wait for the expanded row's layout.
        if let Some((row, id)) = self.reveal_row.take()
            && self.active().row_id(row) == Some(id)
        {
            ui.scroll_to_row(&list, row);
        }
        self.reveal_card = None;
        self.reveal_row = reveal_row;
        if reveal_row.is_some() {
            ui.request_repaint();
        }
        if let Some((row, offset)) = self.restore.take() {
            ui.set_top_row(&list, row, offset);
            self.top = Some((row, offset));
        } else {
            crate::queue::sync_scroll(ui, &list, &mut self.top, false, selected);
        }
        let action = action.or_else(|| {
            if !context.interactive {
                return None;
            }
            if crate::back::page(ui) {
                return self.shortcut('b', context.signed_in);
            }
            ['i', 'h', 'j', 'k', 'l', 'u', 'o']
                .into_iter()
                .find(|&key| ui.shortcut_pressed(Shortcut::new(key)))
                .and_then(|key| self.shortcut(key, context.signed_in))
        });
        let aid = self.aid;
        let mut step = None;
        if action.is_none()
            && !prefetch
            && context.interactive
            && ui.window_focused()
            && self.viewer.is_none()
            && !self.focus_draft
            && !ui.input().down
            && !self.post.is_pending()
            && !self.active().load.is_pending()
            && self.lookup.is_none()
            && let Some((id, rect)) = candidate
            && ui
                .scroll_viewport(&list)
                .is_some_and(|v| v.intersect(rect).h > 0.)
            && let Some((root, request)) = self.lookup_request(id)
        {
            let now = ui.elapsed();
            let due = ui.local_mut(
                ("reply-dwell", key, id),
                || now + REPLY_DWELL,
                |due| {
                    if scrolling {
                        *due = now + REPLY_DWELL;
                    }
                    *due
                },
            );
            if now < due {
                ui.request_repaint_after(due - now);
            } else {
                self.attempted.insert((root, request));
                self.lookup = Some(ReplyLookup {
                    root,
                    request,
                    load: ApiAction::default(),
                });
            }
        }
        match action {
            Some(Action::Space(mid)) => return Some(Target::Space(mid)),
            Some(Action::Navigate) => {
                self.navigating = !self.navigating;
                ui.clear_focus();
                step = self.navigating.then_some(0);
            }
            Some(Action::Step(delta)) => step = Some(delta),
            Some(Action::Back) => self.back(),
            Some(Action::Picture(id, index)) => {
                self.show_picture(id, index);
                ui.open_dialog(("comment-picture", aid));
            }
            Some(Action::More) => self.fetch(ui, client, true),
            Some(Action::Toggle(id)) => {
                if !self.expanded.remove(&id) {
                    self.expanded.insert(id);
                }
                self.reveal_card = Some(id);
            }
            Some(Action::Like(id, liked)) => {
                self.set_liked(id, liked);
                let client = Arc::clone(client);
                self.like = Some(Like {
                    id,
                    liked,
                    job: Job::new(ui, async move { client.like_comment(aid, id, liked).await }),
                });
            }
            Some(Action::Open(id)) => self.open(id, ui.top_row(&list)),
            None if prefetch => self.active_mut().extend_replies(),
            None if self.navigating && self.active().view.selected.is_none() && count > 0 => {
                step = Some(0)
            }
            None => return None,
        }
        if let Some(delta) = step
            && let Some(row) = self.active_mut().step(ui.top_row(&list).0, delta)
        {
            ui.scroll_to_row(&list, row);
        }
        ui.request_repaint();
        None
    }

    fn content<'a>(
        &self,
        ui: &mut Ui<'_>,
        c: &'a Comment,
        covers: &mut Covers,
        preview: bool,
        action: &mut Option<Action>,
        tiles: &mut Vec<(Rect, &'a CommentPicture)>,
    ) -> Option<bool> {
        let id = c.rpid;
        let mut toggle = None;
        if !c.content.message.is_empty() {
            let expanded = !preview && self.expanded.contains(&id);
            let (clicked, body) = message_body(ui, covers, c, preview, expanded);
            message_menu(ui, &body, &c.content.message);
            toggle = clicked;
        }
        let pictures = &c.content.pictures;
        if !pictures.is_empty() {
            // Keep the first pass's fixed tiles out of the row's intrinsic minimum width.
            ui.row()
                .w_fill()
                .overflow_hidden()
                .flex_wrap()
                .gap(4)
                .children(|ui| {
                    for (index, picture) in pictures.iter().take(PICTURE_LIMIT).enumerate() {
                        let tile = ui.key(("picture", index), |ui| {
                            picture_tile(ui, covers, picture, pictures.len() == 1)
                        });
                        tiles.push((tile.rect(), picture));
                        if tile.clicked() {
                            *action = Some(Action::Picture(id, index));
                        }
                    }
                });
        }
        toggle
    }

    fn card<'a>(
        &self,
        ui: &mut Ui<'_>,
        c: &'a Comment,
        depth: usize,
        context: &mut CardContext<'_>,
        action: &mut Option<Action>,
        tiles: &mut Vec<(Rect, &'a CommentPicture)>,
    ) -> Option<(u64, Rect)> {
        let id = c.rpid;
        let mut candidate = None;
        let feed = self.active();
        let sending = self.post.is_pending();
        let theme = ui.theme();
        let signed_in = context.signed_in;
        let previews = if feed.root == 0 {
            &c.replies()[..c.replies().len().min(PREVIEWS)]
        } else {
            &[]
        };
        let selected = self.navigating && feed.selected_id() == Some(id);
        let toggle_pressed = selected
            && context.interactive
            && !self.focus_draft
            && self.viewer.is_none()
            && ui.shortcut_pressed(Shortcut::new('e'));
        let card = sidebar_card(ui, selected.then_some(theme.accent)).gap(8);
        card.children(|ui| {
            let narrow = ui.available_width() < 240.0 * theme.text_scale;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let mut render = |ui: &mut Ui<'_>, item: &'a Comment, preview: bool| {
                let replies = self.reply_count(c, item);
                let c = item;
                let id = c.rpid;
                let nested = preview || (feed.root != 0 && id != feed.root);
                let can_open = feed.can_open(id);
                let row = ui.row().w_fill().items_start().gap(8);
                let (_, hit) = row.children_with_response(|ui| {
                    if !narrow {
                        let avatar = context.avatar(ui, c, if nested { 20 } else { 28 });
                        profile_link(ui, c, avatar, action);
                    }
                    ui.column().w_fill().min_w(0).gap(4).children(|ui| {
                        let mut like_in_header = false;
                        ui.row().w_fill().items_center().gap(8).children(|ui| {
                            if narrow {
                                let avatar = context.avatar(ui, c, 20);
                                profile_link(ui, c, avatar, action);
                            }
                            let up = c.member.mid != 0 && context.author == Some(c.member.mid);
                            let level = c.member.level_info.current_level;
                            let (_, name) = ui.column().min_w(0).children_with_response(|ui| {
                                ui.text(&c.member.uname)
                                    .text_size(14)
                                    .text_color(theme.accent)
                                    .truncate();
                            });
                            profile_link(ui, c, name, action);
                            if up {
                                comment_badge(ui, "UP", theme.accent, cpui::Color::hex(0xffffff));
                            }
                            if level > 0 && (!narrow || !up) {
                                comment_badge(
                                    ui,
                                    &format!("LV{level}"),
                                    theme.accent.alpha(0.15),
                                    theme.accent,
                                );
                            }
                            let reserved = if !can_open {
                                0.
                            } else if !nested && c.up_action.like && replies == ReplyCount::Exact(0)
                            {
                                20.
                            } else {
                                (ui.available_width() * 0.4).min(64. * theme.text_scale)
                            };
                            ui.row()
                                .w_fill()
                                .min_w(reserved)
                                .items_center()
                                .gap(0)
                                .children(|ui| {
                                    if c.up_action.like {
                                        let font = cpui::Font::ui(theme.text_size(12));
                                        let badge =
                                            ui.font_system().measure(font, AUTHOR_LIKE).ceil()
                                                + 2. * BADGE_PADDING
                                                + 8.;
                                        if ui.available_width() >= badge + reserved {
                                            author_like_badge(ui);
                                            like_in_header = true;
                                        }
                                    }
                                    if can_open {
                                        ui.spacer();
                                        if discussion_button(ui, replies, sending) {
                                            *action = Some(Action::Open(id));
                                        }
                                    }
                                });
                        });
                        if depth > 1
                            && let Some(parent) = self.comment(c.parent)
                            && !parent.member.uname.is_empty()
                            && !c
                                .content
                                .message
                                .trim_start()
                                .strip_prefix("回复")
                                .is_some_and(|text| text.trim_start().starts_with('@'))
                        {
                            ui.text(format!("回复 @{}", parent.member.uname))
                                .text_size(12)
                                .muted()
                                .truncate();
                        }
                        if let Some(clicked) =
                            self.content(ui, c, context.covers, preview, action, tiles)
                            && (clicked || toggle_pressed)
                        {
                            *action = Some(Action::Toggle(id));
                        }
                        ui.row()
                            .w_fill()
                            .items_center()
                            .flex_wrap()
                            .gap(4)
                            .children(|ui| {
                                let meta = metadata(c, now);
                                if !meta.is_empty() {
                                    ui.text(meta).text_size(12).muted();
                                }
                                let color = if c.liked() {
                                    theme.accent
                                } else {
                                    theme.muted_foreground
                                };
                                let (_, like) = ui
                                    .row()
                                    .gap(4)
                                    .items_center()
                                    .rounded(4)
                                    .px(4)
                                    .hover(|s| s.bg(theme.surface))
                                    .children_with_response(|ui| {
                                        ui.icon(IconName::ThumbsUp).size(14).text_color(color);
                                        ui.text(compact_count(c.like))
                                            .text_size(14)
                                            .text_color(color);
                                    });
                                if signed_in && self.like.is_none() {
                                    if like.hovered() {
                                        ui.set_cursor(cpui::CursorIcon::Pointer);
                                    }
                                    if like.clicked() {
                                        *action = Some(Action::Like(id, !c.liked()));
                                    }
                                }
                                if c.up_action.like && !like_in_header {
                                    author_like_badge(ui);
                                }
                            });
                    });
                });
                if nested
                    && can_open
                    && !matches!(replies, ReplyCount::Exact(_))
                    && (hit.hovered() || (selected && !preview))
                {
                    candidate = Some((id, hit.rect()));
                }
            };
            render(ui, c, false);
            if !previews.is_empty() {
                ui.column()
                    .w_fill()
                    .pl(if narrow { 10 } else { 36 })
                    .gap(8)
                    .children(|ui| {
                        for (index, reply) in previews.iter().enumerate() {
                            ui.key(("preview", index, reply.rpid), |ui| render(ui, reply, true));
                        }
                    });
            }
        });

        candidate
    }

    fn picture_groups(&self, id: u64) -> PictureGroups {
        let feed = self.active();
        let previews = if feed.root == 0 { PREVIEWS } else { 0 };
        let mut groups = PictureGroups::default();
        let mut previous = None;
        for (row, comment_id) in feed.rows().enumerate() {
            let Some(c) = self.comment(comment_id) else {
                continue;
            };
            for item in std::iter::once(c).chain(c.replies().iter().take(previews)) {
                if item.content.pictures.is_empty() {
                    continue;
                }
                if item.rpid == id {
                    groups.previous = previous;
                } else if previous.is_some_and(|(_, rpid)| rpid == id) {
                    groups.next = Some((row, item.rpid));
                    return groups;
                }
                previous = Some((row, item.rpid));
            }
        }
        groups
    }

    fn show_picture(&mut self, id: u64, index: usize) {
        let source = self
            .comment(id)
            .and_then(|comment| comment.content.pictures.get(index))
            .and_then(picture_source)
            .map(Arc::from);
        self.viewer = Some(Viewer {
            source,
            id,
            index,
            view: PictureView::default(),
        });
    }

    fn preview(&mut self, ui: &mut Ui<'_>, covers: &mut Covers) -> Option<Event> {
        let mut viewer = self.viewer.take()?;
        let key = ("comment-picture", self.aid);
        if crate::back::dialog(ui, key) {
            return None;
        }
        let pictures = self
            .comment(viewer.id)
            .map_or(&[][..], |c| c.content.pictures.as_slice());
        let pictures = &pictures[..pictures.len().min(PICTURE_LIMIT)];
        let count = pictures.len();
        let Some(metadata) = pictures.get(viewer.index) else {
            ui.close_dialog(key);
            return None;
        };
        let mut next = None;
        let mut group = None;
        let mut copy = None;
        let image = match &viewer.source {
            Some(src) => covers.preview_picture(ui, src),
            None => Some(Err(())),
        };
        let dimensions = match &image {
            Some(Ok(picture)) => picture.original.size(),
            None if metadata.img_width > 0 && metadata.img_height > 0 => {
                (metadata.img_width, metadata.img_height)
            }
            _ => (1, 1),
        };
        let header = ui.theme().control_height;
        let bounds = viewer.view.viewport(dimensions, ui.window_size(), header);
        ui.dialog(key)
            .w(bounds.0 + 2. * PREVIEW_PADDING)
            .panel(|style| style.p(PREVIEW_PADDING).gap(PREVIEW_GAP))
            .children(|ui| {
                let close = ui.row().w_fill().h(header).items_center().children(|ui| {
                    ui.text(format_args!("评论图片  {} / {count}", viewer.index + 1))
                        .font_semibold();
                    ui.spacer();
                    tooltip::button(ui, "关闭图片预览", IconName::Close, |b| b.response()).clicked()
                });
                ui.column()
                    .size(bounds.0, bounds.1)
                    .center()
                    .children(|ui| match &image {
                        Some(Ok(picture)) => {
                            ui.key((viewer.id, viewer.index), |ui| {
                                viewer.view.show(ui, picture, bounds);
                            });
                        }
                        None => {
                            if let Some(src) = &viewer.source
                                && let Some(Ok(tile)) = covers.picture(src)
                            {
                                let (width, height) = fit_picture(tile.size(), bounds);
                                ui.image(tile).size(width, height).alt("评论图片预览");
                            } else {
                                ui.text("正在加载预览…").muted();
                            }
                        }
                        Some(Err(())) => {
                            ui.text("图片加载失败").text_sm();
                            if let Some(src) = &viewer.source
                                && ui.button("重新加载原图").small().clicked()
                            {
                                covers.retry_picture(ui, src);
                            }
                        }
                    });
                if close {
                    ui.close_dialog(key);
                    return;
                }
                if ui.shortcut_pressed(Shortcut::new('k')) {
                    group = self.picture_groups(viewer.id).previous;
                } else if ui.shortcut_pressed(Shortcut::new('j')) {
                    group = self.picture_groups(viewer.id).next;
                } else if count > 1 && ui.shortcut_pressed(Shortcut::new('h')) {
                    next = Some((viewer.index + count - 1) % count);
                } else if count > 1 && ui.shortcut_pressed(Shortcut::new('l')) {
                    next = Some((viewer.index + 1) % count);
                }
                if ui.shortcut_pressed(Shortcut::command('c')) {
                    match image {
                        Some(Ok(picture)) => {
                            let gif = viewer
                                .source
                                .as_deref()
                                .and_then(|src| covers.picture_gif(src));
                            copy = Some(Event::CopyPicture {
                                bitmap: picture.original,
                                gif,
                            });
                        }
                        Some(Err(())) => {
                            ui.toast("原图加载失败，请重新加载后再复制").danger();
                        }
                        None => {
                            ui.toast("原图加载中，请稍后再复制");
                        }
                    }
                }
            });
        if !ui.is_dialog_open(key) {
            ui.request_repaint();
        } else if let Some((row, id)) = group {
            self.active_mut().view.selected = Some(row);
            self.restore = Some((row, 0.0));
            self.show_picture(id, 0);
            ui.request_repaint();
        } else if let Some(index) = next {
            self.show_picture(viewer.id, index);
            ui.request_repaint();
        } else {
            self.viewer = Some(viewer);
        }
        copy
    }

    fn draft_editor(&mut self, ui: &mut Ui<'_>) -> (cpui::Response, bool) {
        let sending = self.post.is_pending();
        let enter = !sending
            && self.viewer.is_none()
            && !ui.input().shift
            && !ui.input().command
            && ui.input().preedit.is_empty()
            && ui.input().text.is_empty()
            && self
                .draft_input
                .as_ref()
                .is_some_and(|input| ui.key_pressed_on(input, Key::Enter))
            && ui.take_key(Key::Enter);
        let placeholder = match self.active().reply_to() {
            None => "发一条友善的评论".to_owned(),
            Some(reply) => self
                .comment(reply.parent)
                .filter(|c| !c.member.uname.is_empty())
                .map_or_else(
                    || "回复评论".to_owned(),
                    |c| format!("回复 @{}", c.member.uname),
                ),
        };
        let rows = if ui.window_size().1 < 560.0 { 3 } else { 6 };
        let input = ui
            .textarea(&mut self.active_mut().view.draft)
            .multiline(2)
            .max_rows(rows)
            .placeholder(placeholder)
            .disabled(sending)
            .response();
        self.draft_input = Some(input);
        if input.focused() {
            self.navigating = false;
            if ui.key_pressed(Key::Escape) && ui.take_key(Key::Escape) {
                ui.clear_focus();
                self.navigating = self.active().view.selected.is_some();
            }
        }
        if std::mem::take(&mut self.focus_draft) {
            ui.focus(&input);
        }
        (input, enter && input.focused())
    }

    fn composer(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>) {
        let sending = self.post.is_pending();
        let view = &self.active().view;
        ui.key(("composer", view.parent, view.draft_parent), |ui| {
            ui.column().w_fill().px(16).py(12).gap(8).children(|ui| {
                let theme = ui.theme();
                let (input, enter) = ui.with_theme(
                    cpui::Theme {
                        control_height: 37.,
                        border: theme.border_strong,
                        ..theme
                    },
                    |ui| self.draft_editor(ui),
                );
                let feed = self.active();
                let message = feed.view.draft.trim();
                let count = message.chars().count();
                let reply = feed.reply_to();
                let valid = !sending && (1..=MAX_CHARS).contains(&count);
                let mut send = false;
                ui.row()
                    .w_fill()
                    .items_center()
                    .flex_wrap()
                    .gap(4)
                    .children(|ui| {
                        let trigger = tooltip::small_button(ui, "表情", IconName::Smile, |b| {
                            b.disabled(sending).response()
                        })
                        .hint(ui, "表情");
                        crate::back::popup(ui, |ui| {
                            ui.popover(&trigger).w(240).children(|ui| {
                                ui.row().w_fill().flex_wrap().gap(4).children(|ui| {
                                    for text in [
                                        "[微笑]",
                                        "[星星眼]",
                                        "[doge]",
                                        "[笑哭]",
                                        "[喜欢]",
                                        "[打call]",
                                        "[吃瓜]",
                                        "[抱拳]",
                                        "[脱单doge]",
                                    ] {
                                        if ui.button(text).small().ghost().clicked() {
                                            let end = feed.view.draft.len();
                                            let range = ui
                                                .text_selection(&input)
                                                .map_or(end..end, |s| s.range());
                                            ui.replace_text(&input, range, text);
                                            ui.close_popover();
                                            ui.focus(&input);
                                        }
                                    }
                                });
                            })
                        });
                        if count > 0 {
                            let danger = ui.theme().danger;
                            let counter =
                                ui.text(format_args!("{count}/{MAX_CHARS}")).text_size(12);
                            if count > MAX_CHARS {
                                counter.text_color(danger);
                            } else {
                                counter.muted();
                            }
                        }
                        if count > 0
                            && let Some(target) = reply
                            && target.parent != feed.view.parent
                            && let Some(parent) = self.comment(target.parent)
                            && !parent.member.uname.is_empty()
                        {
                            ui.column().min_w(0).w_fill().children(|ui| {
                                ui.text(format!("回复 @{}", parent.member.uname))
                                    .text_size(12)
                                    .muted()
                                    .truncate();
                            });
                        } else {
                            ui.spacer();
                        }
                        let label = if reply.is_some() { "回复" } else { "发布" };
                        let button = cpui::Theme {
                            font_size_sm: 14.,
                            accent: if valid || sending {
                                theme.accent
                            } else {
                                theme.accent.alpha(0.4)
                            },
                            accent_foreground: cpui::Color::hex(0xffffff),
                            disabled_opacity: 0.36,
                            ..theme
                        };
                        send = ui.with_theme(button, |ui| {
                            ui.button(label)
                                .primary()
                                .small()
                                .loading(sending)
                                .disabled(!valid)
                                .response()
                                .hint(ui, "Enter 发布，Shift+Enter 换行")
                                .clicked()
                        });
                    });
                if valid && (send || enter) {
                    let aid = self.aid;
                    let message = message.to_owned();
                    self.post.request(ui, client, |client| async move {
                        let submitted = client.add_comment(aid, &message, reply).await?;
                        Ok((reply, submitted))
                    });
                    ui.request_repaint();
                }
            });
        });
    }
}

#[cfg(test)]
impl Comments {
    pub(crate) fn fixture(covers: &mut Covers) -> anyhow::Result<Self> {
        let mut result = Self {
            aid: 7,
            account: Some(42),
            ..Default::default()
        };
        let mut first = Comment {
            rpid: 1,
            like: 20,
            ctime: 1_798_000_000,
            ..Default::default()
        };
        first.member.mid = 10;
        first.member.uname = "视频作者".into();
        first.member.level_info.current_level = 6;
        first.reply_control.location = "河南".into();
        first.content.message = "壁纸与桌面设置".into();
        let src = "https://example.invalid/fixture.png";
        first.content.pictures.push(CommentPicture {
            img_src: src.into(),
            img_width: 1400,
            img_height: 800,
        });
        let image = Bitmap::from_rgba(490, 280, [200, 220, 242, 255].repeat(490 * 280))
            .ok_or_else(|| anyhow::anyhow!("thumbnail"))?;
        covers.seed_picture(src, image);
        let mut second = Comment {
            rpid: 2,
            rcount: 4,
            ctime: first.ctime,
            like: 12,
            ..Default::default()
        };
        second.member.mid = 11;
        second.member.uname = "示例用户".into();
        second.member.level_info.current_level = 5;
        second.reply_control.location = "湖南".into();
        second.content.message = "这里有一条包含中文、English 和数字 123 的多行评论。".into();
        let mut child = second.clone();
        child.rpid = 3;
        child.parent = 2;
        child.rcount = 0;
        child.content.message = "这里是楼中楼回复".into();
        second.replies = Some(vec![child]);
        result.roots.append(CommentPage {
            replies: Some(vec![first, second]),
            ..CommentPage::default()
        });
        result.roots.total = 24;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(rpid: u64, parent: u64) -> Comment {
        Comment {
            rpid,
            parent,
            ..Comment::default()
        }
    }

    fn page(total: u64, replies: Vec<Comment>) -> CommentPage {
        let mut page = CommentPage {
            replies: Some(replies),
            ..CommentPage::default()
        };
        page.page.count = total;
        page
    }

    fn picture(width: u32, height: u32) -> CommentPicture {
        CommentPicture {
            img_src: "//i0.hdslb.com/bfs/new_dyn/example.jpg@200w.png?x=1".into(),
            img_width: width,
            img_height: height,
        }
    }

    #[test]
    fn comment_paging_applies_each_response_once_and_discards_old_pages_on_reload() {
        let mut comments = Comments::default();
        let (first, pending) = ApiAction::controlled();
        comments.roots.load = pending;
        assert!(comments.refreshing());
        assert!(!comments.roots.poll());
        assert!(
            first
                .send(Ok(LoadedPage::Numbered(page(2, vec![comment(1, 0)]))))
                .is_ok()
        );
        assert!(comments.roots.poll());
        assert!(!comments.roots.poll());
        assert_eq!(comments.roots.page, 1);
        assert_eq!(comments.roots.order, [1]);
        assert!(!comments.refreshing());

        let (next, pending) = ApiAction::controlled();
        comments.roots.load = pending;
        comments.reload();
        assert!(
            next.send(Ok(LoadedPage::Numbered(page(2, vec![comment(2, 0)]))))
                .is_err()
        );
        assert!(!comments.roots.poll());
        assert!(comments.roots.order.is_empty());
        assert_eq!(comments.roots.page, 0);
    }

    #[test]
    fn changing_comment_order_keeps_the_draft_and_restarts_paging() -> anyhow::Result<()> {
        struct Header(Comments);
        impl cpui::App for Header {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.header(ui);
            }
        }
        let mut app = Header(Comments::fixture(&mut Covers::new()?)?);
        app.0.roots.view.draft = "尚未发送的评论".into();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 120., 1.)?;
        for (label, expected) in [
            ("按时间", CommentSort::Latest),
            ("按热度", CommentSort::Hot),
        ] {
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, label)?;
            assert_eq!(app.0.sort, expected);
            assert_eq!(app.0.roots.view.draft, "尚未发送的评论");
            assert_eq!(app.0.roots.page, 0);
        }
        Ok(())
    }

    #[test]
    fn comment_emotes_keep_text_and_prefer_the_longest_image_token() -> serde_json::Result<()> {
        let content = serde_json::from_value(serde_json::json!({
            "message":"正文[笑][笑] :) [笑]",
            "emote":{
                "[笑]": {"url":"//example.invalid/1.png"},
                "[笑][笑]": {"url":"//example.invalid/2.png"},
                ":)": {"url":":)"}
            }
        }))?;
        assert_eq!(
            message_parts(&content),
            [
                ("正文", None),
                ("[笑][笑]", Some("//example.invalid/2.png")),
                (" :) ", None),
                ("[笑]", Some("//example.invalid/1.png")),
            ]
        );
        Ok(())
    }

    #[test]
    fn comment_picture_tiles_use_source_aspect_and_fit_nested_rows() {
        assert_eq!(tile_bounds(266., &picture(1400, 800), true), (240., 137.));
        assert_eq!(tile_bounds(266., &picture(500, 1000), true), (160., 320.));
        assert_eq!(tile_bounds(180., &picture(800, 600), true), (180., 135.));
        assert_eq!(tile_bounds(266., &picture(800, 600), false), (107., 80.));
        assert_eq!(tile_bounds(266., &picture(0, 0), true), (240., 180.));
    }

    #[test]
    fn compact_metadata_uses_beijing_dates_and_omits_empty_fields() {
        let mut c = comment(10, 0);
        c.reply_control.time_desc = " 1天前发布 ".into();
        c.reply_control.location = " IP属地： 上海 ".into();
        assert_eq!(metadata(&c, 0), "1天前 · 上海");
        c.ctime = 16 * 3600;
        assert_eq!(metadata(&c, c.ctime + 3 * 86_400), "1天前 · 上海");
        assert_eq!(metadata(&c, c.ctime + 3 * 86_400 + 1), "1970-01-02 · 上海");
        c.reply_control.location = "IP属地: ".into();
        assert_eq!(metadata(&c, c.ctime), "1天前");
        assert_eq!(compact_count(9999), "9999");
        assert_eq!(compact_count(10000), "1.0万");
        assert_eq!(compact_count(120_000_000), "1.2亿");
    }

    #[test]
    fn preview_reply_targets_the_child_before_the_thread_loads() {
        let mut comments = Comments::default();
        let mut root = comment(10, 0);
        root.replies = Some(vec![comment(11, 10)]);
        comments.roots.append(page(1, vec![root]));
        comments.open(11, (0, 12.0));
        assert_eq!(
            comments.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 11
            })
        );
        assert!(comments.navigating());
        assert!(comments.active().rows().eq([10, 11]));
        assert!(comments.comment(11).is_some());
        comments.active_mut().append(page(1, vec![comment(11, 10)]));
        comments.set_liked(11, true);
        assert!(comments.comment(11).is_some_and(Comment::liked));
        comments.back();
        assert!(comments.comment(11).is_some_and(Comment::liked));
        comments.set_liked(11, false);
        assert_eq!(comments.comment(11).map(|c| c.like), Some(0));
        assert_eq!(comments.roots.selected_id(), Some(10));
        assert_eq!(comments.restore, Some((0, 12.0)));
    }

    #[test]
    fn gallery_follows_visible_previews_and_stays_in_the_active_branch() {
        let illustrated = |id, parent| {
            let mut c = comment(id, parent);
            c.content.pictures.push(picture(400, 300));
            c
        };
        let mut comments = Comments::default();
        let mut root = illustrated(10, 0);
        root.replies = Some(vec![
            comment(11, 10),
            illustrated(12, 10),
            illustrated(13, 10),
        ]);
        comments
            .roots
            .append(page(3, vec![root, comment(20, 0), illustrated(30, 0)]));
        let first = comments.picture_groups(10);
        assert_eq!(first.previous, None);
        assert_eq!(first.next, Some((0, 12)));
        let middle = comments.picture_groups(12);
        assert_eq!(middle.previous, Some((0, 10)));
        assert_eq!(middle.next, Some((2, 30)));
        let last = comments.picture_groups(30);
        assert_eq!(last.previous, Some((0, 12)));
        assert_eq!(last.next, None);
        comments.open(10, (0, 0.0));
        comments.active_mut().append(page(
            3,
            vec![
                illustrated(12, 10),
                illustrated(13, 10),
                illustrated(14, 12),
            ],
        ));
        assert_eq!(comments.picture_groups(12).next, Some((2, 14)));
        assert_eq!(comments.picture_groups(14).next, Some((3, 13)));
        comments.open(12, (1, 0.0));
        let group = comments.picture_groups(12);
        assert_eq!(group.previous, Some((0, 10)));
        assert_eq!(group.next, Some((2, 14)));
        assert_eq!(comments.picture_groups(10).next, Some((1, 12)));
        assert_eq!(comments.picture_groups(14).next, None);
    }

    struct CardFixture {
        comments: Comments,
        root: Comment,
        covers: Covers,
        author: Option<u64>,
        tiles: Vec<Rect>,
        opened: Vec<u64>,
    }

    impl CardFixture {
        fn new(root: Comment) -> anyhow::Result<Self> {
            Ok(Self {
                comments: Comments::default(),
                root,
                covers: Covers::new()?,
                author: None,
                tiles: Vec::new(),
                opened: Vec::new(),
            })
        }
    }

    impl cpui::App for CardFixture {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let mut tiles = Vec::new();
            let mut action = None;
            self.comments.card(
                ui,
                &self.root,
                0,
                &mut CardContext {
                    interactive: true,
                    covers: &mut self.covers,
                    author: self.author,
                    signed_in: true,
                },
                &mut action,
                &mut tiles,
            );
            self.tiles = tiles.into_iter().map(|(rect, _)| rect).collect();
            match action {
                Some(Action::Space(mid)) => self.opened.push(mid),
                Some(Action::Like(id, liked)) if id == self.root.rpid => self.root.set_liked(liked),
                _ => {}
            }
        }
    }

    #[test]
    fn copying_a_comment_from_the_menu_requests_feedback() -> anyhow::Result<()> {
        let mut root = comment(1, 0);
        root.content.message = "原始评论内容\n".into();
        let mut app = CardFixture::new(root)?;
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(420., 320., 1.)?;
        ctx.frame(&mut screen, &mut app);
        let message = app.root.content.message.clone();
        let body = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.value() == Some(message.trim_end()))
            .and_then(|(_, node)| node.bounds())
            .ok_or_else(|| anyhow::anyhow!("missing comment body"))?;
        ctx.input.pointer = Some(((body.x0 + 4.) as f32, (body.y0 + 4.) as f32));
        ctx.input.secondary = true;
        ctx.frame(&mut screen, &mut app);
        let output = crate::tests::click_label(&mut ctx, &mut screen, &mut app, "复制评论")?;
        assert_eq!(output.clipboard, Some(message));
        assert!(output.copy_id.is_some());
        Ok(())
    }

    #[test]
    fn like_count_stays_clickable_without_a_tooltip() -> anyhow::Result<()> {
        use std::time::{Duration, Instant};

        let mut root = comment(1, 0);
        root.like = 3195;
        let mut app = CardFixture::new(root)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 240., 1.)?;
        let mut now = Instant::now();
        for (count, liked) in [("3195", true), ("3196", false)] {
            ctx.input.pointer = None;
            ctx.input.time = Some(now);
            ctx.frame(&mut screen, &mut app);
            let bounds = ctx
                .accessibility()
                .nodes
                .into_iter()
                .find(|(_, n)| n.value() == Some(count))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing like count {count}"))?;
            ctx.input.pointer = Some((
                ((bounds.x0 + bounds.x1) / 2.) as f32,
                ((bounds.y0 + bounds.y1) / 2.) as f32,
            ));
            for _ in 0..3 {
                now += Duration::from_millis(250);
                ctx.input.time = Some(now);
                ctx.frame(&mut screen, &mut app);
            }
            assert!(
                !ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, n)| n.role() == cpui::accesskit::Role::Tooltip)
            );
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, count)?;
            assert_eq!(app.root.liked(), liked);
        }
        Ok(())
    }

    #[test]
    fn author_like_shares_the_name_row_when_it_fits() -> anyhow::Result<()> {
        for (width, name, expandable, inline) in [
            (302., "评论区小伙伴", false, true),
            (302., "一个非常长的评论区昵称", false, false),
            (196., "评论区小伙伴", false, false),
            (302., "短昵称", true, true),
        ] {
            let mut root = comment(1, 0);
            root.member.uname = name.into();
            root.member.level_info.current_level = 6;
            root.up_action.like = true;
            root.content.message = "这是一条得到 UP 主点赞的评论。".into();
            root.like = 2753;
            root.reply_control.time_desc = "昨天".into();
            let mut app = CardFixture::new(root)?;
            if expandable {
                let mut thread = Feed::thread(&comment(9, 0), 9);
                thread.children.insert(1, vec![2]);
                app.comments.thread = Some(thread);
            }
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(width, 216., 1.75, &crate::options(true).fonts)?;
            for _ in 0..4 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |text| {
                nodes
                    .iter()
                    .find(|(_, n)| {
                        n.value() == Some(text)
                            || (n.role() == cpui::accesskit::Role::Button
                                && n.label() == Some(text))
                    })
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {text}"))
            };
            let user = bounds(name)?;
            let badge = bounds(AUTHOR_LIKE)?;
            let body = bounds(app.root.content.message.as_str())?;
            assert!(badge.x1 <= f64::from(width) - 8.);
            assert_eq!(
                nodes
                    .iter()
                    .filter(|(_, n)| n.value() == Some(AUTHOR_LIKE))
                    .count(),
                1
            );
            if inline {
                assert!(badge.x0 > bounds("LV6")?.x1);
                assert!(badge.y0 < user.y1 && badge.y1 > user.y0);
            } else {
                assert!(badge.y0 >= body.y1);
            }
            if expandable {
                let button = bounds("至少 1 条回复")?;
                assert!(button.y0 < user.y1 && button.y1 > user.y0);
            }
        }
        Ok(())
    }

    #[test]
    fn avatar_and_name_open_their_own_space_and_only_the_author_has_an_up_badge()
    -> anyhow::Result<()> {
        let mut root = comment(1, 0);
        root.member.mid = 41;
        root.member.uname = "主评用户".into();
        root.up_action.like = true;
        let mut child = comment(2, 1);
        child.member.mid = 42;
        child.member.uname = "预览用户".into();
        let mut unknown = comment(3, 1);
        unknown.member.uname = "未知用户".into();
        root.replies = Some(vec![child, unknown]);
        for width in [196., 360.] {
            let mut app = CardFixture::new(root.clone())?;
            let mut ctx = cpui::Context::new(cpui::Theme::dark());
            let mut screen = cpui::Offscreen::new(width, 720., 1.)?;
            for author in [None, Some(0), Some(42)] {
                app.author = author;
                ctx.frame(&mut screen, &mut app);
                let badges = ctx
                    .accessibility()
                    .nodes
                    .into_iter()
                    .filter(|(_, n)| n.value() == Some("UP"))
                    .count();
                assert_eq!(badges, usize::from(author == Some(42)));
            }
            for name in ["主评用户", "预览用户", "未知用户"] {
                for avatar in [true, false] {
                    let bounds = ctx
                        .accessibility()
                        .nodes
                        .into_iter()
                        .find(|(_, n)| {
                            if avatar {
                                n.label() == Some(name)
                            } else {
                                n.value() == Some(name)
                            }
                        })
                        .and_then(|(_, n)| n.bounds())
                        .ok_or_else(|| anyhow::anyhow!("missing {name}, avatar={avatar}"))?;
                    assert!(bounds.x1 > bounds.x0 && bounds.x1 <= f64::from(width));
                    ctx.input.pointer = Some((
                        ((bounds.x0 + bounds.x1) / 2.) as f32,
                        ((bounds.y0 + bounds.y1) / 2.) as f32,
                    ));
                    (ctx.input.pressed, ctx.input.down) = (true, true);
                    ctx.frame(&mut screen, &mut app);
                    (ctx.input.released, ctx.input.down) = (true, false);
                    ctx.frame(&mut screen, &mut app);
                }
            }
            assert_eq!(app.opened, [41, 41, 42, 42]);
        }
        Ok(())
    }

    #[test]
    fn comment_image_emotes_stay_inline_with_selectable_text() -> anyhow::Result<()> {
        let mut root = comment(1, 0);
        let url = "//example.invalid/emoji.png";
        root.content = serde_json::from_value(serde_json::json!({
            "message":"正文[笑]尾声",
            "emote": { "[笑]": {"url":url} }
        }))?;
        let mut app = CardFixture::new(root)?;
        let bitmap = Bitmap::from_rgba(64, 64, [255, 80, 0, 200].repeat(64 * 64))
            .ok_or_else(|| anyhow::anyhow!("emote"))?;
        app.covers.seed_emote(url, bitmap);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(302., 380., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |text| {
            nodes
                .iter()
                .find(|(_, n)| n.label() == Some(text) || n.value() == Some(text))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))
        };
        let (start, icon, end) = (bounds("正文")?, bounds("[笑]")?, bounds("尾声")?);
        assert!((icon.x1 - icon.x0 - 20.).abs() <= 1.);
        assert!(start.x1 <= icon.x0 && icon.x1 <= end.x0);
        assert!(start.y0 < icon.y1 && end.y1 > icon.y0);
        Ok(())
    }

    #[test]
    fn changing_reply_counts_keeps_the_button_and_following_comment_in_place() -> anyhow::Result<()>
    {
        for (width, scale) in [(224., 1.), (340., 1.75), (480., 1.)] {
            let mut root = comment(10, 0);
            root.rcount = 50;
            let mut first = comment(11, 10);
            first.member.uname = "第一位用户".into();
            first.member.level_info.current_level = 6;
            first.up_action.like = true;
            first.content.message = "正文位置保持不变".into();
            first.reply_control.time_desc = "昨天".into();
            let mut second = comment(12, 10);
            second.member.uname = "第二位用户".into();
            root.replies = Some(vec![first, second]);
            let mut comments = Comments::default();
            comments.roots.append(page(1, vec![root]));
            let mut app = CommentList(
                comments,
                Arc::new(Client::with_data_dir(None)?),
                Covers::new()?,
            );
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(width, 520., scale, &crate::options(true).fonts)?;
            let mut previous = None;
            let mut now = std::time::Instant::now();
            for (count, text, label) in [
                (ReplyCount::Unknown, "", "查看回复"),
                (ReplyCount::AtLeast(12), "12+", "至少 12 条回复"),
                (ReplyCount::Exact(18), "18", "18 条回复"),
                (ReplyCount::AtLeast(123), "123+", "至少 123 条回复"),
                (ReplyCount::Exact(12345), "12345", "12345 条回复"),
                (ReplyCount::Exact(0), "", "进入讨论"),
            ] {
                assert_eq!(count.labels().0, text);
                ctx.input.time = Some(now);
                ctx.input.pointer = None;
                app.0.preview_counts.insert(11, count);
                for _ in 0..3 {
                    ctx.frame(&mut screen, &mut app);
                }
                let nodes = ctx.accessibility().nodes;
                let bounds = |text: &str| {
                    nodes
                        .iter()
                        .find(|(_, n)| n.value() == Some(text) || n.label() == Some(text))
                        .and_then(|(_, n)| n.bounds())
                        .ok_or_else(|| anyhow::anyhow!("missing {text}"))
                };
                let user = bounds("第一位用户")?;
                let button = bounds(label)?;
                assert!(button.x0 >= user.x1 && button.x1 <= f64::from(width));
                assert!(button.y0 < user.y1 && button.y1 > user.y0);
                let positions = [
                    button.x1,
                    button.y0,
                    bounds("正文位置保持不变")?.y0,
                    bounds(AUTHOR_LIKE)?.y0,
                    bounds("第二位用户")?.y0,
                ];
                if let Some(before) = previous.replace(positions) {
                    assert_eq!(before, positions, "{width} {label}");
                }
                ctx.input.pointer = Some((
                    ((button.x0 + button.x1) / 2.) as f32,
                    ((button.y0 + button.y1) / 2.) as f32,
                ));
                for _ in 0..3 {
                    now += Duration::from_millis(300);
                    ctx.input.time = Some(now);
                    ctx.frame(&mut screen, &mut app);
                }
                assert!(
                    !ctx.accessibility()
                        .nodes
                        .iter()
                        .any(|(_, n)| n.role() == cpui::accesskit::Role::Tooltip)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn every_comment_has_one_discussion_entry_even_without_replies() -> anyhow::Result<()> {
        let mut root = comment(1, 0);
        root.replies = Some(vec![comment(2, 1), comment(3, 1)]);
        let mut app = CardFixture::new(root)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(302., 650., 1.)?;
        for total in [2, 4] {
            app.root.rcount = total;
            ctx.frame(&mut screen, &mut app);
            let nodes = ctx.accessibility().nodes;
            let count = |name| {
                nodes
                    .iter()
                    .filter(|(_, n)| n.label() == Some(name))
                    .count()
            };
            assert_eq!(count("回复"), 0);
            assert_eq!(count("展开回复"), 0);
            assert_eq!(count("进入讨论"), if total == 2 { 2 } else { 0 });
            assert_eq!(count("查看回复"), if total == 2 { 0 } else { 2 });
            assert_eq!(count("0 条回复"), 0);
            assert_eq!(count(&format!("{total} 条回复")), 1);
        }
        Ok(())
    }

    struct CommentList(Comments, Arc<Client>, Covers);

    fn preview_thread() -> Comments {
        let mut comments = Comments::default();
        let mut root = comment(10, 0);
        root.rcount = 100;
        let mut first = comment(11, 10);
        first.dialog = 11;
        first.content.message = "第一条预览".into();
        let mut second = comment(12, 11);
        second.dialog = 11;
        second.content.message = "第二条预览".into();
        root.replies = Some(vec![first, second]);
        comments.roots.append(page(1, vec![root]));
        comments
    }

    #[test]
    fn fallback_reuses_the_numbered_lookup_without_skipping_the_second_page() {
        let mut comments = preview_thread();
        let (tx, pending) = ApiAction::controlled();
        comments.lookup = Some(ReplyLookup {
            root: 10,
            request: PageRequest::Number(1),
            load: pending,
        });
        comments.open(11, (0, 0.));
        assert!(comments.lookup.is_some());
        comments.active_mut().append_dialog(11, 0, None);
        comments.adopt_lookup();
        assert!(comments.lookup.is_none());
        assert_eq!(comments.active_mut().take_request(false), None);
        assert!(
            tx.send(Ok(LoadedPage::Numbered(page(
                40,
                vec![comment(11, 10), comment(12, 11)]
            ))))
            .is_ok()
        );
        assert!(comments.active_mut().poll());
        assert_eq!(comments.active().next_page(), Some(PageRequest::Number(2)));
        comments.back();
        assert_eq!(comments.roots.items[&10].rcount, 40);
    }

    #[test]
    fn cached_dialog_ids_and_direct_counts_survive_repeated_previews() {
        let mut comments = preview_thread();
        comments.update_comment(12, |c| c.dialog = 0);
        let mut cached = Feed::thread(&comments.roots.items[&10], 10);
        cached.append_dialog(
            11,
            0,
            Some(CommentDialogPage {
                replies: vec![comment(12, 11), comment(12, 11), comment(13, 12)],
                next_floor: Some(91),
            }),
        );
        comments.remember(cached);
        let mut preview = comment(12, 11);
        preview.rcount = 900;
        let root = &comments.roots.items[&10];
        assert_eq!(
            comments.reply_count(root, &root.replies()[0]),
            ReplyCount::AtLeast(1)
        );
        assert_eq!(comments.reply_count(root, &preview), ReplyCount::AtLeast(1));
        assert_eq!(comments.lookup_request(12), None);
        comments.open(12, (0, 0.));
        assert_eq!(
            comments.active().next_page(),
            Some(PageRequest::Dialog {
                id: 11,
                min_floor: 91
            })
        );
        comments.back();
        for i in 0..RECENT_THREADS {
            comments.remember(Feed::thread(&comment(20 + i as u64, 0), 20 + i as u64));
        }
        assert!(comments.cached_thread(10).is_none());
        assert_eq!(
            comments.reply_count(&comments.roots.items[&10], &preview),
            ReplyCount::AtLeast(1)
        );
        comments.reload();
        assert!(comments.recent.is_empty());
        assert!(comments.preview_counts.is_empty());
    }

    #[test]
    fn hovering_a_preview_waits_for_a_stable_target_and_shares_the_result() -> anyhow::Result<()> {
        let mut app = CommentList(
            preview_thread(),
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 560., 1.)?;
        let start = std::time::Instant::now();
        for _ in 0..3 {
            ctx.input.time = Some(start);
            ctx.frame(&mut screen, &mut app);
        }
        let point = |text: &str| -> anyhow::Result<_> {
            let bounds = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, node)| node.value() == Some(text))
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))?;
            Ok(((bounds.x0 + 3.) as f32, (bounds.y0 + 3.) as f32))
        };
        let first = point("第一条预览")?;
        let second = point("第二条预览")?;
        for (ms, pointer, scroll) in [
            (10, first, 0.),
            (509, first, 0.),
            (510, second, 0.),
            (900, second, 12.),
            (910, second, 0.),
            (1399, second, 0.),
            (1400, second, 0.),
        ] {
            ctx.input.time = Some(start + Duration::from_millis(ms));
            ctx.input.pointer = Some(pointer);
            ctx.input.scroll = scroll;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.0.lookup.is_some(), ms == 1400, "at {ms} ms");
        }
        let lookup = app
            .0
            .lookup
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing lookup"))?;
        assert_eq!(
            lookup.request,
            PageRequest::Dialog {
                id: 11,
                min_floor: 0
            }
        );
        let (tx, pending) = ApiAction::controlled();
        lookup.load = pending;
        assert!(
            tx.send(Ok(LoadedPage::Dialog {
                id: 11,
                min_floor: 0,
                page: Some(CommentDialogPage {
                    replies: vec![comment(12, 11), comment(13, 12), comment(14, 11)],
                    next_floor: None,
                }),
            }))
            .is_ok()
        );
        app.0.poll_lookup();
        ctx.frame(&mut screen, &mut app);
        for label in ["2 条回复", "1 条回复"] {
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(label))
            );
        }
        app.0.open(12, (0, 0.));
        assert_eq!(app.0.active().visible(), &[13]);
        assert_eq!(app.0.active().next_page(), None);
        app.0.back();
        app.0.open(11, (0, 0.));
        assert_eq!(app.0.active().visible(), &[12, 14]);
        assert_eq!(app.0.active().next_page(), None);
        Ok(())
    }

    #[test]
    fn keyboard_dwell_transfers_the_running_lookup_when_opening_the_reply() -> anyhow::Result<()> {
        let mut comments = preview_thread();
        comments.open(10, (0, 0.));
        let mut child = comment(11, 10);
        child.dialog = 11;
        comments
            .active_mut()
            .append(page(100, vec![child, comment(12, 11)]));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 560., 1.)?;
        let start = std::time::Instant::now();
        for ms in [0, 1, 2, 10, 12, 509, 510] {
            ctx.input.time = Some(start + Duration::from_millis(ms));
            if ms == 10 {
                ctx.input.push_shortcut(Shortcut::new('j'));
            }
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.0.lookup.is_some(), ms == 510, "at {ms} ms");
        }
        let (tx, pending) = ApiAction::controlled();
        app.0
            .lookup
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing lookup"))?
            .load = pending;
        app.0.open(11, (1, 0.));
        assert!(app.0.lookup.is_none());
        assert!(app.0.active().load.is_pending());
        assert_eq!(app.0.active_mut().take_request(false), None);
        assert!(
            tx.send(Ok(LoadedPage::Dialog {
                id: 11,
                min_floor: 0,
                page: Some(CommentDialogPage {
                    replies: vec![comment(12, 11), comment(13, 11)],
                    next_floor: Some(91),
                }),
            }))
            .is_ok()
        );
        assert!(app.0.active_mut().poll());
        assert_eq!(app.0.active().visible(), &[12, 13]);
        assert_eq!(
            app.0.active().next_page(),
            Some(PageRequest::Dialog {
                id: 11,
                min_floor: 91
            })
        );
        Ok(())
    }

    #[test]
    fn preview_with_unknown_count_enters_the_discussion_without_a_reply_menu() -> anyhow::Result<()>
    {
        let mut root = comment(10, 0);
        root.rcount = 3;
        let mut child = comment(11, 10);
        child.member.uname = "回复者".into();
        child.content.message = "子评论".into();
        root.replies = Some(vec![child]);
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![root]));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(340., 540., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "查看回复")?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(
            ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, node)| node.value() == Some("子评论"))
        );
        assert_eq!(
            app.0.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 11
            })
        );
        assert!(app.0.navigating());
        app.0.back();
        assert!(app.0.thread.is_none());
        Ok(())
    }

    impl cpui::App for CommentList {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.0.list(
                ui,
                &self.1,
                &mut CardContext {
                    interactive: true,
                    covers: &mut self.2,
                    author: None,
                    signed_in: true,
                },
            );
        }
    }

    #[test]
    fn folded_line_reserves_space_only_when_another_line_follows() -> anyhow::Result<()> {
        let fonts = cpui::FontSystem::new(&crate::options(true).fonts)?;
        let theme = crate::theme();
        let text = "1234567890".repeat(40);
        let wrap = |message: &str, expanded| {
            MessageLines::wrap(&fonts, theme, &[(message, None)], 180., expanded)
        };
        let full = wrap(&text, true);
        let sixth = full.starts[COLLAPSED_LINES - 1];
        let seventh = full.starts[COLLAPSED_LINES];
        assert!(!wrap(&text[..seventh], false).overflows());
        let folded = wrap(&text, false);
        assert!(folded.overflows());
        assert!(sixth < folded.folded_end && folded.folded_end < seventh);
        assert_eq!(
            &folded.starts[..=COLLAPSED_LINES],
            &full.starts[..=COLLAPSED_LINES]
        );
        Ok(())
    }

    #[test]
    fn inline_expansion_fits_after_wrapped_text_or_emotes_before_pictures() -> anyhow::Result<()> {
        let url = "//example.invalid/emoji.png";
        for (width, message) in [
            (340., "长评论里有中文、English 和数字 123。".repeat(10)),
            (218., "[笑]".repeat(80)),
        ] {
            let mut root = comment(1, 0);
            root.member.uname = "评论用户".into();
            root.reply_control.time_desc = "昨天".into();
            root.content = serde_json::from_value(serde_json::json!({
                "message": message, "emote": { "[笑]": { "url": url } }
            }))?;
            root.content.pictures.push(picture(90, 60));
            let mut app = CardFixture::new(root)?;
            app.covers.seed_emote(
                url,
                Bitmap::from_rgba(64, 64, vec![255; 64 * 64 * 4])
                    .ok_or_else(|| anyhow::anyhow!("emote"))?,
            );
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(width, 400., 1.75, &crate::options(true).fonts)?;
            for _ in 0..4 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |text| {
                nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some(text) || n.value() == Some(text))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {text}"))
            };
            assert!(bounds("…").is_err());
            let button = bounds("展开评论")?;
            assert!(nodes.iter().any(|(_, node)| {
                (node.value().is_some() || node.label() == Some("[笑]"))
                    && node.bounds().is_some_and(|rect| {
                        rect.y0 < button.y1
                            && rect.y1 > button.y0
                            && (0.0..2.0).contains(&(button.x0 - rect.x1))
                    })
            }));
            assert!(button.x1 <= f64::from(width) - 8.);
            assert!(button.y1 <= f64::from(app.tiles[0].y));
            assert!(button.y1 < bounds("昨天")?.y0);
        }
        Ok(())
    }

    #[test]
    fn comment_expansion_requires_visible_overflow_for_both_mouse_and_keyboard()
    -> anyhow::Result<()> {
        let client = Arc::new(Client::with_data_dir(None)?);
        let url = "//example.invalid/emoji.png";
        for (lines, emote, width, scale) in [
            (1, true, 340., 1.75),
            (6, false, 340., 1.),
            (7, false, 340., 1.),
            (7, true, 218., 1.75),
        ] {
            let mut root = comment(1, 0);
            root.member.uname = "评论用户".into();
            root.reply_control.time_desc = "2 天前".into();
            let mut reply = comment(2, 1);
            reply.member.uname = "回复用户".into();
            reply.content.message = "一条回复".into();
            root.replies = Some(vec![reply]);
            let mut rows = vec!["一行评论"; lines];
            if lines > COLLAPSED_LINES {
                rows[COLLAPSED_LINES - 1] = "末行评论";
            }
            let mut message = rows.join("\n");
            let mut covers = Covers::new()?;
            if emote {
                message.push_str("[笑]");
                root.content = serde_json::from_value(serde_json::json!({
                    "emote": { "[笑]": { "url": url } }
                }))?;
                let bitmap = Bitmap::from_rgba(64, 64, vec![255; 64 * 64 * 4])
                    .ok_or_else(|| anyhow::anyhow!("emote"))?;
                covers.seed_emote(url, bitmap);
            }
            root.content.message = message;
            let mut comments = Comments::default();
            comments.roots.append(page(1, vec![root]));
            let mut app = CommentList(comments, client.clone(), covers);
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen =
                cpui::Offscreen::with_fonts(width, 500., scale, &crate::options(true).fonts)?;
            let has = |ctx: &cpui::Context, label: &str| {
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| node.label() == Some(label))
            };
            let top = |ctx: &cpui::Context, text: &str| {
                ctx.accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, node)| node.value() == Some(text))
                    .and_then(|(_, node)| node.bounds())
                    .map(|rect| rect.y0)
                    .unwrap_or_else(|| panic!("missing {text}"))
            };
            ctx.input.push_shortcut(Shortcut::new('i'));
            for _ in 0..4 {
                ctx.frame(&mut screen, &mut app);
            }
            assert_eq!(app.0.roots.selected_id(), Some(1));
            assert_eq!(
                has(&ctx, "展开评论"),
                lines > 6,
                "{lines} lines, emote={emote}"
            );
            if lines > 6 {
                let focus = crate::player::assert_sidebar_card_focus(&screen, scale);
                let expand = ctx
                    .accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, n)| n.label() == Some("展开评论"))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing expansion control"))?;
                assert!(expand.x1 < f64::from(width) - 16. && expand.y1 < focus.end);
                assert!((expand.y0 - top(&ctx, "末行评论")).abs() < 2.);
                assert!(expand.y1 <= top(&ctx, "2 天前"));
            }
            let metadata = top(&ctx, "2 天前");
            let reply = top(&ctx, "一条回复");
            ctx.input.push_shortcut(Shortcut::new('e'));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.0.expanded.contains(&1), lines > 6);
            ctx.frame(&mut screen, &mut app);
            assert_eq!(has(&ctx, "收起评论"), lines > 6);
            if lines > 6 {
                let expanded = top(&ctx, "2 天前");
                let collapse = ctx
                    .accessibility()
                    .nodes
                    .into_iter()
                    .find(|(_, n)| n.label() == Some("收起评论"))
                    .and_then(|(_, n)| n.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing collapse control"))?;
                assert!(collapse.y1 <= expanded);
                assert!(
                    expanded - metadata >= f64::from(LINE_HEIGHT) - 1.,
                    "{metadata} -> {expanded}"
                );
                assert!(top(&ctx, "一条回复") > reply);
                let shot = screen.snapshot();
                let start = (metadata * f64::from(scale)).ceil() as usize;
                let end = (expanded * f64::from(scale)).floor() as usize;
                assert!(
                    shot.pixels
                        .chunks_exact(shot.width as usize)
                        .take(end)
                        .skip(start)
                        .flatten()
                        .any(|pixel| {
                            let [_, r, g, b] = pixel.to_be_bytes();
                            r.min(g).min(b) > 160
                        })
                );
                crate::tests::click_label(&mut ctx, &mut screen, &mut app, "收起评论")?;
                assert!(app.0.expanded.is_empty());
                ctx.frame(&mut screen, &mut app);
                assert_eq!(top(&ctx, "一条回复"), reply);
                crate::tests::click_label(&mut ctx, &mut screen, &mut app, "展开评论")?;
                assert!(app.0.expanded.contains(&1));
                ctx.frame(&mut screen, &mut app);
                assert_eq!(top(&ctx, "2 天前"), expanded);
            }
        }
        Ok(())
    }

    #[test]
    fn focus_keeps_picture_and_replies_inside_the_comment() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let mut comments = Comments::fixture(&mut covers)?;
        let first = comments
            .roots
            .items
            .get_mut(&1)
            .ok_or_else(|| anyhow::anyhow!("missing root"))?;
        first.rcount = 20;
        let mut reply = comment(4, 1);
        reply.member.uname = "看视频的朋友".into();
        reply.member.level_info.current_level = 5;
        reply.content.message = "请问桌面上的时钟和天气是用什么工具做的？".into();
        let mut answer = reply.clone();
        answer.rpid = 5;
        answer.member.uname = first.member.uname.clone();
        answer.content.message = "时钟和天气都是系统自带的组件。".into();
        first.replies = Some(vec![reply, answer]);
        let mut app = CommentList(comments, Arc::new(Client::with_data_dir(None)?), covers);
        let mut ctx = cpui::Context::new(crate::theme());
        let scale = 1.75;
        let mut screen =
            cpui::Offscreen::with_fonts(340., 585., scale, &crate::options(true).fonts)?;
        let bounds = |ctx: &cpui::Context, label: &str| {
            ctx.accessibility()
                .nodes
                .into_iter()
                .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))
        };
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let picture = bounds(&ctx, "查看评论图片")?;
        ctx.input.push_shortcut(Shortcut::new('i'));
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(picture, bounds(&ctx, "查看评论图片")?);
        let avatar = bounds(&ctx, "视频作者")?;
        let expand = bounds(&ctx, "20 条回复")?;
        let frame = crate::player::assert_sidebar_card_focus(&screen, scale);
        assert!(
            avatar.x0 >= 24. && avatar.y0 >= frame.start + 7.5,
            "{avatar:?}"
        );
        assert!(picture.x1 <= 316.);
        assert!(expand.y1 + 7.5 <= frame.end, "{expand:?}");
        Ok(())
    }

    #[test]
    fn continuous_replies_are_readable_in_one_view_and_continue_at_eight() -> anyhow::Result<()> {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 0.));
        let mut replies: Vec<_> = (11..=20)
            .map(|id| {
                let mut reply = comment(id, id - 1);
                reply.member.uname = format!("作者{id}");
                reply.content.message = format!("内容{id}");
                reply
            })
            .collect();
        replies.extend([comment(21, 10), comment(22, 21), comment(23, 21)]);
        comments.active_mut().append(page(13, replies));
        assert_eq!(comments.active().visible(), &[11, 21]);
        assert!(comments.active().rows().eq((10..=18).chain([21])));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 1560., 1.)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |value: &str| {
            nodes
                .iter()
                .find(|(_, n)| n.value() == Some(value))
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {value}"))
        };
        assert!(bounds("回复 @作者11")?.y0 < bounds("内容12")?.y0);
        assert!(bounds("内容11")?.x0 < bounds("内容12")?.x0);
        assert_eq!(bounds("内容12")?.x0, bounds("内容18")?.x0);
        assert!(bounds("内容19").is_err());
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, n)| n.label() == Some("1 条回复"))
                .count(),
            CHAIN_LIMIT
        );
        let mut key = |app: &mut CommentList, key: char| {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, app);
            ctx.frame(&mut screen, app);
            app.0.active().selected_id()
        };
        for id in 11..=18 {
            assert_eq!(key(&mut app, 'j'), Some(id));
        }
        assert_eq!(key(&mut app, 'l'), Some(18));
        assert!(app.0.active().rows().eq([10, 18, 19, 20]));
        assert_eq!(key(&mut app, 'j'), Some(19));
        assert_eq!(key(&mut app, 'h'), Some(18));
        assert_eq!(key(&mut app, 'j'), Some(21));
        assert_eq!(key(&mut app, 'l'), Some(21));
        assert!(app.0.active().rows().eq([10, 21, 22, 23]));
        assert_eq!(key(&mut app, 'b'), Some(21));
        assert_eq!(key(&mut app, 'k'), Some(18));
        assert_eq!(key(&mut app, 'b'), Some(10));
        assert!(app.0.thread.is_none());
        Ok(())
    }

    #[test]
    fn arrival_of_a_fork_keeps_anchors_and_preserves_the_selected_reply_draft() {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 0.));
        let thread = comments.active_mut();
        thread.append(page(
            8,
            vec![comment(11, 10), comment(12, 11), comment(15, 10)],
        ));
        thread.step(0, 3);
        thread.view.position = (3, 7.);
        thread.append(page(8, vec![comment(13, 12), comment(14, 13)]));
        assert_eq!(thread.selected_id(), Some(15));
        assert_eq!(thread.view.position, (5, 7.));
        thread.step(0, -1);
        comments.focus_composer();
        let thread = comments.active_mut();
        assert_eq!(
            thread.reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 14
            })
        );
        thread.view.draft = "给最后一位".into();
        thread.append(page(8, vec![comment(16, 12)]));
        assert!(thread.rows().eq([10, 11, 12, 15]));
        assert_eq!(thread.selected_id(), Some(12));
        assert_eq!(thread.view.position, (3, 7.));
        assert_eq!(thread.reply_to().map(|target| target.parent), Some(14));
        comments.focus_composer();
        let thread = comments.active_mut();
        assert!(thread.view.draft.is_empty());
        assert_eq!(thread.reply_to().map(|target| target.parent), Some(12));
        thread.view.draft = "回复分支".into();
        comments.open(12, (2, 0.));
        comments.active_mut().step(0, 2);
        comments.focus_composer();
        assert_eq!(comments.active().view.draft, "给最后一位");
        comments.back();
        assert!(!comments.apply_posted_reply(14, Some(comment(17, 14))));
        let thread = comments.active();
        assert_eq!(thread.children[&14], [17]);
        assert_eq!(thread.view.draft, "回复分支");
        assert_eq!(thread.items[&14].rcount, 1);
        assert_eq!(thread.visible(), &[11, 15]);
    }

    #[test]
    fn a_late_dialog_parent_attaches_its_chain_only_once() {
        let mut thread = Feed::thread(&comment(10, 0), 10);
        thread.append(page(2, vec![comment(11, 10), comment(13, 12)]));
        assert!(thread.rows().eq([10, 11, 13]));
        thread.append_dialog(
            11,
            0,
            Some(CommentDialogPage {
                replies: vec![comment(12, 11)],
                next_floor: None,
            }),
        );
        assert!(thread.rows().eq([10, 11, 12, 13]));
        assert_eq!(thread.visible(), &[11]);
    }

    #[test]
    fn replying_to_the_root_from_a_finished_dialog_refreshes_the_root_page() {
        let mut comments = preview_thread();
        comments.open(11, (0, 0.));
        let thread = comments.active_mut();
        thread.append_dialog(
            11,
            0,
            Some(CommentDialogPage {
                replies: vec![comment(12, 11)],
                next_floor: None,
            }),
        );
        thread.step(0, -1);
        comments.focus_composer();
        assert_eq!(
            comments.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 10
            })
        );
        assert!(!comments.apply_posted_reply(10, None));
        assert_eq!(
            comments.lookup.as_ref().map(|l| l.request),
            Some(PageRequest::Number(1))
        );
        assert_eq!(comments.active().next_page(), None);
        assert_eq!(comments.active().view.parent, 11);
    }

    #[test]
    fn expanding_a_reply_shows_the_original_comment_above_the_branch() -> anyhow::Result<()> {
        let message = |id, parent, text: &str| {
            let mut c = comment(id, parent);
            c.content.message = text.into();
            c
        };
        let mut root = message(10, 0, "首评论");
        root.rcount = 3;
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![root]));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 540., 1.)?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "3 条回复")?;
        app.0.active_mut().append(page(
            3,
            vec![
                message(11, 10, "另一条回复"),
                message(12, 10, "第一条回复"),
                message(13, 12, "接着回复"),
            ],
        ));
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "1 条回复")?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let mut bottom = 0.;
        for text in ["首评论", "第一条回复", "接着回复"] {
            let mut matches = nodes.iter().filter(|(_, node)| node.value() == Some(text));
            let bounds = matches
                .next()
                .and_then(|(_, node)| node.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {text}"))?;
            assert!(matches.next().is_none());
            assert!(bounds.y0 >= bottom && bounds.y1 <= 540.);
            bottom = bounds.y1;
        }
        assert!(!nodes.iter().any(|(_, n)| n.value() == Some("另一条回复")));
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, n)| n.label() == Some("进入讨论"))
                .count(),
            1
        );
        assert_eq!(app.0.active().selected_id(), Some(12));
        Ok(())
    }

    #[test]
    fn entering_a_preview_reveals_the_chosen_reply_below_a_long_root() -> anyhow::Result<()> {
        let mut root = comment(10, 0);
        root.content.message = "很长的首评论，".repeat(100);
        let mut child = comment(11, 10);
        child.content.message = "选中的回复".into();
        root.replies = Some(vec![child]);
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![root]));
        comments.expanded.insert(10);
        comments.open(11, (0, 140.));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::with_fonts(340., 260., 1., &crate::options(true).fonts)?;
        for _ in 0..6 {
            ctx.frame(&mut screen, &mut app);
        }
        let reply = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.value() == Some("选中的回复"))
            .and_then(|(_, node)| node.bounds())
            .ok_or_else(|| anyhow::anyhow!("missing selected reply"))?;
        assert!(reply.y0 >= 0. && reply.y1 <= 260., "{reply:?}");
        Ok(())
    }

    #[test]
    fn scrolling_toward_the_end_arms_one_more_reply_batch() -> anyhow::Result<()> {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 0.));
        comments
            .active_mut()
            .append(page(80, (11..=30).map(|id| comment(id, 10)).collect()));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 320., 1.)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.0.active_mut().take_request(false), None);
        ctx.input.pointer = Some((110., 120.));
        ctx.input.scroll = 5000.;
        for _ in 0..6 {
            ctx.frame(&mut screen, &mut app);
        }
        let thread = app.0.active_mut();
        assert_eq!(thread.view.target, 20 + REPLY_BATCH);
        assert_eq!(thread.take_request(false), Some(PageRequest::Number(2)));
        assert!(!thread.can_prefetch());
        Ok(())
    }

    #[test]
    fn reply_scroll_survives_remount_and_back_restores_the_parent() -> anyhow::Result<()> {
        let mut comments = Comments::default();
        comments
            .roots
            .append(page(20, (1..=20).map(|id| comment(id, 0)).collect()));
        comments.open(6, (4, 17.));
        comments
            .active_mut()
            .append(page(20, (21..=40).map(|id| comment(id, 6)).collect()));
        let mut app = CommentList(
            comments,
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut screen = cpui::Offscreen::new(340., 320., 1.25)?;
        let mut render = |ctx: &mut cpui::Context, app: &mut CommentList, delta| {
            ctx.input.pointer = Some((110., 120.));
            ctx.input.scroll = delta;
            for _ in 0..4 {
                ctx.frame(&mut screen, app);
            }
            app.0.top
        };
        let mut ctx = cpui::Context::new(crate::theme());
        assert_eq!(render(&mut ctx, &mut app, 0.), Some((0, 0.)));
        render(&mut ctx, &mut app, 638.);
        let replies = render(&mut ctx, &mut app, 13.);
        assert!(
            replies.is_some_and(|(row, offset)| row > 1 && offset > 0.),
            "{replies:?}"
        );
        let mut ctx = cpui::Context::new(crate::theme());
        assert_eq!(render(&mut ctx, &mut app, 0.), replies);
        let id = app
            .0
            .active()
            .row_id(replies.map_or(0, |(row, _)| row))
            .ok_or_else(|| anyhow::anyhow!("missing visible reply"))?;
        app.0.open(id, replies.unwrap_or_default());
        assert_eq!(render(&mut ctx, &mut app, 0.), Some((0, 0.)));
        ctx.input.push_shortcut(Shortcut::new('h'));
        assert_eq!(render(&mut ctx, &mut app, 0.), replies);
        assert_eq!(app.0.active().selected_id(), Some(id));
        app.0.back();
        assert_eq!(render(&mut ctx, &mut app, 0.), Some((4, 17.)));
        Ok(())
    }

    #[test]
    fn expanding_a_comment_reveals_replies_like_keyboard_navigation() -> anyhow::Result<()> {
        let client = Arc::new(Client::with_data_dir(None)?);
        for (mouse, lines) in [(false, 9), (true, 9), (false, 18), (true, 18)] {
            let mut first = comment(1, 0);
            first.content.message = "上一条评论".into();
            let mut second = comment(2, 0);
            second.content.message = vec!["一行评论"; lines].join("\n");
            let mut reply = comment(3, 2);
            reply.content.message = "一条回复".into();
            second.replies = Some(vec![reply]);
            second.rcount = 4;
            let mut comments = Comments::default();
            comments
                .roots
                .append(page(3, vec![first, second, comment(4, 0)]));
            let mut app = CommentList(comments, client.clone(), Covers::new()?);
            let mut ctx = cpui::Context::new(crate::theme());
            let scale = 1.75;
            let mut screen = cpui::Offscreen::new(340., 440., scale)?;
            let mut step = |key| -> anyhow::Result<_> {
                if key == 'e' && mouse {
                    crate::tests::click_label(&mut ctx, &mut screen, &mut app, "展开评论")?;
                } else {
                    ctx.input.push_shortcut(Shortcut::new(key));
                }
                for _ in 0..4 {
                    ctx.frame(&mut screen, &mut app);
                }
                if app.0.navigating && lines == 9 {
                    crate::player::assert_sidebar_card_focus(&screen, scale);
                }
                app.0
                    .top
                    .ok_or_else(|| anyhow::anyhow!("missing scroll position"))
            };
            step('i')?;
            let collapsed = step('j')?;
            if mouse {
                step('i')?;
            }
            let expanded = step('e')?;
            assert!(expanded > collapsed);
            if mouse {
                step('i')?;
            }
            step('k')?;
            let navigated = step('j')?;
            assert!(
                expanded.0 == navigated.0 && (expanded.1 - navigated.1).abs() < 2.,
                "{expanded:?} vs {navigated:?}"
            );
            assert_eq!(app.0.roots.selected_id(), Some(2));
        }
        Ok(())
    }

    #[test]
    fn keyboard_focus_keeps_both_edges_when_scrolling_between_comments() -> anyhow::Result<()> {
        let mut first = comment(1, 0);
        first.content.message = "第一条评论".into();
        let mut second = comment(2, 0);
        second.content.message = "带有两条回复的评论".into();
        second.replies = Some(vec![comment(3, 2), comment(4, 2)]);
        let client = Arc::new(Client::with_data_dir(None)?);
        for scale in [1.75, 1., 1.25, 1.5, 2.] {
            let mut comments = Comments::default();
            comments
                .roots
                .append(page(2, vec![first.clone(), second.clone()]));
            let mut app = CommentList(comments, client.clone(), Covers::new()?);
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(340., 250., scale)?;
            ctx.frame(&mut screen, &mut app);
            for (key, id) in [('i', 1), ('j', 2), ('k', 1)] {
                ctx.input.push_shortcut(Shortcut::new(key));
                for _ in 0..3 {
                    ctx.frame(&mut screen, &mut app);
                }
                assert_eq!(app.0.roots.selected_id(), Some(id));
                crate::player::assert_sidebar_card_focus(&screen, scale);
            }
        }
        Ok(())
    }

    #[test]
    fn narrow_card_keeps_preview_images_inside_the_row() -> anyhow::Result<()> {
        let mut root = comment(1, 0);
        root.content.pictures.push(picture(1000, 80));
        let mut child = comment(2, 1);
        child.member.uname = "很长的用户名".repeat(12);
        child.content.pictures = vec![picture(80, 80); 3];
        root.replies = Some(vec![child]);
        let mut app = CardFixture::new(root)?;
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut screen = cpui::Offscreen::new(196., 720., 1.)?;
        for _ in 0..4 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.tiles.len(), 4);
        assert_eq!(app.tiles[0].w, 180.0);
        for (index, rect) in app.tiles.into_iter().enumerate() {
            let left = if index == 0 { 8.0 } else { 18.0 };
            assert!(
                rect.w > 0.0 && rect.x >= left && rect.x + rect.w <= 188.0,
                "{rect:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn discussion_keys_and_editor_follow_the_entered_comment() -> anyhow::Result<()> {
        struct Panel(Comments, Arc<Client>, Covers);
        impl cpui::App for Panel {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(thread) = &mut self.0.thread
                    && thread.page == 0
                {
                    let mut child = comment(11, 10);
                    child.member.uname = "子评论作者".into();
                    let mut leaf = comment(12, 11);
                    leaf.member.uname = "最后一位".into();
                    thread.append(page(2, vec![child, leaf]));
                }
                self.0.ui(ui, &self.1, 7, &mut self.2, None, true);
            }
        }
        let client = Arc::new(Client::with_data_dir(None)?);
        client.set_cookies([("DedeUserID".into(), "42".into())]);
        let mut app = Panel(
            Comments {
                aid: 7,
                account: Some(42),
                ..Comments::default()
            },
            client,
            Covers::new()?,
        );
        let mut root = comment(10, 0);
        root.member.uname = "首评作者".into();
        app.0.roots.append(page(1, vec![root]));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(340., 660., 1.)?;
        let mut draw = |app: &mut Panel, key: Option<char>, placeholder: &str| {
            if let Some(key) = key {
                ctx.input.push_shortcut(Shortcut::new(key));
            }
            ctx.frame(&mut screen, app);
            ctx.frame(&mut screen, app);
            assert!(
                ctx.accessibility()
                    .nodes
                    .iter()
                    .any(|(_, node)| { node.placeholder() == Some(placeholder) }),
                "missing {placeholder}"
            );
        };
        draw(&mut app, None, "发一条友善的评论");
        draw(&mut app, Some('i'), "发一条友善的评论");
        draw(&mut app, Some('l'), "回复 @首评作者");
        assert_eq!(app.0.active().view.parent, 10);
        draw(&mut app, Some('j'), "回复 @首评作者");
        assert_eq!(app.0.active().selected_id(), Some(11));
        draw(&mut app, Some('l'), "回复 @子评论作者");
        draw(&mut app, Some('j'), "回复 @子评论作者");
        draw(&mut app, Some('l'), "回复 @最后一位");
        assert_eq!(
            app.0.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 12
            })
        );
        assert!(app.0.active().visible().is_empty());
        draw(&mut app, Some('h'), "回复 @子评论作者");
        draw(&mut app, Some('b'), "回复 @首评作者");
        draw(&mut app, Some('b'), "发一条友善的评论");
        assert_eq!(app.0.active().selected_id(), Some(10));
        Ok(())
    }

    #[test]
    fn posted_reply_is_visible_before_later_pages_and_only_counted_once() {
        let mut comments = Comments::default();
        let mut root = comment(10, 0);
        root.replies = Some(vec![comment(11, 10)]);
        comments.roots.append(page(1, vec![root]));
        comments.open(10, (0, 0.));
        comments.active_mut().append(page(3, vec![comment(11, 10)]));
        comments.open(11, (1, 0.));
        let reply = comment(14, 11);
        assert!(!comments.apply_posted_reply(11, Some(reply.clone())));
        assert!(comments.active().rows().eq([10, 11, 14]));
        assert_eq!(comments.active().page, 1);
        assert!(comments.active().more);
        comments
            .active_mut()
            .append(page(4, vec![comment(12, 10), comment(13, 12), reply]));
        assert_eq!(comments.active().visible(), &[14]);
        assert!(!comments.active().more);
        assert_eq!(comments.comment(11).map(|c| c.rcount), Some(1));
        comments.back();
        comments.back();
        assert_eq!(comments.comment(10).map(|c| c.rcount), Some(4));
        assert_eq!(comments.comment(11).map(|c| c.rcount), Some(1));
    }

    #[test]
    fn first_reply_refreshes_the_last_page_without_losing_the_discussion() {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 1.));
        comments.active_mut().append(page(2, vec![comment(11, 10)]));
        comments.active_mut().append(page(2, vec![comment(12, 10)]));
        comments.open(12, (1, 8.));
        comments.active_mut().view.draft = "第一条回复".into();
        assert!(comments.apply_posted_reply(12, None));
        let feed = comments.active_mut();
        assert_eq!(feed.page, 1);
        assert_eq!(feed.total, 3);
        assert!(feed.view.draft.is_empty());
        feed.append(page(3, vec![comment(12, 10), comment(13, 12)]));
        assert!(feed.rows().eq([10, 12, 13]));
        assert_eq!(feed.page, 2);
        assert!(!feed.more);
        comments.back();
        assert_eq!(comments.active().visible(), &[11, 12]);
        assert_eq!(comments.active().selected_id(), Some(12));
        assert_eq!(comments.restore, Some((1, 8.)));
    }

    #[test]
    fn draft_enter_submits_but_shift_enter_edits() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Fixture(Comments, usize);
        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if self.0.draft_editor(ui).1 {
                    self.1 += 1;
                }
            }
        }
        let mut app = Fixture::default();
        app.0.focus_composer();
        app.0.roots.view.draft = "评论".into();
        let mut ctx = cpui::Context::new(cpui::Theme::dark());
        let mut screen = cpui::Offscreen::new(240., 160., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        ctx.input.shift = true;
        ctx.input.push_key(Key::Enter);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.1, 0);
        assert!(app.0.roots.view.draft.contains('\n'));
        let before = app.0.roots.view.draft.clone();
        ctx.input.shift = false;
        ctx.input.push_key(Key::Enter);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.1, 1);
        assert_eq!(app.0.roots.view.draft, before);
        Ok(())
    }

    #[test]
    fn preview_pinch_keeps_the_pointer_anchor_then_allows_dragging() -> anyhow::Result<()> {
        struct Preview(PictureView, Picture);
        impl cpui::App for Preview {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.show(ui, &self.1, (160., 120.));
            }
        }
        let bitmap = Bitmap::from_rgba(320, 240, vec![255; 320 * 240 * 4])
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        let mut app = Preview(PictureView::default(), Picture::new(bitmap));
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(160., 120., 1.25)?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((50., 70.));
        ctx.input.pinch = Some(cpui::Pinch {
            center: (50., 70.),
            factor: 2.,
        });
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pan, (30., -10.));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((110., 50.));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pan, (80., -30.));
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        assert!(app.0.drag.is_none());
        (ctx.input.scroll_x, ctx.input.scroll) = (18., -24.);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pan, (62., -6.));
        assert_eq!(app.0.zoom, Some(1.));
        ctx.input.scroll = 500.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pan, (62., -60.));
        ctx.input.pointer = None;
        ctx.input.scroll = -30.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pan, (62., -60.));
        Ok(())
    }

    struct PictureDialog(Comments, Covers, Option<Event>);

    impl cpui::App for PictureDialog {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if self.0.viewer.is_some() && !self.0.preview_open(ui) {
                ui.open_dialog(("comment-picture", self.0.aid));
            }
            if let Some(event) = self.0.preview(ui, &mut self.1) {
                self.2 = Some(event);
            }
        }
    }

    #[test]
    fn picture_dialog_fits_the_original_across_window_sizes_and_display_scales()
    -> anyhow::Result<()> {
        let mut app = PictureDialog(Comments::default(), Covers::new()?, None);
        let mut root = comment(1, 0);
        let metadata = picture(320, 180);
        let src = picture_source(&metadata).ok_or_else(|| anyhow::anyhow!("invalid source"))?;
        root.content.pictures.push(metadata);
        app.0.roots.append(page(1, vec![root]));
        app.0.show_picture(1, 0);
        let theme = cpui::Theme {
            motion: 0.,
            ..crate::theme()
        };
        let mut ctx = cpui::Context::new(theme);
        for ((w, h), (width, height), dpi) in [
            ((1600, 900), (1280., 880.), 1.),
            ((1600, 900), (720., 440.), 1.75),
            ((900, 1600), (1120., 800.), 1.25),
            ((160, 90), (960., 640.), 1.),
        ] {
            let bitmap = Bitmap::from_rgba(w, h, vec![255; (w * h * 4) as usize])
                .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
            app.1.seed_picture(&src, bitmap);
            let mut screen = cpui::Offscreen::new(width, height, dpi)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let shot = screen.snapshot();
            let row = shot.height as usize / 2 * shot.width as usize;
            let white = |pixel: &&u32| **pixel & 0xffffff == 0xffffff;
            let drawn_width = shot.pixels[row..row + shot.width as usize]
                .iter()
                .filter(white)
                .count();
            let drawn_height = shot
                .pixels
                .iter()
                .skip(shot.width as usize / 2)
                .step_by(shot.width as usize)
                .filter(white)
                .count();
            let inset = 2. * (PREVIEW_MARGIN + PREVIEW_PADDING);
            let expected = fit_picture(
                (w, h),
                (
                    width - inset,
                    height - inset - PREVIEW_GAP - theme.control_height,
                ),
            );
            assert!(
                (drawn_width as f32 - expected.0 * dpi).abs() <= 2.,
                "{w}x{h} {dpi}× width {drawn_width}"
            );
            assert!(
                (drawn_height as f32 - expected.1 * dpi).abs() <= 2.,
                "{w}x{h} {dpi}× height {drawn_height}"
            );
        }
        Ok(())
    }

    #[test]
    fn picture_dialog_routes_wheel_and_group_keys_without_scrolling_the_list() -> anyhow::Result<()>
    {
        struct Gallery {
            comments: Comments,
            covers: Covers,
            opening: bool,
            top: (usize, f32),
        }
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let list = ui.list(80).row_height(60).fill().show(|ui, i| {
                    ui.text(format_args!("第 {i} 行"));
                });
                self.top = ui.top_row(&list);
                if std::mem::take(&mut self.opening) {
                    ui.open_dialog(("comment-picture", self.comments.aid));
                }
                self.comments.preview(ui, &mut self.covers);
            }
        }
        let mut comments = Comments::default();
        let image = picture(512, 512);
        let src = picture_source(&image).ok_or_else(|| anyhow::anyhow!("invalid source"))?;
        let mut first = comment(10, 0);
        first.content.pictures = vec![image.clone(), image.clone()];
        let mut last = comment(20, 0);
        last.content.pictures.push(image);
        comments.roots.append(page(2, vec![first, last]));
        let bitmap = Bitmap::from_rgba(512, 512, vec![255; 512 * 512 * 4])
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        let mut covers = Covers::new()?;
        covers.seed_picture(&src, bitmap);
        comments.show_picture(10, 0);
        let mut app = Gallery {
            comments,
            covers,
            opening: true,
            top: (0, 0.),
        };
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        let bounds = |label: &str| {
            nodes
                .iter()
                .find(|(_, n)| n.label() == Some(label))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing {label}"))
        };
        let close = bounds("关闭图片预览")?;
        let image = bounds("评论图片预览")?;
        assert!(!nodes.iter().any(|(_, n)| n.value() == Some("评论 1 / 2")));
        assert_eq!(
            nodes
                .iter()
                .filter(|(_, n)| n.role() == cpui::accesskit::Role::Button)
                .count(),
            1
        );
        assert!(
            close.x1 >= image.x1 && close.y1 <= image.y0,
            "{close:?} {image:?}"
        );
        assert!(image.height() >= 300. && image.y1 < 440., "{image:?}");
        for (key, index) in [('l', 1), ('h', 0)] {
            ctx.input.push_shortcut(Shortcut::new(key));
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.comments.viewer.as_ref().map(|v| v.index), Some(index));
        }
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((360., 170.));
        ctx.input.command = true;
        ctx.input.scroll = -160.;
        ctx.frame(&mut screen, &mut app);
        let viewer = app
            .comments
            .viewer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing preview"))?;
        let zoom = viewer.view.zoom;
        assert!(zoom.is_some());
        let before = viewer.view.pan.1;
        ctx.input.command = false;
        ctx.input.scroll = 12.;
        ctx.frame(&mut screen, &mut app);
        let viewer = app
            .comments
            .viewer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("lost preview"))?;
        assert_eq!(viewer.view.zoom, zoom);
        assert!((viewer.view.pan.1 - (before - 12.)).abs() < 0.01);
        assert_eq!(app.top, (0, 0.));
        ctx.input.push_shortcut(Shortcut::new('j'));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.comments.roots.view.selected, Some(1));
        assert!(
            app.comments
                .viewer
                .as_ref()
                .is_some_and(|v| v.id == 20 && v.index == 0 && v.view.zoom.is_none())
        );
        ctx.input.push_shortcut(Shortcut::new('k'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.comments.viewer.as_ref().map(|v| v.id), Some(10));
        ctx.input.push_shortcut(Shortcut::new(Key::Escape));
        ctx.frame(&mut screen, &mut app);
        assert!(app.comments.viewer.is_some());
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.comments.viewer.is_none());
        app.comments.show_picture(10, 0);
        app.opening = true;
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "关闭图片预览")?;
        assert!(app.comments.viewer.is_none());
        app.comments.show_picture(10, 0);
        app.opening = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((4., 4.));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        assert!(app.comments.viewer.is_none());
        Ok(())
    }

    #[test]
    fn preview_fits_narrow_windows_and_limits_manual_zoom() {
        let fit = fit_scale((512, 256), (128.0, 180.0));
        let mut view = PictureView::default();
        assert_eq!(view.scale(fit), 0.25);
        view.zoom_by(fit, 0.01);
        assert_eq!(view.scale(fit), PictureView::MIN);
        view.zoom_by(fit, 100.0);
        assert_eq!(view.scale(fit), PictureView::MAX);
        let tiny = fit_scale((512, 256), (16.0, 80.0));
        assert_eq!(PictureView::default().scale(tiny), 1.0 / 32.0);
    }

    #[test]
    fn preview_drag_clamps_each_axis_and_zoom_preserves_center() {
        let mut view = PictureView::default();
        view.zoom_by(0.5, 2.0);
        view.drag_to((10.0, 20.0));
        assert_eq!(view.pan, (0.0, 0.0));
        view.drag_to((-90.0, 60.0));
        assert!(view.clamp_pan((256.0, 100.0), (128.0, 120.0)));
        assert_eq!(view.pan, (-64.0, 0.0));
        view.zoom_by(0.5, 2.0);
        assert_eq!(view.pan, (-128.0, 0.0));
        assert!(view.drag.is_none());
        assert!(!view.clamp_pan((512.0, 200.0), (512.0, 240.0)));
        assert_eq!(view.pan, (0.0, 0.0));
    }

    #[test]
    fn picture_scaling_preserves_ratio_and_bounds_extreme_metadata() {
        let mut p = picture(1000, 4000);
        assert_eq!(
            picture_source(&p).as_deref(),
            Some("https://i0.hdslb.com/bfs/new_dyn/example.jpg")
        );
        assert_eq!(fit_picture((120, 480), (88.0, 76.0)), (19.0, 76.0));
        assert_eq!(fit_picture((480, 120), (88.0, 76.0)), (88.0, 22.0));
        p.img_src = "a".repeat(2049);
        assert!(picture_source(&p).is_none());
    }

    #[test]
    fn only_intersecting_thumbnails_are_requested_once_and_the_queue_is_bounded() {
        let p = picture(512, 512);
        let view = Rect::new(0.0, 10.0, 360.0, 200.0);
        let above = Rect::new(8.0, 0.0, 88.0, 10.0);
        let below = Rect::new(8.0, 210.0, 88.0, 76.0);
        let partial = Rect::new(8.0, 209.0, 88.0, 76.0);
        assert!(visible_pictures(vec![(above, &p), (below, &p)], view).is_empty());
        let mut other = p.clone();
        other.img_src = "https://i0.hdslb.com/bfs/new_dyn/example.jpg@128w.webp".into();
        let duplicates = visible_pictures(vec![(partial, &p), (view, &other)], view);
        assert_eq!(duplicates, ["https://i0.hdslb.com/bfs/new_dyn/example.jpg"]);
        let pictures: Vec<_> = (0..=THUMB_LIMIT)
            .map(|i| CommentPicture {
                img_src: format!("bfs/new_dyn/{i}.png"),
                ..Default::default()
            })
            .collect();
        let tiles = pictures.iter().map(|p| (view, p)).collect();
        assert_eq!(visible_pictures(tiles, view).len(), THUMB_LIMIT);
    }

    #[test]
    fn copying_the_original_survives_switching_and_closing_the_preview() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let mut comments = Comments::fixture(&mut covers)?;
        let second = CommentPicture {
            img_src: "https://example.invalid/second.png".into(),
            ..Default::default()
        };
        let bitmap = Bitmap::from_rgba(2, 1, vec![0, 0, 255, 255, 32, 64, 128, 128])
            .ok_or_else(|| anyhow::anyhow!("invalid fixture"))?;
        covers.seed_picture(&second.img_src, bitmap.clone());
        let root = comments
            .roots
            .items
            .get_mut(&1)
            .ok_or_else(|| anyhow::anyhow!("missing comment"))?;
        root.content.pictures.push(second);
        comments.show_picture(1, 1);
        let mut app = PictureDialog(comments, covers, None);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::command('c'));
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new('h'));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.viewer.as_ref().map(|v| v.index), Some(0));
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.0.viewer.is_none());
        let Some(Event::CopyPicture {
            bitmap: copied,
            gif: None,
        }) = app.2
        else {
            anyhow::bail!("missing static picture")
        };
        assert_eq!(copied.rgba(), bitmap.rgba());
        Ok(())
    }

    #[test]
    fn picture_shortcut_requires_a_selected_picture_and_navigation() {
        let mut comments = Comments::default();
        let mut pictured = comment(2, 0);
        pictured.content.pictures.push(picture(640, 320));
        comments
            .roots
            .append(page(2, vec![comment(1, 0), pictured]));
        comments.navigating = true;
        comments.roots.step(0, 0);
        assert!(comments.shortcut('o', false).is_none());
        comments.roots.step(0, 1);
        assert!(matches!(
            comments.shortcut('o', false),
            Some(Action::Picture(2, 0))
        ));
        comments.navigating = false;
        assert!(comments.shortcut('o', false).is_none());
    }

    #[test]
    fn selection_starts_at_the_viewport_and_skips_the_pagination_row() {
        let mut comments = Comments::default();
        assert_eq!(comments.roots.step(0, 0), None);
        comments.roots.append(page(
            4,
            vec![comment(10, 0), comment(11, 0), comment(12, 0)],
        ));
        assert_eq!(comments.roots.step(1, 0), Some(1));
        assert_eq!(comments.roots.step(0, -1), Some(0));
        assert_eq!(comments.roots.step(0, -1), Some(0));
        assert_eq!(comments.roots.step(0, 3), Some(2));
        comments.navigating = true;
        assert!(matches!(comments.shortcut('j', false), Some(Action::More)));
        comments.roots.append(page(4, vec![comment(13, 0)]));
        assert!(matches!(
            comments.shortcut('j', false),
            Some(Action::Step(1))
        ));
        assert_eq!(comments.roots.step(0, 1), Some(3));
        assert_eq!(comments.roots.step(0, 1), Some(3));
        assert_eq!(comments.roots.selected_id(), Some(13));
    }

    #[test]
    fn shortcuts_follow_focus_and_return_to_the_selected_parent() {
        let mut comments = Comments::default();
        comments
            .roots
            .append(page(2, vec![comment(10, 0), comment(20, 0)]));
        comments.roots.step(1, 0);
        for key in ['h', 'j', 'k', 'l', 'e', 'u', 'b'] {
            assert!(comments.shortcut(key, true).is_none());
        }
        assert!(matches!(
            comments.shortcut('i', true),
            Some(Action::Navigate)
        ));
        comments.navigating = true;
        assert!(matches!(
            comments.shortcut('l', false),
            Some(Action::Open(20))
        ));
        comments.open(20, (1, 3.0));
        comments.active_mut().append(page(
            3,
            vec![comment(21, 20), comment(22, 20), comment(23, 22)],
        ));
        assert_eq!(comments.active().selected_id(), Some(20));
        assert!(comments.shortcut('l', false).is_none());
        comments.active_mut().step(0, 2);
        comments.open(22, (2, 4.0));
        assert_eq!(comments.active().selected_id(), Some(22));
        comments.active_mut().step(0, -1);
        assert_eq!(comments.active().selected_id(), Some(20));
        assert!(comments.shortcut('l', true).is_none());
        comments.active_mut().step(0, 1);
        assert_eq!(comments.active().selected_id(), Some(22));
        comments.active_mut().step(0, 1);
        assert!(matches!(
            comments.shortcut('l', true),
            Some(Action::Open(23))
        ));
        assert!(comments.shortcut('u', false).is_none());
        assert!(matches!(
            comments.shortcut('u', true),
            Some(Action::Like(23, true))
        ));
        assert!(matches!(comments.shortcut('h', true), Some(Action::Back)));
        comments.back();
        assert_eq!(comments.active().selected_id(), Some(22));
        comments.navigating = false;
        assert!(matches!(comments.shortcut('b', true), Some(Action::Back)));
        comments.back();
        assert_eq!(comments.active().selected_id(), Some(20));
        assert!(matches!(
            comments.shortcut('b', true),
            Some(Action::Navigate)
        ));
        assert!(matches!(
            comments.shortcut('h', true),
            Some(Action::Navigate)
        ));
        comments.focus_composer();
        assert!(!comments.navigating());
        assert!(comments.shortcut('i', true).is_none());
    }

    #[test]
    fn root_comment_count_includes_replies_but_paging_does_not() {
        let mut roots = Feed::default();
        let mut first = page(1, vec![comment(10, 0)]);
        first.page.acount = 500;
        roots.append(first);
        assert_eq!(roots.total, 500);
        assert_eq!(roots.next_page(), None);
    }

    #[test]
    fn reply_batches_count_direct_children_and_keep_whole_pages() {
        let mut thread = Feed::thread(&comment(10, 0), 10);
        assert_eq!(thread.take_request(false), Some(PageRequest::Number(1)));
        let replies = (11..=30)
            .map(|id| comment(id, if id <= 12 { 10 } else { 11 }))
            .collect();
        thread.append(page(100, replies));
        assert_eq!(thread.visible(), &[11, 12]);
        assert_eq!(thread.take_request(false), Some(PageRequest::Number(2)));
        thread.append(page(100, (31..=50).map(|id| comment(id, 10)).collect()));
        assert_eq!(thread.visible().len(), 22);
        assert_eq!(thread.take_request(false), None);
        assert!(thread.can_prefetch());
        thread.switch(Discussion::new(10, 11));
        assert_eq!(thread.visible().len(), 18);
        assert_eq!(thread.take_request(false), None);
    }

    #[test]
    fn sparse_branches_stop_at_the_budget_duplicates_or_errors_and_allow_retry() {
        let mut thread = Feed::thread(&comment(10, 0), 11);
        for number in 1..=REPLY_PAGE_BUDGET {
            assert_eq!(
                thread.take_request(false),
                Some(PageRequest::Number(number.into()))
            );
            thread.append(page(500, vec![comment(20 + u64::from(number), 10)]));
        }
        assert!(thread.visible().is_empty());
        assert_eq!(thread.take_request(false), None);
        assert!(!thread.can_prefetch());
        assert_eq!(thread.take_request(true), Some(PageRequest::Number(4)));
        thread.append(page(500, vec![comment(21, 10)]));
        assert_eq!(thread.take_request(false), None);
        assert_eq!(thread.take_request(true), Some(PageRequest::Number(5)));
        let (tx, pending) = ApiAction::controlled();
        thread.load = pending;
        assert_eq!(thread.take_request(true), None);
        assert!(
            tx.send(Err(ApiError::InvalidResponse("fixture".into())))
                .is_ok()
        );
        assert!(!thread.poll());
        assert_eq!(thread.take_request(false), None);
        assert_eq!(thread.take_request(true), Some(PageRequest::Number(5)));
        thread.append(page(0, Vec::new()));
        assert_eq!(thread.take_request(true), None);
    }

    #[test]
    fn a_dialog_shares_replies_but_keeps_its_own_cursor_across_branches() {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 0.));
        let mut child = comment(11, 10);
        child.dialog = 11;
        comments
            .active_mut()
            .append(page(200, vec![child.clone(), comment(12, 11)]));
        comments.open(11, (1, 9.));
        comments.set_liked(12, true);
        let thread = comments.active_mut();
        let dialog = |min_floor| Some(PageRequest::Dialog { id: 11, min_floor });
        assert_eq!(thread.take_request(false), dialog(0));
        thread.append_dialog(
            11,
            0,
            Some(CommentDialogPage {
                replies: vec![child, comment(12, 11), comment(13, 11), comment(14, 13)],
                next_floor: Some(121),
            }),
        );
        assert_eq!(thread.visible(), &[12, 13]);
        assert!(thread.items[&12].liked());
        assert_eq!(thread.items[&12].dialog, 11);
        assert_eq!((thread.page, thread.total), (1, 200));
        comments.open(13, (1, 7.));
        let thread = comments.active_mut();
        assert_eq!(thread.visible(), &[14]);
        assert_eq!(thread.take_request(false), dialog(121));
        thread.append_dialog(
            11,
            121,
            Some(CommentDialogPage {
                replies: vec![comment(15, 13), comment(16, 11)],
                next_floor: None,
            }),
        );
        assert_eq!(thread.visible(), &[14, 15]);
        assert_eq!(thread.next_page(), None);
        comments.back();
        assert_eq!(comments.active().visible(), &[12, 13, 16]);
        assert_eq!(comments.active().next_page(), None);
        assert!(comments.apply_posted_reply(11, None));
        assert_eq!(comments.active_mut().take_request(true), dialog(121));
        comments.back();
        assert_eq!(comments.active().visible(), &[11]);
        assert_eq!(comments.active().next_page(), Some(PageRequest::Number(2)));
    }

    #[test]
    fn switching_branches_keeps_a_shared_request_and_resumes_an_unfinished_dialog() {
        let mut thread = Feed::thread(&comment(10, 0), 10);
        let mut first = comment(11, 10);
        first.dialog = 11;
        let mut second = comment(12, 10);
        second.dialog = 12;
        thread.append(page(200, vec![first, second]));
        thread.switch(Discussion::new(10, 11));
        thread.append_dialog(
            11,
            0,
            Some(CommentDialogPage {
                replies: vec![comment(13, 11)],
                next_floor: Some(81),
            }),
        );
        let (old, pending) = ApiAction::controlled();
        thread.load = pending;
        thread.switch(Discussion::new(10, 12));
        assert!(
            old.send(Ok(LoadedPage::Dialog {
                id: 11,
                min_floor: 81,
                page: None
            }))
            .is_err()
        );
        thread.append_dialog(12, 0, None);
        assert_eq!(thread.next_page(), Some(PageRequest::Number(2)));
        let (shared, pending) = ApiAction::controlled();
        thread.load = pending;
        thread.switch(Discussion::new(10, 10));
        assert!(
            shared
                .send(Ok(LoadedPage::Numbered(page(0, Vec::new()))))
                .is_ok()
        );
        assert!(thread.poll());
        assert_eq!(thread.next_page(), None);
        thread.switch(Discussion::new(10, 11));
        assert_eq!(
            thread.next_page(),
            Some(PageRequest::Dialog {
                id: 11,
                min_floor: 81
            })
        );
    }

    #[test]
    fn preview_uses_its_dialog_then_falls_back_to_the_first_numbered_page() {
        let mut root = comment(10, 0);
        let mut preview = comment(18, 11);
        preview.dialog = 11;
        root.replies = Some(vec![preview]);
        let mut thread = Feed::thread(&root, 18);
        assert_eq!(
            thread.take_request(false),
            Some(PageRequest::Dialog {
                id: 11,
                min_floor: 0
            })
        );
        thread.append_dialog(11, 0, None);
        assert_eq!(thread.take_request(false), Some(PageRequest::Number(1)));
        thread.append(page(1, vec![comment(19, 18)]));
        assert_eq!(thread.visible(), &[19]);
        assert_eq!(thread.take_request(false), None);
    }

    #[test]
    fn duplicate_pages_advance_and_empty_pages_stop() {
        let mut feed = Feed::default();
        let mut first = page(0, vec![comment(10, 0)]);
        first.page.acount = 4;
        first.page.num = 2;
        feed.append(first);
        assert_eq!(feed.row_id(0), Some(10));
        assert_eq!(feed.row_id(1), None);
        feed.append(page(4, vec![comment(10, 0)]));
        assert_eq!(feed.page, 3);
        assert!(feed.more);
        feed.append(page(4, vec![comment(11, 0)]));
        assert_eq!(feed.visible(), &[10, 11]);
        feed.append(CommentPage::default());
        assert!(!feed.more);
    }

    #[test]
    fn discussions_share_paging_and_restore_each_parent_selection_scroll_and_draft() {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.roots.view.draft = "草稿".into();
        assert_eq!(comments.active().reply_to(), None);
        comments.open(10, (3, 4.0));
        let mut child = comment(11, 0);
        child.replies = Some(vec![comment(13, 0)]);
        comments
            .active_mut()
            .append(page(5, vec![child, comment(12, 10), comment(14, 12)]));
        assert!(comments.active().rows().eq([10, 11, 13, 12, 14]));
        assert_eq!(
            comments.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 10
            })
        );
        comments.active_mut().view.draft = "给首评".into();
        comments.open(11, (1, 8.0));
        assert!(comments.active().rows().eq([10, 11, 13]));
        comments.active_mut().view.draft = "给子评论".into();
        comments.open(13, (2, 5.0));
        assert!(comments.active().rows().eq([10, 13]));
        assert!(matches!(comments.shortcut('j', true), Some(Action::More)));
        comments.active_mut().append(page(5, vec![comment(15, 13)]));
        assert!(comments.active().rows().eq([10, 13, 15]));
        assert!(!comments.active().more);
        comments.open(15, (1, 12.0));
        assert!(comments.active().rows().eq([10, 15]));
        assert_eq!(
            comments.active().reply_to(),
            Some(CommentReply {
                root: 10,
                parent: 15
            })
        );
        assert!(comments.active().view.draft.is_empty());
        assert!(comments.shortcut('l', true).is_none());
        for (parent, selected, position, draft) in [
            (13, 15, (1, 12.0), ""),
            (11, 13, (2, 5.0), "给子评论"),
            (10, 11, (1, 8.0), "给首评"),
            (0, 10, (3, 4.0), "草稿"),
        ] {
            assert!(comments.back_before_previous_video());
            assert_eq!(comments.restore, Some(position));
            assert_eq!(comments.active().view.parent, parent);
            assert_eq!(comments.active().selected_id(), Some(selected));
            assert_eq!(comments.active().view.draft, draft);
        }
        assert!(!comments.back_before_previous_video());
        assert_eq!(comments.active().reply_to(), None);
    }

    #[test]
    fn late_parent_connects_orphans_without_reordering_or_repeating_rows() {
        let mut feed = Feed::thread(&comment(10, 0), 11);
        feed.append(page(
            6,
            vec![comment(11, 10), comment(14, 13), comment(12, 11)],
        ));
        assert_eq!(feed.visible(), &[12]);
        feed.append(page(
            6,
            vec![
                comment(0, 11),
                comment(10, 11),
                comment(16, 16),
                comment(12, 11),
            ],
        ));
        assert!(feed.more);
        feed.append(page(
            6,
            vec![comment(13, 11), comment(15, 10), comment(16, 99)],
        ));
        assert_eq!(feed.visible(), &[12, 13]);
        assert_eq!(feed.children[&13], [14]);
        assert_eq!(feed.children[&10], [11, 15, 16]);
        assert_eq!(feed.order, &[11, 14, 12, 13, 15, 16]);
        assert!(!feed.more);
    }

    #[test]
    fn likes_and_rollback_share_the_same_rows_across_views() {
        let mut comments = Comments::default();
        comments.roots.append(page(1, vec![comment(10, 0)]));
        comments.open(10, (0, 0.0));
        comments
            .active_mut()
            .append(page(2, vec![comment(11, 10), comment(12, 11)]));
        comments.set_liked(10, true);
        comments.set_liked(11, true);
        comments.open(11, (0, 0.0));
        assert_eq!(comments.comment(11).map(|c| c.like), Some(1));
        comments.set_liked(11, false);
        comments.back();
        assert_eq!(comments.comment(11).map(|c| c.like), Some(0));
        comments.back();
        assert!(comments.comment(10).is_some_and(Comment::liked));
    }
}

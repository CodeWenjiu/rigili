use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
use cpui::Bitmap;
use cpui::{ClipboardImage, IconName, Key, Place, Rect, Shortcut, Ui};
use rigili_bilibili::api::comment::{CommentReply, CommentSort};
use rigili_bilibili::{ApiError, Client, Comment, CommentPage, CommentPicture, original_image};
use tokio::sync::Semaphore;

use crate::tooltip::{self, Hint};
use crate::{
    Covers, Target,
    covers::Picture,
    player::{sidebar_card, sidebar_expand},
    request::{Action as RequestAction, ApiAction, Job},
};

const MAX_CHARS: usize = 1000;
const PREVIEWS: usize = 2;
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
static IMAGE_WORKER: Semaphore = Semaphore::const_new(1);

#[derive(Default)]
pub(crate) struct Comments {
    aid: u64,
    account: Option<u64>,
    sort: CommentSort,
    roots: Feed,
    thread: Option<Feed>,
    restore: Option<(usize, f32)>,
    top: Option<(usize, f32)>,
    focus_draft: bool,
    draft_input: Option<cpui::Response>,
    navigating: bool,
    expanded: HashSet<u64>,
    reveal_card: Option<u64>,
    like: Option<Like>,
    post: ApiAction<Option<Comment>>,
    viewer: Option<Viewer>,
}

struct Like {
    id: u64,
    liked: bool,
    job: Job<Result<(), ApiError>>,
}

#[derive(Default)]
struct Feed {
    root: u64,
    items: HashMap<u64, Comment>,
    order: Vec<u64>,
    children: HashMap<u64, Vec<u64>>,
    preview_roots: HashMap<u64, u64>,
    view: Discussion,
    history: Vec<Discussion>,
    page: u32,
    total: u64,
    more: bool,
    failed: bool,
    load: ApiAction<CommentPage>,
}

#[derive(Default)]
struct Discussion {
    parent: u64,
    position: (usize, f32),
    selected: Option<usize>,
    draft: String,
}

impl Discussion {
    fn new(root: u64, parent: u64) -> Self {
        Self {
            parent,
            selected: (root != 0).then_some(usize::from(parent != root)),
            ..Self::default()
        }
    }
}

impl Feed {
    fn thread(root: &Comment, parent: u64) -> Self {
        Self {
            root: root.rpid,
            total: root.rcount,
            view: Discussion::new(root.rpid, parent),
            ..Self::default()
        }
    }

    fn fetch(&mut self, ui: &Ui<'_>, client: &Arc<Client>, aid: u64, sort: CommentSort) {
        if self.load.is_pending() || (self.page != 0 && !self.more) {
            return;
        }
        let root = self.root;
        let page = self.page.saturating_add(1);
        self.failed = false;
        self.load.request(ui, client, |client| async move {
            if root == 0 {
                client.comments(1, &aid.to_string(), page, sort).await
            } else {
                client.comment_replies(aid, root, page).await
            }
        });
    }

    fn poll(&mut self) -> bool {
        let Some(result) = self.load.poll() else {
            return false;
        };
        let Ok(page) = result else {
            self.failed = true;
            return false;
        };
        self.append(page);
        true
    }

    fn append(&mut self, page: CommentPage) {
        let replies = page.replies.unwrap_or_default();
        let count = replies.len();
        for comment in replies {
            self.insert(comment, self.root);
        }
        self.page = self.page.saturating_add(1).max(page.page.num);
        let loaded = self.order.len() as u64;
        let reported = page.page.count.max(page.page.acount);
        if reported > 0 {
            self.total = reported;
        }
        let page_size = match page.page.size {
            0 => 20,
            size => size as usize,
        };
        self.more = count > 0
            && self.page < u32::MAX
            && (loaded < self.total || (reported == 0 && count >= page_size));
        self.total = if count == 0 {
            loaded
        } else {
            self.total.max(loaded)
        };
        if self.root != 0 && !self.more {
            let top = self.children.entry(self.root).or_default();
            top.retain(|id| self.items[id].parent == self.root);
            top.extend(self.order.iter().copied().filter(|id| {
                let parent = self.items[id].parent;
                parent != self.root && !self.items.contains_key(&parent)
            }));
        }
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
        if let Entry::Vacant(slot) = self.items.entry(id) {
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

    fn reply_count(&self, c: &Comment) -> u64 {
        let loaded = self.children.get(&c.rpid).map_or(0, Vec::len);
        c.rcount.max(loaded.max(c.replies().len()) as u64)
    }

    fn reply_to(&self) -> Option<CommentReply> {
        (self.root != 0).then_some(CommentReply {
            root: self.root,
            parent: self.view.parent,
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

    fn rows(&self) -> impl Iterator<Item = u64> + '_ {
        (self.root != 0)
            .then_some(self.root)
            .into_iter()
            .chain((self.view.parent != self.root).then_some(self.view.parent))
            .chain(self.visible().iter().copied())
    }

    fn row_count(&self) -> usize {
        self.rows().count()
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
        self.rows().nth(index)
    }

    fn tail(&self, ui: &mut Ui<'_>) -> bool {
        let mut fetch = false;
        ui.row()
            .w_fill()
            .justify_center()
            .py(12)
            .gap(6)
            .children(|ui| {
                if self.load.is_pending() || (self.page == 0 && !self.failed) {
                    ui.text("加载中…").text_sm().muted();
                } else if self.failed {
                    ui.text("加载失败").text_sm().muted();
                    fetch = ui.button("重试").small().outline().clicked();
                } else if self.more {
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
    copy: RequestAction<Option<ClipboardImage>>,
}

// CPUI's dialog has a fixed width. Keep its input handling and size the visible panel independently.
fn picture_dialog<'a>(ui: &mut Ui<'a>, key: impl std::hash::Hash, show: impl FnOnce(&mut Ui<'a>)) {
    let theme = ui.theme();
    let transparent = theme.surface.alpha(0.);
    let shell = cpui::Theme {
        spacing: 0.,
        surface: transparent,
        border: transparent,
        shadow: transparent,
        ..theme
    };
    ui.with_theme(shell, |ui| {
        ui.dialog(&key).children(|ui| {
            if ui.is_dialog_open(&key) {
                ui.with_theme(theme, show);
            }
        });
    });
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

fn clipboard_available(ui: &mut Ui<'_>) -> bool {
    if cfg!(target_os = "linux")
        && std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty())
    {
        ui.toast("复制需要 X11 或 XWayland 剪贴板").danger();
        return false;
    }
    true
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

async fn image_work<T: Send + 'static>(
    f: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let permit = IMAGE_WORKER.acquire().await.ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .ok()?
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

fn message_line(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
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
            ui.text(text).selectable();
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
                    ui.text(message)
                        .w_fill()
                        .selectable()
                        .when(preview, |t| t.line_clamp(COLLAPSED_LINES as u32));
                    return None;
                }
                first = shown - 1;
                let prefix = &message[..lines.starts[first]];
                ui.text(prefix.strip_suffix('\n').unwrap_or(prefix))
                    .w_fill()
                    .selectable();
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
                        message_line(ui, covers, &parts, start..end);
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

fn inline_author_like(ui: &mut Ui<'_>) -> bool {
    ui.column().w_fill().min_w(0).items_start().children(|ui| {
        let font = cpui::Font::ui(ui.theme().text_size(12));
        let label = ui.font_system().measure(font, AUTHOR_LIKE).ceil();
        if ui.available_width() < label + 2. * BADGE_PADDING {
            return false;
        }
        author_like_badge(ui);
        true
    })
}

fn discussion_button(ui: &mut Ui<'_>, count: u64, sending: bool) -> bool {
    let style = cpui::Theme {
        control_height_sm: 20.,
        foreground: ui.theme().muted_foreground,
        ..ui.theme()
    };
    ui.with_theme(style, |ui| {
        if count == 0 {
            tooltip::small_button(ui, "进入讨论", IconName::ChevronRight, |b| {
                b.disabled(sending).response()
            })
            .clicked()
        } else {
            ui.button(format_args!("{} 条回复", compact_count(count)))
                .icon_end(IconName::ChevronRight)
                .small()
                .ghost()
                .disabled(sending)
                .clicked()
        }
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
        self.navigating = false;
        self.focus_draft = true;
    }

    pub(crate) fn navigating(&self) -> bool {
        self.navigating || self.viewer.is_some()
    }

    pub(crate) fn handles_back(&self) -> bool {
        self.navigating() || self.thread.is_some()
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
    ) -> Option<Target> {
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
        self.poll(ui, client);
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
                let feed = self.active_mut();
                if feed.page == 0 && !feed.failed {
                    feed.fetch(ui, client, aid, sort);
                }
                self.list(
                    ui,
                    client,
                    &mut CardContext {
                        interactive,
                        covers,
                        author,
                        signed_in,
                    },
                )
            });
            self.preview(ui, covers);
            target
        })
    }

    fn active(&self) -> &Feed {
        self.thread.as_ref().unwrap_or(&self.roots)
    }

    fn active_mut(&mut self) -> &mut Feed {
        self.thread.as_mut().unwrap_or(&mut self.roots)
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
        self.roots.poll();
        if let Some(thread) = &mut self.thread
            && thread.poll()
            && let Some(root) = self.roots.items.get_mut(&thread.root)
        {
            root.rcount = thread.total;
            for preview in root.replies.iter_mut().flatten().take(PREVIEWS) {
                if let Some(reply) = thread.items.get(&preview.rpid) {
                    preview.rcount = thread.reply_count(reply);
                }
            }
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
        let Ok(reply) = result else {
            ui.toast("发布失败，请检查登录状态后重试").danger();
            return;
        };
        if self.thread.is_some() {
            if self.apply_posted_reply(reply) {
                let (aid, sort) = (self.aid, self.sort);
                self.active_mut().fetch(ui, client, aid, sort);
            }
            ui.toast("回复已发布").success();
        } else {
            self.roots.view.draft.clear();
            self.reload();
            ui.toast("评论已发布").success();
        }
    }

    fn apply_posted_reply(&mut self, reply: Option<Comment>) -> bool {
        let Some(thread) = &mut self.thread else {
            return false;
        };
        thread.view.draft.clear();
        if reply
            .as_ref()
            .is_some_and(|c| thread.items.contains_key(&c.rpid))
        {
            return false;
        }
        let parent = thread.view.parent;
        let loaded = thread.visible().len() as u64;
        thread.total = thread.total.saturating_add(1);
        if let Some(comment) = self.roots.items.get_mut(&thread.root) {
            comment.rcount = thread.total;
        }
        let refresh = reply.is_none() && !thread.more;
        if let Some(reply) = reply {
            thread.insert(reply, parent);
        } else if refresh {
            thread.load.cancel();
            thread.page = thread.page.saturating_sub(1);
            thread.more = true;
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
        } else if let Some(comment) = self.thread.as_mut().and_then(|t| t.items.get_mut(&id)) {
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
        let feed = self.active_mut();
        *feed = Feed {
            root: feed.root,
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
                if self.thread.is_some() {
                    let back = ui
                        .button("返回")
                        .small()
                        .ghost()
                        .disabled(sending)
                        .clicked();
                    ui.text("讨论").font_semibold();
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
            thread
                .history
                .push(std::mem::replace(&mut thread.view, next));
        } else {
            let root_id = self.roots.preview_roots.get(&id).copied().unwrap_or(id);
            let Some(root) = self.roots.items.get(&root_id) else {
                return;
            };
            self.roots.view.position = position;
            self.roots.view.selected = self.roots.order.iter().position(|&row| row == root_id);
            self.thread = Some(Feed::thread(root, id));
        }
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
            thread.view = previous;
        } else {
            self.thread = None;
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
            'j' if (feed.more || feed.failed)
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
                            ui.column().w_fill().px(16).pt(8).gap(8).children(|ui| {
                                self.card(ui, comment, context, &mut action, &mut tiles);
                                ui.separator();
                            });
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
        let selected = feed.view.selected;
        self.reveal_card = None;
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
        let sort = self.sort;
        let mut step = None;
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
            Some(Action::More) => self.active_mut().fetch(ui, client, aid, sort),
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
            crate::back::context_menu(ui, &body, |ui| {
                if ui.menu_item("复制评论").clicked() && clipboard_available(ui) {
                    ui.copy_text(&c.content.message);
                }
            });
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
        context: &mut CardContext<'_>,
        action: &mut Option<Action>,
        tiles: &mut Vec<(Rect, &'a CommentPicture)>,
    ) {
        let id = c.rpid;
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
        let (_, response) = card.children_with_response(|ui| {
            let narrow = ui.available_width() < 240.0 * theme.text_scale;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let mut render = |ui: &mut Ui<'_>, c: &'a Comment, preview: bool| {
                let id = c.rpid;
                let nested = preview || (feed.root != 0 && id != feed.root);
                let can_open = feed.can_open(id);
                let replies = feed.reply_count(c);
                ui.row().w_fill().items_start().gap(8).children(|ui| {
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
                            if c.up_action.like {
                                like_in_header = inline_author_like(ui);
                            }
                            if can_open && replies == 0 {
                                if !c.up_action.like {
                                    ui.spacer();
                                }
                                if discussion_button(ui, replies, sending) {
                                    *action = Some(Action::Open(id));
                                }
                            }
                        });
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
                                if can_open
                                    && replies > 0
                                    && (preview || previews.is_empty())
                                    && discussion_button(ui, replies, sending)
                                {
                                    *action = Some(Action::Open(id));
                                }
                                if c.up_action.like && !like_in_header {
                                    author_like_badge(ui);
                                }
                            });
                    });
                });
            };
            render(ui, c, false);
            if !previews.is_empty() {
                let open = ui
                    .column()
                    .w_fill()
                    .pl(if narrow { 10 } else { 36 })
                    .gap(8)
                    .children(|ui| {
                        for (index, reply) in previews.iter().enumerate() {
                            ui.key(("preview", index, reply.rpid), |ui| render(ui, reply, true));
                        }
                        discussion_button(ui, feed.reply_count(c), sending)
                    });
                if open {
                    *action = Some(Action::Open(id));
                }
            }
        });
        if self.reveal_card == Some(id) {
            ui.scroll_into_view(&response);
        }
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
            copy: RequestAction::default(),
        });
    }

    fn preview(&mut self, ui: &mut Ui<'_>, covers: &mut Covers) {
        let Some(mut viewer) = self.viewer.take() else {
            return;
        };
        let key = ("comment-picture", self.aid);
        if crate::back::dialog(ui, key) {
            return;
        }
        let pictures = self
            .comment(viewer.id)
            .map_or(&[][..], |c| c.content.pictures.as_slice());
        let pictures = &pictures[..pictures.len().min(PICTURE_LIMIT)];
        let count = pictures.len();
        let Some(metadata) = pictures.get(viewer.index) else {
            ui.close_dialog(key);
            return;
        };
        let mut next = None;
        let mut group = None;
        picture_dialog(ui, key, |ui| {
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
            let closed = ui
                .overlay(Place::Center)
                .w(bounds.0 + 2. * PREVIEW_PADDING)
                .p(PREVIEW_PADDING)
                .gap(PREVIEW_GAP)
                .bg_surface()
                .bordered()
                .rounded_lg()
                .shadow_md()
                .children(|ui| {
                    let close = ui.row().w_fill().h(header).items_center().children(|ui| {
                        ui.text(format_args!("评论图片  {} / {count}", viewer.index + 1))
                            .font_semibold();
                        ui.spacer();
                        tooltip::button(ui, "关闭图片预览", IconName::Close, |b| b.response())
                            .clicked()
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
                    close
                });
            if closed {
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
            if !viewer.copy.is_pending()
                && ui.shortcut_pressed(Shortcut::command('c'))
                && let Some(Ok(picture)) = &image
            {
                let bitmap = picture.original.clone();
                viewer
                    .copy
                    .start(ui, image_work(move || ClipboardImage::from_bitmap(&bitmap)));
                ui.request_repaint();
            }
        });
        if !ui.is_dialog_open(key) {
            ui.request_repaint();
            return;
        }
        if let Some((row, id)) = group {
            self.active_mut().view.selected = Some(row);
            self.restore = Some((row, 0.0));
            self.show_picture(id, 0);
            ui.request_repaint();
            return;
        }
        if let Some(index) = next {
            self.show_picture(viewer.id, index);
            ui.request_repaint();
            return;
        }
        if let Some(result) = viewer.copy.poll() {
            if let Some(image) = result {
                if clipboard_available(ui) {
                    ui.copy_image(image);
                    ui.toast("已请求复制预览图");
                }
            } else {
                ui.toast("图片复制失败").danger();
            }
        }
        self.viewer = Some(viewer);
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
        ui.key(("composer", self.active().view.parent), |ui| {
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
                        ui.spacer();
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
                        client.add_comment(aid, &message, reply).await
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
        assert!(first.send(Ok(page(2, vec![comment(1, 0)]))).is_ok());
        assert!(comments.roots.poll());
        assert!(!comments.roots.poll());
        assert_eq!(comments.roots.page, 1);
        assert_eq!(comments.roots.order, [1]);
        assert!(!comments.refreshing());

        let (next, pending) = ApiAction::controlled();
        comments.roots.load = pending;
        comments.reload();
        assert!(next.send(Ok(page(2, vec![comment(2, 0)]))).is_err());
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
        assert_eq!(comments.picture_groups(12).next, Some((2, 13)));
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
                assert!(bounds("1 条回复")?.y0 >= body.y1);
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
            assert_eq!(count("进入讨论"), 2);
            assert_eq!(count("0 条回复"), 0);
            assert_eq!(count(&format!("{total} 条回复")), 1);
        }
        Ok(())
    }

    struct CommentList(Comments, Arc<Client>, Covers);

    #[test]
    fn preview_chevron_enters_the_discussion_without_a_reply_menu() -> anyhow::Result<()> {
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
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "进入讨论")?;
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
        assert!(!comments.apply_posted_reply(Some(reply.clone())));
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
        assert!(comments.apply_posted_reply(None));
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

    #[test]
    fn picture_dialog_fits_the_original_across_window_sizes_and_display_scales()
    -> anyhow::Result<()> {
        struct Gallery(Comments, Covers);
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if self.0.viewer.is_some() && !self.0.preview_open(ui) {
                    ui.open_dialog(("comment-picture", self.0.aid));
                }
                self.0.preview(ui, &mut self.1);
            }
        }
        let mut app = Gallery(Comments::default(), Covers::new()?);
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
    fn original_picture_clipboard_round_trip() -> anyhow::Result<()> {
        let bitmap = Bitmap::from_rgba(2, 1, vec![0, 0, 255, 255, 32, 64, 128, 128])
            .ok_or_else(|| anyhow::anyhow!("invalid fixture"))?;
        let image = ClipboardImage::from_bitmap(&bitmap)
            .ok_or_else(|| anyhow::anyhow!("PNG encoding failed"))?;
        let (decoded, _) = crate::covers::decode_picture(image.png())
            .ok_or_else(|| anyhow::anyhow!("PNG decoding failed"))?;
        assert_eq!(decoded.rgba(), bitmap.rgba());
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
        assert!(comments.active().rows().eq([10, 11, 12]));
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

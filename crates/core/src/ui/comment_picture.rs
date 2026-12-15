use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use futures::AsyncReadExt;
use gpui_kit::component::button::*;
use gpui_kit::component::dialog::DialogEntrance;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::*;
use gpui_kit::http_client::{AsyncBody, HttpClient, http};
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{CommentPicture, normalize_url, scaled, scaled_gif, scaled_png};

use super::animated_image::AnimatedImage;

const PICTURE_LIMIT: usize = 9;
const PICTURE_MIN_EDGE: f32 = 32.;
const PICTURE_THUMBNAIL_HEIGHT: f32 = 80.;
const PICTURE_THUMBNAIL_MAX_WIDTH: f32 = 128.;
const PICTURE_SINGLE_MAX_WIDTH: f32 = 240.;
const PICTURE_SINGLE_MAX_HEIGHT: f32 = 320.;
const PICTURE_ANIMATED_MAX_WIDTH: f32 = 160.;
const PICTURE_PIXEL_RATIO: f32 = 1.5;
const FULL_WIDTH: u32 = 1280;
const FULL_HEIGHT: u32 = 8192;
const FULL_PIXELS: f32 = 6_000_000.;
const MAX_COPY_BYTES: usize = 20 * 1024 * 1024;
const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 4.;
const ZOOM_STEP: f32 = 1.25;
const MIN_STAGE_WIDTH: f32 = 320.;
const MIN_STAGE_HEIGHT: f32 = 220.;

/// One comment's pictures inside a cross-comment picture gallery.
#[derive(Clone, Debug, PartialEq)]
pub struct PictureGroup {
    pub rpid: u64,
    pub pictures: Vec<CommentPicture>,
}

/// Callback invoked when the viewer jumps to another comment's pictures.
pub type OnGroupChange = Rc<dyn Fn(u64, &mut Window, &mut App)>;

/// Callback invoked when a thumbnail inside a comment card is clicked.
pub type OpenPicture = Rc<dyn Fn(u64, usize, &mut Window, &mut App)>;

/// Renders the pictures attached to a comment as a bounded thumbnail grid.
pub fn grid(
    rpid: u64,
    pictures: &[CommentPicture],
    open_picture: Option<OpenPicture>,
    cx: &App,
) -> AnyElement {
    let placeholder = cx.theme().muted;
    let images = crate::image_cache::comment_picture_loader();
    let single = pictures.len() == 1;
    h_flex()
        .flex_wrap()
        .gap_1()
        .children(
            pictures
                .iter()
                .take(PICTURE_LIMIT)
                .enumerate()
                .map(|(index, picture)| {
                    let all = pictures.to_vec();
                    let open_picture = open_picture.clone();
                    let src = picture.img_src.clone();
                    let (width, height) = tile_size(picture.img_width, picture.img_height, single);
                    let thumbnail = thumbnail_url(&src, width, picture.img_width);
                    let image_id = ("comment-picture-image", rpid * 10 + index as u64);
                    div()
                        .id(("comment-picture", rpid * 10 + index as u64))
                        .test_support()
                        .role(Role::Button)
                        .aria_label("查看图片")
                        .w(px(width))
                        .h(px(height))
                        .max_w_full()
                        .rounded(px(4.))
                        .overflow_hidden()
                        .bg(placeholder)
                        .cursor_pointer()
                        .on_click(move |_, window, cx| {
                            if let Some(open_picture) = &open_picture {
                                open_picture(rpid, index, window, cx);
                            } else {
                                show(
                                    vec![PictureGroup {
                                        rpid,
                                        pictures: all.clone(),
                                    }],
                                    0,
                                    index,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        })
                        .child(
                            AnimatedImage::new(
                                image_id,
                                SharedUri::from(thumbnail),
                                images,
                            )
                            .radius(px(4.)),
                        )
                }),
        )
        .into_any_element()
}

fn tile_size(width: u32, height: u32, single: bool) -> (f32, f32) {
    let (width, height) = if width == 0 || height == 0 {
        (4., 3.)
    } else {
        (width as f32, height as f32)
    };
    let (max_width, max_height) = if single {
        (PICTURE_SINGLE_MAX_WIDTH, PICTURE_SINGLE_MAX_HEIGHT)
    } else {
        (PICTURE_THUMBNAIL_MAX_WIDTH, PICTURE_THUMBNAIL_HEIGHT)
    };
    let scale = (max_width / width).min(max_height / height);
    let scale = if single { scale.min(1.) } else { scale };
    (
        (width * scale).round().max(PICTURE_MIN_EDGE),
        (height * scale).round().max(PICTURE_MIN_EDGE),
    )
}

fn thumbnail_url(src: &str, width: f32, native: u32) -> String {
    if is_animated_source(src) {
        let width = width.min(PICTURE_ANIMATED_MAX_WIDTH);
        scaled(src, request_width(width, native, 1.))
    } else {
        scaled(src, request_width(width, native, PICTURE_PIXEL_RATIO))
    }
}

fn source_extension(src: &str) -> &str {
    src.split(['?', '#', '@'])
        .next()
        .unwrap_or(src)
        .rsplit('.')
        .next()
        .unwrap_or("")
}

fn is_gif_source(src: &str) -> bool {
    source_extension(src).eq_ignore_ascii_case("gif")
}

fn is_animated_source(src: &str) -> bool {
    let extension = source_extension(src);
    extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("webp")
}

fn request_width(width: f32, native: u32, ratio: f32) -> u32 {
    let width = (width * ratio).round().max(1.) as u32;
    if native == 0 {
        width
    } else {
        width.min(native)
    }
}

fn show(
    groups: Vec<PictureGroup>,
    group_index: usize,
    index: usize,
    on_group_change: Option<OnGroupChange>,
    window: &mut Window,
    cx: &mut App,
) {
    let viewer = cx.new(|cx| PictureViewer::new(groups, group_index, index, on_group_change, cx));
    window.open_dialog(cx, move |dialog, window, cx| {
        let width = viewer.read(cx).stage(window.viewport_size()).0;
        dialog
            .entrance(DialogEntrance::None)
            .w(px(width + 32.))
            .child(viewer.clone())
    });
}

/// Opens the picture viewer at `index`, clamped to the available pictures.
pub fn open(pictures: &[CommentPicture], index: usize, window: &mut Window, cx: &mut App) {
    if pictures.is_empty() {
        return;
    }
    show(
        vec![PictureGroup {
            rpid: 0,
            pictures: pictures.to_vec(),
        }],
        0,
        index.min(pictures.len() - 1),
        None,
        window,
        cx,
    );
}

/// Opens the picture viewer across multiple picture-bearing comments.
pub fn open_gallery(
    groups: Vec<PictureGroup>,
    group_index: usize,
    index: usize,
    on_group_change: Option<OnGroupChange>,
    window: &mut Window,
    cx: &mut App,
) {
    let groups: Vec<PictureGroup> = groups
        .into_iter()
        .filter(|group| !group.pictures.is_empty())
        .collect();
    if groups.is_empty() {
        return;
    }
    let group_index = group_index.min(groups.len() - 1);
    let index = index.min(groups[group_index].pictures.len() - 1);
    show(groups, group_index, index, on_group_change, window, cx);
}

struct PictureViewer {
    groups: Vec<PictureGroup>,
    group_index: usize,
    index: usize,
    on_group_change: Option<OnGroupChange>,
    focus: FocusHandle,
    focused: bool,
    zoom: Option<f32>,
    pan: Point<Pixels>,
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// Dropping the handle cancels the copy, so it is held until the next one.
    copy: Option<Task<()>>,
}

impl PictureViewer {
    fn new(
        groups: Vec<PictureGroup>,
        group_index: usize,
        index: usize,
        on_group_change: Option<OnGroupChange>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|_, cx| crate::image_cache::clear_comment_previews(cx))
            .detach();
        let group_index = group_index.min(groups.len().saturating_sub(1));
        let picture_count = groups.get(group_index).map_or(0, |g| g.pictures.len());
        Self {
            index: index.min(picture_count.saturating_sub(1)),
            groups,
            group_index,
            on_group_change,
            focus: cx.focus_handle(),
            focused: false,
            zoom: None,
            pan: point(px(0.), px(0.)),
            drag: None,
            copy: None,
        }
    }

    fn current_pictures(&self) -> &[CommentPicture] {
        self.groups
            .get(self.group_index)
            .map_or(&[], |group| group.pictures.as_slice())
    }

    fn stage(&self, viewport: gpui_kit::Size<Pixels>) -> (f32, f32) {
        let (max_width, max_height) = limits(viewport);
        let (width, height) = self
            .current_pictures()
            .iter()
            .map(|picture| fit(picture.img_width, picture.img_height, viewport))
            .fold((0_f32, 0_f32), |(width, height), (w, h)| {
                (width.max(w), height.max(h))
            });
        (
            width.max(MIN_STAGE_WIDTH.min(max_width)),
            height.max(MIN_STAGE_HEIGHT.min(max_height)),
        )
    }

    fn base_size(&self) -> (f32, f32) {
        let Some(picture) = self.current_pictures().get(self.index) else {
            return (1., 1.);
        };
        let (width, height) = preview_size(picture.img_width, picture.img_height);
        (width as f32, height as f32)
    }

    fn zoom_bounds(&self, viewport: gpui_kit::Size<Pixels>) -> (f32, f32) {
        let (base_width, base_height) = self.base_size();
        let fit = fit_scale(base_width, base_height, viewport);
        (MIN_ZOOM.min(fit), MAX_ZOOM)
    }

    fn displayed(&self, viewport: gpui_kit::Size<Pixels>) -> (f32, f32, f32) {
        let (base_width, base_height) = self.base_size();
        let fit = fit_scale(base_width, base_height, viewport);
        let (min, max) = self.zoom_bounds(viewport);
        let scale = self.zoom.unwrap_or(fit).clamp(min, max);
        (scale, base_width * scale, base_height * scale)
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let total = self.current_pictures().len();
        if total < 2 {
            return;
        }
        self.index = (self.index as isize + delta).rem_euclid(total as isize) as usize;
        self.zoom = None;
        self.pan = point(px(0.), px(0.));
        self.drag = None;
        cx.notify();
    }

    fn step_group(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let total = self.groups.len();
        if total < 2 {
            return;
        }
        let next = (self.group_index as isize + delta).clamp(0, total as isize - 1) as usize;
        if next == self.group_index {
            return;
        }
        self.group_index = next;
        self.index = 0;
        self.zoom = None;
        self.pan = point(px(0.), px(0.));
        self.drag = None;
        let rpid = self.groups[next].rpid;
        if let Some(on_group_change) = self.on_group_change.clone() {
            on_group_change(rpid, window, cx);
        }
        window.refresh();
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, viewport: gpui_kit::Size<Pixels>, cx: &mut Context<Self>) {
        let (base_width, base_height) = self.base_size();
        if base_width <= 0. || base_height <= 0. {
            return;
        }
        let fit = fit_scale(base_width, base_height, viewport);
        let (min, max) = self.zoom_bounds(viewport);
        let old = self.zoom.unwrap_or(fit).clamp(min, max);
        let new = (old * factor).clamp(min, max);
        if (new - old).abs() < 0.001 {
            return;
        }
        let stage = self.stage(viewport);
        let pan = zoom_pan(stage, self.pan, old, new);
        self.zoom = Some(new);
        self.pan = clamp_pan(stage, (base_width * new, base_height * new), pan);
        cx.notify();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        if self.zoom.take().is_some() {
            self.pan = point(px(0.), px(0.));
            cx.notify();
        }
    }

    fn pan_by(
        &mut self,
        dx: f32,
        dy: f32,
        viewport: gpui_kit::Size<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if self.zoom.is_none() {
            return;
        }
        let stage = self.stage(viewport);
        let (_, width, height) = self.displayed(viewport);
        if width <= stage.0 && height <= stage.1 {
            return;
        }
        let pan = point(self.pan.x + px(dx), self.pan.y + px(dy));
        self.pan = clamp_pan(stage, (width, height), pan);
        cx.notify();
    }

    fn drag_start(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        let stage = self.stage(viewport);
        let (_, width, height) = self.displayed(viewport);
        if width > stage.0 || height > stage.1 {
            self.drag = Some((event.position, self.pan));
            cx.notify();
        }
    }

    fn drag_move(&mut self, event: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((start, origin)) = self.drag else {
            return;
        };
        if !event.dragging() {
            return;
        }
        let viewport = window.viewport_size();
        let stage = self.stage(viewport);
        let (_, width, height) = self.displayed(viewport);
        let pan = point(
            origin.x + (event.position.x - start.x),
            origin.y + (event.position.y - start.y),
        );
        self.pan = clamp_pan(stage, (width, height), pan);
        cx.notify();
    }

    fn drag_end(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(window.line_height());
        if delta.x == px(0.) && delta.y == px(0.) {
            return;
        }
        if event.modifiers.control {
            let delta = delta.y.as_f32();
            if delta == 0. {
                return;
            }
            let factor = (-delta / 300.).exp().clamp(0.5, 2.);
            self.zoom_by(factor, window.viewport_size(), cx);
        } else {
            self.pan_by(
                delta.x.as_f32(),
                delta.y.as_f32(),
                window.viewport_size(),
                cx,
            );
        }
        cx.stop_propagation();
    }

    fn pinch(&mut self, event: &PinchEvent, window: &mut Window, cx: &mut Context<Self>) {
        let factor = (1. + event.delta).clamp(0.5, 2.);
        self.zoom_by(factor, window.viewport_size(), cx);
        cx.stop_propagation();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let plain =
            !modifiers.control && !modifiers.alt && !modifiers.platform && !modifiers.shift;
        match event.keystroke.key.as_str() {
            "h" if plain => self.step(-1, cx),
            "l" if plain => self.step(1, cx),
            "k" if plain => self.step_group(-1, window, cx),
            "j" if plain => self.step_group(1, window, cx),
            "c" if modifiers.control => self.copy(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picture) = self.current_pictures().get(self.index) else {
            return;
        };
        let url = copy_url(&picture.img_src, picture.img_width, picture.img_height);
        // Still pictures are re-encoded from the decoded preview. Animated pictures
        // reuse the preview URL, whose encoded bytes the image client caches.
        let preview = {
            let preview_url = full_url(&picture.img_src, picture.img_width, picture.img_height);
            crate::image_cache::comment_previews(cx)
                .read(cx)
                .get(&preview_url)
                .filter(|image| !is_gif_source(&picture.img_src) && image.frame_count() <= 1)
        };
        let client = cx.http_client();
        self.copy = Some(cx.spawn_in(window, async move |this, cx| {
            let copied = if let Some(preview) = preview {
                match cx
                    .background_executor()
                    .spawn(async move { encode_png(&preview) })
                    .await
                {
                    Some(png) => {
                        cx.background_executor()
                            .spawn(async move { copy_bytes(&png, "image/png") })
                            .await
                    }
                    None => copy_remote(client, url, cx.background_executor()).await,
                }
            } else {
                copy_remote(client, url, cx.background_executor()).await
            };
            let note = match copied {
                Ok(()) => Notification::success("已复制图片"),
                Err(error) => Notification::error(error),
            };
            let _ = this.update_in(cx, |_, window, cx| crate::toast::push(window, cx, note));
        }));
    }
}

impl Render for PictureViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused {
            self.focused = true;
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }

        let viewport = window.viewport_size();
        let (stage_width, stage_height) = self.stage(viewport);
        let (scale, display_width, display_height) = self.displayed(viewport);
        let (min_zoom, max_zoom) = self.zoom_bounds(viewport);
        self.pan = clamp_pan(
            (stage_width, stage_height),
            (display_width, display_height),
            self.pan,
        );
        let Some(picture) = self.current_pictures().get(self.index) else {
            return div().into_any_element();
        };
        let can_pan = display_width > stage_width || display_height > stage_height;
        let cursor = if self.drag.is_some() {
            CursorStyle::ClosedHand
        } else if can_pan {
            CursorStyle::OpenHand
        } else {
            CursorStyle::Arrow
        };
        let muted = cx.theme().muted_foreground;
        let background = cx.theme().background;
        let canvas = cx.theme().muted;
        let images = crate::image_cache::comment_preview_loader();
        let total = self.current_pictures().len();
        let group_total = self.groups.len();
        let group_index = self.group_index;

        let image = div()
            .absolute()
            .left(self.pan.x)
            .top(self.pan.y)
            .w(px(display_width))
            .h(px(display_height))
            .child(AnimatedImage::new(
                ("comment-picture-preview", hash(&picture.img_src)),
                SharedUri::from(full_url(
                    &picture.img_src,
                    picture.img_width,
                    picture.img_height,
                )),
                images,
            ));
        let stage = div()
            .id("comment-picture-stage")
            .test_support()
            .relative()
            .w(px(stage_width))
            .h(px(stage_height))
            .overflow_hidden()
            .bg(canvas)
            .cursor(cursor)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::drag_start))
            .on_mouse_move(cx.listener(Self::drag_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::drag_end))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::drag_end))
            .on_scroll(cx.listener(Self::scroll))
            .child(image)
            .into_any_element();

        v_flex()
            .id("comment-picture-viewer")
            .w(px(stage_width))
            .items_center()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_pinch(cx.listener(Self::pinch))
            .bg(background)
            .gap_2()
            .child(stage)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .when(group_total > 1, |this| {
                                this.child(
                                    Button::new("comment-picture-group-prev")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronUp)
                                        .accessibility_label("上一条带图评论")
                                        .tooltip("上一条带图评论 (K)")
                                        .disabled(group_index == 0)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.step_group(-1, window, cx)
                                        })),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("评论 {} / {group_total}", group_index + 1)),
                                )
                                .child(
                                    Button::new("comment-picture-group-next")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronDown)
                                        .accessibility_label("下一条带图评论")
                                        .tooltip("下一条带图评论 (J)")
                                        .disabled(group_index + 1 >= group_total)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.step_group(1, window, cx)
                                        })),
                                )
                            })
                            .when(total > 1, |this| {
                                this.child(
                                    Button::new("comment-picture-prev")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronLeft)
                                        .accessibility_label("上一张")
                                        .tooltip("上一张 (H)")
                                        .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("{} / {total}", self.index + 1)),
                                )
                                .child(
                                    Button::new("comment-picture-next")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ChevronRight)
                                        .accessibility_label("下一张")
                                        .tooltip("下一张 (L)")
                                        .on_click(cx.listener(|this, _, _, cx| this.step(1, cx))),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new("comment-picture-zoom-out")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Minus)
                                    .accessibility_label("缩小")
                                    .tooltip("缩小")
                                    .disabled(scale <= min_zoom)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.zoom_by(1. / ZOOM_STEP, window.viewport_size(), cx)
                                    })),
                            )
                            .child(
                                Button::new("comment-picture-zoom-reset")
                                    .ghost()
                                    .small()
                                    .label(format!("{}%", (scale * 100.).round() as u32))
                                    .accessibility_label("适应窗口")
                                    .tooltip("适应窗口")
                                    .on_click(cx.listener(|this, _, _, cx| this.reset_zoom(cx))),
                            )
                            .child(
                                Button::new("comment-picture-zoom-in")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Plus)
                                    .accessibility_label("放大")
                                    .tooltip("放大")
                                    .disabled(scale >= max_zoom)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.zoom_by(ZOOM_STEP, window.viewport_size(), cx)
                                    })),
                            )
                            .child(
                                Button::new("comment-picture-copy")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Copy)
                                    .accessibility_label("复制图片")
                                    .tooltip("复制图片 (Ctrl+C)")
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.copy(window, cx)),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

async fn fetch(client: Arc<dyn HttpClient>, url: String) -> Option<(Vec<u8>, String)> {
    let response = client.get(&url, AsyncBody::empty(), true).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mime = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| value.starts_with("image/"))
        .map(str::to_owned)?;
    let mut body = response.into_body().take(MAX_COPY_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_COPY_BYTES {
        return None;
    }
    Some((bytes, mime))
}

fn copy_url(src: &str, width: u32, height: u32) -> String {
    if is_animated_source(src) {
        return full_url(src, width, height);
    }
    let width = if width == 0 || height == 0 {
        FULL_WIDTH
    } else {
        preview_size(width, height).0
    };
    scaled_png(src, width)
}

fn encode_png(image: &RenderImage) -> Option<Vec<u8>> {
    use image::{
        ExtendedColorType, ImageEncoder as _,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };

    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    let mut rgba = image.as_bytes(0)?.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
        .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

async fn copy_remote(
    client: Arc<dyn HttpClient>,
    url: String,
    executor: &BackgroundExecutor,
) -> Result<(), &'static str> {
    let Some((bytes, mime)) = fetch(client, url).await else {
        return Err("复制图片失败");
    };
    executor.spawn(async move { copy_image(&bytes, &mime) }).await
}

// Nautilus rasterizes clipboard images to PNG; pasting a GIF as a file URI
// keeps its frames.
fn copy_image(bytes: &[u8], mime: &str) -> Result<(), &'static str> {
    let extension = match mime {
        "image/gif" => Some("gif"),
        "image/webp" if is_animated_webp(bytes) => Some("webp"),
        _ => None,
    };
    if extension.is_some_and(|extension| {
        stage_clipboard_file(bytes, extension).is_ok_and(|path| copy_file(&path).is_ok())
    }) {
        return Ok(());
    }
    copy_bytes(bytes, mime)
}

fn is_animated_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let len = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if id == b"ANIM" {
            return true;
        }
        if id == b"VP8X" && offset + 9 <= bytes.len() && bytes[offset + 8] & 0x02 != 0 {
            return true;
        }
        offset = offset.saturating_add(8).saturating_add(len).saturating_add(len & 1);
    }
    false
}

fn stage_clipboard_file(bytes: &[u8], extension: &str) -> std::io::Result<PathBuf> {
    let dir = clipboard_dir();
    create_private_dir(&dir)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!("bilibili-{stamp:x}.{extension}"));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(bytes)?;
    Ok(path)
}

fn clipboard_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("rigili-clipboard")
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn copy_file(path: &Path) -> Result<(), &'static str> {
    let mut uri = file_uri(path);
    uri.push_str("\r\n");
    copy_bytes(uri.as_bytes(), "text/uri-list")
}

fn file_uri(path: &Path) -> String {
    const HEX: [u8; 16] = *b"0123456789ABCDEF";
    let mut uri = String::from("file://");
    for &byte in path.to_string_lossy().as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
    }
    uri
}

fn copy_bytes(bytes: &[u8], mime: &str) -> Result<(), &'static str> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut command = if wayland {
        let mut command = Command::new("wl-copy");
        command.args(["--type", mime]);
        command
    } else {
        let mut command = Command::new("xclip");
        command.args(["-selection", "clipboard", "-t", mime, "-i"]);
        command
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| {
            if wayland {
                "复制图片需要 wl-clipboard"
            } else {
                "复制图片需要 xclip"
            }
        })?;
    let copied = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(bytes).is_ok());
    if !copied {
        let _ = child.kill();
        return Err("复制图片失败");
    }
    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        _ => Err("复制图片失败"),
    }
}

fn full_url(src: &str, width: u32, height: u32) -> String {
    // A tall picture decodes to tens of megabytes at its native size, and a
    // height past the GPU's texture limit leaves the viewer blank. Bound the
    // long edge, the height and the pixel count so the CDN returns a
    // proportional copy that still fits the viewer's budget.
    if width == 0 || height == 0 {
        return preview_url(src, FULL_WIDTH);
    }
    if preview_scale(width, height) >= 1. {
        return normalize_url(src);
    }
    preview_url(src, preview_size(width, height).0)
}

fn preview_url(src: &str, width: u32) -> String {
    if is_gif_source(src) {
        scaled_gif(src, width)
    } else {
        scaled(src, width)
    }
}

fn preview_scale(width: u32, height: u32) -> f32 {
    if width == 0 || height == 0 {
        return 1.;
    }
    let by_width = FULL_WIDTH as f32 / width as f32;
    let by_height = FULL_HEIGHT as f32 / height as f32;
    let by_pixels = (FULL_PIXELS / (width as f32 * height as f32)).sqrt();
    by_width.min(by_height).min(by_pixels).min(1.)
}

fn preview_size(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (4, 3);
    }
    let scale = preview_scale(width, height);
    let w = ((width as f32 * scale).floor() as u32).max(1);
    let h = ((height as f32 * w as f32 / width as f32).round() as u32).max(1);
    (w, h)
}

fn limits(viewport: gpui_kit::Size<Pixels>) -> (f32, f32) {
    // Room for the dialog's 16px padding, its close button and window margins.
    let max_width = (f32::from(viewport.width) - 96.).max(200.);
    let max_height = (f32::from(viewport.height) - 160.).max(160.);
    (max_width, max_height)
}

fn fit(width: u32, height: u32, viewport: gpui_kit::Size<Pixels>) -> (f32, f32) {
    let (width, height) = preview_size(width, height);
    let scale = fit_scale(width as f32, height as f32, viewport);
    (
        (width as f32 * scale).round(),
        (height as f32 * scale).round(),
    )
}

fn fit_scale(width: f32, height: f32, viewport: gpui_kit::Size<Pixels>) -> f32 {
    let (max_width, max_height) = limits(viewport);
    (max_width / width).min(max_height / height).min(1.)
}

fn clamp_pan(stage: (f32, f32), display: (f32, f32), pan: Point<Pixels>) -> Point<Pixels> {
    fn axis(stage: f32, display: f32, offset: f32) -> f32 {
        if display <= stage {
            (stage - display) / 2.
        } else {
            offset.clamp(stage - display, 0.)
        }
    }
    point(
        px(axis(stage.0, display.0, pan.x.as_f32())),
        px(axis(stage.1, display.1, pan.y.as_f32())),
    )
}

fn zoom_pan(stage: (f32, f32), pan: Point<Pixels>, old: f32, new: f32) -> Point<Pixels> {
    let center = point(px(stage.0 / 2.), px(stage.1 / 2.));
    let anchor = point(
        (center.x.as_f32() - pan.x.as_f32()) / old,
        (center.y.as_f32() - pan.y.as_f32()) / old,
    );
    point(
        px(center.x.as_f32() - anchor.x * new),
        px(center.y.as_f32() - anchor.y * new),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        PictureGroup, PictureViewer, clamp_pan, copy_url, encode_png, file_uri, fit, fit_scale,
        full_url, is_animated_webp, limits, request_width, thumbnail_url, tile_size, zoom_pan,
    };
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;
    use gpui_kit::base::v_flex;
    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        Bounds, Entity, Modifiers, PinchEvent, PlatformInput, RenderImage, ScrollDelta, ScrollEvent,
        TestAppContext, Window, WindowBounds, WindowOptions, div, point, px, size,
    };
    use rigili_bilibili::CommentPicture;

    fn picture() -> CommentPicture {
        CommentPicture {
            img_src: String::new(),
            img_width: 800,
            img_height: 600,
        }
    }

    struct ViewerHarness {
        viewer: Entity<PictureViewer>,
    }

    struct GridHarness {
        width: gpui_kit::Pixels,
        pictures: Vec<CommentPicture>,
    }

    impl Render for GridHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .w(self.width)
                .child(super::grid(0, &self.pictures, None, cx))
        }
    }

    impl Render for ViewerHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.viewer.clone())
        }
    }

    #[gpui_kit::test]
    fn vim_keys_step_within_and_across_comments(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(crate::image_cache::init);
        let visited = Rc::new(RefCell::new(Vec::new()));
        let groups = vec![
            PictureGroup {
                rpid: 101,
                pictures: vec![picture(), picture(), picture()],
            },
            PictureGroup {
                rpid: 205,
                pictures: vec![picture(), picture()],
            },
        ];
        let on_change = {
            let visited = Rc::clone(&visited);
            Rc::new(move |rpid, _: &mut Window, _: &mut gpui_kit::App| {
                visited.borrow_mut().push(rpid);
            })
        };
        let viewer = cx.update(|cx| {
            cx.new(|cx| PictureViewer::new(groups, 0, 0, Some(on_change), cx))
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(800.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| ViewerHarness {
                        viewer: viewer.clone(),
                    })
                },
            )
            .expect("open viewer window")
        });

        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("render viewer");
        }

        cx.simulate_keystrokes(window, "right");
        assert_eq!(cx.update(|cx| viewer.read(cx).index), 0);

        cx.simulate_keystrokes(window, "l");
        assert_eq!(cx.update(|cx| viewer.read(cx).index), 1);

        cx.simulate_keystrokes(window, "h");
        assert_eq!(cx.update(|cx| viewer.read(cx).index), 0);

        cx.simulate_keystrokes(window, "h");
        assert_eq!(cx.update(|cx| viewer.read(cx).index), 2);

        cx.simulate_keystrokes(window, "k");
        assert_eq!(cx.update(|cx| (viewer.read(cx).group_index, viewer.read(cx).index)), (0, 2));

        cx.simulate_keystrokes(window, "j");
        assert_eq!(cx.update(|cx| (viewer.read(cx).group_index, viewer.read(cx).index)), (1, 0));

        cx.simulate_keystrokes(window, "j");
        assert_eq!(cx.update(|cx| (viewer.read(cx).group_index, viewer.read(cx).index)), (1, 0));

        cx.simulate_keystrokes(window, "l");
        assert_eq!(cx.update(|cx| viewer.read(cx).index), 1);

        cx.simulate_keystrokes(window, "k");
        assert_eq!(cx.update(|cx| (viewer.read(cx).group_index, viewer.read(cx).index)), (0, 0));
        assert_eq!(*visited.borrow(), vec![205, 101]);
    }

    #[gpui_kit::test]
    fn wheel_and_pinch_zoom_while_plain_wheel_pans(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(crate::image_cache::init);
        let viewer = cx.update(|cx| {
            cx.new(|cx| {
                PictureViewer::new(
                    vec![PictureGroup {
                        rpid: 1,
                        pictures: vec![picture()],
                    }],
                    0,
                    0,
                    None,
                    cx,
                )
            })
        });
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(800.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| ViewerHarness {
                        viewer: viewer.clone(),
                    })
                },
            )
            .expect("open viewer window")
        });

        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("render viewer");
        }

        let fit = cx.update(|cx| viewer.read(cx).displayed(size(px(800.), px(600.))).0);
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "comment-picture-stage",
                ScrollDelta::Lines(point(0., -1.)),
                cx,
            );
        })
        .expect("plain wheel");
        assert!(cx.update(|cx| viewer.read(cx).zoom.is_none()));

        let center = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let bounds = window.find("comment-picture-stage").bounds();
                point(
                    bounds.origin.x + bounds.size.width / 2.,
                    bounds.origin.y + bounds.size.height / 2.,
                )
            })
            .expect("stage bounds");
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::Scroll(ScrollEvent {
                    position: center,
                    delta: ScrollDelta::Lines(point(0., -1.)),
                    modifiers: Modifiers {
                        control: true,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                cx,
            );
        })
        .expect("ctrl wheel zoom");
        let zoomed_in = cx.update(|cx| viewer.read(cx).zoom);
        assert!(zoomed_in.is_some_and(|zoom| zoom > fit));

        let before = cx.update(|cx| viewer.read(cx).pan);
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "comment-picture-stage",
                ScrollDelta::Lines(point(-1., -1.)),
                cx,
            );
        })
        .expect("wheel pan");
        assert_ne!(cx.update(|cx| viewer.read(cx).pan), before);

        let before = cx.update(|cx| viewer.read(cx).pan);
        cx.update_window(window, |_, window, cx| {
            window.drag(center, center + point(px(-40.), px(-40.)), cx);
        })
        .expect("drag pan");
        assert_ne!(cx.update(|cx| viewer.read(cx).pan), before);

        // Keyboard pan and zoom shortcuts are intentionally removed.
        let before = cx.update(|cx| (viewer.read(cx).pan, viewer.read(cx).zoom));
        cx.simulate_keystrokes(window, "shift-left");
        cx.simulate_keystrokes(window, "0");
        cx.simulate_keystrokes(window, "-");
        cx.simulate_keystrokes(window, "+");
        assert_eq!(
            cx.update(|cx| (viewer.read(cx).pan, viewer.read(cx).zoom)),
            before
        );

        let before_pinch = cx.update(|cx| viewer.read(cx).zoom.unwrap_or(fit));
        cx.update_window(window, |_, window, cx| {
            window.hover("comment-picture-stage", cx);
        })
        .expect("hover stage");
        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::Pinch(PinchEvent {
                    position: center,
                    delta: 0.2,
                    phase: gpui_kit::TouchPhase::Moved,
                    ..Default::default()
                }),
                cx,
            );
        })
        .expect("pinch zoom in");
        let pinched_in = cx.update(|cx| viewer.read(cx).zoom.unwrap_or(fit));
        assert!(pinched_in > before_pinch);

        cx.update_window(window, |_, window, cx| {
            window.dispatch_event(
                PlatformInput::Pinch(PinchEvent {
                    position: center,
                    delta: -0.1,
                    phase: gpui_kit::TouchPhase::Moved,
                    ..Default::default()
                }),
                cx,
            );
        })
        .expect("pinch zoom out");
        let pinched_out = cx.update(|cx| viewer.read(cx).zoom.unwrap_or(fit));
        assert!(pinched_out < pinched_in);
    }

    #[gpui_kit::test]
    fn keeps_a_wide_picture_inside_a_narrow_body(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(crate::image_cache::init);
        let pictures = vec![CommentPicture {
            img_src: String::new(),
            img_width: 1920,
            img_height: 1080,
        }];
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(800.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| GridHarness {
                        width: px(200.),
                        pictures,
                    })
                },
            )
            .expect("open grid window")
        });

        let bounds = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find(("comment-picture", 0u64)).bounds()
            })
            .expect("grid bounds");
        assert_eq!(bounds.size.width, px(200.));
        assert_eq!(bounds.size.height, px(135.));
    }

    #[test]
    fn sizes_tiles_by_aspect_ratio() {
        assert_eq!(tile_size(1920, 1080, false), (128., 72.));
        assert_eq!(tile_size(1080, 1920, false), (45., 80.));
        assert_eq!(tile_size(1920, 1080, true), (240., 135.));
        assert_eq!(tile_size(1080, 1920, true), (180., 320.));
        assert_eq!(tile_size(40, 40, true), (40., 40.));
        assert_eq!(tile_size(4000, 100, false), (128., 32.));
        assert_eq!(tile_size(0, 0, false), (107., 80.));
    }

    #[test]
    fn requests_still_and_animated_thumbnails_at_their_sizes() {
        assert_eq!(request_width(240., 1920, 2.), 480);
        assert_eq!(request_width(40., 40, 2.), 40);
        assert_eq!(request_width(160., 0, 1.), 160);
    }

    #[test]
    fn animates_dynamic_thumbnails() {
        assert_eq!(
            thumbnail_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 240., 1600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@160w.webp"
        );
        assert_eq!(
            thumbnail_url("//i0.hdslb.com/bfs/new_dyn/a.gif@320w_1c.webp", 128., 1600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@128w.webp"
        );
        assert_eq!(
            thumbnail_url("//i0.hdslb.com/bfs/new_dyn/a.webp", 128., 1600),
            "https://i0.hdslb.com/bfs/new_dyn/a.webp@128w.webp"
        );
        assert_eq!(
            thumbnail_url("//i0.hdslb.com/bfs/new_dyn/a.jpg", 240., 1920),
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@360w.webp"
        );
    }

    #[test]
    fn lets_large_pictures_use_the_window() {
        assert_eq!(limits(size(px(1600.), px(1000.))), (1504., 840.));
    }

    #[test]
    fn fits_pictures_inside_the_viewer() {
        let viewport = size(px(800.), px(600.));

        let (width, height) = fit(1000, 500, viewport);
        assert!(width <= 704.);
        assert!(height <= 440.);
        assert!((width / height - 2.).abs() < 0.01);

        assert_eq!(fit(320, 240, viewport), (320., 240.));

        let (width, height) = fit(0, 0, viewport);
        assert!(width <= 704.);
        assert!(height <= 440.);
        assert!((width / height - 4. / 3.).abs() < 0.01);

        // A tall picture now fits its height instead of requiring a scroll.
        let (width, height) = fit(800, 20_000, viewport);
        assert_eq!(height, 440.);
        assert!(width < 32.);
        assert!(
            fit_scale(800., 600., viewport) < 1.
                && fit_scale(320., 240., viewport) == 1.
        );
    }

    #[test]
    fn centers_small_pictures_and_clamps_large_ones() {
        assert_eq!(
            clamp_pan(
                (400., 300.),
                (200., 100.),
                point(px(0.), px(0.)),
            ),
            point(px(100.), px(100.)),
        );
        assert_eq!(
            clamp_pan(
                (400., 300.),
                (800., 600.),
                point(px(-100.), px(-100.)),
            ),
            point(px(-100.), px(-100.)),
        );
        assert_eq!(
            clamp_pan(
                (400., 300.),
                (800., 600.),
                point(px(50.), px(50.)),
            ),
            point(px(0.), px(0.)),
        );
        assert_eq!(
            clamp_pan(
                (400., 300.),
                (800., 600.),
                point(px(-900.), px(-900.)),
            ),
            point(px(-400.), px(-300.)),
        );
    }

    #[test]
    fn keeps_the_stage_center_while_zooming() {
        assert_eq!(
            zoom_pan((400., 400.), point(px(100.), px(100.)), 0.25, 0.5),
            point(px(0.), px(0.)),
        );
        assert_eq!(
            zoom_pan((400., 400.), point(px(100.), px(100.)), 0.25, 1.),
            point(px(-200.), px(-200.)),
        );
        assert_eq!(
            zoom_pan((400., 400.), point(px(-200.), px(-200.)), 1., 2.),
            point(px(-600.), px(-600.)),
        );
    }

    #[test]
    fn copies_png_at_a_bounded_width() {
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.jpg", 800, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@800w.png"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.jpg", 2000, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@1280w.png"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.jpg", 600, 2000),
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@600w.png"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.jpg", 0, 0),
            "https://i0.hdslb.com/bfs/new_dyn/a.jpg@1280w.png"
        );
    }

    #[test]
    fn detects_animated_webp_sources() {
        fn webp(flags: u8) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"RIFF");
            bytes.extend_from_slice(&22u32.to_le_bytes());
            bytes.extend_from_slice(b"WEBP");
            bytes.extend_from_slice(b"VP8X");
            bytes.extend_from_slice(&10u32.to_le_bytes());
            bytes.push(flags);
            bytes.extend_from_slice(&[0; 9]);
            bytes
        }

        assert!(is_animated_webp(&webp(0x02)));
        assert!(!is_animated_webp(&webp(0x00)));
        assert!(!is_animated_webp(b"RIFF"));
        assert!(!is_animated_webp(b"GIF89a"));
    }

    #[test]
    fn builds_file_uris_for_animated_copies() {
        assert_eq!(
            file_uri(Path::new(
                "/run/user/1000/rigili-clipboard/bilibili-1a2b.gif"
            )),
            "file:///run/user/1000/rigili-clipboard/bilibili-1a2b.gif"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/a b/动图.gif")),
            "file:///tmp/a%20b/%E5%8A%A8%E5%9B%BE.gif"
        );
    }

    #[test]
    fn copies_animated_pictures_at_their_preview_url() {
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 800, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.gif@320w_1c.webp", 800, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@320w_1c.webp"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 2000, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@1280w.gif"
        );
        assert_eq!(
            copy_url("//i0.hdslb.com/bfs/new_dyn/a.webp", 2000, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.webp@1280w.webp"
        );
    }

    #[test]
    fn encodes_preview_frames_as_png() {
        let mut bgra = vec![0u8; 2 * 2 * 4];
        for pixel in bgra.as_chunks_mut::<4>().0 {
            *pixel = [255, 0, 0, 255];
        }
        let image = RenderImage::new([image::Frame::new(
            image::RgbaImage::from_raw(2, 2, bgra).expect("frame"),
        )]);

        let png = encode_png(&image).expect("png");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let decoded = image::load_from_memory(&png)
            .expect("decoded png")
            .to_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn resizes_only_pictures_larger_than_the_viewer() {
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.png", 800, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.png"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.png", 2000, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@1280w.webp"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.png", 600, 2000),
            "https://i0.hdslb.com/bfs/new_dyn/a.png"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.png", 800, 20_000),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@327w.webp"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.png", 0, 0),
            "https://i0.hdslb.com/bfs/new_dyn/a.png@1280w.webp"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 800, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 2000, 600),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@1280w.gif"
        );
        assert_eq!(
            full_url("//i0.hdslb.com/bfs/new_dyn/a.gif", 0, 0),
            "https://i0.hdslb.com/bfs/new_dyn/a.gif@1280w.gif"
        );
    }
}

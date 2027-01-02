rigili_macro::mod_prv!(animation);

use std::{
    collections::HashMap,
    io::Cursor,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use cpui::{Bitmap, Rect, Ui, Window};
use image::{ColorType, ImageDecoder, ImageFormat, ImageReader, Limits};
use rigili_bilibili::{
    ApiError, PublicImageClient, VideoShotFrame, avatar_jpeg, banner_jpeg, original_image,
    scaled_gif, scaled_png, sprite, thumbnail,
};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::{image_cache::EncodedCache, request::Job};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const ENCODED_RESERVE: usize = 4 * 1024 * 1024;
const WARM_BYTES: usize = 6 * 1024 * 1024;
const SCROLL_GRACE: Duration = Duration::from_secs(1);
const MAX_ENTRIES: usize = 96;
const MAX_FAILURES: usize = 128;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(2)];
const RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_URL_LEN: usize = 2048;
static DECODE: Semaphore = Semaphore::const_new(1);

const PICTURE_TILE_EDGE: u32 = 320;
const PICTURE_FIT_EDGE: u32 = 1024;
const HOT_PICTURE_BYTES: usize = 16 * 1024 * 1024;
const BANNER_WIDTH: u32 = 1280;
const BANNER_MAX_HEIGHT: u32 = 400;
const SPRITE_WIDTH: u32 = 1600;
const SPRITE_HEIGHT: u32 = 960;

#[derive(Clone, Copy)]
enum Kind {
    Thumbnail,
    Emote,
    Avatar,
    Banner,
    Sprite { height: u32 },
    Picture(PictureRequest),
}

#[derive(Clone, Copy)]
enum PictureRequest {
    List,
    Preview,
}

pub(crate) struct Covers {
    client: Arc<PublicImageClient>,
    pending: Vec<Pending>,
    cache: Cache,
    encoded: EncodedCache,
    inline_gifs: Vec<(Rect, String, u32, Kind)>,
}

struct Pending {
    window: Window,
    requested: Instant,
    url: String,
    width: u32,
    bytes: usize,
    viewer: Option<Weak<str>>,
    job: Job<Result<Loaded, ApiError>>,
}

struct Loaded {
    bitmap: Bitmap,
    next: Option<Box<animation::Decoder>>,
    original: Option<(String, Arc<[u8]>)>,
    full: Option<Picture>,
    _decode: Option<SemaphorePermit<'static>>,
}

struct Failure {
    until: Instant,
    retry: Option<usize>,
}

impl Failure {
    fn exhausted(&self) -> bool {
        self.retry.is_none()
    }
}

struct Cache {
    ready: HashMap<String, Cover>,
    failed: HashMap<String, Failure>,
    next_retry: Option<Instant>,
    animating: bool,
    bytes: usize,
    full_bytes: usize,
    frame: Instant,
}

struct Cover {
    bitmap: Bitmap,
    animation: Option<Box<animation::Animation>>,
    original: Original,
    viewer: Option<Weak<str>>,
    width: u32,
    last_used: Instant,
    visible_in: Vec<Window>,
}

impl Cover {
    fn original_bytes(&self) -> usize {
        match &self.original {
            Original::Cached(full) => full.bytes(),
            _ => 0,
        }
    }

    fn advance(&mut self, now: Instant) {
        let Some(animation) = &mut self.animation else {
            return;
        };
        if let Some(frame) = animation.poll(now) {
            self.bitmap = frame.bitmap;
            self.original = frame.full.map_or(Original::Inline, Original::Cached);
        }
    }

    fn previewing(&self) -> bool {
        self.viewer
            .as_ref()
            .is_some_and(|src| src.strong_count() > 0)
    }
}

#[derive(Clone)]
pub(crate) struct Picture {
    pub(crate) original: Bitmap,
    fitted: Option<Bitmap>,
}

impl Picture {
    pub(crate) fn new(original: Bitmap) -> Self {
        Self {
            original,
            fitted: None,
        }
    }

    pub(crate) fn for_display(&self, size: (f32, f32), scale: f32) -> &Bitmap {
        self.fitted
            .as_ref()
            .filter(|image| {
                let (w, h) = image.size();
                size.0 * scale <= w as f32 + 1. && size.1 * scale <= h as f32 + 1.
            })
            .unwrap_or(&self.original)
    }

    fn bytes(&self) -> usize {
        self.original.rgba().len() + self.fitted.as_ref().map_or(0, |image| image.rgba().len())
    }
}

enum Original {
    Inline,
    Cached(Picture),
    Evicted,
}

impl Covers {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            client: Arc::new(PublicImageClient::new()?),
            pending: Vec::new(),
            cache: Cache::new(),
            encoded: EncodedCache::default(),
            inline_gifs: Vec::new(),
        })
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.inline_gifs.clear();
        self.cache = Cache::new();
        self.encoded = EncodedCache::default();
    }

    pub(crate) fn close_window(&mut self, window: Window) {
        self.pending.retain(|load| load.window != window);
        self.cache.finish_window(window, None);
    }

    #[cfg(test)]
    pub(crate) fn seed_avatar(&mut self, url: &str, bitmap: Bitmap) {
        self.cache
            .finish(format!("profile:{url}"), bitmap.size().0, bitmap);
    }

    pub(crate) fn get(&mut self, ui: &Ui<'_>, url: &str, width: u32) -> Option<Bitmap> {
        self.load(ui, url, width, Kind::Thumbnail)
    }

    pub(crate) fn peek_thumbnail(&self, url: &str) -> Option<Bitmap> {
        self.cache
            .ready
            .get(image_source(url)?)
            .map(|cover| cover.bitmap.clone())
    }

    #[cfg(test)]
    pub(crate) fn seed_thumbnail(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(url.into(), bitmap.size().0, bitmap);
    }

    #[cfg(test)]
    pub(crate) fn seed_emote(&mut self, url: &str, bitmap: Bitmap) {
        self.cache
            .finish(format!("emote:{url}"), bitmap.size().0, bitmap);
    }

    pub(crate) fn emote(&mut self, ui: &mut Ui<'_>, url: &str, text: &str, size: f32) {
        if gif_url(url) {
            self.inline_gif(ui, url, (size, size), Some(text));
        } else if let Some(image) = self.load(ui, url, 64, Kind::Emote) {
            ui.image(&image).size(size, size).alt(text);
        } else {
            ui.text(text).w(size).truncate().selectable();
        }
    }

    pub(crate) fn dynamic_photo(&mut self, ui: &mut Ui<'_>, url: &str, width: f32, height: f32) {
        if gif_url(url) {
            self.inline_gif(ui, url, (width, height), None);
            return;
        }
        let pixels = (width * ui.scale_factor() * ui.subtree_scale()).ceil() as u32;
        if let Some(bitmap) = self.get(ui, url, pixels) {
            ui.image(&bitmap).size(width, height);
        }
    }

    fn inline_gif(&mut self, ui: &mut Ui<'_>, url: &str, size: (f32, f32), emote: Option<&str>) {
        let Some(src) = image_source(url) else {
            return;
        };
        let (key, pixels, kind) = if emote.is_some() {
            (format!("emote:{src}"), 64, Kind::Emote)
        } else {
            let pixels = (size.0 * ui.scale_factor() * ui.subtree_scale()).ceil() as u32;
            (src.to_owned(), pixels, Kind::Thumbnail)
        };
        let (_, response) = ui
            .column()
            .size(size.0, size.1)
            .children_with_response(|ui| {
                if let Some(cover) = self.cache.ready.get(&key) {
                    ui.image(&cover.bitmap)
                        .size(size.0, size.1)
                        .alt(emote.unwrap_or("动态配图"));
                } else if let Some(text) = emote {
                    ui.text(text).w(size.0).truncate().selectable();
                }
            });
        self.inline_gifs
            .push((response.rect(), src.to_owned(), pixels, kind));
    }

    pub(crate) fn load_visible_gifs(&mut self, ui: &mut Ui<'_>, list: &cpui::Response) {
        if self.inline_gifs.is_empty() {
            return;
        }
        let viewport = ui.scroll_viewport(list);
        while let Some((rect, url, width, kind)) = self.inline_gifs.pop() {
            if rect.w == 0. || rect.h == 0. {
                ui.request_repaint();
            } else if let Some(viewport) = viewport {
                let visible = viewport.intersect(rect);
                if visible.w > 0. && visible.h > 0. {
                    self.load(ui, &url, width, kind);
                }
            }
        }
    }

    pub(crate) fn profile(&mut self, ui: &Ui<'_>, url: &str, size: f32) -> Option<Bitmap> {
        let pixels = (size * ui.scale_factor() * ui.subtree_scale()).ceil() as u32;
        self.load(ui, url, pixels, Kind::Avatar)
    }

    pub(crate) fn banner(&mut self, ui: &Ui<'_>, url: &str) -> Option<Bitmap> {
        self.load(ui, url, BANNER_WIDTH, Kind::Banner)
    }

    pub(crate) fn storyboard(&mut self, ui: &Ui<'_>, frame: VideoShotFrame<'_>) -> Option<Bitmap> {
        let (url, width, height) = storyboard_source(frame)?;
        self.load(ui, &url, width, Kind::Sprite { height })
    }

    #[cfg(test)]
    pub(crate) fn seed_storyboard(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(
            format!("sprite:{}", original_image(url)),
            bitmap.size().0,
            bitmap,
        );
    }

    pub(crate) fn picture(&mut self, url: &str) -> Option<Result<&Bitmap, ()>> {
        let key = format!("picture:{url}");
        if let Some(cover) = self.cache.ready.get_mut(&key) {
            cover.last_used = self.cache.frame;
            return Some(Ok(&cover.bitmap));
        }
        self.cache
            .failed
            .get(&key)
            .is_some_and(Failure::exhausted)
            .then_some(Err(()))
    }

    pub(crate) fn picture_gif(&mut self, url: &str) -> Option<Arc<[u8]>> {
        let cover = self.cache.ready.get(&format!("picture:{url}"))?;
        if let Some(animation) = &cover.animation {
            return Some(animation.source.clone());
        }
        self.encoded
            .get(url)
            .filter(|data| data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"))
    }

    pub(crate) fn request_picture(&mut self, ui: &Ui<'_>, url: &str) {
        self.load(
            ui,
            url,
            PICTURE_TILE_EDGE,
            Kind::Picture(PictureRequest::List),
        );
    }

    pub(crate) fn preview_picture(
        &mut self,
        ui: &Ui<'_>,
        url: &Arc<str>,
    ) -> Option<Result<Picture, ()>> {
        let key = format!("picture:{url}");
        self.load(
            ui,
            url,
            PICTURE_TILE_EDGE,
            Kind::Picture(PictureRequest::Preview),
        );
        if let Some(load) = self.pending.iter_mut().find(|load| load.url == key) {
            load.viewer = Some(Arc::downgrade(url));
        }
        if let Some(cover) = self.cache.ready.get_mut(&key) {
            if !cover.previewing()
                && let Some(animation) = &mut cover.animation
            {
                animation.replay_if_finished(ui);
            }
            cover.viewer = Some(Arc::downgrade(url));
            match &cover.original {
                Original::Cached(full) => return Some(Ok(full.clone())),
                Original::Inline => return Some(Ok(Picture::new(cover.bitmap.clone()))),
                Original::Evicted => {}
            }
        }
        self.cache
            .failed
            .get(&key)
            .is_some_and(Failure::exhausted)
            .then_some(Err(()))
    }

    pub(crate) fn retry_picture(&mut self, ui: &mut Ui<'_>, url: &str) {
        self.cache.failed.remove(&format!("picture:{url}"));
        ui.request_repaint();
    }

    pub(crate) fn retain_pictures(&mut self, visible: impl Fn(&str) -> bool) {
        self.pending
            .retain(|load| load.url.strip_prefix("picture:").is_none_or(&visible));
    }

    #[cfg(test)]
    pub(crate) fn seed_picture(&mut self, url: &str, bitmap: Bitmap) {
        self.cache
            .finish(format!("picture:{url}"), bitmap.size().0, bitmap);
    }

    #[cfg(test)]
    pub(crate) fn seed_banner(&mut self, url: &str, bitmap: Bitmap) {
        self.cache
            .finish(format!("banner:{url}"), BANNER_WIDTH, bitmap);
    }

    fn load(&mut self, ui: &Ui<'_>, url: &str, width: u32, kind: Kind) -> Option<Bitmap> {
        if width == 0 {
            return None;
        }
        let url = image_source(url)?;
        let cache_key;
        let (key, width) = match kind {
            Kind::Thumbnail => (url, width.clamp(160, 480)),
            Kind::Emote => {
                cache_key = format!("emote:{url}");
                (cache_key.as_str(), width)
            }
            Kind::Avatar => {
                cache_key = format!("profile:{url}");
                (cache_key.as_str(), avatar_width(width))
            }
            Kind::Banner => {
                cache_key = format!("banner:{url}");
                (cache_key.as_str(), BANNER_WIDTH)
            }
            Kind::Sprite { .. } => {
                cache_key = format!("sprite:{url}");
                (cache_key.as_str(), width)
            }
            Kind::Picture(_) => {
                cache_key = format!("picture:{url}");
                (cache_key.as_str(), width)
            }
        };
        let mut fallback = None;
        if let Some(cover) = self.cache.ready.get_mut(key) {
            cover.last_used = self.cache.frame;
            if !cover.visible_in.contains(&ui.window()) {
                cover.visible_in.push(ui.window());
            }
            if let Some(animation) = &mut cover.animation {
                animation.window = ui.window();
                animation.visible = true;
            }
            match kind {
                Kind::Picture(request) => {
                    if matches!(request, PictureRequest::List)
                        || !matches!(cover.original, Original::Evicted)
                    {
                        return Some(cover.bitmap.clone());
                    }
                }
                _ if cover.width >= width
                    || (matches!(kind, Kind::Thumbnail) && width - cover.width < 8) =>
                {
                    return Some(cover.bitmap.clone());
                }
                _ => {}
            }
            fallback = Some(cover.bitmap.clone());
        }
        if let Some(load) = self.pending.iter_mut().find(|load| load.url == key) {
            load.window = ui.window();
            load.requested = self.cache.frame;
            return fallback;
        }
        if self.cache.cooling_down(key) || self.pending.len() >= PublicImageClient::MAX_IN_FLIGHT {
            return fallback;
        }

        let reserved = self.reserved_bytes();
        let bytes = match kind {
            Kind::Thumbnail => rgba_bytes(width),
            Kind::Avatar | Kind::Emote => (width * width * 4) as usize,
            Kind::Banner => (width * BANNER_MAX_HEIGHT * 4) as usize,
            Kind::Sprite { height } => (width * height * 4) as usize,
            Kind::Picture(_) => (PICTURE_TILE_EDGE * PICTURE_TILE_EDGE * 4) as usize,
        };
        if !self
            .cache
            .make_room(reserved + bytes, self.pending.len() + 1)
        {
            return fallback;
        }
        let client = Arc::clone(&self.client);
        let target = image_url(url, width, kind);
        let cached = self.encoded.get(&target);
        self.encoded
            .trim(MAX_BYTES - self.cache.bytes - reserved - bytes);
        let job = Job::new(ui, async move {
            let fetch = async {
                if matches!(kind, Kind::Sprite { .. }) {
                    client.fetch_sprite(&target).await
                } else if matches!(kind, Kind::Picture(_)) || target.ends_with(".gif") {
                    client.fetch_picture(&target).await
                } else {
                    client.fetch(&target).await
                }
            };
            load_image(&target, cached, fetch, width, kind).await
        });
        self.pending.push(Pending {
            window: ui.window(),
            requested: self.cache.frame,
            url: key.to_owned(),
            width,
            bytes,
            viewer: None,
            job,
        });
        fallback
    }

    fn reserved_bytes(&self) -> usize {
        self.pending.iter().map(|load| load.bytes).sum()
    }

    fn finish(
        &mut self,
        window: Window,
        key: String,
        width: u32,
        result: Result<Loaded, ApiError>,
        viewer: Option<Weak<str>>,
    ) {
        match result {
            Ok(image) => {
                self.cache.failed.remove(&key);
                let is_picture = key.starts_with("picture:");
                if let Some((target, data)) = image.original {
                    if is_picture || key.starts_with("sprite:") || image.next.is_some() {
                        self.encoded.insert_picture(target, data);
                    } else {
                        self.encoded.insert(target, data);
                    }
                }
                if let Some(next) = image.next {
                    self.cache.finish(key.clone(), width, image.bitmap);
                    if let Some(cover) = self.cache.ready.get_mut(&key) {
                        self.cache.animating = true;
                        cover.viewer = viewer;
                        cover.animation = Some(Box::new(animation::Animation::new(
                            window,
                            next,
                            self.cache.frame,
                        )));
                        if let Some(full) = image.full {
                            self.cache.full_bytes += full.bytes();
                            cover.original = Original::Cached(full);
                        }
                    }
                } else if is_picture {
                    self.cache
                        .finish_picture(key, image.bitmap, image.full, viewer);
                } else {
                    self.cache.finish(key, width, image.bitmap);
                }
            }
            Err(error) => self.cache.fail(key, error.is_transient()),
        }
        self.encoded
            .trim(MAX_BYTES.saturating_sub(self.cache.bytes + self.reserved_bytes()));
    }

    pub(crate) fn poll(&mut self) {
        self.cache.frame = Instant::now();
        if self.cache.animating {
            for cover in self.cache.ready.values_mut() {
                cover.advance(self.cache.frame);
            }
        }
        for index in (0..self.pending.len()).rev() {
            if let Some(result) = self.pending[index].job.poll() {
                let load = self.pending.swap_remove(index);
                self.finish(load.window, load.url, load.width, result, load.viewer);
            }
        }
    }

    pub(crate) fn finish_frame(&mut self, ui: &mut Ui<'_>) {
        let pending = self.pending.len();
        self.pending.retain(|load| {
            load.window != ui.window()
                || load.requested == self.cache.frame
                || !(load.url.starts_with("picture:")
                    || load.url.starts_with("sprite:")
                    || gif_url(&load.url)
                    || self.cache.failed.contains_key(&load.url))
        });
        if self.pending.len() < pending {
            ui.request_repaint();
        }
        if let Some(deadline) = self.cache.next_retry.take() {
            ui.request_repaint_after(deadline.saturating_duration_since(self.cache.frame));
        }
        self.cache.finish_window(ui.window(), Some(ui));
        if let Some(delay) = self.cache.trim_cold() {
            ui.request_repaint_after(delay);
        }
    }
}

async fn load_image(
    target: &str,
    cached: Option<Arc<[u8]>>,
    fetch: impl Future<Output = Result<Vec<u8>, ApiError>>,
    width: u32,
    kind: Kind,
) -> Result<Loaded, ApiError> {
    let downloaded = cached.is_none();
    let data = match cached {
        Some(data) => data,
        None => fetch.await?.into(),
    };
    let permit = DECODE
        .acquire()
        .await
        .map_err(|_| ApiError::InvalidResponse("图片解码器已关闭".into()))?;
    let (bitmap, full, next, data, permit) = tokio::task::spawn_blocking(move || {
        let (bitmap, full, next) = match kind {
            Kind::Picture(_) | Kind::Emote | Kind::Thumbnail if data.starts_with(b"GIF8") => {
                let frame = animation::decode(data.clone(), kind, width)?;
                (frame.bitmap, frame.full, frame.next)
            }
            Kind::Thumbnail => (decode(&data, width)?, None, None),
            Kind::Avatar | Kind::Emote => (decode_bounded(&data, width, width)?, None, None),
            Kind::Banner => (decode_bounded(&data, width, BANNER_MAX_HEIGHT)?, None, None),
            Kind::Sprite { height } => {
                let limit = u64::from(SPRITE_WIDTH * SPRITE_HEIGHT * 4);
                (decode_limited(&data, width, height, limit)?, None, None)
            }
            Kind::Picture(_) => {
                let (bitmap, full) = decode_picture(&data)?;
                (bitmap, full, None)
            }
        };
        // Keep decoded originals from piling up in completed jobs before the next UI frame.
        let large = full.as_ref().is_some_and(|picture| {
            picture.bytes() > HOT_PICTURE_BYTES / PublicImageClient::MAX_IN_FLIGHT
        });
        Some((bitmap, full, next, data, large.then_some(permit)))
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| ApiError::InvalidResponse("图片解码失败".into()))?;
    Ok(Loaded {
        bitmap,
        next,
        original: downloaded.then(|| (target.to_owned(), data)),
        full,
        _decode: permit,
    })
}

impl Cache {
    fn new() -> Self {
        Self {
            ready: HashMap::new(),
            failed: HashMap::new(),
            next_retry: None,
            animating: false,
            bytes: 0,
            full_bytes: 0,
            frame: Instant::now(),
        }
    }

    fn fail(&mut self, url: String, transient: bool) {
        let attempts = self.failed.remove(&url).and_then(|f| f.retry).unwrap_or(0);
        if self.failed.len() >= MAX_FAILURES
            && let Some((oldest, _)) = self.failed.iter().min_by_key(|(_, f)| f.until)
        {
            self.failed.remove(&oldest.clone());
        }
        let delay = RETRY_DELAYS.get(attempts).filter(|_| transient);
        self.failed.insert(
            url,
            Failure {
                until: self.frame + delay.copied().unwrap_or(RETRY_AFTER),
                retry: delay.map(|_| attempts + 1),
            },
        );
    }

    fn cooling_down(&mut self, url: &str) -> bool {
        let Some(failure) = self.failed.get(url) else {
            return false;
        };
        if failure.until <= self.frame {
            if failure.exhausted() {
                self.failed.remove(url);
            }
            return false;
        }
        if !failure.exhausted() {
            self.next_retry = Some(
                self.next_retry
                    .map_or(failure.until, |at| at.min(failure.until)),
            );
        }
        true
    }

    fn oldest(&self) -> Option<(&str, &Cover)> {
        self.ready
            .iter()
            .filter(|(_, cover)| {
                cover.last_used != self.frame && !cover.previewing() && cover.animation.is_none()
            })
            .min_by_key(|(_, cover)| (!cover.visible_in.is_empty(), cover.last_used))
            .map(|(key, cover)| (key.as_str(), cover))
    }

    fn evict(&mut self, key: String) {
        if let Some(old) = self.ready.remove(&key) {
            self.release(old);
        }
    }

    fn release(&mut self, cover: Cover) {
        self.bytes -= cover.bitmap.rgba().len();
        self.full_bytes -= cover.original_bytes();
    }

    fn finish_window(&mut self, window: Window, ui: Option<&Ui<'_>>) {
        self.animating = false;
        self.ready.retain(|_, cover| {
            if ui.is_none() || cover.last_used != self.frame {
                cover.visible_in.retain(|&w| w != window);
            }
            let Some(animation) = &mut cover.animation else {
                return true;
            };
            if animation.window != window {
                self.animating = true;
            } else if let Some(ui) = ui
                && animation.visible
            {
                animation.schedule(ui);
                self.animating = true;
            } else {
                self.bytes -= cover.bitmap.rgba().len();
                self.full_bytes -= cover.original_bytes();
                return false;
            }
            true
        });
        self.trim_originals();
    }

    fn trim_originals(&mut self) {
        while self.full_bytes > HOT_PICTURE_BYTES {
            let Some((_, oldest)) = self
                .ready
                .iter_mut()
                .filter(|(_, cover)| {
                    !cover.previewing()
                        && cover.animation.is_none()
                        && matches!(cover.original, Original::Cached(_))
                })
                .min_by_key(|(_, cover)| cover.last_used)
            else {
                break;
            };
            let Original::Cached(full) = &oldest.original else {
                break;
            };
            self.full_bytes -= full.bytes();
            oldest.original = Original::Evicted;
        }
    }

    fn trim_cold(&mut self) -> Option<Duration> {
        while self.bytes + self.full_bytes > WARM_BYTES {
            let (key, cover) = self.oldest()?;
            if !cover.visible_in.is_empty() {
                break;
            }
            if let Some(delay) = (cover.last_used + SCROLL_GRACE).checked_duration_since(self.frame)
            {
                return Some(delay);
            }
            self.evict(key.to_owned());
        }
        None
    }

    // Visible bitmaps may borrow L2 space, but scrolling past cold images should not flush L2.
    fn make_room(&mut self, bytes: usize, entries: usize) -> bool {
        loop {
            let fits = self.bytes + bytes <= MAX_BYTES && self.ready.len() + entries <= MAX_ENTRIES;
            if fits && self.bytes + bytes <= MAX_BYTES - ENCODED_RESERVE {
                return true;
            }
            let Some((key, cover)) = self.oldest() else {
                return fits;
            };
            if fits && !cover.visible_in.is_empty() {
                return true;
            }
            self.evict(key.to_owned());
        }
    }

    fn finish_picture(
        &mut self,
        key: String,
        tile: Bitmap,
        full: Option<Picture>,
        viewer: Option<Weak<str>>,
    ) {
        if full.is_none()
            || !self
                .ready
                .get(&key)
                .is_some_and(|cover| matches!(cover.original, Original::Evicted))
        {
            self.finish(key.clone(), tile.size().0, tile);
        }
        if let Some(full) = full
            && let Some(cover) = self.ready.get_mut(&key)
        {
            cover.last_used = self.frame;
            if viewer.is_some() {
                cover.viewer = viewer;
            }
            if full.bytes() > HOT_PICTURE_BYTES && !cover.previewing() {
                cover.original = Original::Evicted;
            } else {
                self.full_bytes += full.bytes();
                cover.original = Original::Cached(full);
                self.trim_originals();
            }
        }
    }

    fn finish(&mut self, url: String, width: u32, bitmap: Bitmap) {
        self.bytes += bitmap.rgba().len();
        let cover = Cover {
            bitmap,
            animation: None,
            original: Original::Inline,
            viewer: None,
            width,
            last_used: self.frame,
            visible_in: self
                .ready
                .get_mut(&url)
                .map(|old| std::mem::take(&mut old.visible_in))
                .unwrap_or_default(),
        };
        if let Some(old) = self.ready.insert(url, cover) {
            self.release(old);
        }
    }
}

fn avatar_width(width: u32) -> u32 {
    width.clamp(32, 256).next_multiple_of(16)
}

fn image_source(url: &str) -> Option<&str> {
    if url.len() > MAX_URL_LEN {
        return None;
    }
    url.split(['?', '#']).next().filter(|url| !url.is_empty())
}

fn gif_url(url: &str) -> bool {
    url.split(['@', '?', '#'])
        .next()
        .and_then(|path| path.rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("gif"))
}

fn image_url(url: &str, width: u32, kind: Kind) -> String {
    match kind {
        Kind::Thumbnail | Kind::Emote if gif_url(url) => scaled_gif(url, width),
        Kind::Thumbnail => thumbnail(url, width),
        Kind::Emote => scaled_png(url, width),
        Kind::Picture(_) | Kind::Sprite { .. } => url.to_owned(),
        Kind::Avatar => avatar_jpeg(url, width),
        Kind::Banner => banner_jpeg(url, width),
    }
}

fn storyboard_source(frame: VideoShotFrame<'_>) -> Option<(String, u32, u32)> {
    let url = original_image(image_source(frame.image)?);
    let (w, h) = (frame.sprite_width, frame.sprite_height);
    if w <= SPRITE_WIDTH && h <= SPRITE_HEIGHT {
        return Some((url, w, h));
    }
    let scale = (SPRITE_WIDTH as f64 / w as f64).min(SPRITE_HEIGHT as f64 / h as f64);
    let width = (w as f64 * scale).round() as u32;
    let height = (h as f64 * scale).round() as u32;
    if width < w.checked_div(frame.width)? || height < h.checked_div(frame.height)? {
        return None;
    }
    Some((sprite(&url, width, height), width, height))
}

fn rgba_bytes(width: u32) -> usize {
    (width * (width * 9 / 16) * 4) as usize
}

fn decode(bytes: &[u8], width: u32) -> Option<Bitmap> {
    widescreen_bitmap(decode_bounded(bytes, width, width * 9 / 16)?)
}

fn picture_decode_limits() -> Limits {
    let mut limits = Limits::default();
    if let Ok(info) = std::fs::read_to_string("/proc/meminfo")
        && let Some(available) = info
            .lines()
            .find_map(|line| line.strip_prefix("MemAvailable:"))
        && let Some(kib) = available
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
    {
        // Leave room for codec scratch buffers and pixel conversion alongside the output.
        limits.max_alloc = Some(kib.saturating_mul(1024) / 2);
    }
    limits
}

pub(crate) fn decode_picture(bytes: &[u8]) -> Option<(Bitmap, Option<Picture>)> {
    let format = image::guess_format(bytes).ok()?;
    let mut limits = picture_decode_limits();
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits.clone());
    let decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let rgba_bytes = u64::from(w).checked_mul(u64::from(h))?.checked_mul(4)?;
    limits.reserve(rgba_bytes.max(decoder.total_bytes())).ok()?;
    let original = decode_original(decoder)?;
    if w.max(h) <= PICTURE_TILE_EDGE {
        return Some((original, None));
    }
    let fitted = if w.max(h) > PICTURE_FIT_EDGE {
        Some(picture_thumbnail(&original, PICTURE_FIT_EDGE)?)
    } else {
        None
    };
    let tile = picture_thumbnail(fitted.as_ref().unwrap_or(&original), PICTURE_TILE_EDGE)?;
    Some((tile, Some(Picture { original, fitted })))
}

fn decode_original(decoder: impl ImageDecoder) -> Option<Bitmap> {
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    if !matches!(
        color,
        ColorType::Rgb8 | ColorType::Rgba8 | ColorType::L8 | ColorType::La8
    ) {
        let pixels = image::DynamicImage::from_decoder(decoder).ok()?;
        return Bitmap::from_rgba(w, h, pixels.into_rgba8().into_raw());
    }
    let count = (w as usize).checked_mul(h as usize)?;
    let len = std::alloc::Layout::array::<[u8; 4]>(count).ok()?.size();
    let mut pixels: Arc<[u8]> = std::iter::repeat_n(0, len).collect();
    let bytes = Arc::get_mut(&mut pixels)?;
    let channels = color.bytes_per_pixel() as usize;
    decoder.read_image(&mut bytes[..count * channels]).ok()?;
    if channels < 4 {
        // Expand backwards so unread source pixels stay intact.
        for i in (0..count).rev() {
            let rgba = match &bytes[i * channels..][..channels] {
                [r, g, b] => [*r, *g, *b, 255],
                [l, a] => [*l, *l, *l, *a],
                [l] => [*l, *l, *l, 255],
                _ => return None,
            };
            bytes[i * 4..][..4].copy_from_slice(&rgba);
        }
    }
    Bitmap::from_rgba(w, h, pixels)
}

fn picture_thumbnail(bitmap: &Bitmap, edge: u32) -> Option<Bitmap> {
    let (w, h) = bitmap.size();
    let pixels = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, bitmap.rgba())?;
    let scale = f64::from(edge) / f64::from(w.max(h));
    let scaled = |size| ((f64::from(size) * scale).round() as u32).max(1);
    let tile = image::imageops::thumbnail(&pixels, scaled(w), scaled(h));
    Bitmap::from_rgba(tile.width(), tile.height(), tile.into_raw())
}

fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    let format = image::guess_format(bytes).ok()?;
    match format {
        ImageFormat::Jpeg | ImageFormat::Png => {}
        // Extended WebP can contain frames with dimensions independent of the canvas.
        ImageFormat::WebP if matches!(bytes.get(12..16), Some(b"VP8 " | b"VP8L")) => {}
        _ => return None,
    }
    Some(format)
}

fn decode_bounded(bytes: &[u8], width: u32, height: u32) -> Option<Bitmap> {
    decode_limited(bytes, width, height, 2 * 1024 * 1024)
}

fn decode_limited(bytes: &[u8], width: u32, height: u32, max_bytes: u64) -> Option<Bitmap> {
    let format = image_format(bytes)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(max_bytes);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > max_bytes {
        return None;
    }
    decode_original(decoder)
}

// CPUI stretches bitmaps to the image bounds.
pub(crate) fn widescreen_bitmap(bitmap: Bitmap) -> Option<Bitmap> {
    let (w, h) = bitmap.size();
    let width = w.min((h * 16 + 4) / 9).max(1);
    let height = h.min((w * 9 + 8) / 16).max(1);
    if (width, height) == (w, h) || h == w * 9 / 16 {
        return Some(bitmap);
    }
    let left = (w - width) / 2;
    let top = (h - height) / 2;
    let stride = (width * 4) as usize;
    let mut cropped: Arc<[u8]> = std::iter::repeat_n(0, stride * height as usize).collect();
    for (row, dst) in (top..top + height).zip(Arc::get_mut(&mut cropped)?.chunks_exact_mut(stride))
    {
        let start = ((row * w + left) * 4) as usize;
        dst.copy_from_slice(&bitmap.rgba()[start..start + stride]);
    }
    Bitmap::from_rgba(width, height, cropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};

    fn moving_gif(width: u16, height: u16, repeat: gif::Repeat) -> anyhow::Result<Arc<[u8]>> {
        gif_bytes(width, height, repeat, &[0, 1])
    }

    fn gif_bytes(
        width: u16,
        height: u16,
        repeat: gif::Repeat,
        frames: &[u8],
    ) -> anyhow::Result<Arc<[u8]>> {
        let mut encoder = gif::Encoder::new(Vec::new(), width, height, &[255, 0, 0, 0, 0, 255])?;
        encoder.set_repeat(repeat)?;
        for &index in frames {
            encoder.write_frame(&gif::Frame {
                width,
                height,
                delay: 3,
                buffer: vec![index; usize::from(width) * usize::from(height)].into(),
                ..Default::default()
            })?;
        }
        Ok(encoder.into_inner()?.into())
    }

    async fn wait_for_color(covers: &mut Covers, key: &str, color: u32) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                covers.poll();
                let pixel = covers.cache.ready[key].bitmap.rgba();
                if u32::from_be_bytes([0, pixel[0], pixel[1], pixel[2]]) == color {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn comment_tile_and_preview_advance_together_and_release_offscreen() -> anyhow::Result<()>
    {
        const SRC: &str = "https://example.invalid/picture.gif";
        struct Gallery {
            covers: Covers,
            list: bool,
            viewer: Option<Arc<str>>,
        }
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.row().gap(0).children(|ui| {
                    if self.list {
                        self.covers.request_picture(ui, SRC);
                        if let Some(Ok(tile)) = self.covers.picture(SRC) {
                            ui.image(tile).size(40, 20);
                        }
                    }
                    if let Some(src) = &self.viewer
                        && let Some(Ok(image)) = self.covers.preview_picture(ui, src)
                    {
                        ui.image(&image.original).size(40, 20);
                    }
                });
                self.covers.finish_frame(ui);
            }
        }
        let mut app = Gallery {
            covers: Covers::new()?,
            list: true,
            viewer: None,
        };
        let bytes = moving_gif(400, 200, gif::Repeat::Infinite)?;
        app.covers.encoded.insert_picture(SRC.into(), bytes.clone());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 20., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.covers.pending.len(), 1);
        app.covers.pending[0].job.wait().await;
        app.covers.poll();
        ctx.frame(&mut screen, &mut app);
        app.viewer = Some(Arc::from(SRC));
        let key = format!("picture:{SRC}");
        for color in [0xff0000, 0x0000ff, 0xff0000] {
            wait_for_color(&mut app.covers, &key, color).await?;
            ctx.frame(&mut screen, &mut app);
            let pixels = &screen.snapshot().pixels;
            for x in [20, 60] {
                assert_eq!(pixels[10 * 80 + x] & 0xffffff, color);
            }
            assert!(app.covers.pending.is_empty());
            assert_eq!(app.covers.cache.bytes, 320 * 160 * 4);
            assert_eq!(app.covers.cache.full_bytes, 400 * 200 * 4);
            assert!(
                app.covers
                    .encoded
                    .get(SRC)
                    .is_some_and(|b| Arc::ptr_eq(&b, &bytes))
            );
        }
        app.list = false;
        ctx.frame(&mut screen, &mut app);
        app.covers.close_window(Window::named("other"));
        assert!(app.covers.cache.ready[&key].animation.is_some());
        app.viewer = None;
        ctx.frame(&mut screen, &mut app);
        assert!(app.covers.cache.ready.is_empty());
        assert_eq!(app.covers.cache.bytes + app.covers.cache.full_bytes, 0);
        assert!(app.covers.encoded.get(SRC).is_some());
        Ok(())
    }

    #[tokio::test]
    async fn preview_replays_a_finished_gif_without_a_second_download() -> anyhow::Result<()> {
        const SRC: &str = "https://example.invalid/once.gif";
        struct Gallery(Covers, Option<Arc<str>>);
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.request_picture(ui, SRC);
                if let Some(src) = &self.1 {
                    self.0.preview_picture(ui, src);
                }
                self.0.finish_frame(ui);
            }
        }
        let mut app = Gallery(Covers::new()?, None);
        let key = format!("picture:{SRC}");
        let bytes = moving_gif(20, 10, gif::Repeat::Finite(0))?;
        app.0.encoded.insert_picture(SRC.into(), bytes.clone());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 20., 1.)?;
        ctx.frame(&mut screen, &mut app);
        app.0.pending[0].job.wait().await;
        app.0.poll();
        ctx.frame(&mut screen, &mut app);
        wait_for_color(&mut app.0, &key, 0x0000ff).await?;
        app.0.encoded.trim(0);
        assert!(
            app.0
                .picture_gif(SRC)
                .is_some_and(|gif| Arc::ptr_eq(&gif, &bytes))
        );
        app.1 = Some(Arc::from(SRC));
        ctx.frame(&mut screen, &mut app);
        wait_for_color(&mut app.0, &key, 0xff0000).await?;
        assert!(app.0.pending.is_empty());
        app.0.close_window(Window::MAIN);
        assert!(app.0.cache.ready.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn only_visible_emotes_and_dynamic_photos_request_animation() -> anyhow::Result<()> {
        const URL: &str = "//i0.hdslb.com/bfs/anim.GIF@100w.png";
        struct Images(Covers, bool);
        impl cpui::App for Images {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let list = ui.list(5).fill().row_height(60).show(|ui, row| {
                    if (row == 0) == self.1 {
                        ui.row().h(60).children(|ui| {
                            self.0.emote(ui, URL, "[动图]", 20.);
                            self.0.dynamic_photo(ui, URL, 80., 45.);
                        });
                    } else {
                        ui.column().h(60).children(|_| ());
                    }
                });
                self.0.load_visible_gifs(ui, &list);
                self.0.finish_frame(ui);
            }
        }
        let mut app = Images(Covers::new()?, true);
        for (width, kind) in [(64, Kind::Emote), (160, Kind::Thumbnail)] {
            let src = image_url(URL, width, kind);
            assert_eq!(
                src,
                format!("https://i0.hdslb.com/bfs/anim.GIF@{width}w.gif")
            );
            app.0
                .encoded
                .insert_picture(src, moving_gif(32, 32, gif::Repeat::Infinite)?);
        }
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(200., 50., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.0.pending.len(), 2);
        for pending in &mut app.0.pending {
            pending.job.wait().await;
        }
        app.0.poll();
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.cache.ready.len(), 2);
        assert!(
            app.0
                .cache
                .ready
                .values()
                .all(|cover| cover.animation.is_some())
        );
        app.1 = false;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert!(app.0.pending.is_empty());
        assert!(app.0.cache.ready.is_empty());
        app.1 = true;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.0.pending.len(), 2);
        app.0.cache.frame += Duration::from_millis(1);
        app.1 = false;
        ctx.frame(&mut screen, &mut app);
        assert!(app.0.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn evicted_images_decode_again_without_downloading_or_reencoding() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let src = "//i0.hdslb.com/bfs/example.jpg";
        for (kind, format, height) in [
            (Kind::Thumbnail, ImageFormat::Jpeg, 90),
            (Kind::Picture(PictureRequest::List), ImageFormat::Png, 128),
        ] {
            let mut encoded = Cursor::new(Vec::new());
            DynamicImage::new_rgb8(160, height).write_to(&mut encoded, format)?;
            let bytes = encoded.into_inner();
            let target = image_url(src, 160, kind);
            let first = load_image(&target, None, async { Ok(bytes.clone()) }, 160, kind).await;
            covers.finish(Window::MAIN, src.into(), 160, first, None);
            let pixels = covers.cache.ready[src].bitmap.rgba().to_vec();
            covers.cache.frame += Duration::from_secs(1);
            assert!(covers.cache.make_room(MAX_BYTES, 1));
            assert!(covers.cache.ready.is_empty());
            let cached = covers.encoded.get(&target);
            assert_eq!(cached.as_deref(), Some(bytes.as_slice()));
            let hit = load_image(
                &target,
                cached,
                async { panic!("unexpected download") },
                160,
                kind,
            )
            .await;
            covers.finish(Window::MAIN, src.into(), 160, hit, None);
            assert_eq!(covers.cache.ready[src].bitmap.rgba(), pixels);
            assert_eq!(
                covers.encoded.get(&image_url(src, 320, kind)).is_some(),
                matches!(kind, Kind::Picture(_))
            );
        }
        covers.clear();
        assert!(covers.cache.ready.is_empty());
        assert!(
            covers
                .encoded
                .get(&image_url(src, 160, Kind::Thumbnail))
                .is_none()
        );
        Ok(())
    }

    const COMMENT_IMAGE: &str = "https://example.invalid/fixture.png";

    struct CommentGallery {
        comments: crate::comments::Comments,
        client: Arc<rigili_bilibili::Client>,
        covers: Covers,
        event: Option<crate::comments::Event>,
    }

    impl CommentGallery {
        fn new() -> anyhow::Result<Self> {
            let mut covers = Covers::new()?;
            let comments = crate::comments::Comments::fixture(&mut covers)?;
            let client = Arc::new(rigili_bilibili::Client::with_data_dir(None)?);
            client.set_cookies([("DedeUserID".into(), "42".into())]);
            Ok(Self {
                comments,
                client,
                covers,
                event: None,
            })
        }
    }

    impl cpui::App for CommentGallery {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.covers.cache.frame += SCROLL_GRACE * 2;
            ui.column().w(340).h_fill().children(|ui| {
                if let Some(event) =
                    self.comments
                        .ui(ui, &self.client, 7, &mut self.covers, Some(10), true)
                {
                    self.event = Some(event);
                }
            });
            self.covers.finish_frame(ui);
        }
    }

    #[tokio::test]
    async fn copying_a_preview_keeps_the_original_gif_after_cache_eviction() -> anyhow::Result<()> {
        let mut app = CommentGallery::new()?;
        let bytes = moving_gif(400, 200, gif::Repeat::Infinite)?;
        let key = format!("picture:{COMMENT_IMAGE}");
        app.covers.cache.evict(key.clone());
        app.covers
            .encoded
            .insert_picture(COMMENT_IMAGE.into(), bytes.clone());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(920., 720., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.covers.pending.len(), 1);
        app.covers.pending[0].job.wait().await;
        app.covers.poll();
        app.covers.encoded.trim(0);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "查看评论图片")?;
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(cpui::Shortcut::command('c'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.covers.pending.is_empty());
        app.covers.close_window(Window::MAIN);
        assert!(!app.covers.cache.ready.contains_key(&key));
        let Some(crate::comments::Event::CopyPicture {
            bitmap,
            gif: Some(gif),
        }) = app.event
        else {
            anyhow::bail!("missing GIF")
        };
        assert_eq!(bitmap.size(), (400, 200));
        assert!(Arc::ptr_eq(&gif, &bytes));
        Ok(())
    }

    #[tokio::test]
    async fn single_frame_gif_copy_reuses_only_resident_original_bytes() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let data = gif_bytes(10, 10, gif::Repeat::Infinite, &[0])?;
        let loaded = load_image(
            COMMENT_IMAGE,
            Some(data.clone()),
            async { panic!("unexpected download") },
            PICTURE_TILE_EDGE,
            Kind::Picture(PictureRequest::List),
        )
        .await;
        let key = format!("picture:{COMMENT_IMAGE}");
        covers.finish(Window::MAIN, key.clone(), PICTURE_TILE_EDGE, loaded, None);
        assert!(covers.cache.ready[&key].animation.is_none());
        covers
            .encoded
            .insert_picture(COMMENT_IMAGE.into(), data.clone());
        assert!(
            covers
                .picture_gif(COMMENT_IMAGE)
                .is_some_and(|gif| Arc::ptr_eq(&gif, &data))
        );
        covers.encoded.trim(0);
        assert!(covers.picture_gif(COMMENT_IMAGE).is_none());
        assert!(covers.pending.is_empty());
        Ok(())
    }

    #[test]
    fn opened_comment_picture_stays_cached_under_pressure() -> anyhow::Result<()> {
        let mut app = CommentGallery::new()?;
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(1750, 1000).write_to(&mut encoded, ImageFormat::Png)?;
        let (tile, full) = decode_picture(encoded.get_ref())
            .ok_or_else(|| anyhow::anyhow!("invalid comment picture"))?;
        let full = full.ok_or_else(|| anyhow::anyhow!("lost full resolution"))?;
        assert_eq!(full.for_display((512., 292.), 1.75).size(), (1024, 585));
        assert_eq!(full.for_display((1200., 680.), 1.).size(), (1750, 1000));
        let key = format!("picture:{COMMENT_IMAGE}");
        app.covers
            .cache
            .finish_picture(key.clone(), tile.clone(), Some(full.clone()), None);
        assert!(app.covers.cache.full_bytes > WARM_BYTES);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(920., 720., 1.)?;
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        for _ in 0..2 {
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "查看评论图片")?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
                assert!(app.covers.pending.is_empty());
                let cache = &app.covers.cache;
                assert!(cache.ready[&key].previewing());
                let cover = &cache.ready[&key];
                assert_eq!(cover.last_used, cache.frame);
                assert_eq!(cover.bitmap.rgba().as_ptr(), tile.rgba().as_ptr());
                assert!(matches!(&cover.original, Original::Cached(image)
                    if image.original.rgba().as_ptr() == full.original.rgba().as_ptr()));
                let nodes = ctx.accessibility().nodes;
                assert!(nodes.iter().any(|(_, n)| n.label() == Some("评论图片预览")));
                assert!(!nodes.iter().any(|(_, n)| n.value() == Some("加载中…")));
            }
            ctx.input.push_shortcut(cpui::Shortcut::new('b'));
            ctx.frame(&mut screen, &mut app);
            assert!(!app.covers.cache.ready[&key].previewing());
            assert!(
                app.covers
                    .picture(COMMENT_IMAGE)
                    .is_some_and(|image| image.is_ok())
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn picture_requests_join_in_flight_and_share_original_bytes() -> anyhow::Result<()> {
        const SRC: &str = "https://i0.hdslb.com/bfs/picture.jpg";
        struct Requests(Covers);
        impl cpui::App for Requests {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.request_picture(ui, SRC);
                self.0.preview_picture(ui, &Arc::from(SRC));
                self.0.request_picture(ui, SRC);
            }
        }
        let mut app = Requests(Covers::new()?);
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(481, 900).write_to(&mut bytes, ImageFormat::Jpeg)?;
        let bytes: Arc<[u8]> = bytes.into_inner().into();
        app.0.encoded.insert_picture(SRC.into(), bytes.clone());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 80., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pending.len(), 1);
        app.0.pending[0].job.wait().await;
        app.0.poll();
        let key = format!("picture:{SRC}");
        let cover = &app.0.cache.ready[&key];
        assert_eq!(cover.bitmap.size(), (171, 320));
        assert!(
            matches!(&cover.original, Original::Cached(image) if image.original.size() == (481, 900))
        );
        assert!(
            app.0
                .encoded
                .get(SRC)
                .is_some_and(|hit| Arc::ptr_eq(&hit, &bytes))
        );
        let tile = cover.bitmap.clone();
        assert!(app.0.picture_gif(SRC).is_none());
        ctx.frame(&mut screen, &mut app);
        assert!(app.0.pending.is_empty());
        app.0.cache.frame += Duration::from_millis(1);
        let large = Bitmap::from_rgba(2048, 2048, vec![0; HOT_PICTURE_BYTES])
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        app.0.cache.finish_picture(
            "other".into(),
            tile.clone(),
            Some(Picture::new(large)),
            None,
        );
        app.0.cache.trim_originals();
        assert!(matches!(
            app.0.cache.ready[&key].original,
            Original::Evicted
        ));
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.0.pending.len(), 1);
        assert!(app.0.picture(SRC).is_some_and(|image| image.is_ok()));
        app.0.pending[0].job.wait().await;
        app.0.poll();
        let restored = &app.0.cache.ready[&key];
        assert_eq!(restored.bitmap.rgba().as_ptr(), tile.rgba().as_ptr());
        assert!(
            matches!(&restored.original, Original::Cached(image) if image.original.size() == (481, 900))
        );
        Ok(())
    }

    #[test]
    fn comment_pictures_use_the_original_url_and_dimensions() -> anyhow::Result<()> {
        for ext in ["png", "jpg", "webp", "gif"] {
            let src = format!("https://i0.hdslb.com/bfs/picture.{ext}");
            for request in [PictureRequest::List, PictureRequest::Preview] {
                assert_eq!(image_url(&src, 320, Kind::Picture(request)), src);
            }
        }
        let frame = animation::decode(
            moving_gif(1400, 12, gif::Repeat::Infinite)?,
            Kind::Picture(PictureRequest::List),
            320,
        )
        .ok_or_else(|| anyhow::anyhow!("GIF rejected"))?;
        assert_eq!(frame.full.map(|p| p.original.size()), Some((1400, 12)));
        assert!(decode_picture(b"broken").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn large_picture_keeps_its_last_row_in_the_preview() -> anyhow::Result<()> {
        use image::{
            ImageEncoder,
            codecs::png::{CompressionType, FilterType, PngEncoder},
        };
        let (w, h) = (768, 16_385);
        let mut pixels = vec![0; w * h];
        pixels[w * h - 1] = 123;
        let mut png = Vec::new();
        PngEncoder::new_with_quality(
            &mut png,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(&pixels, w as u32, h as u32, ColorType::L8.into())?;
        assert!(png.len() > 8 * 1024 * 1024);
        let mut covers = Covers::new()?;
        let src: Arc<str> = Arc::from("https://example.invalid/long.png");
        let key = format!("picture:{src}");
        let loaded = load_image(
            &src,
            None,
            async { Ok(png) },
            PICTURE_TILE_EDGE,
            Kind::Picture(PictureRequest::Preview),
        )
        .await;
        covers.finish(
            Window::MAIN,
            key.clone(),
            PICTURE_TILE_EDGE,
            loaded,
            Some(Arc::downgrade(&src)),
        );
        let cover = covers
            .cache
            .ready
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("PNG rejected"))?;
        let Original::Cached(full) = &cover.original else {
            anyhow::bail!("lost original during preview")
        };
        assert_eq!(cover.bitmap.size(), (15, 320));
        assert_eq!(full.original.size(), (w as u32, h as u32));
        assert!(full.original.rgba().ends_with(&[123, 123, 123, 255]));
        drop(src);
        covers.cache.trim_originals();
        assert_eq!(covers.cache.full_bytes, 0);
        Ok(())
    }

    #[test]
    fn shared_rgba_decode_preserves_pixels_and_alpha() -> anyhow::Result<()> {
        use image::ImageEncoder;
        for (ty, pixels) in [
            (ColorType::L8, &[1, 7, 37, 255][..]),
            (ColorType::La8, &[5, 127, 42, 36, 10, 11, 83, 99][..]),
            (ColorType::Rgb8, &[3, 1, 4, 1, 5, 9, 2, 6, 5, 3, 5, 8][..]),
            (
                ColorType::Rgba8,
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15][..],
            ),
            (ColorType::L16, &[0, 0, 255, 255, 1, 1, 10, 10][..]),
        ] {
            let mut png = Vec::new();
            image::codecs::png::PngEncoder::new(&mut png).write_image(pixels, 2, 2, ty.into())?;
            let (bitmap, full) =
                decode_picture(&png).ok_or_else(|| anyhow::anyhow!("failed to decode {ty:?}"))?;
            assert!(full.is_none());
            assert_eq!(
                bitmap.rgba(),
                image::load_from_memory(&png)?.to_rgba8().as_raw()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn oversize_picture_is_only_resident_while_previewing() -> anyhow::Result<()> {
        use image::{
            ImageEncoder,
            codecs::png::{CompressionType, FilterType, PngEncoder},
        };
        const SRC: &str = "https://example.invalid/picture.png";
        struct Gallery {
            covers: Covers,
            viewer: Option<Arc<str>>,
        }
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.covers.request_picture(ui, SRC);
                if let Some(viewer) = &self.viewer {
                    self.covers.preview_picture(ui, viewer);
                }
                self.covers.finish_frame(ui);
            }
        }
        let mut app = Gallery {
            covers: Covers::new()?,
            viewer: None,
        };
        let mut png = Vec::new();
        PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter)
            .write_image(
                &vec![0; 2048 * 2048 * 4],
                2048,
                2048,
                ColorType::Rgba8.into(),
            )?;
        let source: Arc<[u8]> = png.into();
        app.covers
            .encoded
            .insert_picture(SRC.into(), source.clone());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 80., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.covers.pending.len(), 1);
        app.covers.pending[0].job.wait().await;
        app.covers.poll();
        let key = format!("picture:{SRC}");
        let tile = app.covers.cache.ready[&key].bitmap.clone();
        assert_eq!(app.covers.cache.bytes, 320 * 320 * 4);
        assert_eq!(app.covers.cache.full_bytes, 0);
        assert!(matches!(
            app.covers.cache.ready[&key].original,
            Original::Evicted
        ));
        app.viewer = Some(Arc::from(SRC));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.covers.pending.len(), 1);
        assert!(app.covers.picture(SRC).is_some_and(|tile| tile.is_ok()));
        app.covers.pending[0].job.wait().await;
        app.covers.poll();
        ctx.frame(&mut screen, &mut app);
        assert!(app.covers.pending.is_empty());
        assert_eq!(app.covers.cache.full_bytes, (2048 * 2048 + 1024 * 1024) * 4);
        assert!(matches!(&app.covers.cache.ready[&key].original,
            Original::Cached(full) if full.original.size() == (2048, 2048)));
        app.viewer = None;
        app.covers.close_window(Window::MAIN);
        assert_eq!(app.covers.cache.full_bytes, 0);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.covers.cache.full_bytes, 0);
        assert_eq!(
            app.covers.cache.ready[&key].bitmap.rgba().as_ptr(),
            tile.rgba().as_ptr()
        );
        assert!(
            app.covers
                .encoded
                .get(SRC)
                .is_some_and(|bytes| Arc::ptr_eq(&bytes, &source))
        );
        Ok(())
    }

    #[tokio::test]
    async fn visible_images_wake_for_retry_and_share_the_preview_request() -> anyhow::Result<()> {
        struct Gallery {
            covers: Covers,
            visible: bool,
        }
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if self.visible {
                    self.covers.get(ui, COMMENT_IMAGE, 160);
                    self.covers.request_picture(ui, COMMENT_IMAGE);
                    let preview = self.covers.preview_picture(ui, &Arc::from(COMMENT_IMAGE));
                    assert!(preview.is_none_or(|result| result.is_ok()));
                }
                self.covers.finish_frame(ui);
            }
        }

        let mut app = Gallery {
            covers: Covers::new()?,
            visible: true,
        };
        for (key, kind) in [
            (COMMENT_IMAGE.to_owned(), Kind::Thumbnail),
            (
                format!("picture:{COMMENT_IMAGE}"),
                Kind::Picture(PictureRequest::List),
            ),
        ] {
            let status = ApiError::Status(503_u16.try_into()?);
            let result = load_image(COMMENT_IMAGE, None, async { Err(status) }, 160, kind).await;
            app.covers.finish(Window::MAIN, key, 160, result, None);
        }
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(160, 90).write_to(&mut bytes, ImageFormat::Png)?;
        let bytes: Arc<[u8]> = bytes.into_inner().into();
        app.covers.encoded.insert(
            image_url(COMMENT_IMAGE, 160, Kind::Thumbnail),
            bytes.clone(),
        );
        app.covers
            .encoded
            .insert_picture(COMMENT_IMAGE.into(), bytes);

        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 80., 1.)?;
        let now = app.covers.cache.frame;
        ctx.input.time = Some(now);
        let output = ctx.frame(&mut screen, &mut app);
        assert_eq!(output.wake, Some(now + RETRY_DELAYS[0]));
        assert!(app.covers.picture(COMMENT_IMAGE).is_none());
        assert!(app.covers.pending.is_empty());

        app.visible = false;
        assert!(ctx.frame(&mut screen, &mut app).wake.is_none());
        app.covers.cache.frame += RETRY_DELAYS[0];
        ctx.frame(&mut screen, &mut app);
        assert!(app.covers.pending.is_empty());

        app.visible = true;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.covers.pending.len(), 2);
        for pending in &mut app.covers.pending {
            pending.job.wait().await;
        }
        app.covers.poll();
        assert!(app.covers.cache.failed.is_empty());
        assert!(
            app.covers
                .picture(COMMENT_IMAGE)
                .is_some_and(|tile| tile.is_ok())
        );
        assert!(app.covers.peek_thumbnail(COMMENT_IMAGE).is_some());
        Ok(())
    }

    #[test]
    fn repeated_image_failures_stop_waking_and_allow_manual_retry() -> anyhow::Result<()> {
        struct Preview(Covers);
        impl cpui::App for Preview {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if self.0.cache.failed.is_empty() {
                    return;
                }
                let image = self.0.preview_picture(ui, &Arc::from(COMMENT_IMAGE));
                assert!(image.is_some_and(|result| result.is_err()));
                self.0.retry_picture(ui, COMMENT_IMAGE);
            }
        }

        let mut covers = Covers::new()?;
        let key = format!("picture:{COMMENT_IMAGE}");
        for delay in RETRY_DELAYS {
            covers.cache.fail(key.clone(), true);
            assert!(covers.picture(COMMENT_IMAGE).is_none());
            assert!(covers.cache.cooling_down(&key));
            covers.cache.frame += delay;
            assert_eq!(covers.cache.next_retry.take(), Some(covers.cache.frame));
            assert!(!covers.cache.cooling_down(&key));
        }
        covers.cache.fail(key.clone(), true);
        assert!(
            covers
                .picture(COMMENT_IMAGE)
                .is_some_and(|tile| tile.is_err())
        );
        assert!(covers.cache.cooling_down(&key));
        assert!(covers.cache.next_retry.is_none());
        let mut app = Preview(covers);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(80., 80., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.0.cache.failed.contains_key(&key));
        Ok(())
    }

    #[tokio::test]
    async fn failed_decodes_never_enter_either_tier() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let result = load_image("bad", None, async { Ok(vec![0; 12]) }, 160, Kind::Thumbnail).await;
        covers.finish(Window::MAIN, "bad".into(), 160, result, None);
        assert!(covers.cache.ready.is_empty());
        assert!(covers.encoded.get("bad").is_none());
        assert!(covers.cache.cooling_down("bad"));
        assert!(covers.cache.failed["bad"].exhausted());
        assert!(covers.cache.next_retry.is_none());
        Ok(())
    }

    #[test]
    fn fast_scrolling_preserves_encoded_space_but_visible_bitmaps_can_borrow_it()
    -> anyhow::Result<()> {
        let mut cache = Cache::new();
        let bitmap = Bitmap::from_rgba(512, 512, vec![0; 1024 * 1024])
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        for id in 0..16 {
            assert!(cache.make_room(1024 * 1024, 1));
            cache.finish(id.to_string(), 512, bitmap.clone());
        }
        assert_eq!(cache.bytes, MAX_BYTES);
        assert!(!cache.make_room(1, 1));
        cache.frame += Duration::from_millis(16);
        assert!(cache.make_room(1024 * 1024, 1));
        assert_eq!(cache.bytes + 1024 * 1024 + ENCODED_RESERVE, MAX_BYTES);
        Ok(())
    }

    #[test]
    fn player_frames_keep_idle_home_covers_until_they_leave_the_viewport() -> anyhow::Result<()> {
        struct Gallery {
            covers: Covers,
            shown: std::ops::Range<usize>,
        }
        impl cpui::App for Gallery {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.covers.cache.frame += SCROLL_GRACE * 2;
                for i in self.shown.clone() {
                    assert!(self.covers.get(ui, &i.to_string(), 363).is_some());
                }
                self.covers.finish_frame(ui);
            }
        }
        let mut covers = Covers::new()?;
        let bitmap = Bitmap::from_rgba(363, 204, vec![255; rgba_bytes(363)])
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        for i in 0..30 {
            covers.seed_thumbnail(&i.to_string(), bitmap.clone());
        }
        let mut app = Gallery {
            covers,
            shown: 0..30,
        };
        let player = Window::named("player");
        let mut home = cpui::Context::new(crate::theme());
        home.set_windows(Window::MAIN, &[Window::MAIN, player]);
        let mut other = cpui::Context::new(crate::theme());
        other.set_windows(player, &[Window::MAIN, player]);
        let mut screen = cpui::Offscreen::new(80., 40., 1.)?;
        home.frame(&mut screen, &mut app);
        app.shown = 28..30;
        other.frame(&mut screen, &mut app);
        let larger = Bitmap::from_rgba(400, 225, vec![255; rgba_bytes(400)])
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        app.covers.seed_thumbnail("28", larger);
        app.shown = 29..30;
        other.frame(&mut screen, &mut app);
        assert_eq!(app.covers.cache.ready.len(), 30);
        assert!(app.covers.cache.make_room(5 * 1024 * 1024, 1));
        assert_eq!(app.covers.cache.ready.len(), 30);

        app.shown = 0..24;
        home.frame(&mut screen, &mut app);
        assert_eq!(app.covers.cache.ready.len(), 25);
        assert!(app.covers.peek_thumbnail("29").is_some());
        app.covers.close_window(player);
        home.frame(&mut screen, &mut app);
        assert_eq!(app.covers.cache.ready.len(), 24);
        assert!(app.covers.peek_thumbnail("29").is_none());
        app.covers.cache.frame += SCROLL_GRACE;
        assert!(app.covers.cache.make_room(MAX_BYTES - WARM_BYTES, 1));
        assert!(app.covers.cache.bytes <= WARM_BYTES);
        Ok(())
    }

    #[test]
    fn cold_bitmaps_expire_after_scrolling_while_visible_ones_stay() -> anyhow::Result<()> {
        let mut cache = Cache::new();
        let bitmap = Bitmap::from_rgba(480, 270, vec![0; rgba_bytes(480)])
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        for id in 0..24 {
            cache.finish(id.to_string(), 480, bitmap.clone());
        }
        assert!(cache.bytes > WARM_BYTES);
        assert_eq!(cache.trim_cold(), None);
        cache.frame += SCROLL_GRACE / 2;
        assert_eq!(cache.trim_cold(), Some(SCROLL_GRACE / 2));
        cache.frame += SCROLL_GRACE;
        let now = cache.frame;
        for id in 0..14 {
            cache
                .ready
                .get_mut(&id.to_string())
                .expect("cover")
                .last_used = now;
        }
        assert_eq!(cache.trim_cold(), None);
        assert_eq!(cache.ready.len(), 14);
        assert_eq!(cache.bytes, rgba_bytes(480) * 14);
        cache.frame += SCROLL_GRACE * 2;
        assert_eq!(cache.trim_cold(), None);
        assert!(cache.bytes <= WARM_BYTES);
        Ok(())
    }

    #[test]
    fn storyboard_scales_the_whole_grid_within_the_decode_budget() {
        let mut shots = rigili_bilibili::VideoShot {
            columns: 10,
            rows: 10,
            frame_width: 480,
            frame_height: 270,
            image: vec!["//bimp.hdslb.com/videoshotpvhdboss/a.jpg".into()],
            index: vec![0.],
        };
        let source =
            |shots: &rigili_bilibili::VideoShot| shots.frame_at(0.).and_then(storyboard_source);
        assert_eq!(
            source(&shots),
            Some((
                "https://bimp.hdslb.com/videoshotpvhdboss/a.jpg@1600w_900h.webp".into(),
                1600,
                900
            ))
        );
        shots.frame_width = 90;
        shots.frame_height = 160;
        assert_eq!(
            source(&shots),
            Some((
                "https://bimp.hdslb.com/videoshotpvhdboss/a.jpg@540w_960h.webp".into(),
                540,
                960
            ))
        );
        shots.frame_width = 160;
        shots.frame_height = 90;
        assert_eq!(
            source(&shots),
            Some((
                "https://bimp.hdslb.com/videoshotpvhdboss/a.jpg".into(),
                1600,
                900
            ))
        );
        shots.columns = u32::MAX / 160;
        assert!(source(&shots).is_none());
    }

    #[tokio::test]
    async fn storyboard_decodes_from_cache_above_the_thumbnail_limit() -> anyhow::Result<()> {
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(1600, 900).write_to(&mut encoded, ImageFormat::WebP)?;
        let bytes: Arc<[u8]> = encoded.into_inner().into();
        assert!(decode_bounded(&bytes, 1600, 900).is_none());
        let sheet = load_image(
            "sprite",
            Some(bytes),
            async { panic!("unexpected download") },
            1600,
            Kind::Sprite { height: 900 },
        )
        .await;
        assert_eq!(sheet?.bitmap.size(), (1600, 900));
        Ok(())
    }

    #[test]
    fn space_banner_keeps_its_aspect_ratio_until_layout() -> anyhow::Result<()> {
        let photo = DynamicImage::new_rgb8(1280, 192);
        let mut bytes = Cursor::new(Vec::new());
        photo.write_to(&mut bytes, ImageFormat::Jpeg)?;
        let bitmap = decode_bounded(bytes.get_ref(), BANNER_WIDTH, BANNER_MAX_HEIGHT)
            .ok_or_else(|| anyhow::anyhow!("banner rejected"))?;
        assert_eq!(bitmap.size(), (1280, 192));
        assert!(decode_bounded(bytes.get_ref(), BANNER_WIDTH, 191).is_none());
        Ok(())
    }

    #[test]
    fn avatars_are_sized_independently_of_video_covers() {
        assert_eq!(avatar_width(1), 32);
        assert_eq!(avatar_width(49), 64);
        assert_eq!(avatar_width(64), 64);
        assert_eq!(avatar_width(125), 128);
        assert_eq!(avatar_width(u32::MAX), 256);
    }

    #[test]
    fn overscan_reads_cached_thumbnails_without_marking_them_visible() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let last_used = covers.cache.frame;
        let bitmap = Bitmap::from_rgba(200, 112, vec![0; rgba_bytes(200)])
            .ok_or_else(|| anyhow::anyhow!("invalid test cover"))?;
        covers.seed_thumbnail("image", bitmap);
        covers.cache.frame += SCROLL_GRACE;
        assert_eq!(
            covers.peek_thumbnail("image?q=xyz#test").map(|b| b.size()),
            Some((200, 112))
        );
        assert!(covers.peek_thumbnail("missing").is_none());
        assert_eq!(covers.cache.ready["image"].last_used, last_used);
        assert!(covers.pending.is_empty());
        Ok(())
    }

    #[test]
    fn native_thumbnail_size_survives_rounding_and_small_resizes() -> anyhow::Result<()> {
        struct Thumbnails(Covers);
        impl cpui::App for Thumbnails {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                for width in [221, 224, 220] {
                    let cover = self.0.get(ui, "image", width);
                    assert_eq!(cover.map(|b| b.size()), Some((221, 124)));
                    assert!(self.0.pending.is_empty());
                }
            }
        }

        let mut covers = Covers::new()?;
        let pixels = vec![0; rgba_bytes(221)];
        let bitmap = Bitmap::from_rgba(221, 124, pixels).and_then(widescreen_bitmap);
        covers.cache.finish(
            "image".into(),
            221,
            bitmap.ok_or_else(|| anyhow::anyhow!("invalid image"))?,
        );
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(320., 180., 1.)?;
        ctx.frame(&mut screen, &mut Thumbnails(covers));
        Ok(())
    }

    #[test]
    fn decodes_straight_rgba_and_rejects_oversized_images() -> anyhow::Result<()> {
        let pixel = [200, 100, 25, 64];
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(161, 1, Rgba(pixel)));
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Png)?;
        let bytes = encoded.into_inner();
        assert!(decode(&bytes, 160).is_none());
        assert!(decode(b"not an image", 320).is_none());
        let bitmap = decode(&bytes, 320).ok_or_else(|| anyhow::anyhow!("PNG rejected"))?;
        assert_eq!(bitmap.size(), (2, 1));
        let avatar =
            decode_bounded(&bytes, 320, 320).ok_or_else(|| anyhow::anyhow!("avatar rejected"))?;
        assert_eq!(avatar.size(), (161, 1));
        assert_eq!(&bitmap.rgba()[..4], &pixel);
        Ok(())
    }

    #[test]
    fn square_profiles_do_not_reuse_widescreen_thumbnails() -> anyhow::Result<()> {
        struct Profiles(Covers);
        impl cpui::App for Profiles {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                assert_eq!(self.0.get(ui, "same", 160).map(|b| b.size()), Some((16, 9)));
                assert_eq!(
                    self.0.profile(ui, "same", 160.).map(|b| b.size()),
                    Some((16, 16))
                );
            }
        }
        let mut covers = Covers::new()?;
        for (key, h) in [("same", 9), ("profile:same", 16)] {
            covers.cache.finish(
                key.into(),
                160,
                Bitmap::from_rgba(16, h, vec![0; 16 * h as usize * 4])
                    .ok_or_else(|| anyhow::anyhow!("invalid image"))?,
            );
        }
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut screen = cpui::Offscreen::new(80., 80., 1.)?;
        ctx.frame(&mut screen, &mut Profiles(covers));
        Ok(())
    }

    #[test]
    fn profile_and_rail_share_one_decodable_square_jpeg() -> anyhow::Result<()> {
        let url = "//i0.hdslb.com/bfs/face/avatar.png";
        assert_eq!(
            image_url(url, 160, Kind::Avatar),
            "https://i0.hdslb.com/bfs/face/avatar.png@160w_160h_1c.jpg"
        );
        let mut jpeg = Cursor::new(Vec::new());
        image::RgbImage::from_pixel(160, 160, image::Rgb([0, 255, 0]))
            .write_to(&mut jpeg, ImageFormat::Jpeg)?;
        let bitmap = decode_bounded(jpeg.get_ref(), 160, 160)
            .ok_or_else(|| anyhow::anyhow!("square JPEG rejected"))?;

        let client = rigili_bilibili::Client::with_data_dir(None)?;
        client.set_cookies([("DedeUserID".into(), "42".into())]);
        let mut app = crate::Desktop::with_state(client, Default::default(), Default::default())?;
        app.navigation.mine = crate::mine::Mine::fixture_with_face(42, url)?;
        app.later = crate::watch_later::WatchLater::fixture(42);
        app.browse(crate::Feed::Offline);
        app.covers.seed_avatar(url, bitmap);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(960., 640., 1.75)?;
        ctx.frame(&mut screen, &mut app);
        let screen = screen.snapshot();
        let rail = (crate::navigation::rail_width(960.) * 1.75) as usize;
        let mut green = [0; 2];
        for row in screen.pixels.chunks_exact(screen.width as usize) {
            for (x, pixel) in row.iter().enumerate() {
                let [_, r, g, b] = pixel.to_be_bytes();
                if r < 8 && g > 247 && b < 8 {
                    green[usize::from(x >= rail)] += 1;
                }
            }
        }
        assert!(green[0] > 2000 && green[1] > 8000, "{green:?}");
        assert!(app.covers.pending.is_empty());
        Ok(())
    }

    #[test]
    fn reserves_pending_bytes_without_evicting_this_frame() -> anyhow::Result<()> {
        let mut cache = Cache::new();
        let bitmap = Bitmap::from_rgba(1, 1, [0; 4].to_vec())
            .ok_or_else(|| anyhow::anyhow!("invalid image"))?;
        cache.finish("old".into(), 160, bitmap.clone());
        cache.frame += Duration::from_millis(1);
        cache.finish("new".into(), 160, bitmap);
        assert!(cache.make_room(MAX_BYTES - 4, 1));
        assert!(!cache.ready.contains_key("old"));
        assert!(!cache.make_room(MAX_BYTES, 1));
        assert_eq!(cache.bytes, 4);
        Ok(())
    }

    #[test]
    fn failures_expire_and_are_bounded() {
        let mut cache = Cache::new();
        for id in 0..=MAX_FAILURES {
            cache.fail(id.to_string(), false);
        }
        assert_eq!(cache.failed.len(), MAX_FAILURES);
        let last = MAX_FAILURES.to_string();
        assert!(cache.cooling_down(&last));
        cache.frame += RETRY_AFTER;
        assert!(!cache.cooling_down(&last));
    }
}

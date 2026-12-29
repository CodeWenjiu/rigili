use std::{
    collections::HashMap,
    io::Cursor,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{Bitmap, Ui};
use image::{ImageFormat, ImageReader, Limits};
use rigili_bilibili::{PublicImageClient, avatar_jpeg, banner_jpeg, scaled_png, thumbnail};
use tokio::sync::Semaphore;

use crate::{
    Job,
    image_cache::{ENCODED_BUDGET, EncodedCache},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const WARM_BYTES: usize = 6 * 1024 * 1024;
const SCROLL_GRACE: Duration = Duration::from_secs(1);
const MAX_ENTRIES: usize = 96;
const MAX_FAILURES: usize = 128;
const RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_URL_LEN: usize = 2048;
static DECODE: Semaphore = Semaphore::const_new(1);

const BANNER_WIDTH: u32 = 1280;
const BANNER_MAX_HEIGHT: u32 = 400;

#[derive(Clone, Copy)]
enum Kind {
    Thumbnail,
    Emote,
    Avatar,
    Banner,
    Picture(u32),
}

pub(crate) struct Covers {
    client: Arc<PublicImageClient>,
    pending: Vec<Pending>,
    cache: Cache,
    encoded: EncodedCache,
}

struct Pending {
    url: String,
    width: u32,
    bytes: usize,
    job: Job<Option<Loaded>>,
}

struct Loaded {
    bitmap: Bitmap,
    original: Option<(String, Arc<[u8]>)>,
}

struct Cache {
    ready: HashMap<String, Cover>,
    failed: HashMap<String, Instant>,
    bytes: usize,
    frame: Instant,
}

struct Cover {
    bitmap: Bitmap,
    width: u32,
    last_used: Instant,
}

impl Covers {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            client: Arc::new(PublicImageClient::new()?),
            pending: Vec::new(),
            cache: Cache::new(),
            encoded: EncodedCache::default(),
        })
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.cache = Cache::new();
        self.encoded = EncodedCache::default();
    }

    #[cfg(test)]
    pub(crate) fn seed_avatar(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(
            format!("profile:{url}"),
            bitmap.size().0,
            Some(bitmap),
            Instant::now(),
        );
    }

    pub(crate) fn get(&mut self, ui: &Ui<'_>, url: &str, width: u32) -> Option<Bitmap> {
        self.load(ui, url, width, Kind::Thumbnail)
    }

    #[cfg(test)]
    pub(crate) fn seed_emote(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(
            format!("emote:{url}"),
            bitmap.size().0,
            Some(bitmap),
            Instant::now(),
        );
    }

    pub(crate) fn emote(&mut self, ui: &Ui<'_>, url: &str) -> Option<Bitmap> {
        self.load(ui, url, 64, Kind::Emote)
    }

    pub(crate) fn profile(&mut self, ui: &Ui<'_>, url: &str, size: f32) -> Option<Bitmap> {
        let pixels = (size * ui.scale_factor() * ui.subtree_scale()).ceil() as u32;
        self.load(ui, url, pixels, Kind::Avatar)
    }

    pub(crate) fn banner(&mut self, ui: &Ui<'_>, url: &str) -> Option<Bitmap> {
        self.load(ui, url, BANNER_WIDTH, Kind::Banner)
    }

    pub(crate) fn picture(&self, url: &str) -> Option<Result<&Bitmap, ()>> {
        let key = format!("picture:{url}");
        if let Some(cover) = self.cache.ready.get(&key) {
            return Some(Ok(&cover.bitmap));
        }
        self.cache.failed.contains_key(&key).then_some(Err(()))
    }

    pub(crate) fn request_picture(&mut self, ui: &Ui<'_>, url: &str, width: u32, edge: u32) {
        self.load(ui, url, width, Kind::Picture(edge));
    }

    pub(crate) fn retain_pictures(&mut self, visible: impl Fn(&str) -> bool) {
        self.pending
            .retain(|load| load.url.strip_prefix("picture:").is_none_or(&visible));
    }

    #[cfg(test)]
    pub(crate) fn seed_picture(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(
            format!("picture:{url}"),
            bitmap.size().0,
            Some(bitmap),
            Instant::now(),
        );
    }

    #[cfg(test)]
    pub(crate) fn seed_banner(&mut self, url: &str, bitmap: Bitmap) {
        self.cache.finish(
            format!("banner:{url}"),
            BANNER_WIDTH,
            Some(bitmap),
            Instant::now(),
        );
    }

    fn load(&mut self, ui: &Ui<'_>, url: &str, width: u32, kind: Kind) -> Option<Bitmap> {
        if width == 0 || url.len() > MAX_URL_LEN {
            return None;
        }
        let url = url.split(['?', '#']).next()?;
        if url.is_empty() {
            return None;
        }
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
            Kind::Picture(_) => {
                cache_key = format!("picture:{url}");
                (cache_key.as_str(), width)
            }
        };
        let mut fallback = None;
        if let Some(cover) = self.cache.ready.get_mut(key) {
            cover.last_used = self.cache.frame;
            if cover.width >= width || (matches!(kind, Kind::Thumbnail) && width - cover.width < 8)
            {
                return Some(cover.bitmap.clone());
            }
            fallback = Some(cover.bitmap.clone());
        }
        if self.pending.len() >= PublicImageClient::MAX_IN_FLIGHT
            || self.pending.iter().any(|load| load.url == key)
            || self.cache.cooling_down(key, Instant::now())
        {
            return fallback;
        }

        let reserved = self.reserved_bytes();
        let bytes = match kind {
            Kind::Thumbnail => rgba_bytes(width),
            Kind::Avatar | Kind::Emote => (width * width * 4) as usize,
            Kind::Banner => (width * BANNER_MAX_HEIGHT * 4) as usize,
            Kind::Picture(edge) => (edge * edge * 4) as usize,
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
            load_image(&target, cached, client.fetch(&target), width, kind).await
        });
        self.pending.push(Pending {
            url: key.to_owned(),
            width,
            bytes,
            job,
        });
        fallback
    }

    fn reserved_bytes(&self) -> usize {
        self.pending.iter().map(|load| load.bytes).sum()
    }

    fn finish(&mut self, key: String, width: u32, result: Option<Loaded>) {
        let bitmap = result.map(|image| {
            if let Some((target, data)) = image.original {
                self.encoded.insert(target, data);
            }
            image.bitmap
        });
        self.cache.finish(key, width, bitmap, self.cache.frame);
        self.encoded
            .trim(MAX_BYTES.saturating_sub(self.cache.bytes + self.reserved_bytes()));
    }

    pub(crate) fn poll(&mut self) {
        self.cache.frame = Instant::now();
        for index in (0..self.pending.len()).rev() {
            if let Some(result) = self.pending[index].job.poll() {
                let load = self.pending.swap_remove(index);
                self.finish(load.url, load.width, result);
            }
        }
    }

    pub(crate) fn finish_frame(&mut self, ui: &mut Ui<'_>) {
        if let Some(delay) = self.cache.trim_cold() {
            ui.request_repaint_after(delay);
        }
    }
}

async fn load_image(
    target: &str,
    cached: Option<Arc<[u8]>>,
    fetch: impl Future<Output = Result<Vec<u8>, rigili_bilibili::ApiError>>,
    width: u32,
    kind: Kind,
) -> Option<Loaded> {
    let downloaded = cached.is_none();
    let data = match cached {
        Some(data) => data,
        None => fetch.await.ok()?.into(),
    };
    let permit = DECODE.acquire().await.ok()?;
    let (bitmap, data) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let bitmap = match kind {
            Kind::Thumbnail => decode(&data, width),
            Kind::Avatar | Kind::Emote => decode_bounded(&data, width, width),
            Kind::Banner => decode_bounded(&data, width, BANNER_MAX_HEIGHT),
            Kind::Picture(edge) => decode_picture(&data, edge),
        }?;
        Some((bitmap, data))
    })
    .await
    .ok()??;
    Some(Loaded {
        bitmap,
        original: downloaded.then(|| (target.to_owned(), data)),
    })
}

impl Cache {
    fn new() -> Self {
        Self {
            ready: HashMap::new(),
            failed: HashMap::new(),
            bytes: 0,
            frame: Instant::now(),
        }
    }

    fn cooling_down(&mut self, url: &str, now: Instant) -> bool {
        if let Some(&until) = self.failed.get(url) {
            if until > now {
                return true;
            }
            self.failed.remove(url);
        }
        false
    }

    fn oldest(&self) -> Option<(&str, Instant)> {
        self.ready
            .iter()
            .min_by_key(|(_, cover)| cover.last_used)
            .map(|(key, cover)| (key.as_str(), cover.last_used))
    }

    fn evict(&mut self, key: String) {
        if let Some(old) = self.ready.remove(&key) {
            self.bytes -= old.bitmap.rgba().len();
        }
    }

    fn trim_cold(&mut self) -> Option<Duration> {
        while self.bytes > WARM_BYTES {
            let (key, used) = self.oldest()?;
            if used == self.frame {
                break;
            }
            if let Some(delay) = (used + SCROLL_GRACE).checked_duration_since(self.frame) {
                return Some(delay);
            }
            self.evict(key.to_owned());
        }
        None
    }

    // Visible bitmaps may borrow L2 space, but scrolling past cold images should not flush L2.
    fn make_room(&mut self, bytes: usize, entries: usize) -> bool {
        while self.bytes + bytes > MAX_BYTES - ENCODED_BUDGET
            || self.ready.len() + entries > MAX_ENTRIES
        {
            let Some((key, used)) = self.oldest() else {
                break;
            };
            if used == self.frame {
                break;
            }
            self.evict(key.to_owned());
        }
        self.bytes + bytes <= MAX_BYTES && self.ready.len() + entries <= MAX_ENTRIES
    }

    fn finish(&mut self, url: String, width: u32, result: Option<Bitmap>, now: Instant) {
        let Some(bitmap) = result else {
            if self.failed.len() >= MAX_FAILURES
                && let Some((oldest, _)) = self.failed.iter().min_by_key(|(_, until)| **until)
            {
                self.failed.remove(&oldest.clone());
            }
            self.failed.insert(url, now + RETRY_AFTER);
            return;
        };
        self.bytes += bitmap.rgba().len();
        let cover = Cover {
            bitmap,
            width,
            last_used: self.frame,
        };
        if let Some(old) = self.ready.insert(url, cover) {
            self.bytes -= old.bitmap.rgba().len();
        }
    }
}

fn avatar_width(width: u32) -> u32 {
    width.clamp(32, 256).next_multiple_of(16)
}

fn image_url(url: &str, width: u32, kind: Kind) -> String {
    match kind {
        Kind::Thumbnail => thumbnail(url, width),
        Kind::Emote | Kind::Picture(_) => scaled_png(url, width),
        Kind::Avatar => avatar_jpeg(url, width),
        Kind::Banner => banner_jpeg(url, width),
    }
}

fn rgba_bytes(width: u32) -> usize {
    (width * (width * 9 / 16) * 4) as usize
}

fn decode(bytes: &[u8], width: u32) -> Option<Bitmap> {
    let pixels = read_image(bytes, width, width * 9 / 16)?;
    let (w, h) = pixels.dimensions();
    widescreen_bitmap(pixels.into_raw(), w, h)
}

pub(crate) fn decode_picture(bytes: &[u8], edge: u32) -> Option<Bitmap> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(edge);
    limits.max_image_height = Some(edge);
    limits.max_alloc = Some(4 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(limits);
    let rgba = reader.decode().ok()?.into_rgba8();
    Bitmap::from_rgba(rgba.width(), rgba.height(), rgba.into_raw())
}

fn decode_bounded(bytes: &[u8], width: u32, height: u32) -> Option<Bitmap> {
    let pixels = read_image(bytes, width, height)?;
    Bitmap::from_rgba(pixels.width(), pixels.height(), pixels.into_raw())
}

fn read_image(bytes: &[u8], width: u32, height: u32) -> Option<image::RgbaImage> {
    let format = image::guess_format(bytes).ok()?;
    match format {
        ImageFormat::Jpeg | ImageFormat::Png => {}
        // Extended WebP can contain frames with dimensions independent of the canvas.
        ImageFormat::WebP if matches!(bytes.get(12..16), Some(b"VP8 " | b"VP8L")) => {}
        _ => return None,
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(2 * 1024 * 1024);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    Some(reader.decode().ok()?.into_rgba8())
}

// CPUI stretches bitmaps to the image bounds. Both decoders supply bounded, packed 4-byte pixels.
pub(crate) fn widescreen_bitmap(
    data: impl AsRef<[u8]> + Into<Arc<[u8]>>,
    w: u32,
    h: u32,
) -> Option<Bitmap> {
    let width = w.min((h * 16 + 4) / 9).max(1);
    let height = h.min((w * 9 + 8) / 16).max(1);
    if (width, height) == (w, h) || h == w * 9 / 16 {
        return Bitmap::from_rgba(w, h, data);
    }
    let left = (w - width) / 2;
    let top = (h - height) / 2;
    let stride = (width * 4) as usize;
    let mut cropped = Vec::with_capacity(stride * height as usize);
    for row in top..top + height {
        let start = ((row * w + left) * 4) as usize;
        cropped.extend_from_slice(&data.as_ref()[start..start + stride]);
    }
    Bitmap::from_rgba(width, height, cropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};

    #[tokio::test]
    async fn evicted_images_decode_again_without_downloading_or_reencoding() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let src = "//i0.hdslb.com/bfs/example.jpg";
        for (kind, format, height) in [
            (Kind::Thumbnail, ImageFormat::Jpeg, 90),
            (Kind::Picture(160), ImageFormat::Png, 128),
        ] {
            let mut encoded = Cursor::new(Vec::new());
            DynamicImage::new_rgb8(160, height).write_to(&mut encoded, format)?;
            let bytes = encoded.into_inner();
            let target = image_url(src, 160, kind);
            let first = load_image(&target, None, async { Ok(bytes.clone()) }, 160, kind).await;
            covers.finish(src.into(), 160, first);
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
            covers.finish(src.into(), 160, hit);
            assert_eq!(covers.cache.ready[src].bitmap.rgba(), pixels);
            assert!(covers.encoded.get(&image_url(src, 320, kind)).is_none());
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

    #[tokio::test]
    async fn failed_decodes_never_enter_either_tier() -> anyhow::Result<()> {
        let mut covers = Covers::new()?;
        let result = load_image("bad", None, async { Ok(vec![0; 12]) }, 160, Kind::Thumbnail).await;
        covers.finish("bad".into(), 160, result);
        assert!(covers.cache.ready.is_empty());
        assert!(covers.encoded.get("bad").is_none());
        assert!(covers.cache.cooling_down("bad", Instant::now()));
        Ok(())
    }

    #[test]
    fn fast_scrolling_preserves_encoded_space_but_visible_bitmaps_can_borrow_it() {
        let mut cache = Cache::new();
        let bitmap = Bitmap::from_rgba(512, 512, vec![0; 1024 * 1024]);
        for id in 0..16 {
            assert!(cache.make_room(1024 * 1024, 1));
            cache.finish(id.to_string(), 512, bitmap.clone(), cache.frame);
        }
        assert_eq!(cache.bytes, MAX_BYTES);
        assert!(!cache.make_room(1, 1));
        cache.frame += Duration::from_millis(16);
        assert!(cache.make_room(1024 * 1024, 1));
        assert_eq!(cache.bytes + 1024 * 1024 + ENCODED_BUDGET, MAX_BYTES);
    }

    #[test]
    fn cold_bitmaps_expire_after_scrolling_while_visible_ones_stay() {
        let mut cache = Cache::new();
        let bitmap = Bitmap::from_rgba(480, 270, vec![0; rgba_bytes(480)]);
        for id in 0..24 {
            cache.finish(id.to_string(), 480, bitmap.clone(), cache.frame);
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
        let bitmap = widescreen_bitmap(pixels, 221, 124);
        covers
            .cache
            .finish("image".into(), 221, bitmap, Instant::now());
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
                Bitmap::from_rgba(16, h, vec![0; 16 * h as usize * 4]),
                Instant::now(),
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
    fn reserves_pending_bytes_without_evicting_this_frame() {
        let mut cache = Cache::new();
        let now = Instant::now();
        cache.finish(
            "old".into(),
            160,
            Bitmap::from_rgba(1, 1, [0; 4].to_vec()),
            now,
        );
        cache.frame += Duration::from_millis(1);
        cache.finish(
            "new".into(),
            160,
            Bitmap::from_rgba(1, 1, [0; 4].to_vec()),
            now,
        );
        assert!(cache.make_room(MAX_BYTES - 4, 1));
        assert!(!cache.ready.contains_key("old"));
        assert!(!cache.make_room(MAX_BYTES, 1));
        assert_eq!(cache.bytes, 4);
    }

    #[test]
    fn failures_expire_and_are_bounded() {
        let mut cache = Cache::new();
        let now = Instant::now();
        for id in 0..=MAX_FAILURES {
            cache.finish(id.to_string(), 160, None, now);
        }
        assert_eq!(cache.failed.len(), MAX_FAILURES);
        let last = MAX_FAILURES.to_string();
        assert!(cache.cooling_down(&last, now));
        assert!(!cache.cooling_down(&last, now + RETRY_AFTER));
    }
}

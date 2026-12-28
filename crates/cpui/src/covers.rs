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

use crate::Job;

const MAX_BYTES: usize = 16 * 1024 * 1024;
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
}

pub(crate) struct Covers {
    client: Arc<PublicImageClient>,
    pending: Vec<Pending>,
    cache: Cache,
}

struct Pending {
    url: String,
    width: u32,
    bytes: usize,
    job: Job<Option<Bitmap>>,
}

#[derive(Default)]
struct Cache {
    ready: HashMap<String, Cover>,
    failed: HashMap<String, Instant>,
    bytes: usize,
    frame: u64,
}

struct Cover {
    bitmap: Bitmap,
    width: u32,
    last_used: u64,
}

impl Covers {
    pub(crate) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            client: Arc::new(PublicImageClient::new()?),
            pending: Vec::new(),
            cache: Cache::default(),
        })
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

    pub(crate) fn profile(&mut self, ui: &Ui<'_>, url: &str, size: u32) -> Option<Bitmap> {
        self.load(ui, url, size, Kind::Avatar)
    }

    pub(crate) fn banner(&mut self, ui: &Ui<'_>, url: &str) -> Option<Bitmap> {
        self.load(ui, url, BANNER_WIDTH, Kind::Banner)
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
            Kind::Thumbnail => (url, bucket(width)),
            Kind::Emote => {
                cache_key = format!("emote:{url}");
                (cache_key.as_str(), width)
            }
            Kind::Avatar => {
                cache_key = format!("profile:{url}");
                (cache_key.as_str(), bucket(width).min(256))
            }
            Kind::Banner => {
                cache_key = format!("banner:{url}");
                (cache_key.as_str(), BANNER_WIDTH)
            }
        };
        let mut fallback = None;
        if let Some(cover) = self.cache.ready.get_mut(key) {
            cover.last_used = self.cache.frame;
            if cover.width >= width {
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

        let reserved = self.pending.iter().map(|load| load.bytes).sum::<usize>();
        let bytes = match kind {
            Kind::Thumbnail => rgba_bytes(width),
            Kind::Avatar | Kind::Emote => (width * width * 4) as usize,
            Kind::Banner => (width * BANNER_MAX_HEIGHT * 4) as usize,
        };
        if !self
            .cache
            .make_room(reserved + bytes, self.pending.len() + 1)
        {
            return fallback;
        }
        let client = Arc::clone(&self.client);
        let target = image_url(url, width, kind);
        let job = Job::new(ui, async move {
            let bytes = client.fetch(&target).await.ok()?;
            let permit = DECODE.acquire().await.ok()?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                match kind {
                    Kind::Thumbnail => decode(&bytes, width),
                    Kind::Avatar | Kind::Emote => decode_bounded(&bytes, width, width),
                    Kind::Banner => decode_bounded(&bytes, width, BANNER_MAX_HEIGHT),
                }
            })
            .await
            .ok()?
        });
        self.pending.push(Pending {
            url: key.to_owned(),
            width,
            bytes,
            job,
        });
        fallback
    }

    pub(crate) fn poll(&mut self) {
        for index in (0..self.pending.len()).rev() {
            if let Some(result) = self.pending[index].job.poll() {
                let load = self.pending.swap_remove(index);
                self.cache
                    .finish(load.url, load.width, result, Instant::now());
            }
        }
        self.cache.frame += 1;
    }
}

impl Cache {
    fn cooling_down(&mut self, url: &str, now: Instant) -> bool {
        if let Some(&until) = self.failed.get(url) {
            if until > now {
                return true;
            }
            self.failed.remove(url);
        }
        false
    }

    // Reserve the worst-case output of every job, including results not yet polled.
    fn make_room(&mut self, bytes: usize, entries: usize) -> bool {
        while self.bytes + bytes > MAX_BYTES || self.ready.len() + entries > MAX_ENTRIES {
            let Some((key, _)) = self.ready.iter().min_by_key(|(_, cover)| cover.last_used) else {
                return false;
            };
            if self.ready[key].last_used == self.frame {
                return false;
            }
            let key = key.clone();
            if let Some(old) = self.ready.remove(&key) {
                self.bytes -= old.bitmap.rgba().len();
            }
        }
        true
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

fn bucket(width: u32) -> u32 {
    width.clamp(160, 480).next_multiple_of(32)
}

fn image_url(url: &str, width: u32, kind: Kind) -> String {
    match kind {
        Kind::Thumbnail => thumbnail(url, width),
        Kind::Emote => scaled_png(url, width),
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
    let mut data = pixels.into_raw();
    let (w, h) = crop_widescreen(&mut data, w, h);
    Bitmap::from_rgba(w, h, data)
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
pub(crate) fn crop_widescreen(data: &mut Vec<u8>, w: u32, h: u32) -> (u32, u32) {
    let width = w.min((h * 16 + 4) / 9).max(1);
    let height = h.min((w * 9 + 8) / 16).max(1);
    if (width, height) != (w, h) {
        let left = (w - width) / 2;
        let top = (h - height) / 2;
        let stride = (width * 4) as usize;
        for row in 0..height {
            let start = (((row + top) * w + left) * 4) as usize;
            data.copy_within(start..start + stride, row as usize * stride);
        }
        data.truncate(stride * height as usize);
    }
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};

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
    fn quantizes_physical_width_before_sizing() {
        assert_eq!(bucket(1), 160);
        assert_eq!(bucket(222), 224);
        assert_eq!(rgba_bytes(224), 224 * 126 * 4);
        assert_eq!(bucket(289), 320);
        assert_eq!(bucket(320), 320);
        assert_eq!(bucket(u32::MAX), 480);
        assert_eq!(rgba_bytes(320), 320 * 180 * 4);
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
                    self.0.profile(ui, "same", 160).map(|b| b.size()),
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
        let mut cache = Cache::default();
        let now = Instant::now();
        cache.finish(
            "old".into(),
            160,
            Bitmap::from_rgba(1, 1, [0; 4].to_vec()),
            now,
        );
        cache.frame += 1;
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
        let mut cache = Cache::default();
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

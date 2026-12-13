use std::{collections::HashMap, sync::Arc};

use gpui_kit::*;

// Decoded thumbnails dominate RSS while scrolling, so bound the cache by
// decoded bytes instead of entries; this also frees the matching GPU texture.
// The grid retunes the budget from what it draws: a fixed budget was smaller
// than one screenful on HiDPI, so scrolling evicted what it had just decoded.
const COVER_MIN_BUDGET_BYTES: usize = 32 * 1024 * 1024;
const COVER_MAX_BUDGET_BYTES: usize = 64 * 1024 * 1024;
// Until a grid tunes itself, keep enough entries that the byte budget is what
// binds; small tiles would otherwise hit the entry cap first.
const COVER_DEFAULT_ENTRIES: usize = 256;
const COVER_MIN_ENTRIES: usize = 32;
const COVER_MAX_ENTRIES: usize = 512;
// Avatars are many and cheap after resizing, but they must not evict covers.
const AVATAR_BUDGET_BYTES: usize = 16 * 1024 * 1024;
const AVATAR_MAX_ENTRIES: usize = 512;
// The playback page's related list draws small tiles of its own. Sharing the
// grid's tier let a handful of 240px covers evict what a grid still had on
// screen, which read as the grid reloading from scratch.
const RELATED_BUDGET_BYTES: usize = 8 * 1024 * 1024;
const RELATED_MAX_ENTRIES: usize = 64;
// A panel's emote sets are a few hundred tiny pictures that users browse while
// composing. Sharing the avatar tier let comment avatars evict what the picker
// had just shown, so opening it again refetched those images; an account's
// static set fits here instead. The byte budget still binds on animated sets,
// which decode to frames times a picture.
const EMOTE_BUDGET_BYTES: usize = 32 * 1024 * 1024;
const EMOTE_MAX_ENTRIES: usize = 1024;
// Comment pictures are user-uploaded photos and GIFs: the list requests small
// thumbnails and the viewer a 1280px copy, so bytes bind long before the entry
// cap. Animated thumbnails decode every frame, which needs more room than the
// still pictures this tier used to hold.
const COMMENT_PICTURE_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const COMMENT_PICTURE_MAX_ENTRIES: usize = 128;
// The viewer draws one picture at a time. Sharing the list's tier made a large
// animated picture evict the thumbnails behind it, which immediately reloaded
// and evicted the picture again; a separate tier keeps both stable.
const COMMENT_PREVIEW_BUDGET_BYTES: usize = 32 * 1024 * 1024;
const COMMENT_PREVIEW_MAX_ENTRIES: usize = 4;
// Storyboard sheets are tens of megabytes each and the pointer can cross many
// of them while scrubbing. Two entries bound decoding concurrency: evicting a
// pending entry cancels its decode instead of leaving every sheet in flight.
const STORYBOARD_BUDGET_BYTES: usize = 24 * 1024 * 1024;
const STORYBOARD_MAX_ENTRIES: usize = 2;

const TIER_COUNT: usize = 7;

#[repr(usize)]
#[derive(Clone, Copy)]
enum Tier {
    Covers,
    Avatars,
    Related,
    Emotes,
    CommentPictures,
    CommentPreviews,
    Storyboards,
}

impl Tier {
    fn name(self) -> &'static str {
        match self {
            Self::Covers => "covers",
            Self::Avatars => "avatars",
            Self::Related => "related",
            Self::Emotes => "emotes",
            Self::CommentPictures => "pics",
            Self::CommentPreviews => "preview",
            Self::Storyboards => "storyboards",
        }
    }

    const ALL: [Self; TIER_COUNT] = [
        Self::Covers,
        Self::Avatars,
        Self::Related,
        Self::Emotes,
        Self::CommentPictures,
        Self::CommentPreviews,
        Self::Storyboards,
    ];

    fn limits(self) -> (usize, usize) {
        match self {
            Self::Covers => (COVER_MIN_BUDGET_BYTES, COVER_DEFAULT_ENTRIES),
            Self::Avatars => (AVATAR_BUDGET_BYTES, AVATAR_MAX_ENTRIES),
            Self::Related => (RELATED_BUDGET_BYTES, RELATED_MAX_ENTRIES),
            Self::Emotes => (EMOTE_BUDGET_BYTES, EMOTE_MAX_ENTRIES),
            Self::CommentPictures => (COMMENT_PICTURE_BUDGET_BYTES, COMMENT_PICTURE_MAX_ENTRIES),
            Self::CommentPreviews => (COMMENT_PREVIEW_BUDGET_BYTES, COMMENT_PREVIEW_MAX_ENTRIES),
            Self::Storyboards => (STORYBOARD_BUDGET_BYTES, STORYBOARD_MAX_ENTRIES),
        }
    }

    fn max_loads(self) -> usize {
        match self {
            Self::Covers | Self::Avatars => 8,
            Self::Related | Self::Emotes | Self::CommentPictures => 4,
            Self::CommentPreviews | Self::Storyboards => 1,
        }
    }

    fn cached(self, cx: &App) -> Entity<LruImageCache> {
        cx.global::<ImageCacheState>().tiers[self as usize].clone()
    }
}

struct ImageCacheState {
    tiers: [Entity<LruImageCache>; TIER_COUNT],
}

impl Global for ImageCacheState {}

pub fn init(cx: &mut App) {
    let tiers = Tier::ALL.map(|tier| {
        let (budget_bytes, max_entries) = tier.limits();
        LruImageCache::with_limits(cx, budget_bytes, max_entries, tier.max_loads())
    });
    cx.set_global(ImageCacheState { tiers });
}

pub fn get(cx: &App) -> Entity<LruImageCache> {
    Tier::Covers.cached(cx)
}

pub struct TierStats {
    pub name: &'static str,
    pub bytes: usize,
    pub entries: usize,
    pub loads: usize,
}

pub fn stats(cx: &App) -> [TierStats; TIER_COUNT] {
    Tier::ALL.map(|tier| {
        let cache = tier.cached(cx);
        let cache = cache.read(cx);
        TierStats {
            name: tier.name(),
            bytes: cache.bytes,
            entries: cache.entries.len(),
            loads: cache.loads,
        }
    })
}

pub fn avatars(cx: &App) -> Entity<LruImageCache> {
    Tier::Avatars.cached(cx)
}

/// The playback page's related tiles, kept apart from the grid tier.
pub fn related(cx: &App) -> Entity<LruImageCache> {
    Tier::Related.cached(cx)
}

/// Emote images, kept apart from the avatars that share the comment list.
pub fn emotes(cx: &App) -> Entity<LruImageCache> {
    Tier::Emotes.cached(cx)
}

/// Pictures posted in comments, kept apart from the emotes beside them.
pub fn comment_pictures(cx: &App) -> Entity<LruImageCache> {
    Tier::CommentPictures.cached(cx)
}

/// Full-size pictures opened from a comment, kept apart from their thumbnails.
pub fn comment_previews(cx: &App) -> Entity<LruImageCache> {
    Tier::CommentPreviews.cached(cx)
}

/// Storyboard sheets used by the progress-bar preview.
pub fn storyboards(cx: &App) -> Entity<LruImageCache> {
    Tier::Storyboards.cached(cx)
}

/// Drops storyboard sheets once the progress preview is gone.
pub fn clear_storyboards(cx: &mut App) {
    let cache = storyboards(cx);
    cache.update(cx, |cache, cx| cache.clear(cx));
}

/// Drops full-size comment pictures once their viewer closes.
pub fn clear_comment_previews(cx: &mut App) {
    let cache = comment_previews(cx);
    cache.update(cx, |cache, cx| cache.clear(cx));
}

/// Sizes the cover tier against what the grid actually draws.
///
/// `bytes_each` is one decoded tile, `visible` the cards on screen; the budget
/// keeps a screen and a half so a scroll back does not re-decode.
pub fn tune(cx: &mut App, window: &mut Window, visible: usize, bytes_each: usize) {
    let (budget_bytes, max_entries) = cover_budget(visible, bytes_each);
    let covers = get(cx);
    covers.update(cx, |cache, cx| {
        cache.set_limits(budget_bytes, max_entries, window, cx);
    });
}

pub fn cover_budget(visible: usize, bytes_each: usize) -> (usize, usize) {
    let bytes_each = bytes_each.max(1);
    let needed = visible.max(1).saturating_mul(bytes_each).saturating_mul(3) / 2;
    let budget_bytes = needed.clamp(COVER_MIN_BUDGET_BYTES, COVER_MAX_BUDGET_BYTES);
    let max_entries = (budget_bytes / bytes_each).clamp(COVER_MIN_ENTRIES, COVER_MAX_ENTRIES);
    (budget_bytes, max_entries)
}

/// How many covers the tier can still take before it starts evicting. A
/// look-ahead wider than this evicts what it just started, so the next frame
/// re-requests the same URLs; callers use it to bound their prefetch. Half the
/// load slots stay reserved for images already on screen.
pub fn room(cx: &mut App) -> usize {
    let covers = get(cx);
    covers.read(cx).room()
}

/// Starts a cover load outside the paint path, so a scroll finds it decoded.
/// Cheap when the tier already holds it: a hash lookup and no work.
pub fn prefetch(cx: &mut App, window: &mut Window, uri: &str) {
    let resource = Resource::Uri(SharedUri::from(uri.to_owned()));
    let covers = get(cx);
    covers.update(cx, |cache, cx| {
        cache.load(&resource, window, cx);
    });
}

pub struct LruImageCache {
    entries: HashMap<u64, Entry>,
    owner: WeakEntity<Self>,
    tick: u64,
    bytes: usize,
    loads: usize,
    budget_bytes: usize,
    max_entries: usize,
    max_loads: usize,
}

struct Entry {
    item: Item,
    used: u64,
    bytes: usize,
}

type ImageResult = Result<Arc<RenderImage>, ImageCacheError>;

enum Item {
    Loading {
        task: Task<()>,
        views: Vec<EntityId>,
    },
    Ready(ImageResult),
}

impl Item {
    fn get(&self) -> Option<&ImageResult> {
        match self {
            Self::Ready(result) => Some(result),
            Self::Loading { .. } => None,
        }
    }
}

impl LruImageCache {
    fn with_limits(
        cx: &mut App,
        budget_bytes: usize,
        max_entries: usize,
        max_loads: usize,
    ) -> Entity<Self> {
        cx.new(|cx| {
            cx.on_release(|cache: &mut Self, cx| cache.clear(cx))
                .detach();

            Self {
                entries: HashMap::new(),
                owner: cx.weak_entity(),
                tick: 0,
                bytes: 0,
                loads: 0,
                budget_bytes,
                max_entries,
                max_loads,
            }
        })
    }

    fn complete(&mut self, key: u64, result: ImageResult, cx: &mut App) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        let bytes = result.as_ref().map_or(0, |image| decoded_bytes(image));
        let Item::Loading { task, views } = std::mem::replace(&mut entry.item, Item::Ready(result))
        else {
            unreachable!("a load completes only once")
        };
        task.detach();
        self.loads -= 1;
        entry.bytes = bytes;
        self.bytes += bytes;
        self.evict(None, None, cx);
        for view in views {
            cx.notify(view);
        }
    }

    /// Drops every decoded image and cancels the decodes still in flight.
    pub fn clear(&mut self, cx: &mut App) {
        for (_, entry) in std::mem::take(&mut self.entries) {
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image.clone(), None);
            }
        }
        self.bytes = 0;
        self.loads = 0;
    }

    fn evict(&mut self, keep: Option<u64>, mut window: Option<&mut Window>, cx: &mut App) {
        if self.bytes <= self.budget_bytes && self.entries.len() <= self.max_entries {
            return;
        }

        while (self.bytes > self.budget_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            let Some(victim) = self
                .entries
                .iter()
                .filter(|(key, entry)| {
                    // Pending loads cannot free pixels. Keep one oversized image drawable.
                    Some(**key) != keep
                        && (self.entries.len() > self.max_entries
                            || (entry.bytes > 0 && entry.bytes < self.bytes))
                })
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            let Some(entry) = self.entries.remove(&victim) else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            if matches!(entry.item, Item::Loading { .. }) {
                self.loads -= 1;
            }
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image.clone(), window.as_deref_mut());
            }
        }
    }

    /// Returns an image that has finished decoding, without starting a load.
    pub fn get(&self, uri: &str) -> Option<Arc<RenderImage>> {
        let resource = Resource::Uri(SharedUri::from(uri.to_owned()));
        let key = hash(&resource);
        self.entries.get(&key)?.item.get()?.as_ref().ok().cloned()
    }

    fn room(&self) -> usize {
        if self.bytes > self.budget_bytes {
            0
        } else {
            let prefetch_loads = self
                .max_loads
                .saturating_sub(self.max_loads.div_ceil(2))
                .saturating_sub(self.loads);
            self.max_entries
                .saturating_sub(self.entries.len())
                .min(prefetch_loads)
        }
    }

    fn set_limits(
        &mut self,
        budget_bytes: usize,
        max_entries: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.budget_bytes == budget_bytes && self.max_entries == max_entries {
            return;
        }
        self.budget_bytes = budget_bytes;
        self.max_entries = max_entries;
        self.evict(None, Some(window), cx);
    }

    fn begin(&mut self, resource: &Resource, cx: &mut App) -> Option<u64> {
        let key = hash(resource);
        self.tick += 1;
        let used = self.tick;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = used;
            return Some(key);
        }
        if self.loads >= self.max_loads {
            return None;
        }
        let future = ImgResourceLoader::load(resource.clone(), cx);
        let decode = cx.background_executor().spawn(future);
        let owner = self.owner.clone();
        let task = cx.spawn(async move |cx| {
            let result = decode.await;
            let _ = owner.update(cx, |cache, cx| cache.complete(key, result, cx));
        });
        self.entries.insert(
            key,
            Entry {
                item: Item::Loading {
                    task,
                    views: Vec::new(),
                },
                used,
                bytes: 0,
            },
        );
        self.loads += 1;
        Some(key)
    }
}

impl ImageCache for LruImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = self.begin(resource, cx)?;
        let entry = self.entries.get_mut(&key).expect("begun entry");
        let loaded = match &mut entry.item {
            Item::Ready(result) => Some(result.clone()),
            Item::Loading { views, .. } => {
                let view = window.current_view();
                if !views.contains(&view) {
                    views.push(view);
                }
                None
            }
        };
        self.evict(Some(key), Some(window), cx);
        loaded
    }
}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|index| image.as_bytes(index))
        .map(<[u8]>::len)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::{LruImageCache, Tier, cover_budget, decoded_bytes};
    use gpui_kit::{RenderImage, Resource, TestAppContext};
    use image::{Frame, Rgba, RgbaImage};

    #[test]
    fn tiers_index_and_bound_decoded_bytes() {
        for (index, tier) in Tier::ALL.iter().enumerate() {
            assert_eq!(*tier as usize, index);
        }

        let frame = Frame::new(RgbaImage::from_pixel(40, 30, Rgba([0, 0, 0, 0])));
        let image = RenderImage::new([frame]);
        assert_eq!(decoded_bytes(&image), 40 * 30 * 4);

        let (budget, entries) = Tier::Storyboards.limits();
        assert_eq!(entries, 2);
        assert!(budget <= 32 * 1024 * 1024);
    }

    #[gpui_kit::test]
    fn caps_concurrent_loads(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rigili-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let paths = (0..12)
            .map(|index| {
                let path = dir.join(format!("{index}.png"));
                RgbaImage::from_pixel(2, 2, Rgba([0, 0, 0, 255]))
                    .save(&path)
                    .expect("png");
                path
            })
            .collect::<Vec<_>>();

        let cache = cx.update(|cx| LruImageCache::with_limits(cx, 1024 * 1024, 64, 3));
        for (index, path) in paths.iter().enumerate() {
            let resource = Resource::Path(path.clone().into());
            let started =
                cx.update(|cx| cache.update(cx, |cache, cx| cache.begin(&resource, cx).is_some()));
            assert_eq!(started, index < 3);
        }

        let (loads, entries) = cx.update(|cx| {
            let cache = cache.read(cx);
            (cache.loads, cache.entries.len())
        });
        assert_eq!((loads, entries), (3, 3));

        drop(cache);
        cx.run_until_parked();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui_kit::test]
    fn trims_completed_covers_without_another_frame(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rigili-idle-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fixture directory");
        let fixture = dir.join("cover.png");
        RgbaImage::from_pixel(640, 360, Rgba([17, 23, 42, 255]))
            .save(&fixture)
            .expect("fixture");
        let (budget, limit) = Tier::Covers.limits();
        let batch = Tier::Covers.max_loads();
        let cache = cx.update(|cx| LruImageCache::with_limits(cx, budget, limit, batch));
        let mut keys = Vec::new();
        for _ in 0..5 {
            cx.update(|cx| {
                cache.update(cx, |cache, cx| {
                    for _ in 0..batch {
                        let path = dir.join(format!("{}.png", keys.len()));
                        std::fs::hard_link(&fixture, &path).expect("fixture link");
                        keys.push(cache.begin(&Resource::Path(path.into()), cx).expect("slot"));
                    }
                })
            });
            cx.run_until_parked();
        }
        std::fs::remove_dir_all(dir).expect("remove fixtures");
        cx.update(|cx| {
            let cache = cache.read(cx);
            let resident: usize = cache
                .entries
                .values()
                .map(|entry| decoded_bytes(entry.item.get().unwrap().as_ref().unwrap()))
                .sum();
            let tile = 640 * 360 * 4;
            eprintln!(
                "idle bytes={resident}, entries={}, loads={}",
                cache.entries.len(),
                cache.loads
            );
            assert_eq!(resident, budget / tile * tile);
            assert_eq!(cache.bytes, resident);
            assert_eq!(cache.loads, 0);
            for key in keys.iter().rev().take(budget / tile) {
                assert!(cache.entries.contains_key(key));
            }
        });
    }

    #[gpui_kit::test]
    fn clear_cancels_pending_and_failed_loads_release_slots(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let cache = cx.update(|cx| LruImageCache::with_limits(cx, 1024, 2, 1));
        let missing = Resource::Embedded("missing-image-cache-fixture".into());
        let key = cx.update(|cx| {
            cache.update(cx, |cache, cx| {
                let key = cache.begin(&missing, cx).expect("first load");
                assert_eq!(cache.begin(&missing, cx), Some(key));
                assert_eq!(cache.loads, 1);
                cache.clear(cx);
                assert_eq!(cache.begin(&missing, cx), Some(key));
                key
            })
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let cache = cache.read(cx);
            assert_eq!((cache.loads, cache.bytes), (0, 0));
            assert!(matches!(cache.entries[&key].item.get(), Some(Err(_))));
        });
    }

    #[test]
    fn sizes_the_cover_budget_from_the_screen() {
        let megabyte = 1024 * 1024;

        let (budget, entries) = cover_budget(12, 512 * 1024);
        assert_eq!(budget, 32 * megabyte);
        assert_eq!(entries, 64);

        let (budget, _) = cover_budget(12, 2 * megabyte);
        assert_eq!(budget, 36 * megabyte);

        let (budget, _) = cover_budget(60, 2 * megabyte);
        assert_eq!(budget, 64 * megabyte);

        let (budget, entries) = cover_budget(0, 0);
        assert_eq!(budget, 32 * megabyte);
        assert_eq!(entries, 512);
    }
}

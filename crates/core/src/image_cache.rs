use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicUsize, Ordering},
    },
};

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
// One grid frame can request more images than the budget holds, and every
// decode keeps a full RGBA frame alive until it finishes. The LRU budget only
// bounds finished entries, so admit a few decodes at a time and let the rest
// wait for the next repaint.
const MAX_CONCURRENT_DECODES: usize = 4;

struct DecodeGate {
    active: AtomicUsize,
    max: usize,
}

impl DecodeGate {
    const fn new(max: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            max,
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Option<DecodeSlot> {
        self.active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.max).then_some(count + 1)
            })
            .ok()?;
        Some(DecodeSlot(self.clone()))
    }
}

struct DecodeSlot(Arc<DecodeGate>);

impl Drop for DecodeSlot {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}

static DECODES: LazyLock<Arc<DecodeGate>> =
    LazyLock::new(|| Arc::new(DecodeGate::new(MAX_CONCURRENT_DECODES)));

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
        LruImageCache::with_limits(cx, budget_bytes, max_entries)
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
}

pub fn stats(cx: &App) -> [TierStats; TIER_COUNT] {
    Tier::ALL.map(|tier| {
        let cache = tier.cached(cx);
        let cache = cache.read(cx);
        TierStats {
            name: tier.name(),
            bytes: cache.bytes,
            entries: cache.entries.len(),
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
/// re-requests the same URLs; callers use it to bound their prefetch.
pub fn room(cx: &mut App) -> usize {
    let covers = get(cx);
    covers.update(cx, |cache, _| cache.room())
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
    pending: Vec<u64>,
    tick: u64,
    bytes: usize,
    budget_bytes: usize,
    max_entries: usize,
}

struct Entry {
    resource: Resource,
    item: Option<ImageCacheItem>,
    slot: Option<DecodeSlot>,
    used: u64,
    bytes: usize,
}

impl LruImageCache {
    fn with_limits(cx: &mut App, budget_bytes: usize, max_entries: usize) -> Entity<Self> {
        cx.new(|cx| {
            cx.on_release(|cache: &mut Self, cx| cache.clear(cx)).detach();

            Self {
                entries: HashMap::new(),
                pending: Vec::new(),
                tick: 0,
                bytes: 0,
                budget_bytes,
                max_entries,
            }
        })
    }

    fn account_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.pending.retain(|key| {
            let Some(entry) = self.entries.get_mut(key) else {
                return false;
            };
            if entry.bytes != 0 {
                return false;
            }
            let Some(item) = &entry.item else {
                return true;
            };
            match item.get() {
                Some(Ok(image)) => {
                    entry.bytes = decoded_bytes(&image);
                    self.bytes += entry.bytes;
                    entry.slot = None;
                    false
                }
                Some(Err(_)) => {
                    entry.slot = None;
                    false
                }
                None => true,
            }
        });
    }

    /// Drops every decoded image and cancels the decodes still in flight.
    pub fn clear(&mut self, cx: &mut App) {
        for (_, entry) in std::mem::take(&mut self.entries) {
            if let Some(Ok(image)) = entry.item.as_ref().and_then(|item| item.get()) {
                cx.drop_image(image, None);
            }
        }
        self.pending.clear();
        self.bytes = 0;
    }

    fn evict(&mut self, keep: Option<u64>, window: &mut Window, cx: &mut App) {
        self.account_pending();
        if self.bytes <= self.budget_bytes && self.entries.len() <= self.max_entries {
            return;
        }

        while (self.bytes > self.budget_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            let Some(victim) = self
                .entries
                .iter()
                .filter(|(key, _)| Some(**key) != keep)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key)
            else {
                break;
            };
            let Some(entry) = self.entries.remove(&victim) else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            if let Some(Ok(image)) = entry.item.as_ref().and_then(|item| item.get()) {
                cx.drop_image(image, Some(window));
            }
        }
    }

    /// Returns an image that has finished decoding, without starting a load.
    pub fn get(&self, uri: &str) -> Option<Arc<RenderImage>> {
        let resource = Resource::Uri(SharedUri::from(uri.to_owned()));
        let key = hash(&resource);
        self.entries.get(&key)?.item.as_ref()?.get()?.ok()
    }

    fn room(&mut self) -> usize {
        self.account_pending();
        if self.bytes > self.budget_bytes {
            0
        } else {
            self.max_entries.saturating_sub(self.entries.len())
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
        self.evict(None, window, cx);
    }
}

impl ImageCache for LruImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = hash(resource);
        self.account_pending();
        self.tick += 1;
        let used = self.tick;
        let entry = self.entries.entry(key).or_insert_with(|| {
            self.pending.push(key);
            Entry {
                resource: resource.clone(),
                item: None,
                slot: None,
                used,
                bytes: 0,
            }
        });
        entry.used = used;
        if entry.item.is_none()
            && let Some(slot) = DECODES.try_acquire()
        {
            entry.item = Some(ImageCacheItem::new(&entry.resource, cx));
            entry.slot = Some(slot);
        }
        let loaded = entry.item.as_ref().and_then(|item| item.use_image(window));
        if loaded.is_some() {
            entry.slot = None;
        }
        if entry.bytes == 0
            && let Some(Ok(image)) = &loaded
        {
            entry.bytes = decoded_bytes(image);
            self.bytes += entry.bytes;
        }

        self.evict(Some(key), window, cx);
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
    use super::{DecodeGate, Tier, cover_budget, decoded_bytes};

    #[test]
    fn tiers_are_indexed_in_declaration_order() {
        for (index, tier) in Tier::ALL.iter().enumerate() {
            assert_eq!(*tier as usize, index);
        }
    }
    use gpui_kit::RenderImage;
    use image::{Frame, Rgba, RgbaImage};

    #[test]
    fn counts_decoded_pixels() {
        let frame = Frame::new(RgbaImage::from_pixel(40, 30, Rgba([0, 0, 0, 0])));
        let image = RenderImage::new([frame]);

        assert_eq!(decoded_bytes(&image), 40 * 30 * 4);
    }

    #[test]
    fn admits_only_a_few_decodes() {
        let gate = std::sync::Arc::new(DecodeGate::new(2));
        let slots: Vec<_> = (0..2).filter_map(|_| gate.try_acquire()).collect();
        assert_eq!(slots.len(), 2);
        assert!(gate.try_acquire().is_none());

        drop(slots);

        assert!(gate.try_acquire().is_some());
    }

    #[test]
    fn keeps_few_storyboard_sheets() {
        let (budget, entries) = Tier::Storyboards.limits();
        assert_eq!(entries, 2);
        assert!(budget <= 32 * 1024 * 1024);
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

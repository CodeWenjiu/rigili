use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    io::Cursor,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{Arc, Condvar, Mutex, OnceLock},
};

use futures::{AsyncReadExt as _, channel::oneshot};
use gpui_kit::*;
use image::{
    DynamicImage, Frame, ImageFormat, ImageReader, Rgba, RgbaImage,
    codecs::{gif::GifDecoder, webp::WebPDecoder},
};

const COVER_MIN_BUDGET_BYTES: usize = 16 * 1024 * 1024;
const COVER_MAX_BUDGET_BYTES: usize = 48 * 1024 * 1024;
const COVER_DEFAULT_ENTRIES: usize = 128;
const COVER_MIN_ENTRIES: usize = 32;
const COVER_MAX_ENTRIES: usize = 192;
const AVATAR_BUDGET_BYTES: usize = 6 * 1024 * 1024;
const AVATAR_MAX_ENTRIES: usize = 256;
const RELATED_BUDGET_BYTES: usize = 4 * 1024 * 1024;
const RELATED_MAX_ENTRIES: usize = 40;
const EMOTE_BUDGET_BYTES: usize = 8 * 1024 * 1024;
const EMOTE_MAX_ENTRIES: usize = 512;
const COMMENT_PICTURE_BUDGET_BYTES: usize = 48 * 1024 * 1024;
const COMMENT_PICTURE_MAX_ENTRIES: usize = 64;
const COMMENT_PREVIEW_BUDGET_BYTES: usize = 16 * 1024 * 1024;
const COMMENT_PREVIEW_MAX_ENTRIES: usize = 2;
const STORYBOARD_BUDGET_BYTES: usize = 12 * 1024 * 1024;
const STORYBOARD_MAX_ENTRIES: usize = 1;

const L2_BUDGET_BYTES: usize = 16 * 1024 * 1024;
const L2_MAX_ITEM_BYTES: usize = 256 * 1024;
const L2_GHOST_MAX_ENTRIES: usize = 1024;
const PROMOTE_GAP: u64 = 8;

const TIER_COUNT: usize = 7;
const DECODE_THREADS: usize = 2;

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

    const PLAYBACK_ONLY: [Self; 5] = [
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
            Self::Covers | Self::Avatars => 16,
            Self::Related | Self::Emotes | Self::CommentPictures => 8,
            Self::CommentPreviews | Self::Storyboards => 1,
        }
    }

    fn uses_l2(self) -> bool {
        !matches!(self, Self::CommentPreviews | Self::Storyboards)
    }

    fn scan_resistant(self) -> bool {
        matches!(self, Self::Avatars | Self::Emotes | Self::Related)
    }

    fn cached(self, cx: &App) -> Entity<LruImageCache> {
        cx.global::<ImageCacheState>().tiers[self as usize].clone()
    }

    fn inner(self, cx: &App) -> Rc<RefCell<CacheInner>> {
        Rc::clone(&cx.global::<ImageCacheState>().inners[self as usize])
    }
}

struct ImageCacheState {
    tiers: [Entity<LruImageCache>; TIER_COUNT],
    inners: [Rc<RefCell<CacheInner>>; TIER_COUNT],
    encoded: Rc<RefCell<EncodedCache>>,
}

impl Global for ImageCacheState {}

pub fn init(cx: &mut App) {
    let encoded = Rc::new(RefCell::new(EncodedCache::new(
        L2_BUDGET_BYTES,
        L2_MAX_ITEM_BYTES,
    )));
    let inners = Tier::ALL.map(|tier| {
        let (budget_bytes, max_entries) = tier.limits();
        CacheInner::new(
            budget_bytes,
            max_entries,
            tier.max_loads(),
            tier.scan_resistant(),
            tier.uses_l2().then(|| Rc::clone(&encoded)),
        )
    });
    let tiers = std::array::from_fn(|index| {
        LruImageCache::from_inner(cx, Rc::clone(&inners[index]))
    });
    cx.set_global(ImageCacheState {
        tiers,
        inners,
        encoded,
    });
}

pub fn get(cx: &App) -> Entity<LruImageCache> {
    Tier::Covers.cached(cx)
}

/// Builds a cover `ImageSource` backed by the cover tier without recording an
/// entity dependency on virtual-list rows.
pub fn cover(uri: impl Into<SharedUri>) -> ImageSource {
    tier_source(Tier::Covers, uri.into())
}

/// Builds a related-video `ImageSource` backed by the related tier without
/// recording an entity dependency on virtual-list rows.
pub fn related_cover(uri: impl Into<SharedUri>) -> ImageSource {
    tier_source(Tier::Related, uri.into())
}

fn tier_source(tier: Tier, uri: SharedUri) -> ImageSource {
    let resource = Resource::Uri(uri);
    ImageSource::Custom(Arc::new(move |window, cx| {
        load_tier(tier, &resource, window, cx)
    }))
}

#[derive(Clone, Copy)]
pub(crate) struct TierCache(Tier);

impl TierCache {
    pub(crate) fn load(
        self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        load_tier(self.0, resource, window, cx)
    }
}

pub(crate) fn comment_picture_loader() -> TierCache {
    TierCache(Tier::CommentPictures)
}

pub(crate) fn comment_preview_loader() -> TierCache {
    TierCache(Tier::CommentPreviews)
}

fn load_tier(
    tier: Tier,
    resource: &Resource,
    window: &mut Window,
    cx: &mut App,
) -> Option<ImageResult> {
    let Some(inner) = cx
        .try_global::<ImageCacheState>()
        .map(|state| Rc::clone(&state.inners[tier as usize]))
    else {
        return window.use_asset::<ImgResourceLoader>(resource, cx);
    };
    load_inner(&inner, resource, window, true, cx)
}

pub struct TierStats {
    pub name: &'static str,
    pub bytes: usize,
    pub entries: usize,
    pub loads: usize,
}

pub fn stats(cx: &App) -> [TierStats; TIER_COUNT] {
    Tier::ALL.map(|tier| {
        let inner = tier.inner(cx);
        let cache = inner.borrow();
        TierStats {
            name: tier.name(),
            bytes: cache.bytes,
            entries: cache.entries.len(),
            loads: cache.loads,
        }
    })
}

pub fn encoded_stats(cx: &App) -> (usize, usize) {
    let encoded = cx.global::<ImageCacheState>().encoded.borrow();
    (encoded.bytes(), encoded.len())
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
    let inner = Tier::Storyboards.inner(cx);
    clear_inner(&inner, cx);
}

/// Drops full-size comment pictures once their viewer closes.
pub fn clear_comment_previews(cx: &mut App) {
    let inner = Tier::CommentPreviews.inner(cx);
    clear_inner(&inner, cx);
}

/// Drops every image tier owned by the playback window when that window closes.
pub fn clear_playback(cx: &mut App) {
    if !cx.has_global::<ImageCacheState>() {
        return;
    }
    for tier in Tier::PLAYBACK_ONLY {
        let inner = tier.inner(cx);
        clear_inner(&inner, cx);
    }
    crate::memory::reclaim();
}

/// Sizes the cover tier against what the grid actually draws.
///
/// `bytes_each` is one decoded tile, `visible` the cards on screen; the budget
/// keeps a screen and a half so a scroll back does not re-decode.
pub fn tune(cx: &mut App, window: &mut Window, visible: usize, bytes_each: usize) {
    let (budget_bytes, max_entries) = cover_budget(visible, bytes_each);
    let inner = Tier::Covers.inner(cx);
    let evicted = inner
        .borrow_mut()
        .set_limits(budget_bytes, max_entries);
    drop_images(evicted, Some(window), cx);
}

pub fn cover_budget(rendered: usize, bytes_each: usize) -> (usize, usize) {
    let bytes_each = bytes_each.max(1);
    let needed = rendered.max(1).saturating_mul(bytes_each).saturating_mul(5) / 4;
    let budget_bytes = needed.clamp(COVER_MIN_BUDGET_BYTES, COVER_MAX_BUDGET_BYTES);
    let max_entries = (budget_bytes / bytes_each).clamp(COVER_MIN_ENTRIES, COVER_MAX_ENTRIES);
    (budget_bytes, max_entries)
}

/// How many covers the tier can still take before it starts evicting.
pub fn room(cx: &mut App) -> usize {
    Tier::Covers.inner(cx).borrow().room()
}

/// Starts a cover load outside the paint path, so a scroll finds it decoded.
pub fn prefetch(cx: &mut App, window: &mut Window, uri: &str) {
    let resource = Resource::Uri(SharedUri::from(uri.to_owned()));
    let inner = Tier::Covers.inner(cx);
    let _ = load_inner(&inner, &resource, window, false, cx);
}

pub struct LruImageCache {
    inner: Rc<RefCell<CacheInner>>,
}

struct CacheInner {
    entries: HashMap<u64, Entry>,
    waiters: Vec<EntityId>,
    tick: u64,
    frame_tick: Option<u64>,
    bytes: usize,
    loads: usize,
    budget_bytes: usize,
    max_entries: usize,
    max_loads: usize,
    scan_resistant: bool,
    encoded: Option<Rc<RefCell<EncodedCache>>>,
}

struct Entry {
    item: Item,
    used: u64,
    bytes: usize,
    protected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum L2Queue {
    Small,
    Main,
}

struct L2Entry {
    bytes: Arc<[u8]>,
    freq: u8,
    queue: L2Queue,
}

struct EncodedCache {
    entries: HashMap<u64, L2Entry>,
    small: VecDeque<u64>,
    main: VecDeque<u64>,
    ghost: VecDeque<u64>,
    ghost_set: HashSet<u64>,
    small_bytes: usize,
    main_bytes: usize,
    budget: usize,
    small_budget: usize,
    max_item_bytes: usize,
}

impl EncodedCache {
    fn new(budget: usize, max_item_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            small: VecDeque::new(),
            main: VecDeque::new(),
            ghost: VecDeque::new(),
            ghost_set: HashSet::new(),
            small_bytes: 0,
            main_bytes: 0,
            budget,
            small_budget: (budget / 10).max(1),
            max_item_bytes,
        }
    }

    fn bytes(&self) -> usize {
        self.small_bytes + self.main_bytes
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn get(&mut self, key: u64) -> Option<Arc<[u8]>> {
        let entry = self.entries.get_mut(&key)?;
        entry.freq = entry.freq.saturating_add(1).min(3);
        Some(Arc::clone(&entry.bytes))
    }

    fn insert(&mut self, key: u64, bytes: Arc<[u8]>) {
        let size = bytes.len();
        if size == 0 || size > self.max_item_bytes || size > self.budget {
            return;
        }
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.freq = entry.freq.saturating_add(1).min(3);
            return;
        }

        while self.bytes() + size > self.budget {
            if !self.evict_one() {
                break;
            }
        }

        let in_ghost = self.ghost_set.remove(&key);
        if in_ghost {
            self.main_bytes += size;
            self.main.push_back(key);
            self.entries.insert(
                key,
                L2Entry {
                    bytes,
                    freq: 0,
                    queue: L2Queue::Main,
                },
            );
        } else {
            self.small_bytes += size;
            self.small.push_back(key);
            self.entries.insert(
                key,
                L2Entry {
                    bytes,
                    freq: 0,
                    queue: L2Queue::Small,
                },
            );
        }
    }

    fn evict_one(&mut self) -> bool {
        if self.small_bytes > self.small_budget || self.main.is_empty() {
            if self.evict_small() {
                return true;
            }
            return self.evict_main();
        }
        if self.evict_main() {
            return true;
        }
        self.evict_small()
    }

    fn evict_small(&mut self) -> bool {
        while let Some(key) = self.small.pop_front() {
            let Some(entry) = self.entries.get_mut(&key) else {
                continue;
            };
            let size = entry.bytes.len();
            self.small_bytes = self.small_bytes.saturating_sub(size);
            if entry.freq > 0 {
                entry.freq = 0;
                entry.queue = L2Queue::Main;
                self.main_bytes += size;
                self.main.push_back(key);
                return true;
            }
            self.entries.remove(&key);
            self.push_ghost(key);
            return true;
        }
        false
    }

    fn evict_main(&mut self) -> bool {
        while let Some(key) = self.main.pop_front() {
            let Some(entry) = self.entries.get_mut(&key) else {
                continue;
            };
            if entry.freq > 0 {
                entry.freq -= 1;
                self.main.push_back(key);
            } else {
                let size = entry.bytes.len();
                self.entries.remove(&key);
                self.main_bytes = self.main_bytes.saturating_sub(size);
                return true;
            }
        }
        false
    }

    fn push_ghost(&mut self, key: u64) {
        if !self.ghost_set.insert(key) {
            return;
        }
        while self.ghost.len() >= L2_GHOST_MAX_ENTRIES {
            if let Some(old) = self.ghost.pop_front() {
                self.ghost_set.remove(&old);
            }
        }
        self.ghost.push_back(key);
    }
}

type ImageResult = Result<Arc<RenderImage>, ImageCacheError>;

enum Item {
    Loading {
        task: Task<()>,
        views: Vec<EntityId>,
        started_frame: Option<u64>,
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

    fn take_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(Ok(image)) => Some(image),
            _ => None,
        }
    }
}

impl CacheInner {
    fn new(
        budget_bytes: usize,
        max_entries: usize,
        max_loads: usize,
        scan_resistant: bool,
        encoded: Option<Rc<RefCell<EncodedCache>>>,
    ) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            entries: HashMap::new(),
            waiters: Vec::new(),
            tick: 0,
            frame_tick: None,
            bytes: 0,
            loads: 0,
            budget_bytes,
            max_entries,
            max_loads,
            scan_resistant,
            encoded,
        }))
    }

    fn complete(
        &mut self,
        key: u64,
        result: ImageResult,
    ) -> (Vec<Arc<RenderImage>>, Vec<EntityId>) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return (Vec::new(), Vec::new());
        };
        let bytes = result.as_ref().map_or(0, |image| decoded_bytes(image));
        let Item::Loading {
            task,
            mut views,
            started_frame,
        } = std::mem::replace(&mut entry.item, Item::Ready(result))
        else {
            unreachable!("a load completes only once")
        };
        task.detach();
        self.loads -= 1;
        self.tick += 1;
        entry.used = self.tick;
        entry.bytes = bytes;
        self.bytes += bytes;
        let evicted = self.evict(Some(key), started_frame);
        for view in self.waiters.drain(..) {
            if !views.contains(&view) {
                views.push(view);
            }
        }
        (evicted, views)
    }

    fn take_all(&mut self) -> Vec<Arc<RenderImage>> {
        let mut images = Vec::new();
        for (_, entry) in std::mem::take(&mut self.entries) {
            if let Some(image) = entry.item.take_image() {
                images.push(image);
            }
        }
        self.waiters.clear();
        self.frame_tick = None;
        self.bytes = 0;
        self.loads = 0;
        images
    }

    fn evict(&mut self, keep: Option<u64>, min_keep_tick: Option<u64>) -> Vec<Arc<RenderImage>> {
        let mut evicted = Vec::new();
        while (self.bytes > self.budget_bytes
            || self.entries.len().saturating_sub(self.loads) > self.max_entries)
            && self.entries.len() > 1
        {
            let over_entries = self.entries.len().saturating_sub(self.loads) > self.max_entries;
            let Some(victim) = self.pick_victim(keep, min_keep_tick, over_entries) else {
                break;
            };
            let Some(entry) = self.entries.remove(&victim) else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(entry.bytes);
            if matches!(entry.item, Item::Loading { .. }) {
                self.loads -= 1;
            }
            if let Some(image) = entry.item.take_image() {
                evicted.push(image);
            }
        }
        evicted
    }

    fn pick_victim(
        &self,
        keep: Option<u64>,
        min_keep_tick: Option<u64>,
        over_entries: bool,
    ) -> Option<u64> {
        let eligible = |key: &u64, entry: &Entry| {
            Some(*key) != keep
                && min_keep_tick.is_none_or(|floor| entry.used < floor)
                && ((over_entries && matches!(entry.item, Item::Ready(_)))
                    || (entry.bytes > 0 && entry.bytes < self.bytes))
        };
        if !self.scan_resistant {
            return self
                .entries
                .iter()
                .filter(|(key, entry)| eligible(key, entry))
                .min_by_key(|(_, entry)| entry.used)
                .map(|(key, _)| *key);
        }

        let (protected_bytes, protected_count) =
            self.entries
                .values()
                .filter(|entry| entry.protected)
                .fold((0usize, 0usize), |(bytes, count), entry| {
                    (bytes + entry.bytes, count + 1)
                });
        let trim_protected = protected_bytes > self.budget_bytes * 3 / 4
            || protected_count > self.max_entries * 3 / 4;

        self.entries
            .iter()
            .filter(|(key, entry)| eligible(key, entry) && entry.protected == trim_protected)
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| *key)
            .or_else(|| {
                self.entries
                    .iter()
                    .filter(|(key, entry)| eligible(key, entry))
                    .min_by_key(|(_, entry)| entry.used)
                    .map(|(key, _)| *key)
            })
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

    fn set_limits(&mut self, budget_bytes: usize, max_entries: usize) -> Vec<Arc<RenderImage>> {
        if self.budget_bytes == budget_bytes && self.max_entries == max_entries {
            return Vec::new();
        }
        self.budget_bytes = budget_bytes;
        self.max_entries = max_entries;
        self.evict(None, None)
    }

    fn begin(
        owner: &Rc<RefCell<Self>>,
        resource: &Resource,
        frame_tick: Option<u64>,
        cx: &mut App,
    ) -> Option<u64> {
        let key = hash(resource);
        let mut cache = owner.borrow_mut();
        cache.tick += 1;
        let used = cache.tick;
        let scan_resistant = cache.scan_resistant;
        if let Some(entry) = cache.entries.get_mut(&key) {
            if scan_resistant
                && matches!(entry.item, Item::Ready(_))
                && used.saturating_sub(entry.used) >= PROMOTE_GAP
            {
                entry.protected = true;
            }
            if let (Some(frame), Item::Loading { started_frame, .. }) = (frame_tick, &mut entry.item)
            {
                *started_frame = Some(frame);
            }
            entry.used = used;
            return Some(key);
        }
        if cache.loads >= cache.max_loads {
            return None;
        }
        let cached_bytes = match resource {
            Resource::Uri(_) => cache
                .encoded
                .as_ref()
                .and_then(|encoded| encoded.borrow_mut().get(key)),
            _ => None,
        };
        let store_l2 = cache.encoded.is_some();
        cache.loads += 1;
        drop(cache);

        let task = spawn_load(
            resource.clone(),
            Rc::downgrade(owner),
            key,
            cached_bytes,
            store_l2,
            cx,
        );
        let mut cache = owner.borrow_mut();
        cache.entries.insert(
            key,
            Entry {
                item: Item::Loading {
                    task,
                    views: Vec::new(),
                    started_frame: frame_tick,
                },
                used,
                bytes: 0,
                protected: false,
            },
        );
        Some(key)
    }
}

fn drop_images(images: Vec<Arc<RenderImage>>, mut window: Option<&mut Window>, cx: &mut App) {
    for image in images {
        cx.drop_image(image.clone(), window.as_deref_mut());
        retire_image(image, cx);
    }
}

fn clear_inner(inner: &Rc<RefCell<CacheInner>>, cx: &mut App) {
    let images = inner.borrow_mut().take_all();
    drop_images(images, None, cx);
}

fn load_inner(
    inner: &Rc<RefCell<CacheInner>>,
    resource: &Resource,
    window: &mut Window,
    pin: bool,
    cx: &mut App,
) -> Option<ImageResult> {
    let frame_tick = if pin {
        let (tick, close_frame) = {
            let mut cache = inner.borrow_mut();
            match cache.frame_tick {
                Some(tick) => (tick, false),
                None => {
                    let tick = cache.tick + 1;
                    cache.frame_tick = Some(tick);
                    (tick, true)
                }
            }
        };
        if close_frame {
            let weak = Rc::downgrade(inner);
            cx.defer(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.borrow_mut().frame_tick = None;
                }
            });
        }
        Some(tick)
    } else {
        None
    };

    let Some(key) = CacheInner::begin(inner, resource, frame_tick, cx) else {
        let view = window.current_view();
        let mut cache = inner.borrow_mut();
        if !cache.waiters.contains(&view) {
            cache.waiters.push(view);
        }
        return None;
    };
    let mut cache = inner.borrow_mut();
    let entry = cache.entries.get_mut(&key).expect("begun entry");
    match &mut entry.item {
        Item::Ready(result) => Some(result.clone()),
        Item::Loading { views, .. } => {
            let view = window.current_view();
            if !views.contains(&view) {
                views.push(view);
            }
            None
        }
    }
}

impl LruImageCache {
    fn from_inner(cx: &mut App, inner: Rc<RefCell<CacheInner>>) -> Entity<Self> {
        cx.new(|cx| {
            cx.on_release(|cache: &mut Self, cx| cache.clear(cx))
                .detach();

            Self { inner }
        })
    }

    #[cfg(test)]
    fn with_limits(
        cx: &mut App,
        budget_bytes: usize,
        max_entries: usize,
        max_loads: usize,
    ) -> Entity<Self> {
        Self::from_inner(
            cx,
            CacheInner::new(budget_bytes, max_entries, max_loads, false, None),
        )
    }

    /// Drops every decoded image and cancels the decodes still in flight.
    pub fn clear(&mut self, cx: &mut App) {
        clear_inner(&self.inner, cx);
    }

    /// Returns an image that has finished decoding, without starting a load.
    pub fn get(&self, uri: &str) -> Option<Arc<RenderImage>> {
        let resource = Resource::Uri(SharedUri::from(uri.to_owned()));
        let key = hash(&resource);
        self.inner
            .borrow()
            .entries
            .get(&key)?
            .item
            .get()?
            .as_ref()
            .ok()
            .cloned()
    }
}

impl ImageCache for LruImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        load_inner(&self.inner, resource, window, true, cx)
    }
}

fn finish_load(
    owner: &Weak<RefCell<CacheInner>>,
    key: u64,
    result: ImageResult,
    l2_bytes: Option<Arc<[u8]>>,
    cx: &mut App,
) {
    let Some(inner) = owner.upgrade() else {
        return;
    };
    let (evicted, views) = {
        let mut cache = inner.borrow_mut();
        if result.is_ok()
            && let Some(bytes) = l2_bytes
            && let Some(encoded) = &cache.encoded
        {
            encoded.borrow_mut().insert(key, bytes);
        }
        cache.complete(key, result)
    };
    drop_images(evicted, None, cx);
    for view in views {
        cx.notify(view);
    }
}

fn spawn_load(
    resource: Resource,
    owner: Weak<RefCell<CacheInner>>,
    key: u64,
    cached_bytes: Option<Arc<[u8]>>,
    store_l2: bool,
    cx: &mut App,
) -> Task<()> {
    match resource {
        Resource::Uri(uri) => {
            let svg_renderer = cx.svg_renderer();
            let executor = cx.background_executor().clone();
            if let Some(bytes) = cached_bytes {
                return cx.spawn(async move |cx| {
                    let result = decode_async(bytes, svg_renderer, &executor).await;
                    cx.update(|cx| finish_load(&owner, key, result, None, cx));
                });
            }
            let client = cx.http_client();
            cx.spawn(async move |cx| {
                let (result, l2_bytes) = match fetch_uri(&client, &uri).await {
                    Ok(bytes) => {
                        let l2_bytes = (store_l2 && bytes.len() <= L2_MAX_ITEM_BYTES)
                            .then(|| Arc::clone(&bytes));
                        let result = decode_async(bytes, svg_renderer, &executor).await;
                        (result, l2_bytes)
                    }
                    Err(error) => (Err(error), None),
                };
                cx.update(|cx| finish_load(&owner, key, result, l2_bytes, cx));
            })
        }
        Resource::Path(path) => {
            let svg_renderer = cx.svg_renderer();
            let executor = cx.background_executor().clone();
            let path = path.to_path_buf();
            cx.spawn(async move |cx| {
                let result = decode_path_async(path, svg_renderer, &executor).await;
                cx.update(|cx| finish_load(&owner, key, result, None, cx));
            })
        }
        Resource::Embedded(_) => {
            let future = ImgResourceLoader::load(resource, cx);
            let decode = cx.background_executor().spawn(future);
            cx.spawn(async move |cx| {
                let result = decode.await;
                cx.update(|cx| finish_load(&owner, key, result, None, cx));
            })
        }
    }
}

async fn fetch_uri(
    client: &Arc<dyn gpui_kit::http_client::HttpClient>,
    uri: &SharedUri,
) -> Result<Arc<[u8]>, ImageCacheError> {
    let mut response = client
        .get(uri.as_ref(), ().into(), true)
        .await
        .map_err(ImageCacheError::from)?;
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .map_err(ImageCacheError::from)?;
    if !response.status().is_success() {
        let mut text = String::from_utf8_lossy(&body).into_owned();
        let first_line = text.lines().next().unwrap_or("").trim_end();
        text.truncate(first_line.len());
        return Err(ImageCacheError::BadStatus {
            uri: uri.clone(),
            status: response.status(),
            body: text,
        });
    }
    Ok(Arc::from(body))
}

async fn decode_async(
    bytes: Arc<[u8]>,
    svg_renderer: SvgRenderer,
    executor: &BackgroundExecutor,
) -> ImageResult {
    if executor.is_test() {
        return executor
            .spawn(async move { decode_bytes(bytes, &svg_renderer) })
            .await;
    }
    let (tx, rx) = oneshot::channel();
    DecodePool::global().push_decode(DecodeJob::Bytes {
        bytes,
        svg_renderer,
        reply: tx,
    });
    rx.await
        .unwrap_or_else(|_| Err(ImageCacheError::Asset("image decode cancelled".into())))
}

async fn decode_path_async(
    path: PathBuf,
    svg_renderer: SvgRenderer,
    executor: &BackgroundExecutor,
) -> ImageResult {
    if executor.is_test() {
        return executor
            .spawn(async move {
                let bytes = std::fs::read(&path).map_err(ImageCacheError::from)?;
                decode_bytes(Arc::from(bytes), &svg_renderer)
            })
            .await;
    }
    let (tx, rx) = oneshot::channel();
    DecodePool::global().push_decode(DecodeJob::Path {
        path,
        svg_renderer,
        reply: tx,
    });
    rx.await
        .unwrap_or_else(|_| Err(ImageCacheError::Asset("image decode cancelled".into())))
}

fn retire_image(image: Arc<RenderImage>, cx: &App) {
    if !cx.background_executor().is_test() {
        DecodePool::global().push_drop(image);
    }
}

enum DecodeJob {
    Bytes {
        bytes: Arc<[u8]>,
        svg_renderer: SvgRenderer,
        reply: oneshot::Sender<ImageResult>,
    },
    Path {
        path: PathBuf,
        svg_renderer: SvgRenderer,
        reply: oneshot::Sender<ImageResult>,
    },
}

struct DecodeQueue {
    drops: Vec<Arc<RenderImage>>,
    decodes: VecDeque<DecodeJob>,
}

// Keep decoded pixel allocations on a tiny fixed pool instead of spraying them
// across every GPUI background worker; mimalloc returns pages to the OS as soon
// as the allocating threads drop retired images and collect their heaps.
struct DecodePool {
    queue: Mutex<DecodeQueue>,
    ready: Condvar,
}

impl DecodePool {
    fn global() -> &'static Self {
        static POOL: OnceLock<DecodePool> = OnceLock::new();
        static STARTED: OnceLock<()> = OnceLock::new();
        let pool = POOL.get_or_init(|| Self {
            queue: Mutex::new(DecodeQueue {
                drops: Vec::new(),
                decodes: VecDeque::new(),
            }),
            ready: Condvar::new(),
        });
        STARTED.get_or_init(|| {
            for index in 0..DECODE_THREADS {
                let _ = std::thread::Builder::new()
                    .name(format!("img-decode-{index}"))
                    .spawn(move || pool.worker_loop());
            }
        });
        pool
    }

    fn push_decode(&self, job: DecodeJob) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.decodes.push_back(job);
        self.ready.notify_one();
    }

    fn push_drop(&self, image: Arc<RenderImage>) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.drops.push(image);
        self.ready.notify_one();
    }

    fn worker_loop(&self) {
        loop {
            let (drops, job, drained) = {
                let mut queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                while queue.drops.is_empty() && queue.decodes.is_empty() {
                    queue = self
                        .ready
                        .wait(queue)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                let drops = std::mem::take(&mut queue.drops);
                let job = queue.decodes.pop_back();
                let drained = queue.drops.is_empty() && queue.decodes.is_empty();
                (drops, job, drained)
            };
            drop(drops);
            if let Some(job) = job {
                match job {
                    DecodeJob::Bytes {
                        bytes,
                        svg_renderer,
                        reply,
                    } => {
                        if !reply.is_canceled() {
                            let _ = reply.send(decode_bytes(bytes, &svg_renderer));
                        }
                    }
                    DecodeJob::Path {
                        path,
                        svg_renderer,
                        reply,
                    } => {
                        if !reply.is_canceled() {
                            let result = std::fs::read(&path)
                                .map_err(ImageCacheError::from)
                                .and_then(|bytes| decode_bytes(Arc::from(bytes), &svg_renderer));
                            let _ = reply.send(result);
                        }
                    }
                }
            }
            if drained {
                crate::memory::collect_thread_heap();
            }
        }
    }
}

fn decode_bytes(bytes: Arc<[u8]>, svg_renderer: &SvgRenderer) -> ImageResult {
    let Ok(format) = image::guess_format(&bytes) else {
        return svg_renderer
            .render_single_frame(&bytes, 1.0)
            .map_err(ImageCacheError::from);
    };

    match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(&*bytes))?;
            let frames = decode_animated_frames(decoder)?;
            drop(bytes);
            Ok(Arc::new(RenderImage::new(frames)))
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(&*bytes))?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
                let frames = decode_animated_frames(decoder)?;
                drop(bytes);
                Ok(Arc::new(RenderImage::new(frames)))
            } else {
                let frame = decode_static_decoder(decoder)?;
                drop(bytes);
                Ok(Arc::new(RenderImage::new([frame])))
            }
        }
        _ => {
            let decoder = ImageReader::with_format(Cursor::new(&*bytes), format)
                .into_decoder()
                .map_err(ImageCacheError::from)?;
            let frame = decode_static_decoder(decoder)?;
            drop(bytes);
            Ok(Arc::new(RenderImage::new([frame])))
        }
    }
}

fn decode_static_decoder(mut decoder: impl image::ImageDecoder) -> Result<Frame, ImageCacheError> {
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let bgra = dynamic_to_bgra8(image);
    Ok(Frame::new(bgra))
}

fn dynamic_to_bgra8(image: DynamicImage) -> RgbaImage {
    match image {
        DynamicImage::ImageRgb8(rgb) => {
            let (width, height) = rgb.dimensions();
            let raw = rgb.into_raw();
            let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for &[r, g, b] in raw.as_chunks::<3>().0 {
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
            RgbaImage::from_raw(width, height, bgra).expect("matching bgra buffer")
        }
        DynamicImage::ImageRgba8(mut rgba) => {
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            rgba
        }
        other => {
            let mut rgba = other.into_rgba8();
            for pixel in rgba.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            rgba
        }
    }
}

fn decode_animated_frames<'a>(
    decoder: impl image::AnimationDecoder<'a>,
) -> Result<Vec<Frame>, ImageCacheError> {
    let mut frames = Vec::new();
    for mut frame in decoder.into_frames().flatten() {
        for pixel in frame.buffer_mut().as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        frames.push(frame);
    }
    if frames.is_empty() {
        return Err(ImageCacheError::Asset("image has no valid frames".into()));
    }
    Ok(frames)
}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|index| image.as_bytes(index))
        .map(<[u8]>::len)
        .sum()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::BoxFuture;
    use gpui_kit::http_client::{AsyncBody, HttpClient, Url, http};
    use gpui_kit::{RenderImage, Resource, Result as GpuiResult, SharedUri, TestAppContext};
    use image::{DynamicImage, Frame, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

    use super::{
        CacheInner, EncodedCache, L2Queue, LruImageCache, PROMOTE_GAP, Tier, clear_playback,
        cover_budget, decoded_bytes, dynamic_to_bgra8, encoded_stats, init,
    };

    #[test]
    fn converts_rgb_and_rgba_directly_to_bgra() {
        let rgb = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 1, Rgb([10, 20, 30])));
        let bgra = dynamic_to_bgra8(rgb);
        assert_eq!(bgra.as_raw(), &[30, 20, 10, 255, 30, 20, 10, 255]);

        let rgba = DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 4])));
        let bgra = dynamic_to_bgra8(rgba);
        assert_eq!(bgra.as_raw(), &[3, 2, 1, 4]);
    }

    #[test]
    fn tiers_index_and_bound_decoded_bytes() {
        for (index, tier) in Tier::ALL.iter().enumerate() {
            assert_eq!(*tier as usize, index);
        }

        let frame = Frame::new(RgbaImage::from_pixel(40, 30, Rgba([0, 0, 0, 0])));
        let image = RenderImage::new([frame]);
        assert_eq!(decoded_bytes(&image), 40 * 30 * 4);

        let (budget, entries) = Tier::Storyboards.limits();
        assert_eq!(entries, 1);
        assert!(budget <= 16 * 1024 * 1024);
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
            let started = cx.update(|cx| {
                let inner = std::rc::Rc::clone(&cache.read(cx).inner);
                CacheInner::begin(&inner, &resource, None, cx).is_some()
            });
            assert_eq!(started, index < 3);
        }

        let (loads, entries) = cx.update(|cx| {
            let inner = cache.read(cx).inner.borrow();
            (inner.loads, inner.entries.len())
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
        RgbaImage::from_pixel(480, 270, Rgba([17, 23, 42, 255]))
            .save(&fixture)
            .expect("fixture");
        let (budget, limit) = Tier::Covers.limits();
        let batch = Tier::Covers.max_loads();
        let cache = cx.update(|cx| LruImageCache::with_limits(cx, budget, limit, batch));
        let mut keys = Vec::new();
        for _ in 0..10 {
            cx.update(|cx| {
                let inner = std::rc::Rc::clone(&cache.read(cx).inner);
                for _ in 0..batch {
                    let path = dir.join(format!("{}.png", keys.len()));
                    std::fs::hard_link(&fixture, &path).expect("fixture link");
                    keys.push(
                        CacheInner::begin(&inner, &Resource::Path(path.into()), None, cx)
                            .expect("slot"),
                    );
                }
            });
            cx.run_until_parked();
        }
        std::fs::remove_dir_all(dir).expect("remove fixtures");
        cx.update(|cx| {
            let cache = cache.read(cx).inner.borrow();
            let resident: usize = cache
                .entries
                .values()
                .map(|entry| decoded_bytes(entry.item.get().unwrap().as_ref().unwrap()))
                .sum();
            let tile = 480 * 270 * 4;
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
            let inner = std::rc::Rc::clone(&cache.read(cx).inner);
            let key = CacheInner::begin(&inner, &missing, None, cx).expect("first load");
            assert_eq!(CacheInner::begin(&inner, &missing, None, cx), Some(key));
            assert_eq!(inner.borrow().loads, 1);
            cache.update(cx, |cache, cx| cache.clear(cx));
            assert_eq!(CacheInner::begin(&inner, &missing, None, cx), Some(key));
            key
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let cache = cache.read(cx).inner.borrow();
            assert_eq!((cache.loads, cache.bytes), (0, 0));
            assert!(matches!(cache.entries[&key].item.get(), Some(Err(_))));
        });
    }

    #[test]
    fn sizes_the_cover_budget_from_the_screen() {
        let megabyte = 1024 * 1024;

        let (budget, entries) = cover_budget(24, 512 * 1024);
        assert_eq!(budget, 16 * megabyte);
        assert_eq!(entries, 32);

        let (budget, entries) = cover_budget(60, 512 * 1024);
        assert_eq!(budget, 37 * megabyte + 512 * 1024);
        assert!(entries >= 60);

        let (budget, _) = cover_budget(80, 2 * megabyte);
        assert_eq!(budget, 48 * megabyte);

        let (budget, entries) = cover_budget(0, 0);
        assert_eq!(budget, 16 * megabyte);
        assert_eq!(entries, 192);
    }

    #[test]
    fn encoded_s3_fifo_shields_hot_items_from_scans_and_promotes_ghosts() {
        let mut l2 = EncodedCache::new(1000, 200);
        let blob = |len: usize, tag: u8| Arc::<[u8]>::from(vec![tag; len]);

        l2.insert(1, blob(100, 1));
        assert!(l2.get(1).is_some(), "warm item hit in small queue");

        for key in 10..60 {
            l2.insert(key, blob(100, key as u8));
        }
        assert!(l2.bytes() <= 1000);
        assert!(
            l2.get(1).is_some(),
            "hot item must promote to main and survive a one-shot scan"
        );
        assert_eq!(l2.entries[&1].queue, L2Queue::Main);

        l2.insert(99, blob(201, 9));
        assert!(l2.get(99).is_none(), "oversized item must not enter L2");

        l2.insert(200, blob(100, 2));
        for key in 201..210 {
            l2.insert(key, blob(100, 3));
        }
        assert!(l2.get(200).is_none(), "cold item evicted from small");
        l2.insert(200, blob(100, 2));
        assert_eq!(
            l2.entries[&200].queue,
            L2Queue::Main,
            "re-inserted ghost key must jump directly to main"
        );
    }

    #[gpui_kit::test]
    fn scan_resistant_l1_keeps_protected_entries_across_scan(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let dir = std::env::temp_dir().join(format!("rigili-slru-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let fixture = dir.join("avatar.png");
        RgbaImage::from_pixel(16, 16, Rgba([1, 2, 3, 255]))
            .save(&fixture)
            .expect("fixture");

        let inner = CacheInner::new(16 * 16 * 4 * 4, 4, 8, true, None);
        let cache = cx.update(|cx| LruImageCache::from_inner(cx, Rc::clone(&inner)));

        let hot_path = dir.join("hot.png");
        std::fs::hard_link(&fixture, &hot_path).expect("hot link");
        let hot_res = Resource::Path(hot_path.into());
        let hot_key =
            cx.update(|cx| CacheInner::begin(&inner, &hot_res, None, cx).expect("hot slot"));
        cx.run_until_parked();

        cx.update(|cx| {
            inner.borrow_mut().tick += PROMOTE_GAP;
            assert_eq!(CacheInner::begin(&inner, &hot_res, None, cx), Some(hot_key));
            assert!(inner.borrow().entries[&hot_key].protected);
        });

        for index in 0..12 {
            let path = dir.join(format!("scan-{index}.png"));
            std::fs::hard_link(&fixture, &path).expect("scan link");
            let res = Resource::Path(path.into());
            cx.update(|cx| {
                CacheInner::begin(&inner, &res, None, cx).expect("scan slot");
            });
            cx.run_until_parked();
        }

        cx.update(|_| {
            assert!(
                inner.borrow().entries.contains_key(&hot_key),
                "protected hot entry must survive a one-shot scan"
            );
        });

        drop(cache);
        cx.run_until_parked();
        std::fs::remove_dir_all(&dir).ok();
    }

    struct CountingHttpClient {
        body: Vec<u8>,
        requests: Arc<AtomicUsize>,
    }

    impl HttpClient for CountingHttpClient {
        fn user_agent(&self) -> Option<&http::HeaderValue> {
            None
        }

        fn proxy(&self) -> Option<&Url> {
            None
        }

        fn send(
            &self,
            _req: http::Request<AsyncBody>,
        ) -> BoxFuture<'static, GpuiResult<http::Response<AsyncBody>>> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            let body = self.body.clone();
            Box::pin(async move {
                Ok(http::Response::builder()
                    .status(200)
                    .body(AsyncBody::from_bytes(body.into()))?)
            })
        }
    }

    #[gpui_kit::test]
    fn playback_clear_drops_l1_emotes_while_l2_avoids_second_network_fetch(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        cx.update(init);

        let mut png = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([9, 8, 7, 255])))
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .expect("encode png");
        let requests = Arc::new(AtomicUsize::new(0));
        let client = Arc::new(CountingHttpClient {
            body: png,
            requests: Arc::clone(&requests),
        });
        cx.update(|cx| cx.set_http_client(client));

        let uri = SharedUri::from("https://i0.hdslb.com/bfs/emote/doge.png@64w.webp");
        let resource = Resource::Uri(uri.clone());

        cx.update(|cx| {
            let emotes = Tier::Emotes.inner(cx);
            assert!(CacheInner::begin(&emotes, &resource, None, cx).is_some());
        });
        cx.run_until_parked();

        assert_eq!(requests.load(Ordering::Relaxed), 1);
        cx.update(|cx| {
            assert!(Tier::Emotes.cached(cx).read(cx).get(uri.as_ref()).is_some());
            assert_eq!(encoded_stats(cx).1, 1);
            clear_playback(cx);
            assert!(Tier::Emotes.cached(cx).read(cx).get(uri.as_ref()).is_none());
            assert_eq!(
                encoded_stats(cx).1,
                1,
                "closing playback must retain encoded L2 bytes"
            );
            let emotes = Tier::Emotes.inner(cx);
            assert!(CacheInner::begin(&emotes, &resource, None, cx).is_some());
        });
        cx.run_until_parked();

        assert_eq!(
            requests.load(Ordering::Relaxed),
            1,
            "second decode must hit L2 without another HTTP request"
        );
        cx.update(|cx| {
            assert!(Tier::Emotes.cached(cx).read(cx).get(uri.as_ref()).is_some());
        });
    }

    #[gpui_kit::test]
    fn oversized_visible_gif_does_not_thrash_with_sibling_pictures(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::sync::Mutex;

        use gpui_kit::prelude::*;
        use gpui_kit::test::TestWindowExt;
        use gpui_kit::{
            Bounds, Context, Entity, ImageCache, IntoElement, Render, Window, WindowBounds,
            WindowOptions, div, open_window, px, size,
        };
        use image::codecs::gif::GifEncoder;

        struct MapHttpClient {
            bodies: HashMap<String, Vec<u8>>,
            counts: Arc<Mutex<HashMap<String, usize>>>,
        }

        impl HttpClient for MapHttpClient {
            fn user_agent(&self) -> Option<&http::HeaderValue> {
                None
            }

            fn proxy(&self) -> Option<&Url> {
                None
            }

            fn send(
                &self,
                req: http::Request<AsyncBody>,
            ) -> BoxFuture<'static, GpuiResult<http::Response<AsyncBody>>> {
                let uri = req.uri().to_string();
                *self.counts.lock().unwrap().entry(uri.clone()).or_insert(0) += 1;
                let body = self.bodies.get(&uri).cloned().unwrap_or_default();
                Box::pin(async move {
                    Ok(http::Response::builder()
                        .status(200)
                        .body(AsyncBody::from_bytes(body.into()))?)
                })
            }
        }

        struct GalleryView {
            cache: Entity<LruImageCache>,
            uris: Vec<SharedUri>,
        }

        impl Render for GalleryView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                for uri in &self.uris {
                    let resource = Resource::Uri(uri.clone());
                    let _ = self
                        .cache
                        .update(cx, |cache, cx| cache.load(&resource, window, cx));
                }
                div().size_full()
            }
        }

        cx.update(gpui_kit::init);

        let mut gif_bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut gif_bytes);
            for i in 0..6u8 {
                let frame = Frame::new(RgbaImage::from_pixel(16, 16, Rgba([i * 40, 20, 30, 255])));
                encoder.encode_frame(frame).expect("encode gif frame");
            }
        }
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(16, 16, Rgba([1, 2, 3, 255])))
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode png");

        let gif_uri = SharedUri::from("https://i0.hdslb.com/bfs/new_dyn/anim.gif@160w.webp");
        let still_a = SharedUri::from("https://i0.hdslb.com/bfs/new_dyn/still-a.jpg@160w.webp");
        let still_b = SharedUri::from("https://i0.hdslb.com/bfs/new_dyn/still-b.jpg@160w.webp");

        let mut bodies = HashMap::new();
        bodies.insert(gif_uri.to_string(), gif_bytes);
        bodies.insert(still_a.to_string(), png_bytes.clone());
        bodies.insert(still_b.to_string(), png_bytes);
        let counts = Arc::new(Mutex::new(HashMap::new()));
        cx.update(|cx| {
            cx.set_http_client(Arc::new(MapHttpClient {
                bodies,
                counts: Arc::clone(&counts),
            }));
        });

        let budget = 4096;
        let l2 = Rc::new(RefCell::new(EncodedCache::new(64 * 1024, 32 * 1024)));
        let inner = CacheInner::new(budget, 8, 8, false, Some(l2));
        let cache = cx.update(|cx| LruImageCache::from_inner(cx, Rc::clone(&inner)));

        let (window, view) = cx.update(|cx| {
            open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(320.), px(240.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|_| GalleryView {
                        cache: cache.clone(),
                        uris: vec![gif_uri.clone(), still_a.clone()],
                    })
                },
            )
            .expect("open gallery window")
        });

        for _ in 0..4 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("render frame");
            cx.run_until_parked();
        }

        cx.update(|cx| {
            let cache = cache.read(cx);
            assert!(
                cache.get(gif_uri.as_ref()).is_some(),
                "visible oversized GIF must stay resident alongside sibling pictures"
            );
            assert!(
                cache.get(still_a.as_ref()).is_some(),
                "visible sibling picture must not be evicted by oversized GIF"
            );
        });
        assert_eq!(counts.lock().unwrap().get(gif_uri.as_ref()), Some(&1));
        assert_eq!(counts.lock().unwrap().get(still_a.as_ref()), Some(&1));

        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.uris = vec![still_b.clone()];
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("render scrolled frame");
        cx.run_until_parked();

        cx.update(|cx| {
            let cache_ref = cache.read(cx);
            assert!(
                cache_ref.get(gif_uri.as_ref()).is_none(),
                "off-screen oversized GIF must be evicted once scrolled away"
            );
            assert!(cache_ref.get(still_b.as_ref()).is_some());
            assert!(inner.borrow().bytes <= budget);
        });
    }
}

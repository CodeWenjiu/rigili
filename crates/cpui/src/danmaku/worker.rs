use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_callback, wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::WpPresentation,
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::native::CachedBuffer;

use super::{
    Hit, Item,
    atlas::{AtlasRect, ShelfAtlas},
    common::DanmakuClock,
    raster::StripRasterizer,
    vk::{DRM_FORMAT_ARGB8888, DanmakuVk, QuadInstance, SLOTS},
};

const FALLBACK_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const MIN_FRAME_NS: u32 = 1_000_000_000 / 90;
const OCCLUDED_POLL_INTERVAL: Duration = Duration::from_millis(40);
const OCCLUDED_AFTER_FRAMES: u32 = 4;
const SLOT_WAIT_INTERVAL: Duration = Duration::from_millis(4);
const IDLE_RELEASE: Duration = Duration::from_secs(5);

fn frame_interval(refresh_ns: u32) -> Duration {
    if !(1_000_000..=50_000_000).contains(&refresh_ns) {
        return FALLBACK_INTERVAL;
    }
    let refresh = Duration::from_nanos(u64::from(refresh_ns));
    let ticks = MIN_FRAME_NS.div_ceil(refresh_ns);
    refresh * ticks
}

struct CachedStrip {
    rect: AtlasRect,
    logical_width: f32,
    pad_x: f32,
    pad_y: f32,
}

struct StripSlot {
    revision: u64,
    font_size_bits: u32,
    color: u32,
    strip: Option<CachedStrip>,
}

struct StripCache {
    atlas: ShelfAtlas,
    slots: HashMap<u64, StripSlot>,
    revision: Option<u64>,
    scale: f32,
}

impl StripCache {
    fn new() -> Self {
        Self {
            atlas: ShelfAtlas::new(),
            slots: HashMap::new(),
            revision: None,
            scale: 0.,
        }
    }

    fn sync(
        &mut self,
        items: &[Item],
        revision: u64,
        scale: f32,
        mut upload: impl FnMut(&Item, &mut ShelfAtlas) -> Result<Option<CachedStrip>, String>,
    ) -> Result<(), String> {
        if self.scale != scale {
            self.atlas.reset();
            self.slots.clear();
            self.scale = scale;
        } else if self.revision == Some(revision) {
            return Ok(());
        }
        for item in items {
            if let Some(slot) = self.slots.get_mut(&item.uid)
                && slot.font_size_bits == item.font_size.to_bits()
                && slot.color == item.color
            {
                slot.revision = revision;
            }
        }
        self.slots.retain(|_, slot| {
            let keep = slot.revision == revision;
            if !keep && let Some(strip) = &slot.strip {
                self.atlas.free(strip.rect);
            }
            keep
        });
        for item in items {
            if let Entry::Vacant(entry) = self.slots.entry(item.uid) {
                // 图集满时记住未入场的弹幕，避免后续帧在屏幕中间补画。
                entry.insert(StripSlot {
                    revision,
                    font_size_bits: item.font_size.to_bits(),
                    color: item.color,
                    strip: upload(item, &mut self.atlas)?,
                });
            }
        }
        self.revision = Some(revision);
        Ok(())
    }

    fn get(&self, uid: u64) -> Option<&CachedStrip> {
        self.slots.get(&uid)?.strip.as_ref()
    }
}

pub(super) struct SharedState {
    stop: bool,
    pub(super) visible: bool,
    clear_surface: bool,
    pub(super) dirty: bool,
    pub(super) immediate: bool,
    pub(super) surface_size: (u32, u32),
    pub(super) logical_size: (f32, f32),
    pub(super) scale: f32,
    pub(super) opacity: f32,
    pub(super) clock: DanmakuClock,
    pub(super) items: Vec<Item>,
    pub(super) items_revision: u64,
    pub(super) presented: Vec<Hit>,
}

pub(super) struct WorkerSignal {
    pub(super) state: Mutex<SharedState>,
    pub(super) wake: Condvar,
}

pub(super) type Startup = mpsc::Receiver<Result<(), String>>;

pub(super) struct DanmakuWorkerHandle {
    pub(super) signal: Arc<WorkerSignal>,
    thread: Option<JoinHandle<()>>,
}

impl DanmakuWorkerHandle {
    pub(super) fn spawn(
        connection: Connection,
        surface: WlSurface,
        viewport: WpViewport,
    ) -> Result<(Self, Startup), String> {
        let signal = Arc::new(WorkerSignal {
            state: Mutex::new(SharedState {
                stop: false,
                visible: false,
                clear_surface: false,
                dirty: false,
                immediate: false,
                surface_size: (0, 0),
                logical_size: (0.0, 0.0),
                scale: 1.,
                opacity: 1.0,
                clock: DanmakuClock::default(),
                items: Vec::new(),
                items_revision: 0,
                presented: Vec::new(),
            }),
            wake: Condvar::new(),
        });

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker_signal = signal.clone();

        let thread = thread::Builder::new()
            .name("rigili-danmaku".into())
            .spawn(move || run_worker(connection, surface, viewport, worker_signal, ready_tx))
            .map_err(|error| error.to_string())?;
        Ok((
            Self {
                signal,
                thread: Some(thread),
            },
            ready_rx,
        ))
    }

    pub(super) fn failed(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(super) fn clear(&self) {
        {
            let mut state = self.signal.state.lock().unwrap_or_else(|e| e.into_inner());
            state.visible = false;
            state.items.clear();
            state.presented.clear();
            state.items_revision = state.items_revision.wrapping_add(1);
            state.clock = DanmakuClock::default();
            state.clear_surface = true;
        }
        self.signal.wake.notify_one();
    }
}

impl Drop for DanmakuWorkerHandle {
    fn drop(&mut self) {
        {
            let mut state = self
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stop = true;
            state.immediate = true;
        }
        self.signal.wake.notify_one();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

struct WaylandState {
    in_flight: [Option<u64>; SLOTS],
    frame_pending: bool,
    interval: Duration,
    failed: bool,
    argb8888_modifiers: Vec<u64>,
}

delegate_noop!(WaylandState: ignore WpPresentation);

impl Dispatch<WpPresentationFeedback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation_feedback::Event::Presented { refresh, .. } = event {
            state.interval = frame_interval(refresh);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
            && format == DRM_FORMAT_ARGB8888
        {
            let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
            if modifier != DRM_FORMAT_MOD_INVALID && !state.argb8888_modifiers.contains(&modifier) {
                state.argb8888_modifiers.push(modifier);
            }
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_linux_buffer_params_v1::Event::Failed) {
            state.failed = true;
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, (usize, u64)> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &(slot, generation): &(usize, u64),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && state.in_flight[slot] == Some(generation)
        {
            state.in_flight[slot] = None;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_pending = false;
        }
    }
}

fn run_worker(
    connection: Connection,
    surface: WlSurface,
    viewport: WpViewport,
    signal: Arc<WorkerSignal>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let (globals, mut queue): (_, EventQueue<WaylandState>) = match registry_queue_init(&connection)
    {
        Ok(pair) => pair,
        Err(error) => {
            let _ = ready_tx.send(Err(format!("wayland registry: {error}")));
            return;
        }
    };
    let qh = queue.handle();
    let dmabuf = globals.bind::<ZwpLinuxDmabufV1, WaylandState, ()>(&qh, 2..=3, ());
    let dmabuf = match dmabuf {
        Ok(dmabuf) => dmabuf,
        Err(error) => {
            globals.destroy();
            let _ = ready_tx.send(Err(format!("linux-dmabuf unavailable: {error}")));
            return;
        }
    };
    let mut wl_state = WaylandState {
        in_flight: [None; SLOTS],
        frame_pending: false,
        interval: FALLBACK_INTERVAL,
        failed: false,
        argb8888_modifiers: Vec::new(),
    };

    if queue.roundtrip(&mut wl_state).is_err() || wl_state.argb8888_modifiers.is_empty() {
        globals.destroy();
        dmabuf.destroy();
        let _ = connection.flush();
        let _ = ready_tx.send(Err("no usable Wayland ARGB8888 modifiers".into()));
        return;
    }

    let mut gpu = match DanmakuVk::new(&wl_state.argb8888_modifiers) {
        Ok(gpu) => gpu,
        Err(error) => {
            globals.destroy();
            dmabuf.destroy();
            let _ = connection.flush();
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    let presentation = globals.bind::<WpPresentation, _, _>(&qh, 1..=2, ()).ok();
    globals.destroy();
    let mut next_feedback_at = Instant::now();
    let mut rasterizer = None::<StripRasterizer>;
    let mut cache = StripCache::new();
    let mut destination = (0, 0);
    let mut buffers: [Option<CachedBuffer>; SLOTS] = std::array::from_fn(|_| None);

    let _ = ready_tx.send(Ok(()));

    let mut local_items: Vec<Item> = Vec::new();
    let mut local_revision = u64::MAX;
    let mut instances: Vec<QuadInstance> = Vec::with_capacity(128);
    let mut hits = Vec::new();
    let mut next_frame_at = Instant::now();
    let mut last_commit_at = Instant::now();
    let mut full_damage_pending = true;

    loop {
        let (forced_redraw, surface_size, logical_size, scale, opacity, clock) = {
            let mut state = signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if state.stop {
                    break;
                }
                if state.clear_surface {
                    state.clear_surface = false;
                    drop(state);
                    surface.attach(None, 0, 0);
                    surface.commit();
                    buffers.fill_with(|| None);
                    gpu.release_textures();
                    cache = StripCache::new();
                    local_items.clear();
                    local_revision = u64::MAX;
                    if let Some(rasterizer) = &mut rasterizer {
                        rasterizer.clear_glyph_cache();
                    }
                    wl_state.in_flight = [None; SLOTS];
                    wl_state.frame_pending = false;
                    full_damage_pending = true;
                    let _ = connection.flush();
                    state = signal
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                if state.items.is_empty() && (!state.visible || !state.dirty) && rasterizer.is_some() {
                    let remaining = IDLE_RELEASE.saturating_sub(last_commit_at.elapsed());
                    if remaining.is_zero() {
                        rasterizer = None;
                        state.clear_surface = gpu.has_surface();
                    } else {
                        (state, _) = signal.wake.wait_timeout(state, remaining)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    continue;
                }
                if !state.visible || state.surface_size.0 == 0 || state.surface_size.1 == 0 {
                    state = signal
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                let has_scrolling = state
                    .items
                    .iter()
                    .any(|item| item.pinned_at.is_none() && item.scrolling());
                let animating = state.clock.playing() && has_scrolling;
                if !state.dirty && !state.immediate && !animating {
                    state = signal
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                if animating && !state.immediate {
                    let now = Instant::now();
                    if now < next_frame_at {
                        let wait = next_frame_at - now;
                        let (next_state, _) = signal
                            .wake
                            .wait_timeout(state, wait)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state = next_state;
                        continue;
                    }
                }
                break;
            }
            if state.stop {
                break;
            }
            if state.items_revision != local_revision {
                local_items.clone_from(&state.items);
                local_revision = state.items_revision;
            }
            let forced = std::mem::take(&mut state.immediate);
            state.dirty = false;
            (
                forced,
                state.surface_size,
                state.logical_size,
                state.scale,
                state.opacity,
                state.clock,
            )
        };

        let tick = Instant::now();
        let _ = connection.flush();
        if queue.dispatch_pending(&mut wl_state).is_err() || wl_state.failed {
            break;
        }

        if local_items.is_empty() && !gpu.has_surface() {
            continue;
        }

        let animating = clock.playing()
            && local_items
                .iter()
                .any(|item| item.pinned_at.is_none() && item.scrolling());
        // The frame callback is read by the host event loop, so a late `done`
        // only means the compositor stopped presenting us once it is overdue
        // by several frames; blocking on it every frame would stutter.
        if animating
            && !forced_redraw
            && wl_state.frame_pending
            && last_commit_at.elapsed() > wl_state.interval * OCCLUDED_AFTER_FRAMES
        {
            wait_interruptible(&signal, OCCLUDED_POLL_INTERVAL);
            continue;
        }

        if gpu.prepare_surface(surface_size.0, surface_size.1) {
            buffers.fill_with(|| None);
            wl_state.in_flight = [None; SLOTS];
            wl_state.frame_pending = false;
            full_damage_pending = true;
        }

        let Some(slot) = wl_state.in_flight.iter().position(Option::is_none) else {
            let wait = if wl_state.frame_pending
                && last_commit_at.elapsed() > wl_state.interval * OCCLUDED_AFTER_FRAMES
            {
                OCCLUDED_POLL_INTERVAL
            } else {
                SLOT_WAIT_INTERVAL
            };
            // A paused frame has no animation tick to retry a missed update.
            signal.state.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
            wait_interruptible(&signal, wait);
            continue;
        };

        match gpu.ensure_slot(slot) {
            Ok(Some(exported)) => {
                if !wl_state.argb8888_modifiers.contains(&exported.modifier) {
                    break;
                }
                buffers[slot] = Some(CachedBuffer::new(
                    &dmabuf,
                    &qh,
                    &exported,
                    surface_size,
                    (slot, exported.generation),
                ));
            }
            Ok(None) => {}
            Err(_) => break,
        }

        if cache
            .sync(&local_items, local_revision, scale, |item, atlas| {
                let Some(strip) = rasterizer.get_or_insert_with(StripRasterizer::new)
                    .rasterize(&item.text, item.font_size, scale, item.color, false)
                else {
                    return Ok(None);
                };
                let Some(rect) = atlas.allocate(strip.width, strip.height) else {
                    return Ok(None);
                };
                gpu.ensure_atlas(atlas.width(), atlas.height())?;
                gpu.upload_strip(rect.x, rect.y, rect.width, rect.height, strip.pixels);
                Ok(Some(CachedStrip {
                    rect,
                    logical_width: strip.logical_width,
                    pad_x: strip.pad_x,
                    pad_y: strip.pad_y,
                }))
            })
            .is_err()
        {
            break;
        }

        let atlas_w = cache.atlas.width() as f32;
        let atlas_h = cache.atlas.height() as f32;
        let now = clock.time_at(tick);
        let logical_w = logical_size.0;
        instances.clear();
        hits.clear();

        if logical_w > 0.0 && atlas_w > 0.0 && atlas_h > 0.0 {
            super::draw_items(&local_items, opacity, |item, opacity| {
                let Some(entry) = cache.get(item.uid) else {
                    return;
                };
                let x = item.x(logical_w, entry.logical_width, now);
                if x > logical_w || x + entry.logical_width < 0. {
                    return;
                }
                if item.pinned_at.is_none() {
                    hits.push(item.hit(x, entry.logical_width, now));
                }
                let x_px = (x * scale).round() - entry.pad_x;
                let y_px = (item.top * scale).round() - entry.pad_y;
                instances.push(QuadInstance {
                    opacity,
                    rect: [
                        x_px,
                        y_px,
                        entry.rect.width as f32,
                        entry.rect.height as f32,
                    ],
                    uv: [
                        entry.rect.x as f32 / atlas_w,
                        entry.rect.y as f32 / atlas_h,
                        entry.rect.width as f32 / atlas_w,
                        entry.rect.height as f32 / atlas_h,
                    ],
                });
            });
        }

        let (dmg_y, dmg_h) = gpu.draw_slot(slot, &instances);

        if (full_damage_pending || dmg_h > 0)
            && let Some(buffer) = buffers[slot].as_ref()
        {
            let still_valid = {
                let mut state = signal
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let valid =
                    state.visible && !state.stop && !state.clear_surface && !state.immediate;
                if valid {
                    std::mem::swap(&mut state.presented, &mut hits);
                }
                valid
            };
            if !still_valid {
                full_damage_pending = true;
                continue;
            }
            wl_state.in_flight[slot] = Some(buffer.generation);
            let size = (
                logical_size.0.round().max(1.) as i32,
                logical_size.1.round().max(1.) as i32,
            );
            if destination != size {
                viewport.set_destination(size.0, size.1);
                destination = size;
            }
            surface.attach(Some(&buffer.buffer), 0, 0);
            if surface.version() >= 4 {
                let (y, height) = if full_damage_pending {
                    (0, surface_size.1 as i32)
                } else {
                    (dmg_y, dmg_h)
                };
                surface.damage_buffer(0, y, surface_size.0 as i32, height);
            } else {
                surface.damage(0, 0, i32::MAX, i32::MAX);
            }
            full_damage_pending = false;
            if animating && !wl_state.frame_pending {
                surface.frame(&qh, ());
                wl_state.frame_pending = true;
            }
            if animating
                && let Some(presentation) = &presentation
                && Instant::now() >= next_feedback_at
            {
                presentation.feedback(&surface, &qh, ());
                next_feedback_at = Instant::now() + Duration::from_secs(2);
            }
            surface.commit();
            let _ = connection.flush();
            last_commit_at = Instant::now();
        }

        let interval = wl_state.interval;
        next_frame_at = if forced_redraw || next_frame_at + interval / 2 <= tick {
            tick + interval
        } else {
            next_frame_at + interval
        };
    }

    surface.attach(None, 0, 0);
    surface.commit();
    buffers.fill_with(|| None);
    if let Some(presentation) = presentation {
        presentation.destroy();
    }
    dmabuf.destroy();
    let _ = connection.flush();
}

fn wait_interruptible(signal: &WorkerSignal, duration: Duration) {
    let state = signal
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.stop || state.immediate || state.clear_surface {
        return;
    }
    let _ = signal
        .wake
        .wait_timeout(state, duration)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::danmaku::atlas::{ATLAS_WIDTH, MAX_ATLAS_HEIGHT};

    fn item(uid: u64) -> Item {
        Item {
            uid,
            id: uid,
            likes: 0,
            text: "弹幕".into(),
            font_size: 18.,
            color: 0xffffff,
            top: 0.,
            width: 36.,
            start: 0.,
            duration: 8.,
            mode: rigili_bilibili::DanmakuMode::Scroll,
            pinned_at: None,
        }
    }

    #[test]
    fn full_atlas_preserves_live_strips_and_never_admits_a_rejected_strip_midway()
    -> Result<(), String> {
        let mut cache = StripCache::new();
        let mut uploads = Vec::new();
        let mut upload = |item: &Item, atlas: &mut ShelfAtlas| {
            uploads.push(item.uid);
            Ok(atlas
                .allocate(ATLAS_WIDTH, MAX_ATLAS_HEIGHT)
                .map(|rect| CachedStrip {
                    rect,
                    logical_width: item.width,
                    pad_x: 0.,
                    pad_y: 0.,
                }))
        };
        cache.sync(&[item(1)], 1, 1., &mut upload)?;
        let mut pinned = item(1);
        pinned.pinned_at = Some(1.);
        cache.sync(&[item(2), pinned], 2, 1., &mut upload)?;
        cache.sync(&[item(2), item(1)], 3, 1., &mut upload)?;
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());

        cache.sync(&[item(2)], 4, 1., &mut upload)?;
        assert!(cache.get(2).is_none());
        cache.sync(&[item(2), item(3)], 5, 1., &mut upload)?;
        assert!(cache.get(3).is_some());
        cache.sync(&[], 6, 1., &mut upload)?;
        assert!(cache.slots.is_empty());
        cache.sync(&[item(2)], 7, 1., &mut upload)?;
        cache.sync(&[item(2)], 7, 1., &mut upload)?;
        cache.sync(&[item(2)], 7, 2., upload)?;
        assert_eq!(uploads, [1, 2, 3, 2, 2]);
        Ok(())
    }

    #[test]
    fn animation_uses_whole_display_ticks_and_falls_back_without_feedback() {
        assert_eq!(frame_interval(0), FALLBACK_INTERVAL);
        for (tick, multiple) in [
            (16_683_350, 1),
            (13_333_333, 1),
            (8_333_333, 2),
            (6_944_444, 2),
            (4_166_667, 3),
        ] {
            assert_eq!(
                frame_interval(tick),
                Duration::from_nanos(u64::from(tick) * multiple)
            );
        }
    }
}

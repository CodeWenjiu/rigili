use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_callback, wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

use crate::native::CachedBuffer;

use super::{
    atlas::{AtlasRect, ShelfAtlas},
    common::{DanmakuClock, Lanes, scroll_x},
    raster::StripRasterizer,
    vk::{DRM_FORMAT_ARGB8888, DanmakuVk, QuadInstance, SLOTS},
};

const FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const OCCLUDED_POLL_INTERVAL: Duration = Duration::from_millis(40);
const OCCLUDED_AFTER_FRAMES: u32 = 4;
const SLOT_WAIT_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Clone)]
pub(super) struct NativeItem {
    pub(super) uid: u64,
    pub(super) text: String,
    pub(super) font_size: f32,
    pub(super) color: u32,
    pub(super) is_up: bool,
    pub(super) top: f32,
    pub(super) start: f64,
    pub(super) scroll_seconds: f64,
    pub(super) scroll: bool,
    pub(super) reverse: bool,
    pub(super) lane: usize,
}

struct CachedStrip {
    rect: AtlasRect,
    logical_width: f32,
    pad_x: f32,
    pad_y: f32,
    font_size_bits: u32,
    color: u32,
    is_up: bool,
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
    pub(super) items: Vec<NativeItem>,
    pub(super) items_revision: u64,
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
                clock: DanmakuClock::paused_at(0.0),
                items: Vec::new(),
                items_revision: 0,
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
            state.items_revision = state.items_revision.wrapping_add(1);
            state.clock.set_playing(false);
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
    failed: bool,
    argb8888_modifiers: Vec<u64>,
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
    globals.destroy();
    let dmabuf = match dmabuf {
        Ok(dmabuf) => dmabuf,
        Err(error) => {
            let _ = ready_tx.send(Err(format!("linux-dmabuf unavailable: {error}")));
            return;
        }
    };
    let mut wl_state = WaylandState {
        in_flight: [None; SLOTS],
        frame_pending: false,
        failed: false,
        argb8888_modifiers: Vec::new(),
    };

    if queue.roundtrip(&mut wl_state).is_err() || wl_state.argb8888_modifiers.is_empty() {
        dmabuf.destroy();
        let _ = connection.flush();
        let _ = ready_tx.send(Err("no usable Wayland ARGB8888 modifiers".into()));
        return;
    }

    let mut gpu = match DanmakuVk::new(&wl_state.argb8888_modifiers) {
        Ok(gpu) => gpu,
        Err(error) => {
            dmabuf.destroy();
            let _ = connection.flush();
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    let mut rasterizer = StripRasterizer::new();
    let mut atlas = ShelfAtlas::new();
    let mut destination = (0, 0);
    let mut cached: HashMap<u64, CachedStrip> = HashMap::new();
    let mut active_uids: HashSet<u64> = HashSet::new();
    let mut atlas_scale = None;
    let mut buffers: [Option<CachedBuffer>; SLOTS] = std::array::from_fn(|_| None);

    let _ = ready_tx.send(Ok(()));

    let mut local_items: Vec<NativeItem> = Vec::new();
    let mut local_revision = u64::MAX;
    let mut instances: Vec<QuadInstance> = Vec::with_capacity(128);
    let mut next_frame_at = Instant::now();
    let mut last_commit_at = Instant::now();
    let mut full_damage_pending = true;

    'render: loop {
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
                    atlas = ShelfAtlas::new();
                    cached.clear();
                    local_items.clear();
                    local_revision = u64::MAX;
                    rasterizer.clear_glyph_cache();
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
                if !state.visible || state.surface_size.0 == 0 || state.surface_size.1 == 0 {
                    state = signal
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                let has_scrolling = state.items.iter().any(|item| item.scroll);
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

        let _ = connection.flush();
        if queue.dispatch_pending(&mut wl_state).is_err() || wl_state.failed {
            break;
        }

        if local_items.is_empty() && !gpu.has_surface() {
            continue;
        }

        let animating = clock.playing() && local_items.iter().any(|item| item.scroll);
        // The frame callback is read by the host event loop, so a late `done`
        // only means the compositor stopped presenting us once it is overdue
        // by several frames; blocking on it every frame would stutter.
        if animating
            && !forced_redraw
            && wl_state.frame_pending
            && last_commit_at.elapsed() > FRAME_INTERVAL * OCCLUDED_AFTER_FRAMES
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
                && last_commit_at.elapsed() > FRAME_INTERVAL * OCCLUDED_AFTER_FRAMES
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

        if atlas_scale != Some(scale) {
            atlas.reset();
            cached.clear();
            atlas_scale = Some(scale);
        }

        active_uids.clear();
        active_uids.extend(local_items.iter().map(|item| item.uid));
        cached.retain(|uid, entry| {
            if active_uids.contains(uid) {
                true
            } else {
                atlas.free(entry.rect);
                false
            }
        });

        'pack: for repacking in [false, true] {
            for item in &local_items {
                if cached.get(&item.uid).is_some_and(|entry| {
                    entry.font_size_bits == item.font_size.to_bits()
                        && entry.color == item.color
                        && entry.is_up == item.is_up
                }) {
                    continue;
                }
                if let Some(old) = cached.remove(&item.uid) {
                    atlas.free(old.rect);
                }
                let Some(strip) =
                    rasterizer.rasterize(&item.text, item.font_size, scale, item.color, item.is_up)
                else {
                    continue;
                };
                let Some(rect) = atlas.allocate(strip.width, strip.height) else {
                    if repacking {
                        continue;
                    }
                    atlas.reset();
                    cached.clear();
                    continue 'pack;
                };
                if gpu.ensure_atlas(atlas.width(), atlas.height()).is_err() {
                    break 'render;
                }
                gpu.upload_strip(rect.x, rect.y, rect.width, rect.height, strip.pixels);
                cached.insert(
                    item.uid,
                    CachedStrip {
                        rect,
                        logical_width: strip.logical_width,
                        pad_x: strip.pad_x,
                        pad_y: strip.pad_y,
                        font_size_bits: item.font_size.to_bits(),
                        color: item.color,
                        is_up: item.is_up,
                    },
                );
            }
            break;
        }

        let atlas_w = atlas.width() as f32;
        let atlas_h = atlas.height() as f32;
        let now = clock.time();
        let logical_w = logical_size.0;
        instances.clear();
        let mut lanes = Lanes::default();

        if logical_w > 0.0 && atlas_w > 0.0 && atlas_h > 0.0 {
            for item in &local_items {
                let Some(entry) = cached.get(&item.uid) else {
                    continue;
                };
                let x = if item.scroll {
                    scroll_x(
                        logical_w,
                        entry.logical_width,
                        item.start,
                        now,
                        item.scroll_seconds,
                    )
                } else {
                    (logical_w - entry.logical_width) * 0.5
                };
                let Some(x) =
                    lanes.place(item.lane, logical_w, entry.logical_width, x, item.reverse)
                else {
                    continue;
                };
                let x_px = (x * scale).round() - entry.pad_x;
                let y_px = (item.top * scale).round() - entry.pad_y;
                instances.push(QuadInstance {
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
            }
        }

        let (dmg_y, dmg_h) = gpu.draw_slot(slot, &instances, opacity);

        if (full_damage_pending || dmg_h > 0)
            && let Some(buffer) = buffers[slot].as_ref()
        {
            let still_valid = {
                let state = signal
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.visible && !state.stop && !state.clear_surface
            };
            if !still_valid {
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
            surface.commit();
            let _ = connection.flush();
            last_commit_at = Instant::now();
        }

        let now_inst = Instant::now();
        next_frame_at = if forced_redraw {
            now_inst + FRAME_INTERVAL
        } else {
            (next_frame_at + FRAME_INTERVAL).max(now_inst)
        };
    }

    surface.attach(None, 0, 0);
    surface.commit();
    buffers.fill_with(|| None);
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

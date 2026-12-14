rigili_macro::mod_prv!(atlas, raster, vk);

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    os::fd::AsFd,
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use gpui_kit::*;
use raw_window_handle::{HasDisplayHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_callback, wl_compositor, wl_region, wl_registry, wl_surface},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};

use self::{
    atlas::{AtlasRect, ShelfAtlas},
    raster::StripRasterizer,
    vk::{DRM_FORMAT_ARGB8888, DanmakuVk, ExportedDmabuf, QuadInstance, SLOTS},
};
use super::{
    state::DanmakuState,
    view::{DanmakuClock, scroll_x},
};

const TARGET_MAX_HZ: f64 = 90.0;
const FALLBACK_FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const OCCLUDED_POLL_INTERVAL: Duration = Duration::from_millis(40);
const OCCLUDED_AFTER_FRAMES: u32 = 4;
const SLOT_WAIT_INTERVAL: Duration = Duration::from_millis(4);
const BOTTOM_EXPAND_HOLD: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct NativeItem {
    uid: u64,
    text: String,
    font_size: f32,
    color: u32,
    is_up: bool,
    top: f32,
    start: f64,
    scroll_seconds: f64,
    scroll: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StyleKey {
    scale_bits: u32,
    badge_bg: [u8; 4],
    badge_fg: [u8; 4],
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

struct SharedState {
    stop: bool,
    failed: bool,
    visible: bool,
    frame_ready: bool,
    clear_surface: bool,
    release_vram: bool,
    dirty: bool,
    immediate: bool,
    surface_size: (u32, u32),
    logical_size: (f32, f32),
    scale: f32,
    frame_interval: Duration,
    opacity: f32,
    badge_bg: [u8; 4],
    badge_fg: [u8; 4],
    clock: DanmakuClock,
    items: Vec<NativeItem>,
    items_revision: u64,
}

struct WorkerSignal {
    state: Mutex<SharedState>,
    wake: Condvar,
    widths: Mutex<HashMap<u64, f32>>,
}

struct DanmakuWorkerHandle {
    signal: Arc<WorkerSignal>,
    thread: Option<JoinHandle<()>>,
}

impl DanmakuWorkerHandle {
    fn stop(&mut self) {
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

impl Drop for DanmakuWorkerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) struct NativeDanmaku {
    // Dropped before `composition` so the worker stops presenting before GPUI
    // destroys the backing wl_surface.
    worker: DanmakuWorkerHandle,
    composition: WindowCompositionSurface,
    visible: bool,
    surface_mapped: bool,
    video_area: Option<Bounds<Pixels>>,
    bounds: Option<Bounds<DevicePixels>>,
    scale: f32,
    area_ratio: f32,
    lane_height: f32,
    last_bottom_at: Option<Instant>,
    synced_revision: Option<u64>,
    synced_opacity: f32,
    synced_enabled: bool,
    synced_playing: bool,
    synced_speed: f64,
    synced_badge: ([u8; 4], [u8; 4]),
}

impl Drop for NativeDanmaku {
    fn drop(&mut self) {
        self.worker.stop();
        if let Ok(surface) = self.composition.platform_surface() {
            let _ = surface.set_visible(false);
        }
    }
}

impl NativeDanmaku {
    pub(super) fn new(
        window: &mut Window,
        video_surface: Option<CompositionSurfaceId>,
        font_family: SharedString,
        badge_bg: Hsla,
        badge_fg: Hsla,
        refresh_interval: Option<Duration>,
    ) -> Option<Self> {
        let composition = window.enable_window_composition().ok()?;
        let surface = composition.create_native_surface().ok()?;
        if let Some(video_id) = video_surface {
            let _ = composition.place_above(surface.id(), video_id);
        }
        let platform_surface = surface.platform_surface().ok()?;
        let _ = platform_surface.set_visible(false);

        let raw_window = platform_surface
            .platform_handle()
            .ok()?
            .downcast::<RawWindowHandle>()
            .ok()?;
        let RawWindowHandle::Wayland(surface_handle) = *raw_window else {
            return None;
        };
        let display = window.display_handle().ok()?;
        let RawDisplayHandle::Wayland(display_handle) = display.as_raw() else {
            return None;
        };

        let badge_bg = hsla_to_rgba8(badge_bg);
        let badge_fg = hsla_to_rgba8(badge_fg);
        let frame_interval = paced_frame_interval(refresh_interval);
        let scale = window.scale_factor();

        let signal = Arc::new(WorkerSignal {
            state: Mutex::new(SharedState {
                stop: false,
                failed: false,
                visible: false,
                frame_ready: false,
                clear_surface: false,
                release_vram: false,
                dirty: false,
                immediate: false,
                surface_size: (0, 0),
                logical_size: (0.0, 0.0),
                scale,
                frame_interval,
                opacity: 1.0,
                badge_bg,
                badge_fg,
                clock: DanmakuClock::paused_at(0.0),
                items: Vec::new(),
                items_revision: 0,
            }),
            wake: Condvar::new(),
            widths: Mutex::new(HashMap::new()),
        });

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker_signal = signal.clone();
        let display_ptr = display_handle.display.as_ptr() as usize;
        let surface_ptr = surface_handle.surface.as_ptr() as usize;
        let family = font_family.to_string();

        let thread = thread::Builder::new()
            .name("rigili-danmaku".into())
            .spawn(move || {
                run_worker(
                    display_ptr,
                    surface_ptr,
                    family,
                    worker_signal,
                    ready_tx,
                );
            })
            .ok()?;

        match ready_rx.recv() {
            Ok(Ok(())) => Some(Self {
                worker: DanmakuWorkerHandle {
                    signal,
                    thread: Some(thread),
                },
                composition: surface,
                visible: false,
                surface_mapped: false,
                video_area: None,
                bounds: None,
                scale,
                area_ratio: 1.0,
                lane_height: 0.0,
                last_bottom_at: None,
                synced_revision: None,
                synced_opacity: 1.0,
                synced_enabled: false,
                synced_playing: false,
                synced_speed: 1.0,
                synced_badge: (badge_bg, badge_fg),
            }),
            Ok(Err(error)) => {
                rigili_monitor::monitor!(
                    "danmaku",
                    "native danmaku surface unavailable, falling back to GPUI overlay: {error}"
                );
                let _ = thread.join();
                None
            }
            Err(_) => {
                let _ = thread.join();
                None
            }
        }
    }

    pub(super) fn failed(&self) -> bool {
        self.worker
            .signal
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .failed
    }

    pub(super) fn set_frame_interval(&mut self, refresh_interval: Option<Duration>) {
        let interval = paced_frame_interval(refresh_interval);
        let mut state = self
            .worker
            .signal
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.frame_interval = interval;
    }

    pub(super) fn sync_bounds(
        &mut self,
        area: Option<Bounds<Pixels>>,
        scale: f32,
        area_ratio: f32,
        lane_height: f32,
    ) -> bool {
        let Some(area) = area else {
            self.video_area = None;
            return self.set_visible(false);
        };
        if f32::from(area.size.width) <= 0.0 || f32::from(area.size.height) <= 0.0 {
            self.video_area = None;
            return self.set_visible(false);
        }
        self.video_area = Some(area);
        self.area_ratio = area_ratio;
        self.lane_height = lane_height;
        self.apply_effective_bounds(scale)
    }

    fn apply_effective_bounds(&mut self, scale: f32) -> bool {
        let Some(area) = self.video_area else {
            return false;
        };
        let need_full = self
            .last_bottom_at
            .is_some_and(|at| at.elapsed() < BOTTOM_EXPAND_HOLD);
        let (bounds, logical_size) =
            effective_danmaku_bounds(area, scale, self.area_ratio, self.lane_height, need_full);
        if bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0 {
            return self.set_visible(false);
        }
        let scale_changed = (self.scale - scale).abs() > 1e-4;
        if self.bounds == Some(bounds) && !scale_changed {
            return false;
        }
        self.bounds = Some(bounds);
        self.scale = scale;

        if let Ok(surface) = self.composition.platform_surface() {
            let _ = surface.set_bounds(bounds);
        }
        {
            let mut state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.surface_size = (bounds.size.width.0 as u32, bounds.size.height.0 as u32);
            state.logical_size = logical_size;
            state.scale = scale;
            state.dirty = true;
            state.immediate = true;
        }
        self.worker.signal.wake.notify_one();
        true
    }

    pub(super) fn pending_map(&self) -> bool {
        self.visible && !self.surface_mapped
    }

    fn map_surface(&mut self) -> bool {
        if self.surface_mapped {
            return false;
        }
        self.surface_mapped = true;
        if let Ok(surface) = self.composition.platform_surface() {
            let _ = surface.set_visible(true);
            // gpui-fast-linux replays stale creation-time bounds inside set_visible(true).
            if let Some(bounds) = self.bounds {
                let _ = surface.set_bounds(bounds);
            }
        }
        {
            let mut state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.dirty = true;
            state.immediate = true;
        }
        self.worker.signal.wake.notify_one();
        true
    }

    fn unmap_surface(&mut self) -> bool {
        if !self.surface_mapped {
            return false;
        }
        self.surface_mapped = false;
        if let Ok(surface) = self.composition.platform_surface() {
            let _ = surface.set_visible(false);
        }
        true
    }

    pub(super) fn set_visible(&mut self, visible: bool) -> bool {
        if self.visible == visible {
            return false;
        }
        self.visible = visible;
        let map_changed = if visible {
            false
        } else {
            self.unmap_surface()
        };
        {
            let mut state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.visible = visible;
            state.frame_ready = false;
            if visible {
                state.dirty = true;
                state.immediate = true;
            } else {
                state.clear_surface = true;
                state.release_vram = true;
            }
        }
        self.worker.signal.wake.notify_one();
        map_changed
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync(
        &mut self,
        danmaku: &DanmakuState,
        time: f64,
        speed: f64,
        playing: bool,
        allow_visible: bool,
        badge_bg: Hsla,
        badge_fg: Hsla,
        immediate: bool,
    ) -> bool {
        let settings = danmaku.settings();
        let enabled = settings.enabled;
        let opacity = settings.opacity.clamp(0.05, 1.0);
        let active_playing = playing && enabled;
        let speed = speed.max(0.01);
        let badge = (hsla_to_rgba8(badge_bg), hsla_to_rgba8(badge_fg));
        let revision = danmaku.revision();
        let has_drawable = enabled && danmaku.active().iter().any(|item| item.frozen.is_none());
        if enabled
            && danmaku
                .active()
                .iter()
                .any(|item| item.frozen.is_none() && item.bottom)
        {
            self.last_bottom_at = Some(Instant::now());
        }
        self.area_ratio = settings.area_ratio;
        self.lane_height = danmaku.lane_height();
        let bounds_changed = self.apply_effective_bounds(self.scale);
        // Keep the subsurface warm across brief empty gaps during playback, but
        // stay hidden after a clear/disable until new danmaku are ready to draw.
        let want_visible =
            allow_visible && enabled && self.bounds.is_some() && (self.visible || has_drawable);

        let visibility_changed = self.visible != want_visible;
        let items_changed = self.synced_revision != Some(revision);
        let meta_changed = (self.synced_opacity - opacity).abs() > 1e-4
            || self.synced_enabled != enabled
            || self.synced_playing != active_playing
            || (self.synced_speed - speed).abs() > 1e-3
            || self.synced_badge != badge;

        if !visibility_changed && !items_changed && !meta_changed {
            if !self.visible {
                return bounds_changed;
            }
            let (should_map, should_wake) = {
                let mut state = self
                    .worker
                    .signal
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let jumped = state
                    .clock
                    .follow(time, speed, active_playing, Instant::now());
                let wake = jumped || immediate;
                if wake {
                    state.dirty = true;
                    state.immediate = true;
                }
                (!self.surface_mapped && state.frame_ready, wake)
            };
            if should_wake {
                self.worker.signal.wake.notify_one();
            }
            return bounds_changed || (should_map && self.map_surface());
        }

        let showing = visibility_changed && want_visible;
        let hiding = visibility_changed && !want_visible;
        let mut map_changed = bounds_changed;

        if hiding {
            map_changed |= self.unmap_surface();
        }

        self.visible = want_visible;
        self.synced_revision = Some(revision);
        self.synced_opacity = opacity;
        self.synced_enabled = enabled;
        self.synced_playing = active_playing;
        self.synced_speed = speed;
        self.synced_badge = badge;

        let new_items = (items_changed || showing).then(|| {
            if want_visible {
                danmaku
                    .active()
                    .iter()
                    .filter(|item| item.frozen.is_none())
                    .map(|item| NativeItem {
                        uid: item.uid,
                        text: item.text.to_string(),
                        font_size: item.font_size,
                        color: item.color,
                        is_up: item.is_up,
                        top: item.position.1,
                        start: item.start,
                        scroll_seconds: item.scroll_seconds,
                        scroll: item.scroll,
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        });

        let (should_wake, should_map) = {
            let mut state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let was_animating =
                state.visible && state.clock.playing() && state.items.iter().any(|item| item.scroll);
            state.visible = want_visible;
            state.opacity = opacity;
            state.badge_bg = badge.0;
            state.badge_fg = badge.1;
            if !want_visible {
                state.frame_ready = false;
                if !state.items.is_empty() {
                    state.items.clear();
                    state.items_revision = state.items_revision.wrapping_add(1);
                }
                state.clock.anchor(time, speed, false, Instant::now());
                if hiding {
                    state.clear_surface = true;
                    state.release_vram = true;
                }
                (hiding, false)
            } else {
                if showing {
                    state.frame_ready = false;
                }
                let jumped = if showing {
                    state
                        .clock
                        .anchor(time, speed, active_playing, Instant::now());
                    true
                } else {
                    state
                        .clock
                        .follow(time, speed, active_playing, Instant::now())
                };
                if let Some(items) = new_items {
                    state.items = items;
                    state.items_revision = state.items_revision.wrapping_add(1);
                }
                state.dirty = true;
                if immediate || meta_changed || showing || jumped {
                    state.immediate = true;
                }
                (
                    state.immediate || !was_animating,
                    !self.surface_mapped && state.frame_ready,
                )
            }
        };
        if should_wake {
            self.worker.signal.wake.notify_one();
        }
        if should_map {
            map_changed |= self.map_surface();
        }
        map_changed
    }

    pub(super) fn jump_to(&mut self, time: f64) {
        let mut state = self
            .worker
            .signal
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let speed = state.clock.speed();
        let playing = state.clock.playing();
        state.clock.anchor(time, speed, playing, Instant::now());
        state.dirty = true;
        state.immediate = true;
        drop(state);
        self.worker.signal.wake.notify_one();
    }

    pub(super) fn clear(&mut self) -> bool {
        self.synced_revision = None;
        self.last_bottom_at = None;
        self.visible = false;
        let map_changed = self.unmap_surface();
        {
            let mut state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.visible = false;
            state.frame_ready = false;
            state.items.clear();
            state.items_revision = state.items_revision.wrapping_add(1);
            state.clock.set_playing(false);
            state.clear_surface = true;
            state.release_vram = true;
        }
        self.worker
            .signal
            .widths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.worker.signal.wake.notify_one();
        map_changed
    }

    pub(super) fn rendered_geometry(&self, danmaku: &DanmakuState, uid: u64) -> Option<(f32, f32)> {
        let item = danmaku.active().iter().find(|item| item.uid == uid)?;
        let width = self
            .worker
            .signal
            .widths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&uid)
            .copied()
            .unwrap_or(item.width);
        let (logical_width, now) = {
            let state = self
                .worker
                .signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.logical_size.0, state.clock.time())
        };
        if logical_width <= 0.0 {
            return None;
        }
        let x = if item.scroll {
            scroll_x(logical_width, width, item.start, now, item.scroll_seconds)
        } else {
            (logical_width - width) * 0.5
        };
        Some((x, width))
    }
}

pub(super) fn paced_frame_interval(refresh: Option<Duration>) -> Duration {
    let Some(refresh) = refresh.filter(|interval| !interval.is_zero()) else {
        return FALLBACK_FRAME_INTERVAL;
    };
    let hz = 1.0 / refresh.as_secs_f64();
    if hz <= TARGET_MAX_HZ {
        refresh
    } else {
        let divisor = (hz / 60.0 + 0.1).floor().max(1.0) as u32;
        refresh * divisor
    }
}

fn hsla_to_rgba8(color: Hsla) -> [u8; 4] {
    let rgba = color.to_rgb();
    [
        (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

struct WaylandState {
    released: [bool; SLOTS],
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

impl Dispatch<wl_compositor::WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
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

impl Dispatch<wl_buffer::WlBuffer, usize> for WaylandState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released[*slot] = true;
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

struct CachedBuffer {
    generation: u64,
    buffer: wl_buffer::WlBuffer,
    params: ZwpLinuxBufferParamsV1,
}

fn build_wayland_buffer(
    dmabuf: &ZwpLinuxDmabufV1,
    qh: &QueueHandle<WaylandState>,
    slot: usize,
    entry: &ExportedDmabuf,
    slot_buf: &mut Option<CachedBuffer>,
) {
    if let Some(old) = slot_buf.take() {
        old.buffer.destroy();
        old.params.destroy();
    }
    let params = dmabuf.create_params(qh, ());
    for (index, plane) in entry.planes.iter().enumerate() {
        params.add(
            plane.fd.as_fd(),
            index as u32,
            plane.offset,
            plane.stride,
            (entry.modifier >> 32) as u32,
            (entry.modifier & 0xffff_ffff) as u32,
        );
    }
    let buffer = params.create_immed(
        entry.width as i32,
        entry.height as i32,
        entry.fourcc,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        slot,
    );
    *slot_buf = Some(CachedBuffer {
        generation: entry.generation,
        buffer,
        params,
    });
}

fn destroy_wayland_buffers(buffers: &mut [Option<CachedBuffer>; SLOTS]) {
    for slot in buffers.iter_mut() {
        if let Some(old) = slot.take() {
            old.buffer.destroy();
            old.params.destroy();
        }
    }
}

fn run_worker(
    display_ptr: usize,
    surface_ptr: usize,
    font_family: String,
    signal: Arc<WorkerSignal>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    // SAFETY: display_ptr belongs to the live GPUI Wayland connection.
    let backend = unsafe { Backend::from_foreign_display((display_ptr as *mut c_void).cast()) };
    let connection = Connection::from_backend(backend);
    // SAFETY: surface_ptr is the wl_surface created on this connection by GPUI.
    let surface = match unsafe {
        ObjectId::from_ptr(
            wl_surface::WlSurface::interface(),
            (surface_ptr as *mut c_void).cast(),
        )
    }
    .and_then(|id| wl_surface::WlSurface::from_id(&connection, id))
    {
        Ok(surface) => surface,
        Err(error) => {
            let _ = ready_tx.send(Err(format!("invalid danmaku wl_surface: {error}")));
            return;
        }
    };

    let (globals, mut queue): (_, EventQueue<WaylandState>) =
        match registry_queue_init(&connection) {
            Ok(pair) => pair,
            Err(error) => {
                let _ = ready_tx.send(Err(format!("wayland registry: {error}")));
                return;
            }
        };
    let qh = queue.handle();
    let dmabuf = match globals.bind::<ZwpLinuxDmabufV1, WaylandState, ()>(&qh, 2..=3, ()) {
        Ok(dmabuf) => dmabuf,
        Err(error) => {
            let _ = ready_tx.send(Err(format!("linux-dmabuf unavailable: {error}")));
            return;
        }
    };
    let compositor = match globals.bind::<wl_compositor::WlCompositor, WaylandState, ()>(
        &qh,
        1..=6,
        (),
    ) {
        Ok(compositor) => compositor,
        Err(error) => {
            dmabuf.destroy();
            let _ = ready_tx.send(Err(format!("wl_compositor unavailable: {error}")));
            return;
        }
    };

    let mut wl_state = WaylandState {
        released: [true; SLOTS],
        frame_pending: false,
        failed: false,
        argb8888_modifiers: Vec::new(),
    };

    let empty = compositor.create_region(&qh, ());
    surface.set_input_region(Some(&empty));
    surface.commit();
    empty.destroy();
    let _ = queue.roundtrip(&mut wl_state);

    let mut gpu = match DanmakuVk::new(&wl_state.argb8888_modifiers) {
        Ok(gpu) => gpu,
        Err(error) => {
            dmabuf.destroy();
            let _ = connection.flush();
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    let mut rasterizer = StripRasterizer::new(&font_family);
    let mut atlas = ShelfAtlas::new();
    let mut cached: HashMap<u64, CachedStrip> = HashMap::new();
    let mut active_uids: HashSet<u64> = HashSet::new();
    let mut style_key: Option<StyleKey> = None;
    let mut buffers: [Option<CachedBuffer>; SLOTS] = std::array::from_fn(|_| None);

    let _ = ready_tx.send(Ok(()));

    let mut local_items: Vec<NativeItem> = Vec::new();
    let mut local_revision = u64::MAX;
    let mut instances: Vec<QuadInstance> = Vec::with_capacity(128);
    let mut next_frame_at = Instant::now();
    let mut last_commit_at = Instant::now();
    let mut full_damage_pending = true;

    loop {
        let (
            visible,
            forced_redraw,
            surface_size,
            logical_size,
            scale,
            frame_interval,
            opacity,
            badge_bg,
            badge_fg,
            clock,
        ) = {
            let mut state = signal
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if state.stop {
                    break;
                }
                if state.clear_surface || (state.release_vram && !state.visible) {
                    state.clear_surface = false;
                    state.release_vram = false;
                    state.frame_ready = false;
                    drop(state);
                    surface.attach(None, 0, 0);
                    surface.commit();
                    destroy_wayland_buffers(&mut buffers);
                    gpu.release_textures();
                    atlas.reset();
                    cached.clear();
                    local_items.clear();
                    local_revision = u64::MAX;
                    rasterizer.clear_glyph_cache();
                    wl_state.released = [true; SLOTS];
                    wl_state.frame_pending = false;
                    full_damage_pending = true;
                    let _ = connection.flush();
                    state = signal
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                if state.release_vram {
                    state.release_vram = false;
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
                state.visible,
                forced,
                state.surface_size,
                state.logical_size,
                state.scale,
                state.frame_interval,
                state.opacity,
                state.badge_bg,
                state.badge_fg,
                state.clock,
            )
        };

        if !visible || surface_size.0 == 0 || surface_size.1 == 0 {
            continue;
        }

        let _ = connection.flush();
        if queue.dispatch_pending(&mut wl_state).is_err() || wl_state.failed {
            mark_failed(&signal);
            break;
        }

        if local_items.is_empty() && !gpu.has_surface() {
            continue;
        }

        let animating = clock.playing() && local_items.iter().any(|item| item.scroll);
        // The frame callback is read by GPUI's event loop, so a late `done`
        // only means the compositor stopped presenting us once it is overdue
        // by several frames; blocking on it every frame would stutter.
        if animating
            && !forced_redraw
            && wl_state.frame_pending
            && last_commit_at.elapsed() > frame_interval * OCCLUDED_AFTER_FRAMES
        {
            wait_interruptible(&signal, OCCLUDED_POLL_INTERVAL);
            continue;
        }

        if gpu.prepare_surface(surface_size.0, surface_size.1) {
            destroy_wayland_buffers(&mut buffers);
            wl_state.released = [true; SLOTS];
            wl_state.frame_pending = false;
            full_damage_pending = true;
        }

        let Some(slot) = (0..SLOTS).find(|&candidate| wl_state.released[candidate]) else {
            let wait = if wl_state.frame_pending
                && last_commit_at.elapsed() > frame_interval * OCCLUDED_AFTER_FRAMES
            {
                OCCLUDED_POLL_INTERVAL
            } else {
                SLOT_WAIT_INTERVAL
            };
            wait_interruptible(&signal, wait);
            continue;
        };

        match gpu.ensure_slot(slot) {
            Ok(Some(exported)) => {
                build_wayland_buffer(&dmabuf, &qh, slot, &exported, &mut buffers[slot]);
            }
            Ok(None) => {}
            Err(_) => {
                mark_failed(&signal);
                break;
            }
        }

        let next_style = StyleKey {
            scale_bits: scale.to_bits(),
            badge_bg,
            badge_fg,
        };
        if style_key != Some(next_style) {
            atlas.reset();
            cached.clear();
            style_key = Some(next_style);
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

        let mut widths_dirty = false;
        let mut new_widths: Vec<(u64, f32)> = Vec::new();
        let mut need_repack = false;

        for item in &local_items {
            let needs_raster = cached.get(&item.uid).is_none_or(|entry| {
                entry.font_size_bits != item.font_size.to_bits()
                    || entry.color != item.color
                    || entry.is_up != item.is_up
            });
            if !needs_raster {
                continue;
            }
            if let Some(old) = cached.remove(&item.uid) {
                atlas.free(old.rect);
            }
            let Some(strip) = rasterizer.rasterize(
                &item.text,
                item.font_size,
                scale,
                item.color,
                item.is_up,
                badge_bg,
                badge_fg,
            ) else {
                continue;
            };
            let Some(rect) = atlas.allocate(strip.width, strip.height) else {
                need_repack = true;
                break;
            };
            if gpu.ensure_atlas(atlas.width(), atlas.height()).is_err() {
                mark_failed(&signal);
                need_repack = false;
                break;
            }
            gpu.upload_strip(rect.x, rect.y, rect.width, rect.height, strip.pixels);
            new_widths.push((item.uid, strip.logical_width));
            widths_dirty = true;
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

        if need_repack {
            atlas.reset();
            cached.clear();
            new_widths.clear();
            for item in &local_items {
                let Some(strip) = rasterizer.rasterize(
                    &item.text,
                    item.font_size,
                    scale,
                    item.color,
                    item.is_up,
                    badge_bg,
                    badge_fg,
                ) else {
                    continue;
                };
                let Some(rect) = atlas.allocate(strip.width, strip.height) else {
                    continue;
                };
                if gpu.ensure_atlas(atlas.width(), atlas.height()).is_err() {
                    mark_failed(&signal);
                    break;
                }
                gpu.upload_strip(rect.x, rect.y, rect.width, rect.height, strip.pixels);
                new_widths.push((item.uid, strip.logical_width));
                widths_dirty = true;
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
        }

        if signal
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .failed
        {
            break;
        }

        if widths_dirty {
            let mut widths = signal
                .widths
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            widths.retain(|uid, _| active_uids.contains(uid));
            for (uid, width) in new_widths {
                widths.insert(uid, width);
            }
        }

        let atlas_w = atlas.width() as f32;
        let atlas_h = atlas.height() as f32;
        let now = clock.time();
        let logical_w = logical_size.0;
        instances.clear();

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
                if x > logical_w || x + entry.logical_width < 0.0 {
                    continue;
                }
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
                state.visible && !state.stop && !state.clear_surface && !state.release_vram
            };
            if !still_valid {
                continue;
            }
            let _ = buffer.generation;
            wl_state.released[slot] = false;
            surface.attach(Some(&buffer.buffer), 0, 0);
            if full_damage_pending {
                full_damage_pending = false;
                if surface.version() >= 4 {
                    surface.damage_buffer(0, 0, surface_size.0 as i32, surface_size.1 as i32);
                } else {
                    surface.damage(0, 0, i32::MAX, i32::MAX);
                }
            } else if dmg_h > 0 {
                if surface.version() >= 4 {
                    surface.damage_buffer(0, dmg_y, surface_size.0 as i32, dmg_h);
                } else {
                    surface.damage(0, 0, i32::MAX, i32::MAX);
                }
            }
            if animating && !wl_state.frame_pending {
                surface.frame(&qh, ());
                wl_state.frame_pending = true;
            }
            surface.commit();
            let _ = connection.flush();
            {
                let mut state = signal
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.visible && !state.clear_surface && !state.release_vram {
                    state.frame_ready = true;
                }
            }
            last_commit_at = Instant::now();
        }

        let now_inst = Instant::now();
        next_frame_at = if forced_redraw {
            now_inst + frame_interval
        } else {
            (next_frame_at + frame_interval).max(now_inst)
        };
    }

    surface.attach(None, 0, 0);
    surface.commit();
    destroy_wayland_buffers(&mut buffers);
    dmabuf.destroy();
    let _ = connection.flush();
}

fn mark_failed(signal: &WorkerSignal) {
    signal
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .failed = true;
}

fn wait_interruptible(signal: &WorkerSignal, duration: Duration) {
    let state = signal
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.stop || state.immediate || state.clear_surface || state.release_vram {
        return;
    }
    let _ = signal
        .wake
        .wait_timeout(state, duration)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
}

fn effective_danmaku_bounds(
    area: Bounds<Pixels>,
    scale: f32,
    area_ratio: f32,
    lane_height: f32,
    need_full_height: bool,
) -> (Bounds<DevicePixels>, (f32, f32)) {
    let full_w = f32::from(area.size.width);
    let full_h = f32::from(area.size.height);
    let ratio = area_ratio.clamp(0.1, 1.0);
    let cropped_h = if need_full_height || ratio >= 0.99 {
        full_h
    } else {
        let pad = lane_height.max(48.0);
        (full_h * ratio + pad).clamp(pad.min(full_h), full_h)
    };
    let cropped = Bounds {
        origin: area.origin,
        size: size(area.size.width, px(cropped_h)),
    };
    (cropped.to_device_pixels(scale), (full_w, cropped_h))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{Bounds, point, px, size};

    use super::{FALLBACK_FRAME_INTERVAL, effective_danmaku_bounds, paced_frame_interval};

    #[test]
    fn crops_danmaku_surface_height_to_coverage_unless_bottom_danmaku_active() {
        let area = Bounds {
            origin: point(px(10.0), px(20.0)),
            size: size(px(1280.0), px(720.0)),
        };
        let (cropped, logical) = effective_danmaku_bounds(area, 2.0, 0.25, 36.0, false);
        assert_eq!(cropped.origin.x.0, 20);
        assert_eq!(cropped.origin.y.0, 40);
        assert_eq!(cropped.size.width.0, 2560);
        assert!(cropped.size.height.0 < 720 * 2);
        assert!((logical.1 - (720.0 * 0.25 + 48.0)).abs() < 1e-3);

        let (full_bottom, logical_bottom) = effective_danmaku_bounds(area, 2.0, 0.25, 36.0, true);
        assert_eq!(full_bottom.size.height.0, 1440);
        assert!((logical_bottom.1 - 720.0).abs() < 1e-3);

        let (full_ratio, _) = effective_danmaku_bounds(area, 2.0, 1.0, 36.0, false);
        assert_eq!(full_ratio.size.height.0, 1440);
    }

    #[test]
    fn paces_high_refresh_displays_to_an_exact_integer_divisor() {
        assert_eq!(paced_frame_interval(None), FALLBACK_FRAME_INTERVAL);

        let hz60 = Duration::from_secs_f64(1.0 / 60.0);
        assert_eq!(paced_frame_interval(Some(hz60)), hz60);

        let hz75 = Duration::from_secs_f64(1.0 / 75.0);
        assert_eq!(paced_frame_interval(Some(hz75)), hz75);

        let hz119 = Duration::from_secs_f64(1.0 / 119.88);
        assert_eq!(paced_frame_interval(Some(hz119)), hz119 * 2);

        let hz120 = Duration::from_secs_f64(1.0 / 120.0);
        assert_eq!(paced_frame_interval(Some(hz120)), hz120 * 2);

        let hz144 = Duration::from_secs_f64(1.0 / 144.0);
        assert_eq!(paced_frame_interval(Some(hz144)), hz144 * 2);

        let hz165 = Duration::from_secs_f64(1.0 / 165.0);
        assert_eq!(paced_frame_interval(Some(hz165)), hz165 * 2);

        let hz240 = Duration::from_secs_f64(1.0 / 240.0);
        assert_eq!(paced_frame_interval(Some(hz240)), hz240 * 4);
    }
}

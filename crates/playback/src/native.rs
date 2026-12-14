use std::{ffi::c_void, os::fd::AsFd};

use rigili_player::{HdrCapabilities, NATIVE_SLOTS, NativeFrame, TransferKind, VideoColorInfo};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{Backend, ObjectId},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer, wl_compositor, wl_region, wl_registry, wl_surface},
};
use wayland_protocols::wp::{
    color_management::v1::client::{
        wp_color_management_surface_v1::{self, WpColorManagementSurfaceV1},
        wp_color_manager_v1::{self, WpColorManagerV1},
        wp_image_description_creator_params_v1::{self, WpImageDescriptionCreatorParamsV1},
        wp_image_description_v1::{self, WpImageDescriptionV1},
    },
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
    },
};

const DRM_FORMAT_ABGR2101010: u32 = u32::from_le_bytes(*b"AB30");
const DRM_FORMAT_ARGB2101010: u32 = u32::from_le_bytes(*b"AR30");

pub(super) struct WaylandOutput {
    connection: Connection,
    queue: EventQueue<OutputState>,
    state: OutputState,
    surface: wl_surface::WlSurface,
    dmabuf: ZwpLinuxDmabufV1,
    color_manager: Option<WpColorManagerV1>,
    color_surface: Option<WpColorManagementSurfaceV1>,
    applied_color: VideoColorInfo,
    buffers: [Option<CachedBuffer>; NATIVE_SLOTS],
}

struct CachedBuffer {
    generation: u64,
    fourcc: u32,
    width: u32,
    height: u32,
    buffer: wl_buffer::WlBuffer,
    params: ZwpLinuxBufferParamsV1,
}

#[derive(Default)]
struct ColorSupport {
    parametric: bool,
    perceptual: bool,
    bt2020: bool,
    pq: bool,
    hlg: bool,
    set_mastering_display_primaries: bool,
    ab30: bool,
    ar30: bool,
}

#[derive(Default)]
struct OutputState {
    released: Vec<u8>,
    failed: bool,
    color: ColorSupport,
    image_desc_status: Option<bool>,
}

impl WaylandOutput {
    pub(super) fn new(display: *mut c_void, surface: *mut c_void) -> Result<Self, String> {
        // SAFETY: the display belongs to the live GPUI Wayland connection and
        // the backend never disconnects a foreign display.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);
        // SAFETY: the surface was created on the same connection by GPUI.
        let id = unsafe { ObjectId::from_ptr(wl_surface::WlSurface::interface(), surface.cast()) }
            .map_err(|error| format!("invalid wl_surface: {error}"))?;
        let surface = wl_surface::WlSurface::from_id(&connection, id)
            .map_err(|error| format!("invalid wl_surface id: {error}"))?;
        let (globals, mut queue) = registry_queue_init::<OutputState>(&connection)
            .map_err(|error| format!("wayland registry: {error}"))?;
        let qh = queue.handle();
        // Bind v2..=3 so compositors advertise supported formats/modifiers directly.
        let dmabuf = globals
            .bind::<ZwpLinuxDmabufV1, OutputState, ()>(&qh, 2..=3, ())
            .map_err(|error| format!("linux-dmabuf unavailable: {error}"))?;
        let color_manager = globals
            .bind::<WpColorManagerV1, OutputState, ()>(&qh, 1..=3, ())
            .ok();
        let compositor = globals
            .bind::<wl_compositor::WlCompositor, OutputState, ()>(&qh, 1..=6, ())
            .map_err(|error| format!("wl_compositor unavailable: {error}"))?;
        let empty_region = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&empty_region));
        surface.commit();
        empty_region.destroy();

        let mut state = OutputState::default();
        let _ = queue.roundtrip(&mut state);

        let hdr_ready = color_manager.is_some()
            && state.color.parametric
            && state.color.perceptual
            && state.color.bt2020
            && (state.color.pq || state.color.hlg)
            && (state.color.ab30 || state.color.ar30);
        let color_surface = hdr_ready
            .then(|| color_manager.as_ref().map(|cm| cm.get_surface(&surface, &qh, ())))
            .flatten();
        let _ = connection.flush();

        let output = Self {
            connection,
            queue,
            state,
            surface,
            dmabuf,
            color_manager,
            color_surface,
            applied_color: VideoColorInfo::default(),
            buffers: std::array::from_fn(|_| None),
        };
        let caps = output.hdr_capabilities();
        rigili_monitor::monitor!(
            "player",
            "wayland hdr caps: color_manager={} pq={} hlg={} ab30={} ar30={}",
            output.color_manager.is_some(),
            caps.pq,
            caps.hlg,
            caps.ab30,
            caps.ar30
        );
        Ok(output)
    }

    pub(super) fn hdr_capabilities(&self) -> HdrCapabilities {
        let ready = self.color_surface.is_some();
        HdrCapabilities {
            pq: ready && self.state.color.pq,
            hlg: ready && self.state.color.hlg,
            ab30: self.state.color.ab30,
            ar30: self.state.color.ar30,
        }
    }

    /// Dispatches compositor events and returns the slots it released.
    pub(super) fn poll(&mut self) -> Result<Vec<u8>, String> {
        let _ = self.connection.flush();
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|error| format!("wayland dispatch: {error}"))?;
        if self.state.failed {
            return Err("the compositor rejected the dmabuf".into());
        }
        Ok(std::mem::take(&mut self.state.released))
    }

    pub(super) fn present(&mut self, frame: &NativeFrame) -> Result<(), String> {
        let slot = frame.slot as usize;
        if slot >= NATIVE_SLOTS {
            return Err(format!("invalid native frame slot {slot}"));
        }
        let stale = self.buffers[slot].as_ref().is_none_or(|buffer| {
            buffer.generation != frame.dmabuf.generation
                || buffer.fourcc != frame.dmabuf.fourcc
                || buffer.width != frame.width
                || buffer.height != frame.height
        });
        if stale {
            self.create_buffer(slot, frame)?;
        }

        if frame.color != self.applied_color {
            self.apply_color_description(frame.color);
        }

        let buffer = &self.buffers[slot]
            .as_ref()
            .ok_or("missing wl_buffer")?
            .buffer;
        self.surface.attach(Some(buffer), 0, 0);
        if self.surface.version() >= 4 {
            self.surface
                .damage_buffer(0, 0, frame.width as i32, frame.height as i32);
        } else {
            self.surface
                .damage(0, 0, frame.width as i32, frame.height as i32);
        }
        self.surface.commit();
        let _ = self.connection.flush();
        Ok(())
    }

    fn apply_color_description(&mut self, color: VideoColorInfo) {
        let Some(color_surface) = &self.color_surface else {
            self.applied_color = VideoColorInfo::default();
            return;
        };
        if color.transfer == TransferKind::Sdr {
            color_surface.unset_image_description();
            self.applied_color = VideoColorInfo::default();
            return;
        }
        let Some(color_manager) = &self.color_manager else {
            return;
        };

        let tf = match color.transfer {
            TransferKind::Pq if self.state.color.pq => {
                wp_color_manager_v1::TransferFunction::St2084Pq
            }
            TransferKind::Hlg if self.state.color.hlg => {
                wp_color_manager_v1::TransferFunction::Hlg
            }
            _ => return,
        };

        let qh = self.queue.handle();
        let creator = color_manager.create_parametric_creator(&qh, ());
        creator.set_primaries_named(wp_color_manager_v1::Primaries::Bt2020);
        creator.set_tf_named(tf);

        let default_max_nits = match color.transfer {
            TransferKind::Pq => 10_000u32,
            TransferKind::Hlg => 1_000u32,
            TransferKind::Sdr => 100u32,
        };
        let mut eff_min_10k = 50u32;
        let mut eff_max_nits = default_max_nits;

        if self.state.color.set_mastering_display_primaries
            && color.mastering_max_nits > 0
            && color.mastering_max_nits <= default_max_nits
            && u64::from(color.mastering_min_ten_thousandths)
                < u64::from(color.mastering_max_nits) * 10_000
        {
            creator.set_mastering_luminance(
                color.mastering_min_ten_thousandths,
                color.mastering_max_nits,
            );
            eff_min_10k = color.mastering_min_ten_thousandths;
            eff_max_nits = color.mastering_max_nits;
        }

        let valid_cll = color.max_cll > 0
            && color.max_cll <= eff_max_nits
            && u64::from(color.max_cll) * 10_000 > u64::from(eff_min_10k);
        let valid_fall = color.max_fall > 0
            && color.max_fall <= eff_max_nits
            && u64::from(color.max_fall) * 10_000 > u64::from(eff_min_10k)
            && (!valid_cll || color.max_fall <= color.max_cll);
        if valid_cll {
            creator.set_max_cll(color.max_cll);
        }
        if valid_fall {
            creator.set_max_fall(color.max_fall);
        }

        self.state.image_desc_status = None;
        let desc = creator.create(&qh, ());
        let _ = self.queue.roundtrip(&mut self.state);
        if self.state.image_desc_status == Some(true) {
            color_surface
                .set_image_description(&desc, wp_color_manager_v1::RenderIntent::Perceptual);
            self.applied_color = color;
        }
        desc.destroy();
    }

    /// Applies pending geometry set by the compositor or the window.
    pub(super) fn commit(&self) {
        self.surface.commit();
        let _ = self.connection.flush();
    }

    fn create_buffer(&mut self, slot: usize, frame: &NativeFrame) -> Result<(), String> {
        if let Some(buffer) = self.buffers[slot].take() {
            buffer.buffer.destroy();
            buffer.params.destroy();
        }

        let params: ZwpLinuxBufferParamsV1 = self.dmabuf.create_params(&self.queue.handle(), ());
        for (index, plane) in frame.dmabuf.planes.iter().enumerate() {
            params.add(
                plane.fd.as_fd(),
                index as u32,
                plane.offset,
                plane.stride,
                (frame.dmabuf.modifier >> 32) as u32,
                (frame.dmabuf.modifier & 0xffff_ffff) as u32,
            );
        }
        let buffer = params.create_immed(
            frame.width as i32,
            frame.height as i32,
            frame.dmabuf.fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.queue.handle(),
            slot as u8,
        );

        self.buffers[slot] = Some(CachedBuffer {
            generation: frame.dmabuf.generation,
            fourcc: frame.dmabuf.fourcc,
            width: frame.width,
            height: frame.height,
            buffer,
            params,
        });
        Ok(())
    }
}

impl Drop for WaylandOutput {
    fn drop(&mut self) {
        if let Some(surface) = self.color_surface.take() {
            surface.destroy();
        }
        if let Some(manager) = self.color_manager.take() {
            manager.destroy();
        }
        for buffer in self.buffers.iter_mut().filter_map(Option::take) {
            buffer.buffer.destroy();
            buffer.params.destroy();
        }
        self.dmabuf.destroy();
        let _ = self.connection.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for OutputState {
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

impl Dispatch<wl_compositor::WlCompositor, ()> for OutputState {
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

impl Dispatch<wl_region::WlRegion, ()> for OutputState {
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

impl Dispatch<ZwpLinuxDmabufV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let format = match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => format,
            zwp_linux_dmabuf_v1::Event::Modifier { format, .. } => format,
            _ => return,
        };
        if format == DRM_FORMAT_ABGR2101010 {
            state.color.ab30 = true;
        } else if format == DRM_FORMAT_ARGB2101010 {
            state.color.ar30 = true;
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for OutputState {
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

impl Dispatch<wl_buffer::WlBuffer, u8> for OutputState {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        slot: &u8,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released.push(*slot);
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_color_manager_v1::Event::SupportedFeature {
                feature: WEnum::Value(feature),
            } => match feature {
                wp_color_manager_v1::Feature::Parametric => state.color.parametric = true,
                wp_color_manager_v1::Feature::SetMasteringDisplayPrimaries => {
                    state.color.set_mastering_display_primaries = true;
                }
                _ => {}
            },
            wp_color_manager_v1::Event::SupportedIntent {
                render_intent: WEnum::Value(wp_color_manager_v1::RenderIntent::Perceptual),
            } => state.color.perceptual = true,
            wp_color_manager_v1::Event::SupportedPrimariesNamed {
                primaries: WEnum::Value(wp_color_manager_v1::Primaries::Bt2020),
            } => state.color.bt2020 = true,
            wp_color_manager_v1::Event::SupportedTfNamed {
                tf: WEnum::Value(tf),
            } => match tf {
                wp_color_manager_v1::TransferFunction::St2084Pq => state.color.pq = true,
                wp_color_manager_v1::TransferFunction::Hlg => state.color.hlg = true,
                _ => {}
            },
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceV1, ()> for OutputState {
    fn event(
        _: &mut Self,
        _: &WpColorManagementSurfaceV1,
        _: wp_color_management_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpImageDescriptionCreatorParamsV1, ()> for OutputState {
    fn event(
        _: &mut Self,
        _: &WpImageDescriptionCreatorParamsV1,
        _: wp_image_description_creator_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpImageDescriptionV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Ready { .. }
            | wp_image_description_v1::Event::Ready2 { .. } => {
                state.image_desc_status = Some(true);
            }
            wp_image_description_v1::Event::Failed { .. } => {
                state.image_desc_status = Some(false);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a live Wayland compositor"]
    fn probes_live_wayland_hdr_capabilities_and_creates_pq_description() {
        let connection = Connection::connect_to_env().expect("connect to Wayland");
        let (globals, mut queue) =
            registry_queue_init::<OutputState>(&connection).expect("wayland registry");
        let qh = queue.handle();
        let dmabuf = globals
            .bind::<ZwpLinuxDmabufV1, OutputState, ()>(&qh, 2..=3, ())
            .expect("zwp_linux_dmabuf_v1");
        let color_manager = globals
            .bind::<WpColorManagerV1, OutputState, ()>(&qh, 1..=3, ())
            .ok();
        let mut state = OutputState::default();
        queue.roundtrip(&mut state).expect("roundtrip");

        println!(
            "live wayland HDR probe: color_manager={} parametric={} perceptual={} bt2020={} pq={} hlg={} mdcv={} ab30={} ar30={}",
            color_manager.is_some(),
            state.color.parametric,
            state.color.perceptual,
            state.color.bt2020,
            state.color.pq,
            state.color.hlg,
            state.color.set_mastering_display_primaries,
            state.color.ab30,
            state.color.ar30,
        );

        if let Some(cm) = color_manager {
            if state.color.parametric && state.color.bt2020 && state.color.pq {
                let creator = cm.create_parametric_creator(&qh, ());
                creator.set_primaries_named(wp_color_manager_v1::Primaries::Bt2020);
                creator.set_tf_named(wp_color_manager_v1::TransferFunction::St2084Pq);
                if state.color.set_mastering_display_primaries {
                    creator.set_mastering_luminance(50, 1000);
                }
                creator.set_max_cll(1000);
                creator.set_max_fall(400);
                state.image_desc_status = None;
                let desc = creator.create(&qh, ());
                queue.roundtrip(&mut state).expect("image description roundtrip");
                assert_eq!(state.image_desc_status, Some(true));
                desc.destroy();
            }
            cm.destroy();
        }
        dmabuf.destroy();
    }
}

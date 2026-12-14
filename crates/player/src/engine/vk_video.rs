use std::{
    ffi::CStr,
    os::fd::{AsFd, FromRawFd, IntoRawFd, OwnedFd},
    ptr,
};

use ash::{ext, khr, vk};

use crate::{Dmabuf, DmabufPlane, NATIVE_SLOTS, NativeFrame, VideoSize};

use super::ffmpeg::{PIX_NV12, PIX_P010, PIX_YUV420P, PIX_YUV420P10, RawVideoFrame, VaapiDmabuf};

const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_R8: u32 = u32::from_le_bytes(*b"R8  ");
const DRM_FORMAT_GR88: u32 = u32::from_le_bytes(*b"GR88");
const DRM_FORMAT_R16: u32 = u32::from_le_bytes(*b"R16 ");
const DRM_FORMAT_GR32: u32 = u32::from_le_bytes(*b"GR32");
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const SLOT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

const WGSL_VIDEO: &str = r#"
struct Params {
    // Letterboxed video rect in normalized [0..1] viewport UV space: (x0, y0, x1, y1)
    rect: vec4<f32>,
    // mode: 0 = bi-planar (NV12/P010), 1 = tri-planar (YUV420P/10)
    // color_space: 0 = BT.709, 1 = BT.601, 2 = BT.2020
    // color_trc: 0 = SDR, 1 = PQ, 2 = HLG
    // full_range: 0 = limited, 1 = full
    flags: vec4<u32>,
    // shift_scale: multiplier for 10-bit unpacked YUV420P10 (64.0) vs normalized (1.0)
    shift_scale: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var video_sampler: sampler;
@group(0) @binding(1) var tex_y: texture_2d<f32>;
@group(0) @binding(2) var tex_u: texture_2d<f32>;
@group(0) @binding(3) var tex_v: texture_2d<f32>;
@group(0) @binding(4) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    let x = f32((idx & 1u) * 2u) - 1.0;
    let y = 1.0 - f32(((idx >> 1u) & 1u) * 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>(f32(idx & 1u), f32((idx >> 1u) & 1u));
    return out;
}

fn pq_to_linear(v: vec3<f32>) -> vec3<f32> {
    let m1 = 0.1593017578125;
    let m2 = 78.84375;
    let c1 = 0.8359375;
    let c2 = 18.8515625;
    let c3 = 18.6875;
    let p = pow(max(v, vec3<f32>(0.0)), vec3<f32>(1.0 / m2));
    let num = max(p - vec3<f32>(c1), vec3<f32>(0.0));
    let den = max(vec3<f32>(c2) - vec3<f32>(c3) * p, vec3<f32>(1e-6));
    return pow(num / den, vec3<f32>(1.0 / m1)) * 100.0;
}

fn hlg_to_linear(v: vec3<f32>) -> vec3<f32> {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;
    let lo = (v * v) / 3.0;
    let hi = (exp((v - vec3<f32>(c)) / a) + vec3<f32>(b)) / 12.0;
    return select(hi, lo, v <= vec3<f32>(0.5)) * 10.0;
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let clamped = clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = clamped * 12.92;
    let hi = 1.055 * pow(clamped, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(hi, lo, clamped <= vec3<f32>(0.0031308));
}

fn tonemap_hdr(linear_bt2020: vec3<f32>) -> vec3<f32> {
    // BT.2020 linear -> BT.709 linear
    let r = 1.6605 * linear_bt2020.r - 0.5876 * linear_bt2020.g - 0.0728 * linear_bt2020.b;
    let g = -0.1246 * linear_bt2020.r + 1.1329 * linear_bt2020.g - 0.0083 * linear_bt2020.b;
    let b = -0.0182 * linear_bt2020.r - 0.1006 * linear_bt2020.g + 1.1187 * linear_bt2020.b;
    let rgb709 = max(vec3<f32>(r, g, b), vec3<f32>(0.0));
    // Smooth Reinhard-extended tone curve preserving highlights
    let mapped = rgb709 / (rgb709 + vec3<f32>(1.0));
    return linear_to_srgb(mapped);
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    let r = params.rect;
    if (input.uv.x < r.x || input.uv.x > r.z || input.uv.y < r.y || input.uv.y > r.w) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let uv = (input.uv - r.xy) / max(r.zw - r.xy, vec2<f32>(1e-5));

    let mode = params.flags.x;
    let cs = params.flags.y;
    let trc = params.flags.z;
    let full = params.flags.w;

    var y = textureSample(tex_y, video_sampler, uv).r * params.shift_scale;
    var cb: f32;
    var cr: f32;
    if (mode == 0u) {
        let uv_s = textureSample(tex_u, video_sampler, uv).rg * params.shift_scale;
        cb = uv_s.x;
        cr = uv_s.y;
    } else {
        cb = textureSample(tex_u, video_sampler, uv).r * params.shift_scale;
        cr = textureSample(tex_v, video_sampler, uv).r * params.shift_scale;
    }

    if (full == 0u) {
        y = (y - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (cb - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (cr - 128.0 / 255.0) * (255.0 / 224.0);
    } else {
        cb = cb - 0.5;
        cr = cr - 0.5;
    }

    var rgb: vec3<f32>;
    if (cs == 1u) {
        // BT.601
        rgb = vec3<f32>(
            y + 1.402 * cr,
            y - 0.344136 * cb - 0.714136 * cr,
            y + 1.772 * cb,
        );
    } else if (cs == 2u) {
        // BT.2020
        rgb = vec3<f32>(
            y + 1.4746 * cr,
            y - 0.164553 * cb - 0.571353 * cr,
            y + 1.8814 * cb,
        );
    } else {
        // BT.709
        rgb = vec3<f32>(
            y + 1.5748 * cr,
            y - 0.187324 * cb - 0.468124 * cr,
            y + 1.8556 * cb,
        );
    }

    if (trc == 1u) {
        rgb = tonemap_hdr(pq_to_linear(rgb));
    } else if (trc == 2u) {
        rgb = tonemap_hdr(hlg_to_linear(rgb));
    } else {
        rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    }

    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct VideoParams {
    rect: [f32; 4],
    flags: [u32; 4],
    shift_scale: f32,
    _pad: [f32; 3],
}

struct VkBufferAlloc {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    size: usize,
}

struct VkImageAlloc {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    format: vk::Format,
    width: u32,
    height: u32,
}

struct OutputSlot {
    image: Option<VkImageAlloc>,
    framebuffer: Option<vk::Framebuffer>,
    dmabuf: Option<Dmabuf>,
}

impl OutputSlot {
    fn empty() -> Self {
        Self {
            image: None,
            framebuffer: None,
            dmabuf: None,
        }
    }
}

pub(super) struct VkVideoRenderer {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    ext_memory_fd: khr::external_memory_fd::Device,
    ext_drm_modifier: Option<ext::image_drm_format_modifier::Device>,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    export_modifiers: Vec<u64>,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    render_pass: vk::RenderPass,
    descriptor_set_layout: vk::DescriptorSetLayout,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    params_buf: VkBufferAlloc,
    staging: Option<VkBufferAlloc>,
    dummy_tex: VkImageAlloc,
    sw_planes: [Option<VkImageAlloc>; 3],
    slots: [OutputSlot; NATIVE_SLOTS],
    slot_size: VideoSize,
    next_generation: u64,
}

// SAFETY: VkVideoRenderer is exclusively owned by a single player worker thread.
unsafe impl Send for VkVideoRenderer {}

impl VkVideoRenderer {
    pub(super) fn new() -> Result<Self, String> {
        let spv = compile_video_wgsl()?;

        // SAFETY: dynamically loads system libvulkan.so.1.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| format!("load Vulkan loader: {error}"))?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"rigili-video")
            .api_version(vk::API_VERSION_1_1);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: create_info points to valid stack structs.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|error| format!("create Vulkan instance: {error}"))?;

        let selection = match select_device(&instance) {
            Ok(sel) => sel,
            Err(error) => {
                // SAFETY: instance has no child objects yet.
                unsafe { instance.destroy_instance(None) };
                return Err(error);
            }
        };

        let mut enabled_exts = vec![
            khr::external_memory_fd::NAME.as_ptr(),
            ext::external_memory_dma_buf::NAME.as_ptr(),
        ];
        if selection.has_drm_modifier {
            enabled_exts.push(khr::image_format_list::NAME.as_ptr());
            enabled_exts.push(ext::image_drm_format_modifier::NAME.as_ptr());
        }

        let queue_priority = [1.0f32];
        let queue_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(selection.queue_family)
            .queue_priorities(&queue_priority)];
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&enabled_exts);

        // SAFETY: physical device and extension names were verified in select_device.
        let device = match unsafe { instance.create_device(selection.pdev, &device_info, None) } {
            Ok(device) => device,
            Err(error) => {
                // SAFETY: instance has no child objects yet.
                unsafe { instance.destroy_instance(None) };
                return Err(format!("create Vulkan device: {error}"));
            }
        };

        let ext_memory_fd = khr::external_memory_fd::Device::new(&instance, &device);
        let ext_drm_modifier = selection
            .has_drm_modifier
            .then(|| ext::image_drm_format_modifier::Device::new(&instance, &device));
        // SAFETY: queue family 0 was requested.
        let queue = unsafe { device.get_device_queue(selection.queue_family, 0) };
        // SAFETY: physical device belongs to instance.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(selection.pdev) };

        let init = (|| -> Result<_, String> {
            let cmd_pool_info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(selection.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            // SAFETY: valid device.
            let cmd_pool = unsafe { device.create_command_pool(&cmd_pool_info, None) }
                .map_err(|error| format!("create video command pool: {error}"))?;
            let cmd_alloc = vk::CommandBufferAllocateInfo::default()
                .command_pool(cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            // SAFETY: cmd_pool belongs to device.
            let cmd_buf = unsafe { device.allocate_command_buffers(&cmd_alloc) }
                .map_err(|error| format!("allocate video command buffer: {error}"))?[0];
            // SAFETY: valid device.
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
                .map_err(|error| format!("create video fence: {error}"))?;

            let render_pass = create_render_pass(&device)?;
            let descriptor_set_layout = create_descriptor_set_layout(&device)?;
            let (descriptor_pool, descriptor_set) =
                create_descriptor_set(&device, descriptor_set_layout)?;
            let (pipeline_layout, pipeline) =
                create_pipeline(&device, render_pass, descriptor_set_layout, &spv)?;

            let sampler_info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            // SAFETY: valid device.
            let sampler = unsafe { device.create_sampler(&sampler_info, None) }
                .map_err(|error| format!("create video sampler: {error}"))?;

            let params_buf = create_host_buffer(
                &device,
                &memory_properties,
                std::mem::size_of::<VideoParams>(),
                vk::BufferUsageFlags::UNIFORM_BUFFER,
            )?;
            let dummy_tex = create_sampled_image(
                &device,
                &memory_properties,
                1,
                1,
                vk::Format::R8_UNORM,
            )?;
            transition_image(
                &device,
                queue,
                cmd_buf,
                fence,
                dummy_tex.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            )?;

            Ok((
                cmd_pool,
                cmd_buf,
                fence,
                render_pass,
                descriptor_set_layout,
                descriptor_pool,
                descriptor_set,
                pipeline_layout,
                pipeline,
                sampler,
                params_buf,
                dummy_tex,
            ))
        })();

        match init {
            Ok((
                cmd_pool,
                cmd_buf,
                fence,
                render_pass,
                descriptor_set_layout,
                descriptor_pool,
                descriptor_set,
                pipeline_layout,
                pipeline,
                sampler,
                params_buf,
                dummy_tex,
            )) => Ok(Self {
                _entry: entry,
                instance,
                device,
                ext_memory_fd,
                ext_drm_modifier,
                memory_properties,
                export_modifiers: selection.export_modifiers,
                queue,
                cmd_pool,
                cmd_buf,
                fence,
                render_pass,
                descriptor_set_layout,
                descriptor_pool,
                descriptor_set,
                pipeline_layout,
                pipeline,
                sampler,
                params_buf,
                staging: None,
                dummy_tex,
                sw_planes: [None, None, None],
                slots: std::array::from_fn(|_| OutputSlot::empty()),
                slot_size: VideoSize::default(),
                next_generation: 1,
            }),
            Err(error) => {
                // SAFETY: clean up device and instance on init failure.
                unsafe {
                    let _ = device.device_wait_idle();
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
                Err(error)
            }
        }
    }

    pub(super) fn render_vaapi(
        &mut self,
        slot_index: usize,
        viewport: VideoSize,
        frame: &RawVideoFrame,
        vaapi: &VaapiDmabuf,
    ) -> Result<NativeFrame, String> {
        if vaapi.layers.len() < 2 {
            return Err("VA-API export returned fewer than 2 layers".into());
        }
        self.ensure_slots(viewport)?;

        let imported_y = self.import_vaapi_layer(vaapi, 0, vaapi.width, vaapi.height)?;
        let imported_uv = match self.import_vaapi_layer(
            vaapi,
            1,
            vaapi.width.div_ceil(2),
            vaapi.height.div_ceil(2),
        ) {
            Ok(img) => img,
            Err(error) => {
                destroy_image_alloc(&self.device, imported_y);
                return Err(error);
            }
        };

        let result = self.draw_to_slot(
            slot_index,
            viewport,
            VideoSize::new(frame.width.max(1) as u32, frame.height.max(1) as u32),
            imported_y.view,
            imported_uv.view,
            self.dummy_tex.view,
            0,
            frame.color_space,
            frame.color_trc,
            frame.full_range,
            1.0,
            true,
            &[imported_y.image, imported_uv.image],
        );

        // SAFETY: draw_to_slot waited on the fence, so imported images are no longer in use.
        destroy_image_alloc(&self.device, imported_uv);
        destroy_image_alloc(&self.device, imported_y);
        result
    }

    pub(super) fn render_software(
        &mut self,
        slot_index: usize,
        viewport: VideoSize,
        frame: &RawVideoFrame,
    ) -> Result<NativeFrame, String> {
        let w = frame.width.max(1) as u32;
        let h = frame.height.max(1) as u32;
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        self.ensure_slots(viewport)?;

        let (mode, shift_scale) = match frame.pix_fmt {
            PIX_YUV420P => {
                self.upload_sw_plane(0, w, h, vk::Format::R8_UNORM, 1, frame.planes[0], frame.linesize[0])?;
                self.upload_sw_plane(1, cw, ch, vk::Format::R8_UNORM, 1, frame.planes[1], frame.linesize[1])?;
                self.upload_sw_plane(2, cw, ch, vk::Format::R8_UNORM, 1, frame.planes[2], frame.linesize[2])?;
                (1u32, 1.0f32)
            }
            PIX_YUV420P10 => {
                self.upload_sw_plane(0, w, h, vk::Format::R16_UNORM, 2, frame.planes[0], frame.linesize[0])?;
                self.upload_sw_plane(1, cw, ch, vk::Format::R16_UNORM, 2, frame.planes[1], frame.linesize[1])?;
                self.upload_sw_plane(2, cw, ch, vk::Format::R16_UNORM, 2, frame.planes[2], frame.linesize[2])?;
                (1u32, 64.0f32)
            }
            PIX_NV12 => {
                self.upload_sw_plane(0, w, h, vk::Format::R8_UNORM, 1, frame.planes[0], frame.linesize[0])?;
                self.upload_sw_plane(1, cw, ch, vk::Format::R8G8_UNORM, 2, frame.planes[1], frame.linesize[1])?;
                (0u32, 1.0f32)
            }
            PIX_P010 => {
                self.upload_sw_plane(0, w, h, vk::Format::R16_UNORM, 2, frame.planes[0], frame.linesize[0])?;
                self.upload_sw_plane(1, cw, ch, vk::Format::R16G16_UNORM, 4, frame.planes[1], frame.linesize[1])?;
                (0u32, 1.0f32)
            }
            other => return Err(format!("unsupported software pixel format {other}")),
        };

        let y_view = self.sw_planes[0].as_ref().ok_or("missing Y plane")?.view;
        let u_view = self.sw_planes[1].as_ref().ok_or("missing U/UV plane")?.view;
        let v_view = self.sw_planes[2]
            .as_ref()
            .map_or(self.dummy_tex.view, |p| p.view);

        self.draw_to_slot(
            slot_index,
            viewport,
            VideoSize::new(w, h),
            y_view,
            u_view,
            v_view,
            mode,
            frame.color_space,
            frame.color_trc,
            frame.full_range,
            shift_scale,
            false,
            &[],
        )
    }

    pub(super) fn release_resources(&mut self) {
        // SAFETY: wait for GPU idle before releasing slot and plane textures.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_slots();
        for plane in &mut self.sw_planes {
            if let Some(img) = plane.take() {
                destroy_image_alloc(&self.device, img);
            }
        }
        if let Some(staging) = self.staging.take() {
            destroy_buffer_alloc(&self.device, staging);
        }
        self.slot_size = VideoSize::default();
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_to_slot(
        &mut self,
        slot_index: usize,
        viewport: VideoSize,
        video_size: VideoSize,
        y_view: vk::ImageView,
        u_view: vk::ImageView,
        v_view: vk::ImageView,
        mode: u32,
        color_space: i32,
        color_trc: i32,
        full_range: i32,
        shift_scale: f32,
        transition_external: bool,
        external_images: &[vk::Image],
    ) -> Result<NativeFrame, String> {
        let framebuffer = self.slots[slot_index]
            .framebuffer
            .ok_or("missing video slot framebuffer")?;

        let rect = letterbox_rect(viewport, video_size);
        let params = VideoParams {
            rect,
            flags: [
                mode,
                color_space.max(0) as u32,
                color_trc.max(0) as u32,
                full_range.max(0) as u32,
            ],
            shift_scale,
            _pad: [0.0; 3],
        };
        // SAFETY: params_buf is persistently mapped for size_of::<VideoParams>().
        unsafe {
            ptr::copy_nonoverlapping(
                (&params as *const VideoParams).cast::<u8>(),
                self.params_buf.mapped,
                std::mem::size_of::<VideoParams>(),
            );
        }

        update_video_descriptors(
            &self.device,
            self.descriptor_set,
            self.sampler,
            y_view,
            u_view,
            v_view,
            self.params_buf.buffer,
        );

        let render_pass = self.render_pass;
        let pipeline = self.pipeline;
        let pipeline_layout = self.pipeline_layout;
        let descriptor_set = self.descriptor_set;

        run_one_shot(
            &self.device,
            self.queue,
            self.cmd_buf,
            self.fence,
            |device, cmd| {
                // SAFETY: all handles belong to device and stay alive until fence completes.
                unsafe {
                    if transition_external {
                        for &img in external_images {
                            cmd_image_barrier(
                                device,
                                cmd,
                                img,
                                vk::ImageLayout::GENERAL,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                                vk::AccessFlags::MEMORY_WRITE,
                                vk::AccessFlags::SHADER_READ,
                                vk::PipelineStageFlags::TOP_OF_PIPE,
                                vk::PipelineStageFlags::FRAGMENT_SHADER,
                            );
                        }
                    }

                    let rp_begin = vk::RenderPassBeginInfo::default()
                        .render_pass(render_pass)
                        .framebuffer(framebuffer)
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent: vk::Extent2D {
                                width: viewport.width,
                                height: viewport.height,
                            },
                        });
                    device.cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);
                    device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline_layout,
                        0,
                        &[descriptor_set],
                        &[],
                    );
                    let vp = [vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: viewport.width as f32,
                        height: viewport.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }];
                    let scissor = [vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D {
                            width: viewport.width,
                            height: viewport.height,
                        },
                    }];
                    device.cmd_set_viewport(cmd, 0, &vp);
                    device.cmd_set_scissor(cmd, 0, &scissor);
                    device.cmd_draw(cmd, 4, 1, 0, 0);
                    device.cmd_end_render_pass(cmd);

                    let mem_barrier = [vk::MemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                        .dst_access_mask(vk::AccessFlags::MEMORY_READ)];
                    device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                        vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                        vk::DependencyFlags::empty(),
                        &mem_barrier,
                        &[],
                        &[],
                    );
                }
            },
        )?;

        let dmabuf = self.slots[slot_index]
            .dmabuf
            .as_ref()
            .ok_or("missing exported slot dmabuf")?
            .try_clone()
            .map_err(|error| format!("clone video dmabuf fd: {error}"))?;
        Ok(NativeFrame {
            slot: slot_index as u8,
            width: viewport.width,
            height: viewport.height,
            dmabuf,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_sw_plane(
        &mut self,
        index: usize,
        width: u32,
        height: u32,
        format: vk::Format,
        bpp: usize,
        src: *const u8,
        linesize: i32,
    ) -> Result<(), String> {
        if src.is_null() || linesize <= 0 {
            return Err("missing software video plane pointer".into());
        }
        let needs_new = self.sw_planes[index].as_ref().is_none_or(|p| {
            p.width != width || p.height != height || p.format != format
        });
        if needs_new {
            if let Some(old) = self.sw_planes[index].take() {
                destroy_image_alloc(&self.device, old);
            }
            let img = create_sampled_image(&self.device, &self.memory_properties, width, height, format)?;
            transition_image(
                &self.device,
                self.queue,
                self.cmd_buf,
                self.fence,
                img.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            )?;
            self.sw_planes[index] = Some(img);
        }

        let row_bytes = (width as usize) * bpp;
        let needed = row_bytes * (height as usize);
        if self.staging.as_ref().is_none_or(|buf| buf.size < needed) {
            if let Some(old) = self.staging.take() {
                destroy_buffer_alloc(&self.device, old);
            }
            let alloc_size = needed.next_power_of_two().max(256 * 1024);
            self.staging = Some(create_host_buffer(
                &self.device,
                &self.memory_properties,
                alloc_size,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?);
        }
        let staging = self.staging.as_ref().ok_or("missing staging buffer")?;
        let stride = linesize as usize;
        // SAFETY: FFmpeg guarantees src holds height rows of at least row_bytes at stride spacing.
        unsafe {
            for row in 0..height as usize {
                ptr::copy_nonoverlapping(
                    src.add(row * stride),
                    staging.mapped.add(row * row_bytes),
                    row_bytes,
                );
            }
        }

        let target_image = self.sw_planes[index].as_ref().ok_or("missing plane")?.image;
        let staging_buf = staging.buffer;
        run_one_shot(
            &self.device,
            self.queue,
            self.cmd_buf,
            self.fence,
            |device, cmd| {
                // SAFETY: target_image is in SHADER_READ_ONLY_OPTIMAL; staging_buf holds needed bytes.
                unsafe {
                    cmd_image_barrier(
                        device,
                        cmd,
                        target_image,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::SHADER_READ,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                    );
                    let region = [vk::BufferImageCopy::default()
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_extent(vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        })];
                    device.cmd_copy_buffer_to_image(
                        cmd,
                        staging_buf,
                        target_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &region,
                    );
                    cmd_image_barrier(
                        device,
                        cmd,
                        target_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::SHADER_READ,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                    );
                }
            },
        )
    }

    fn import_vaapi_layer(
        &self,
        vaapi: &VaapiDmabuf,
        layer_idx: usize,
        width: u32,
        height: u32,
    ) -> Result<VkImageAlloc, String> {
        let layer = vaapi.layers.get(layer_idx).ok_or("missing VA-API layer")?;
        let object = vaapi
            .objects
            .get(layer.object_index)
            .ok_or("invalid VA-API object index")?;
        let format = drm_plane_to_vk_format(layer.drm_format)?;
        let use_modifier = self.ext_drm_modifier.is_some();

        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let plane_layouts = [vk::SubresourceLayout {
            offset: u64::from(layer.offset),
            size: 0,
            row_pitch: u64::from(layer.pitch),
            array_pitch: 0,
            depth_pitch: 0,
        }];
        let mut drm_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(object.modifier)
            .plane_layouts(&plane_layouts);

        let mut img_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(if use_modifier {
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
            } else {
                vk::ImageTiling::LINEAR
            })
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_info);
        if use_modifier {
            img_info = img_info.push_next(&mut drm_explicit);
        }

        // SAFETY: img_info and chained structs live across create_image.
        let image = unsafe { self.device.create_image(&img_info, None) }
            .map_err(|error| format!("create imported VA-API image: {error}"))?;

        let dup_fd = object
            .fd
            .as_fd()
            .try_clone_to_owned()
            .map_err(|error| {
                // SAFETY: clean up image on fd clone error.
                unsafe { self.device.destroy_image(image, None) };
                format!("dup VA-API dmabuf fd: {error}")
            })?;

        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: dup_fd is a valid DMA-BUF fd.
        if let Err(error) = unsafe {
            self.ext_memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                dup_fd.as_fd().into_raw_fd_ref(),
                &mut fd_props,
            )
        } {
            // SAFETY: clean up image on query error.
            unsafe { self.device.destroy_image(image, None) };
            return Err(format!("query VA-API dmabuf fd properties: {error}"));
        }

        // SAFETY: image belongs to device.
        let mem_req = unsafe { self.device.get_image_memory_requirements(image) };
        let type_bits = mem_req.memory_type_bits & fd_props.memory_type_bits;
        let memory_type_index = find_memory_type(
            &self.memory_properties,
            type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(
                &self.memory_properties,
                type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .ok_or_else(|| {
            // SAFETY: clean up image on error.
            unsafe { self.device.destroy_image(image, None) };
            "no compatible Vulkan memory type for VA-API DMA-BUF".to_owned()
        })?;

        let raw_fd = dup_fd.into_raw_fd();
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_size = mem_req.size.max(u64::from(object.size));
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(alloc_size)
            .memory_type_index(memory_type_index)
            .push_next(&mut import_fd)
            .push_next(&mut dedicated);

        // SAFETY: raw_fd ownership transfers to Vulkan if allocate_memory succeeds.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(error) => {
                // SAFETY: allocate_memory failed so raw_fd is still owned by us.
                drop(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                unsafe { self.device.destroy_image(image, None) };
                return Err(format!("import VA-API DMA-BUF memory: {error}"));
            }
        };

        // SAFETY: memory matches image requirements.
        if let Err(error) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: clean up on bind error.
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("bind VA-API image memory: {error}"));
        }

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        // SAFETY: image is bound to memory.
        let view = match unsafe { self.device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: clean up on error.
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(format!("create VA-API image view: {error}"));
            }
        };

        Ok(VkImageAlloc {
            image,
            memory,
            view,
            format,
            width,
            height,
        })
    }

    fn ensure_slots(&mut self, size: VideoSize) -> Result<(), String> {
        if size.width == 0 || size.height == 0 {
            return Err("empty video viewport".into());
        }
        if self.slot_size == size && self.slots[0].image.is_some() {
            return Ok(());
        }

        // SAFETY: wait for GPU idle before replacing slot images.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_slots();

        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        for idx in 0..NATIVE_SLOTS {
            let (img, dmabuf) = self.create_exportable_slot(size.width, size.height, generation)?;
            transition_image(
                &self.device,
                self.queue,
                self.cmd_buf,
                self.fence,
                img.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::GENERAL,
            )?;

            let attachments = [img.view];
            let fb_info = vk::FramebufferCreateInfo::default()
                .render_pass(self.render_pass)
                .attachments(&attachments)
                .width(size.width)
                .height(size.height)
                .layers(1);
            // SAFETY: render_pass and img.view belong to device and match dimensions.
            let fb = match unsafe { self.device.create_framebuffer(&fb_info, None) } {
                Ok(fb) => fb,
                Err(error) => {
                    destroy_image_alloc(&self.device, img);
                    self.destroy_slots();
                    return Err(format!("create video slot framebuffer: {error}"));
                }
            };
            self.slots[idx] = OutputSlot {
                image: Some(img),
                framebuffer: Some(fb),
                dmabuf: Some(dmabuf),
            };
        }
        self.slot_size = size;
        Ok(())
    }

    fn destroy_slots(&mut self) {
        for slot in &mut self.slots {
            if let Some(fb) = slot.framebuffer.take() {
                // SAFETY: caller ensures device is idle.
                unsafe { self.device.destroy_framebuffer(fb, None) };
            }
            if let Some(img) = slot.image.take() {
                destroy_image_alloc(&self.device, img);
            }
            slot.dmabuf = None;
        }
    }

    fn create_exportable_slot(
        &self,
        width: u32,
        height: u32,
        generation: u64,
    ) -> Result<(VkImageAlloc, Dmabuf), String> {
        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_list_info = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
            .drm_format_modifiers(&self.export_modifiers);

        let use_drm_modifier =
            self.ext_drm_modifier.is_some() && !self.export_modifiers.is_empty();
        let mut img_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(SLOT_FORMAT)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(if use_drm_modifier {
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
            } else {
                vk::ImageTiling::LINEAR
            })
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_info);
        if use_drm_modifier {
            img_info = img_info.push_next(&mut mod_list_info);
        }

        // SAFETY: img_info and pNext chain stay alive for create_image.
        let image = unsafe { self.device.create_image(&img_info, None) }
            .map_err(|error| format!("create video output image: {error}"))?;

        // SAFETY: image belongs to device.
        let mem_req = unsafe { self.device.get_image_memory_requirements(image) };
        let memory_type_index = find_memory_type(
            &self.memory_properties,
            mem_req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(
                &self.memory_properties,
                mem_req.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .ok_or_else(|| {
            // SAFETY: clean up image on error.
            unsafe { self.device.destroy_image(image, None) };
            "no Vulkan memory type for video slot".to_owned()
        })?;

        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_req.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated);
        // SAFETY: alloc_info and pNext chain stay alive for allocate_memory.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(error) => {
                // SAFETY: clean up image on error.
                unsafe { self.device.destroy_image(image, None) };
                return Err(format!("allocate video slot memory: {error}"));
            }
        };
        // SAFETY: memory matches image requirements.
        if let Err(error) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: clean up on bind error.
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("bind video slot memory: {error}"));
        }

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(SLOT_FORMAT)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        // SAFETY: image is bound to memory.
        let view = match unsafe { self.device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: clean up on error.
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(format!("create video slot view: {error}"));
            }
        };

        let modifier = if let Some(ext_drm) = &self.ext_drm_modifier
            && use_drm_modifier
        {
            let mut props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            // SAFETY: image uses DRM_FORMAT_MODIFIER_EXT tiling.
            if let Err(error) =
                unsafe { ext_drm.get_image_drm_format_modifier_properties(image, &mut props) }
            {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        format: SLOT_FORMAT,
                        width,
                        height,
                    },
                );
                return Err(format!("query video slot DRM modifier: {error}"));
            }
            props.drm_format_modifier
        } else {
            DRM_FORMAT_MOD_LINEAR
        };

        let subresource = vk::ImageSubresource {
            aspect_mask: if use_drm_modifier {
                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT
            } else {
                vk::ImageAspectFlags::COLOR
            },
            mip_level: 0,
            array_layer: 0,
        };
        // SAFETY: image has 1 plane.
        let layout = unsafe { self.device.get_image_subresource_layout(image, subresource) };

        let fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: memory is exportable as DMA_BUF_EXT.
        let raw_fd = match unsafe { self.ext_memory_fd.get_memory_fd(&fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        format: SLOT_FORMAT,
                        width,
                        height,
                    },
                );
                return Err("vkGetMemoryFdKHR returned invalid fd".into());
            }
            Err(error) => {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        format: SLOT_FORMAT,
                        width,
                        height,
                    },
                );
                return Err(format!("export video slot dmabuf: {error}"));
            }
        };

        // SAFETY: raw_fd is newly exported and owned by this process.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let dmabuf = Dmabuf {
            generation,
            fourcc: DRM_FORMAT_ARGB8888,
            modifier,
            planes: vec![DmabufPlane {
                fd,
                offset: layout.offset as u32,
                stride: layout.row_pitch as u32,
            }],
        };

        Ok((
            VkImageAlloc {
                image,
                memory,
                view,
                format: SLOT_FORMAT,
                width,
                height,
            },
            dmabuf,
        ))
    }
}

impl Drop for VkVideoRenderer {
    fn drop(&mut self) {
        self.release_resources();
        destroy_image_alloc(
            &self.device,
            VkImageAlloc {
                image: self.dummy_tex.image,
                memory: self.dummy_tex.memory,
                view: self.dummy_tex.view,
                format: self.dummy_tex.format,
                width: self.dummy_tex.width,
                height: self.dummy_tex.height,
            },
        );
        destroy_buffer_alloc(
            &self.device,
            VkBufferAlloc {
                buffer: self.params_buf.buffer,
                memory: self.params_buf.memory,
                mapped: self.params_buf.mapped,
                size: self.params_buf.size,
            },
        );
        // SAFETY: all dependent resources have already been destroyed.
        unsafe {
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);
            self.device
                .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

trait BorrowedFdRaw {
    fn into_raw_fd_ref(self) -> std::os::fd::RawFd;
}

impl BorrowedFdRaw for std::os::fd::BorrowedFd<'_> {
    fn into_raw_fd_ref(self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.as_raw_fd()
    }
}

fn drm_plane_to_vk_format(drm_format: u32) -> Result<vk::Format, String> {
    match drm_format {
        DRM_FORMAT_R8 => Ok(vk::Format::R8_UNORM),
        DRM_FORMAT_GR88 => Ok(vk::Format::R8G8_UNORM),
        DRM_FORMAT_R16 => Ok(vk::Format::R16_UNORM),
        DRM_FORMAT_GR32 => Ok(vk::Format::R16G16_UNORM),
        other => Err(format!("unsupported VA-API plane fourcc {other:#x}")),
    }
}

fn letterbox_rect(viewport: VideoSize, video: VideoSize) -> [f32; 4] {
    let vp_w = viewport.width.max(1) as f32;
    let vp_h = viewport.height.max(1) as f32;
    let vid_w = video.width.max(1) as f32;
    let vid_h = video.height.max(1) as f32;
    let scale = (vp_w / vid_w).min(vp_h / vid_h);
    let draw_w = (vid_w * scale) / vp_w;
    let draw_h = (vid_h * scale) / vp_h;
    let x0 = (1.0 - draw_w) * 0.5;
    let y0 = (1.0 - draw_h) * 0.5;
    [x0, y0, x0 + draw_w, y0 + draw_h]
}

struct DeviceSelection {
    pdev: vk::PhysicalDevice,
    queue_family: u32,
    has_drm_modifier: bool,
    export_modifiers: Vec<u64>,
}

fn select_device(instance: &ash::Instance) -> Result<DeviceSelection, String> {
    // SAFETY: instance is valid.
    let devices = unsafe { instance.enumerate_physical_devices() }
        .map_err(|error| format!("enumerate Vulkan devices: {error}"))?;
    let mut best: Option<(u8, DeviceSelection)> = None;

    for pdev in devices {
        // SAFETY: pdev belongs to instance.
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        if props.api_version < vk::API_VERSION_1_1 {
            continue;
        }
        // SAFETY: pdev belongs to instance.
        let queues = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
        let Some(queue_family) = queues
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .map(|idx| idx as u32)
        else {
            continue;
        };
        // SAFETY: pdev belongs to instance.
        let Ok(exts) = (unsafe { instance.enumerate_device_extension_properties(pdev) }) else {
            continue;
        };
        let has_ext = |target: &CStr| {
            exts.iter().any(|ext| {
                // SAFETY: Vulkan guarantees NUL-terminated ASCII extension names.
                unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) == target }
            })
        };
        if !has_ext(khr::external_memory_fd::NAME) || !has_ext(ext::external_memory_dma_buf::NAME) {
            continue;
        }
        let has_drm_modifier = has_ext(ext::image_drm_format_modifier::NAME)
            && has_ext(khr::image_format_list::NAME);
        let export_modifiers = if has_drm_modifier {
            query_exportable_modifiers(instance, pdev)
        } else {
            Vec::new()
        };
        let priority = match props.device_type {
            vk::PhysicalDeviceType::INTEGRATED_GPU => 3,
            vk::PhysicalDeviceType::DISCRETE_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => 0,
        };
        let candidate = DeviceSelection {
            pdev,
            queue_family,
            has_drm_modifier,
            export_modifiers,
        };
        if best.as_ref().is_none_or(|(score, _)| priority > *score) {
            best = Some((priority, candidate));
        }
    }

    best.map(|(_, sel)| sel)
        .ok_or_else(|| "no Vulkan device supporting DMA-BUF export".to_owned())
}

fn query_exportable_modifiers(instance: &ash::Instance, pdev: vk::PhysicalDevice) -> Vec<u64> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: query count first.
    unsafe {
        instance.get_physical_device_format_properties2(pdev, SLOT_FORMAT, &mut format_props);
    }
    let count = list.drm_format_modifier_count as usize;
    if count == 0 {
        return Vec::new();
    }
    let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut props);
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: props holds count elements.
    unsafe {
        instance.get_physical_device_format_properties2(pdev, SLOT_FORMAT, &mut format_props);
    }

    let required =
        vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_DST;
    let mut out = Vec::new();
    for entry in &props {
        if entry.drm_format_modifier_plane_count != 1
            || !entry.drm_format_modifier_tiling_features.contains(required)
        {
            continue;
        }
        let mut drm_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(entry.drm_format_modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(SLOT_FORMAT)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
            .push_next(&mut drm_info)
            .push_next(&mut ext_info);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut img_props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        // SAFETY: chained structs remain alive across the query.
        let ok = unsafe {
            instance
                .get_physical_device_image_format_properties2(pdev, &info, &mut img_props)
                .is_ok()
        };
        if ok
            && ext_props
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        {
            out.push(entry.drm_format_modifier);
        }
    }
    out
}

fn compile_video_wgsl() -> Result<Vec<u32>, String> {
    let module = naga::front::wgsl::parse_str(WGSL_VIDEO)
        .map_err(|error| format!("parse video WGSL: {}", error.emit_to_string(WGSL_VIDEO)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|error| format!("validate video WGSL: {error}"))?;
    let options = naga::back::spv::Options {
        lang_version: (1, 0),
        flags: naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE,
        ..Default::default()
    };
    naga::back::spv::write_vec(&module, &info, &options, None)
        .map_err(|error| format!("compile video SPIR-V: {error}"))
}

fn create_render_pass(device: &ash::Device) -> Result<vk::RenderPass, String> {
    let attachments = [vk::AttachmentDescription::default()
        .format(SLOT_FORMAT)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::DONT_CARE)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::GENERAL)
        .final_layout(vk::ImageLayout::GENERAL)];
    let color_refs = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::GENERAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses);
    // SAFETY: valid device.
    unsafe { device.create_render_pass(&info, None) }
        .map_err(|error| format!("create video render pass: {error}"))
}

fn create_descriptor_set_layout(
    device: &ash::Device,
) -> Result<vk::DescriptorSetLayout, String> {
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(3)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(4)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: valid device.
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|error| format!("create video descriptor layout: {error}"))
}

fn create_descriptor_set(
    device: &ash::Device,
    layout: vk::DescriptorSetLayout,
) -> Result<(vk::DescriptorPool, vk::DescriptorSet), String> {
    let pool_sizes = [
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLER,
            descriptor_count: 1,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLED_IMAGE,
            descriptor_count: 3,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::UNIFORM_BUFFER,
            descriptor_count: 1,
        },
    ];
    let pool_info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1)
        .pool_sizes(&pool_sizes);
    // SAFETY: valid device.
    let pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
        .map_err(|error| format!("create video descriptor pool: {error}"))?;
    let layouts = [layout];
    let alloc_info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: pool and layout belong to device.
    let set = match unsafe { device.allocate_descriptor_sets(&alloc_info) } {
        Ok(sets) => sets[0],
        Err(error) => {
            // SAFETY: clean up pool on error.
            unsafe { device.destroy_descriptor_pool(pool, None) };
            return Err(format!("allocate video descriptor set: {error}"));
        }
    };
    Ok((pool, set))
}

#[allow(clippy::too_many_arguments)]
fn update_video_descriptors(
    device: &ash::Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    y_view: vk::ImageView,
    u_view: vk::ImageView,
    v_view: vk::ImageView,
    params_buffer: vk::Buffer,
) {
    let sampler_info = [vk::DescriptorImageInfo::default().sampler(sampler)];
    let y_info = [vk::DescriptorImageInfo::default()
        .image_view(y_view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let u_info = [vk::DescriptorImageInfo::default()
        .image_view(u_view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let v_info = [vk::DescriptorImageInfo::default()
        .image_view(v_view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let buf_info = [vk::DescriptorBufferInfo::default()
        .buffer(params_buffer)
        .offset(0)
        .range(std::mem::size_of::<VideoParams>() as u64)];
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .image_info(&sampler_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(&y_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(&u_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(3)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(&v_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(4)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .buffer_info(&buf_info),
    ];
    // SAFETY: all handles belong to device and set is idle.
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

fn create_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    spv: &[u32],
) -> Result<(vk::PipelineLayout, vk::Pipeline), String> {
    let module_info = vk::ShaderModuleCreateInfo::default().code(spv);
    // SAFETY: spv is validated SPIR-V.
    let shader = unsafe { device.create_shader_module(&module_info, None) }
        .map_err(|error| format!("create video shader module: {error}"))?;
    let set_layouts = [set_layout];
    let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
    // SAFETY: set_layout belongs to device.
    let pipeline_layout = match unsafe { device.create_pipeline_layout(&layout_info, None) } {
        Ok(layout) => layout,
        Err(error) => {
            // SAFETY: clean up shader on error.
            unsafe { device.destroy_shader_module(shader, None) };
            return Err(format!("create video pipeline layout: {error}"));
        }
    };

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(shader)
            .name(c"vs_main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(shader)
            .name(c"fs_main"),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::CLOCKWISE)
        .line_width(1.0);
    let multisampling = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(false)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let color_blending =
        vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic_state =
        vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);

    let pipeline_info = [vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterizer)
        .multisample_state(&multisampling)
        .color_blend_state(&color_blending)
        .dynamic_state(&dynamic_state)
        .layout(pipeline_layout)
        .render_pass(render_pass)
        .subpass(0)];

    // SAFETY: all handles and structs are valid.
    let result = unsafe {
        device.create_graphics_pipelines(vk::PipelineCache::null(), &pipeline_info, None)
    };
    // SAFETY: shader module is no longer needed after pipeline creation.
    unsafe { device.destroy_shader_module(shader, None) };

    match result {
        Ok(pipelines) => Ok((pipeline_layout, pipelines[0])),
        Err((_, error)) => {
            // SAFETY: clean up pipeline layout on error.
            unsafe { device.destroy_pipeline_layout(pipeline_layout, None) };
            Err(format!("create video graphics pipeline: {error}"))
        }
    }
}

fn create_sampled_image(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<VkImageAlloc, String> {
    let img_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: valid device.
    let image = unsafe { device.create_image(&img_info, None) }
        .map_err(|error| format!("create video plane image: {error}"))?;
    // SAFETY: image belongs to device.
    let mem_req = unsafe { device.get_image_memory_requirements(image) };
    let memory_type_index = find_memory_type(
        mem_props,
        mem_req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )
    .or_else(|| {
        find_memory_type(
            mem_props,
            mem_req.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
    })
    .ok_or_else(|| {
        // SAFETY: clean up image on error.
        unsafe { device.destroy_image(image, None) };
        "no Vulkan memory type for video plane".to_owned()
    })?;
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_req.size)
        .memory_type_index(memory_type_index);
    // SAFETY: valid alloc info.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(mem) => mem,
        Err(error) => {
            // SAFETY: clean up image on error.
            unsafe { device.destroy_image(image, None) };
            return Err(format!("allocate video plane memory: {error}"));
        }
    };
    // SAFETY: memory satisfies mem_req.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: clean up on error.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(format!("bind video plane memory: {error}"));
    }
    let view_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    // SAFETY: image is bound to memory.
    let view = match unsafe { device.create_image_view(&view_info, None) } {
        Ok(view) => view,
        Err(error) => {
            // SAFETY: clean up on error.
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err(format!("create video plane view: {error}"));
        }
    };
    Ok(VkImageAlloc {
        image,
        memory,
        view,
        format,
        width,
        height,
    })
}

fn create_host_buffer(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size: usize,
    usage: vk::BufferUsageFlags,
) -> Result<VkBufferAlloc, String> {
    let buf_info = vk::BufferCreateInfo::default()
        .size(size as u64)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: valid device.
    let buffer = unsafe { device.create_buffer(&buf_info, None) }
        .map_err(|error| format!("create video buffer: {error}"))?;
    // SAFETY: buffer belongs to device.
    let mem_req = unsafe { device.get_buffer_memory_requirements(buffer) };
    let memory_type_index = find_memory_type(
        mem_props,
        mem_req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .ok_or_else(|| {
        // SAFETY: clean up buffer on error.
        unsafe { device.destroy_buffer(buffer, None) };
        "no host-coherent memory type for video buffer".to_owned()
    })?;
    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_req.size)
        .memory_type_index(memory_type_index);
    // SAFETY: valid alloc info.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(mem) => mem,
        Err(error) => {
            // SAFETY: clean up buffer on error.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(format!("allocate video buffer memory: {error}"));
        }
    };
    // SAFETY: memory satisfies mem_req.
    if let Err(error) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
        // SAFETY: clean up on error.
        unsafe {
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
        }
        return Err(format!("bind video buffer memory: {error}"));
    }
    // SAFETY: memory is HOST_VISIBLE | HOST_COHERENT.
    let mapped = match unsafe {
        device.map_memory(memory, 0, size as u64, vk::MemoryMapFlags::empty())
    } {
        Ok(ptr) => ptr.cast::<u8>(),
        Err(error) => {
            // SAFETY: clean up on error.
            unsafe {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            return Err(format!("map video buffer memory: {error}"));
        }
    };
    Ok(VkBufferAlloc {
        buffer,
        memory,
        mapped,
        size,
    })
}

fn destroy_image_alloc(device: &ash::Device, alloc: VkImageAlloc) {
    // SAFETY: caller ensures GPU is idle.
    unsafe {
        device.destroy_image_view(alloc.view, None);
        device.destroy_image(alloc.image, None);
        device.free_memory(alloc.memory, None);
    }
}

fn destroy_buffer_alloc(device: &ash::Device, alloc: VkBufferAlloc) {
    // SAFETY: caller ensures GPU is idle and memory was mapped.
    unsafe {
        device.unmap_memory(alloc.memory);
        device.destroy_buffer(alloc.buffer, None);
        device.free_memory(alloc.memory, None);
    }
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&index| {
        (type_bits & (1 << index)) != 0
            && props.memory_types[index as usize]
                .property_flags
                .contains(required)
    })
}

fn run_one_shot(
    device: &ash::Device,
    queue: vk::Queue,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    record: impl FnOnce(&ash::Device, vk::CommandBuffer),
) -> Result<(), String> {
    // SAFETY: command buffer and fence are exclusively owned by the worker thread.
    unsafe {
        device
            .reset_fences(&[fence])
            .map_err(|error| format!("reset video fence: {error}"))?;
        device
            .reset_command_buffer(cmd_buf, vk::CommandBufferResetFlags::empty())
            .map_err(|error| format!("reset video command buffer: {error}"))?;
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        device
            .begin_command_buffer(cmd_buf, &begin)
            .map_err(|error| format!("begin video command buffer: {error}"))?;
        record(device, cmd_buf);
        device
            .end_command_buffer(cmd_buf)
            .map_err(|error| format!("end video command buffer: {error}"))?;
        let bufs = [cmd_buf];
        let submit = [vk::SubmitInfo::default().command_buffers(&bufs)];
        device
            .queue_submit(queue, &submit, fence)
            .map_err(|error| format!("submit video command buffer: {error}"))?;
        device
            .wait_for_fences(&[fence], true, u64::MAX)
            .map_err(|error| format!("wait video fence: {error}"))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
unsafe fn cmd_image_barrier(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
) {
    let barrier = [vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)];
    // SAFETY: caller guarantees cmd is recording and layouts are valid.
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &barrier,
        );
    }
}

fn transition_image(
    device: &ash::Device,
    queue: vk::Queue,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
) -> Result<(), String> {
    run_one_shot(device, queue, cmd_buf, fence, |device, cmd| {
        // SAFETY: transitions newly allocated image layout.
        unsafe {
            cmd_image_barrier(
                device,
                cmd,
                image,
                old_layout,
                new_layout,
                vk::AccessFlags::empty(),
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_GRAPHICS,
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{VkVideoRenderer, compile_video_wgsl, letterbox_rect};
    use crate::VideoSize;
    use crate::engine::ffmpeg::{PIX_YUV420P, RawVideoFrame};

    #[test]
    fn compiles_video_wgsl_to_valid_spirv() {
        let spv = compile_video_wgsl().expect("valid SPIR-V");
        assert!(spv.len() > 64);
        assert_eq!(spv[0], 0x0723_0203);
    }

    #[test]
    fn computes_centered_letterbox_rect() {
        let rect = letterbox_rect(VideoSize::new(1000, 1000), VideoSize::new(1600, 900));
        assert!((rect[0] - 0.0).abs() < 1e-4);
        assert!((rect[2] - 1.0).abs() < 1e-4);
        assert!((rect[1] - 0.21875).abs() < 1e-4);
        assert!((rect[3] - 0.78125).abs() < 1e-4);
    }

    #[test]
    #[ignore = "requires a Vulkan GPU with DMA-BUF export"]
    fn renders_yuv420p_frame_to_exported_dmabuf_on_vulkan() {
        let mut vk = VkVideoRenderer::new().expect("init VkVideoRenderer");
        let y = vec![180u8; 64 * 36];
        let u = vec![128u8; 32 * 18];
        let v = vec![128u8; 32 * 18];
        let frame = RawVideoFrame {
            pts: 0.0,
            duration: 0.033,
            width: 64,
            height: 36,
            pix_fmt: PIX_YUV420P,
            color_space: 0,
            color_trc: 0,
            full_range: 0,
            planes: [y.as_ptr(), u.as_ptr(), v.as_ptr()],
            linesize: [64, 32, 32],
        };
        let out = vk
            .render_software(0, VideoSize::new(320, 180), &frame)
            .expect("render software YUV420P");
        assert_eq!((out.width, out.height), (320, 180));
        assert_eq!(out.dmabuf.planes.len(), 1);
    }
}

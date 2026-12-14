use std::{
    ffi::CStr,
    os::fd::{FromRawFd, OwnedFd},
    ptr,
};

use ash::{ext, khr, vk};

pub(super) const SLOTS: usize = 3;
pub(super) const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const SLOT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const ATLAS_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

const WGSL_SRC: &str = r#"
struct Params {
    viewport: vec2<f32>,
    opacity: f32,
    _pad: f32,
};

@group(0) @binding(0) var atlas_sampler: sampler;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: Params;

struct VsIn {
    @builtin(vertex_index) vertex_index: u32,
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(input: VsIn) -> VsOut {
    let corner = vec2<f32>(
        f32(input.vertex_index & 1u),
        f32((input.vertex_index >> 1u) & 1u),
    );
    let px = input.rect.xy + corner * input.rect.zw;
    let ndc = vec2<f32>(
        px.x / params.viewport.x * 2.0 - 1.0,
        1.0 - px.y / params.viewport.y * 2.0,
    );
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = input.uv.xy + corner * input.uv.zw;
    return out;
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    return textureSample(atlas_tex, atlas_sampler, input.uv) * params.opacity;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct QuadInstance {
    pub(super) rect: [f32; 4],
    pub(super) uv: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrawParams {
    viewport: [f32; 2],
    opacity: f32,
    _pad: f32,
}

pub(super) struct ExportedDmabuf {
    pub(super) generation: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fourcc: u32,
    pub(super) modifier: u64,
    pub(super) planes: Vec<ExportedPlane>,
}

pub(super) struct ExportedPlane {
    pub(super) fd: OwnedFd,
    pub(super) offset: u32,
    pub(super) stride: u32,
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
    width: u32,
    height: u32,
}

struct VkSlot {
    image: Option<VkImageAlloc>,
    framebuffer: Option<vk::Framebuffer>,
    generation: u64,
    dirty_y: Option<(i32, i32)>,
}

impl VkSlot {
    fn empty() -> Self {
        Self {
            image: None,
            framebuffer: None,
            generation: 0,
            dirty_y: None,
        }
    }
}

pub(super) struct DanmakuVk {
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
    vbo: VkBufferAlloc,
    vbo_capacity: usize,
    staging: Option<VkBufferAlloc>,
    atlas: Option<VkImageAlloc>,
    fallback_atlas: VkImageAlloc,
    slots: [VkSlot; SLOTS],
    surface_size: (u32, u32),
    last_committed_dirty_y: Option<(i32, i32)>,
    next_generation: u64,
}

impl DanmakuVk {
    pub(super) fn new(compositor_modifiers: &[u64]) -> Result<Self, String> {
        let spv = compile_wgsl_to_spv()?;

        // SAFETY: dynamically loads system libvulkan.so.1.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|error| format!("load Vulkan loader: {error}"))?;

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"rigili-danmaku")
            .api_version(vk::API_VERSION_1_1);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: create_info points to valid stack structs for the duration of the call.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|error| format!("create Vulkan instance: {error}"))?;

        let selection = match select_physical_device(&instance, compositor_modifiers) {
            Ok(selection) => selection,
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

        // SAFETY: physical device and extension names were verified in select_physical_device.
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

        // SAFETY: queue_family and index 0 were requested in device_info.
        let queue = unsafe { device.get_device_queue(selection.queue_family, 0) };
        // SAFETY: physical device belongs to instance.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(selection.pdev) };

        let init = (|| -> Result<_, String> {
            let cmd_pool_info = vk::CommandPoolCreateInfo::default()
                .queue_family_index(selection.queue_family)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            // SAFETY: valid device and pool info.
            let cmd_pool = unsafe { device.create_command_pool(&cmd_pool_info, None) }
                .map_err(|error| format!("create command pool: {error}"))?;

            let cmd_alloc = vk::CommandBufferAllocateInfo::default()
                .command_pool(cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            // SAFETY: cmd_pool belongs to device.
            let cmd_buf = unsafe { device.allocate_command_buffers(&cmd_alloc) }
                .map_err(|error| format!("allocate command buffer: {error}"))?[0];

            // SAFETY: valid device and fence info.
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
                .map_err(|error| format!("create fence: {error}"))?;

            let render_pass = create_render_pass(&device)?;
            let descriptor_set_layout = create_descriptor_set_layout(&device)?;
            let (descriptor_pool, descriptor_set) =
                create_descriptor_set(&device, descriptor_set_layout)?;
            let (pipeline_layout, pipeline) =
                create_pipeline(&device, render_pass, descriptor_set_layout, &spv)?;

            let sampler_info = vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
            // SAFETY: valid device and sampler info.
            let sampler = unsafe { device.create_sampler(&sampler_info, None) }
                .map_err(|error| format!("create atlas sampler: {error}"))?;

            let params_buf = create_host_buffer(
                &device,
                &memory_properties,
                std::mem::size_of::<DrawParams>(),
                vk::BufferUsageFlags::UNIFORM_BUFFER,
            )?;
            let vbo_capacity = 160usize;
            let vbo = create_host_buffer(
                &device,
                &memory_properties,
                vbo_capacity * std::mem::size_of::<QuadInstance>(),
                vk::BufferUsageFlags::VERTEX_BUFFER,
            )?;

            let fallback_atlas = create_atlas_image(&device, &memory_properties, 1, 1)?;
            transition_image_layout(
                &device,
                queue,
                cmd_buf,
                fence,
                fallback_atlas.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            )?;

            update_descriptors(
                &device,
                descriptor_set,
                sampler,
                fallback_atlas.view,
                params_buf.buffer,
            );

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
                vbo,
                vbo_capacity,
                fallback_atlas,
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
                vbo,
                vbo_capacity,
                fallback_atlas,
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
                vbo,
                vbo_capacity,
                staging: None,
                atlas: None,
                fallback_atlas,
                slots: std::array::from_fn(|_| VkSlot::empty()),
                surface_size: (0, 0),
                last_committed_dirty_y: None,
                next_generation: 1,
            }),
            Err(error) => {
                // SAFETY: initialization failed; wait idle and destroy partial device/instance.
                unsafe {
                    let _ = device.device_wait_idle();
                    device.destroy_device(None);
                    instance.destroy_instance(None);
                }
                Err(error)
            }
        }
    }

    pub(super) fn has_surface(&self) -> bool {
        self.surface_size.0 > 0 && self.surface_size.1 > 0
    }

    pub(super) fn ensure_atlas(&mut self, width: u32, height: u32) -> Result<(), String> {
        if let Some(atlas) = &self.atlas
            && atlas.width == width
            && atlas.height == height
        {
            return Ok(());
        }

        let new_atlas = create_atlas_image(&self.device, &self.memory_properties, width, height)?;
        if let Some(old) = self.atlas.take() {
            if old.width == width && old.height > 0 && height > old.height {
                copy_atlas_contents(
                    &self.device,
                    self.queue,
                    self.cmd_buf,
                    self.fence,
                    old.image,
                    new_atlas.image,
                    old.width,
                    old.height,
                )?;
            } else {
                transition_image_layout(
                    &self.device,
                    self.queue,
                    self.cmd_buf,
                    self.fence,
                    new_atlas.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                )?;
            }
            update_descriptors(
                &self.device,
                self.descriptor_set,
                self.sampler,
                new_atlas.view,
                self.params_buf.buffer,
            );
            destroy_image_alloc(&self.device, old);
        } else {
            transition_image_layout(
                &self.device,
                self.queue,
                self.cmd_buf,
                self.fence,
                new_atlas.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            )?;
            update_descriptors(
                &self.device,
                self.descriptor_set,
                self.sampler,
                new_atlas.view,
                self.params_buf.buffer,
            );
        }
        self.atlas = Some(new_atlas);
        Ok(())
    }

    pub(super) fn upload_strip(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) {
        let Some(atlas) = &self.atlas else {
            return;
        };
        if pixels.is_empty() || width == 0 || height == 0 {
            return;
        }
        let atlas_image = atlas.image;
        let needed = pixels.len();
        let needs_alloc = self
            .staging
            .as_ref()
            .is_none_or(|buf| buf.size < needed);
        if needs_alloc {
            if let Some(old) = self.staging.take() {
                destroy_buffer_alloc(&self.device, old);
            }
            let alloc_size = needed.next_power_of_two().max(64 * 1024);
            let Ok(buf) = create_host_buffer(
                &self.device,
                &self.memory_properties,
                alloc_size,
                vk::BufferUsageFlags::TRANSFER_SRC,
            ) else {
                return;
            };
            self.staging = Some(buf);
        }
        let Some(staging) = &self.staging else {
            return;
        };
        // SAFETY: staging.mapped is persistently mapped for staging.size >= pixels.len().
        unsafe {
            ptr::copy_nonoverlapping(pixels.as_ptr(), staging.mapped, pixels.len());
        }

        let _ = run_one_shot(
            &self.device,
            self.queue,
            self.cmd_buf,
            self.fence,
            |device, cmd| {
                // SAFETY: cmd is recording; atlas_image is in SHADER_READ_ONLY_OPTIMAL.
                unsafe {
                    cmd_image_barrier(
                        device,
                        cmd,
                        atlas_image,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::AccessFlags::SHADER_READ,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                        vk::PipelineStageFlags::TRANSFER,
                    );
                    let region = [vk::BufferImageCopy::default()
                        .buffer_offset(0)
                        .buffer_row_length(0)
                        .buffer_image_height(0)
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_offset(vk::Offset3D {
                            x: x as i32,
                            y: y as i32,
                            z: 0,
                        })
                        .image_extent(vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        })];
                    device.cmd_copy_buffer_to_image(
                        cmd,
                        staging.buffer,
                        atlas_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &region,
                    );
                    cmd_image_barrier(
                        device,
                        cmd,
                        atlas_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                        vk::AccessFlags::TRANSFER_WRITE,
                        vk::AccessFlags::SHADER_READ,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::FRAGMENT_SHADER,
                    );
                }
            },
        );
    }

    pub(super) fn ensure_surface(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<[ExportedDmabuf; SLOTS]>, String> {
        if width == 0 || height == 0 {
            return Ok(None);
        }
        if self.surface_size == (width, height) {
            return Ok(None);
        }

        // SAFETY: wait for any in-flight command buffer before destroying slot images.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_slots();

        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        let mut exported = Vec::with_capacity(SLOTS);
        for idx in 0..SLOTS {
            let (img_alloc, dmabuf) = self.create_exportable_slot(width, height, generation)?;
            let clear_result = clear_new_slot(
                &self.device,
                self.queue,
                self.cmd_buf,
                self.fence,
                img_alloc.image,
            );
            if let Err(error) = clear_result {
                destroy_image_alloc(&self.device, img_alloc);
                self.destroy_slots();
                return Err(error);
            }

            let attachments = [img_alloc.view];
            let fb_info = vk::FramebufferCreateInfo::default()
                .render_pass(self.render_pass)
                .attachments(&attachments)
                .width(width)
                .height(height)
                .layers(1);
            // SAFETY: render_pass and img_alloc.view belong to device and match dimensions.
            let fb = match unsafe { self.device.create_framebuffer(&fb_info, None) } {
                Ok(fb) => fb,
                Err(error) => {
                    destroy_image_alloc(&self.device, img_alloc);
                    self.destroy_slots();
                    return Err(format!("create danmaku framebuffer: {error}"));
                }
            };

            let slot = &mut self.slots[idx];
            slot.image = Some(img_alloc);
            slot.framebuffer = Some(fb);
            slot.generation = generation;
            slot.dirty_y = None;
            exported.push(dmabuf);
        }

        self.surface_size = (width, height);
        self.last_committed_dirty_y = None;
        let exported: [ExportedDmabuf; SLOTS] = exported
            .try_into()
            .map_err(|_| "dmabuf slot count mismatch".to_owned())?;
        Ok(Some(exported))
    }

    pub(super) fn draw_slot(
        &mut self,
        slot_index: usize,
        instances: &[QuadInstance],
        opacity: f32,
    ) -> (i32, i32) {
        let (width, height) = self.surface_size;
        if width == 0 || height == 0 {
            return (0, 0);
        }
        let Some(framebuffer) = self.slots[slot_index].framebuffer else {
            return (0, 0);
        };

        let max_y_i32 = height as i32;
        let current_dirty = if instances.is_empty() {
            None
        } else {
            let mut min_y = max_y_i32;
            let mut max_y = 0i32;
            for instance in instances {
                let y0 = (instance.rect[1].floor() as i32).clamp(0, max_y_i32);
                let y1 = ((instance.rect[1] + instance.rect[3]).ceil() as i32).clamp(0, max_y_i32);
                min_y = min_y.min(y0);
                max_y = max_y.max(y1);
            }
            (max_y > min_y).then_some((min_y, max_y))
        };

        let prev_slot_dirty = self.slots[slot_index].dirty_y;
        self.slots[slot_index].dirty_y = current_dirty;

        if !instances.is_empty() {
            if instances.len() > self.vbo_capacity {
                let new_cap = instances.len().next_power_of_two();
                if let Ok(new_vbo) = create_host_buffer(
                    &self.device,
                    &self.memory_properties,
                    new_cap * std::mem::size_of::<QuadInstance>(),
                    vk::BufferUsageFlags::VERTEX_BUFFER,
                ) {
                    let old = std::mem::replace(&mut self.vbo, new_vbo);
                    destroy_buffer_alloc(&self.device, old);
                    self.vbo_capacity = new_cap;
                }
            }
            let copy_count = instances.len().min(self.vbo_capacity);
            // SAFETY: QuadInstance is #[repr(C)] plain f32 data; vbo.mapped has space for vbo_capacity items.
            unsafe {
                ptr::copy_nonoverlapping(
                    instances.as_ptr() as *const u8,
                    self.vbo.mapped,
                    copy_count * std::mem::size_of::<QuadInstance>(),
                );
            }
            let params = DrawParams {
                viewport: [width as f32, height as f32],
                opacity,
                _pad: 0.0,
            };
            // SAFETY: params_buf.mapped has size >= size_of::<DrawParams>().
            unsafe {
                ptr::copy_nonoverlapping(
                    (&params as *const DrawParams).cast::<u8>(),
                    self.params_buf.mapped,
                    std::mem::size_of::<DrawParams>(),
                );
            }
        }

        let draw_count = instances.len().min(self.vbo_capacity) as u32;
        let render_pass = self.render_pass;
        let pipeline = self.pipeline;
        let pipeline_layout = self.pipeline_layout;
        let descriptor_set = self.descriptor_set;
        let vbo = self.vbo.buffer;

        let _ = run_one_shot(
            &self.device,
            self.queue,
            self.cmd_buf,
            self.fence,
            |device, cmd| {
                // SAFETY: all Vulkan handles belong to device and remain valid until fence completes.
                unsafe {
                    let rp_begin = vk::RenderPassBeginInfo::default()
                        .render_pass(render_pass)
                        .framebuffer(framebuffer)
                        .render_area(vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent: vk::Extent2D { width, height },
                        });
                    device.cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);

                    if let Some((y0, y1)) = prev_slot_dirty
                        && y1 > y0
                    {
                        let clear_attachment = [vk::ClearAttachment {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            color_attachment: 0,
                            clear_value: vk::ClearValue {
                                color: vk::ClearColorValue {
                                    float32: [0.0, 0.0, 0.0, 0.0],
                                },
                            },
                        }];
                        let clear_rect = [vk::ClearRect {
                            rect: vk::Rect2D {
                                offset: vk::Offset2D { x: 0, y: y0 },
                                extent: vk::Extent2D {
                                    width,
                                    height: (y1 - y0) as u32,
                                },
                            },
                            base_array_layer: 0,
                            layer_count: 1,
                        }];
                        device.cmd_clear_attachments(cmd, &clear_attachment, &clear_rect);
                    }

                    if draw_count > 0 {
                        device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                        device.cmd_bind_descriptor_sets(
                            cmd,
                            vk::PipelineBindPoint::GRAPHICS,
                            pipeline_layout,
                            0,
                            &[descriptor_set],
                            &[],
                        );
                        let viewport = [vk::Viewport {
                            x: 0.0,
                            y: 0.0,
                            width: width as f32,
                            height: height as f32,
                            min_depth: 0.0,
                            max_depth: 1.0,
                        }];
                        let scissor = [vk::Rect2D {
                            offset: vk::Offset2D { x: 0, y: 0 },
                            extent: vk::Extent2D { width, height },
                        }];
                        device.cmd_set_viewport(cmd, 0, &viewport);
                        device.cmd_set_scissor(cmd, 0, &scissor);
                        device.cmd_bind_vertex_buffers(cmd, 0, &[vbo], &[0]);
                        device.cmd_draw(cmd, 4, draw_count, 0, 0);
                    }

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
        );

        let prev_committed = self.last_committed_dirty_y;
        self.last_committed_dirty_y = current_dirty;
        match (prev_committed, current_dirty) {
            (Some((a0, a1)), Some((b0, b1))) => {
                let y0 = a0.min(b0);
                let y1 = a1.max(b1);
                (y0, (y1 - y0).max(0))
            }
            (Some((y0, y1)), None) | (None, Some((y0, y1))) => (y0, (y1 - y0).max(0)),
            (None, None) => (0, 0),
        }
    }

    pub(super) fn release_textures(&mut self) {
        // SAFETY: wait for GPU idle before destroying slot/atlas/staging resources.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_slots();
        update_descriptors(
            &self.device,
            self.descriptor_set,
            self.sampler,
            self.fallback_atlas.view,
            self.params_buf.buffer,
        );
        if let Some(atlas) = self.atlas.take() {
            destroy_image_alloc(&self.device, atlas);
        }
        if let Some(staging) = self.staging.take() {
            destroy_buffer_alloc(&self.device, staging);
        }
        self.surface_size = (0, 0);
        self.last_committed_dirty_y = None;
    }

    fn destroy_slots(&mut self) {
        for slot in &mut self.slots {
            if let Some(fb) = slot.framebuffer.take() {
                // SAFETY: caller ensured device is idle before destroying framebuffers.
                unsafe { self.device.destroy_framebuffer(fb, None) };
            }
            if let Some(img) = slot.image.take() {
                destroy_image_alloc(&self.device, img);
            }
            slot.dirty_y = None;
        }
    }

    fn create_exportable_slot(
        &self,
        width: u32,
        height: u32,
        generation: u64,
    ) -> Result<(VkImageAlloc, ExportedDmabuf), String> {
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
            .map_err(|error| format!("create exportable Vulkan image: {error}"))?;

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
            // SAFETY: destroy image on error path.
            unsafe { self.device.destroy_image(image, None) };
            "no suitable Vulkan memory type for danmaku slot".to_owned()
        })?;

        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated_alloc = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_req.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated_alloc);

        // SAFETY: alloc_info and pNext chain stay alive for allocate_memory.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: destroy image on error path.
                unsafe { self.device.destroy_image(image, None) };
                return Err(format!("allocate exportable Vulkan memory: {error}"));
            }
        };

        // SAFETY: memory matches mem_req and is dedicated to image.
        if let Err(error) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: clean up image and memory on error path.
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("bind exportable Vulkan image memory: {error}"));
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
                // SAFETY: clean up image and memory on error path.
                unsafe {
                    self.device.destroy_image(image, None);
                    self.device.free_memory(memory, None);
                }
                return Err(format!("create slot image view: {error}"));
            }
        };

        let modifier = if let Some(ext_drm) = &self.ext_drm_modifier
            && use_drm_modifier
        {
            let mut props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            // SAFETY: image was created with DRM_FORMAT_MODIFIER_EXT tiling.
            if let Err(error) =
                unsafe { ext_drm.get_image_drm_format_modifier_properties(image, &mut props) }
            {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        width,
                        height,
                    },
                );
                return Err(format!("query image DRM modifier: {error}"));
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
        // SAFETY: image is linear or DRM-modifier tiled with 1 memory plane.
        let layout = unsafe { self.device.get_image_subresource_layout(image, subresource) };

        let fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: memory was allocated with DMA_BUF_EXT export flag.
        let raw_fd = match unsafe { self.ext_memory_fd.get_memory_fd(&fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        width,
                        height,
                    },
                );
                return Err("vkGetMemoryFdKHR returned invalid fd".to_owned());
            }
            Err(error) => {
                destroy_image_alloc(
                    &self.device,
                    VkImageAlloc {
                        image,
                        memory,
                        view,
                        width,
                        height,
                    },
                );
                return Err(format!("export Vulkan DMA-BUF fd: {error}"));
            }
        };

        // SAFETY: raw_fd is newly exported by Vulkan and owned by this process.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let dmabuf = ExportedDmabuf {
            generation,
            width,
            height,
            fourcc: DRM_FORMAT_ARGB8888,
            modifier,
            planes: vec![ExportedPlane {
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
                width,
                height,
            },
            dmabuf,
        ))
    }
}

impl Drop for DanmakuVk {
    fn drop(&mut self) {
        // SAFETY: wait idle, then destroy every Vulkan resource in reverse dependency order.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_slots();
        if let Some(atlas) = self.atlas.take() {
            destroy_image_alloc(&self.device, atlas);
        }
        destroy_image_alloc(
            &self.device,
            VkImageAlloc {
                image: self.fallback_atlas.image,
                memory: self.fallback_atlas.memory,
                view: self.fallback_atlas.view,
                width: self.fallback_atlas.width,
                height: self.fallback_atlas.height,
            },
        );
        if let Some(staging) = self.staging.take() {
            destroy_buffer_alloc(&self.device, staging);
        }
        destroy_buffer_alloc(
            &self.device,
            VkBufferAlloc {
                buffer: self.vbo.buffer,
                memory: self.vbo.memory,
                mapped: self.vbo.mapped,
                size: self.vbo.size,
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

struct DeviceSelection {
    pdev: vk::PhysicalDevice,
    queue_family: u32,
    has_drm_modifier: bool,
    export_modifiers: Vec<u64>,
}

fn select_physical_device(
    instance: &ash::Instance,
    compositor_modifiers: &[u64],
) -> Result<DeviceSelection, String> {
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
                // SAFETY: Vulkan guarantees null-terminated UTF-8 extension names.
                unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) == target }
            })
        };
        if !has_ext(khr::external_memory_fd::NAME) || !has_ext(ext::external_memory_dma_buf::NAME) {
            continue;
        }
        let has_drm_modifier = has_ext(ext::image_drm_format_modifier::NAME)
            && has_ext(khr::image_format_list::NAME);

        let export_modifiers = if has_drm_modifier {
            query_exportable_modifiers(instance, pdev, compositor_modifiers)
        } else if linear_slot_exportable(instance, pdev) {
            Vec::new()
        } else {
            continue;
        };
        if has_drm_modifier && export_modifiers.is_empty() && !linear_slot_exportable(instance, pdev)
        {
            continue;
        }

        let priority = match props.device_type {
            vk::PhysicalDeviceType::INTEGRATED_GPU => 3,
            vk::PhysicalDeviceType::DISCRETE_GPU => 2,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 1,
            _ => 0,
        };
        let candidate = DeviceSelection {
            pdev,
            queue_family,
            has_drm_modifier: has_drm_modifier && !export_modifiers.is_empty(),
            export_modifiers,
        };
        if best.as_ref().is_none_or(|(score, _)| priority > *score) {
            best = Some((priority, candidate));
        }
    }

    best.map(|(_, selection)| selection)
        .ok_or_else(|| "no Vulkan device supporting DMA-BUF export".to_owned())
}

fn query_exportable_modifiers(
    instance: &ash::Instance,
    pdev: vk::PhysicalDevice,
    compositor_modifiers: &[u64],
) -> Vec<u64> {
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: querying count with null pointer is defined by VK_EXT_image_drm_format_modifier.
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
    // SAFETY: props has capacity for count entries.
    unsafe {
        instance.get_physical_device_format_properties2(pdev, SLOT_FORMAT, &mut format_props);
    }

    let required =
        vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_DST;
    let mut valid = Vec::new();
    for entry in &props {
        if entry.drm_format_modifier_plane_count != 1
            || !entry.drm_format_modifier_tiling_features.contains(required)
        {
            continue;
        }
        if !compositor_modifiers.is_empty()
            && !compositor_modifiers.contains(&entry.drm_format_modifier)
        {
            continue;
        }
        if modifier_slot_exportable(instance, pdev, entry.drm_format_modifier) {
            valid.push(entry.drm_format_modifier);
        }
    }

    if valid.is_empty() && modifier_slot_exportable(instance, pdev, DRM_FORMAT_MOD_LINEAR) {
        valid.push(DRM_FORMAT_MOD_LINEAR);
    }
    valid
}

fn modifier_slot_exportable(
    instance: &ash::Instance,
    pdev: vk::PhysicalDevice,
    modifier: u64,
) -> bool {
    let mut drm_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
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
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
    // SAFETY: all chained structs stay alive across the query.
    let supported = unsafe {
        instance
            .get_physical_device_image_format_properties2(pdev, &info, &mut props)
            .is_ok()
    };
    supported
        && ext_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
}

fn linear_slot_exportable(instance: &ash::Instance, pdev: vk::PhysicalDevice) -> bool {
    let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(SLOT_FORMAT)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST)
        .push_next(&mut ext_info);
    let mut ext_props = vk::ExternalImageFormatProperties::default();
    let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
    // SAFETY: all chained structs stay alive across the query.
    let supported = unsafe {
        instance
            .get_physical_device_image_format_properties2(pdev, &info, &mut props)
            .is_ok()
    };
    supported
        && ext_props
            .external_memory_properties
            .external_memory_features
            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
}

fn compile_wgsl_to_spv() -> Result<Vec<u32>, String> {
    let module = naga::front::wgsl::parse_str(WGSL_SRC)
        .map_err(|error| format!("parse danmaku WGSL: {}", error.emit_to_string(WGSL_SRC)))?;
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|error| format!("validate danmaku WGSL: {error}"))?;
    let options = naga::back::spv::Options {
        lang_version: (1, 0),
        flags: naga::back::spv::WriterFlags::ADJUST_COORDINATE_SPACE,
        ..Default::default()
    };
    naga::back::spv::write_vec(&module, &info, &options, None)
        .map_err(|error| format!("compile danmaku SPIR-V: {error}"))
}

fn create_render_pass(device: &ash::Device) -> Result<vk::RenderPass, String> {
    let attachments = [vk::AttachmentDescription::default()
        .format(SLOT_FORMAT)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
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
    let rp_info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses);
    // SAFETY: valid device and render pass info.
    unsafe { device.create_render_pass(&rp_info, None) }
        .map_err(|error| format!("create render pass: {error}"))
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
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
    ];
    let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    // SAFETY: valid device and binding info.
    unsafe { device.create_descriptor_set_layout(&info, None) }
        .map_err(|error| format!("create descriptor set layout: {error}"))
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
            descriptor_count: 1,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::UNIFORM_BUFFER,
            descriptor_count: 1,
        },
    ];
    let pool_info = vk::DescriptorPoolCreateInfo::default()
        .max_sets(1)
        .pool_sizes(&pool_sizes);
    // SAFETY: valid device and pool info.
    let pool = unsafe { device.create_descriptor_pool(&pool_info, None) }
        .map_err(|error| format!("create descriptor pool: {error}"))?;

    let layouts = [layout];
    let alloc_info = vk::DescriptorSetAllocateInfo::default()
        .descriptor_pool(pool)
        .set_layouts(&layouts);
    // SAFETY: pool and layout belong to device.
    let set = match unsafe { device.allocate_descriptor_sets(&alloc_info) } {
        Ok(sets) => sets[0],
        Err(error) => {
            // SAFETY: destroy pool on error path.
            unsafe { device.destroy_descriptor_pool(pool, None) };
            return Err(format!("allocate descriptor set: {error}"));
        }
    };
    Ok((pool, set))
}

fn update_descriptors(
    device: &ash::Device,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    atlas_view: vk::ImageView,
    params_buffer: vk::Buffer,
) {
    let sampler_info = [vk::DescriptorImageInfo::default().sampler(sampler)];
    let image_info = [vk::DescriptorImageInfo::default()
        .image_view(atlas_view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let buffer_info = [vk::DescriptorBufferInfo::default()
        .buffer(params_buffer)
        .offset(0)
        .range(std::mem::size_of::<DrawParams>() as u64)];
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
            .image_info(&image_info),
        vk::WriteDescriptorSet::default()
            .dst_set(set)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .buffer_info(&buffer_info),
    ];
    // SAFETY: all handles belong to device and descriptor set is not currently in use.
    unsafe { device.update_descriptor_sets(&writes, &[]) };
}

fn create_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    spv: &[u32],
) -> Result<(vk::PipelineLayout, vk::Pipeline), String> {
    let module_info = vk::ShaderModuleCreateInfo::default().code(spv);
    // SAFETY: spv is validated SPIR-V generated by naga.
    let shader_module = unsafe { device.create_shader_module(&module_info, None) }
        .map_err(|error| format!("create Vulkan shader module: {error}"))?;

    let set_layouts = [set_layout];
    let layout_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
    // SAFETY: set_layout belongs to device.
    let pipeline_layout = match unsafe { device.create_pipeline_layout(&layout_info, None) } {
        Ok(layout) => layout,
        Err(error) => {
            // SAFETY: clean up shader module on error path.
            unsafe { device.destroy_shader_module(shader_module, None) };
            return Err(format!("create pipeline layout: {error}"));
        }
    };

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(shader_module)
            .name(c"vs_main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(shader_module)
            .name(c"fs_main"),
    ];
    let binding_desc = [vk::VertexInputBindingDescription {
        binding: 0,
        stride: std::mem::size_of::<QuadInstance>() as u32,
        input_rate: vk::VertexInputRate::INSTANCE,
    }];
    let attr_desc = [
        vk::VertexInputAttributeDescription {
            location: 0,
            binding: 0,
            format: vk::Format::R32G32B32A32_SFLOAT,
            offset: 0,
        },
        vk::VertexInputAttributeDescription {
            location: 1,
            binding: 0,
            format: vk::Format::R32G32B32A32_SFLOAT,
            offset: 16,
        },
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&binding_desc)
        .vertex_attribute_descriptions(&attr_desc);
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
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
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

    // SAFETY: all referenced structs and handles are valid.
    let result = unsafe {
        device.create_graphics_pipelines(vk::PipelineCache::null(), &pipeline_info, None)
    };
    // SAFETY: shader module is no longer needed after pipeline creation.
    unsafe { device.destroy_shader_module(shader_module, None) };

    match result {
        Ok(pipelines) => Ok((pipeline_layout, pipelines[0])),
        Err((_, error)) => {
            // SAFETY: clean up pipeline layout on error path.
            unsafe { device.destroy_pipeline_layout(pipeline_layout, None) };
            Err(format!("create Vulkan graphics pipeline: {error}"))
        }
    }
}

fn create_atlas_image(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
) -> Result<VkImageAlloc, String> {
    let img_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(ATLAS_FORMAT)
        .extent(vk::Extent3D {
            width,
            height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(
            vk::ImageUsageFlags::TRANSFER_DST
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::SAMPLED,
        )
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: valid device and image info.
    let image = unsafe { device.create_image(&img_info, None) }
        .map_err(|error| format!("create atlas image: {error}"))?;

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
        // SAFETY: clean up image on error path.
        unsafe { device.destroy_image(image, None) };
        "no memory type for danmaku atlas".to_owned()
    })?;

    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_req.size)
        .memory_type_index(memory_type_index);
    // SAFETY: valid allocation info.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: clean up image on error path.
            unsafe { device.destroy_image(image, None) };
            return Err(format!("allocate atlas memory: {error}"));
        }
    };
    // SAFETY: memory satisfies mem_req.
    if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
        // SAFETY: clean up image and memory on error path.
        unsafe {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
        }
        return Err(format!("bind atlas memory: {error}"));
    }

    let view_info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(ATLAS_FORMAT)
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
            // SAFETY: clean up image and memory on error path.
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err(format!("create atlas view: {error}"));
        }
    };

    Ok(VkImageAlloc {
        image,
        memory,
        view,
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
    // SAFETY: valid device and buffer info.
    let buffer = unsafe { device.create_buffer(&buf_info, None) }
        .map_err(|error| format!("create Vulkan buffer: {error}"))?;

    // SAFETY: buffer belongs to device.
    let mem_req = unsafe { device.get_buffer_memory_requirements(buffer) };
    let memory_type_index = find_memory_type(
        mem_props,
        mem_req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )
    .ok_or_else(|| {
        // SAFETY: clean up buffer on error path.
        unsafe { device.destroy_buffer(buffer, None) };
        "no host-coherent memory type for Vulkan buffer".to_owned()
    })?;

    let alloc_info = vk::MemoryAllocateInfo::default()
        .allocation_size(mem_req.size)
        .memory_type_index(memory_type_index);
    // SAFETY: valid allocation info.
    let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
        Ok(memory) => memory,
        Err(error) => {
            // SAFETY: clean up buffer on error path.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err(format!("allocate Vulkan buffer memory: {error}"));
        }
    };
    // SAFETY: memory satisfies mem_req.
    if let Err(error) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
        // SAFETY: clean up buffer and memory on error path.
        unsafe {
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
        }
        return Err(format!("bind Vulkan buffer memory: {error}"));
    }

    // SAFETY: memory is HOST_VISIBLE | HOST_COHERENT and stays mapped until destroy_buffer_alloc.
    let mapped = match unsafe {
        device.map_memory(memory, 0, size as u64, vk::MemoryMapFlags::empty())
    } {
        Ok(ptr) => ptr.cast::<u8>(),
        Err(error) => {
            // SAFETY: clean up buffer and memory on error path.
            unsafe {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            return Err(format!("map Vulkan buffer memory: {error}"));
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
    // SAFETY: caller ensures GPU is idle and no descriptors still reference alloc.view.
    unsafe {
        device.destroy_image_view(alloc.view, None);
        device.destroy_image(alloc.image, None);
        device.free_memory(alloc.memory, None);
    }
}

fn destroy_buffer_alloc(device: &ash::Device, alloc: VkBufferAlloc) {
    // SAFETY: caller ensures GPU is idle and alloc.memory was mapped in create_host_buffer.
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
    // SAFETY: fence and cmd_buf are exclusively owned by the danmaku worker thread.
    unsafe {
        device
            .reset_fences(&[fence])
            .map_err(|error| format!("reset Vulkan fence: {error}"))?;
        device
            .reset_command_buffer(cmd_buf, vk::CommandBufferResetFlags::empty())
            .map_err(|error| format!("reset command buffer: {error}"))?;
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        device
            .begin_command_buffer(cmd_buf, &begin)
            .map_err(|error| format!("begin command buffer: {error}"))?;
        record(device, cmd_buf);
        device
            .end_command_buffer(cmd_buf)
            .map_err(|error| format!("end command buffer: {error}"))?;
        let bufs = [cmd_buf];
        let submit = [vk::SubmitInfo::default().command_buffers(&bufs)];
        device
            .queue_submit(queue, &submit, fence)
            .map_err(|error| format!("submit command buffer: {error}"))?;
        device
            .wait_for_fences(&[fence], true, u64::MAX)
            .map_err(|error| format!("wait for Vulkan fence: {error}"))?;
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
    // SAFETY: caller guarantees cmd is recording and layouts match image state.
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

fn transition_image_layout(
    device: &ash::Device,
    queue: vk::Queue,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
) -> Result<(), String> {
    run_one_shot(device, queue, cmd_buf, fence, |device, cmd| {
        // SAFETY: transitions newly created image into shader-readable layout.
        unsafe {
            cmd_image_barrier(
                device,
                cmd,
                image,
                old_layout,
                new_layout,
                vk::AccessFlags::empty(),
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn copy_atlas_contents(
    device: &ash::Device,
    queue: vk::Queue,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    src: vk::Image,
    dst: vk::Image,
    width: u32,
    height: u32,
) -> Result<(), String> {
    run_one_shot(device, queue, cmd_buf, fence, |device, cmd| {
        // SAFETY: src is in SHADER_READ_ONLY_OPTIMAL, dst is in UNDEFINED, dimensions match.
        unsafe {
            cmd_image_barrier(
                device,
                cmd,
                src,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::TRANSFER,
            );
            cmd_image_barrier(
                device,
                cmd,
                dst,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            );
            let region = [vk::ImageCopy {
                src_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                src_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                dst_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                dst_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                extent: vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                },
            }];
            device.cmd_copy_image(
                cmd,
                src,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            cmd_image_barrier(
                device,
                cmd,
                dst,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            );
        }
    })
}

fn clear_new_slot(
    device: &ash::Device,
    queue: vk::Queue,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    image: vk::Image,
) -> Result<(), String> {
    run_one_shot(device, queue, cmd_buf, fence, |device, cmd| {
        // SAFETY: newly allocated slot image is cleared to transparent black in GENERAL layout.
        unsafe {
            cmd_image_barrier(
                device,
                cmd,
                image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::empty(),
                vk::AccessFlags::TRANSFER_WRITE,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            );
            let clear = vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 0.0],
            };
            let range = [vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            }];
            device.cmd_clear_color_image(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &clear,
                &range,
            );
            cmd_image_barrier(
                device,
                cmd,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::GENERAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::MEMORY_READ,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{DanmakuVk, QuadInstance, compile_wgsl_to_spv};

    #[test]
    fn compiles_danmaku_wgsl_to_valid_spirv() {
        let spv = compile_wgsl_to_spv().expect("valid SPIR-V");
        assert!(spv.len() > 32);
        assert_eq!(spv[0], 0x0723_0203, "SPIR-V magic number");
    }

    #[test]
    #[ignore = "requires a Vulkan GPU with DMA-BUF export"]
    fn exports_dmabuf_and_draws_quad_on_vulkan() {
        let mut vk = DanmakuVk::new(&[]).expect("init DanmakuVk");
        vk.ensure_atlas(256, 128).expect("ensure atlas");
        let strip = vec![255u8; 16 * 8 * 4];
        vk.upload_strip(0, 0, 16, 8, &strip);
        let exported = vk
            .ensure_surface(320, 180)
            .expect("ensure surface")
            .expect("exported slots");
        assert_eq!(exported.len(), super::SLOTS);
        for slot in &exported {
            assert_eq!((slot.width, slot.height), (320, 180));
            assert_eq!(slot.planes.len(), 1);
            assert!(slot.planes[0].stride >= 320 * 4);
        }
        let quad = QuadInstance {
            rect: [10.0, 20.0, 16.0, 8.0],
            uv: [0.0, 0.0, 16.0 / 256.0, 8.0 / 128.0],
        };
        let (y, h) = vk.draw_slot(0, &[quad], 0.9);
        assert_eq!((y, h), (20, 8));
        vk.ensure_atlas(256, 256).expect("grow atlas");
        vk.release_textures();
        assert!(!vk.has_surface());
    }
}

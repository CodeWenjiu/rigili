use std::{
    os::fd::{FromRawFd, OwnedFd},
    ptr,
    sync::Arc,
};

use ash::vk;
use rigili_player::{
    Dmabuf, DmabufPlane,
    vk_shared::{SharedVkDevice, shared_vk_device},
};

pub(super) const SLOTS: usize = 3;
pub(super) const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const SLOT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const ATLAS_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

const WGSL_SRC: &str = r#"
struct Params {
    viewport: vec2<f32>,
};

@group(0) @binding(0) var atlas_sampler: sampler;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: Params;

struct VsIn {
    @builtin(vertex_index) vertex_index: u32,
    @location(0) rect: vec4<f32>,
    @location(1) uv: vec4<f32>,
    @location(2) opacity: f32,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) opacity: f32,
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
    out.opacity = input.opacity;
    return out;
}

@fragment
fn fs_main(input: VsOut) -> @location(0) vec4<f32> {
    return textureSample(atlas_tex, atlas_sampler, input.uv) * input.opacity;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct QuadInstance {
    pub(super) rect: [f32; 4],
    pub(super) uv: [f32; 4],
    pub(super) opacity: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DrawParams {
    viewport: [f32; 2],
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
    dirty_y: Option<(i32, i32)>,
}

impl VkSlot {
    fn empty() -> Self {
        Self {
            image: None,
            framebuffer: None,
            dirty_y: None,
        }
    }
}

pub(super) struct DanmakuVk {
    vk: Arc<SharedVkDevice>,
    export_modifiers: Vec<u64>,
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
    surface_generation: u64,
    last_committed_dirty_y: Option<(i32, i32)>,
    next_generation: u64,
}

impl DanmakuVk {
    pub(super) fn new(compositor_modifiers: &[u64]) -> Result<Self, String> {
        let spv = compile_wgsl_to_spv()?;
        let vk = shared_vk_device()?;
        let export_modifiers = vk.pick_export_modifiers(compositor_modifiers);
        let device = &vk.device;

        let cmd_pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(vk.queue_family_index)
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

        let render_pass = create_render_pass(device)?;
        let descriptor_set_layout = create_descriptor_set_layout(device)?;
        let (descriptor_pool, descriptor_set) =
            create_descriptor_set(device, descriptor_set_layout)?;
        let (pipeline_layout, pipeline) =
            create_pipeline(device, render_pass, descriptor_set_layout, &spv)?;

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
            device,
            &vk.memory_properties,
            std::mem::size_of::<DrawParams>(),
            vk::BufferUsageFlags::UNIFORM_BUFFER,
        )?;
        let vbo_capacity = 160usize;
        let vbo = create_host_buffer(
            device,
            &vk.memory_properties,
            vbo_capacity * std::mem::size_of::<QuadInstance>(),
            vk::BufferUsageFlags::VERTEX_BUFFER,
        )?;

        let fallback_atlas = create_atlas_image(device, &vk.memory_properties, 1, 1)?;
        transition_image_layout(
            &vk,
            cmd_buf,
            fence,
            fallback_atlas.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        )?;

        update_descriptors(
            device,
            descriptor_set,
            sampler,
            fallback_atlas.view,
            params_buf.buffer,
        );

        Ok(Self {
            vk,
            export_modifiers,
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
            surface_generation: 0,
            last_committed_dirty_y: None,
            next_generation: 1,
        })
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

        let new_atlas =
            create_atlas_image(&self.vk.device, &self.vk.memory_properties, width, height)?;
        if let Some(old) = self.atlas.take() {
            if old.width == width && old.height > 0 && height > old.height {
                copy_atlas_contents(
                    &self.vk,
                    self.cmd_buf,
                    self.fence,
                    old.image,
                    new_atlas.image,
                    old.width,
                    old.height,
                )?;
            } else {
                transition_image_layout(
                    &self.vk,
                    self.cmd_buf,
                    self.fence,
                    new_atlas.image,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                )?;
            }
            update_descriptors(
                &self.vk.device,
                self.descriptor_set,
                self.sampler,
                new_atlas.view,
                self.params_buf.buffer,
            );
            destroy_image_alloc(&self.vk.device, old);
        } else {
            transition_image_layout(
                &self.vk,
                self.cmd_buf,
                self.fence,
                new_atlas.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            )?;
            update_descriptors(
                &self.vk.device,
                self.descriptor_set,
                self.sampler,
                new_atlas.view,
                self.params_buf.buffer,
            );
        }
        self.atlas = Some(new_atlas);
        Ok(())
    }

    pub(super) fn upload_strip(&mut self, x: u32, y: u32, width: u32, height: u32, pixels: &[u8]) {
        let Some(atlas) = &self.atlas else {
            return;
        };
        if pixels.is_empty() || width == 0 || height == 0 {
            return;
        }
        let atlas_image = atlas.image;
        let needed = pixels.len();
        let needs_alloc = self.staging.as_ref().is_none_or(|buf| buf.size < needed);
        if needs_alloc {
            if let Some(old) = self.staging.take() {
                destroy_buffer_alloc(&self.vk.device, old);
            }
            let alloc_size = needed.next_power_of_two().max(64 * 1024);
            let Ok(buf) = create_host_buffer(
                &self.vk.device,
                &self.vk.memory_properties,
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

        let staging_buf = staging.buffer;
        let _ = self
            .vk
            .run_one_shot(self.cmd_buf, self.fence, |device, cmd| {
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
                        staging_buf,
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
            });
    }

    pub(super) fn prepare_surface(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 || self.surface_size == (width, height) {
            return false;
        }
        self.vk.wait_queue_idle();
        self.destroy_slots();
        self.surface_generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.surface_size = (width, height);
        self.last_committed_dirty_y = None;
        true
    }

    pub(super) fn ensure_slot(&mut self, slot_index: usize) -> Result<Option<Dmabuf>, String> {
        let (width, height) = self.surface_size;
        if width == 0 || height == 0 || slot_index >= SLOTS {
            return Ok(None);
        }
        if self.slots[slot_index].image.is_some() {
            return Ok(None);
        }

        let (img_alloc, dmabuf) =
            self.create_exportable_slot(width, height, self.surface_generation)?;
        if let Err(error) = clear_new_slot(&self.vk, self.cmd_buf, self.fence, img_alloc.image) {
            destroy_image_alloc(&self.vk.device, img_alloc);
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
        let fb = match unsafe { self.vk.device.create_framebuffer(&fb_info, None) } {
            Ok(fb) => fb,
            Err(error) => {
                destroy_image_alloc(&self.vk.device, img_alloc);
                return Err(format!("create danmaku framebuffer: {error}"));
            }
        };

        let slot = &mut self.slots[slot_index];
        slot.image = Some(img_alloc);
        slot.framebuffer = Some(fb);
        slot.dirty_y = None;
        Ok(Some(dmabuf))
    }

    pub(super) fn draw_slot(
        &mut self,
        slot_index: usize,
        instances: &[QuadInstance],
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
                    &self.vk.device,
                    &self.vk.memory_properties,
                    new_cap * std::mem::size_of::<QuadInstance>(),
                    vk::BufferUsageFlags::VERTEX_BUFFER,
                ) {
                    let old = std::mem::replace(&mut self.vbo, new_vbo);
                    destroy_buffer_alloc(&self.vk.device, old);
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

        let _ = self
            .vk
            .run_one_shot(self.cmd_buf, self.fence, |device, cmd| {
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
            });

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
        self.vk.wait_queue_idle();
        self.destroy_slots();
        update_descriptors(
            &self.vk.device,
            self.descriptor_set,
            self.sampler,
            self.fallback_atlas.view,
            self.params_buf.buffer,
        );
        if let Some(atlas) = self.atlas.take() {
            destroy_image_alloc(&self.vk.device, atlas);
        }
        if let Some(staging) = self.staging.take() {
            destroy_buffer_alloc(&self.vk.device, staging);
        }
        self.surface_size = (0, 0);
        self.last_committed_dirty_y = None;
    }

    fn destroy_slots(&mut self) {
        for slot in &mut self.slots {
            if let Some(fb) = slot.framebuffer.take() {
                // SAFETY: caller ensured queue is idle before destroying framebuffers.
                unsafe { self.vk.device.destroy_framebuffer(fb, None) };
            }
            if let Some(img) = slot.image.take() {
                destroy_image_alloc(&self.vk.device, img);
            }
            slot.dirty_y = None;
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
            self.vk.ext_drm_modifier.is_some() && !self.export_modifiers.is_empty();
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
        let image = unsafe { self.vk.device.create_image(&img_info, None) }
            .map_err(|error| format!("create exportable Vulkan image: {error}"))?;

        // SAFETY: image belongs to device.
        let mem_req = unsafe { self.vk.device.get_image_memory_requirements(image) };
        let memory_type_index = find_memory_type(
            &self.vk.memory_properties,
            mem_req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(
                &self.vk.memory_properties,
                mem_req.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .ok_or_else(|| {
            // SAFETY: destroy image on error path.
            unsafe { self.vk.device.destroy_image(image, None) };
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
        let memory = match unsafe { self.vk.device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(error) => {
                // SAFETY: destroy image on error path.
                unsafe { self.vk.device.destroy_image(image, None) };
                return Err(format!("allocate exportable Vulkan memory: {error}"));
            }
        };

        // SAFETY: memory matches mem_req and is dedicated to image.
        if let Err(error) = unsafe { self.vk.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: clean up image and memory on error path.
            unsafe {
                self.vk.device.destroy_image(image, None);
                self.vk.device.free_memory(memory, None);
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
        let view = match unsafe { self.vk.device.create_image_view(&view_info, None) } {
            Ok(view) => view,
            Err(error) => {
                // SAFETY: clean up image and memory on error path.
                unsafe {
                    self.vk.device.destroy_image(image, None);
                    self.vk.device.free_memory(memory, None);
                }
                return Err(format!("create slot image view: {error}"));
            }
        };

        let modifier = if let Some(ext_drm) = &self.vk.ext_drm_modifier
            && use_drm_modifier
        {
            let mut props = vk::ImageDrmFormatModifierPropertiesEXT::default();
            // SAFETY: image was created with DRM_FORMAT_MODIFIER_EXT tiling.
            if let Err(error) =
                unsafe { ext_drm.get_image_drm_format_modifier_properties(image, &mut props) }
            {
                destroy_image_alloc(
                    &self.vk.device,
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
        let layout = unsafe {
            self.vk
                .device
                .get_image_subresource_layout(image, subresource)
        };

        let fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: memory was allocated with DMA_BUF_EXT export flag.
        let raw_fd = match unsafe { self.vk.ext_memory_fd.get_memory_fd(&fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                destroy_image_alloc(
                    &self.vk.device,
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
                    &self.vk.device,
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
                width,
                height,
            },
            dmabuf,
        ))
    }
}

impl Drop for DanmakuVk {
    fn drop(&mut self) {
        self.vk.wait_queue_idle();
        self.destroy_slots();
        let device = &self.vk.device;
        if let Some(atlas) = self.atlas.take() {
            destroy_image_alloc(device, atlas);
        }
        destroy_image_alloc(
            device,
            VkImageAlloc {
                image: self.fallback_atlas.image,
                memory: self.fallback_atlas.memory,
                view: self.fallback_atlas.view,
                width: self.fallback_atlas.width,
                height: self.fallback_atlas.height,
            },
        );
        if let Some(staging) = self.staging.take() {
            destroy_buffer_alloc(device, staging);
        }
        destroy_buffer_alloc(
            device,
            VkBufferAlloc {
                buffer: self.vbo.buffer,
                memory: self.vbo.memory,
                mapped: self.vbo.mapped,
                size: self.vbo.size,
            },
        );
        destroy_buffer_alloc(
            device,
            VkBufferAlloc {
                buffer: self.params_buf.buffer,
                memory: self.params_buf.memory,
                mapped: self.params_buf.mapped,
                size: self.params_buf.size,
            },
        );
        // SAFETY: all dependent resources have already been destroyed; shared
        // VkDevice/VkInstance live in `self.vk` and drop after this body.
        unsafe {
            device.destroy_sampler(self.sampler, None);
            device.destroy_pipeline(self.pipeline, None);
            device.destroy_pipeline_layout(self.pipeline_layout, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
            device.destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            device.destroy_render_pass(self.render_pass, None);
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.cmd_pool, None);
        }
    }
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

fn create_descriptor_set_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout, String> {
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
            .stage_flags(vk::ShaderStageFlags::VERTEX),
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
            offset: std::mem::offset_of!(QuadInstance, uv) as u32,
        },
        vk::VertexInputAttributeDescription {
            location: 2,
            binding: 0,
            format: vk::Format::R32_SFLOAT,
            offset: std::mem::offset_of!(QuadInstance, opacity) as u32,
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
    let mapped =
        match unsafe { device.map_memory(memory, 0, size as u64, vk::MemoryMapFlags::empty()) } {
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
    vk: &SharedVkDevice,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
) -> Result<(), String> {
    vk.run_one_shot(cmd_buf, fence, |device, cmd| {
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
    vk: &SharedVkDevice,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    src: vk::Image,
    dst: vk::Image,
    width: u32,
    height: u32,
) -> Result<(), String> {
    vk.run_one_shot(cmd_buf, fence, |device, cmd| {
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
    vk: &SharedVkDevice,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    image: vk::Image,
) -> Result<(), String> {
    vk.run_one_shot(cmd_buf, fence, |device, cmd| {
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
    use super::{DanmakuVk, QuadInstance, SLOTS, compile_wgsl_to_spv};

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
        assert!(vk.prepare_surface(320, 180));
        let quad = QuadInstance {
            rect: [10.0, 20.0, 16.0, 8.0],
            uv: [0.0, 0.0, 16.0 / 256.0, 8.0 / 128.0],
            opacity: 0.9,
        };
        for ix in 0..SLOTS {
            let slot = vk
                .ensure_slot(ix)
                .expect("ensure slot")
                .expect("new export");
            let image = vk.slots[ix].image.as_ref().expect("created surface");
            assert_eq!((image.width, image.height), (320, 180));
            assert_eq!(slot.generation, vk.surface_generation);
            assert_eq!(slot.planes.len(), 1);
            assert!(slot.planes[0].stride >= 320 * 4);
            let focused = QuadInstance {
                rect: [40., 20., 16., 8.],
                opacity: 1.,
                ..quad
            };
            let damage = vk.draw_slot(ix, &[quad, focused]);
            assert_eq!(damage, (20, 8));
            assert!(vk.ensure_slot(ix).expect("reuse slot").is_none());
        }
        vk.ensure_atlas(256, 256).expect("grow atlas");
        vk.release_textures();
        assert!(!vk.has_surface());
    }
}

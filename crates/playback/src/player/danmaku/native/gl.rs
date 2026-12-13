use std::{
    ffi::{c_int, c_void},
    os::fd::{FromRawFd, OwnedFd},
    ptr::null,
};

use glow::HasContext;
use khronos_egl as egl;

pub(super) const SLOTS: usize = 3;
const EGL_PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31dd;

type ExportQuery =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_int, *mut c_int, *mut u64) -> u32;
type ExportImage =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_int, *mut c_int, *mut c_int) -> u32;

const VERT_SRC: &str = r#"#version 330 core
layout(location = 0) in vec4 a_rect;
layout(location = 1) in vec4 a_uv;
uniform vec2 u_viewport;
out vec2 v_uv;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    vec2 pos = a_rect.xy + corner * a_rect.zw;
    vec2 ndc = vec2(pos.x / u_viewport.x * 2.0 - 1.0, pos.y / u_viewport.y * 2.0 - 1.0);
    gl_Position = vec4(ndc, 0.0, 1.0);
    v_uv = a_uv.xy + corner * a_uv.zw;
}
"#;

const FRAG_SRC: &str = r#"#version 330 core
uniform sampler2D u_atlas;
uniform float u_opacity;
in vec2 v_uv;
out vec4 o_color;
void main() {
    o_color = texture(u_atlas, v_uv) * u_opacity;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct QuadInstance {
    pub(super) rect: [f32; 4],
    pub(super) uv: [f32; 4],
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

struct GlSlot {
    fbo: glow::Framebuffer,
    texture: glow::Texture,
    egl_image: Option<egl::Image>,
    generation: u64,
    dirty_y: Option<(i32, i32)>,
}

pub(super) struct DanmakuGl {
    egl: Box<egl::DynamicInstance<egl::EGL1_5>>,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    export_query: ExportQuery,
    export_image: ExportImage,
    program: glow::Program,
    u_viewport: Option<glow::UniformLocation>,
    u_opacity: Option<glow::UniformLocation>,
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    vbo_capacity: usize,
    atlas: glow::Texture,
    atlas_size: (u32, u32),
    slots: [GlSlot; SLOTS],
    surface_size: (u32, u32),
    last_committed_dirty_y: Option<(i32, i32)>,
    next_generation: u64,
}

impl DanmakuGl {
    pub(super) fn new() -> Result<Self, String> {
        // SAFETY: dynamically loads the system libEGL entry points.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
            .map_err(|error| format!("load EGL: {error}"))?;
        let egl = Box::new(egl);
        // SAFETY: EGL_PLATFORM_SURFACELESS_MESA takes no native display.
        let display = unsafe {
            egl.get_platform_display(
                EGL_PLATFORM_SURFACELESS_MESA,
                egl::DEFAULT_DISPLAY,
                &[egl::ATTRIB_NONE],
            )
        }
        .map_err(|error| format!("create surfaceless EGL display: {error}"))?;
        egl.initialize(display)
            .map_err(|error| format!("initialize EGL: {error}"))?;
        egl.bind_api(egl::OPENGL_API)
            .map_err(|error| format!("bind OpenGL API: {error}"))?;

        let config = egl
            .choose_first_config(
                display,
                &[
                    egl::SURFACE_TYPE,
                    egl::PBUFFER_BIT,
                    egl::RENDERABLE_TYPE,
                    egl::OPENGL_BIT,
                    egl::RED_SIZE,
                    8,
                    egl::GREEN_SIZE,
                    8,
                    egl::BLUE_SIZE,
                    8,
                    egl::ALPHA_SIZE,
                    8,
                    egl::NONE,
                ],
            )
            .map_err(|error| format!("choose EGL config: {error}"))?
            .ok_or_else(|| "no matching EGL config".to_owned())?;

        let context = egl
            .create_context(
                display,
                config,
                None,
                &[
                    egl::CONTEXT_MAJOR_VERSION,
                    3,
                    egl::CONTEXT_MINOR_VERSION,
                    3,
                    egl::CONTEXT_OPENGL_PROFILE_MASK,
                    egl::CONTEXT_OPENGL_CORE_PROFILE_BIT,
                    egl::NONE,
                ],
            )
            .map_err(|error| format!("create GL 3.3 context: {error}"))?;

        if let Err(error) = egl.make_current(display, None, None, Some(context)) {
            let _ = egl.destroy_context(display, context);
            return Err(format!("make GL context current: {error}"));
        }

        let export_query: ExportQuery = match egl.get_proc_address("eglExportDMABUFImageQueryMESA")
        {
            // SAFETY: Mesa's eglExportDMABUFImageQueryMESA uses this exact C ABI.
            Some(proc) => unsafe { std::mem::transmute::<extern "system" fn(), ExportQuery>(proc) },
            None => {
                let _ = egl.make_current(display, None, None, None);
                let _ = egl.destroy_context(display, context);
                return Err("eglExportDMABUFImageQueryMESA unavailable".into());
            }
        };
        let export_image: ExportImage = match egl.get_proc_address("eglExportDMABUFImageMESA") {
            // SAFETY: Mesa's eglExportDMABUFImageMESA uses this exact C ABI.
            Some(proc) => unsafe { std::mem::transmute::<extern "system" fn(), ExportImage>(proc) },
            None => {
                let _ = egl.make_current(display, None, None, None);
                let _ = egl.destroy_context(display, context);
                return Err("eglExportDMABUFImageMESA unavailable".into());
            }
        };

        // SAFETY: GL context is current on this thread.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(null(), |proc| proc as *const () as *const c_void)
            })
        };

        let program = match compile_program(&gl) {
            Ok(program) => program,
            Err(error) => {
                let _ = egl.make_current(display, None, None, None);
                let _ = egl.destroy_context(display, context);
                return Err(error);
            }
        };

        let (u_viewport, u_opacity, vao, vbo, vbo_capacity, atlas, slots) = unsafe {
            let u_viewport = gl.get_uniform_location(program, "u_viewport");
            let u_opacity = gl.get_uniform_location(program, "u_opacity");
            let u_atlas = gl.get_uniform_location(program, "u_atlas");
            gl.use_program(Some(program));
            gl.uniform_1_i32(u_atlas.as_ref(), 0);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);

            let vao = gl.create_vertex_array()?;
            let vbo = gl.create_buffer()?;
            let vbo_capacity = 160usize;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_size(
                glow::ARRAY_BUFFER,
                (vbo_capacity * std::mem::size_of::<QuadInstance>()) as i32,
                glow::STREAM_DRAW,
            );
            let stride = std::mem::size_of::<QuadInstance>() as i32;
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 4, glow::FLOAT, false, stride, 0);
            gl.vertex_attrib_divisor(0, 1);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, stride, 16);
            gl.vertex_attrib_divisor(1, 1);
            gl.bind_vertex_array(None);

            let atlas = create_texture(&gl, glow::NEAREST)?;
            let mut slot_vec = Vec::with_capacity(SLOTS);
            for _ in 0..SLOTS {
                let texture = create_texture(&gl, glow::LINEAR)?;
                let fbo = gl.create_framebuffer()?;
                slot_vec.push(GlSlot {
                    fbo,
                    texture,
                    egl_image: None,
                    generation: 0,
                    dirty_y: None,
                });
            }
            let slots: [GlSlot; SLOTS] = slot_vec
                .try_into()
                .map_err(|_| "slot count mismatch".to_owned())?;
            (u_viewport, u_opacity, vao, vbo, vbo_capacity, atlas, slots)
        };

        Ok(Self {
            egl,
            display,
            context,
            gl,
            export_query,
            export_image,
            program,
            u_viewport,
            u_opacity,
            vao,
            vbo,
            vbo_capacity,
            atlas,
            atlas_size: (0, 0),
            slots,
            surface_size: (0, 0),
            last_committed_dirty_y: None,
            next_generation: 1,
        })
    }

    pub(super) fn has_surface(&self) -> bool {
        self.surface_size.0 > 0 && self.surface_size.1 > 0
    }

    pub(super) fn ensure_atlas(&mut self, width: u32, height: u32) -> Result<(), String> {
        if self.atlas_size == (width, height) {
            return Ok(());
        }
        let (old_w, old_h) = self.atlas_size;
        if old_w == width && old_h > 0 && height > old_h {
            // Preserve existing packed strips when growing the shelf atlas vertically.
            unsafe {
                let new_tex = create_texture(&self.gl, glow::NEAREST)?;
                self.gl.bind_texture(glow::TEXTURE_2D, Some(new_tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width as i32,
                    height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                let read_fbo = self.gl.create_framebuffer()?;
                let draw_fbo = self.gl.create_framebuffer()?;
                self.gl
                    .bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read_fbo));
                self.gl.framebuffer_texture_2d(
                    glow::READ_FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(self.atlas),
                    0,
                );
                self.gl
                    .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw_fbo));
                self.gl.framebuffer_texture_2d(
                    glow::DRAW_FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(new_tex),
                    0,
                );
                self.gl.blit_framebuffer(
                    0,
                    0,
                    old_w as i32,
                    old_h as i32,
                    0,
                    0,
                    old_w as i32,
                    old_h as i32,
                    glow::COLOR_BUFFER_BIT,
                    glow::NEAREST,
                );
                self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
                self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, None);
                self.gl.delete_framebuffer(read_fbo);
                self.gl.delete_framebuffer(draw_fbo);
                self.gl.delete_texture(self.atlas);
                self.atlas = new_tex;
            }
        } else {
            unsafe {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width as i32,
                    height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                self.gl.bind_texture(glow::TEXTURE_2D, None);
            }
        }
        self.atlas_size = (width, height);
        Ok(())
    }

    pub(super) fn upload_strip(
        &self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) {
        unsafe {
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
            self.gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            self.gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                x as i32,
                y as i32,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(pixels)),
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
        }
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
        self.clear_dmabufs();
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);

        let mut exported = Vec::with_capacity(SLOTS);
        for idx in 0..SLOTS {
            let texture = self.slots[idx].texture;
            let fbo = self.slots[idx].fbo;
            unsafe {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width as i32,
                    height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                self.gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                let status = self.gl.check_framebuffer_status(glow::FRAMEBUFFER);
                if status != glow::FRAMEBUFFER_COMPLETE {
                    self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    return Err(format!("incomplete danmaku framebuffer: {status:#x}"));
                }
                self.gl.disable(glow::SCISSOR_TEST);
                self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
                self.gl.clear(glow::COLOR_BUFFER_BIT);
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.gl.finish();
            }
            let (image, dmabuf) = self.export_texture(texture, width, height, generation)?;
            let slot = &mut self.slots[idx];
            slot.egl_image = Some(image);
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

        let slot = &mut self.slots[slot_index];
        let prev_slot_dirty = slot.dirty_y;
        slot.dirty_y = current_dirty;
        let fbo = slot.fbo;

        unsafe {
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            self.gl.viewport(0, 0, width as i32, max_y_i32);

            if let Some((y0, y1)) = prev_slot_dirty {
                self.gl.enable(glow::SCISSOR_TEST);
                self.gl.scissor(0, y0, width as i32, (y1 - y0).max(0));
                self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
                self.gl.clear(glow::COLOR_BUFFER_BIT);
                self.gl.disable(glow::SCISSOR_TEST);
            }

            if !instances.is_empty() {
                self.gl.use_program(Some(self.program));
                self.gl
                    .uniform_2_f32(self.u_viewport.as_ref(), width as f32, height as f32);
                self.gl.uniform_1_f32(self.u_opacity.as_ref(), opacity);
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
                self.gl.bind_vertex_array(Some(self.vao));
                self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));

                if instances.len() > self.vbo_capacity {
                    self.vbo_capacity = instances.len().next_power_of_two();
                    self.gl.buffer_data_size(
                        glow::ARRAY_BUFFER,
                        (self.vbo_capacity * std::mem::size_of::<QuadInstance>()) as i32,
                        glow::STREAM_DRAW,
                    );
                }
                // SAFETY: QuadInstance is #[repr(C)] plain f32 data.
                let bytes = std::slice::from_raw_parts(
                    instances.as_ptr() as *const u8,
                    std::mem::size_of_val(instances),
                );
                self.gl
                    .buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, bytes);
                self.gl
                    .draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, instances.len() as i32);
                self.gl.bind_vertex_array(None);
            }

            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl.finish();
        }

        // Wayland damage is relative to the previously committed buffer, not
        // the reused FBO slot.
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
        self.clear_dmabufs();
        unsafe {
            for slot in &mut self.slots {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(slot.texture));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    1,
                    1,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                slot.dirty_y = None;
            }
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                1,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.flush();
        }
        self.surface_size = (0, 0);
        self.atlas_size = (0, 0);
        self.last_committed_dirty_y = None;
    }

    fn clear_dmabufs(&mut self) {
        for slot in &mut self.slots {
            if let Some(image) = slot.egl_image.take() {
                let _ = self.egl.destroy_image(self.display, image);
            }
        }
    }

    fn export_texture(
        &self,
        texture: glow::Texture,
        width: u32,
        height: u32,
        generation: u64,
    ) -> Result<(egl::Image, ExportedDmabuf), String> {
        // SAFETY: texture belongs to the current EGL context.
        let client_buf =
            unsafe { egl::ClientBuffer::from_ptr(texture.0.get() as usize as *mut c_void) };
        let image = self
            .egl
            .create_image(
                self.display,
                self.context,
                egl::GL_TEXTURE_2D as egl::Enum,
                client_buf,
                &[egl::IMAGE_PRESERVED as egl::Attrib, 1, egl::ATTRIB_NONE],
            )
            .map_err(|error| format!("create EGLImage: {error}"))?;

        let mut fourcc = 0;
        let mut plane_count = 0;
        let mut modifier = 0u64;
        // SAFETY: query follows Mesa's eglExportDMABUFImageQueryMESA contract.
        if unsafe {
            (self.export_query)(
                self.display.as_ptr(),
                image.as_ptr(),
                &mut fourcc,
                &mut plane_count,
                &mut modifier,
            )
        } == 0
        {
            let _ = self.egl.destroy_image(self.display, image);
            return Err("eglExportDMABUFImageQueryMESA failed".into());
        }
        if !(1..=4).contains(&plane_count) {
            let _ = self.egl.destroy_image(self.display, image);
            return Err(format!("unsupported dmabuf plane count: {plane_count}"));
        }

        let mut fds = [-1; 4];
        let mut strides = [0; 4];
        let mut offsets = [0; 4];
        // SAFETY: export follows Mesa's eglExportDMABUFImageMESA contract.
        if unsafe {
            (self.export_image)(
                self.display.as_ptr(),
                image.as_ptr(),
                fds.as_mut_ptr(),
                strides.as_mut_ptr(),
                offsets.as_mut_ptr(),
            )
        } == 0
        {
            let _ = self.egl.destroy_image(self.display, image);
            close_fds(&fds);
            return Err("eglExportDMABUFImageMESA failed".into());
        }

        let mut planes = Vec::with_capacity(plane_count as usize);
        for index in 0..plane_count as usize {
            if fds[index] < 0 {
                let _ = self.egl.destroy_image(self.display, image);
                close_fds(&fds[index..]);
                return Err("dmabuf export returned invalid fd".into());
            }
            // SAFETY: each fd is newly exported and owned by this process.
            planes.push(ExportedPlane {
                fd: unsafe { OwnedFd::from_raw_fd(fds[index]) },
                offset: offsets[index] as u32,
                stride: strides[index] as u32,
            });
        }

        Ok((
            image,
            ExportedDmabuf {
                generation,
                width,
                height,
                fourcc: fourcc as u32,
                modifier,
                planes,
            },
        ))
    }
}

impl Drop for DanmakuGl {
    fn drop(&mut self) {
        self.clear_dmabufs();
        unsafe {
            for slot in &self.slots {
                self.gl.delete_framebuffer(slot.fbo);
                self.gl.delete_texture(slot.texture);
            }
            self.gl.delete_texture(self.atlas);
            self.gl.delete_vertex_array(self.vao);
            self.gl.delete_buffer(self.vbo);
            self.gl.delete_program(self.program);
        }
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
    }
}

fn close_fds(fds: &[c_int]) {
    for &fd in fds {
        if fd >= 0 {
            // SAFETY: closes unowned exported fds on error unwind.
            drop(unsafe { OwnedFd::from_raw_fd(fd) });
        }
    }
}

unsafe fn create_texture(gl: &glow::Context, filter: u32) -> Result<glow::Texture, String> {
    unsafe {
        let texture = gl.create_texture()?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, filter as i32);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
        Ok(texture)
    }
}

fn compile_program(gl: &glow::Context) -> Result<glow::Program, String> {
    unsafe {
        let vs = gl.create_shader(glow::VERTEX_SHADER)?;
        gl.shader_source(vs, VERT_SRC);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            let log = gl.get_shader_info_log(vs);
            gl.delete_shader(vs);
            return Err(format!("compile danmaku vertex shader: {log}"));
        }

        let fs = gl.create_shader(glow::FRAGMENT_SHADER)?;
        gl.shader_source(fs, FRAG_SRC);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            let log = gl.get_shader_info_log(fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return Err(format!("compile danmaku fragment shader: {log}"));
        }

        let program = gl.create_program()?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.delete_shader(vs);
        gl.delete_shader(fs);
        if !gl.get_program_link_status(program) {
            let log = gl.get_program_info_log(program);
            gl.delete_program(program);
            return Err(format!("link danmaku shader program: {log}"));
        }
        Ok(program)
    }
}

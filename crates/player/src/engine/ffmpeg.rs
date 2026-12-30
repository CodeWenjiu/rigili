use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    os::fd::{FromRawFd, OwnedFd},
    sync::{Arc, Once},
};

use super::stream::{HttpStream, REFERER_URL, StreamSource, USER_AGENT};
use crate::playback::IoInterrupt;

pub(super) const PIX_VAAPI: i32 = 1;
pub(super) const PIX_YUV420P: i32 = 2;
pub(super) const PIX_NV12: i32 = 3;
pub(super) const PIX_P010: i32 = 4;
pub(super) const PIX_YUV420P10: i32 = 5;

#[repr(C)]
struct RigiliAv {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Default)]
struct RawStreamInfo {
    duration: f64,
    has_video: i32,
    has_audio: i32,
    width: i32,
    height: i32,
    hw_vaapi: i32,
    video_codec: [c_char; 32],
    audio_codec: [c_char; 32],
    audio_source_rate: i32,
    audio_channels: i32,
    audio_bit_depth: i32,
    dovi_profile: i32,
}

pub(super) const TRC_PQ: i32 = 1;
pub(super) const TRC_HLG: i32 = 2;

#[repr(C)]
pub(super) struct RawVideoFrame {
    pub(super) pts: f64,
    pub(super) duration: f64,
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) pix_fmt: i32,
    pub(super) color_space: i32,
    pub(super) color_trc: i32,
    pub(super) full_range: i32,
    pub(super) max_cll: u32,
    pub(super) max_fall: u32,
    pub(super) mastering_max_nits: u32,
    pub(super) mastering_min_ten_thousandths: u32,
    pub(super) planes: [*const u8; 3],
    pub(super) linesize: [i32; 3],
}

impl Default for RawVideoFrame {
    fn default() -> Self {
        Self {
            pts: -1.0,
            duration: 0.0,
            width: 0,
            height: 0,
            pix_fmt: 0,
            color_space: 0,
            color_trc: 0,
            full_range: 0,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0,
            mastering_min_ten_thousandths: 0,
            planes: [std::ptr::null(); 3],
            linesize: [0; 3],
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct RawVaapiDmabuf {
    fourcc: u32,
    width: u32,
    height: u32,
    num_objects: u32,
    object_fds: [i32; 4],
    object_sizes: [u32; 4],
    object_modifiers: [u64; 4],
    num_layers: u32,
    layer_drm_format: [u32; 4],
    layer_object_index: [u32; 4],
    layer_offset: [u32; 4],
    layer_pitch: [u32; 4],
}

type InterruptFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type AvioReadFn = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
type AvioSeekFn = unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64;

unsafe extern "C" {
    fn rigili_av_init_logging();
    fn rigili_av_open_custom(
        opaque: *mut c_void,
        read_fn: AvioReadFn,
        read_sample_fn: Option<AvioReadFn>,
        seek_fn: AvioSeekFn,
        interrupt_fn: InterruptFn,
        interrupt_opaque: *mut c_void,
        want_video: c_int,
        want_audio: c_int,
        want_hwdec: c_int,
        video_threads: c_int,
        audio_out_rate: c_int,
        out_info: *mut RawStreamInfo,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut RigiliAv;
    fn rigili_av_open_url(
        url: *const c_char,
        user_agent: *const c_char,
        referer: *const c_char,
        interrupt_fn: InterruptFn,
        interrupt_opaque: *mut c_void,
        want_video: c_int,
        want_audio: c_int,
        want_hwdec: c_int,
        video_threads: c_int,
        audio_out_rate: c_int,
        out_info: *mut RawStreamInfo,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut RigiliAv;
    fn rigili_av_close(ctx: *mut RigiliAv);
    fn rigili_av_suspend_video(ctx: *mut RigiliAv) -> c_int;
    fn rigili_av_resume_video(ctx: *mut RigiliAv) -> c_int;
    fn rigili_av_step_demux(ctx: *mut RigiliAv, decode_video: c_int, decode_audio: c_int) -> c_int;
    fn rigili_av_receive_video(
        ctx: *mut RigiliAv,
        out: *mut RawVideoFrame,
        owner: *mut *mut c_void,
    ) -> c_int;
    fn av_frame_free(frame: *mut *mut c_void);
    fn rigili_av_export_vaapi_dmabuf(
        ctx: *mut RigiliAv,
        frame: *const c_void,
        out: *mut RawVaapiDmabuf,
    ) -> c_int;
    fn rigili_av_video_to_rgba(
        ctx: *mut RigiliAv,
        frame: *const c_void,
        dst: *mut u8,
        dst_w: c_int,
        dst_h: c_int,
        dst_stride: c_int,
    ) -> c_int;
    fn rigili_av_set_audio_rate(ctx: *mut RigiliAv, rate: c_int) -> c_int;
    fn rigili_av_receive_audio_f32(
        ctx: *mut RigiliAv,
        out_samples: *mut f32,
        max_frames: c_int,
        out_pts: *mut f64,
    ) -> c_int;
    fn rigili_av_seek(ctx: *mut RigiliAv, seconds: f64) -> c_int;
}

pub(super) struct StreamInfo {
    pub(super) duration: f64,
    pub(super) has_audio: bool,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) hw_vaapi: bool,
    pub(super) video_codec: Option<String>,
    pub(super) audio_codec: Option<String>,
    pub(super) audio_source_rate: Option<u32>,
    pub(super) audio_channels: Option<u32>,
    pub(super) audio_bit_depth: Option<u32>,
}

pub(super) struct VaapiObject {
    pub(super) fd: OwnedFd,
    pub(super) size: u32,
    pub(super) modifier: u64,
}

pub(super) struct VaapiLayer {
    pub(super) drm_format: u32,
    pub(super) object_index: usize,
    pub(super) offset: u32,
    pub(super) pitch: u32,
}

pub(super) struct VaapiDmabuf {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) objects: Vec<VaapiObject>,
    pub(super) layers: Vec<VaapiLayer>,
}

#[derive(Default)]
pub(super) struct PendingVideo {
    pub(super) frame: RawVideoFrame,
    pub(super) vaapi: Option<VaapiDmabuf>,
    owner: *mut c_void,
}

impl Drop for PendingVideo {
    fn drop(&mut self) {
        // SAFETY: the shim transfers one AVFrame on success, otherwise owner stays null.
        unsafe { av_frame_free(&mut self.owner) };
    }
}

pub(super) enum DemuxStep {
    VideoPacket,
    AudioPacket,
    Skipped,
    Interrupted,
    Eof,
    Error,
}

pub(super) enum ReceiveStatus {
    Frame,
    Again,
    Eof,
    Error,
}

pub(super) struct AvSession {
    raw: *mut RigiliAv,
    interrupt: Arc<IoInterrupt>,
    source: Option<Box<HttpStream>>,
    pub(super) info: StreamInfo,
}

// SAFETY: AvSession is exclusively owned by a single worker thread at a time.
unsafe impl Send for AvSession {}

impl AvSession {
    pub(super) fn open(
        input: StreamSource,
        want_video: bool,
        want_audio: bool,
        want_hwdec: bool,
        video_threads: i32,
        audio_out_rate: u32,
        interrupt: &Arc<IoInterrupt>,
    ) -> Result<Self, String> {
        static LOG_ONCE: Once = Once::new();
        LOG_ONCE.call_once(|| {
            // SAFETY: one-time FFmpeg log level setup.
            unsafe { rigili_av_init_logging() };
        });

        if interrupt.pending() {
            return Err("stream interrupted".into());
        }
        let interrupt_opaque = Arc::as_ptr(interrupt).cast_mut().cast::<c_void>();
        let mut raw_info = RawStreamInfo::default();
        let mut err_buf = [0 as c_char; 256];

        let (raw, source) = match input {
            StreamSource::Http(mut source) => {
                source.wait_for_data()?;
                let read_sample = source.seekable().then_some(avio_read::<true> as AvioReadFn);
                let opaque = (&mut *source as *mut HttpStream).cast::<c_void>();
                // SAFETY: opaque stays valid until rigili_av_close in Drop.
                let raw = unsafe {
                    rigili_av_open_custom(
                        opaque,
                        avio_read::<false>,
                        read_sample,
                        avio_seek,
                        io_interrupted,
                        interrupt_opaque,
                        c_int::from(want_video),
                        c_int::from(want_audio),
                        c_int::from(want_hwdec),
                        video_threads,
                        audio_out_rate as c_int,
                        &mut raw_info,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                (raw, Some(source))
            }
            StreamSource::Url(url) => {
                let c_url =
                    CString::new(url).map_err(|_| "invalid URL with interior NUL".to_owned())?;
                let c_ua = CString::new(USER_AGENT).expect("static UA");
                let c_ref = CString::new(REFERER_URL).expect("static referer");
                // SAFETY: CStrings live across open; the Arc keeps the callback data alive through close.
                let raw = unsafe {
                    rigili_av_open_url(
                        c_url.as_ptr(),
                        c_ua.as_ptr(),
                        c_ref.as_ptr(),
                        io_interrupted,
                        interrupt_opaque,
                        c_int::from(want_video),
                        c_int::from(want_audio),
                        c_int::from(want_hwdec),
                        video_threads,
                        audio_out_rate as c_int,
                        &mut raw_info,
                        err_buf.as_mut_ptr(),
                        err_buf.len(),
                    )
                };
                (raw, None)
            }
        };
        if raw.is_null() {
            return Err(read_c_error(&err_buf));
        }
        let info = convert_info(&raw_info);
        if let Some(source) = &source {
            source.configure_cache(info.duration);
        }
        let session = Self {
            raw,
            interrupt: Arc::clone(interrupt),
            source,
            info,
        };
        // Profile 5 uses IPTPQc2. Treating its base layer as ordinary YUV produces false colors.
        if raw_info.dovi_profile == 5 {
            return Err("杜比视界 Profile 5 缺少可独立播放的兼容基础层".into());
        }
        Ok(session)
    }

    pub(super) fn set_video_budget(&mut self, bytes: usize) {
        if let Some(source) = &mut self.source {
            source.set_video_budget(bytes);
        }
    }

    pub(super) fn suspend_video(&mut self) {
        if self
            .source
            .as_ref()
            .is_some_and(|source| !source.seekable())
        {
            return;
        }
        // SAFETY: the worker has discarded pending frames and owns this session exclusively.
        if unsafe { rigili_av_suspend_video(self.raw) } != 0
            && let Some(source) = &mut self.source
        {
            source.suspend();
        }
    }

    pub(super) fn resume_video(&mut self) -> bool {
        // SAFETY: the demuxer and stream parameters remain alive until Drop.
        let result = unsafe { rigili_av_resume_video(self.raw) };
        self.info.hw_vaapi = result > 0;
        result >= 0
    }

    pub(super) fn abort_io(&self) {
        if let Some(source) = &self.source {
            source.abort();
        }
    }

    pub(super) fn buffer_progress(&self) -> super::stream::BufferProgress {
        self.source
            .as_deref()
            .map_or_default(HttpStream::buffer_progress)
    }

    pub(super) fn step_demux(&mut self, decode_video: bool, decode_audio: bool) -> DemuxStep {
        // SAFETY: self.raw is open and exclusively owned.
        match unsafe {
            rigili_av_step_demux(
                self.raw,
                c_int::from(decode_video),
                c_int::from(decode_audio),
            )
        } {
            1 => DemuxStep::VideoPacket,
            2 => DemuxStep::AudioPacket,
            0 => DemuxStep::Skipped,
            _ if self.interrupt.pending() => DemuxStep::Interrupted,
            -1 => DemuxStep::Eof,
            _ => DemuxStep::Error,
        }
    }

    pub(super) fn receive_video(&mut self) -> (ReceiveStatus, PendingVideo) {
        let mut frame = PendingVideo::default();
        // SAFETY: the returned AVFrame keeps all plane pointers valid until PendingVideo drops.
        let status = match unsafe {
            rigili_av_receive_video(self.raw, &mut frame.frame, &mut frame.owner)
        } {
            1 => ReceiveStatus::Frame,
            0 => ReceiveStatus::Again,
            -1 => ReceiveStatus::Eof,
            _ => ReceiveStatus::Error,
        };
        (status, frame)
    }

    pub(super) fn export_vaapi_dmabuf(&mut self, frame: &PendingVideo) -> Option<VaapiDmabuf> {
        let mut raw = RawVaapiDmabuf::default();
        // SAFETY: frame owns the decoded VA-API surface for the entire export.
        if unsafe { rigili_av_export_vaapi_dmabuf(self.raw, frame.owner, &mut raw) } != 0 {
            return None;
        }
        let num_objects = (raw.num_objects as usize).min(4);
        let num_layers = (raw.num_layers as usize).min(4);
        let mut objects = Vec::with_capacity(num_objects);
        for i in 0..num_objects {
            let fd = raw.object_fds[i];
            if fd < 0 {
                return None;
            }
            // SAFETY: vaExportSurfaceHandle returned a fresh owned fd.
            objects.push(VaapiObject {
                fd: unsafe { OwnedFd::from_raw_fd(fd) },
                size: raw.object_sizes[i],
                modifier: raw.object_modifiers[i],
            });
        }
        let mut layers = Vec::with_capacity(num_layers);
        for i in 0..num_layers {
            layers.push(VaapiLayer {
                drm_format: raw.layer_drm_format[i],
                object_index: raw.layer_object_index[i] as usize,
                offset: raw.layer_offset[i],
                pitch: raw.layer_pitch[i],
            });
        }
        Some(VaapiDmabuf {
            width: raw.width,
            height: raw.height,
            objects,
            layers,
        })
    }

    pub(super) fn video_to_rgba(
        &mut self,
        frame: &PendingVideo,
        width: u32,
        height: u32,
    ) -> Option<Arc<[u8]>> {
        let width = c_int::try_from(width).ok()?;
        let height = c_int::try_from(height).ok()?;
        let stride = width.checked_mul(4)?;
        let len = (stride as usize).checked_mul(height as usize)?;
        let mut pixels = Arc::<[u8]>::new_uninit_slice(len);
        let dst = Arc::get_mut(&mut pixels)?.as_mut_ptr().cast();
        // SAFETY: dst is exclusive for stride * height bytes. The shim only reports
        // success after writing every row of tightly packed RGBA8.
        unsafe {
            if rigili_av_video_to_rgba(self.raw, frame.owner, dst, width, height, stride) != 0 {
                return None;
            }
            Some(pixels.assume_init())
        }
    }

    pub(super) fn set_audio_rate(&mut self, rate: u32) -> bool {
        // SAFETY: the worker owns the open session; the shim rejects a running resampler.
        unsafe { rigili_av_set_audio_rate(self.raw, rate as c_int) == 0 }
    }

    pub(super) fn receive_audio_f32(&mut self, out: &mut [f32]) -> (ReceiveStatus, usize, f64) {
        let max_frames = (out.len() / 2) as c_int;
        let mut pts = -1.0f64;
        // SAFETY: out has space for max_frames stereo f32 samples.
        let ret = unsafe {
            rigili_av_receive_audio_f32(self.raw, out.as_mut_ptr(), max_frames, &mut pts)
        };
        if ret >= 0 {
            (ReceiveStatus::Frame, ret as usize, pts)
        } else if ret == -1 {
            (ReceiveStatus::Again, 0, pts)
        } else if ret == -2 {
            (ReceiveStatus::Eof, 0, pts)
        } else {
            (ReceiveStatus::Error, 0, pts)
        }
    }

    pub(super) fn seek(&mut self, seconds: f64) -> bool {
        // SAFETY: self.raw is valid.
        unsafe { rigili_av_seek(self.raw, seconds) >= 0 }
    }
}

impl Drop for AvSession {
    fn drop(&mut self) {
        self.abort_io();
        if !self.raw.is_null() {
            // SAFETY: close FFmpeg before dropping self.source so AVIO callbacks never dangle.
            unsafe { rigili_av_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

unsafe extern "C" fn io_interrupted(opaque: *mut c_void) -> c_int {
    // SAFETY: both open paths retain this Arc allocation until FFmpeg has closed the input.
    let interrupt = unsafe { &*opaque.cast::<IoInterrupt>() };
    c_int::from(interrupt.pending())
}

unsafe extern "C" fn avio_read<const COMPLETE: bool>(
    opaque: *mut c_void,
    buf: *mut u8,
    buf_size: c_int,
) -> c_int {
    if opaque.is_null() || buf.is_null() || buf_size <= 0 {
        return -libc::EINVAL;
    }
    // SAFETY: opaque points to the live boxed HttpStream owned by AvSession.
    let source = unsafe { &mut *opaque.cast::<HttpStream>() };
    // SAFETY: FFmpeg guarantees buf is valid for buf_size bytes.
    let slice = unsafe { std::slice::from_raw_parts_mut(buf, buf_size as usize) };
    let result = if COMPLETE {
        source.read_sample(slice)
    } else {
        source.read(slice)
    };
    match result {
        Ok(0) => AVERROR_EOF,
        Ok(n) => n as c_int,
        Err(_) => -libc::EIO,
    }
}

unsafe extern "C" fn avio_seek(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
    if opaque.is_null() {
        return -1;
    }
    // SAFETY: opaque points to the live boxed HttpStream owned by AvSession.
    let source = unsafe { &mut *opaque.cast::<HttpStream>() };
    source.seek(offset, whence).unwrap_or(-1)
}

const AVERROR_EOF: c_int =
    -((b'E' as c_int) | ((b'O' as c_int) << 8) | ((b'F' as c_int) << 16) | ((b' ' as c_int) << 24));

fn read_c_error(buf: &[c_char]) -> String {
    // SAFETY: C shim writes a NUL-terminated ASCII/UTF-8 error string.
    let cstr = unsafe { CStr::from_ptr(buf.as_ptr()) };
    cstr.to_string_lossy().into_owned()
}

fn read_codec_name(buf: &[c_char; 32]) -> Option<String> {
    if buf[0] == 0 {
        return None;
    }
    // SAFETY: copy_codec_name always NUL-terminates buf.
    let s = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    (!s.is_empty()).then_some(s)
}

fn convert_info(raw: &RawStreamInfo) -> StreamInfo {
    StreamInfo {
        duration: raw.duration.max(0.0),
        has_audio: raw.has_audio != 0,
        width: raw.width.max(0) as u32,
        height: raw.height.max(0) as u32,
        hw_vaapi: raw.hw_vaapi != 0,
        video_codec: read_codec_name(&raw.video_codec),
        audio_codec: read_codec_name(&raw.audio_codec),
        audio_source_rate: (raw.audio_source_rate > 0).then_some(raw.audio_source_rate as u32),
        audio_channels: (raw.audio_channels > 0).then_some(raw.audio_channels as u32),
        audio_bit_depth: (raw.audio_bit_depth > 0).then_some(raw.audio_bit_depth as u32),
    }
}

rigili_macro::mod_prv!(audio, ffmpeg, stream, tempo, vk_video);

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use crate::{
    HdrCapabilities, TransferKind, VideoSize,
    playback::{
        AudioState, BufferedRange, Command, NativeSlot, PlaybackPhase, RenderBackend, RenderWake,
        STALL_THRESHOLD, StatusSlot, VideoFrame, WorkerSlots, lock,
    },
};

use self::{
    audio::{AUDIO_SAMPLE_RATE, AudioSink},
    ffmpeg::{
        AvSession, DemuxStep, PIX_VAAPI, RawVideoFrame, ReceiveStatus, TRC_HLG, TRC_PQ, VaapiDmabuf,
    },
    stream::{StreamKind, StreamSource},
    tempo::TempoStretcher,
    vk_video::VkVideoRenderer,
};

const MAX_READBACK_EDGE: u32 = 1280;
const STATUS_INTERVAL: Duration = Duration::from_millis(80);
const FORCE_PRESENT_INTERVAL: Duration = Duration::from_millis(50);
const AUDIO_SCRATCH_FRAMES: usize = 4096;
const AUDIO_PREROLL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum VideoFrameAction {
    Wait(Duration),
    Drop,
    Present,
}

fn video_frame_action(
    delta: f64,
    speed: f64,
    video_eof: bool,
    since_last_present: Duration,
) -> VideoFrameAction {
    let speed = speed.clamp(0.25, 4.0);
    if delta > 0.004 {
        let wait_secs = (delta / speed).clamp(0.001, 0.025);
        return VideoFrameAction::Wait(Duration::from_secs_f64(wait_secs));
    }
    let drop_behind = 0.08 * speed.max(1.0);
    if delta < -drop_behind && !video_eof && since_last_present < FORCE_PRESENT_INTERVAL {
        return VideoFrameAction::Drop;
    }
    VideoFrameAction::Present
}

struct WallClock {
    anchor_media: f64,
    anchor_at: Instant,
    speed: f64,
    playing: bool,
}

impl WallClock {
    fn new() -> Self {
        Self {
            anchor_media: 0.0,
            anchor_at: Instant::now(),
            speed: 1.0,
            playing: false,
        }
    }

    fn time(&self) -> f64 {
        if self.playing {
            (self.anchor_media + self.anchor_at.elapsed().as_secs_f64() * self.speed).max(0.0)
        } else {
            self.anchor_media.max(0.0)
        }
    }

    fn set(&mut self, media: f64, playing: bool, speed: f64) {
        self.anchor_media = media.max(0.0);
        self.anchor_at = Instant::now();
        self.playing = playing;
        self.speed = speed.clamp(0.25, 4.0);
    }

    fn set_playing(&mut self, playing: bool) {
        let now = self.time();
        self.set(now, playing, self.speed);
    }

    fn set_speed(&mut self, speed: f64) {
        let now = self.time();
        self.set(now, self.playing, speed);
    }
}

struct PendingVideo {
    frame: RawVideoFrame,
    vaapi: Option<VaapiDmabuf>,
}

struct EngineState {
    stream_id: u64,
    seek_id: u64,
    backend: RenderBackend,
    video_session: Option<AvSession>,
    audio_session: Option<AvSession>,
    video_eof: bool,
    audio_eof: bool,
    pending_video: Option<PendingVideo>,
    last_presented: Option<PendingVideo>,
    last_present_at: Instant,
    last_progress: Instant,
    audio_sink: Option<AudioSink>,
    stretcher: TempoStretcher,
    audio_scratch: Vec<f32>,
    stretch_out: Vec<f32>,
    vk_renderer: Option<VkVideoRenderer>,
    vk_failed: bool,
    native_enabled: bool,
    hdr_caps: HdrCapabilities,
    logged_hdr_mode: Option<(i32, bool)>,
    viewport: VideoSize,
    video_size: Option<VideoSize>,
    duration: f64,
    hwdec: Option<String>,
    audio_codec: Option<String>,
    audio_state: AudioState,
    paused: bool,
    volume: f64,
    muted: bool,
    speed: f64,
    last_published_clock_speed: f64,
    video_enabled: bool,
    rendering: bool,
    phase: PlaybackPhase,
    error: Option<String>,
    clock: WallClock,
    buffered_end: f64,
    last_video_pts: f64,
    last_audio_pts: f64,
    last_frame_rgba: Option<VideoFrame>,
    current_video_url: Option<String>,
    current_audio_url: Option<String>,
}

impl EngineState {
    fn new(backend: RenderBackend) -> Self {
        Self {
            stream_id: 0,
            seek_id: 0,
            backend,
            video_session: None,
            audio_session: None,
            video_eof: false,
            audio_eof: false,
            pending_video: None,
            last_presented: None,
            last_present_at: Instant::now() - FORCE_PRESENT_INTERVAL,
            last_progress: Instant::now(),
            audio_sink: None,
            stretcher: TempoStretcher::new(AUDIO_SAMPLE_RATE),
            audio_scratch: vec![0.0; AUDIO_SCRATCH_FRAMES * 2],
            stretch_out: vec![0.0; AUDIO_SCRATCH_FRAMES * 2],
            vk_renderer: None,
            vk_failed: false,
            native_enabled: false,
            hdr_caps: HdrCapabilities::default(),
            logged_hdr_mode: None,
            viewport: VideoSize::default(),
            video_size: None,
            duration: 0.0,
            hwdec: None,
            audio_codec: None,
            audio_state: AudioState::Absent,
            paused: false,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            last_published_clock_speed: 1.0,
            video_enabled: true,
            rendering: true,
            phase: PlaybackPhase::Idle,
            error: None,
            clock: WallClock::new(),
            buffered_end: 0.0,
            last_video_pts: 0.0,
            last_audio_pts: 0.0,
            last_frame_rgba: None,
            current_video_url: None,
            current_audio_url: None,
        }
    }

    fn ensure_audio_sink(&mut self) {
        if self.backend == RenderBackend::Software || self.audio_sink.is_some() {
            return;
        }
        if let Some(sink) = AudioSink::open() {
            sink.set_volume(self.volume);
            sink.set_muted(self.muted);
            sink.set_speed(self.speed);
            self.audio_sink = Some(sink);
        } else {
            self.fail_playback("无法打开音频输出设备，请检查系统声音设置");
        }
    }

    fn sync_native_state(&mut self, native: &NativeSlot) {
        let want_native = native.enabled() && self.backend == RenderBackend::GpuPreferred;
        if want_native != self.native_enabled {
            self.native_enabled = want_native;
            if !want_native && let Some(vk) = &mut self.vk_renderer {
                vk.release_resources();
            }
        }
    }

    fn ensure_vk_renderer(&mut self, native: &NativeSlot) -> bool {
        if self.backend == RenderBackend::Software || self.vk_failed {
            return false;
        }
        if self.vk_renderer.is_some() {
            return true;
        }
        match VkVideoRenderer::new() {
            Ok(vk) => {
                self.vk_renderer = Some(vk);
                true
            }
            Err(error) => {
                rigili_monitor::monitor!(
                    "player",
                    "Vulkan video presenter unavailable, falling back to CPU frames: {error}"
                );
                self.vk_failed = true;
                native.fail();
                false
            }
        }
    }

    fn audio_done(&self) -> bool {
        audio_is_done(
            self.has_audio(),
            self.audio_sink.is_some(),
            self.audio_eof,
            self.audio_sink
                .as_ref()
                .filter(|_| self.audio_eof)
                .map_or(0, AudioSink::buffered_frames),
        )
    }

    fn audio_clock(&self) -> Option<(f64, f64)> {
        if self.audio_state != AudioState::Ready || self.audio_done() {
            return None;
        }
        self.audio_sink.as_ref()?.clock()
    }

    fn playback_clock(&self) -> (f64, f64) {
        self.audio_clock()
            .unwrap_or_else(|| (self.clock.time(), self.speed))
    }

    fn master_clock(&self) -> f64 {
        self.playback_clock().0
    }

    fn has_audio(&self) -> bool {
        self.audio_session.is_some()
            || self
                .video_session
                .as_ref()
                .is_some_and(|s| s.info.has_audio)
    }

    fn unload(&mut self, frame_slot: &Mutex<Option<VideoFrame>>, status: &StatusSlot) {
        self.video_session = None;
        self.audio_session = None;
        self.pending_video = None;
        self.last_presented = None;
        self.video_eof = false;
        self.audio_eof = false;
        self.stretcher.reset();
        if let Some(sink) = &mut self.audio_sink {
            sink.flush();
        }
        if let Some(vk) = &mut self.vk_renderer {
            vk.release_resources();
        }
        self.video_size = None;
        self.duration = 0.0;
        self.buffered_end = 0.0;
        self.hwdec = None;
        self.audio_codec = None;
        self.audio_state = AudioState::Absent;
        self.last_video_pts = 0.0;
        self.last_audio_pts = 0.0;
        self.last_frame_rgba = None;
        self.logged_hdr_mode = None;
        self.current_video_url = None;
        self.current_audio_url = None;
        self.phase = PlaybackPhase::Idle;
        self.error = None;
        self.clock.set(0.0, false, self.speed);
        *lock(frame_slot) = None;
        self.publish_status(status);
    }

    fn media_position(&self) -> f64 {
        if self.audio_state == AudioState::Loading {
            self.clock.time()
        } else if self.video_enabled && self.video_session.is_some() && !self.video_eof {
            self.last_video_pts
        } else if self.has_audio() {
            self.last_audio_pts
        } else {
            self.master_clock()
        }
    }

    fn media_progress(&mut self, status: &StatusSlot) {
        if self.audio_state == AudioState::Loading {
            return;
        }
        let now = status.mark_progress(self.stream_id);
        if !self.paused
            && (self.phase == PlaybackPhase::Buffering
                || now.duration_since(self.last_progress) >= STALL_THRESHOLD)
        {
            self.clock.set(self.media_position(), true, self.speed);
            self.phase = PlaybackPhase::Playing;
        }
        self.last_progress = now;
    }

    fn fail_playback(&mut self, message: impl Into<String>) {
        self.phase = PlaybackPhase::Idle;
        self.error = Some(message.into());
        self.release_sessions(self.media_position());
    }

    fn fail_audio(&mut self, message: impl Into<String>) {
        self.fail_playback(message);
        self.audio_state = AudioState::Failed;
    }

    fn interrupted(&mut self, position: f64) {
        // An interrupted demuxer can retain a partial packet or a sticky AVIO error.
        // Keep the requested sources until the worker has applied the queued commands.
        self.phase = PlaybackPhase::Loading;
        self.release_sessions(position);
        self.stretcher.reset();
        self.buffered_end = position;
    }

    fn release_sessions(&mut self, position: f64) {
        self.clock.set(position, false, self.speed);
        self.audio_state = AudioState::Absent;
        self.audio_codec = None;
        if let Some(sink) = &mut self.audio_sink {
            sink.flush();
        }
        self.pending_video = None;
        self.last_presented = None;
        self.last_frame_rgba = None;
        self.video_session = None;
        self.audio_session = None;
    }

    fn begin_load(
        &mut self,
        stream_id: u64,
        video: String,
        audio: Option<String>,
        target_start: f64,
        paused: bool,
        slots: &WorkerSlots,
    ) {
        self.unload(&slots.frame, &slots.status);
        self.stream_id = stream_id;
        self.clock.set(target_start, false, self.speed);
        self.paused = paused;
        self.phase = PlaybackPhase::Loading;
        self.current_video_url = Some(video);
        self.current_audio_url = audio;
        self.publish_status(&slots.status);
    }

    fn open_streams(&mut self, slots: &WorkerSlots) {
        let Some(video) = self.current_video_url.as_deref() else {
            return;
        };
        let target_start = self.clock.time();
        let status = &slots.status;
        let want_hwdec = self.backend == RenderBackend::GpuPreferred;
        let (kind, video_threads) = match self.backend {
            RenderBackend::Software => (StreamKind::Preview, 1),
            RenderBackend::GpuPreferred => (StreamKind::Video, 2),
        };
        rigili_monitor::monitor!("player", "opening {kind:?} stream={}", self.stream_id);
        let video = StreamSource::start(video, kind, &slots.interrupt);
        let audio = self
            .current_audio_url
            .as_deref()
            .filter(|_| self.backend != RenderBackend::Software)
            .map(|url| StreamSource::start(url, StreamKind::Audio, &slots.interrupt));
        let want_embedded_audio = audio.is_none() && self.backend != RenderBackend::Software;

        let mut video_session = match AvSession::open(
            video,
            true,
            want_embedded_audio,
            want_hwdec,
            video_threads,
            AUDIO_SAMPLE_RATE,
            &slots.interrupt,
        ) {
            _ if slots.interrupt.pending() => return,
            Ok(session) => session,
            Err(error) => {
                self.fail_playback(format!("加载视频失败：{error}"));
                self.publish_status(status);
                return;
            }
        };

        let seek_failed = target_start > 0.05 && !video_session.seek(target_start);
        if slots.interrupt.pending() {
            return;
        }
        if seek_failed {
            self.fail_playback("无法定位到播放位置");
            self.publish_status(status);
            return;
        }

        self.duration = video_session.info.duration;
        self.video_size = (video_session.info.width > 0 && video_session.info.height > 0)
            .then(|| VideoSize::new(video_session.info.width, video_session.info.height));
        self.hwdec = video_session.info.hw_vaapi.then(|| "vaapi".to_owned());
        self.audio_codec = video_session.info.audio_codec.clone();
        let with_audio = audio.is_some() || video_session.info.has_audio;
        self.begin_playback(target_start, with_audio, status);
        if let Some(audio) = audio
            && !self.open_audio(audio, target_start, slots)
        {
            self.publish_status(status);
            return;
        }
        rigili_monitor::monitor!(
            "player",
            "opened video={}x{} codec={} hwdec={} audio={}",
            video_session.info.width,
            video_session.info.height,
            video_session.info.video_codec.as_deref().unwrap_or("none"),
            self.hwdec.as_deref().unwrap_or("sw"),
            self.audio_codec.as_deref().unwrap_or("none"),
        );
        self.video_session = Some(video_session);
        self.video_eof = false;
        self.last_video_pts = target_start;
        self.sync_native_state(&slots.native);
        self.seek_decode_preview(target_start, slots);
        self.last_progress = Instant::now();
        self.publish_status(status);
    }

    fn seek(&mut self, seconds: f64, slots: &WorkerSlots) {
        self.seek_id = self.seek_id.wrapping_add(1);
        let status = &slots.status;
        let clamped = if self.duration > 0.0 {
            seconds.clamp(0.0, self.duration)
        } else {
            seconds.max(0.0)
        };
        if self.video_session.is_none() {
            self.clock.set(clamped, false, self.speed);
            self.publish_status(status);
            return;
        }
        self.buffered_end = clamped;
        self.begin_playback(clamped, self.has_audio(), status);
        let video_failed = self
            .video_session
            .as_mut()
            .is_some_and(|video| !video.seek(clamped));
        let audio_failed = !video_failed
            && self
                .audio_session
                .as_mut()
                .is_some_and(|audio| !audio.seek(clamped));
        if slots.interrupt.pending() {
            self.interrupted(clamped);
            return;
        }
        if video_failed || audio_failed {
            if audio_failed {
                self.fail_audio("无法定位到音频播放位置");
            } else {
                self.fail_playback("无法定位到播放位置");
            }
            self.clock.set(clamped, false, self.speed);
            self.publish_status(status);
            return;
        }
        self.pending_video = None;
        self.last_presented = None;
        self.video_eof = false;
        self.last_video_pts = clamped;
        self.seek_decode_preview(clamped, slots);
        self.last_progress = status.mark_progress(self.stream_id);
        self.publish_status(status);
    }

    fn seek_decode_preview(&mut self, target: f64, slots: &WorkerSlots) {
        if !self.video_enabled || self.video_session.is_none() {
            return;
        }
        // Step forward from the nearest backward keyframe up to target so seek lands cleanly.
        let mut last_good: Option<PendingVideo> = None;
        for _ in 0..90 {
            let Some(frame) = self.decode_next_video_frame(&slots.status) else {
                break;
            };
            let pts = frame.frame.pts;
            last_good = Some(frame);
            if target <= 0.05 || (pts >= 0.0 && pts >= target - 0.04) {
                break;
            }
        }
        if self.video_session.is_some() {
            self.pending_video = last_good;
            if self.audio_state != AudioState::Loading {
                self.present_preview(slots);
            }
        }
    }

    fn present_preview(&mut self, slots: &WorkerSlots) {
        let Some(mut frame) = self.pending_video.take() else {
            return;
        };
        if frame.frame.pts >= 0.0 {
            self.last_video_pts = frame.frame.pts;
        }
        if self.present_frame(&mut frame, slots) {
            self.last_present_at = Instant::now();
        }
        self.last_presented = Some(frame);
    }

    fn begin_playback(&mut self, position: f64, with_audio: bool, status: &StatusSlot) {
        self.clock
            .set(position, !with_audio && !self.paused, self.speed);
        self.last_audio_pts = position;
        self.audio_eof = !with_audio;
        self.stretcher.reset();
        if let Some(sink) = &mut self.audio_sink {
            sink.flush();
        }
        if with_audio {
            self.audio_state = AudioState::Loading;
            self.phase = PlaybackPhase::Buffering;
            self.publish_status(status);
        } else {
            self.audio_state = AudioState::Absent;
            self.phase = PlaybackPhase::Playing;
        }
    }

    fn open_audio(&mut self, audio: StreamSource, position: f64, slots: &WorkerSlots) -> bool {
        rigili_monitor::monitor!("player", "opening audio decoder stream={}", self.stream_id);
        let mut session = match AvSession::open(
            audio,
            false,
            true,
            false,
            1,
            AUDIO_SAMPLE_RATE,
            &slots.interrupt,
        ) {
            _ if slots.interrupt.pending() => {
                self.interrupted(position);
                return false;
            }
            Ok(session) if session.info.has_audio => session,
            Ok(_) => {
                self.fail_audio("音频流中没有可用的音轨");
                return false;
            }
            Err(error) => {
                self.fail_audio(format!("加载音频失败：{error}"));
                return false;
            }
        };
        let seek_failed = position > 0.05 && !session.seek(position);
        if slots.interrupt.pending() {
            self.interrupted(position);
            return false;
        }
        if seek_failed {
            self.fail_audio("无法定位到音频播放位置");
            return false;
        }
        self.duration = self.duration.max(session.info.duration);
        self.audio_codec = session.info.audio_codec.clone();
        self.audio_session = Some(session);
        true
    }

    fn replace_audio(&mut self, audio_url: String, slots: &WorkerSlots) {
        if self.backend == RenderBackend::Software || self.video_session.is_none() {
            return;
        }
        let pos = self.master_clock();
        let audio = StreamSource::start(&audio_url, StreamKind::Audio, &slots.interrupt);
        self.current_audio_url = Some(audio_url);
        self.audio_codec = None;
        self.begin_playback(pos, true, &slots.status);
        self.audio_session = None;
        self.open_audio(audio, pos, slots);
        self.last_progress = Instant::now();
        self.publish_status(&slots.status);
    }

    fn finish_preroll(&mut self, slots: &WorkerSlots) {
        let Some(sink) = &mut self.audio_sink else {
            return;
        };
        if self.audio_eof && sink.buffered_frames() == 0 {
            self.fail_audio("音轨没有可播放的音频数据");
            return;
        }
        if !self.audio_eof && sink.can_accept() {
            if self.last_progress.elapsed() >= AUDIO_PREROLL_TIMEOUT {
                self.fail_audio("音频加载超时，请刷新重试");
            }
            return;
        }
        rigili_monitor::monitor!("player", "audio preroll ready stream={}", self.stream_id);
        self.audio_state = AudioState::Ready;
        self.phase = PlaybackPhase::Playing;
        self.last_progress = Instant::now();
        self.clock.set_playing(!self.paused);
        sink.set_active(!self.paused);
        if self.paused
            || (self.rendering
                && self
                    .pending_video
                    .as_ref()
                    .is_some_and(|v| v.frame.pts <= self.clock.time()))
        {
            self.present_preview(slots);
        }
        self.publish_status(&slots.status);
    }

    fn toggle_pause(&mut self, status: &StatusSlot) {
        self.paused = !self.paused;
        if self.audio_state != AudioState::Loading {
            self.last_progress = Instant::now();
            if self.phase == PlaybackPhase::Buffering {
                self.phase = PlaybackPhase::Playing;
            }
            let playing = !self.paused && self.phase == PlaybackPhase::Playing;
            self.clock.set_playing(playing);
            if let Some(sink) = &mut self.audio_sink {
                sink.set_active(playing && self.audio_state == AudioState::Ready);
            }
        }
        self.publish_status(status);
    }

    fn pump_audio(&mut self, status_slot: &StatusSlot) {
        if self.audio_eof || !self.has_audio() {
            return;
        }
        self.ensure_audio_sink();
        let Some(sink) = &self.audio_sink else {
            return;
        };
        if !sink.can_accept() {
            return;
        }

        let separate = self.audio_session.is_some();
        let mut saw_demux_eof = false;
        for _ in 0..8 {
            if self.audio_sink.as_ref().is_none_or(|s| !s.can_accept()) {
                break;
            }
            let (status, frames, pts) = if separate {
                match &mut self.audio_session {
                    Some(a) => a.receive_audio_f32(&mut self.audio_scratch),
                    None => break,
                }
            } else {
                match &mut self.video_session {
                    Some(v) => v.receive_audio_f32(&mut self.audio_scratch),
                    None => break,
                }
            };

            match status {
                ReceiveStatus::Frame if frames > 0 => {
                    self.media_progress(status_slot);
                    saw_demux_eof = false;
                    let skip = if self.audio_state == AudioState::Loading {
                        preroll_frames_to_skip(pts, self.clock.time(), frames)
                    } else {
                        0
                    };
                    if skip == frames {
                        continue;
                    }
                    let input = &self.audio_scratch[skip * 2..frames * 2];
                    let pts_opt =
                        (pts >= 0.0).then_some(pts + skip as f64 / f64::from(AUDIO_SAMPLE_RATE));
                    if let Some(p) = pts_opt {
                        self.last_audio_pts = p;
                    }
                    let pre_input_secs = self.stretcher.buffered_input_seconds();
                    self.stretcher.push(input);
                    let out_samples = self.stretcher.pop_into(&mut self.stretch_out);
                    if out_samples > 0
                        && let Some(sink) = &self.audio_sink
                    {
                        let adjusted_pts =
                            pts_opt.map(|p| (p - pre_input_secs).max(0.0)).or_else(|| {
                                (self.audio_state == AudioState::Loading).then(|| self.clock.time())
                            });
                        sink.push_samples(&self.stretch_out[..out_samples], adjusted_pts);
                    }
                }
                ReceiveStatus::Frame => {}
                ReceiveStatus::Again => {
                    let step = if separate {
                        match &mut self.audio_session {
                            Some(a) => a.step_demux(false, true),
                            None => break,
                        }
                    } else {
                        match &mut self.video_session {
                            Some(v) => v.step_demux(self.video_enabled, true),
                            None => break,
                        }
                    };
                    match step {
                        DemuxStep::Eof => {
                            if saw_demux_eof {
                                self.audio_eof = true;
                                break;
                            }
                            saw_demux_eof = true;
                            continue;
                        }
                        DemuxStep::Interrupted => {
                            self.interrupted(self.media_position());
                            break;
                        }
                        DemuxStep::Error => {
                            self.fail_audio("音频流中断，请刷新重试");
                            break;
                        }
                        _ => {}
                    }
                }
                ReceiveStatus::Eof => {
                    self.audio_eof = true;
                    break;
                }
                ReceiveStatus::Error => {
                    self.fail_audio("音频解码失败，请刷新重试");
                    break;
                }
            }
        }
    }

    fn decode_next_video_frame(&mut self, status_slot: &StatusSlot) -> Option<PendingVideo> {
        self.last_presented = None;
        let separate_audio = self.audio_session.is_some();
        let decode_embedded_audio = !separate_audio && self.backend != RenderBackend::Software;
        for _ in 0..64 {
            let session = self.video_session.as_mut()?;
            let (status, frame) = session.receive_video();
            match status {
                ReceiveStatus::Frame => {
                    self.media_progress(status_slot);
                    return Some(PendingVideo { frame, vaapi: None });
                }
                ReceiveStatus::Again => {
                    match session.step_demux(true, decode_embedded_audio) {
                        DemuxStep::Eof => {
                            // One more receive pass after EOF flush packet.
                            continue;
                        }
                        DemuxStep::Interrupted => {
                            self.interrupted(self.media_position());
                            return None;
                        }
                        DemuxStep::Error => {
                            self.fail_playback("视频流中断，请刷新重试");
                            return None;
                        }
                        _ => {}
                    }
                }
                ReceiveStatus::Eof => {
                    self.video_eof = true;
                    return None;
                }
                ReceiveStatus::Error => {
                    self.fail_playback("视频解码失败，请刷新重试");
                    return None;
                }
            }
        }
        None
    }

    fn pump_video(&mut self, slots: &WorkerSlots) -> Duration {
        let status = &slots.status;
        if self.audio_state == AudioState::Loading {
            return Duration::from_millis(1);
        }
        if self.paused || !self.video_enabled || self.video_session.is_none() {
            return Duration::from_millis(25);
        }

        if self.pending_video.is_none() && !self.video_eof {
            self.pending_video = self.decode_next_video_frame(status);
        }

        let audio = self.audio_clock();
        let (now, speed) = audio.unwrap_or_else(|| (self.clock.time(), self.speed));
        if audio.is_some() {
            self.clock.set(now, true, self.speed);
            if speed == 0. {
                return Duration::from_millis(5);
            }
        }

        let Some(pending) = self.pending_video.as_ref() else {
            if self.video_eof && self.audio_done() {
                self.phase = PlaybackPhase::Ended;
                self.paused = true;
                self.clock.set_playing(false);
                if let Some(sink) = &mut self.audio_sink {
                    sink.set_active(false);
                }
                self.publish_status(status);
            }
            return Duration::from_millis(16);
        };

        let pts = if pending.frame.pts >= 0.0 {
            pending.frame.pts
        } else {
            now
        };

        let delta = pts - now;
        match video_frame_action(delta, speed, self.video_eof, self.last_present_at.elapsed()) {
            VideoFrameAction::Wait(wait) => {
                if audio.is_none() {
                    self.last_progress = status.mark_progress(self.stream_id);
                }
                return wait;
            }
            VideoFrameAction::Drop => {
                let _ = self.pending_video.take();
                self.last_video_pts = pts;
                return Duration::ZERO;
            }
            VideoFrameAction::Present => {}
        }

        let mut frame = self.pending_video.take().expect("pending video");
        self.last_video_pts = pts;
        if self.rendering && self.present_frame(&mut frame, slots) {
            self.last_present_at = Instant::now();
        }
        self.last_presented = Some(frame);
        Duration::ZERO
    }

    fn redraw_last(&mut self, slots: &WorkerSlots) {
        if !self.rendering || self.audio_state == AudioState::Loading {
            return;
        }
        self.sync_native_state(&slots.native);
        if self.native_enabled {
            if let Some(mut frame) = self.last_presented.take() {
                self.present_frame(&mut frame, slots);
                self.last_presented = Some(frame);
            } else if let Some(mut frame) = self.pending_video.take() {
                self.present_frame(&mut frame, slots);
                self.pending_video = Some(frame);
            }
        } else if let Some(vf) = self.last_frame_rgba.clone() {
            slots.publish_readback(vf);
        }
    }

    fn present_frame(&mut self, pending: &mut PendingVideo, slots: &WorkerSlots) -> bool {
        let native = &slots.native;
        let vid_w = pending.frame.width.max(1) as u32;
        let vid_h = pending.frame.height.max(1) as u32;
        if self.video_size != Some(VideoSize::new(vid_w, vid_h)) {
            self.video_size = Some(VideoSize::new(vid_w, vid_h));
        }

        if self.native_enabled && self.ensure_vk_renderer(native) {
            if let Some(slot) = native.acquire() {
                // Defer vaSyncSurface + DMA-BUF export until a display slot is actually free so
                // dropped or display-rate-skipped frames never stall hardware decoding.
                if pending.frame.pix_fmt == PIX_VAAPI && pending.vaapi.is_none() {
                    pending.vaapi = self
                        .video_session
                        .as_mut()
                        .and_then(AvSession::export_vaapi_dmabuf);
                }
                let target_vp =
                    capped_video_output_size(self.viewport, VideoSize::new(vid_w, vid_h));
                let rendered = if let Some(vk) = &mut self.vk_renderer {
                    if let Some(vaapi) = &pending.vaapi {
                        vk.render_vaapi(slot, target_vp, &pending.frame, vaapi, self.hdr_caps)
                    } else {
                        vk.render_software(slot, target_vp, &pending.frame, self.hdr_caps)
                    }
                } else {
                    Err("missing Vulkan renderer".into())
                };
                match rendered {
                    Ok(native_frame) => {
                        let passthrough = native_frame.color.transfer != TransferKind::Sdr;
                        let mode_key = (pending.frame.color_trc, passthrough);
                        if self.logged_hdr_mode != Some(mode_key) {
                            self.logged_hdr_mode = Some(mode_key);
                            if pending.frame.color_trc == TRC_PQ
                                || pending.frame.color_trc == TRC_HLG
                            {
                                let label = if pending.frame.color_trc == TRC_PQ {
                                    "PQ"
                                } else {
                                    "HLG"
                                };
                                let mode = if passthrough {
                                    "10-bit passthrough"
                                } else {
                                    "SDR BT.2390 tonemap"
                                };
                                rigili_monitor::monitor!(
                                    "player",
                                    "hdr mode: {label} -> {mode} (max_cll={} max_fall={} mastering_max={})",
                                    pending.frame.max_cll,
                                    pending.frame.max_fall,
                                    pending.frame.mastering_max_nits
                                );
                            }
                        }
                        if self.last_frame_rgba.take().is_some() {
                            *lock(&slots.frame) = None;
                        }
                        return native.publish(native_frame);
                    }
                    Err(error) => {
                        rigili_monitor::monitor!(
                            "player",
                            "Vulkan video render failed, falling back to CPU frame: {error}"
                        );
                        self.vk_failed = true;
                        native.fail();
                    }
                }
            } else {
                return false;
            }
        }

        // Software readback path (hover preview or non-Wayland fallback).
        let (out_w, out_h) = readback_dimensions(VideoSize::new(vid_w, vid_h), self.viewport);
        let Some(data) = self
            .video_session
            .as_mut()
            .and_then(|session| session.video_to_rgba(out_w, out_h))
        else {
            return false;
        };
        let frame = VideoFrame {
            width: out_w,
            height: out_h,
            data,
        };
        self.last_frame_rgba = Some(frame.clone());
        slots.publish_readback(frame);
        true
    }

    fn publish_status(&mut self, status: &StatusSlot) {
        let watching = !self.paused
            && self.phase == PlaybackPhase::Playing
            && ((self.video_enabled && !self.video_eof)
                || (!self.audio_eof && self.audio_sink.is_some()));
        if watching && self.last_progress.elapsed() >= STALL_THRESHOLD {
            self.phase = PlaybackPhase::Buffering;
            self.clock.set(self.media_position(), false, self.speed);
        }
        let sampled_at = Instant::now();
        let (pos, clock_speed) = self.playback_clock();
        self.last_published_clock_speed = clock_speed;
        let buffered = if self.duration > 0.0
            && let Some(session) = self.video_session.as_ref()
        {
            let estimated = estimate_buffered_end(pos, self.duration, session.buffer_progress());
            self.buffered_end = estimated.max(self.buffered_end).max(pos).min(self.duration);
            vec![BufferedRange {
                start: pos,
                end: self.buffered_end,
            }]
        } else {
            Vec::new()
        };
        status.update(watching.then_some(self.last_progress), |s| {
            if s.stream_id != self.stream_id {
                return;
            }
            s.phase = self.phase;
            s.paused = self.paused;
            s.seek_id = self.seek_id;
            s.time_pos = pos;
            s.sampled_at = Some(sampled_at);
            s.duration = self.duration;
            s.volume = self.volume;
            s.muted = self.muted;
            s.speed = self.speed;
            s.clock_speed = clock_speed;
            s.buffered = buffered;
            s.hwdec = self.hwdec.clone();
            s.audio_codec = self.audio_codec.clone();
            s.audio_state = self.audio_state;
            s.video_size = self.video_size;
            s.error.clone_from(&self.error);
        });
    }
}

fn estimate_buffered_end(pos: f64, duration: f64, progress: stream::BufferProgress) -> f64 {
    if duration <= 0.0 {
        return pos.max(0.0);
    }
    let pos = pos.clamp(0.0, duration);
    if progress.eof {
        return duration;
    }
    if let Some(total_len) = progress.total_len
        && total_len > 0
    {
        let remaining_bytes = total_len.saturating_sub(progress.read_pos);
        let remaining_secs = (duration - pos).max(0.0);
        let fraction = if remaining_bytes > 0 {
            (progress.queued_bytes as f64 / remaining_bytes as f64).min(1.0)
        } else {
            1.0
        };
        return (pos + fraction * remaining_secs).min(duration);
    }
    let approx_ahead = progress.queued_bytes as f64 / (500.0 * 1024.0);
    (pos + approx_ahead).min(duration)
}

fn preroll_frames_to_skip(pts: f64, target: f64, frames: usize) -> usize {
    if pts < 0.0 || pts >= target {
        return 0;
    }
    (((target - pts) * f64::from(AUDIO_SAMPLE_RATE)).round() as usize).min(frames)
}

fn audio_is_done(has_audio: bool, has_sink: bool, audio_eof: bool, buffered_frames: usize) -> bool {
    !has_audio || !has_sink || (audio_eof && buffered_frames == 0)
}

fn capped_video_output_size(viewport: VideoSize, video: VideoSize) -> VideoSize {
    if viewport.width == 0 || viewport.height == 0 {
        return video;
    }
    if video.width == 0 || video.height == 0 {
        return viewport;
    }
    // Keep the viewport aspect ratio (so Wayland wp_viewport scales uniformly)
    // without allocating DMA-BUF pixels beyond the source video resolution.
    let scale = (viewport.width as f64 / video.width as f64)
        .min(viewport.height as f64 / video.height as f64);
    if scale <= 1.0 {
        return viewport;
    }
    let w = ((viewport.width as f64 / scale).round() as u32).max(2) & !1;
    let h = ((viewport.height as f64 / scale).round() as u32).max(2) & !1;
    VideoSize::new(w, h)
}

fn readback_dimensions(video: VideoSize, viewport: VideoSize) -> (u32, u32) {
    let max_w = if viewport.width > 0 {
        viewport.width.min(MAX_READBACK_EDGE)
    } else {
        video.width.min(MAX_READBACK_EDGE)
    };
    let max_h = if viewport.height > 0 {
        viewport.height.min(MAX_READBACK_EDGE)
    } else {
        video.height.min(MAX_READBACK_EDGE)
    };
    let scale = (max_w as f32 / video.width.max(1) as f32)
        .min(max_h as f32 / video.height.max(1) as f32)
        .min(1.0);
    let w = ((video.width as f32 * scale).round() as u32).max(2) & !1;
    let h = ((video.height as f32 * scale).round() as u32).max(2) & !1;
    (w, h)
}

pub(crate) fn run_engine_worker(
    receiver: mpsc::Receiver<Command>,
    backend: RenderBackend,
    wake: Arc<RenderWake>,
    slots: WorkerSlots,
) {
    let mut state = EngineState::new(backend);
    let mut last_status = Instant::now();
    let mut pending_seek = None;
    let mut pending_audio = None;

    loop {
        loop {
            let cmd = match receiver.try_recv() {
                Ok(cmd) => cmd,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => Command::Shutdown,
            };
            if cmd.interrupts_io() && !matches!(cmd, Command::Shutdown) {
                slots.interrupt.acknowledge();
            }
            match cmd {
                Command::Load {
                    stream_id,
                    video,
                    audio,
                    start,
                    paused,
                } => {
                    pending_seek = None;
                    pending_audio = None;
                    slots.native.start_stream_change();
                    if stream_id != slots.status.read().stream_id {
                        continue;
                    }
                    state.begin_load(stream_id, video, audio, start, paused, &slots);
                    last_status = Instant::now();
                }
                Command::TogglePause => state.toggle_pause(&slots.status),
                Command::ReplaceAudio { audio } => pending_audio = Some(audio),
                Command::Stop => {
                    pending_seek = None;
                    pending_audio = None;
                    slots.native.start_stream_change();
                    state.unload(&slots.frame, &slots.status);
                }
                Command::Seek(seconds) => {
                    pending_seek = Some(seconds);
                }
                Command::Restart => {
                    state.paused = false;
                    pending_seek = Some(0.0);
                }
                Command::SetVolume(volume) => {
                    state.volume = volume;
                    if let Some(sink) = &state.audio_sink {
                        sink.set_volume(volume);
                    }
                    state.publish_status(&slots.status);
                }
                Command::SetMute(muted) => {
                    state.muted = muted;
                    if let Some(sink) = &state.audio_sink {
                        sink.set_muted(muted);
                    }
                    state.publish_status(&slots.status);
                }
                Command::SetSpeed(speed) => {
                    state.speed = speed.clamp(0.25, 4.0);
                    state.stretcher.set_speed(state.speed);
                    state.clock.set_speed(state.speed);
                    if let Some(sink) = &state.audio_sink {
                        sink.set_speed(state.speed);
                    }
                    state.publish_status(&slots.status);
                }
                Command::SetVideoEnabled(enabled) => {
                    if state.video_enabled != enabled {
                        state.video_enabled = enabled;
                        state.last_progress = slots.status.mark_progress(state.stream_id);
                        if enabled {
                            let Some(video) = &mut state.video_session else {
                                continue;
                            };
                            if !video.resume_video() {
                                state.fail_playback("无法恢复视频解码器");
                                state.publish_status(&slots.status);
                                continue;
                            }
                            state.hwdec = video.info.hw_vaapi.then(|| "vaapi".to_owned());
                            if pending_seek.is_some() {
                                continue;
                            }
                            let pos = state.master_clock();
                            if let Some(v) = &mut state.video_session {
                                let _ = v.seek(pos);
                            }
                            if slots.interrupt.pending() {
                                state.interrupted(pos);
                                continue;
                            }
                            state.pending_video = None;
                            state.video_eof = false;
                            state.seek_decode_preview(pos, &slots);
                        } else {
                            state.pending_video = None;
                            state.last_presented = None;
                            state.last_frame_rgba = None;
                            *lock(&slots.frame) = None;
                            if state.audio_session.is_some()
                                && let Some(video) = &mut state.video_session
                            {
                                video.suspend_video();
                            }
                            if let Some(vk) = &mut state.vk_renderer {
                                vk.release_resources();
                            }
                        }
                    }
                }
                Command::SetRendering(enabled) => {
                    state.rendering = enabled;
                    if enabled && state.paused {
                        state.redraw_last(&slots);
                    }
                }
                Command::SetViewport(size) => {
                    state.viewport = size;
                    if state.paused && state.video_session.is_some() {
                        state.redraw_last(&slots);
                    }
                }
                Command::SetHdrCapabilities(caps) => {
                    if state.hdr_caps != caps {
                        state.hdr_caps = caps;
                        state.logged_hdr_mode = None;
                        if state.paused && state.video_session.is_some() {
                            state.redraw_last(&slots);
                        }
                    }
                }
                Command::Redraw => {
                    if state.paused {
                        state.redraw_last(&slots);
                    }
                }
                Command::Shutdown => {
                    state.unload(&slots.frame, &slots.status);
                    return;
                }
            }
        }
        if slots.interrupt.pending() {
            continue;
        }
        if let Some(seconds) = pending_seek.take() {
            state.seek(seconds, &slots);
            last_status = Instant::now();
        }
        if slots.interrupt.pending() {
            continue;
        }
        if let Some(audio) = pending_audio.take() {
            if state.phase == PlaybackPhase::Loading {
                state.current_audio_url = Some(audio);
            } else {
                state.replace_audio(audio, &slots);
            }
        }
        if slots.interrupt.pending() {
            continue;
        }
        if state.phase == PlaybackPhase::Loading {
            state.open_streams(&slots);
            last_status = Instant::now();
        }
        if slots.interrupt.pending() {
            continue;
        }

        state.sync_native_state(&slots.native);

        // Apply pause/seek commands queued during blocking reads before activating the sink.
        if state.audio_state == AudioState::Loading {
            state.finish_preroll(&slots);
        }
        if state.phase == PlaybackPhase::Idle
            || (state.paused && state.audio_state != AudioState::Loading)
        {
            if last_status.elapsed() >= STATUS_INTERVAL {
                state.publish_status(&slots.status);
                last_status = Instant::now();
            }
            wake.wait(Some(Duration::from_millis(80)));
            continue;
        }

        state.pump_audio(&slots.status);
        if slots.interrupt.pending() {
            continue;
        }
        let wait = state.pump_video(&slots);

        let clock_speed_changed =
            (state.playback_clock().1 - state.last_published_clock_speed).abs() > 1e-3;
        if state.error.is_some() || clock_speed_changed || last_status.elapsed() >= STATUS_INTERVAL
        {
            state.publish_status(&slots.status);
            last_status = Instant::now();
        }
        if !wait.is_zero() {
            wake.wait(Some(wait));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    use super::{
        AUDIO_PREROLL_TIMEOUT, AudioSink, AudioState, EngineState, FORCE_PRESENT_INTERVAL,
        PlaybackPhase, RenderBackend, VideoFrameAction, WorkerSlots, audio_is_done,
        capped_video_output_size, estimate_buffered_end, preroll_frames_to_skip,
        stream::BufferProgress, video_frame_action,
    };
    use crate::{HdrCapabilities, NATIVE_SLOTS, Player, TransferKind, VideoSize};

    #[test]
    fn publishes_one_discontinuity_per_seek_with_the_new_position() {
        let slots = WorkerSlots::default();
        let mut engine = EngineState::new(RenderBackend::Software);
        engine.seek(5., &slots);
        let first = slots.status.read();
        assert_eq!(first.time_pos, 5.);
        assert!(first.sampled_at.is_some());
        engine.publish_status(&slots.status);
        assert_eq!(slots.status.read().seek_id, first.seek_id);
        engine.seek(5.1, &slots);
        let second = slots.status.read();
        assert_ne!(second.seek_id, first.seek_id);
        assert_eq!(second.time_pos, 5.1);
        assert!(second.sampled_at >= first.sampled_at);
    }

    #[test]
    fn paused_software_redraw_shares_the_last_frame_and_releases_it_on_unload() {
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::Software);
        let data: std::sync::Arc<[u8]> = [10, 20, 30, 255].into();
        state.paused = true;
        state.last_frame_rgba = Some(super::VideoFrame {
            width: 1,
            height: 1,
            data: data.clone(),
        });
        state.redraw_last(&slots);
        assert!(
            super::lock(&slots.frame)
                .as_ref()
                .is_some_and(|frame| std::sync::Arc::ptr_eq(&frame.data, &data))
        );
        state.unload(&slots.frame, &slots.status);
        assert_eq!(std::sync::Arc::strong_count(&data), 1);
    }

    #[test]
    fn preroll_trims_only_samples_before_the_seek_target() {
        assert_eq!(preroll_frames_to_skip(0., 5., 1024), 1024);
        assert_eq!(preroll_frames_to_skip(4.99, 5., 1024), 480);
        assert_eq!(preroll_frames_to_skip(5., 5., 1024), 0);
        assert_eq!(preroll_frames_to_skip(5.01, 5., 1024), 0);
        assert_eq!(preroll_frames_to_skip(-1., 5., 1024), 0);
    }

    #[test]
    fn audio_preroll_needs_samples_even_when_the_codec_is_known() {
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_sink = Some(AudioSink::empty());
        state.audio_codec = Some("aac".into());
        state.begin_playback(12.5, true, &slots.status);
        state.media_progress(&slots.status);
        state.toggle_pause(&slots.status);
        state.toggle_pause(&slots.status);
        state.finish_preroll(&slots);
        let waiting = slots.status.read();
        assert_eq!(waiting.phase, PlaybackPhase::Buffering);
        assert_eq!(waiting.audio_state, AudioState::Loading);
        assert_eq!(waiting.time_pos, 12.5);
        assert!(!state.clock.playing);

        state
            .audio_sink
            .as_ref()
            .expect("sink")
            .push_samples(&[0.25; 16], Some(12.5));
        state.finish_preroll(&slots);
        assert_eq!(state.audio_state, AudioState::Loading);
        state.audio_eof = true;
        state.finish_preroll(&slots);
        let ready = slots.status.read();
        assert_eq!(ready.audio_state, AudioState::Ready);
        assert_eq!(ready.phase, PlaybackPhase::Playing);
        assert!(state.clock.playing);
    }

    #[test]
    fn empty_or_timed_out_audio_fails_at_the_requested_position() {
        for eof in [false, true] {
            let slots = WorkerSlots::default();
            let mut state = EngineState::new(RenderBackend::GpuPreferred);
            state.audio_sink = Some(AudioSink::empty());
            state.begin_playback(7.0, true, &slots.status);
            state.audio_eof = eof;
            if !eof {
                state.last_progress = Instant::now() - AUDIO_PREROLL_TIMEOUT;
            }
            state.finish_preroll(&slots);
            state.publish_status(&slots.status);
            let failed = slots.status.read();
            assert_eq!(failed.audio_state, AudioState::Failed);
            assert_eq!(failed.phase, PlaybackPhase::Idle);
            assert_eq!(failed.time_pos, 7.0);
            assert!(failed.error.is_some());
        }
    }

    #[test]
    fn high_speed_video_scales_drop_threshold_and_never_freezes() {
        // At 4x speed, -200ms media delta is only 50ms wall time and must still present.
        assert_eq!(
            video_frame_action(-0.20, 4.0, false, Duration::from_millis(10)),
            VideoFrameAction::Present
        );
        // Severely late frames (> 80ms wall time = 320ms media at 4x) drop while recent present exists.
        assert_eq!(
            video_frame_action(-0.40, 4.0, false, Duration::from_millis(10)),
            VideoFrameAction::Drop
        );
        // Once FORCE_PRESENT_INTERVAL elapses, force a present so fast-forward never freezes.
        assert_eq!(
            video_frame_action(-0.40, 4.0, false, FORCE_PRESENT_INTERVAL),
            VideoFrameAction::Present
        );
    }

    #[test]
    fn buffered_end_uses_real_stream_ratio_and_reaches_duration_on_eof() {
        let full = estimate_buffered_end(
            20.0,
            100.0,
            BufferProgress {
                read_pos: 20_000_000,
                queued_bytes: 5_000_000,
                total_len: Some(100_000_000),
                eof: true,
            },
        );
        assert_eq!(full, 100.0);

        let mid = estimate_buffered_end(
            20.0,
            100.0,
            BufferProgress {
                read_pos: 20_000_000,
                queued_bytes: 16_000_000,
                total_len: Some(100_000_000),
                eof: false,
            },
        );
        assert!((mid - 36.0).abs() < 1e-6);

        // Low-bitrate stream: 16 MiB out of 40 MiB over 120s is 48s ahead, not capped at 20s.
        let low_bitrate = estimate_buffered_end(
            0.0,
            120.0,
            BufferProgress {
                read_pos: 0,
                queued_bytes: 16_000_000,
                total_len: Some(40_000_000),
                eof: false,
            },
        );
        assert!((low_bitrate - 48.0).abs() < 1e-6);
    }

    #[test]
    fn audio_done_waits_for_eof_and_drained_ring() {
        assert!(audio_is_done(false, false, false, 0));
        assert!(audio_is_done(true, false, false, 0));
        assert!(!audio_is_done(true, true, false, 0));
        assert!(!audio_is_done(true, true, true, 512));
        assert!(audio_is_done(true, true, true, 0));
    }

    #[test]
    fn caps_video_dmabuf_to_source_resolution_while_preserving_viewport_aspect() {
        // 1080p video inside a 2200x1400 HiDPI viewport -> 1920x1222 (no upscale).
        assert_eq!(
            capped_video_output_size(VideoSize::new(2200, 1400), VideoSize::new(1920, 1080)),
            VideoSize::new(1920, 1222)
        );
        // 720p video inside 2200x1400 -> 1280x814 (saves ~66% VRAM).
        assert_eq!(
            capped_video_output_size(VideoSize::new(2200, 1400), VideoSize::new(1280, 720)),
            VideoSize::new(1280, 814)
        );
        // 4K video inside 2200x1400 -> stays at full 2200x1400 HiDPI viewport.
        assert_eq!(
            capped_video_output_size(VideoSize::new(2200, 1400), VideoSize::new(3840, 2160)),
            VideoSize::new(2200, 1400)
        );
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO and a Vulkan GPU with DMA-BUF"]
    fn paused_native_load_wakes_without_polling_and_exports_distinct_buffers() {
        let video = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let export_buffers = || {
            let player = Player::new();
            let (tx, rx) = std::sync::mpsc::channel();
            player.set_frame_wake(std::sync::Arc::new(move || {
                let _ = tx.send(());
            }));
            player.set_viewport(VideoSize::new(640, 360));
            player.set_native_output(true);
            player.switch_video(&video, None, 0.0, true);
            let mut buffers = Vec::new();
            for slot in 0..NATIVE_SLOTS {
                if slot > 0 {
                    player.redraw();
                }
                rx.recv_timeout(Duration::from_secs(6)).expect("frame wake");
                let frames = player.take_native_frames();
                assert_eq!(frames.len(), 1);
                assert_eq!(frames[0].slot as usize, slot);
                buffers.push(frames[0].buffer_id());
            }
            for &buffer in &buffers {
                player.native_frame_released(buffer);
            }
            buffers
        };
        let previous = export_buffers();
        let current = export_buffers();
        assert!(current.iter().all(|buffer| !previous.contains(buffer)));
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO, VA-API, and a Vulkan GPU with DMA-BUF"]
    fn plays_vaapi_native_dmabuf_on_vulkan() {
        let video = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let player = Player::new();
        player.set_viewport(VideoSize::new(640, 360));
        player.set_native_output(true);
        player.load(&video, None, None);

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut received = 0usize;
        while Instant::now() < deadline && received < 5 {
            assert!(
                !player.native_output_failed(),
                "native Vulkan output failed: {:?}",
                player.status().error
            );
            for frame in player.take_native_frames() {
                assert!(frame.width > 0 && frame.width <= 640);
                assert!(frame.height > 0 && frame.height <= 360);
                assert!(!frame.dmabuf.planes.is_empty());
                player.native_frame_released(frame.buffer_id());
                received += 1;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(received >= 5, "expected >= 5 native frames, got {received}");
        let status = player.status();
        assert_eq!(status.hwdec.as_deref(), Some("vaapi"));
        assert!(status.error.is_none(), "{:?}", status.error);

        // Verify paused resize + redraw repaints a native Vulkan DMA-BUF frame.
        player.toggle_pause();
        let pause_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < pause_deadline && !player.status().paused {
            thread::sleep(Duration::from_millis(15));
        }
        for frame in player.take_native_frames() {
            player.native_frame_released(frame.buffer_id());
        }
        player.set_viewport(VideoSize::new(240, 180));
        let redraw_deadline = Instant::now() + Duration::from_secs(2);
        let mut resized = false;
        while Instant::now() < redraw_deadline && !resized {
            for frame in player.take_native_frames() {
                if frame.width == 240 && frame.height == 180 {
                    resized = true;
                }
                player.native_frame_released(frame.buffer_id());
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(resized, "expected resized 240x180 frame while paused");
        assert!(!player.native_output_failed());
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_HDR_VIDEO, VA-API 10-bit P010, and Vulkan 10-bit DMA-BUF"]
    fn plays_vaapi_hdr10_passthrough_and_sdr_tonemap() {
        let video = std::env::var("RIGILI_TEST_HDR_VIDEO").expect("RIGILI_TEST_HDR_VIDEO");
        let player = Player::new();
        player.set_viewport(VideoSize::new(320, 180));
        player.set_native_output(true);
        player.set_hdr_capabilities(HdrCapabilities {
            pq: true,
            hlg: true,
            ab30: true,
            ar30: true,
        });
        player.load(&video, None, None);

        let ab30 = u32::from_le_bytes(*b"AB30");
        let ar30 = u32::from_le_bytes(*b"AR30");
        let ar24 = u32::from_le_bytes(*b"AR24");

        let deadline = Instant::now() + Duration::from_secs(6);
        let mut hdr_frame = None;
        while Instant::now() < deadline && hdr_frame.is_none() {
            assert!(
                !player.native_output_failed(),
                "native Vulkan HDR10 failed: {:?}",
                player.status().error
            );
            for frame in player.take_native_frames() {
                let info = (frame.dmabuf.fourcc, frame.color);
                player.native_frame_released(frame.buffer_id());
                hdr_frame = Some(info);
            }
            thread::sleep(Duration::from_millis(15));
        }
        let (fourcc, color) = hdr_frame.expect("expected at least one HDR10 frame");
        assert!(
            fourcc == ab30 || fourcc == ar30,
            "unexpected HDR fourcc {fourcc:#x}"
        );
        assert_eq!(color.transfer, TransferKind::Pq);
        assert_eq!(color.max_cll, 1000);
        assert_eq!(color.max_fall, 400);
        assert_eq!(color.mastering_max_nits, 1000);

        player.set_hdr_capabilities(HdrCapabilities::default());
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut sdr_fallback = false;
        while Instant::now() < deadline && !sdr_fallback {
            for frame in player.take_native_frames() {
                if frame.dmabuf.fourcc == ar24 && frame.color.transfer == TransferKind::Sdr {
                    sdr_fallback = true;
                }
                player.native_frame_released(frame.buffer_id());
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            sdr_fallback,
            "expected fallback to AR24 SDR tonemapped frame"
        );
        assert!(!player.native_output_failed());
    }
}

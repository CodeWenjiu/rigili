use std::{
    ffi::c_int,
    ops::ControlFlow,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use crate::{
    VideoSize,
    mpv::{Mpv, MpvError, RenderWake, Renderer, event},
};

use super::{
    handle::{Command, NativeSlot, RenderBackend},
    overlay::OsdSlot,
    status::{PlaybackPhase, PlayerStatus, StatusSlot, VideoFrame},
    sync::{lock, mutate_status},
};
use crate::native::NativeFrame;

const EVENT_NONE: c_int = 0;
const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_LOG_MESSAGE: c_int = 2;
const MPV_EVENT_COMMAND_REPLY: c_int = 5;
const MPV_EVENT_START_FILE: c_int = 6;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_VIDEO_RECONFIG: c_int = 17;

const MPV_RENDER_UPDATE_FRAME: u64 = 1;
const AUDIO_ADD_TAG: u64 = 1 << 63;
const SPEED_TAG: u64 = 1 << 62;
const HOLD_SYNC_RESTORE: Duration = Duration::from_secs(1);
const SPEED_SYNC_RESTORE: Duration = Duration::from_millis(250);
const SPEED_SWITCH_SETTLE: Duration = Duration::from_millis(100);
const DELAY_RAMP_TICK: Duration = Duration::from_millis(50);
const DELAY_RAMP_RATE: f64 = 0.25;
const DELAY_RAMP_MIN: Duration = Duration::from_millis(500);
const DELAY_RAMP_MAX: Duration = Duration::from_secs(6);
const TIMER_WAIT: Duration = Duration::from_millis(10);
const GENERATION_MASK: u64 = !AUDIO_ADD_TAG;

const STATUS_INTERVAL: Duration = Duration::from_millis(100);
const MONITOR_INTERVAL: Duration = Duration::from_secs(1);
const AUDIO_ADD_TIMEOUT: Duration = Duration::from_secs(5);
const LOADING_WAIT: Duration = Duration::from_millis(10);
const IDLE_WAIT: Duration = Duration::from_millis(100);

// Readback copies and uploads every output pixel, so cap the software path
// before it reaches the renderer.
const MAX_OUTPUT_EDGE: u32 = 2560;

const PLAYBACK_CACHE: &[(&str, &str)] = &[
    ("cache-secs", "15"),
    ("demuxer-max-bytes", "20MiB"),
    ("demuxer-max-back-bytes", "4MiB"),
    ("vd-lavc-threads", "2"),
];

const PREVIEW_CACHE: &[(&str, &str)] = &[
    ("cache-secs", "3"),
    ("demuxer-max-bytes", "2MiB"),
    ("demuxer-max-back-bytes", "1MiB"),
    ("vd-lavc-threads", "1"),
    ("aid", "no"),
    ("ao", "null"),
];

pub(crate) struct WorkerSlots {
    pub(crate) frame: Arc<Mutex<Option<VideoFrame>>>,
    pub(crate) status: Arc<StatusSlot>,
    pub(crate) native: Arc<NativeSlot>,
    pub(crate) osd: Arc<OsdSlot>,
}

pub(super) fn run_worker(
    receiver: mpsc::Receiver<Command>,
    backend: RenderBackend,
    wake: Arc<RenderWake>,
    slots: WorkerSlots,
    fonts: Option<PathBuf>,
) {
    let WorkerSlots {
        frame: frame_slot,
        status,
        native,
        osd,
    } = slots;
    let mpv = match Mpv::new(
        match backend {
            RenderBackend::GpuPreferred => PLAYBACK_CACHE,
            RenderBackend::Software => PREVIEW_CACHE,
        },
        fonts.as_deref(),
    ) {
        Ok(mpv) => mpv,
        Err(error) => {
            rigili_monitor::monitor!("player", "mpv initialization failed: {error}");
            eprintln!("rigili: 无法初始化 libmpv：{error}");
            mutate_status(&status, |status| {
                status.error = Some(format!("无法初始化 libmpv：{error}"));
            });
            return;
        }
    };
    let render = match backend {
        RenderBackend::GpuPreferred => Renderer::new(&mpv, wake.clone()),
        RenderBackend::Software => Renderer::new_software(&mpv, wake.clone()),
    };
    let mut render = match render {
        Ok(render) => render,
        Err(error) => {
            rigili_monitor::monitor!("player", "renderer initialization failed: {error}");
            eprintln!("rigili: 无法初始化视频渲染器：{error}");
            mutate_status(&status, |status| {
                status.error = Some(format!("无法初始化视频渲染器：{error}"));
            });
            return;
        }
    };

    let mut state = State::default();
    let mut last_status = Instant::now();
    let mut last_render_disabled = false;

    loop {
        loop {
            match receiver.try_recv() {
                Ok(command) => {
                    if state.apply(command, &mpv, &frame_slot, &status).is_break() {
                        return;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }

        if let Some(overlay) = osd.take() {
            if let Err(error) = mpv.set_osd_overlay(overlay.as_ref()) {
                rigili_monitor::monitor!("mpv", "cannot update the OSD overlay: {error}");
            }
            state.needs_redraw = true;
        }

        state.restore_sync_when_due(&mpv);
        state.apply_pending_speed(&mpv, &status);
        state.apply_delay_ramp(&mpv);

        let release_textures = state.render_disabled || state.stopped;
        if release_textures != last_render_disabled {
            last_render_disabled = release_textures;
            if release_textures {
                render.release_textures();
            }
        }

        loop {
            let event = mpv.wait_event(0.0);
            if event.event_id == EVENT_NONE {
                break;
            }
            match event.event_id {
                MPV_EVENT_SHUTDOWN => return,
                MPV_EVENT_LOG_MESSAGE => {
                    if let Some(message) = event::log_message(&event) {
                        rigili_monitor::monitor!(
                            "mpv",
                            "[{}:{}] {}",
                            message.prefix,
                            message.level,
                            message.text
                        );
                    }
                }
                MPV_EVENT_START_FILE => {
                    state.current_entry = event::start_file_entry(&event);
                    rigili_monitor::monitor!("mpv", "start file ({:?})", state.current_entry);
                    // Attach the audio as soon as the new entry exists, before
                    // its video has finished loading, so both demuxers share the
                    // network latency instead of running one after the other.
                    if let Some(audio) = state.pending_audio.take() {
                        state.request_audio(&mpv, audio);
                    }
                }
                MPV_EVENT_COMMAND_REPLY => {
                    if event.reply_userdata & AUDIO_ADD_TAG != 0
                        && event.reply_userdata & GENERATION_MASK == state.generation
                    {
                        let elapsed = state
                            .audio_requested
                            .take()
                            .map(|started| started.elapsed());
                        if event.error < 0 {
                            let error = MpvError::from_code(event.error);
                            rigili_monitor::monitor!(
                                "mpv",
                                "audio-add failed after {elapsed:?}: {error}"
                            );
                        } else {
                            rigili_monitor::monitor!("mpv", "audio added after {elapsed:?}");
                        }
                    }
                }
                MPV_EVENT_VIDEO_RECONFIG => {
                    state.needs_redraw = true;
                    if !state.first_frame_logged {
                        rigili_monitor::monitor!(
                            "mpv",
                            "video reconfigured after {:?}: size={:?}",
                            state.first_frame_at.map(|started| started.elapsed()),
                            mpv.video_size()
                        );
                    }
                }
                MPV_EVENT_FILE_LOADED => {
                    state.loading = false;
                    rigili_monitor::monitor!(
                        "mpv",
                        "file loaded after {:?}: size={:?} format={} hwdec={}",
                        state.load_started.map(|started| started.elapsed()),
                        mpv.video_size(),
                        mpv.get_property_string(c"video-format")
                            .unwrap_or_else(|| "none".to_owned()),
                        mpv.get_property_string(c"hwdec-current")
                            .unwrap_or_else(|| "none".to_owned())
                    );
                    state.load_started = None;
                    let _ = mpv.set_property_flag("pause", state.pending_pause);
                    if let Some(seek) = state.pending_seek.take() {
                        let target = format!("{seek:.3}");
                        if let Err(error) = mpv.command(&["seek", &target, "absolute+exact"]) {
                            mutate_status(&status, |status| {
                                status.error = Some(error.to_string());
                            });
                        }
                    }
                    state.needs_redraw = true;
                }
                MPV_EVENT_END_FILE => {
                    if state.current_entry.is_some()
                        && state.current_entry == event::end_file_entry(&event)
                    {
                        state.current_entry = None;
                        state.restore_playback_sync(&mpv);
                        state.loading = false;
                        state.load_started = None;
                        state.cancel_audio(&mpv);
                        state.first_frame_at = None;
                        state.native_frame = false;
                        let error = event::end_file_error(&event);
                        if error < 0 {
                            state.pending_audio.take();
                            state.pending_seek = None;
                            rigili_monitor::monitor!(
                                "mpv",
                                "end file: reason={}, error={}",
                                event::end_file_reason(&event),
                                MpvError::from_code(error)
                            );
                            mutate_status(&status, |status| {
                                status.error = Some(MpvError::from_code(error).to_string());
                            });
                        } else {
                            rigili_monitor::monitor!(
                                "mpv",
                                "end file: reason={}, error=ok",
                                event::end_file_reason(&event)
                            );
                        }
                    } else {
                        rigili_monitor::monitor!(
                            "mpv",
                            "end file: reason={}, replaced",
                            event::end_file_reason(&event)
                        );
                    }
                }
                _ => {}
            }
        }

        let update = render.update();
        if !state.stopped
            && !state.render_disabled
            && (state.needs_redraw || update & MPV_RENDER_UPDATE_FRAME != 0)
            && ready_to_render(state.has_frame || state.native_frame, || {
                let info = render.next_frame_info();
                (info.present, info.redraw)
            })
        {
            let render_started = Instant::now();
            if native.enabled() {
                if let Some(size) = state.output_size(&mpv, None, true) {
                    if let Some(slot) = native.acquire() {
                        match state.render_native(&mut render, &native, slot, size) {
                            Ok(()) => state.native_frame = true,
                            Err(error) => {
                                eprintln!(
                                    "direct GPU output failed, falling back to readback: {error}"
                                );
                                native.fail();
                                state.has_frame = false;
                                state.needs_redraw = true;
                                push_frame(&mut state, &mpv, &mut render, &frame_slot);
                            }
                        }
                    }
                } else {
                    state.needs_redraw = true;
                }
            } else {
                push_frame(&mut state, &mpv, &mut render, &frame_slot);
            }
            state.log_first_frame(&mpv, render_started.elapsed());
        }

        if !state.stopped && last_status.elapsed() >= STATUS_INTERVAL {
            if state
                .audio_requested
                .is_some_and(|started| started.elapsed() >= AUDIO_ADD_TIMEOUT)
            {
                mpv.abort_async_command(AUDIO_ADD_TAG | state.generation);
                state.audio_requested = None;
                state.generation = state.generation.wrapping_add(1);
                rigili_monitor::monitor!(
                    "mpv",
                    "audio-add timed out and was aborted after {AUDIO_ADD_TIMEOUT:?}"
                );
            }
            update_status(&mpv, &status, state.loading);
            last_status = Instant::now();
            if rigili_monitor::enabled() {
                state.monitor(&mpv, &status);
            }
        }

        wake.wait(state.wait_interval());
    }
}

#[derive(Default)]
struct State {
    viewport: VideoSize,
    pending_audio: Option<String>,
    pending_seek: Option<f64>,
    pending_pause: bool,
    buffer: Vec<u8>,
    needs_redraw: bool,
    stopped: bool,
    loading: bool,
    has_frame: bool,
    load_started: Option<Instant>,
    last_phase: PlaybackPhase,
    last_monitor: Option<Instant>,
    generation: u64,
    audio_requested: Option<Instant>,
    current_entry: Option<i64>,
    first_frame_at: Option<Instant>,
    first_frame_logged: bool,
    native_frame: bool,
    render_disabled: bool,
    hold_desync: bool,
    sync_restore_at: Option<Instant>,
    pending_speed: Option<(f64, Instant)>,
    delay_ramp: Option<DelayRamp>,
    delay_ramp_idle: bool,
}

struct DelayRamp {
    from: f64,
    sent: f64,
    elapsed: Duration,
    duration: Duration,
    last_tick: Instant,
    last_sent: Instant,
}

impl State {
    fn apply(
        &mut self,
        command: Command,
        mpv: &Mpv,
        frame_slot: &Mutex<Option<VideoFrame>>,
        status: &StatusSlot,
    ) -> ControlFlow<()> {
        match command {
            Command::Load {
                video,
                audio,
                start,
                paused,
            } => {
                self.stopped = false;
                let switching = start.is_some();
                self.restore_playback_sync(mpv);
                rigili_monitor::monitor!(
                    "mpv",
                    "load {} (audio: {}, start: {start:?}, paused: {paused})",
                    rigili_monitor::host(&video),
                    audio.as_deref().map(rigili_monitor::host).unwrap_or("none")
                );
                self.load_started = Some(Instant::now());
                self.first_frame_at = Some(Instant::now());
                self.first_frame_logged = false;
                self.native_frame = false;
                self.last_monitor = None;
                self.current_entry = None;
                self.cancel_audio(mpv);
                self.pending_audio = audio;
                self.pending_seek = start;
                self.pending_pause = paused;
                self.loading = true;
                self.has_frame = false;
                mutate_status(status, |status| {
                    status.phase = PlaybackPhase::Loading;
                    if !switching {
                        status.time_pos = 0.0;
                        status.duration = 0.0;
                        status.buffered.clear();
                    }
                    status.error = None;
                });
                lock(frame_slot).take();
                let _ = mpv.set_osd_overlay(None);

                if let Err(error) = mpv.command(&["loadfile", video.as_str(), "replace"]) {
                    rigili_monitor::monitor!("mpv", "loadfile failed: {error}");
                    self.loading = false;
                    self.load_started = None;
                    self.pending_audio.take();
                    self.pending_seek = None;
                    self.pending_pause = false;
                    mutate_status(status, |status| {
                        status.phase = PlaybackPhase::Idle;
                        status.error = Some(error.to_string());
                    });
                    return ControlFlow::Continue(());
                }
                self.needs_redraw = true;
            }
            Command::ReplaceAudio { audio } => {
                self.restore_playback_sync(mpv);
                self.cancel_audio(mpv);
                if self.current_entry.is_some() {
                    if let Err(error) = mpv.command(&["audio-remove"]) {
                        rigili_monitor::monitor!("mpv", "audio-remove failed: {error}");
                    }
                    self.request_audio(mpv, audio);
                } else {
                    self.pending_audio = Some(audio);
                }
            }
            Command::ClearAudio => {
                self.restore_playback_sync(mpv);
                self.cancel_audio(mpv);
                self.pending_audio = None;
                if self.current_entry.is_some()
                    && let Err(error) = mpv.command(&["audio-remove"])
                {
                    rigili_monitor::monitor!("mpv", "audio-remove failed: {error}");
                }
            }
            Command::TogglePause => {
                let paused = mpv.get_property_flag(c"pause").unwrap_or(false);
                if let Err(error) = mpv.set_property_flag("pause", !paused) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                } else {
                    if self.loading {
                        self.pending_pause = !paused;
                    }
                    // The periodic snapshot can be a tick old; publish the
                    // position the pause landed on so nobody sees a stale time.
                    let position = mpv.get_property_double(c"time-pos");
                    mutate_status(status, |status| {
                        status.paused = !paused;
                        if let Some(position) = position {
                            status.time_pos = position;
                        }
                    });
                }
            }
            Command::Stop => {
                self.restore_playback_sync(mpv);
                self.cancel_audio(mpv);
                let _ = mpv.set_osd_overlay(None);
                self.pending_audio.take();
                self.pending_seek = None;
                self.pending_pause = false;
                self.loading = false;
                self.load_started = None;
                self.first_frame_at = None;
                self.first_frame_logged = false;
                self.current_entry = None;
                self.has_frame = false;
                self.native_frame = false;
                self.needs_redraw = false;
                self.buffer = Vec::new();
                lock(frame_slot).take();
                let stopped = mpv.command(&["stop"]);
                self.stopped = stopped.is_ok();
                mutate_status(status, |status| {
                    status.phase = PlaybackPhase::Idle;
                    status.paused = false;
                    status.time_pos = 0.0;
                    status.duration = 0.0;
                    status.buffered.clear();
                    status.video_size = None;
                    status.hwdec = None;
                    status.audio_codec = None;
                    status.error = stopped.err().map(|error| error.to_string());
                });
            }
            Command::Seek(seconds) => {
                self.cancel_delay_ramp(mpv);
                let target = format!("{seconds:.3}");
                if let Err(error) = mpv.command(&["seek", &target, "absolute+exact"]) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                }
            }
            Command::Restart => {
                self.restore_playback_sync(mpv);
                let restarted = mpv
                    .command(&["seek", "0.000", "absolute+exact"])
                    .and_then(|()| mpv.set_property_flag("pause", false));
                match restarted {
                    Ok(()) => {
                        if self.loading {
                            self.pending_pause = false;
                        }
                        mutate_status(status, |status| {
                            status.paused = false;
                            status.time_pos = 0.0;
                        });
                    }
                    Err(error) => mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    }),
                }
            }
            Command::SetVolume(volume) => {
                if let Err(error) = mpv.set_property_double("volume", volume) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                } else {
                    mutate_status(status, |status| status.volume = volume);
                }
            }
            Command::SetMute(muted) => {
                if let Err(error) = mpv.set_property_flag("mute", muted) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                } else {
                    mutate_status(status, |status| status.muted = muted);
                }
            }
            Command::SetSpeed(speed) => {
                self.pending_speed = None;
                self.cancel_delay_ramp(mpv);
                if self.hold_desync || self.sync_restore_at.is_some() {
                    if self.hold_desync {
                        self.schedule_sync_restore(HOLD_SYNC_RESTORE);
                    }
                    if let Err(error) = mpv.set_property_double_async("speed", speed, SPEED_TAG) {
                        mutate_status(status, |status| {
                            status.error = Some(error.to_string());
                        });
                        return ControlFlow::Continue(());
                    }
                    mutate_status(status, |status| status.speed = speed);
                    return ControlFlow::Continue(());
                }
                if let Err(error) = mpv.set_property_double_async("speed", speed, SPEED_TAG) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                } else {
                    mutate_status(status, |status| status.speed = speed);
                }
            }
            Command::SetSpeedSmooth(speed) => {
                self.enter_hold_sync(mpv);
                self.pending_speed = Some((speed, Instant::now() + SPEED_SWITCH_SETTLE));
            }
            Command::SetHoldSpeed(speed) => {
                self.pending_speed = None;
                self.enter_hold_sync(mpv);
                if let Err(error) = mpv.set_property_double_async("speed", speed, SPEED_TAG) {
                    mutate_status(status, |status| {
                        status.error = Some(error.to_string());
                    });
                    return ControlFlow::Continue(());
                }
                mutate_status(status, |status| status.speed = speed);
            }
            Command::SetHoldMode(enabled) => {
                if enabled {
                    self.pending_speed = None;
                    self.enter_hold_sync(mpv);
                } else if self.hold_desync {
                    self.schedule_sync_restore(SPEED_SYNC_RESTORE);
                }
            }
            Command::SetVideoEnabled(enabled) => {
                let value = if enabled { "auto" } else { "no" };
                if let Err(error) = mpv.command(&["set", "vid", value]) {
                    rigili_monitor::monitor!("mpv", "cannot set vid={value}: {error}");
                }
            }
            Command::SetRendering(enabled) => {
                self.render_disabled = !enabled;
                self.needs_redraw = true;
                if !enabled {
                    self.buffer = Vec::new();
                    lock(frame_slot).take();
                }
            }
            Command::SetViewport(size) => {
                if self.viewport != size {
                    self.viewport = size;
                    self.needs_redraw = true;
                }
            }
            Command::Redraw => self.needs_redraw = true,
            Command::Shutdown => return ControlFlow::Break(()),
        }

        ControlFlow::Continue(())
    }

    fn request_audio(&mut self, mpv: &Mpv, audio: String) {
        let host = rigili_monitor::host(&audio);
        match mpv.command_async(
            &["audio-add", audio.as_str(), "select"],
            AUDIO_ADD_TAG | self.generation,
        ) {
            Ok(()) => {
                self.audio_requested = Some(Instant::now());
                rigili_monitor::monitor!("mpv", "audio-add issued host={host}");
            }
            Err(error) => {
                rigili_monitor::monitor!("mpv", "audio-add failed for host={host}: {error}");
            }
        }
    }

    fn enter_hold_sync(&mut self, mpv: &Mpv) {
        self.sync_restore_at = None;
        if self.hold_desync {
            return;
        }
        if let Err(error) = mpv.set_property_string_async("video-sync", "desync", SPEED_TAG) {
            rigili_monitor::monitor!("mpv", "cannot set video-sync=desync: {error}");
        }
        self.hold_desync = true;
        self.cancel_delay_ramp(mpv);
    }

    fn schedule_sync_restore(&mut self, delay: Duration) {
        self.hold_desync = false;
        self.sync_restore_at = Some(Instant::now() + delay);
    }

    fn restore_sync_when_due(&mut self, mpv: &Mpv) {
        let Some(deadline) = self.sync_restore_at else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        self.sync_restore_at = None;
        let delay = match (
            mpv.get_property_double(c"time-pos"),
            mpv.get_property_double(c"audio-pts"),
        ) {
            (Some(pos), Some(audio)) if pos.is_finite() && audio.is_finite() => {
                (pos - audio).clamp(-5.0, 5.0)
            }
            _ => 0.0,
        };
        if let Err(error) = mpv.set_property_double_async("audio-delay", delay, SPEED_TAG) {
            rigili_monitor::monitor!("mpv", "cannot compensate audio delay: {error}");
        }
        if let Err(error) = mpv.set_property_string_async("video-sync", "audio", SPEED_TAG) {
            rigili_monitor::monitor!("mpv", "cannot restore video-sync: {error}");
        }
        rigili_monitor::monitor!("mpv", "sync restored, audio-delay={delay:.3}");
        self.start_delay_ramp(delay);
    }

    fn start_delay_ramp(&mut self, delay: f64) {
        if delay.abs() < 0.01 {
            return;
        }
        let seconds = (delay.abs() / DELAY_RAMP_RATE)
            .clamp(DELAY_RAMP_MIN.as_secs_f64(), DELAY_RAMP_MAX.as_secs_f64());
        let now = Instant::now();
        self.delay_ramp = Some(DelayRamp {
            from: delay,
            sent: delay,
            elapsed: Duration::ZERO,
            duration: Duration::from_secs_f64(seconds),
            last_tick: now,
            last_sent: now,
        });
        self.delay_ramp_idle = false;
    }

    fn cancel_delay_ramp(&mut self, mpv: &Mpv) {
        if self.delay_ramp.take().is_some() {
            self.delay_ramp_idle = false;
            let _ = mpv.set_property_double_async("audio-delay", 0.0, SPEED_TAG);
        }
    }

    fn apply_delay_ramp(&mut self, mpv: &Mpv) {
        let Some(ramp) = self.delay_ramp.as_mut() else {
            return;
        };
        let now = Instant::now();
        let tick = now.saturating_duration_since(ramp.last_tick);
        ramp.last_tick = now;
        if self.loading
            || mpv.get_property_flag(c"pause").unwrap_or(false)
            || mpv.get_property_flag(c"paused-for-cache").unwrap_or(false)
        {
            self.delay_ramp_idle = true;
            return;
        }
        self.delay_ramp_idle = false;
        ramp.elapsed += tick;
        let done = ramp.elapsed >= ramp.duration;
        if !done && now.saturating_duration_since(ramp.last_sent) < DELAY_RAMP_TICK {
            return;
        }
        ramp.last_sent = now;
        let ratio = (ramp.elapsed.as_secs_f64() / ramp.duration.as_secs_f64()).min(1.0);
        let delay = ramp.from * (1.0 - ratio);
        if (ramp.sent - delay).abs() >= 0.005 || done {
            ramp.sent = delay;
            let _ = mpv.set_property_double_async("audio-delay", delay, SPEED_TAG);
        }
        if done {
            self.delay_ramp = None;
            self.delay_ramp_idle = false;
        }
    }

    fn apply_pending_speed(&mut self, mpv: &Mpv, status: &StatusSlot) {
        let Some((speed, deadline)) = self.pending_speed else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        self.pending_speed = None;
        if let Err(error) = mpv.set_property_double_async("speed", speed, SPEED_TAG) {
            mutate_status(status, |status| {
                status.error = Some(error.to_string());
            });
        } else {
            mutate_status(status, |status| status.speed = speed);
        }
        self.schedule_sync_restore(SPEED_SYNC_RESTORE);
    }

    fn wait_interval(&self) -> Option<Duration> {
        if self.loading {
            Some(LOADING_WAIT)
        } else if self.pending_speed.is_some()
            || self.sync_restore_at.is_some()
            || (self.delay_ramp.is_some() && !self.delay_ramp_idle)
        {
            Some(TIMER_WAIT)
        } else if self.stopped {
            None
        } else {
            Some(IDLE_WAIT)
        }
    }

    fn restore_playback_sync(&mut self, mpv: &Mpv) {
        self.pending_speed = None;
        self.hold_desync = false;
        self.sync_restore_at = None;
        self.delay_ramp = None;
        self.delay_ramp_idle = false;
        let _ = mpv.set_property_double_async("audio-delay", 0.0, SPEED_TAG);
        let _ = mpv.set_property_string_async("video-sync", "audio", SPEED_TAG);
    }

    fn cancel_audio(&mut self, mpv: &Mpv) {
        if self.audio_requested.take().is_some() {
            mpv.abort_async_command(AUDIO_ADD_TAG | self.generation);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    fn render(&mut self, mpv: &Mpv, render: &mut Renderer) -> Option<VideoFrame> {
        let size = self.output_size(mpv, Some(MAX_OUTPUT_EDGE), false)?;

        let stride = size.width * 4;
        let length = stride as usize * size.height as usize;
        self.buffer.clear();
        if self.buffer.capacity() < length {
            self.buffer = Vec::with_capacity(length);
        }
        let pointer = self.buffer.spare_capacity_mut().as_mut_ptr().cast::<u8>();

        render
            .render(size.width, size.height, stride, pointer)
            .ok()?;

        // SAFETY: the renderer writes the colour bytes of every pixel and fills
        // the padding byte, so the whole region is initialized before the length
        // is exposed.
        unsafe {
            self.buffer.set_len(length);
        }

        self.needs_redraw = false;
        Some(VideoFrame {
            width: size.width,
            height: size.height,
            data: std::mem::take(&mut self.buffer),
        })
    }

    fn render_native(
        &mut self,
        render: &mut Renderer,
        native: &NativeSlot,
        slot: usize,
        size: VideoSize,
    ) -> Result<(), MpvError> {
        render.render_native(slot, size.width, size.height)?;
        native.publish(NativeFrame {
            slot: slot as u8,
            width: size.width,
            height: size.height,
            dmabuf: render.dmabuf(slot)?,
        });
        self.needs_redraw = false;
        Ok(())
    }

    fn log_first_frame(&mut self, mpv: &Mpv, render_time: Duration) {
        if self.first_frame_logged || !(self.has_frame || self.native_frame) {
            return;
        }
        self.first_frame_logged = true;
        rigili_monitor::monitor!(
            "mpv",
            "first frame after {:?} (render {render_time:?}, hwdec={}, size={:?})",
            self.first_frame_at.take().map(|started| started.elapsed()),
            mpv.get_property_string(c"hwdec-current")
                .unwrap_or_else(|| "none".to_owned()),
            mpv.video_size()
        );
    }

    fn monitor(&mut self, mpv: &Mpv, status: &StatusSlot) {
        let (phase, time_pos, duration, buffered, video_size, audio_codec) = {
            let current = lock(status);
            (
                current.phase,
                current.time_pos,
                current.duration,
                current
                    .buffered
                    .last()
                    .map(|range| range.end - range.start)
                    .unwrap_or_default(),
                current.video_size,
                current.audio_codec.clone(),
            )
        };
        let loaded_for = self.load_started.map(|started| started.elapsed());

        if phase != self.last_phase {
            self.last_phase = phase;
            self.last_monitor = None;
            let cache = mpv.cache_state().unwrap_or_default();
            rigili_monitor::monitor!(
                "mpv",
                "phase {phase:?} at {time_pos:.2}s (loaded for {loaded_for:?}, cache={:.1}s, rate={:.0}KiB/s)",
                cache.duration,
                cache.raw_input_rate / 1024.
            );
            return;
        }

        if !matches!(
            phase,
            PlaybackPhase::Playing | PlaybackPhase::Loading | PlaybackPhase::Buffering
        ) || self
            .last_monitor
            .is_some_and(|last| last.elapsed() < MONITOR_INTERVAL)
        {
            return;
        }
        self.last_monitor = Some(Instant::now());

        let cache = mpv.cache_state().unwrap_or_default();
        rigili_monitor::monitor!(
            "mpv",
            "phase={phase:?} pos={time_pos:.2}s duration={duration:.2}s buffered={buffered:.1}s loaded_for={loaded_for:?} cache={:.1}s rate={:.0}KiB/s underrun={} cache-idle={} paused-for-cache={} eof={} size={video_size:?} canvas={:?} viewport={:?} hwdec={} drops={} audio={} acache={:.1}s vcache={:.1}s audio-pts={:?}",
            cache.duration,
            cache.raw_input_rate / 1024.,
            cache.underrun,
            cache.idle,
            mpv.get_property_flag(c"paused-for-cache")
                .unwrap_or_default(),
            mpv.get_property_flag(c"eof-reached").unwrap_or_default(),
            self.output_size(mpv, None, true),
            self.viewport,
            mpv.get_property_string(c"hwdec-current")
                .unwrap_or_else(|| "none".to_owned()),
            mpv.get_property_i64(c"frame-drop-count")
                .unwrap_or_default(),
            audio_codec.as_deref().unwrap_or("none"),
            cache.audio_duration,
            cache.video_duration,
            mpv.get_property_double(c"audio-pts"),
        );
    }

    fn output_size(&self, mpv: &Mpv, max_edge: Option<u32>, upscale: bool) -> Option<VideoSize> {
        let source = mpv.video_size()?;
        let size = target_canvas(source, self.viewport, max_edge, upscale);
        (size.width > 0 && size.height > 0).then_some(size)
    }
}

fn push_frame(
    state: &mut State,
    mpv: &Mpv,
    render: &mut Renderer,
    frame_slot: &Mutex<Option<VideoFrame>>,
) {
    if let Some(frame) = state.render(mpv, render) {
        state.has_frame = true;
        *lock(frame_slot) = Some(frame);
    }
}

fn ready_to_render(rendered: bool, frame_info: impl FnOnce() -> (bool, bool)) -> bool {
    // OSD redraws can reuse the last frame independently of the video frame rate.
    rendered || matches!(frame_info(), (true, false))
}

// The render target keeps the player's aspect, so mpv draws the letterbox
// bars into the exported frame and the ASS overlay (danmaku) may use them.
// The danmaku are rasterized at the target's resolution, so the native path
// renders at the display's resolution to keep them sharp; the readback path
// stops at the source size to keep the copies small.
fn target_canvas(
    source: VideoSize,
    viewport: VideoSize,
    max_edge: Option<u32>,
    upscale: bool,
) -> VideoSize {
    if source.width == 0 || source.height == 0 || viewport.width < 2 || viewport.height < 2 {
        return VideoSize::default();
    }

    let fit = (viewport.width as f64 / source.width as f64)
        .min(viewport.height as f64 / source.height as f64);
    let mut scale = if upscale { fit } else { fit.min(1.0) };
    if let Some(max_edge) = max_edge {
        scale = scale.min(max_edge as f64 / source.width.max(source.height) as f64);
    }

    let density = scale / fit;
    let mut width = viewport.width as f64 * density;
    let mut height = viewport.height as f64 * density;
    if let Some(max_edge) = max_edge {
        let long = width.max(height);
        if long > max_edge as f64 {
            let shrink = max_edge as f64 / long;
            width *= shrink;
            height *= shrink;
        }
    }

    VideoSize::new(
        (width.round() as u32).max(1),
        (height.round() as u32).max(1),
    )
}

fn update_status(mpv: &Mpv, status: &StatusSlot, loading: bool) {
    let previous = Arc::clone(&lock(status));
    let idle = mpv.get_property_flag(c"idle-active").unwrap_or(false);
    let buffering = mpv.get_property_flag(c"paused-for-cache").unwrap_or(false);
    let ended = mpv.get_property_flag(c"eof-reached").unwrap_or(false);

    let phase = if loading {
        PlaybackPhase::Loading
    } else if buffering {
        PlaybackPhase::Buffering
    } else if ended {
        PlaybackPhase::Ended
    } else if idle {
        PlaybackPhase::Idle
    } else {
        PlaybackPhase::Playing
    };
    let cache_started = Instant::now();
    let buffered = mpv.buffered_ranges();
    let cache_took = cache_started.elapsed();
    if cache_took > Duration::from_millis(50) {
        rigili_monitor::monitor!("mpv", "cache state read blocked for {cache_took:?}");
    }
    let next = PlayerStatus {
        phase,
        paused: mpv.get_property_flag(c"pause").unwrap_or(previous.paused),
        time_pos: mpv
            .get_property_double(c"time-pos")
            .unwrap_or(previous.time_pos),
        duration: mpv
            .get_property_double(c"duration")
            .unwrap_or(previous.duration),
        buffered,
        volume: mpv
            .get_property_double(c"volume")
            .unwrap_or(previous.volume),
        muted: mpv.get_property_flag(c"mute").unwrap_or(previous.muted),
        speed: mpv.get_property_double(c"speed").unwrap_or(previous.speed),
        hwdec: mpv.get_property_string(c"hwdec-current"),
        audio_codec: mpv.get_property_string(c"audio-codec-name"),
        video_size: mpv.video_size(),
        error: previous.error.clone(),
    };

    let mut current = lock(status);
    if **current != next {
        *current = Arc::new(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_stopped_players_without_deadlines_park() {
        let mut state = State::default();
        assert_eq!(state.wait_interval(), Some(IDLE_WAIT));
        state.stopped = true;
        assert_eq!(state.wait_interval(), None);
        state.pending_speed = Some((1.5, Instant::now()));
        assert_eq!(state.wait_interval(), Some(TIMER_WAIT));
        state.loading = true;
        assert_eq!(state.wait_interval(), Some(LOADING_WAIT));
    }

    #[test]
    fn osd_redraws_reuse_the_frame_after_the_first_one() {
        assert!(!ready_to_render(false, || (false, false)));
        assert!(!ready_to_render(false, || (true, true)));
        assert!(ready_to_render(false, || (true, false)));
        assert!(ready_to_render(true, || unreachable!()));
    }

    #[test]
    fn the_canvas_keeps_the_player_aspect() {
        let cases = [
            (size(1920, 1080), size(1280, 720), size(1280, 720)),
            (size(1920, 1080), size(1000, 1000), size(1000, 1000)),
            (size(1280, 720), size(1920, 1080), size(1280, 720)),
            (size(3840, 2160), size(3840, 2160), size(3840, 2160)),
            (size(2160, 3840), size(2160, 3840), size(2160, 3840)),
            (size(3840, 2160), size(1920, 1080), size(1920, 1080)),
            (size(3840, 2160), size(2880, 1800), size(2880, 1800)),
            (size(1920, 1080), size(0, 0), size(0, 0)),
            (size(0, 0), size(1280, 720), size(0, 0)),
        ];
        for (video, viewport, expected) in cases {
            assert_eq!(
                target_canvas(video, viewport, None, false),
                expected,
                "{video:?} in {viewport:?}"
            );
        }
    }

    #[test]
    fn native_output_upscales_to_the_viewport() {
        assert_eq!(
            target_canvas(size(1920, 1080), size(2285, 1801), None, true),
            size(2285, 1801)
        );
        assert_eq!(
            target_canvas(size(1920, 1080), size(2285, 1801), None, false),
            size(1920, 1513)
        );
    }

    #[test]
    fn readback_caps_the_long_edge() {
        assert_eq!(
            target_canvas(
                size(3840, 2160),
                size(3840, 2160),
                Some(MAX_OUTPUT_EDGE),
                false
            ),
            size(2560, 1440)
        );
        assert_eq!(
            target_canvas(
                size(2160, 3840),
                size(2160, 3840),
                Some(MAX_OUTPUT_EDGE),
                false
            ),
            size(1440, 2560)
        );
        assert_eq!(
            target_canvas(
                size(1920, 1080),
                size(1280, 720),
                Some(MAX_OUTPUT_EDGE),
                false
            ),
            size(1280, 720)
        );
        assert_eq!(
            target_canvas(
                size(1920, 1080),
                size(2000, 800),
                Some(MAX_OUTPUT_EDGE),
                false
            ),
            size(2000, 800)
        );
        assert_eq!(
            target_canvas(
                size(1920, 1080),
                size(3000, 1000),
                Some(MAX_OUTPUT_EDGE),
                false
            ),
            size(2560, 853)
        );
    }

    fn size(width: u32, height: u32) -> VideoSize {
        VideoSize::new(width, height)
    }
}

use std::{
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    VideoSize,
    native::{HdrCapabilities, NATIVE_SLOTS, NativeBufferId, NativeFrame},
};

use super::{
    status::{AudioState, PlaybackPhase, PlayerStatus, StatusSlot, VideoFrame},
    sync::{IoInterrupt, RenderWake, lock},
};

#[derive(Clone)]
pub struct Player {
    inner: Arc<PlayerInner>,
}

struct PlayerInner {
    sender: Mutex<Sender<Command>>,
    interrupt: Arc<IoInterrupt>,
    frame: Arc<Mutex<Option<VideoFrame>>>,
    status: Arc<StatusSlot>,
    viewport: Mutex<VideoSize>,
    wake: Arc<RenderWake>,
    worker: Mutex<Option<JoinHandle<()>>>,
    native: Arc<NativeSlot>,
}

#[derive(Default)]
pub(crate) struct WorkerSlots {
    pub(crate) interrupt: Arc<IoInterrupt>,
    pub(crate) frame: Arc<Mutex<Option<VideoFrame>>>,
    pub(crate) status: Arc<StatusSlot>,
    pub(crate) native: Arc<NativeSlot>,
}

impl WorkerSlots {
    pub(crate) fn publish_readback(&self, frame: VideoFrame) {
        if lock(&self.frame).replace(frame).is_some() {
            return;
        }
        let wake = lock(&self.native.state).wake.clone();
        if let Some(wake) = wake {
            wake();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenderBackend {
    GpuPreferred,
    Software,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabMode {
    #[default]
    Foreground,
    SharedForeground,
    Warm,
    AudioOnly,
}

pub(crate) enum Command {
    Load {
        stream_id: u64,
        video: String,
        audio: Option<String>,
        start: f64,
        paused: bool,
    },
    TogglePause,
    ReplaceAudio {
        audio: String,
    },
    Stop,
    Seek(f64),
    Restart,
    SetVolume(f64),
    SetMute(bool),
    SetSpeed(f64),
    SetTabMode(TabMode),
    SetViewport(VideoSize),
    SetHdrCapabilities(HdrCapabilities),
    Redraw,
    Shutdown,
}

impl Command {
    pub(crate) fn interrupts_io(&self) -> bool {
        matches!(
            self,
            Self::Load { .. }
                | Self::Stop
                | Self::Shutdown
                | Self::Seek(_)
                | Self::Restart
                | Self::ReplaceAudio { .. }
        )
    }
}

impl Player {
    pub fn new() -> Self {
        Self::spawn(RenderBackend::GpuPreferred)
    }

    /// Creates a player that always renders on the CPU, for small previews.
    pub fn new_software() -> Self {
        Self::spawn(RenderBackend::Software)
    }

    fn spawn(backend: RenderBackend) -> Self {
        let (sender, receiver) = mpsc::channel();
        let frame = Arc::new(Mutex::new(None));
        let status = Arc::new(StatusSlot::default());
        let interrupt = Arc::new(IoInterrupt::default());
        let wake = Arc::new(RenderWake::default());
        let native = Arc::new(NativeSlot::default());

        let slots = WorkerSlots {
            interrupt: Arc::clone(&interrupt),
            frame: Arc::clone(&frame),
            status: Arc::clone(&status),
            native: Arc::clone(&native),
        };
        let worker_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("rigili-player".into())
            .spawn(move || {
                crate::engine::run_engine_worker(receiver, backend, worker_wake, slots);
            });

        let worker = match worker {
            Ok(worker) => Some(worker),
            Err(error) => {
                status.update(None, |status| {
                    status.error = Some(format!("无法启动播放器线程：{error}"));
                });
                None
            }
        };

        Self {
            inner: Arc::new(PlayerInner {
                sender: Mutex::new(sender),
                interrupt,
                frame,
                status,
                viewport: Mutex::new(VideoSize::default()),
                wake,
                worker: Mutex::new(worker),
                native,
            }),
        }
    }

    pub fn load(&self, video: &str, audio: Option<&str>, start: Option<f64>) {
        self.switch_video(video, audio, start.unwrap_or_default(), false);
    }

    /// Reloads the video stream while keeping the current audio and position.
    pub fn switch_video(&self, video: &str, audio: Option<&str>, start: f64, paused: bool) {
        self.send(Command::Load {
            stream_id: 0,
            video: video.to_owned(),
            audio: audio.map(str::to_owned),
            start: start.max(0.0),
            paused,
        });
    }

    pub fn toggle_pause(&self) {
        self.send(Command::TogglePause);
    }

    pub fn replace_audio(&self, audio: &str) {
        self.send(Command::ReplaceAudio {
            audio: audio.to_owned(),
        });
    }

    /// Unloads the current stream and releases its decoder buffers.
    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn seek(&self, seconds: f64) {
        self.send(Command::Seek(seconds.max(0.0)));
    }

    /// Returns an ended file to the start and resumes playback.
    pub fn restart(&self) {
        self.send(Command::Restart);
    }

    pub fn set_volume(&self, volume: f64) {
        self.send(Command::SetVolume(volume.clamp(0.0, 100.0)));
    }

    pub fn set_muted(&self, muted: bool) {
        self.send(Command::SetMute(muted));
    }

    /// Changes presentation and buffering together without replacing the audio track.
    pub fn set_tab_mode(&self, mode: TabMode) {
        self.send(Command::SetTabMode(mode));
    }

    pub fn set_speed(&self, speed: f64) {
        self.send(Command::SetSpeed(speed.clamp(0.25, 4.0)));
    }

    pub fn set_viewport(&self, size: VideoSize) {
        if size.width == 0 || size.height == 0 {
            return;
        }

        let mut viewport = lock(&self.inner.viewport);
        if *viewport == size {
            return;
        }
        *viewport = size;
        drop(viewport);

        self.send(Command::SetViewport(size));
    }

    pub fn take_frame(&self) -> Option<VideoFrame> {
        lock(&self.inner.frame).take()
    }

    /// Switches the worker between CPU readback and direct GPU output.
    pub fn set_native_output(&self, enabled: bool) {
        self.inner.native.request(enabled);
        self.inner.wake.signal();
    }

    /// Wakes the consumer when frames become available. Runs on the
    /// worker thread outside the queue lock; the callback must not block.
    pub fn set_frame_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.inner.native.set_wake(Some(wake));
    }

    /// Clears the registered frame wake callback.
    pub fn clear_frame_wake(&self) {
        self.inner.native.set_wake(None);
    }

    /// Advertises the compositor's native HDR passthrough capabilities to the renderer.
    pub fn set_hdr_capabilities(&self, caps: HdrCapabilities) {
        self.send(Command::SetHdrCapabilities(caps));
    }

    /// Asks the worker to render the current frame again, e.g. after the
    /// surface was detached and reattached while playback stayed paused.
    pub fn redraw(&self) {
        self.send(Command::Redraw);
    }

    /// Drains pending GPU frames in presentation order, newest last.
    pub fn take_native_frames(&self) -> Vec<NativeFrame> {
        self.inner.native.take()
    }

    /// Releases a skipped frame or a buffer the compositor has finished reading.
    pub fn native_frame_released(&self, buffer: NativeBufferId) {
        if self.inner.native.release(buffer) {
            self.inner.wake.signal();
        }
    }

    pub fn native_output_failed(&self) -> bool {
        self.inner.native.failed()
    }

    pub fn status(&self) -> Arc<PlayerStatus> {
        self.inner.status.read()
    }

    fn send(&self, mut command: Command) {
        let sender = lock(&self.inner.sender);
        if command.interrupts_io() {
            self.inner.interrupt.request();
        }
        if matches!(command, Command::Load { .. } | Command::Stop) {
            self.inner.native.queue_stream_change();
        }
        if let Command::Load {
            stream_id,
            start,
            paused,
            ..
        } = &mut command
        {
            *stream_id = self.inner.status.update(None, |status| {
                status.stream_id = status.stream_id.wrapping_add(1);
                status.phase = PlaybackPhase::Loading;
                status.error = None;
                status.time_pos = *start;
                status.sampled_at = None;
                status.paused = *paused;
                status.duration = 0.;
                status.audio_state = AudioState::Absent;
                status.audio_codec = None;
                status.audio_source_rate = None;
                status.audio_output_rate = None;
                status.audio_channels = None;
                status.audio_bit_depth = None;
                status.video_size = None;
                status.hwdec = None;
                status.video_codec = None;
                status.video_signal = None;
                status.buffered.clear();
                status.stream_id
            });
        }
        if let Err(error) = sender.send(command) {
            self.inner.status.update(None, |status| {
                status.phase = PlaybackPhase::Idle;
                status.error.get_or_insert_with(|| {
                    format!("播放器线程已退出（{error}），请从终端启动查看详细错误")
                });
            });
        }
        self.inner.wake.signal();
    }
}

impl Default for Player {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PlayerInner {
    fn drop(&mut self) {
        self.native.fail();
        self.interrupt.request();
        let _ = lock(&self.sender).send(Command::Shutdown);
        self.wake.signal();
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
    }
}

pub(crate) struct NativeSlot {
    state: Mutex<NativeState>,
    condvar: Condvar,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BufferState {
    Free,
    Rendering,
    Published(u64),
}

struct NativeState {
    requested: bool,
    failed: bool,
    pending_stream_changes: usize,
    slots: [BufferState; NATIVE_SLOTS],
    frames: Vec<NativeFrame>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for NativeSlot {
    fn default() -> Self {
        Self {
            state: Mutex::new(NativeState {
                requested: false,
                failed: false,
                pending_stream_changes: 0,
                slots: [BufferState::Free; NATIVE_SLOTS],
                frames: Vec::new(),
                wake: None,
            }),
            condvar: Condvar::new(),
        }
    }
}

impl NativeState {
    fn discard_frames(&mut self) {
        self.slots.fill(BufferState::Free);
        self.frames.clear();
    }

    fn accepts_frames(&self) -> bool {
        self.requested && !self.failed && self.pending_stream_changes == 0
    }
}

impl NativeSlot {
    fn request(&self, enabled: bool) {
        let mut state = lock(&self.state);
        if state.requested == enabled && !state.failed {
            return;
        }
        state.requested = enabled;
        state.failed = false;
        state.discard_frames();
        drop(state);
        self.condvar.notify_all();
    }

    // Invalidate immediately, including a frame still rendering. Only the worker
    // processing the last queued load/stop may start publishing again.
    fn queue_stream_change(&self) {
        let mut state = lock(&self.state);
        state.pending_stream_changes += 1;
        state.discard_frames();
        drop(state);
        self.condvar.notify_all();
    }

    pub(crate) fn start_stream_change(&self) {
        lock(&self.state).pending_stream_changes -= 1;
    }

    pub(crate) fn enabled(&self) -> bool {
        let state = lock(&self.state);
        state.requested && !state.failed
    }

    pub(crate) fn failed(&self) -> bool {
        lock(&self.state).failed
    }

    /// Waits for a texture the compositor is no longer reading.
    pub(crate) fn acquire(&self) -> Option<usize> {
        let mut state = lock(&self.state);
        if state.accepts_frames() && !state.slots.contains(&BufferState::Free) {
            let (guard, _) = self
                .condvar
                .wait_timeout(state, Duration::from_millis(20))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
        }
        if !state.accepts_frames() {
            return None;
        }
        let slot = state
            .slots
            .iter()
            .position(|&slot| slot == BufferState::Free)?;
        state.slots[slot] = BufferState::Rendering;
        Some(slot)
    }

    fn set_wake(&self, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
        lock(&self.state).wake = wake;
    }

    pub(crate) fn publish(&self, frame: NativeFrame) -> bool {
        let wake = {
            let mut state = lock(&self.state);
            let Some(slot) = state.slots.get_mut(frame.slot as usize) else {
                return false;
            };
            if *slot != BufferState::Rendering {
                return false;
            }
            *slot = BufferState::Published(frame.dmabuf.generation);
            state.frames.push(frame);
            if state.frames.len() == 1 {
                state.wake.clone()
            } else {
                None
            }
        };
        if let Some(wake) = wake {
            wake();
        }
        true
    }

    pub(crate) fn take(&self) -> Vec<NativeFrame> {
        std::mem::take(&mut lock(&self.state).frames)
    }

    fn release(&self, buffer: NativeBufferId) -> bool {
        let mut state = lock(&self.state);
        let Some(slot) = state.slots.get_mut(buffer.slot as usize) else {
            return false;
        };
        if *slot != BufferState::Published(buffer.generation) {
            return false;
        }
        *slot = BufferState::Free;
        drop(state);
        self.condvar.notify_one();
        true
    }

    pub(crate) fn fail(&self) {
        let mut state = lock(&self.state);
        state.failed = true;
        state.discard_frames();
        drop(state);
        self.condvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{Dmabuf, PlaybackPhase};

    fn native_frame(slot: u8, generation: u64) -> NativeFrame {
        NativeFrame {
            slot,
            width: 640,
            height: 360,
            dmabuf: Dmabuf {
                generation,
                fourcc: u32::from_le_bytes(*b"AR24"),
                modifier: 0,
                planes: Vec::new(),
            },
            color: Default::default(),
        }
    }

    #[test]
    fn software_frames_wake_after_consumption_and_replace_stale_pixels() {
        let slots = WorkerSlots::default();
        let frame = Arc::downgrade(&slots.frame);
        let (tx, rx) = mpsc::channel();
        slots.native.set_wake(Some(Arc::new(move || {
            let queued = frame
                .upgrade()
                .and_then(|slot| slot.try_lock().ok()?.as_ref().map(|frame| frame.data[0]));
            let _ = tx.send(queued);
        })));
        let publish = |red| {
            slots.publish_readback(VideoFrame {
                width: 1,
                height: 1,
                data: [red, 0, 0, 255].into(),
            })
        };
        publish(1);
        publish(2);
        assert_eq!(rx.try_recv(), Ok(Some(1)));
        assert!(rx.try_recv().is_err());
        assert_eq!(lock(&slots.frame).take().map(|f| f.data[0]), Some(2));
        publish(3);
        assert_eq!(rx.try_recv(), Ok(Some(3)));
    }

    #[test]
    fn native_frames_wake_once_per_batch_and_reuse_released_slots() {
        let native = Arc::new(NativeSlot::default());
        let weak = Arc::downgrade(&native);
        let (tx, rx) = mpsc::channel();
        native.set_wake(Some(Arc::new(move || {
            let native = weak.upgrade().expect("live queue");
            let state = native
                .state
                .try_lock()
                .expect("wake outside the queue lock");
            let _ = tx.send(state.frames.len());
        })));
        assert_eq!(native.acquire(), None);
        native.request(true);
        for slot in 0..3 {
            assert_eq!(native.acquire(), Some(slot));
            assert!(native.publish(native_frame(slot as u8, slot as u64 + 1)));
        }
        assert_eq!(rx.try_recv(), Ok(1));
        assert!(rx.try_recv().is_err());
        let frames = native.take();
        assert_eq!(frames.len(), 3);
        assert!(native.release(frames[1].buffer_id()));
        assert_eq!(native.acquire(), Some(1));
        assert!(native.publish(native_frame(1, 2)));
        assert_eq!(rx.try_recv(), Ok(1));
        native.set_wake(None);
        native.take();
        assert!(native.release(frames[0].buffer_id()));
        assert_eq!(native.acquire(), Some(0));
        assert!(native.publish(native_frame(0, 1)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stream_changes_reject_old_frames_and_late_compositor_releases() {
        let native = NativeSlot::default();
        native.request(true);
        assert_eq!(native.acquire(), Some(0));
        let previous = native_frame(0, 1);
        let stale_release = previous.buffer_id();
        assert!(native.publish(previous));
        assert_eq!(native.acquire(), Some(1));
        native.queue_stream_change();
        native.queue_stream_change();
        assert!(native.take().is_empty());
        assert!(!native.publish(native_frame(1, 2)));
        native.start_stream_change();
        assert_eq!(native.acquire(), None);
        native.start_stream_change();
        assert_eq!(native.acquire(), Some(0));
        assert!(!native.release(stale_release));
        assert!(native.publish(native_frame(0, 3)));
        assert!(!native.release(stale_release));
        assert_eq!(native.acquire(), Some(1));
        native.request(false);
        assert!(!native.publish(native_frame(1, 4)));
        assert!(native.take().is_empty());
        native.request(true);
        assert_eq!(native.acquire(), Some(0));
        native.fail();
        assert!(!native.publish(native_frame(0, 5)));
        assert_eq!(native.acquire(), None);
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO"]
    fn plays_a_local_file() {
        let path = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let audio = std::env::var("RIGILI_TEST_AUDIO")
            .ok()
            .filter(|path| !path.is_empty());
        let player = Player::new();
        player.set_viewport(VideoSize::new(1280, 720));
        player.load(&path, audio.as_deref(), None);

        wait_until(&player, Duration::from_secs(5), |status| {
            status.phase == PlaybackPhase::Playing
                && status.duration > 0.0
                && lock(&player.inner.frame).is_some()
        });
        if audio.is_some() {
            assert_eq!(player.status().audio_state, AudioState::Ready);
        }

        let frame = player.take_frame().expect("no video frame");
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.data.len(),
            frame.width as usize * frame.height as usize * 4
        );
        assert!(
            player.status().error.is_none(),
            "{:?}",
            player.status().error
        );

        player.seek(5.0);
        wait_until(&player, Duration::from_secs(3), |status| {
            status.phase == PlaybackPhase::Playing && status.time_pos >= 4.5
        });

        for speed in [2.0, 3.0, 1.0, 1.5] {
            player.set_speed(speed);
            wait_until(&player, Duration::from_secs(2), |status| {
                (status.speed - speed).abs() < 0.01
            });
        }

        player.set_volume(35.0);
        wait_until(&player, Duration::from_secs(2), |status| {
            (status.volume - 35.0).abs() < 0.5
        });

        player.toggle_pause();
        wait_until(&player, Duration::from_secs(2), |status| status.paused);
        player.toggle_pause();
        wait_until(&player, Duration::from_secs(2), |status| !status.paused);

        player.switch_video(&path, audio.as_deref(), 3.0, false);
        wait_until(&player, Duration::from_secs(5), |status| {
            status.phase == PlaybackPhase::Playing && status.duration > 0.0 && status.time_pos > 2.0
        });
        if audio.is_some() {
            assert_eq!(player.status().audio_state, AudioState::Ready);
        }

        let status = player.status();
        println!("{status:?}");
        assert!(status.error.is_none(), "{:?}", status.error);
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO and RIGILI_TEST_AUDIO"]
    fn reaches_ended_when_audio_finishes_before_video() {
        let video = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let audio = std::env::var("RIGILI_TEST_AUDIO").expect("RIGILI_TEST_AUDIO");
        let player = Player::new();
        player.set_viewport(VideoSize::new(320, 180));
        player.load(&video, Some(&audio), None);

        wait_until(&player, Duration::from_secs(5), |status| {
            status.phase == PlaybackPhase::Ended && status.paused
        });
    }

    fn wait_until(player: &Player, timeout: Duration, condition: impl Fn(&PlayerStatus) -> bool) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let status = player.status();
            if status.error.is_some() {
                panic!("{:?}", status.error);
            }
            if condition(&status) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for player state: {:?}", player.status());
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_HDR_VIDEO (PQ + 24-bit 96 kHz FLAC) and RIGILI_TEST_HLG_VIDEO (HLG + 5.1 E-AC-3)"]
    fn switching_hdr_media_updates_render_and_audio_formats() {
        use crate::{TransferKind, VideoSignal};
        let pq = std::env::var("RIGILI_TEST_HDR_VIDEO").expect("PQ sample");
        let hlg = std::env::var("RIGILI_TEST_HLG_VIDEO").expect("HLG sample");
        let player = Player::new();
        player.set_muted(true);
        player.set_viewport(VideoSize::new(320, 180));
        for (path, transfer, codec, rate, channels) in [
            (&pq, TransferKind::Pq, "flac", 96_000, 2),
            (&hlg, TransferKind::Hlg, "eac3", 48_000, 6),
            (&pq, TransferKind::Pq, "flac", 96_000, 2),
        ] {
            player.switch_video(path, None, 0., false);
            wait_until(&player, Duration::from_secs(6), |s| {
                s.time_pos > 0.1 && s.audio_state == AudioState::Ready && s.video_signal.is_some()
            });
            let status = player.status();
            assert_eq!(
                status.video_signal,
                Some(VideoSignal {
                    source: transfer,
                    output: TransferKind::Sdr
                })
            );
            assert_eq!(status.audio_codec.as_deref(), Some(codec));
            assert_eq!(status.audio_source_rate, Some(rate));
            assert_eq!(status.audio_output_rate, Some(rate));
            assert_eq!(status.audio_channels, Some(channels));
            if codec == "flac" {
                assert_eq!(status.audio_bit_depth, Some(24));
            }
            let frame = player.take_frame().expect("SDR readback");
            assert!(
                frame
                    .data
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] != p[1] && p[3] == 255)
            );
        }
        player.set_tab_mode(TabMode::AudioOnly);
        wait_until(&player, Duration::from_secs(3), |s| {
            s.video_signal.is_none() && s.time_pos > 0.45
        });
        let background = player.status().time_pos;
        player.set_tab_mode(TabMode::Foreground);
        wait_until(&player, Duration::from_secs(4), |s| {
            s.video_signal.is_some()
                && s.audio_state == AudioState::Ready
                && s.time_pos > background
        });
        player.toggle_pause();
        wait_until(&player, Duration::from_secs(2), |s| s.paused);
        let paused = player.status().time_pos;
        player.replace_audio(&hlg);
        wait_until(&player, Duration::from_secs(5), |s| {
            s.audio_state == AudioState::Ready && s.audio_output_rate == Some(48_000)
        });
        let status = player.status();
        assert!(status.paused && (status.time_pos - paused).abs() < 0.05);
        assert_eq!(status.audio_channels, Some(6));
        assert_eq!(
            status.video_signal.map(|s| s.source),
            Some(TransferKind::Pq)
        );
        player.toggle_pause();
        wait_until(&player, Duration::from_secs(3), |s| {
            s.time_pos > paused + 0.2
        });
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO"]
    fn stopped_preview_wakes_for_the_next_video() {
        let video = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let player = Player::new_software();
        player.set_viewport(VideoSize::new(320, 180));
        for _ in 0..2 {
            player.load(&video, None, None);
            wait_until(&player, Duration::from_secs(5), |status| {
                status.duration > 0. && player.take_frame().is_some()
            });
            player.stop();
            wait_until(&player, Duration::from_secs(3), |status| {
                status.duration == 0.
            });
            thread::sleep(Duration::from_millis(400));
            assert!(player.take_frame().is_none());
        }
    }

    #[test]
    #[ignore = "requires RIGILI_TEST_VIDEO and RIGILI_TEST_AUDIO"]
    fn background_audio_keeps_playing_and_resumes_video() {
        let video = std::env::var("RIGILI_TEST_VIDEO").expect("RIGILI_TEST_VIDEO");
        let audio = std::env::var("RIGILI_TEST_AUDIO").expect("RIGILI_TEST_AUDIO");
        let player = Player::new();
        player.set_viewport(VideoSize::new(1280, 720));
        player.load(&video, Some(&audio), None);
        wait_until(&player, Duration::from_secs(10), |status| {
            status.duration > 0.0 && status.time_pos > 0.0
        });

        player.set_tab_mode(TabMode::AudioOnly);
        let before = player.status().time_pos;
        thread::sleep(Duration::from_millis(800));
        let status = player.status();
        assert!(status.error.is_none(), "{:?}", status.error);
        assert!(
            status.time_pos > before,
            "audio did not advance: {before} -> {}",
            status.time_pos
        );

        player.set_tab_mode(TabMode::Foreground);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(frame) = player.take_frame() {
                assert!(frame.width > 0 && frame.height > 0);
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("no frame after resuming video");
    }
}

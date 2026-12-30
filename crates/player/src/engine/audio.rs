use std::{
    collections::VecDeque,
    ffi::{c_int, c_void},
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::playback::lock;

pub(super) const AUDIO_SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const OUTPUT_JITTER: Duration = Duration::from_millis(10);

const fn target_ring_frames(rate: u32) -> usize {
    rate as usize * 60 / 1000
}

#[repr(C)]
struct RigiliAudioOut {
    _private: [u8; 0],
}

type AudioFillFn = unsafe extern "C" fn(*mut c_void, *mut f32, u32, f64);

unsafe extern "C" {
    fn rigili_audio_open(
        sample_rate: u32,
        fill_cb: AudioFillFn,
        userdata: *mut c_void,
    ) -> *mut RigiliAudioOut;
    fn rigili_audio_set_active(out: *mut RigiliAudioOut, active: c_int);
    fn rigili_audio_flush(out: *mut RigiliAudioOut);
    fn rigili_audio_close(out: *mut RigiliAudioOut);
}

struct OutputBlock {
    first_sample: Instant,
    frames: usize,
    trailing_silence: bool,
    before_pause: bool,
}

impl OutputBlock {
    fn end(&self, rate: u32) -> Instant {
        self.first_sample + Duration::from_secs_f64(self.frames as f64 / f64::from(rate))
    }
}

struct AudioShared {
    sample_rate: u32,
    ring: VecDeque<f32>,
    /// Speed of each unplayed segment, including frames already handed to the device.
    segments: VecDeque<(usize, f64)>,
    volume: f32,
    muted: bool,
    speed: f64,
    head_pts: Option<f64>,
    frozen_pts: Option<f64>,
    submitted: usize,
    output: VecDeque<OutputBlock>,
    active: bool,
}

impl AudioShared {
    fn buffered_frames(&self) -> usize {
        self.ring.len() / CHANNELS + self.submitted
    }

    fn advance(&mut self, now: Instant) {
        if !self.active {
            return;
        }
        let mut played = 0;
        let rate = f64::from(self.sample_rate);
        while let Some(block) = self.output.front_mut() {
            let Some(elapsed) = now.checked_duration_since(block.first_sample) else {
                break;
            };
            if !block.before_pause {
                self.frozen_pts = None;
            }
            let frames = ((elapsed.as_secs_f64() * rate).floor() as usize).min(block.frames);
            if frames == 0 {
                break;
            }
            played += frames;
            if frames < block.frames {
                block.first_sample += Duration::from_secs_f64(frames as f64 / rate);
                block.frames -= frames;
                break;
            }
            self.output.pop_front();
        }
        if played == 0 {
            return;
        }
        self.submitted -= played;
        while played > 0 {
            let Some((frames, speed)) = self.segments.front_mut() else {
                break;
            };
            let used = played.min(*frames);
            if let Some(pts) = &mut self.head_pts {
                *pts += used as f64 / rate * *speed;
            }
            played -= used;
            *frames -= used;
            if *frames == 0 {
                self.segments.pop_front();
            }
        }
    }

    fn clock(&mut self, now: Instant) -> Option<(f64, f64)> {
        self.advance(now);
        if let Some(pts) = self.frozen_pts {
            return Some((pts, 0.));
        }
        let speed = match (self.output.front(), self.segments.front()) {
            (Some(block), Some((_, speed))) if now >= block.first_sample => *speed,
            _ => 0.,
        };
        Some((self.head_pts?, speed))
    }

    fn set_active(&mut self, active: bool, now: Instant) {
        if !active {
            self.advance(now);
            self.frozen_pts = self.frozen_pts.or(self.head_pts);
            for block in &mut self.output {
                block.before_pause = true;
            }
        }
        self.active = active;
    }

    fn fill(&mut self, dst: &mut [f32], now: Instant, delay_secs: f64) {
        if !self.active {
            dst.fill(0.);
            return;
        }
        self.advance(now);
        let samples = self.ring.len().min(dst.len());
        let frames = samples / CHANNELS;
        let gain = if self.muted { 0. } else { self.volume };
        // Frames already downstream may still play after the stream is paused.
        for (out, sample) in dst.iter_mut().zip(self.ring.drain(..samples)) {
            *out = sample * gain;
        }
        dst[samples..].fill(0.);
        if frames == 0 {
            if let Some(last) = self.output.back_mut() {
                last.trailing_silence = true;
            }
            return;
        }
        let delay = if delay_secs.is_finite() {
            delay_secs.clamp(0., 0.5)
        } else {
            0.
        };
        self.submitted += frames;
        let first_sample = now + Duration::from_secs_f64(delay);
        let trailing_silence = samples < dst.len();
        let full = self.output.len() == self.output.capacity();
        if let Some(last) = self.output.back_mut() {
            // Small fluctuations in device latency must not split continuous audio.
            let end = last.end(self.sample_rate);
            let jitter = first_sample.max(end) - first_sample.min(end);
            if full || (!last.before_pause && !last.trailing_silence && jitter <= OUTPUT_JITTER) {
                last.frames += frames;
                last.trailing_silence = trailing_silence;
                return;
            }
        }
        self.output.push_back(OutputBlock {
            first_sample,
            frames,
            trailing_silence,
            before_pause: false,
        });
    }
}

pub(super) struct AudioSink {
    raw: *mut RigiliAudioOut,
    shared: Box<Mutex<AudioShared>>,
}

// SAFETY: AudioSink controls a thread-safe PipeWire/ALSA backend; shared state is Mutex-protected.
unsafe impl Send for AudioSink {}

impl AudioSink {
    #[cfg(test)]
    pub(super) fn empty() -> Self {
        Self::with_rate(AUDIO_SAMPLE_RATE)
    }

    fn with_rate(sample_rate: u32) -> Self {
        let shared = Box::new(Mutex::new(AudioShared {
            sample_rate,
            ring: VecDeque::with_capacity(target_ring_frames(sample_rate) * CHANNELS * 2),
            segments: VecDeque::with_capacity(8),
            volume: 1.0,
            muted: false,
            speed: 1.0,
            head_pts: None,
            frozen_pts: None,
            submitted: 0,
            output: VecDeque::with_capacity(128),
            active: false,
        }));
        Self {
            raw: std::ptr::null_mut(),
            shared,
        }
    }

    pub(super) fn for_source(current: Option<Self>, source_rate: Option<u32>) -> Option<Self> {
        Self::select(current, source_rate, Self::open)
    }

    fn select(
        current: Option<Self>,
        source_rate: Option<u32>,
        mut open: impl FnMut(u32) -> Option<Self>,
    ) -> Option<Self> {
        let rate = match source_rate {
            Some(rate @ (44_100 | 48_000 | 88_200 | 96_000 | 176_400 | 192_000)) => rate,
            _ => AUDIO_SAMPLE_RATE,
        };
        if current
            .as_ref()
            .is_some_and(|sink| sink.sample_rate() == rate)
        {
            return current;
        }
        // ALSA may only allow one open playback handle at a time.
        drop(current);
        match open(rate) {
            None if rate != AUDIO_SAMPLE_RATE => open(AUDIO_SAMPLE_RATE),
            result => result,
        }
    }

    fn open(sample_rate: u32) -> Option<Self> {
        let mut sink = Self::with_rate(sample_rate);
        let userdata = (&*sink.shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: userdata stays pinned inside Box until rigili_audio_close stops the callback thread.
        let raw = unsafe { rigili_audio_open(sample_rate, audio_fill_callback, userdata) };
        if raw.is_null() {
            return None;
        }
        sink.raw = raw;
        Some(sink)
    }

    pub(super) fn sample_rate(&self) -> u32 {
        lock(&self.shared).sample_rate
    }

    pub(super) fn set_active(&mut self, active: bool) {
        {
            let mut s = lock(&self.shared);
            if s.active == active {
                return;
            }
            s.set_active(active, Instant::now());
        }
        // SAFETY: the backend is owned by this sink; the shim also accepts null.
        unsafe { rigili_audio_set_active(self.raw, c_int::from(active)) };
    }

    #[cfg(test)]
    pub(super) fn fill_output(&self, out: &mut [f32], delay: f64) {
        let userdata = (&*self.shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        let frames = (out.len() / CHANNELS) as u32;
        // SAFETY: the sink owns the shared state and out holds `frames` stereo frames.
        unsafe { audio_fill_callback(userdata, out.as_mut_ptr(), frames, delay) };
    }

    pub(super) fn set_volume(&self, volume_0_to_100: f64) {
        let mut s = lock(&self.shared);
        let linear = (volume_0_to_100.clamp(0.0, 100.0) / 100.0) as f32;
        // Cubic taper matches perceptual loudness sliders (and mpv's softvol curve).
        s.volume = linear * linear * linear;
    }

    pub(super) fn set_muted(&self, muted: bool) {
        let mut s = lock(&self.shared);
        s.muted = muted;
    }

    pub(super) fn set_speed(&self, speed: f64) {
        let mut s = lock(&self.shared);
        s.speed = speed.clamp(0.25, 4.0);
    }

    pub(super) fn flush(&mut self) {
        self.set_active(false);
        // SAFETY: this sink owns the stopped backend, and the shim accepts null.
        unsafe { rigili_audio_flush(self.raw) };
        let mut s = lock(&self.shared);
        s.ring.clear();
        s.segments.clear();
        s.output.clear();
        s.submitted = 0;
        s.head_pts = None;
        s.frozen_pts = None;
    }

    pub(super) fn buffered_frames(&self) -> usize {
        let mut s = lock(&self.shared);
        s.advance(Instant::now());
        s.buffered_frames()
    }

    pub(super) fn can_accept(&self) -> bool {
        let s = lock(&self.shared);
        s.ring.len() < target_ring_frames(s.sample_rate) * CHANNELS
    }

    pub(super) fn push_samples(&self, samples: &[f32], pts_of_first_sample: Option<f64>) {
        if samples.is_empty() {
            return;
        }
        let mut s = lock(&self.shared);
        if s.buffered_frames() == 0
            && let Some(pts) = pts_of_first_sample
            && pts >= 0.0
        {
            s.head_pts = Some(pts);
        }
        let max_samples = s.sample_rate as usize * CHANNELS;
        let room = max_samples.saturating_sub(s.ring.len());
        let take = (samples.len().min(room) / CHANNELS) * CHANNELS;
        if take == 0 {
            return;
        }
        let frames = take / CHANNELS;
        let speed = s.speed;
        s.ring.extend(samples[..take].iter().copied());
        if let Some((count, seg_speed)) = s.segments.back_mut()
            && (*seg_speed - speed).abs() < 1e-4
        {
            *count += frames;
        } else {
            s.segments.push_back((frames, speed));
        }
    }

    pub(super) fn clock(&self) -> Option<(f64, f64)> {
        lock(&self.shared).clock(Instant::now())
    }
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: stops PipeWire/ALSA thread before dropping Box<Mutex<AudioShared>>.
            unsafe { rigili_audio_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

unsafe extern "C" fn audio_fill_callback(
    userdata: *mut c_void,
    out: *mut f32,
    frames: u32,
    delay_secs: f64,
) {
    if userdata.is_null() || out.is_null() || frames == 0 {
        return;
    }
    // SAFETY: userdata points to the pinned Box<Mutex<AudioShared>> alive until audio_close.
    let shared = unsafe { &*userdata.cast::<Mutex<AudioShared>>() };
    // SAFETY: PipeWire/ALSA guarantees `out` has capacity for `frames * 2` floats.
    let dst = unsafe { std::slice::from_raw_parts_mut(out, (frames as usize) * CHANNELS) };

    lock(shared).fill(dst, Instant::now(), delay_secs);
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{AUDIO_SAMPLE_RATE, AudioSink, lock, target_ring_frames};

    const TARGET_RING_FRAMES: usize = target_ring_frames(AUDIO_SAMPLE_RATE);

    #[test]
    fn flac_keeps_native_24_bit_stereo_and_bounds_surround_downmix() {
        use crate::engine::{AudioState, EngineState, RenderBackend, StreamSource, WorkerSlots};

        // 32 frames at 96 kHz: stereo with nonzero low bits, then 5.1 with correlated channels.
        const STEREO: &str = "ZkxhQwAAACIAIAAgAAAAAADeF3ADcAAAAAAAAAAAAAAAAAAAAAAAAAAAhAAADgYAAABmZm1wZWcAAAAA//hrHAAfZQBAAAEAwAAFzf0=";
        const SURROUND: &str = "ZkxhQwAAACIAIAAgAAAAAAJqF3ALcAAAAAAAAAAAAAAAAAAAAAAAAAAAhAAAOAYAAABmZm1wZWcBAAAAJgAAAFdBVkVGT1JNQVRFWFRFTlNJQkxFX0NIQU5ORUxfTUFTSz0weDNm//hrXAAf4wEAAAsBAAALAQAACwEAAAsBAAALAQAAC1kr";
        let slots = WorkerSlots::default();
        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_sink = Some(AudioSink::with_rate(96_000));
        for (channels, data) in [(2, STEREO), (6, SURROUND)] {
            let source = StreamSource::Url(format!("data:audio/flac;base64,{data}"));
            state.begin_playback(0., true, &slots.status);
            assert!(state.open_audio(source, 0., &slots));
            state.pump_audio(&slots.status);
            state.finish_preroll(&slots);
            let status = slots.status.read();
            assert_eq!(status.audio_state, AudioState::Ready, "{status:?}");
            assert_eq!(status.audio_codec.as_deref(), Some("flac"));
            assert_eq!(status.audio_source_rate, Some(96_000));
            assert_eq!(status.audio_output_rate, Some(96_000));
            assert_eq!(status.audio_channels, Some(channels));
            assert_eq!(status.audio_bit_depth, Some(24));
            let sink = state.audio_sink.as_ref().expect("sink");
            assert_eq!(sink.buffered_frames(), 32);
            let mut output = [0.; 64];
            sink.fill_output(&mut output, 0.);
            for &[left, right] in output.as_chunks::<2>().0 {
                if channels == 2 {
                    assert_eq!(left, 4_194_305. / 8_388_608.);
                    assert_eq!(right, -4_194_299. / 8_388_608.);
                } else {
                    assert!((left - 0.75).abs() < 1e-6);
                    assert_eq!(left, right);
                }
            }
            state.unload(&slots.frame, &slots.status);
            assert_eq!(slots.status.read().audio_output_rate, None);
        }
    }

    #[test]
    fn prefers_source_rate_reuses_matching_stream_and_retries_at_48k() {
        let mut sink = None;
        for rate in [44_100, 48_000, 88_200, 96_000, 176_400, 192_000] {
            sink = AudioSink::select(sink, Some(rate), |requested| {
                assert_eq!(requested, rate);
                Some(AudioSink::with_rate(requested))
            });
            sink = AudioSink::select(sink, Some(rate), |_| panic!("matching sink reopened"));
            assert_eq!(sink.as_ref().map(AudioSink::sample_rate), Some(rate));
        }
        let mut attempts = Vec::new();
        let fallback = AudioSink::select(sink, Some(96_000), |rate| {
            attempts.push(rate);
            (rate == AUDIO_SAMPLE_RATE).then(AudioSink::empty)
        });
        assert_eq!(attempts, [96_000, AUDIO_SAMPLE_RATE]);
        assert_eq!(
            fallback.as_ref().map(AudioSink::sample_rate),
            Some(AUDIO_SAMPLE_RATE)
        );
        for rate in [Some(0), Some(u32::MAX), Some(8000), None] {
            assert!(
                AudioSink::select(None, rate, |requested| {
                    assert_eq!(requested, AUDIO_SAMPLE_RATE);
                    None
                })
                .is_none()
            );
        }
    }

    #[test]
    fn high_rate_audio_refills_between_video_frames() {
        use crate::engine::{AudioState, EngineState, RenderBackend};

        let mut state = EngineState::new(RenderBackend::GpuPreferred);
        state.audio_state = AudioState::Ready;
        let rate = 192_000;
        state.audio_sink = Some(AudioSink::with_rate(rate));
        let video_wait = Duration::from_millis(25);
        assert_eq!(state.playback_wait(video_wait), Duration::from_millis(1));
        assert_eq!(state.playback_wait(Duration::ZERO), Duration::ZERO);
        state.audio_eof = true;
        assert_eq!(state.playback_wait(video_wait), video_wait);
        state.audio_eof = false;
        let sink = state.audio_sink.as_ref().expect("sink");
        sink.push_samples(&vec![0.25; target_ring_frames(rate) * 2], Some(0.));
        assert_eq!(state.playback_wait(video_wait), video_wait);
    }

    #[test]
    fn source_rate_controls_ring_duration_latency_and_clock() {
        for rate in [44_100, 96_000, 192_000] {
            let sink = AudioSink::with_rate(rate);
            let block = vec![0.25; target_ring_frames(rate) * 2];
            sink.push_samples(&block, Some(1.));
            assert!(!sink.can_accept());
            let mut shared = lock(&sink.shared);
            let start = Instant::now();
            let at = |ms| start + Duration::from_millis(ms);
            shared.set_active(true, start);
            let mut out = vec![0.; block.len() / 2];
            shared.fill(&mut out, at(0), 0.100);
            shared.fill(&mut out, at(30), 0.100);
            assert_eq!(shared.output.len(), 1);
            assert_eq!(shared.clock(at(99)), Some((1., 0.)));
            let (pos, speed) = shared.clock(at(120)).expect("clock");
            assert!((pos - 1.020).abs() < 1e-6);
            assert_eq!(speed, 1.);
            let (pos, speed) = shared.clock(at(161)).expect("clock");
            assert!((pos - 1.060).abs() < 1e-6);
            assert_eq!(speed, 0.);
        }
    }

    #[test]
    fn refill_has_room_for_a_full_block_after_switching_to_the_slowest_speed() {
        use crate::engine::{AUDIO_SAMPLE_RATE, AUDIO_SCRATCH_FRAMES, TempoStretcher};

        let sink = AudioSink::empty();
        let mut stretch = TempoStretcher::new(AUDIO_SAMPLE_RATE);
        let samples = [0.25; AUDIO_SCRATCH_FRAMES * 2];
        sink.push_samples(&[0.5; (TARGET_RING_FRAMES - 1) * 2], Some(0.));
        assert!(sink.can_accept());

        stretch.set_speed(4.);
        // One frame short of the 4× WSOLA hop leaves the largest possible carry.
        assert!(stretch.stretch(&samples[..3455 * 2]).is_empty());
        stretch.set_speed(0.25);
        sink.set_speed(0.25);
        let block = stretch.stretch(&samples);
        sink.push_samples(block, None);
        assert_eq!(
            sink.buffered_frames(),
            TARGET_RING_FRAMES - 1 + block.len() / 2
        );
    }

    #[test]
    fn repeated_pauses_before_playout_never_resubmit_the_same_samples() {
        let sink = AudioSink::empty();
        let samples = (0..8192).map(|i| i as f32 / 8192.).collect::<Vec<_>>();
        sink.push_samples(&samples, Some(7.));
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        let mut out = [0.; 2048];
        for (i, expected) in samples.chunks_exact(out.len()).enumerate() {
            let now = start + Duration::from_millis(i as u64 * 40);
            s.set_active(true, now);
            s.fill(&mut out, now, 0.29065);
            for (sample, expected) in out.iter().zip(expected) {
                assert_eq!(sample, expected);
            }
            s.set_active(false, now + Duration::from_millis(5));
            assert_eq!(s.clock(now + Duration::from_millis(10)), Some((7., 0.)));
        }
        let end = start + Duration::from_secs(1);
        s.set_active(true, end);
        s.fill(&mut out, end, 0.29065);
        assert_eq!(out, [0.; 2048]);
        assert_eq!(s.buffered_frames(), 0);
    }

    #[test]
    fn inactive_callback_preserves_preroll_until_playback_starts() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.5; 16], Some(3.0));
        let mut out = [1.0f32; 16];
        sink.fill_output(&mut out, 0.02);
        assert_eq!(out, [0.0; 16]);
        assert_eq!(sink.buffered_frames(), 8);
        assert_eq!(sink.clock(), Some((3., 0.)));

        sink.set_active(true);
        assert_eq!(sink.clock(), Some((3., 0.)));
        sink.fill_output(&mut out, 0.02);
        assert_eq!(out, [0.5; 16]);
        assert_eq!(sink.buffered_frames(), 8);
        assert_eq!(sink.clock(), Some((3., 0.)));
    }

    #[test]
    fn resume_starts_after_the_submitted_tail_and_waits_for_fresh_output() {
        let mut sink = AudioSink::empty();
        let samples = (0..3840).map(|i| i as f32 / 3840.).collect::<Vec<_>>();
        sink.push_samples(&samples, Some(7.));
        sink.set_active(true);
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut out = [0.; 960];
        s.fill(&mut out, at(0), 0.291);
        s.fill(&mut out, at(10), 0.291);
        assert_eq!(s.clock(at(290)), Some((7., 0.)));
        assert_eq!(s.clock(at(291)), Some((7., 1.)));
        s.set_active(false, at(296));
        s.fill(&mut out, at(300), 0.291);
        assert_eq!(out, [0.; 960]);
        assert_eq!(s.clock(at(1400)), Some((7.005, 0.)));
        s.set_active(true, at(1400));
        assert_eq!(s.clock(at(1400)), Some((7.005, 0.)));
        s.fill(&mut out, at(1400), 0.015);
        assert_eq!(out, samples[1920..2880]);
        assert_eq!(s.clock(at(1414)), Some((7.005, 0.)));
        let (pos, speed) = s.clock(at(1420)).expect("clock");
        assert!((pos - 7.025).abs() < 1e-9);
        assert_eq!(speed, 1.);
        s.fill(&mut out, at(1420), 0.005);
        assert_eq!(out, samples[2880..]);
    }

    #[test]
    fn quick_resume_waits_for_the_new_block_even_while_the_previous_one_drains() {
        let sink = AudioSink::empty();
        sink.push_samples(&[0.25; 960], Some(10.));
        sink.set_speed(2.);
        sink.push_samples(&[0.5; 960], None);
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut out = [0.; 960];
        s.set_active(true, start);
        s.fill(&mut out, start, 0.291);
        s.set_active(false, at(5));
        s.set_active(true, at(9));
        s.fill(&mut out, at(10), 0.296);
        assert_eq!(out, [0.5; 960]);
        assert_eq!(s.clock(at(297)), Some((10., 0.)));
        assert_eq!(s.clock(at(305)), Some((10., 0.)));
        let (pos, speed) = s.clock(at(311)).expect("clock");
        assert!((pos - 10.020).abs() < 1e-9);
        assert_eq!(speed, 2.);
    }

    #[test]
    fn fluctuating_output_delay_keeps_adjacent_blocks_continuous() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.25; 5760], Some(1.));
        sink.set_active(true);
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        for (ms, delay) in [(0, 0.291), (20, 0.283), (40, 0.291)] {
            s.fill(&mut [0.; 1920], at(ms), delay);
        }
        for ms in [0, 19, 20, 21, 35, 40, 59] {
            let (pos, speed) = s.clock(at(291 + ms)).expect("clock");
            assert!((pos - (1. + ms as f64 / 1000.)).abs() < 1e-9);
            assert_eq!(speed, 1.);
        }
    }

    #[test]
    fn underrun_silence_does_not_cancel_pending_audio_or_advance_past_it() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.5; 960], Some(12.5));
        sink.set_active(true);
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        let mut out = [1.; 960];
        s.fill(&mut out, start, 0.020);
        s.fill(&mut out, start + Duration::from_millis(10), 0.020);
        assert_eq!(out, [0.; 960]);
        assert_eq!(
            s.clock(start + Duration::from_millis(25)),
            Some((12.505, 1.))
        );
        let (pos, speed) = s.clock(start + Duration::from_secs(1)).expect("clock");
        assert!((pos - 12.51).abs() < 1e-9);
        assert_eq!(speed, 0.);
        assert!(s.ring.is_empty());
    }

    #[test]
    fn short_silence_between_blocks_is_not_treated_as_latency_jitter() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.25; 480], Some(2.));
        sink.set_active(true);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        lock(&sink.shared).fill(&mut [0.; 960], start, 0.020);
        sink.push_samples(&[0.5; 960], None);
        let mut s = lock(&sink.shared);
        s.fill(&mut [0.; 960], at(10), 0.020);
        assert_eq!(s.clock(at(27)), Some((2.005, 0.)));
        assert_eq!(s.clock(at(30)), Some((2.005, 1.)));
        assert_eq!(s.clock(at(35)), Some((2.01, 1.)));
    }

    #[test]
    fn audible_samples_use_the_speed_they_were_stretched_with() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.25; 960], Some(10.));
        sink.set_speed(2.);
        sink.push_samples(&[0.5; 960], None);
        sink.set_active(true);
        let mut s = lock(&sink.shared);
        let start = Instant::now();
        s.fill(&mut [0.; 1920], start, 0.);
        for (ms, pos, speed) in [(5, 10.005, 1.), (15, 10.020, 2.), (20, 10.030, 0.)] {
            let clock = s.clock(start + Duration::from_millis(ms)).expect("clock");
            assert!((clock.0 - pos).abs() < 1e-9);
            assert_eq!(clock.1, speed);
        }
    }

    #[test]
    fn submitted_audio_allows_refill_but_survives_until_playout_or_seek() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.25; TARGET_RING_FRAMES * 2], Some(2.));
        assert!(!sink.can_accept());
        sink.set_active(true);
        sink.fill_output(&mut [0.; 960], 0.291);
        assert!(sink.can_accept());
        assert_eq!(sink.buffered_frames(), TARGET_RING_FRAMES);
        sink.flush();
        assert_eq!(sink.clock(), None);
        assert_eq!(sink.buffered_frames(), 0);
        sink.push_samples(&[0.5; 960], Some(30.));
        sink.set_active(true);
        let mut out = [0.; 960];
        sink.fill_output(&mut out, 0.291);
        assert_eq!(out, [0.5; 960]);
        assert_eq!(sink.clock(), Some((30., 0.)));
    }
}

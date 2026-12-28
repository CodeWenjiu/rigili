use std::{
    collections::VecDeque,
    ffi::{c_int, c_void},
    sync::Mutex,
    time::Instant,
};

pub(super) const AUDIO_SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const TARGET_RING_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize) * 60 / 1000;
const MAX_RING_FRAMES: usize = AUDIO_SAMPLE_RATE as usize;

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

struct AudioShared {
    ring: VecDeque<f32>,
    /// Per-chunk `(frames, media_speed)` matching the samples currently queued in `ring`.
    segments: VecDeque<(usize, f64)>,
    volume: f32,
    muted: bool,
    speed: f64,
    active_speed: f64,
    /// Media timestamp corresponding to the front of `ring`.
    head_pts: Option<f64>,
    /// Last reported hardware output latency in seconds.
    hw_delay: f64,
    last_callback: Option<Instant>,
    active: bool,
}

pub(super) struct AudioSink {
    raw: *mut RigiliAudioOut,
    shared: Box<Mutex<AudioShared>>,
}

// SAFETY: AudioSink controls a thread-safe PipeWire/ALSA backend; shared state is Mutex-protected.
unsafe impl Send for AudioSink {}

impl AudioSink {
    pub(super) fn empty() -> Self {
        let shared = Box::new(Mutex::new(AudioShared {
            ring: VecDeque::with_capacity(TARGET_RING_FRAMES * CHANNELS * 2),
            segments: VecDeque::with_capacity(8),
            volume: 1.0,
            muted: false,
            speed: 1.0,
            active_speed: 1.0,
            head_pts: None,
            hw_delay: 0.0,
            last_callback: None,
            active: false,
        }));
        Self {
            raw: std::ptr::null_mut(),
            shared,
        }
    }

    pub(super) fn open() -> Option<Self> {
        let mut sink = Self::empty();
        let userdata = (&*sink.shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: userdata stays pinned inside Box until rigili_audio_close stops the callback thread.
        let raw = unsafe { rigili_audio_open(AUDIO_SAMPLE_RATE, audio_fill_callback, userdata) };
        if raw.is_null() {
            return None;
        }
        sink.raw = raw;
        Some(sink)
    }

    pub(super) fn set_active(&mut self, active: bool) {
        {
            let mut s = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            s.active = active;
            s.last_callback = None;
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
        let mut s = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let linear = (volume_0_to_100.clamp(0.0, 100.0) / 100.0) as f32;
        // Cubic taper matches perceptual loudness sliders (and mpv's softvol curve).
        s.volume = linear * linear * linear;
    }

    pub(super) fn set_muted(&self, muted: bool) {
        let mut s = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        s.muted = muted;
    }

    pub(super) fn set_speed(&self, speed: f64) {
        let mut s = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        s.speed = speed.clamp(0.25, 4.0);
    }

    pub(super) fn flush(&mut self) {
        {
            let mut s = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            s.ring.clear();
            s.segments.clear();
            s.active_speed = s.speed;
            s.head_pts = None;
            s.hw_delay = 0.0;
            s.last_callback = None;
        }
        // SAFETY: the backend is owned by this sink; the shim also accepts null.
        unsafe { rigili_audio_flush(self.raw) };
    }

    pub(super) fn buffered_frames(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .ring
            .len()
            / CHANNELS
    }

    pub(super) fn can_accept(&self) -> bool {
        self.buffered_frames() < TARGET_RING_FRAMES
    }

    pub(super) fn push_samples(&self, samples: &[f32], pts_of_first_sample: Option<f64>) {
        if samples.is_empty() {
            return;
        }
        let mut s = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if s.ring.is_empty()
            && let Some(pts) = pts_of_first_sample
            && pts >= 0.0
        {
            s.head_pts = Some(pts);
            s.active_speed = s.speed;
        }
        let max_samples = MAX_RING_FRAMES * CHANNELS;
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

    pub(super) fn active_speed(&self) -> f64 {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_speed
    }

    /// Returns the estimated media clock position currently reaching the speakers.
    pub(super) fn clock(&self) -> Option<f64> {
        let s = self
            .shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let base = s.head_pts?;
        let elapsed = if s.active {
            s.last_callback
                .map_or(0.0, |at| at.elapsed().as_secs_f64().min(0.1))
        } else {
            0.0
        };
        let media = base + (elapsed - s.hw_delay) * s.active_speed;
        Some(media.max(0.0))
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

    let mut s = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !s.active {
        dst.fill(0.0);
        return;
    }
    let gain = if s.muted { 0.0 } else { s.volume };
    let available = s.ring.len().min(dst.len());
    let consumed_frames = available / CHANNELS;
    let available_even = consumed_frames * CHANNELS;

    for sample in dst.iter_mut().take(available_even) {
        *sample = s.ring.pop_front().unwrap_or(0.0) * gain;
    }
    dst[available_even..].fill(0.0);

    if consumed_frames > 0 {
        let mut remaining = consumed_frames;
        let mut media_advance = 0.0;
        let mut current_speed = s.active_speed;
        while remaining > 0 {
            if let Some((seg_frames, seg_speed)) = s.segments.front_mut() {
                let used = remaining.min(*seg_frames);
                media_advance += (used as f64 / f64::from(AUDIO_SAMPLE_RATE)) * *seg_speed;
                current_speed = *seg_speed;
                *seg_frames -= used;
                remaining -= used;
                if *seg_frames == 0 {
                    s.segments.pop_front();
                }
            } else {
                media_advance += (remaining as f64 / f64::from(AUDIO_SAMPLE_RATE)) * s.speed;
                current_speed = s.speed;
                break;
            }
        }
        s.active_speed = current_speed;
        if let Some(pts) = &mut s.head_pts {
            *pts += media_advance;
        }
        s.hw_delay = delay_secs.clamp(0.0, 0.5);
        s.last_callback = Some(Instant::now());
    } else {
        s.last_callback = None;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        ffi::c_void,
        sync::Mutex,
        time::{Duration, Instant},
    };

    use super::{AUDIO_SAMPLE_RATE, AudioShared, AudioSink, CHANNELS, audio_fill_callback};

    #[test]
    fn inactive_callback_preserves_preroll_until_playback_starts() {
        let mut sink = AudioSink::empty();
        sink.push_samples(&[0.5; 16], Some(3.0));
        let mut out = [1.0f32; 16];
        sink.fill_output(&mut out, 0.02);
        assert_eq!(out, [0.0; 16]);
        assert_eq!(sink.buffered_frames(), 8);
        assert_eq!(sink.clock(), Some(3.0));

        sink.set_active(true);
        assert_eq!(sink.clock(), Some(3.0));
        sink.fill_output(&mut out, 0.02);
        assert_eq!(out, [0.5; 16]);
        assert_eq!(sink.buffered_frames(), 0);
    }

    #[test]
    fn empty_ring_callback_clears_last_callback_instead_of_advancing_clock() {
        let shared = Box::new(Mutex::new(AudioShared {
            ring: VecDeque::new(),
            segments: VecDeque::new(),
            volume: 1.0,
            muted: false,
            speed: 1.0,
            active_speed: 1.0,
            head_pts: Some(12.5),
            hw_delay: 0.02,
            last_callback: Some(Instant::now() - Duration::from_millis(10)),
            active: true,
        }));
        let mut out = [1.0f32; 16];
        let userdata = (&*shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: userdata points to the live Mutex<AudioShared> and out has 8 stereo frames.
        unsafe {
            audio_fill_callback(userdata, out.as_mut_ptr(), 8, 0.02);
        }
        let state = shared.lock().expect("lock");
        assert!(state.last_callback.is_none());
        assert_eq!(state.head_pts, Some(12.5));
        assert!(out.iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn queued_samples_advance_pts_at_the_speed_they_were_stretched_with() {
        let half_sec = (AUDIO_SAMPLE_RATE / 2) as usize;
        let shared = Box::new(Mutex::new(AudioShared {
            ring: VecDeque::from(vec![0.25f32; half_sec * CHANNELS]),
            segments: VecDeque::from([(half_sec, 1.0)]),
            volume: 1.0,
            muted: false,
            speed: 3.0,
            active_speed: 1.0,
            head_pts: Some(10.0),
            hw_delay: 0.04,
            last_callback: None,
            active: true,
        }));
        let mut out = vec![0.0f32; half_sec * CHANNELS];
        let userdata = (&*shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: userdata points to the live Mutex<AudioShared> and out has half_sec stereo frames.
        unsafe {
            audio_fill_callback(userdata, out.as_mut_ptr(), half_sec as u32, 0.04);
        }
        let state = shared.lock().expect("lock");
        assert!(
            (state.head_pts.unwrap() - 10.5).abs() < 1e-6,
            "1.0x samples must advance PTS by 0.5s even after speed switched to 3.0x"
        );
        assert_eq!(state.active_speed, 1.0);
    }
}

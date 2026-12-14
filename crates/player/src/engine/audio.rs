use std::{
    collections::VecDeque,
    ffi::{c_int, c_void},
    sync::Mutex,
    time::Instant,
};

pub(super) const AUDIO_SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const MAX_RING_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize) * 2;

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
    volume: f32,
    muted: bool,
    speed: f64,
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
    pub(super) fn open() -> Option<Self> {
        let shared = Box::new(Mutex::new(AudioShared {
            ring: VecDeque::with_capacity(AUDIO_SAMPLE_RATE as usize * CHANNELS),
            volume: 1.0,
            muted: false,
            speed: 1.0,
            head_pts: None,
            hw_delay: 0.0,
            last_callback: None,
            active: true,
        }));
        let userdata = (&*shared as *const Mutex<AudioShared>)
            .cast_mut()
            .cast::<c_void>();
        // SAFETY: userdata stays pinned inside Box until rigili_audio_close stops the callback thread.
        let raw = unsafe { rigili_audio_open(AUDIO_SAMPLE_RATE, audio_fill_callback, userdata) };
        if raw.is_null() {
            return None;
        }
        Some(Self { raw, shared })
    }

    pub(super) fn set_active(&mut self, active: bool) {
        {
            let mut s = self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            s.active = active;
            s.last_callback = active.then(Instant::now);
        }
        // SAFETY: self.raw is valid.
        unsafe { rigili_audio_set_active(self.raw, c_int::from(active)) };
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
            s.head_pts = None;
            s.last_callback = None;
        }
        // SAFETY: self.raw is valid.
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
        self.buffered_frames() < MAX_RING_FRAMES / 2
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
        }
        let max_samples = MAX_RING_FRAMES * CHANNELS;
        let room = max_samples.saturating_sub(s.ring.len());
        let take = samples.len().min(room);
        s.ring.extend(samples[..take].iter().copied());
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
        let media = base + (elapsed - s.hw_delay) * s.speed;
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
    let gain = if s.muted { 0.0 } else { s.volume };
    let available = s.ring.len().min(dst.len());
    let consumed_frames = available / CHANNELS;
    let available_even = consumed_frames * CHANNELS;

    for sample in dst.iter_mut().take(available_even) {
        *sample = s.ring.pop_front().unwrap_or(0.0) * gain;
    }
    dst[available_even..].fill(0.0);

    let speed = s.speed;
    if consumed_frames > 0
        && let Some(pts) = &mut s.head_pts
    {
        *pts += (consumed_frames as f64 / f64::from(AUDIO_SAMPLE_RATE)) * speed;
    }
    s.hw_delay = delay_secs.clamp(0.0, 0.5);
    s.last_callback = Some(Instant::now());
}

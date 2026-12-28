use std::time::Instant;

const PLL_DEADBAND: f64 = 0.012;
const PLL_GAIN: f64 = 3.0;
const PLL_MIN_RATIO: f64 = 0.65;
const PLL_MAX_RATIO: f64 = 1.5;
const HARD_RESYNC_SECONDS: f64 = 2.5;
const DARK_OUTLINE_LUMA_THRESHOLD: f32 = 45.;

pub(super) fn outline_color_rgb(color_rgb: u32) -> u32 {
    let r = f32::from(((color_rgb >> 16) & 0xff) as u8);
    let g = f32::from(((color_rgb >> 8) & 0xff) as u8);
    let b = f32::from((color_rgb & 0xff) as u8);
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luminance < DARK_OUTLINE_LUMA_THRESHOLD {
        0x00ff_ffff
    } else {
        0x0000_0000
    }
}

#[derive(Clone, Copy)]
pub(super) struct DanmakuClock {
    media_time: f64,
    at: Instant,
    speed: f64,
    rate: f64,
    playing: bool,
}

impl DanmakuClock {
    pub(super) fn paused_at(time: f64) -> Self {
        Self {
            media_time: time,
            at: Instant::now(),
            speed: 1.,
            rate: 0.,
            playing: false,
        }
    }

    pub(super) fn playing(self) -> bool {
        self.playing
    }

    pub(super) fn speed(self) -> f64 {
        self.speed.max(0.01)
    }

    pub(super) fn set_playing(&mut self, playing: bool) {
        let now = Instant::now();
        self.media_time = self.time_at(now);
        self.at = now;
        self.playing = playing;
        self.rate = if playing { self.speed() } else { 0. };
    }

    pub(super) fn time(self) -> f64 {
        self.time_at(Instant::now())
    }

    pub(super) fn time_at(self, now: Instant) -> f64 {
        if self.playing {
            self.media_time + now.saturating_duration_since(self.at).as_secs_f64() * self.rate
        } else {
            self.media_time
        }
    }

    pub(super) fn anchor(&mut self, time: f64, speed: f64, playing: bool, at: Instant) {
        let base = speed.max(0.01);
        self.media_time = time;
        self.at = at;
        self.speed = base;
        self.rate = if playing { base } else { 0. };
        self.playing = playing;
    }

    pub(super) fn follow(&mut self, time: f64, speed: f64, playing: bool, at: Instant) -> bool {
        let base = speed.max(0.01);
        let current = self.time_at(at);
        if !playing {
            if self.playing {
                self.media_time = current;
                self.at = at;
                self.speed = base;
                self.rate = 0.;
                self.playing = false;
                return true;
            }
            if (time - current).abs() > HARD_RESYNC_SECONDS {
                self.anchor(time, base, false, at);
                return true;
            }
            self.speed = base;
            return false;
        }

        let err = time - current;
        if err.abs() > HARD_RESYNC_SECONDS {
            self.anchor(time, base, true, at);
            return true;
        }

        let next_rate = if err.abs() < PLL_DEADBAND {
            base
        } else {
            (base + err * PLL_GAIN).clamp(base * PLL_MIN_RATIO, base * PLL_MAX_RATIO)
        };
        let changed = !self.playing
            || (base - self.speed).abs() > 1e-3
            || (next_rate - self.rate).abs() > 0.01;
        if changed {
            self.media_time = current;
            self.at = at;
            self.speed = base;
            self.rate = next_rate;
            self.playing = true;
        }
        changed
    }
}

pub(super) fn scroll_x(
    width: f32,
    text_width: f32,
    start: f64,
    now: f64,
    scroll_seconds: f64,
) -> f32 {
    let elapsed = (now - start).max(0.) as f32;
    width - elapsed / scroll_seconds as f32 * (width + text_width)
}

pub(super) const MAX_LANES: usize = 32;

#[derive(Default)]
pub(super) struct Lanes([Option<(f32, f32)>; MAX_LANES]);

impl Lanes {
    pub(super) fn place(
        &mut self,
        lane: usize,
        width: f32,
        text_width: f32,
        x: f32,
        reverse: bool,
    ) -> Option<f32> {
        let x = if reverse { width - x - text_width } else { x };
        let right = x + text_width;
        if x > width || right < 0. {
            return None;
        }
        let span = self.0.get_mut(lane)?;
        *span = Some(match *span {
            Some((left, end)) if right + 10. <= left || x >= end + 10. => {
                (left.min(x), end.max(right))
            }
            Some(_) => return None,
            None => (x, right),
        });
        Some(x)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{DanmakuClock, Lanes, scroll_x};

    #[test]
    fn reverse_motion_and_lane_occupancy_use_the_drawn_width() {
        let mut lanes = Lanes::default();
        let x = scroll_x(800., 100., 0., 1., 4.);
        assert_eq!(lanes.place(0, 800., 100., x, true), Some(125.));
        assert_eq!(lanes.place(0, 800., 100., 200., false), None);
        assert_eq!(lanes.place(super::MAX_LANES, 800., 100., 200., false), None);
        assert_eq!(lanes.place(1, 800., 100., 200., false), Some(200.));
    }

    #[test]
    fn scrolling_crosses_the_whole_video() {
        assert!((scroll_x(1000., 200., 10., 10., 8.) - 1000.).abs() < 0.01);
        assert!((scroll_x(1000., 200., 10., 14., 8.) - 400.).abs() < 0.01);
        assert!((scroll_x(1000., 200., 10., 18., 8.) + 200.).abs() < 0.01);
    }

    #[test]
    fn the_clock_stays_continuous_across_jitter_and_speed_changes_and_snaps_on_large_seeks() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            rate: 1.,
            playing: true,
        };

        // Small jitter slews rate gently without jumping the rendered position.
        let t1 = at + Duration::from_millis(100);
        let before = clock.time_at(t1);
        clock.follow(10.06, 1., true, t1);
        assert!((clock.time_at(t1) - before).abs() < 1e-9);
        assert!(clock.rate < 1.0 && clock.rate >= 0.5);

        // Switching to 3x hold speed must not teleport even if target_time lags behind.
        let t2 = t1 + Duration::from_millis(50);
        let before_hold = clock.time_at(t2);
        clock.follow(before_hold - 0.18, 3., true, t2);
        assert!((clock.time_at(t2) - before_hold).abs() < 1e-9);
        assert!(clock.rate >= 1.5 && clock.rate < 3.0);

        // Releasing back to 1x must also preserve exact position continuity.
        let t3 = t2 + Duration::from_millis(100);
        let before_release = clock.time_at(t3);
        clock.follow(before_release + 0.15, 1., true, t3);
        assert!((clock.time_at(t3) - before_release).abs() < 1e-9);
        assert!(clock.rate > 1.0 && clock.rate <= 1.75);

        // Large external discontinuity (> 2.5s) still hard-resyncs.
        clock.follow(20., 1., true, t3);
        assert!((clock.time_at(t3) - 20.).abs() < 1e-6);
    }

    #[test]
    fn pausing_freezes_the_projected_clock_without_snapping_to_stale_samples() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            rate: 1.,
            playing: true,
        };
        let paused = at + Duration::from_millis(50);
        // Even if the engine sample trails by 40ms, pausing freezes at 10.05s.
        clock.follow(10.01, 1., false, paused);
        assert!((clock.time_at(paused + Duration::from_secs(2)) - 10.05).abs() < 1e-6);
    }
}

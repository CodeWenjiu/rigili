const CHANNELS: usize = 2;
const WINDOW_MS: usize = 24;
const OVERLAP_MS: usize = 6;
const SEARCH_MS: usize = 8;

/// Pitch-preserving stereo WSOLA time-stretcher for variable playback speed.
pub(super) struct TempoStretcher {
    sample_rate: usize,
    window_frames: usize,
    overlap_frames: usize,
    search_frames: usize,
    speed: f64,
    frac_err: f64,
    input: Vec<f32>,
    tail: Vec<f32>,
    has_tail: bool,
    output: Vec<f32>,
}

impl TempoStretcher {
    pub(super) fn new(sample_rate: u32) -> Self {
        let rate = (sample_rate as usize).max(8000);
        let window_frames = (rate * WINDOW_MS / 1000).max(256);
        let overlap_frames = (rate * OVERLAP_MS / 1000).clamp(64, window_frames / 3);
        let search_frames = (rate * SEARCH_MS / 1000).clamp(32, window_frames / 2);
        Self {
            sample_rate: rate,
            window_frames,
            overlap_frames,
            search_frames,
            speed: 1.0,
            frac_err: 0.0,
            input: Vec::with_capacity(window_frames * CHANNELS * 4),
            tail: vec![0.0; overlap_frames * CHANNELS],
            has_tail: false,
            output: Vec::new(),
        }
    }

    pub(super) fn set_speed(&mut self, speed: f64) {
        let clamped = speed.clamp(0.25, 4.0);
        if (self.speed - clamped).abs() > 1e-4 {
            self.speed = clamped;
        }
    }

    pub(super) fn set_sample_rate(&mut self, sample_rate: u32) {
        if self.sample_rate != sample_rate as usize {
            let speed = self.speed;
            *self = Self::new(sample_rate);
            self.speed = speed;
        }
    }

    pub(super) fn reset(&mut self) {
        self.frac_err = 0.0;
        self.input.clear();
        self.tail.fill(0.0);
        self.has_tail = false;
        self.output.clear();
    }

    pub(super) fn stretch<'a>(&'a mut self, interleaved_stereo: &'a [f32]) -> &'a [f32] {
        if interleaved_stereo.is_empty()
            || ((self.speed - 1.0).abs() < 1e-3 && self.input.is_empty() && !self.has_tail)
        {
            return interleaved_stereo;
        }
        self.output.clear();
        self.input.extend_from_slice(interleaved_stereo);
        self.process();
        &self.output
    }

    pub(super) fn buffered_input_seconds(&self) -> f64 {
        (self.input.len() / CHANNELS) as f64 / self.sample_rate as f64
    }

    fn process(&mut self) {
        let synth_hop = self.window_frames - self.overlap_frames;
        let max_hop = ((synth_hop as f64) * self.speed).ceil().max(1.0) as usize;
        let min_needed = (self.window_frames + self.search_frames).max(max_hop);

        while self.input.len() / CHANNELS >= min_needed {
            let best_offset = if self.has_tail {
                self.find_best_offset()
            } else {
                0
            };

            let start_sample = best_offset * CHANNELS;
            if self.has_tail {
                let ov = self.overlap_frames;
                let denom = ov as f32;
                for frame in 0..ov {
                    let fade_in = frame as f32 / denom;
                    let fade_out = 1.0 - fade_in;
                    let base_tail = frame * CHANNELS;
                    let base_in = start_sample + frame * CHANNELS;
                    self.output
                        .push(self.tail[base_tail] * fade_out + self.input[base_in] * fade_in);
                    self.output.push(
                        self.tail[base_tail + 1] * fade_out + self.input[base_in + 1] * fade_in,
                    );
                }
            } else {
                let end = start_sample + self.overlap_frames * CHANNELS;
                self.output
                    .extend_from_slice(&self.input[start_sample..end]);
                self.has_tail = true;
            }

            let mid_start = start_sample + self.overlap_frames * CHANNELS;
            let mid_end = start_sample + synth_hop * CHANNELS;
            self.output
                .extend_from_slice(&self.input[mid_start..mid_end]);

            let tail_start = mid_end;
            let tail_end = start_sample + self.window_frames * CHANNELS;
            self.tail.copy_from_slice(&self.input[tail_start..tail_end]);

            let exact_hop = (synth_hop as f64) * self.speed + self.frac_err;
            let analysis_hop = exact_hop.floor().max(1.0) as usize;
            self.frac_err = exact_hop - analysis_hop as f64;
            let consume_frames = analysis_hop.min(self.input.len() / CHANNELS);
            self.input.drain(..consume_frames * CHANNELS);
        }
    }

    fn find_best_offset(&self) -> usize {
        let max_offset = self
            .search_frames
            .min((self.input.len() / CHANNELS).saturating_sub(self.window_frames));
        let ov = self.overlap_frames;
        let step = 2usize;

        let mut best_offset = 0usize;
        let mut best_score = f32::NEG_INFINITY;

        for offset in (0..=max_offset).step_by(2) {
            let base = offset * CHANNELS;
            let mut dot = 0.0f32;
            let mut energy = 1e-6f32;
            let mut i = 0;
            while i < ov {
                let idx = i * CHANNELS;
                let tl = self.tail[idx];
                let tr = self.tail[idx + 1];
                let il = self.input[base + idx];
                let ir = self.input[base + idx + 1];
                dot += tl * il + tr * ir;
                energy += il * il + ir * ir;
                i += step;
            }
            let score = dot / energy.sqrt();
            if score > best_score {
                best_score = score;
                best_offset = offset;
            }
        }
        best_offset
    }
}

#[cfg(test)]
mod tests {
    use super::TempoStretcher;

    #[test]
    fn changing_rate_keeps_playback_speed_but_discards_old_samples() {
        let mut stretch = TempoStretcher::new(48_000);
        stretch.set_speed(2.);
        assert!(stretch.stretch(&[0.5; 512]).is_empty());
        stretch.set_sample_rate(96_000);
        assert_eq!(stretch.buffered_input_seconds(), 0.);
        let input = vec![0.25; 96_000 * 2];
        let output = stretch.stretch(&input);
        assert!((output.len() as f64 / input.len() as f64 - 0.5).abs() < 0.02);
        assert!(output.iter().all(|sample| (sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn unit_speed_passes_through_without_alteration() {
        let mut stretch = TempoStretcher::new(48_000);
        let samples = vec![0.25f32, -0.25, 0.5, -0.5, 0.75, -0.75];
        let out = stretch.stretch(&samples);
        assert!(std::ptr::eq(out, samples.as_slice()));
    }

    #[test]
    fn double_speed_halves_output_duration_and_keeps_amplitude_bounded() {
        let rate = 48_000;
        let mut stretch = TempoStretcher::new(rate);
        stretch.set_speed(2.0);

        let frames = rate as usize;
        let mut input = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin() * 0.5;
            input.push(v);
            input.push(v);
        }
        let out = stretch.stretch(&input);
        let out_frames = out.len() / 2;
        let ratio = out_frames as f64 / frames as f64;
        assert!(
            (ratio - 0.5).abs() < 0.08,
            "2x speed should output ~0.5x frames, got ratio={ratio:.3}"
        );
        assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn half_speed_doubles_output_duration() {
        let rate = 48_000;
        let mut stretch = TempoStretcher::new(rate);
        stretch.set_speed(0.5);

        let frames = rate as usize / 2;
        let mut input = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * std::f32::consts::PI * 220.0 * i as f32 / rate as f32).sin() * 0.4;
            input.push(v);
            input.push(v);
        }
        let out_frames = stretch.stretch(&input).len() / 2;
        let ratio = out_frames as f64 / frames as f64;
        assert!(
            (ratio - 2.0).abs() < 0.15,
            "0.5x speed should output ~2x frames, got ratio={ratio:.3}"
        );
    }
}

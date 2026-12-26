//! Pure-Rust WSOLA (Waveform Similarity Overlap-Add) pitch-preserving time stretcher.
//!
//! Stretches or compresses interleaved `f32` PCM audio across `0.5x..=2.0x`
//! without changing pitch. Operates at unity speed (`1.0x`) with zero-latency
//! passthrough.
use std::f32::consts::PI;

/// Nominal analysis window size (ms). Must yield an even number of frames.
const WINDOW_MS: u32 = 40;
/// Search radius around the nominal read position (ms).
const SEARCH_MS: u32 = 12;
/// Stride used during the coarse cross-correlation pass.
const COARSE_STEP: usize = 4;

/// Pitch-preserving time stretcher for interleaved `f32` PCM frames.
pub struct Wsola {
    sample_rate: u32,
    channels: usize,
    speed: f64,
    /// Even window length in frames (`W = 2 * hop`).
    window_len: usize,
    /// Synthesis hop length in frames (`Hs = W / 2`).
    hop_len: usize,
    /// Search tolerance radius in frames (`delta`).
    search_radius: usize,
    /// Periodic Hann window of length `window_len` (`hann[i] + hann[i + hop] == 1`).
    hann: Vec<f32>,
    /// Unprocessed interleaved input samples.
    in_buf: Vec<f32>,
    /// Mono mirror of `in_buf` (one sample per frame) for fast correlation.
    mono_buf: Vec<f32>,
    /// Pending tail from the previous window (`hop_len * channels`).
    overlap: Vec<f32>,
    /// Natural mono continuation immediately after the previous chosen window (`hop_len`).
    template: Vec<f32>,
    /// Fractional analysis read position in frames inside `in_buf`.
    exact_pos: f64,
    /// Whether `overlap` and `template` hold active state.
    primed: bool,
}

impl Wsola {
    /// Creates a new stretcher for interleaved PCM at `sample_rate` and `channels`.
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let sample_rate = sample_rate.max(1);
        let channels = channels.max(1);
        let window_len = ((sample_rate as usize * WINDOW_MS as usize / 1000) / 2 * 2).max(64);
        let hop_len = window_len / 2;
        let search_radius = (sample_rate as usize * SEARCH_MS as usize / 1000).max(16);
        let hann = (0..window_len)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / window_len as f32).cos()))
            .collect();
        Self {
            sample_rate,
            channels,
            speed: 1.0,
            window_len,
            hop_len,
            search_radius,
            hann,
            in_buf: Vec::new(),
            mono_buf: Vec::new(),
            overlap: Vec::new(),
            template: Vec::new(),
            exact_pos: 0.0,
            primed: false,
        }
    }

    /// Sets the playback speed multiplier, clamped to `0.5..=2.0`.
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = if speed.is_finite() {
            speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
    }

    /// Returns the current playback speed multiplier.
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Clears all buffered audio and overlap state (used on seek).
    pub fn reset(&mut self) {
        self.in_buf.clear();
        self.mono_buf.clear();
        self.overlap.clear();
        self.template.clear();
        self.exact_pos = 0.0;
        self.primed = false;
    }

    /// Approximate duration (seconds) of input audio held inside the stretcher
    /// that has not yet been emitted.
    pub fn buffered_input_secs(&self) -> f64 {
        let in_frames = self.mono_buf.len();
        let pending = (in_frames as f64 - self.exact_pos).max(0.0);
        pending / self.sample_rate as f64
    }

    /// Appends interleaved input frames and writes any ready stretched frames to `out`.
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        let unity = (self.speed - 1.0).abs() < 1e-4;
        if unity && !self.primed && self.in_buf.is_empty() {
            out.extend_from_slice(samples);
            return;
        }

        let usable = samples.len() - (samples.len() % self.channels);
        if usable > 0 {
            self.in_buf.extend_from_slice(&samples[..usable]);
            let ch_scale = 1.0 / self.channels as f32;
            for frame in samples[..usable].chunks_exact(self.channels) {
                let sum: f32 = frame.iter().copied().sum();
                self.mono_buf.push(sum * ch_scale);
            }
        }

        if unity {
            self.exit_to_passthrough(out);
            return;
        }

        let chs = self.channels;
        if !self.primed {
            if self.mono_buf.len() < self.window_len {
                return;
            }
            // Emit the opening hop directly and save the falling half-window as overlap.
            out.extend_from_slice(&self.in_buf[..self.hop_len * chs]);
            self.save_overlap_and_template(0);
            self.primed = true;
            self.exact_pos = self.hop_len as f64 * self.speed;
        }

        loop {
            let center = self.exact_pos.round().max(0.0) as usize;
            let search_end = center + self.search_radius;
            if self.mono_buf.len() < search_end + self.window_len {
                break;
            }
            let search_start = center.saturating_sub(self.search_radius);
            let max_offset = self.mono_buf.len() - self.window_len;
            let best_offset = self.find_best_offset(
                search_start.min(max_offset),
                search_end.min(max_offset),
                center.min(max_offset),
            );
            self.emit_hop(best_offset, out);
            self.save_overlap_and_template(best_offset);
            self.exact_pos += self.hop_len as f64 * self.speed;

            if self.exact_pos > (self.search_radius + self.window_len) as f64 {
                let drain = (self.exact_pos as usize)
                    .saturating_sub(self.search_radius)
                    .min(self.mono_buf.len());
                self.in_buf.drain(..drain * chs);
                self.mono_buf.drain(..drain);
                self.exact_pos -= drain as f64;
            }
        }
    }

    /// Emits remaining buffered audio at EOF (honoring the active speed) and resets state.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        let unity = (self.speed - 1.0).abs() < 1e-4;
        if unity && !self.primed {
            out.extend_from_slice(&self.in_buf);
            self.reset();
            return;
        }

        // Prime short clips that never accumulated a full window.
        if !self.primed {
            let in_frames = self.mono_buf.len();
            if in_frames == 0 {
                self.reset();
                return;
            }
            if unity || in_frames < 2 {
                out.extend_from_slice(&self.in_buf);
                self.reset();
                return;
            }
            let out_frames = ((in_frames as f64 / self.speed).round() as usize).max(1);
            let chs = self.channels;
            out.reserve(out_frames * chs);
            for i in 0..out_frames {
                let src_pos = (i as f64 * self.speed).min((in_frames - 1) as f64);
                let idx0 = src_pos.floor() as usize;
                let idx1 = (idx0 + 1).min(in_frames - 1);
                let frac = (src_pos - idx0 as f64) as f32;
                for ch in 0..chs {
                    let s0 = self.in_buf[idx0 * chs + ch];
                    let s1 = self.in_buf[idx1 * chs + ch];
                    out.push(s0 + (s1 - s0) * frac);
                }
            }
            self.reset();
            return;
        }

        // Drain as many full aligned hops as remain by relaxing the search radius near EOF.
        let chs = self.channels;
        while self.mono_buf.len() >= self.window_len {
            let center = self.exact_pos.round().max(0.0) as usize;
            let max_offset = self.mono_buf.len() - self.window_len;
            if center > max_offset {
                break;
            }
            let search_start = center.saturating_sub(self.search_radius).min(max_offset);
            let search_end = (center + self.search_radius).min(max_offset);
            let best_offset = self.find_best_offset(search_start, search_end, center);
            self.emit_hop(best_offset, out);
            self.save_overlap_and_template(best_offset);
            self.exact_pos += self.hop_len as f64 * self.speed;
        }

        // What is left lasts this long at the active speed. The overlap may reach
        // past it, as it does when a hop has just used up the input.
        let left = (self.mono_buf.len() as f64 - self.exact_pos).max(0.0) / self.speed;
        let end = out.len() + left.round() as usize * chs;

        // Blend the final overlap with remaining input frames if available so
        // the clip finishes smoothly instead of dropping the tail.
        let center = self.exact_pos.round().max(0.0) as usize;
        if self.mono_buf.len() > center && !self.overlap.is_empty() {
            let avail = (self.mono_buf.len() - center).min(self.hop_len);
            let base = center * chs;
            out.reserve(self.hop_len * chs);
            for i in 0..self.hop_len {
                let ov_row = i * chs;
                if i < avail {
                    let w = self.hann[i];
                    let in_row = base + i * chs;
                    for ch in 0..chs {
                        out.push(self.overlap[ov_row + ch] + self.in_buf[in_row + ch] * w);
                    }
                } else {
                    for ch in 0..chs {
                        out.push(self.overlap[ov_row + ch]);
                    }
                }
            }
            let tail_start = (center + avail) * chs;
            if tail_start < self.in_buf.len() {
                out.extend_from_slice(&self.in_buf[tail_start..]);
            }
        } else if !self.overlap.is_empty() {
            out.extend_from_slice(&self.overlap);
        }
        out.truncate(end);
        self.reset();
    }

    /// Smoothly blends out of overlap state back to zero-latency `1.0x` passthrough.
    fn exit_to_passthrough(&mut self, out: &mut Vec<f32>) {
        if !self.primed {
            out.extend_from_slice(&self.in_buf);
            self.reset();
            return;
        }
        let center = self.exact_pos.round().max(0.0) as usize;
        let required = center + self.search_radius + self.hop_len;
        if self.mono_buf.len() < required {
            // Wait for a few more frames so we can pick a phase-aligned exit point.
            return;
        }
        let max_offset = self.mono_buf.len() - self.hop_len;
        let search_start = center.saturating_sub(self.search_radius).min(max_offset);
        let search_end = (center + self.search_radius).min(max_offset);
        let best_offset = self.find_best_offset(search_start, search_end, center.min(max_offset));
        self.emit_hop(best_offset, out);
        let tail_start = (best_offset + self.hop_len) * self.channels;
        out.extend_from_slice(&self.in_buf[tail_start..]);
        self.reset();
    }

    /// Overlap-adds `overlap` with the rising half-window at `offset`.
    fn emit_hop(&self, offset: usize, out: &mut Vec<f32>) {
        let chs = self.channels;
        let base = offset * chs;
        out.reserve(self.hop_len * chs);
        for i in 0..self.hop_len {
            let w = self.hann[i];
            let ov_row = i * chs;
            let in_row = base + i * chs;
            for ch in 0..chs {
                out.push(self.overlap[ov_row + ch] + self.in_buf[in_row + ch] * w);
            }
        }
    }

    /// Stores the falling half-window at `offset + hop_len` for the next hop.
    fn save_overlap_and_template(&mut self, offset: usize) {
        let chs = self.channels;
        let src_frame = offset + self.hop_len;
        let src_sample = src_frame * chs;
        self.overlap.resize(self.hop_len * chs, 0.0);
        for i in 0..self.hop_len {
            let w = self.hann[self.hop_len + i];
            let dst_row = i * chs;
            let in_row = src_sample + i * chs;
            for ch in 0..chs {
                self.overlap[dst_row + ch] = self.in_buf[in_row + ch] * w;
            }
        }
        self.template.clear();
        self.template
            .extend_from_slice(&self.mono_buf[src_frame..src_frame + self.hop_len]);
    }

    /// Two-stage coarse-to-fine normalized cross-correlation search.
    fn find_best_offset(&self, start: usize, end: usize, fallback: usize) -> usize {
        if start >= end {
            return start;
        }
        let template_energy_coarse: f32 = self
            .template
            .iter()
            .step_by(COARSE_STEP)
            .map(|&s| s * s)
            .sum();
        if template_energy_coarse < 1e-12 {
            return fallback;
        }

        let mut best_coarse = fallback.clamp(start, end);
        let mut best_score = f32::NEG_INFINITY;
        for offset in (start..=end).step_by(COARSE_STEP) {
            let score = self.correlation(offset, COARSE_STEP, template_energy_coarse);
            if score > best_score {
                best_score = score;
                best_coarse = offset;
            }
        }

        let template_energy: f32 = self.template.iter().map(|&s| s * s).sum();
        if template_energy < 1e-12 {
            return fallback;
        }

        let fine_start = best_coarse.saturating_sub(COARSE_STEP).max(start);
        let fine_end = (best_coarse + COARSE_STEP).min(end);
        let mut best_offset = best_coarse;
        let mut best_fine_score = f32::NEG_INFINITY;
        for offset in fine_start..=fine_end {
            let score = self.correlation(offset, 1, template_energy);
            if score > best_fine_score {
                best_fine_score = score;
                best_offset = offset;
            }
        }
        if best_fine_score.is_finite() {
            best_offset
        } else {
            fallback
        }
    }

    fn correlation(&self, offset: usize, step: usize, template_energy: f32) -> f32 {
        let mut dot = 0.0_f32;
        let mut cand_energy = 0.0_f32;
        let cand = &self.mono_buf[offset..offset + self.hop_len];
        let mut i = 0;
        while i < self.hop_len {
            let a = self.template[i];
            let b = cand[i];
            dot += a * b;
            cand_energy += b * b;
            i += step;
        }
        let denom = (template_energy * cand_energy).sqrt();
        if denom < 1e-12 {
            f32::NEG_INFINITY
        } else {
            dot / denom
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo_sine(sample_rate: u32, hz: f32, secs: f32) -> Vec<f32> {
        let frames = (sample_rate as f32 * secs) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = 0.5 * (2.0 * PI * hz * i as f32 / sample_rate as f32).sin();
            out.push(s);
            out.push(s);
        }
        out
    }

    fn dominant_hz(samples: &[f32], channels: usize, sample_rate: u32) -> f32 {
        // Goertzel / DFT sweep around the signal band on the mono mix.
        let mono: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|c| c.iter().sum::<f32>() / channels as f32)
            .collect();
        // Skip the very first/last edge frames.
        let slice = if mono.len() > 2048 {
            &mono[512..mono.len() - 512]
        } else {
            &mono[..]
        };
        let n = slice.len().min(16_384);
        let slice = &slice[..n];
        let mut best_hz = 0.0_f32;
        let mut best_mag = 0.0_f32;
        for step in 100..=1000 {
            let hz = step as f32;
            let omega = 2.0 * PI * hz / sample_rate as f32;
            let (mut re, mut im) = (0.0_f32, 0.0_f32);
            for (i, &s) in slice.iter().enumerate() {
                let (sin, cos) = (omega * i as f32).sin_cos();
                re += s * cos;
                im -= s * sin;
            }
            let mag = re.hypot(im);
            if mag > best_mag {
                best_mag = mag;
                best_hz = hz;
            }
        }
        best_hz
    }

    #[test]
    fn test_unity_speed_is_bit_exact_passthrough() {
        let input = stereo_sine(48_000, 440.0, 0.2);
        let mut wsola = Wsola::new(48_000, 2);
        let mut out = Vec::new();
        wsola.push(&input, &mut out);
        wsola.flush(&mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn test_stretch_preserves_pitch_and_scales_duration() {
        let sr = 48_000;
        let input = stereo_sine(sr, 440.0, 1.0);
        for speed in [0.5, 1.25, 1.5, 2.0] {
            let mut wsola = Wsola::new(sr, 2);
            wsola.set_speed(speed);
            let mut out = Vec::new();
            for chunk in input.chunks(1024 * 2) {
                wsola.push(chunk, &mut out);
            }
            wsola.flush(&mut out);

            let out_secs = (out.len() / 2) as f64 / sr as f64;
            let expected = 1.0 / speed;
            assert!(
                (out_secs - expected).abs() / expected < 0.05,
                "speed {speed}: got {out_secs:.3}s, expected {expected:.3}s"
            );
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.05));
            for frame in out.chunks_exact(2) {
                assert!((frame[0] - frame[1]).abs() < 1e-6);
            }
            let hz = dominant_hz(&out, 2, sr);
            assert!(
                (hz - 440.0).abs() <= 15.0,
                "speed {speed}: dominant frequency {hz} Hz"
            );
        }
    }

    #[test]
    fn test_reset_clears_state_and_speed_transition_returns_to_passthrough() {
        let sr = 44_100;
        let input = stereo_sine(sr, 440.0, 0.5);
        let mut wsola = Wsola::new(sr, 2);
        wsola.set_speed(1.5);
        let mut out = Vec::new();
        wsola.push(&input[..4096 * 2], &mut out);
        assert!(wsola.primed);

        wsola.set_speed(1.0);
        wsola.push(&input[4096 * 2..], &mut out);
        assert!(!wsola.primed);

        wsola.set_speed(0.75);
        wsola.push(&input, &mut out);
        wsola.reset();
        assert!(!wsola.primed);
        assert!(wsola.in_buf.is_empty());
        assert_eq!(wsola.buffered_input_secs(), 0.0);
    }

    #[test]
    fn test_flush_ends_where_the_input_does() {
        // One window: at 2x its first half is all there is to play.
        let mut wsola = Wsola::new(48_000, 2);
        wsola.set_speed(2.0);
        let mut out = Vec::new();
        wsola.push(&stereo_sine(48_000, 440.0, 0.04), &mut out);
        wsola.flush(&mut out);
        assert_eq!(out.len(), 960 * 2);
    }

    #[test]
    fn test_short_unprimed_clip_scales_duration_at_non_unity_speed() {
        let sr = 48_000;
        let input = stereo_sine(sr, 440.0, 0.01); // 480 frames (< 1920-frame window)
        for speed in [0.5, 2.0] {
            let mut wsola = Wsola::new(sr, 2);
            wsola.set_speed(speed);
            let mut out = Vec::new();
            wsola.push(&input, &mut out);
            assert!(!wsola.primed);
            wsola.flush(&mut out);
            let in_frames = input.len() / 2;
            let out_frames = out.len() / 2;
            let expected = (in_frames as f64 / speed).round() as usize;
            assert!(
                out_frames.abs_diff(expected) <= 2,
                "speed {speed}: got {out_frames} frames, expected {expected}"
            );
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        }
    }
}

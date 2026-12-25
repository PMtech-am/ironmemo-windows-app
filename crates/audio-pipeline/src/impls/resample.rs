//! Sample-rate conversion on rubato 5.1.1 with a tiny adjustable ratio for clock-drift correction. Input rates
//! from 32 to 48 kHz use the asynchronous polynomial resampler (`Async::new_poly`, septic interpolation — cheap,
//! docs/04 §6); below 32 kHz (hands-free microphones at 8 or 16 kHz) and above 48 kHz (96 / 192 kHz devices) a
//! windowed-sinc filter (`Async::new_sinc`, D63): the polynomial left images of 3 kHz speech 19 dB below the tone
//! when it upsampled 8 kHz, and folded everything above 24 kHz back into the audible band at full level when it
//! downsampled (measured in tests/resample.rs).
//!
//! The converter is delay-compensated: the interpolator's startup delay is trimmed (to the nearest output frame,
//! D63) and [`Resampler::flush`] emits the tail, so N input frames become round(N x ratio) output frames that line
//! up with the input in time. The mixer relies on this to place resampled audio by the capture timestamps of the input blocks.
//! Equal input and output rates pass samples through untouched until a ratio adjustment is requested.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable as _, Async, FixedAsync, Indexing, PolynomialDegree, Resampler as _, SincInterpolationParameters, WindowFunction};

use crate::{PipelineError, Resampler, Result};

/// Widest ratio adjustment accepted by [`Resampler::set_ratio_adjust`] (±1 %; the policy uses ±0.1 %).
pub const MAX_RATIO_ADJUST: f64 = 1.01;
const MIN_RATE: u32 = 1_000;
const MAX_RATE: u32 = 768_000;
const MAX_CHANNELS: u16 = 32;
/// Input rates in `[POLY_MIN_RATE, POLY_MAX_RATE]` use the polynomial resampler, all others the sinc filter (D63).
const POLY_MIN_RATE: u32 = 32_000;
const POLY_MAX_RATE: u32 = 48_000;
/// Windowed-sinc filter length (rubato's recommended starting point; the cutoff is chosen automatically for it).
const SINC_LEN: usize = 256;

/// [`Resampler`] implementation (see the module documentation).
pub struct RubatoResampler {
    input_rate: u32,
    output_rate: u32,
    channels: u16,
    ratio_adjust: f64,
    engine: Option<Box<Converter>>,
}

struct Converter {
    rs: Async<f32>,
    /// Input frames between the first output frame's input position and one output step, see [`startup_trim`].
    lead: f64,
    channels: usize,
    pending: Vec<f32>,
    out_buf: Vec<f32>,
    trim: usize,
    expected_out: f64,
    produced: u64,
}

/// Output frames to drop at the start so that the output lines up with the input, rounded to the nearest frame (D63).
/// From rubato 5.1.1's source (`init_last_index`, `step_index`, the sinc table offset), checked with tones in
/// tests/resample.rs: the first output frame shows the input at `1/r - lead` input frames, r being the output/input
/// ratio and `lead` half the interpolator length (septic polynomial: 4) or, for the sinc filter, half its length less
/// one table step (128 - 1/128). The exact delay is `lead * r - 1` output frames; rounding leaves under half an output
/// frame for every rate. rubato's own `output_delay()` (`points * r / 2`, truncated) left the output up to one frame
/// early: a whole frame at 8, 16 and 32 kHz, 0.65 of a frame at 44.1 kHz.
fn startup_trim(rs: &Async<f32>, lead: f64) -> usize {
    (lead * rs.resample_ratio() - 1.0).round().max(0.0) as usize
}

fn resample_err(e: impl std::fmt::Display) -> PipelineError {
    PipelineError::Format(format!("resampler: {e}"))
}

impl Converter {
    fn new(input_rate: u32, output_rate: u32, channels: u16) -> Result<Self> {
        let ratio = f64::from(output_rate) / f64::from(input_rate);
        let chunk = (input_rate / 100).max(64) as usize;
        let (rs, lead) = if (POLY_MIN_RATE..=POLY_MAX_RATE).contains(&input_rate) {
            let degree = PolynomialDegree::Septic;
            let lead = degree.nbr_points() as f64 / 2.0;
            (Async::<f32>::new_poly(ratio, MAX_RATIO_ADJUST, degree, chunk, usize::from(channels), FixedAsync::Input), lead)
        } else {
            let params = SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2);
            let lead = SINC_LEN as f64 / 2.0 - 1.0 / params.oversampling_factor as f64;
            (Async::<f32>::new_sinc(ratio, MAX_RATIO_ADJUST, &params, chunk, usize::from(channels), FixedAsync::Input), lead)
        };
        let rs = rs.map_err(resample_err)?;
        let out_len = rs.output_frames_max() * usize::from(channels);
        let trim = startup_trim(&rs, lead);
        Ok(Self {
            rs,
            lead,
            channels: usize::from(channels),
            pending: Vec::with_capacity(chunk * usize::from(channels) * 2),
            out_buf: vec![0.0; out_len],
            trim,
            expected_out: 0.0,
            produced: 0,
        })
    }

    /// Run one chunk. `partial = Some(n)` feeds only `n` real frames (the rest is silence).
    /// Returns the number of output frames appended to `out` after trimming the startup delay.
    fn run_chunk(&mut self, partial: Option<usize>, out: &mut Vec<f32>) -> Result<usize> {
        let ch = self.channels;
        let needed = self.rs.input_frames_next();
        let real_frames = partial.unwrap_or(needed);
        let out_frames = self.rs.output_frames_next();
        if self.out_buf.len() < out_frames * ch {
            self.out_buf.resize(out_frames * ch, 0.0);
        }
        let ratio = self.rs.resample_ratio();
        let indexing = partial.map(|n| Indexing::new().partial_len(n));
        let (_, n_out) = {
            let input = InterleavedSlice::new(&self.pending[..real_frames * ch], ch, real_frames).map_err(resample_err)?;
            let mut output = InterleavedSlice::new_mut(&mut self.out_buf[..out_frames * ch], ch, out_frames).map_err(resample_err)?;
            self.rs.process_into_buffer(&input, &mut output, indexing.as_ref()).map_err(resample_err)?
        };
        self.pending.drain(..real_frames * ch);
        self.expected_out += real_frames as f64 * ratio;
        let skip = self.trim.min(n_out);
        self.trim -= skip;
        out.extend_from_slice(&self.out_buf[skip * ch..n_out * ch]);
        let delivered = n_out - skip;
        self.produced += delivered as u64;
        Ok(delivered)
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        self.pending.extend_from_slice(input);
        while self.pending.len() / self.channels >= self.rs.input_frames_next() {
            self.run_chunk(None, out)?;
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<f32>, ratio_adjust: f64) -> Result<()> {
        let ch = self.channels;
        let left = self.pending.len() / ch;
        let mut tail = Vec::new();
        if left > 0 {
            self.run_chunk(Some(left), &mut tail)?;
        }
        let target = self.expected_out.round() as u64;
        let mut guard = 0;
        while self.produced < target && guard < 64 {
            self.run_chunk(Some(0), &mut tail)?;
            guard += 1;
        }
        let overshoot = (self.produced.saturating_sub(target)) as usize;
        let keep = tail.len() / ch - overshoot.min(tail.len() / ch);
        out.extend_from_slice(&tail[..keep * ch]);
        self.reset(ratio_adjust)
    }

    fn reset(&mut self, ratio_adjust: f64) -> Result<()> {
        self.rs.reset();
        if (ratio_adjust - 1.0).abs() > f64::EPSILON {
            self.rs.set_resample_ratio_relative(ratio_adjust, false).map_err(resample_err)?;
        }
        self.pending.clear();
        self.trim = startup_trim(&self.rs, self.lead);
        self.expected_out = 0.0;
        self.produced = 0;
        Ok(())
    }
}

impl RubatoResampler {
    /// Converter from `input_rate` to `output_rate` for interleaved audio with `channels` channels.
    pub fn new(input_rate: u32, output_rate: u32, channels: u16) -> Result<Self> {
        for rate in [input_rate, output_rate] {
            if !(MIN_RATE..=MAX_RATE).contains(&rate) {
                return Err(PipelineError::InvalidArgument(format!("sample rate {rate} Hz out of range")));
            }
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(PipelineError::InvalidArgument(format!("channel count {channels} out of range")));
        }
        let engine = if input_rate == output_rate { None } else { Some(Box::new(Converter::new(input_rate, output_rate, channels)?)) };
        Ok(Self { input_rate, output_rate, channels, ratio_adjust: 1.0, engine })
    }

    /// Current ratio adjustment factor (1.0 = nominal).
    pub fn ratio_adjust(&self) -> f64 {
        self.ratio_adjust
    }
}

impl Resampler for RubatoResampler {
    fn input_rate(&self) -> u32 {
        self.input_rate
    }

    fn output_rate(&self) -> u32 {
        self.output_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()> {
        if !input.len().is_multiple_of(usize::from(self.channels)) {
            return Err(PipelineError::InvalidArgument(format!(
                "{} samples are not a whole number of {}-channel frames",
                input.len(),
                self.channels
            )));
        }
        match self.engine.as_mut() {
            Some(engine) => engine.process(input, out),
            None => {
                out.extend_from_slice(input);
                Ok(())
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<f32>) -> Result<()> {
        let adjust = self.ratio_adjust;
        match self.engine.as_mut() {
            Some(engine) => engine.flush(out, adjust),
            None => Ok(()),
        }
    }

    fn set_ratio_adjust(&mut self, factor: f64) -> Result<()> {
        if !factor.is_finite() || !(1.0 / MAX_RATIO_ADJUST..=MAX_RATIO_ADJUST).contains(&factor) {
            return Err(PipelineError::InvalidArgument(format!("ratio adjustment {factor} out of range")));
        }
        if self.engine.is_none() {
            if (factor - 1.0).abs() <= f64::EPSILON {
                self.ratio_adjust = 1.0;
                return Ok(());
            }
            self.engine = Some(Box::new(Converter::new(self.input_rate, self.output_rate, self.channels)?));
        }
        if let Some(engine) = self.engine.as_mut() {
            engine.rs.set_resample_ratio_relative(factor, true).map_err(resample_err)?;
        }
        self.ratio_adjust = factor;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_rates_pass_through_exactly() {
        let mut r = RubatoResampler::new(48_000, 48_000, 2).expect("resampler");
        let input: Vec<f32> = (0..960).map(|i| i as f32 / 960.0).collect();
        let mut out = Vec::new();
        r.process(&input, &mut out).expect("process");
        r.flush(&mut out).expect("flush");
        assert_eq!(out, input);
        assert!(r.process(&[0.0; 3], &mut out).is_err(), "odd sample count for stereo");
    }

    #[test]
    fn upsampling_produces_the_exact_frame_count_after_flush() {
        let mut r = RubatoResampler::new(16_000, 48_000, 1).expect("resampler");
        let input = vec![0.25f32; 16_000];
        let mut out = Vec::new();
        for chunk in input.chunks(333) {
            r.process(chunk, &mut out).expect("process");
        }
        r.flush(&mut out).expect("flush");
        assert_eq!(out.len(), 48_000);
        // DC is preserved away from the edges.
        assert!(out[1_000..47_000].iter().all(|v| (v - 0.25).abs() < 1e-3));
        // the converter is reusable after a flush
        let mut again = Vec::new();
        r.process(&input[..1_600], &mut again).expect("process");
        r.flush(&mut again).expect("flush");
        assert_eq!(again.len(), 4_800);
    }

    #[test]
    fn ratio_adjustment_is_bounded_and_switches_passthrough_to_conversion() {
        let mut r = RubatoResampler::new(48_000, 48_000, 1).expect("resampler");
        assert!(r.set_ratio_adjust(1.5).is_err());
        assert!(r.set_ratio_adjust(f64::NAN).is_err());
        r.set_ratio_adjust(1.0).expect("nominal");
        r.set_ratio_adjust(1.001).expect("drift");
        assert!((r.ratio_adjust() - 1.001).abs() < 1e-12);
        let mut out = Vec::new();
        r.process(&vec![0.1f32; 48_000], &mut out).expect("process");
        r.flush(&mut out).expect("flush");
        let expected = 48_048i64;
        assert!((out.len() as i64 - expected).abs() <= 48, "got {} frames", out.len());
    }
}

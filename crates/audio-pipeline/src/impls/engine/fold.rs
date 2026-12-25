//! Microphone channel fold (decision D52): a capture endpoint with two or more channels becomes one mono channel.
//!
//! Plain averaging fails on real hardware. Some laptop arrays wire one digital microphone in opposite phase, and the
//! average cancels the voice almost completely (Chromium issue 524030521; Linux HD-audio notes on "phase-inverted
//! digital mics"); a mono microphone exposed as stereo with one empty channel loses 6 dB. The fold keeps smoothed
//! channel energies and cross-products and decides per channel: add it, subtract it (opposite phase to the loudest
//! channel) or leave it out (more than 30 dB below the loudest). Decisions move only with hysteresis and only on blocks
//! with signal, so a layout once found stays put through pauses; a discontinuity (another device, a reopened stream,
//! a new rate) starts over.

/// Smoothing time constant of the channel statistics.
const TAU_SECS: f64 = 1.0;
/// Blocks whose loudest channel is quieter than this RMS (about -60 dBFS) do not move the statistics.
const SIGNAL_FLOOR_RMS: f64 = 0.001;
/// A channel correlated below this with the reference channel is in opposite phase ...
const INVERT_BELOW: f64 = -0.3;
/// ... until its correlation rises above this again.
const INVERT_CLEAR_ABOVE: f64 = 0.0;
/// A channel this far below the reference (dB) is left out ...
const DEAD_BELOW_DB: f64 = -30.0;
/// ... until it comes back above this.
const DEAD_CLEAR_DB: f64 = -24.0;
/// Another channel becomes the reference only when it is this much louder (energy ratio, 3 dB).
const REFERENCE_SWITCH: f64 = 2.0;
/// The statistics see the channels through a DC blocker with this cutoff (D56): a constant offset (common on
/// USB microphones) would otherwise make an empty channel look alive and skew the correlation.
const DC_CUTOFF_HZ: f64 = 20.0;

/// How one channel enters the mono mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelUse {
    Add,
    Subtract,
    Skip,
}

/// State of the fold for one capture stream (also used by the microphone self-test, D55).
#[derive(Debug, Default)]
pub struct MicFold {
    channels: usize,
    /// Smoothed energy per channel.
    energy: Vec<f64>,
    /// Smoothed cross-products, `cross[j * channels + k]`.
    cross: Vec<f64>,
    uses: Vec<ChannelUse>,
    reference: usize,
    block: Vec<f64>,
    /// DC blocker state per channel (last input, last output) and the current filtered frame.
    dc_in: Vec<f64>,
    dc_out: Vec<f64>,
    filtered: Vec<f64>,
}

impl MicFold {
    /// Forget everything (another device, a reopened stream, a new sample rate).
    pub fn reset(&mut self) {
        self.channels = 0;
    }

    /// How each channel is used right now.
    pub fn uses(&self) -> &[ChannelUse] {
        &self.uses
    }

    fn start(&mut self, channels: usize) {
        self.channels = channels;
        self.energy = vec![0.0; channels];
        self.cross = vec![0.0; channels * channels];
        self.uses = vec![ChannelUse::Add; channels];
        self.reference = 0;
        self.block = vec![0.0; channels * channels];
        self.dc_in = vec![0.0; channels];
        self.dc_out = vec![0.0; channels];
        self.filtered = vec![0.0; channels];
    }

    /// Fold `interleaved` (`channels` >= 2, non-finite samples count as silence) into `out` (appended).
    pub fn fold(&mut self, interleaved: &[f32], channels: usize, rate: u32, out: &mut Vec<f32>) {
        if channels != self.channels {
            self.start(channels);
        }
        let frames = interleaved.len() / channels;
        if frames == 0 {
            return;
        }
        let finite = |v: f32| if v.is_finite() { f64::from(v) } else { 0.0 };
        let pole = (-2.0 * std::f64::consts::PI * DC_CUTOFF_HZ / f64::from(rate.max(1))).exp();
        self.block.iter_mut().for_each(|v| *v = 0.0);
        for frame in interleaved.chunks_exact(channels) {
            for (j, &sample) in frame.iter().enumerate() {
                let x = finite(sample);
                let y = x - self.dc_in[j] + pole * self.dc_out[j];
                self.dc_in[j] = x;
                self.dc_out[j] = y;
                self.filtered[j] = y;
            }
            for j in 0..channels {
                let xj = self.filtered[j];
                for k in j..channels {
                    self.block[j * channels + k] += xj * self.filtered[k];
                }
            }
        }
        let loudest = (0..channels).map(|k| self.block[k * channels + k]).fold(0.0, f64::max);
        if (loudest / frames as f64).sqrt() >= SIGNAL_FLOOR_RMS {
            let alpha = (-(frames as f64) / (f64::from(rate.max(1)) * TAU_SECS)).exp();
            for j in 0..channels {
                for k in j..channels {
                    let i = j * channels + k;
                    self.cross[i] = alpha * self.cross[i] + self.block[i];
                }
                self.energy[j] = self.cross[j * channels + j];
            }
            self.decide();
        }
        let used = self.uses.iter().filter(|u| **u != ChannelUse::Skip).count().max(1) as f32;
        let signs: Vec<f32> = self
            .uses
            .iter()
            .map(|u| match u {
                ChannelUse::Add => 1.0,
                ChannelUse::Subtract => -1.0,
                ChannelUse::Skip => 0.0,
            })
            .collect();
        out.extend(interleaved.chunks_exact(channels).map(|frame| {
            let sum: f32 = frame.iter().zip(&signs).map(|(&v, &s)| if v.is_finite() { v * s } else { 0.0 }).sum();
            sum / used
        }));
    }

    fn decide(&mut self) {
        let n = self.channels;
        let candidate = (0..n).max_by(|&a, &b| self.energy[a].total_cmp(&self.energy[b])).unwrap_or(0);
        if self.energy[candidate] > self.energy[self.reference] * REFERENCE_SWITCH {
            self.reference = candidate;
        }
        let r = self.reference;
        let e_ref = self.energy[r];
        if e_ref <= 0.0 {
            return;
        }
        for k in 0..n {
            let before = self.uses[k];
            let after = if k == r {
                ChannelUse::Add
            } else {
                let e_k = self.energy[k];
                let level_db = if e_k > 0.0 { 10.0 * (e_k / e_ref).log10() } else { f64::NEG_INFINITY };
                let dead = if before == ChannelUse::Skip { level_db < DEAD_CLEAR_DB } else { level_db < DEAD_BELOW_DB };
                if dead {
                    ChannelUse::Skip
                } else {
                    let (j, l) = if r < k { (r, k) } else { (k, r) };
                    let corr = self.cross[j * n + l] / (e_ref * e_k).sqrt();
                    let inverted = if before == ChannelUse::Subtract { corr < INVERT_CLEAR_ABOVE } else { corr < INVERT_BELOW };
                    if inverted {
                        ChannelUse::Subtract
                    } else {
                        ChannelUse::Add
                    }
                }
            };
            if after != before {
                tracing::info!(channel = k, of = n, reference = r, ?after, "microphone channel fold changed");
                self.uses[k] = after;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn voice(n: usize, offset: usize) -> Vec<f32> {
        // Two tones with a slow envelope: enough like speech for correlation, deterministic.
        (0..n)
            .map(|i| {
                let t = (i + offset) as f32 / RATE as f32;
                let env = 0.6 + 0.4 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
                env * (0.3 * (2.0 * std::f32::consts::PI * 220.0 * t).sin() + 0.1 * (2.0 * std::f32::consts::PI * 1_250.0 * t).sin())
            })
            .collect()
    }

    fn interleave(chans: &[Vec<f32>]) -> Vec<f32> {
        let n = chans[0].len();
        (0..n).flat_map(|i| chans.iter().map(move |c| c[i])).collect()
    }

    /// Fold 1 s in 10 ms blocks; returns the RMS of the folded last 0.5 s and of the source voice there.
    fn run(fold: &mut MicFold, chans: &[Vec<f32>]) -> (f32, f32) {
        let data = interleave(chans);
        let c = chans.len();
        let mut out = Vec::new();
        for block in data.chunks(480 * c) {
            fold.fold(block, c, RATE, &mut out);
        }
        let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
        let half = out.len() / 2;
        (rms(&out[half..]), rms(&voice(out.len(), 0)[half..]))
    }

    #[test]
    fn a_pair_in_opposite_phase_is_subtracted_not_cancelled() {
        let v = voice(RATE as usize, 0);
        let inv: Vec<f32> = v.iter().map(|x| -x).collect();
        let mut fold = MicFold::default();
        let (got, want) = run(&mut fold, &[v, inv]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Subtract]);
        assert!((got / want - 1.0).abs() < 0.01, "level {got} vs {want}");
    }

    #[test]
    fn an_empty_channel_is_left_out_instead_of_halving_the_voice() {
        let v = voice(RATE as usize, 0);
        let mut fold = MicFold::default();
        let (got, want) = run(&mut fold, &[vec![0.0; RATE as usize], v]);
        assert_eq!(fold.uses(), &[ChannelUse::Skip, ChannelUse::Add]);
        assert!((got / want - 1.0).abs() < 0.01, "level {got} vs {want}");
    }

    #[test]
    fn identical_channels_are_averaged_and_a_four_channel_array_keeps_its_phase_right() {
        let v = voice(RATE as usize, 0);
        let mut fold = MicFold::default();
        let (got, want) = run(&mut fold, &[v.clone(), v.clone()]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Add]);
        assert!((got / want - 1.0).abs() < 0.01);
        let inv: Vec<f32> = v.iter().map(|x| -x).collect();
        let quiet: Vec<f32> = v.iter().map(|x| x * 0.001).collect();
        let mut fold = MicFold::default();
        let (got, want) = run(&mut fold, &[v.clone(), inv, v.clone(), quiet]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Subtract, ChannelUse::Add, ChannelUse::Skip]);
        assert!((got / want - 1.0).abs() < 0.01);
    }

    #[test]
    fn silence_does_not_move_a_decision_and_a_reset_starts_over() {
        let v = voice(RATE as usize, 0);
        let inv: Vec<f32> = v.iter().map(|x| -x).collect();
        let mut fold = MicFold::default();
        run(&mut fold, &[v.clone(), inv]);
        // Two seconds of near-silence with uncorrelated noise below the floor.
        let hiss: Vec<f32> = (0..2 * RATE as usize).map(|i| if i % 2 == 0 { 0.0002 } else { -0.0002 }).collect();
        let hiss2: Vec<f32> = (0..2 * RATE as usize).map(|i| if i % 3 == 0 { 0.0002 } else { -0.0001 }).collect();
        let data = interleave(&[hiss, hiss2]);
        let mut out = Vec::new();
        for block in data.chunks(960) {
            fold.fold(block, 2, RATE, &mut out);
        }
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Subtract], "kept through the pause");
        fold.reset();
        let (got, want) = run(&mut fold, &[v.clone(), v]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Add], "a new device decides afresh");
        assert!((got / want - 1.0).abs() < 0.01);
    }

    #[test]
    fn a_constant_offset_neither_keeps_an_empty_channel_alive_nor_hides_an_inverted_one() {
        // D56: an empty channel at DC 0.01 (-40 dBFS) next to the voice was "alive" for plain statistics (-14 dB
        // against the voice) and halved the level again.
        let v = voice(RATE as usize, 0);
        let dc_dead = vec![0.01f32; RATE as usize];
        let mut fold = MicFold::default();
        let (got, _) = run(&mut fold, &[dc_dead, v.clone()]);
        assert_eq!(fold.uses(), &[ChannelUse::Skip, ChannelUse::Add]);
        let want = (v[v.len() / 2..].iter().map(|x| x * x).sum::<f32>() / (v.len() / 2) as f32).sqrt();
        assert!((got / want - 1.0).abs() < 0.02, "level {got} vs {want}");
        // Both channels offset, the second one inverted: still subtracted.
        let a: Vec<f32> = v.iter().map(|x| x + 0.02).collect();
        let b: Vec<f32> = v.iter().map(|x| -x - 0.015).collect();
        let mut fold = MicFold::default();
        run(&mut fold, &[a, b]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Subtract]);
    }

    #[test]
    fn non_finite_samples_count_as_silence() {
        let mut fold = MicFold::default();
        let mut out = Vec::new();
        fold.fold(&[f32::NAN, 0.5, f32::INFINITY, 0.5], 2, RATE, &mut out);
        assert!(out.iter().all(|v| v.is_finite()));
    }
}

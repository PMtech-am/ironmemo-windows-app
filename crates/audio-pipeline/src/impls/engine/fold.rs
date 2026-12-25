//! Microphone channel fold (decision D52): a capture endpoint with two or more channels becomes one mono channel.
//!
//! Plain averaging fails on real hardware. Some laptop arrays wire one digital microphone in opposite phase, and the
//! average cancels the voice almost completely (Chromium issue 524030521; Linux HD-audio notes on "phase-inverted
//! digital mics"); a mono microphone exposed as stereo with one empty channel loses 6 dB. The fold keeps smoothed
//! channel energies and cross-products and decides per channel: add it, subtract it (opposite phase to the loudest
//! channel) or leave it out (more than 30 dB below the loudest). Decisions move only with hysteresis and only on blocks
//! with signal, so a layout once found stays put through pauses; a discontinuity (another device, a reopened stream,
//! a new rate) starts over.
//!
//! The phase decision looks at the channels below about 500 Hz (D78): a wire in opposite phase turns every frequency
//! over, while two capsules a few centimetres apart are out of phase only around 1/(2 x their delay), at 1 kHz for
//! 17 cm, and subtracting such a pair would take the low frequencies of the voice away. When another channel becomes
//! the reference, the mix keeps its polarity (D78).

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
/// The phase decision sees the channels through two one-pole low-passes at this frequency (D78): 1 kHz is 14 dB down,
/// the fundamental and first formant of a voice pass.
const PHASE_LOWPASS_HZ: f64 = 500.0;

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
    /// Smoothed energy per channel (after the DC blocker, full band): the reference and the channels left out.
    energy: Vec<f64>,
    /// Smoothed cross-products of the low-passed channels, `cross[j * channels + k]` (`k >= j`): the phase decision.
    cross: Vec<f64>,
    uses: Vec<ChannelUse>,
    reference: usize,
    /// -1 after the reference moved to a channel that was subtracted, so the mix keeps its sign (D78).
    polarity: f32,
    /// Gain of each channel in the mix: polarity, use and the share of the used channels in one factor, recomputed
    /// only when one of them changes.
    gains: Vec<f32>,
    block: Vec<f64>,
    block_energy: Vec<f64>,
    /// Filter state per channel: the DC blocker (last input, last output), the two low-pass stages and the current
    /// low-passed frame. The DC blocker starts from the mean of the first block (`primed`, D78).
    dc_in: Vec<f64>,
    dc_out: Vec<f64>,
    low1: Vec<f64>,
    low2: Vec<f64>,
    filtered: Vec<f64>,
    primed: bool,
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
        self.polarity = 1.0;
        self.block = vec![0.0; channels * channels];
        self.block_energy = vec![0.0; channels];
        self.dc_in = vec![0.0; channels];
        self.dc_out = vec![0.0; channels];
        self.low1 = vec![0.0; channels];
        self.low2 = vec![0.0; channels];
        self.filtered = vec![0.0; channels];
        self.primed = false;
        self.refresh_gains();
    }

    /// Fold `interleaved` (`channels` >= 2, non-finite samples count as silence) into `out` (appended).
    pub fn fold(&mut self, interleaved: &[f32], channels: usize, rate: u32, out: &mut Vec<f32>) {
        if channels == 0 {
            return;
        }
        if channels != self.channels {
            self.start(channels);
        }
        let frames = interleaved.len() / channels;
        if frames == 0 {
            return;
        }
        let finite = |v: f32| if v.is_finite() { f64::from(v) } else { 0.0 };
        if !self.primed {
            // From zero, an offset would be a decaying step that counts as signal and sets a decision before anyone
            // speaks.
            for (j, start) in self.dc_in.iter_mut().enumerate() {
                let sum: f64 = interleaved.chunks_exact(channels).map(|frame| finite(frame[j])).sum();
                *start = sum / frames as f64;
            }
            self.primed = true;
        }
        let rate = f64::from(rate.max(1));
        let pole = (-2.0 * std::f64::consts::PI * DC_CUTOFF_HZ / rate).exp();
        let low = (-2.0 * std::f64::consts::PI * PHASE_LOWPASS_HZ / rate).exp();
        self.block.iter_mut().for_each(|v| *v = 0.0);
        self.block_energy.iter_mut().for_each(|v| *v = 0.0);
        for frame in interleaved.chunks_exact(channels) {
            for (j, &sample) in frame.iter().enumerate() {
                let x = finite(sample);
                let y = x - self.dc_in[j] + pole * self.dc_out[j];
                self.dc_in[j] = x;
                self.dc_out[j] = y;
                self.block_energy[j] += y * y;
                self.low1[j] = y + low * (self.low1[j] - y);
                self.low2[j] = self.low1[j] + low * (self.low2[j] - self.low1[j]);
                self.filtered[j] = self.low2[j];
            }
            for j in 0..channels {
                let xj = self.filtered[j];
                for k in j..channels {
                    self.block[j * channels + k] += xj * self.filtered[k];
                }
            }
        }
        let loudest = self.block_energy.iter().copied().fold(0.0, f64::max);
        if (loudest / frames as f64).sqrt() >= SIGNAL_FLOOR_RMS {
            let alpha = (-(frames as f64) / (rate * TAU_SECS)).exp();
            for j in 0..channels {
                self.energy[j] = alpha * self.energy[j] + self.block_energy[j];
                for k in j..channels {
                    let i = j * channels + k;
                    self.cross[i] = alpha * self.cross[i] + self.block[i];
                }
            }
            self.decide();
        }
        let gains = &self.gains;
        out.extend(
            interleaved
                .chunks_exact(channels)
                .map(|frame| frame.iter().zip(gains).map(|(&v, &g)| if v.is_finite() { v * g } else { 0.0 }).sum::<f32>()),
        );
    }

    fn decide(&mut self) {
        let n = self.channels;
        let candidate = (0..n).max_by(|&a, &b| self.energy[a].total_cmp(&self.energy[b])).unwrap_or(0);
        if self.energy[candidate] > self.energy[self.reference] * REFERENCE_SWITCH {
            if self.uses[candidate] == ChannelUse::Subtract {
                // Seen from the new reference every phase is the other way round: turn the decisions over and the
                // polarity with them, so the mix keeps its sign (a sign flip between two blocks is a click).
                for u in &mut self.uses {
                    *u = match *u {
                        ChannelUse::Add => ChannelUse::Subtract,
                        ChannelUse::Subtract => ChannelUse::Add,
                        ChannelUse::Skip => ChannelUse::Skip,
                    };
                }
                self.polarity = -self.polarity;
                self.refresh_gains();
            }
            self.reference = candidate;
        }
        let r = self.reference;
        let e_ref = self.energy[r];
        if e_ref <= 0.0 {
            return;
        }
        let low_ref = self.cross[r * n + r];
        let mut changed = false;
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
                    let scale = (low_ref * self.cross[k * n + k]).sqrt();
                    if scale > 0.0 {
                        let corr = self.cross[j * n + l] / scale;
                        let inverted = if before == ChannelUse::Subtract { corr < INVERT_CLEAR_ABOVE } else { corr < INVERT_BELOW };
                        if inverted {
                            ChannelUse::Subtract
                        } else {
                            ChannelUse::Add
                        }
                    } else if before == ChannelUse::Skip {
                        // Nothing below 500 Hz to compare yet: back in the mix as it is.
                        ChannelUse::Add
                    } else {
                        before
                    }
                }
            };
            if after != before {
                tracing::info!(channel = k, of = n, reference = r, ?after, "microphone channel fold changed");
                self.uses[k] = after;
                changed = true;
            }
        }
        if changed {
            self.refresh_gains();
        }
    }

    fn refresh_gains(&mut self) {
        let used = self.uses.iter().filter(|u| **u != ChannelUse::Skip).count().max(1) as f32;
        let share = self.polarity / used;
        self.gains.clear();
        self.gains.extend(self.uses.iter().map(|u| match u {
            ChannelUse::Add => share,
            ChannelUse::Subtract => -share,
            ChannelUse::Skip => 0.0,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    const RATE: u32 = 48_000;

    fn voice(n: usize, offset: usize) -> Vec<f32> {
        // Two tones with a slow envelope: enough like speech for correlation, deterministic.
        (0..n)
            .map(|i| {
                let t = (i + offset) as f32 / RATE as f32;
                let env = 0.6 + 0.4 * (2.0 * PI * 3.0 * t).sin();
                env * (0.3 * (2.0 * PI * 220.0 * t).sin() + 0.1 * (2.0 * PI * 1_250.0 * t).sin())
            })
            .collect()
    }

    fn interleave(chans: &[Vec<f32>]) -> Vec<f32> {
        let n = chans[0].len();
        (0..n).flat_map(|i| chans.iter().map(move |c| c[i])).collect()
    }

    /// The fold of `chans` in 10 ms blocks.
    fn fold_all(fold: &mut MicFold, chans: &[Vec<f32>]) -> Vec<f32> {
        let data = interleave(chans);
        let c = chans.len();
        let mut out = Vec::new();
        for block in data.chunks(480 * c) {
            fold.fold(block, c, RATE, &mut out);
        }
        out
    }

    /// Fold 1 s in 10 ms blocks; returns the RMS of the folded last 0.5 s and of the source voice there.
    fn run(fold: &mut MicFold, chans: &[Vec<f32>]) -> (f32, f32) {
        let out = fold_all(fold, chans);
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
    fn an_offset_at_the_start_of_a_stream_does_not_set_a_decision() {
        // D78: a DC blocker starting from zero turned the offsets (+0.02, -0.015) into a decaying step that counted as
        // signal and marked channel 1 as inverted before anyone spoke; started from the first block's mean, the
        // statistics stay untouched.
        let n = RATE as usize / 2;
        let mut fold = MicFold::default();
        fold_all(&mut fold, &[vec![0.02; n], vec![-0.015; n]]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Add]);
        assert!(fold.energy.iter().all(|e| *e == 0.0), "statistics moved: {:?}", fold.energy);
    }

    #[test]
    fn two_spaced_capsules_are_added_although_they_are_out_of_phase_at_1_khz() {
        // D78: the second capsule hears the voice 0.5 ms later (17 cm further away), so a strong 1 kHz part arrives
        // in opposite phase. The broadband correlation (-0.8) read that as a wire in opposite phase and subtracted the
        // pair, which cancels the low frequencies; below 500 Hz the pair is in phase.
        let n = RATE as usize;
        let tone = |i: usize| {
            let t = i as f32 / RATE as f32;
            0.1 * (2.0 * PI * 220.0 * t).sin() + 0.3 * (2.0 * PI * 1_000.0 * t).sin()
        };
        let near: Vec<f32> = (0..n).map(|i| tone(i + 24)).collect();
        let far: Vec<f32> = (0..n).map(tone).collect();
        let mut fold = MicFold::default();
        fold_all(&mut fold, &[near, far]);
        assert_eq!(fold.uses(), &[ChannelUse::Add, ChannelUse::Add]);
    }

    #[test]
    fn the_mix_keeps_its_sign_when_another_channel_becomes_the_reference() {
        // D78: channel 1 is wired in opposite phase and becomes 4x louder after a second (the talker moved), so it
        // takes over as the reference. The decisions turn over, the mix must not: flipping its sign between two
        // blocks is a click as loud as the voice.
        let n = RATE as usize;
        let v = voice(2 * n, 0);
        let louder: Vec<f32> = v.iter().enumerate().map(|(i, x)| if i < n { -x } else { -4.0 * x }).collect();
        let mut fold = MicFold::default();
        let out = fold_all(&mut fold, &[v.clone(), louder]);
        assert_eq!(fold.uses(), &[ChannelUse::Subtract, ChannelUse::Add], "channel 1 is the reference now");
        for (k, (mixed, source)) in out.chunks(480).zip(v.chunks(480)).enumerate() {
            let dot: f32 = mixed.iter().zip(source).map(|(a, b)| a * b).sum();
            assert!(dot > 0.0, "block {k} has the voice's sign: {dot}");
        }
    }

    #[test]
    fn zero_channels_fold_to_nothing() {
        let mut fold = MicFold::default();
        let mut out = Vec::new();
        fold.fold(&[0.5, 0.5], 0, RATE, &mut out);
        fold.reset();
        fold.fold(&[0.5, 0.5], 0, RATE, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn non_finite_samples_count_as_silence() {
        let mut fold = MicFold::default();
        let mut out = Vec::new();
        fold.fold(&[f32::NAN, 0.5, f32::INFINITY, 0.5], 2, RATE, &mut out);
        assert!(out.iter().all(|v| v.is_finite()));
    }
}

//! Microphone clipping (revision 2, question 21; AUDIO-POLICY.md "Пороги и эвристики"): `microphoneClipping`, "lower
//! the microphone level", when the device delivers overloaded audio again and again.
//!
//! The overload happens before the app (microphone gain, converter), so the samples are checked as the device delivers
//! them, before the engine folds the channels or resamples. A clipped run is [`CLIP_RUN`] or more consecutive samples
//! of one channel at |x| >= [`CLIP_LEVEL`], counted once however long it lasts (a run may cross a block boundary). A
//! second of microphone audio with at least [`RUNS_PER_SECOND`] runs is a clipping second. The warning is raised when
//! at least [`CLIPPING_SECONDS`] of the last [`WINDOW_SECONDS`] seconds were clipping seconds, so a click, a plosive or
//! a cough never raises it, and cleared after [`CLEAR_SECONDS`] seconds in a row without any clipped run. Seconds are
//! counted on the microphone's own audio (its block lengths), so a scripted microphone decides exactly as a real one.
//! Audio the recording does not keep (the microphone muted in the app, the recording paused) counts as clean: the
//! warning never asks for something the person cannot hear in the recording.

use std::collections::VecDeque;

use super::Change;
use crate::WarningCode;

/// A sample this close to full scale (or beyond it: float drivers can deliver more than 1.0) counts as clipped.
pub(crate) const CLIP_LEVEL: f32 = 0.999;
/// Consecutive clipped samples of one channel that make a clipped run.
pub(crate) const CLIP_RUN: u32 = 3;
/// Clipped runs in one second that make it a clipping second.
pub(crate) const RUNS_PER_SECOND: u32 = 3;
/// Clipping seconds among the last [`WINDOW_SECONDS`] that raise the warning.
pub(crate) const CLIPPING_SECONDS: usize = 3;
/// Seconds looked back over.
pub(crate) const WINDOW_SECONDS: usize = 10;
/// Seconds in a row without any clipped run that clear the warning.
pub(crate) const CLEAR_SECONDS: u32 = 10;

/// Clipping detector of the microphone channel (see the module documentation).
#[derive(Debug, Default)]
pub(crate) struct ClipWatch {
    /// Length of the current run of clipped samples, per channel.
    run: Vec<u32>,
    /// Runs completed in the current second.
    runs: u32,
    /// Frames of the current second, at `rate`.
    frames: u64,
    /// Rate of the last block.
    rate: u32,
    /// Whether each of the last [`WINDOW_SECONDS`] complete seconds was a clipping second.
    seconds: VecDeque<bool>,
    /// Complete seconds in a row without any clipped run.
    clean: u32,
    /// The warning is shown.
    raised: bool,
}

impl ClipWatch {
    /// One block of `channels` interleaved samples at `rate`, as delivered by the device. `kept`: the recording keeps
    /// this audio (not muted in the app, not paused). Appends the changes of the warning.
    pub(crate) fn block(&mut self, samples: &[f32], channels: usize, rate: u32, kept: bool, out: &mut Vec<Change>) {
        if channels == 0 || rate == 0 {
            return;
        }
        if rate != self.rate {
            // A new device rate (a Bluetooth headset switching modes): the second goes on at the new rate.
            if self.rate > 0 {
                self.frames = self.frames * u64::from(rate) / u64::from(self.rate);
            }
            self.rate = rate;
        }
        if self.run.len() != channels {
            self.run = vec![0; channels];
        }
        for frame in samples.chunks_exact(channels) {
            if kept {
                for (run, &v) in self.run.iter_mut().zip(frame) {
                    if v.is_finite() && v.abs() >= CLIP_LEVEL {
                        *run += 1;
                        if *run == CLIP_RUN {
                            self.runs += 1;
                        }
                    } else {
                        *run = 0;
                    }
                }
            } else {
                self.run.fill(0);
            }
            self.frames += 1;
            if self.frames >= u64::from(rate) {
                self.close_second(out);
            }
        }
    }

    fn close_second(&mut self, out: &mut Vec<Change>) {
        let clipping = self.runs >= RUNS_PER_SECOND;
        let any = self.runs > 0;
        self.runs = 0;
        self.frames = 0;
        self.seconds.push_back(clipping);
        if self.seconds.len() > WINDOW_SECONDS {
            self.seconds.pop_front();
        }
        self.clean = if any { 0 } else { self.clean.saturating_add(1) };
        if !self.raised && self.seconds.iter().filter(|&&c| c).count() >= CLIPPING_SECONDS {
            self.raised = true;
            out.push(Change::Raise(WarningCode::MicrophoneClipping));
        } else if self.raised && self.clean >= CLEAR_SECONDS {
            self.raised = false;
            out.push(Change::Clear(WarningCode::MicrophoneClipping));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    /// Feed `seconds` of mono audio in 10 ms blocks; returns every change with the time (s) of the block it came in.
    fn feed(watch: &mut ClipWatch, from_s: f64, seconds: f64, kept: bool, signal: impl Fn(u64) -> f32) -> Vec<(f64, Change)> {
        let block = (RATE / 100) as u64;
        let first = (from_s * f64::from(RATE)) as u64;
        let mut changes = Vec::new();
        for b in 0..(seconds * 100.0) as u64 {
            let samples: Vec<f32> = (0..block).map(|i| signal(first + b * block + i)).collect();
            let mut out = Vec::new();
            watch.block(&samples, 1, RATE, kept, &mut out);
            let at = (first + (b + 1) * block) as f64 / f64::from(RATE);
            changes.extend(out.into_iter().map(|c| (at, c)));
        }
        changes
    }

    /// A 440 Hz sine driven to twice full scale: a flat top of about 12 samples every half period (880 runs a second).
    fn overdriven(n: u64) -> f32 {
        (2.0 * (2.0 * std::f64::consts::PI * 440.0 * n as f64 / f64::from(RATE)).sin() as f32).clamp(-1.0, 1.0)
    }

    /// `len` full-scale samples every `every` samples, silence otherwise.
    fn clicks(every: u64, len: u64) -> impl Fn(u64) -> f32 {
        move |n| if n % every < len { 1.0 } else { 0.0 }
    }

    #[test]
    fn sustained_clipping_raises_after_three_seconds_and_ten_clean_seconds_clear_it() {
        let mut watch = ClipWatch::default();
        let mut changes = feed(&mut watch, 0.0, 5.0, true, overdriven);
        changes.extend(feed(&mut watch, 5.0, 15.0, true, |n| overdriven(n) * 0.5));
        assert_eq!(
            changes,
            vec![(3.0, Change::Raise(WarningCode::MicrophoneClipping)), (15.0, Change::Clear(WarningCode::MicrophoneClipping))]
        );
    }

    #[test]
    fn clicks_short_runs_and_one_burst_never_raise_it() {
        // Two full-scale clicks a second (never three in one second), runs of two samples (below the run length) twenty
        // times a second, and one overdriven second.
        let mut watch = ClipWatch::default();
        let mut changes = feed(&mut watch, 0.0, 20.0, true, clicks(RATE as u64 / 2, 4));
        changes.extend(feed(&mut watch, 20.0, 20.0, true, clicks(RATE as u64 / 20, 2)));
        changes.extend(feed(&mut watch, 40.0, 1.0, true, overdriven));
        changes.extend(feed(&mut watch, 41.0, 10.0, true, |_| 0.0));
        assert_eq!(changes, vec![]);
    }

    #[test]
    fn audio_the_recording_does_not_keep_counts_as_clean() {
        let mut watch = ClipWatch::default();
        let mut changes = feed(&mut watch, 0.0, 10.0, false, overdriven);
        assert_eq!(changes, vec![], "muted or paused: nothing to lower");
        changes.extend(feed(&mut watch, 10.0, 4.0, true, overdriven));
        changes.extend(feed(&mut watch, 14.0, 10.0, false, overdriven));
        assert_eq!(
            changes,
            vec![(13.0, Change::Raise(WarningCode::MicrophoneClipping)), (24.0, Change::Clear(WarningCode::MicrophoneClipping))]
        );
    }

    #[test]
    fn a_run_crosses_blocks_and_channels_count_on_their_own() {
        let mut watch = ClipWatch::default();
        let mut out = Vec::new();
        // Two clipped samples at the end of one block and one at the start of the next: one run of three.
        watch.block(&[0.0, 0.0, 1.0, 1.0], 1, 8, true, &mut out);
        watch.block(&[-1.0, 0.0, 0.0, 0.0], 1, 8, true, &mut out);
        assert_eq!(watch.runs, 0, "a second of 8 frames closed with the run in it");
        assert_eq!(watch.seconds.back(), Some(&false), "one run is no clipping second");
        assert_eq!(watch.clean, 0, "but the second was not clean");
        // Stereo: the right channel clips three samples in a row, the left one alternates.
        watch.block(&[1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 0.0], 2, 8, true, &mut out);
        assert_eq!(watch.runs, 1);
        // Infinity from a broken driver is no clipping (the engine silences it, D80); the second (8 frames) stays open.
        watch.block(&[f32::INFINITY; 3], 1, 8, true, &mut out);
        assert_eq!((watch.frames, watch.runs), (7, 1));
        assert!(out.is_empty());
    }
}

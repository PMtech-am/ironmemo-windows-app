//! Two "sound plays, but silence is recorded" detectors. Pure state machines (unit-tested with synthetic
//! values; DRM itself cannot be reproduced on demand).
//!
//! - [`SilentCaptureDetector`] (process capture): the application plays sound, but its capture is silent
//!   (likely DRM, or the Teams desktop call stream, decision D13). Inputs per evaluation window: the RMS of
//!   the captured blocks and the peak of the target's audio session meter(s) (`IAudioMeterInformation`).
//!   Thresholds from AUDIO-POLICY.md "Пороги и эвристики": capture RMS < 1e-4 while the session peak > 0.01,
//!   for at least 5 s in a row, raises the suspicion.
//! - [`SilentOutputDetector`] (device loopback, "Весь звук ПК", founder answer 19 Б): the recorded output
//!   stays silent (the same RMS < 1e-4) for at least 5 s while another output plays (a session meter on
//!   another unmuted render endpoint above the same 0.01). The source reports it as protected audio, which
//!   the engine turns into its "plays but the capture is silent" warning.

use std::time::Duration;

/// Capture RMS below this counts as silence (about -80 dBFS; the muted Teams stream measured ~1e-5).
pub const CAPTURE_SILENCE_RMS: f32 = 1e-4;
/// Session meter peak above this counts as "the application is playing" (about -40 dBFS).
pub const SESSION_PLAYING_PEAK: f32 = 0.01;
/// How long both conditions must hold without interruption.
pub const PROTECTED_AUDIO_AFTER: Duration = Duration::from_secs(5);

/// Verdict of one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    /// The capture carries signal: the capture works.
    CaptureHasSignal,
    /// The capture is silent while the session meter shows sound.
    SilentWhilePlaying,
    /// Both quiet, or no meter reading: no evidence either way.
    NoEvidence,
}

/// Classify one window. `session_peak` is `None` when no meter of the target could be read.
pub fn classify_window(capture_rms: f32, session_peak: Option<f32>) -> WindowKind {
    if capture_rms >= CAPTURE_SILENCE_RMS {
        return WindowKind::CaptureHasSignal;
    }
    match session_peak {
        // `capture_rms < threshold` is false for NaN, so a NaN RMS never counts as silence.
        Some(peak) if peak > SESSION_PLAYING_PEAK && capture_rms < CAPTURE_SILENCE_RMS => WindowKind::SilentWhilePlaying,
        _ => WindowKind::NoEvidence,
    }
}

/// Latching detector: the suspicion is raised after [`PROTECTED_AUDIO_AFTER`] of uninterrupted
/// "silent while playing" windows and cleared as soon as the capture carries signal again. Windows
/// without evidence restart the count but keep an already raised suspicion (the application merely
/// went quiet; nothing shows that the capture works now).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SilentCaptureDetector {
    suspicious_for: Duration,
    suspected: bool,
}

impl SilentCaptureDetector {
    /// Fresh detector (no suspicion).
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one evaluation window of length `window`; returns the current verdict.
    pub fn update(&mut self, capture_rms: f32, session_peak: Option<f32>, window: Duration) -> bool {
        match classify_window(capture_rms, session_peak) {
            WindowKind::CaptureHasSignal => {
                self.suspicious_for = Duration::ZERO;
                self.suspected = false;
            }
            WindowKind::SilentWhilePlaying => {
                self.suspicious_for = self.suspicious_for.saturating_add(window);
                if self.suspicious_for >= PROTECTED_AUDIO_AFTER {
                    self.suspected = true;
                }
            }
            WindowKind::NoEvidence => self.suspicious_for = Duration::ZERO,
        }
        self.suspected
    }

    /// Current verdict.
    pub fn suspected(&self) -> bool {
        self.suspected
    }

    /// How long the current uninterrupted "silent while playing" run has lasted.
    pub fn suspicious_for(&self) -> Duration {
        self.suspicious_for
    }
}

/// Another output still counts as playing for this long after its meter last showed sound, so the pauses
/// between words and sentences of a voice on it do not restart the count.
pub const OTHER_OUTPUT_PLAYING_HOLD: Duration = Duration::from_secs(2);

/// "Another output plays, but the recorded output is silent" (device loopback; see the module docs).
///
/// The flag is raised once the recorded output was silent and another output played at the same time for
/// [`PROTECTED_AUDIO_AFTER`] (5 s) without interruption; it clears as soon as the recorded output carries
/// sound again or no other output was audible for [`OTHER_OUTPUT_PLAYING_HOLD`] (the other output fell
/// silent). Unlike [`SilentCaptureDetector`] it does not latch: a source that may move by itself moves to the
/// playing output, and a pinned one only needs the hint while the other output plays.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SilentOutputDetector {
    /// Time since another output was last audible; `None` before any was.
    other_quiet_for: Option<Duration>,
    /// How long "recorded silent while another plays" has held without interruption.
    overlap: Duration,
    flagged: bool,
}

impl SilentOutputDetector {
    /// Fresh detector (no flag).
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one evaluation window of length `window`: the RMS of what the recorded output delivered in it, and
    /// the highest session-meter peak seen on the other unmuted outputs in it (`None`: no reading). Returns the
    /// current verdict.
    pub fn update(&mut self, window: Duration, recorded_rms: f32, other_peak: Option<f32>) -> bool {
        self.other_quiet_for = match other_peak {
            Some(peak) if peak > SESSION_PLAYING_PEAK => Some(Duration::ZERO),
            _ => self.other_quiet_for.map(|quiet| quiet.saturating_add(window)),
        };
        let other_playing = self.other_quiet_for.is_some_and(|quiet| quiet <= OTHER_OUTPUT_PLAYING_HOLD);
        // `rms < threshold` is false for NaN, so a NaN RMS never counts as silence.
        let recorded_silent = recorded_rms < CAPTURE_SILENCE_RMS;
        self.overlap = if recorded_silent && other_playing { self.overlap.saturating_add(window) } else { Duration::ZERO };
        self.flagged = self.overlap >= PROTECTED_AUDIO_AFTER;
        self.flagged
    }

    /// Current verdict.
    pub fn flagged(&self) -> bool {
        self.flagged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: Duration = Duration::from_millis(250);

    fn feed_output(d: &mut SilentOutputDetector, rms: f32, other: Option<f32>, windows: u32) -> bool {
        let mut last = d.flagged();
        for _ in 0..windows {
            last = d.update(W, rms, other);
        }
        last
    }

    #[test]
    fn silent_recorded_output_while_another_output_plays_is_flagged() {
        let mut d = SilentOutputDetector::new();
        // The recorded output is digital silence, a tone plays on another output: 4.75 s are not enough ...
        assert!(!feed_output(&mut d, 0.0, Some(0.1), 19));
        // ... the 20th window reaches 5 s.
        assert!(d.update(W, 0.0, Some(0.1)));
        // Sound on the recorded output clears it at once.
        assert!(!d.update(W, 0.02, Some(0.1)));
        assert!(!feed_output(&mut d, 0.0, Some(0.1), 19), "the 5 s count starts again");
        assert!(d.update(W, 0.0, Some(0.1)));
        // Pauses of the other output shorter than 2 s (a voice between sentences) keep the flag ...
        assert!(feed_output(&mut d, 0.0, Some(0.001), 8), "2 s of pause");
        assert!(d.update(W, 0.0, Some(0.2)));
        // ... a longer silence of the other output clears it.
        assert!(feed_output(&mut d, 0.0, None, 8));
        assert!(!d.update(W, 0.0, None), "the other output fell silent");

        // A voice with short pauses on the other output still raises the flag after 5 s.
        let mut voice = SilentOutputDetector::new();
        let mut flagged_after = None;
        for i in 0..40u32 {
            let peak = if i % 4 == 3 { Some(0.002) } else { Some(0.3) };
            if voice.update(W, 1e-6, peak) && flagged_after.is_none() {
                flagged_after = Some(W * (i + 1));
            }
        }
        assert_eq!(flagged_after, Some(Duration::from_secs(5)));

        // Nothing plays elsewhere, or the recorded output has sound, or the RMS is NaN: never.
        let mut quiet = SilentOutputDetector::new();
        assert!(!feed_output(&mut quiet, 0.0, None, 100), "nothing plays elsewhere");
        assert!(!feed_output(&mut quiet, 0.0, Some(SESSION_PLAYING_PEAK), 100), "the meter must exceed 0.01");
        assert!(!feed_output(&mut quiet, 5e-4, Some(0.5), 100), "the recorded output carries sound");
        assert!(!feed_output(&mut quiet, f32::NAN, Some(0.5), 100), "NaN is not silence");
        // The muted Teams stream level (about 1e-5) counts as silence, as in the process detector.
        let mut teams = SilentOutputDetector::new();
        assert!(feed_output(&mut teams, 1e-5, Some(0.05), 20));
    }

    fn feed(d: &mut SilentCaptureDetector, rms: f32, peak: Option<f32>, windows: u32) -> bool {
        let mut last = d.suspected();
        for _ in 0..windows {
            last = d.update(rms, peak, W);
        }
        last
    }

    #[test]
    fn silent_capture_of_a_playing_session_is_flagged_after_five_seconds() {
        let mut d = SilentCaptureDetector::new();
        // 19 windows = 4.75 s: not yet.
        assert!(!feed(&mut d, 1e-6, Some(0.2), 19));
        assert_eq!(d.suspicious_for(), Duration::from_millis(4_750));
        // The 20th window reaches exactly 5 s.
        assert!(d.update(1e-6, Some(0.2), W));
        // The muted Teams stream measured ~1e-5, still below the threshold.
        let mut teams = SilentCaptureDetector::new();
        assert!(feed(&mut teams, 1e-5, Some(0.05), 20));
    }

    #[test]
    fn working_capture_or_quiet_session_never_raises_it() {
        let mut d = SilentCaptureDetector::new();
        assert!(!feed(&mut d, 0.05, Some(0.3), 100), "capture has signal");
        assert!(!feed(&mut d, 0.0, Some(0.005), 100), "session below 0.01");
        assert!(!feed(&mut d, 0.0, None, 100), "no meter available");
        assert!(!feed(&mut d, f32::NAN, Some(0.5), 100), "NaN RMS is not silence");
    }

    #[test]
    fn thresholds_are_strict() {
        assert_eq!(classify_window(CAPTURE_SILENCE_RMS, Some(0.5)), WindowKind::CaptureHasSignal);
        assert_eq!(classify_window(0.0, Some(SESSION_PLAYING_PEAK)), WindowKind::NoEvidence);
        assert_eq!(classify_window(9.9e-5, Some(0.010_01)), WindowKind::SilentWhilePlaying);
    }

    #[test]
    fn interruptions_restart_the_five_second_window() {
        let mut d = SilentCaptureDetector::new();
        assert!(!feed(&mut d, 0.0, Some(0.2), 12)); // 3 s
        assert!(!d.update(0.0, Some(0.0), W)); // session paused
        assert!(!feed(&mut d, 0.0, Some(0.2), 12)); // 3 s again, total 6 s but not in a row
        assert!(feed(&mut d, 0.0, Some(0.2), 8)); // now 5 s in a row
    }

    #[test]
    fn suspicion_latches_until_the_capture_carries_signal() {
        let mut d = SilentCaptureDetector::new();
        assert!(feed(&mut d, 0.0, Some(0.2), 20));
        // The application stops playing: no evidence, the suspicion stays.
        assert!(feed(&mut d, 0.0, Some(0.0), 40));
        assert!(feed(&mut d, 0.0, None, 4));
        // Real audio arrives: cleared at once.
        assert!(!d.update(2e-3, Some(0.2), W));
        assert_eq!(d.suspicious_for(), Duration::ZERO);
    }

    #[test]
    fn uneven_windows_add_up() {
        let mut d = SilentCaptureDetector::new();
        assert!(!d.update(0.0, Some(0.2), Duration::from_millis(4_999)));
        assert!(d.update(0.0, Some(0.2), Duration::from_millis(1)));
    }
}

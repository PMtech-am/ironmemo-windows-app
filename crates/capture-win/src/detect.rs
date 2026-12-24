//! "The application plays sound, but the capture is silent" detector (likely DRM, or the Teams desktop
//! call stream, decision D13).
//!
//! Inputs per evaluation window: the RMS of the captured blocks and the peak of the target's audio
//! session meter(s) (`IAudioMeterInformation`). Thresholds from AUDIO-POLICY.md "Пороги и эвристики":
//! capture RMS < 1e-4 while the session peak > 0.01, for at least 5 s in a row, raises the suspicion.
//! Pure state machine (unit-tested with synthetic values; DRM itself cannot be reproduced on demand).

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

#[cfg(test)]
mod tests {
    use super::*;

    const W: Duration = Duration::from_millis(250);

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

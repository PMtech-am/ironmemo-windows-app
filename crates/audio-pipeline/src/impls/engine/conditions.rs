//! Output conditions of the remote source (revision 2, questions 15 and 16; AUDIO-POLICY.md §4 and "Пороги и
//! эвристики"): the `outputMuted` and `lowOutputVolume` warnings and the keep-sound minimum of a device-loopback
//! channel.
//!
//! A device-loopback source ("Весь звук ПК") reports [`SourceConditions`] with its health, about once per second. The
//! hold times below are measured on the source's own timeline (the position of each poll), so a scripted source decides
//! exactly as a real one at any speed.
//!
//! * `outputMuted`: `output_muted == Some(true)` at polls [`MUTED_HOLD_NS`] apart or more; cleared by the first poll
//!   that reports `Some(false)`, when the remote source changes or is lost, and at the end of the recording. `None`
//!   (unknown: a microphone, an application, a platform without endpoint volume) never raises it and changes nothing
//!   that is shown.
//! * `lowOutputVolume`: the attenuation left after the source's own compensation ([`remaining_attenuation_db`]) below
//!   [`LOW_VOLUME_RAISE_DB`] for [`LOW_VOLUME_HOLD_NS`]; cleared above [`LOW_VOLUME_CLEAR_DB`] (hysteresis: between the
//!   two nothing changes and the hold starts over). A low volume that the compensation restores leaves nothing to
//!   warn about; a tap proven to sit before the volume (`tap_after_volume == Some(false)`) is not attenuated at all.
//!   While the output is muted only `outputMuted` is shown: a muted output records silence at any volume.
//! * Keep-sound minimum ([`keep_sound_lowering_db`]): the -70 dBFS minimum of the pause compaction is lowered by the
//!   same remaining attenuation for a device-loopback channel, at most by [`KEEP_SOUND_MAX_LOWERING_DB`] (-90 dBFS).

use super::Change;
use crate::{SourceConditions, WarningCode};

/// `outputMuted` needs the output muted at two polls this far apart (1 s of the source's timeline).
pub(crate) const MUTED_HOLD_NS: u64 = 1_000_000_000;
/// `lowOutputVolume` counts while the remaining attenuation is below this (dB) ...
pub(crate) const LOW_VOLUME_RAISE_DB: f32 = -12.0;
/// ... for this long (3 s of the source's timeline) ...
pub(crate) const LOW_VOLUME_HOLD_NS: u64 = 3_000_000_000;
/// ... and is cleared once the remaining attenuation is above this (dB).
pub(crate) const LOW_VOLUME_CLEAR_DB: f32 = -9.0;
/// The keep-sound minimum of a device-loopback channel goes at most this far below -70 dBFS (to -90 dBFS).
pub(crate) const KEEP_SOUND_MAX_LOWERING_DB: f32 = 20.0;

/// Attenuation (dB, never above 0) that the Windows volume leaves in the recorded signal after the source's
/// compensation: `output_volume_db + compensation_gain_db`, or 0 once a block proved that the tap sits before the
/// volume. `None` when the source reports no volume.
pub(crate) fn remaining_attenuation_db(c: &SourceConditions) -> Option<f32> {
    let volume = c.output_volume_db.filter(|v| v.is_finite())?;
    if c.tap_after_volume == Some(false) {
        return Some(0.0);
    }
    let compensation = if c.compensation_gain_db.is_finite() { c.compensation_gain_db } else { 0.0 };
    Some((volume + compensation).min(0.0))
}

/// How far (dB, 0..=[`KEEP_SOUND_MAX_LOWERING_DB`]) the keep-sound minimum of the remote channel goes below -70 dBFS:
/// the remaining attenuation of a device-loopback source, nothing for an application capture or an unknown volume.
/// The 6 dB rule above the channel's noise floor stays as it is.
pub(crate) fn keep_sound_lowering_db(device_loopback: bool, conditions: Option<&SourceConditions>) -> f32 {
    if !device_loopback {
        return 0.0;
    }
    let remaining = conditions.and_then(remaining_attenuation_db).unwrap_or(0.0);
    (-remaining).clamp(0.0, KEEP_SOUND_MAX_LOWERING_DB)
}

/// The two condition warnings of the current remote source (see the module documentation).
#[derive(Debug, Default)]
pub(crate) struct ConditionWatch {
    /// Source position of the first poll of the current muted stretch.
    muted_since: Option<u64>,
    /// `outputMuted` is shown.
    muted: bool,
    /// Source position of the first poll of the current low-volume stretch.
    low_since: Option<u64>,
    /// `lowOutputVolume` is shown.
    low: bool,
}

impl ConditionWatch {
    /// One poll of the current remote source at source position `at_ns`; appends the changes of the warnings.
    pub(crate) fn update(&mut self, c: &SourceConditions, at_ns: u64, out: &mut Vec<Change>) {
        match c.output_muted {
            Some(true) => {
                let since = *self.muted_since.get_or_insert(at_ns);
                if !self.muted && at_ns.saturating_sub(since) >= MUTED_HOLD_NS {
                    self.muted = true;
                    out.push(Change::Raise(WarningCode::OutputMuted));
                }
            }
            Some(false) => {
                self.muted_since = None;
                if self.muted {
                    self.muted = false;
                    out.push(Change::Clear(WarningCode::OutputMuted));
                }
            }
            None => self.muted_since = None,
        }
        if c.output_muted == Some(true) {
            self.low_since = None;
            if self.low {
                self.low = false;
                out.push(Change::Clear(WarningCode::LowOutputVolume));
            }
            return;
        }
        match remaining_attenuation_db(c) {
            Some(r) if r < LOW_VOLUME_RAISE_DB => {
                let since = *self.low_since.get_or_insert(at_ns);
                if !self.low && at_ns.saturating_sub(since) >= LOW_VOLUME_HOLD_NS {
                    self.low = true;
                    out.push(Change::Raise(WarningCode::LowOutputVolume));
                }
            }
            Some(r) if r > LOW_VOLUME_CLEAR_DB => {
                self.low_since = None;
                if self.low {
                    self.low = false;
                    out.push(Change::Clear(WarningCode::LowOutputVolume));
                }
            }
            // Inside the hysteresis band, or no volume reported: what is shown stays, the hold starts over.
            Some(_) | None => self.low_since = None,
        }
    }

    /// The remote source changed, was lost, or the recording ends: clear what is shown and start over.
    pub(crate) fn reset(&mut self, out: &mut Vec<Change>) {
        if self.muted {
            out.push(Change::Clear(WarningCode::OutputMuted));
        }
        if self.low {
            out.push(Change::Clear(WarningCode::LowOutputVolume));
        }
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn output(muted: Option<bool>, volume_db: Option<f32>, compensation_gain_db: f32, tap_after_volume: Option<bool>) -> SourceConditions {
        SourceConditions { output_muted: muted, output_volume_db: volume_db, compensation_gain_db, tap_after_volume }
    }

    /// Poll `c` at the whole seconds `from..to`; returns every change with the second it came at.
    fn polls(watch: &mut ConditionWatch, from: u64, to: u64, c: SourceConditions) -> Vec<(u64, Change)> {
        let mut changes = Vec::new();
        for t in from..to {
            let mut out = Vec::new();
            watch.update(&c, t * S, &mut out);
            changes.extend(out.into_iter().map(|change| (t, change)));
        }
        changes
    }

    #[test]
    fn the_remaining_attenuation_is_what_the_compensation_leaves() {
        assert_eq!(remaining_attenuation_db(&output(Some(false), None, 0.0, None)), None, "no volume reported");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(-29.72), 29.72, None)), Some(0.0), "fully compensated");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(-45.0), 30.0, None)), Some(-15.0), "beyond the +30 dB cap");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(-20.0), 0.0, None)), Some(-20.0), "no compensation");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(-45.0), 0.0, Some(false))), Some(0.0), "tap before the volume");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(-6.0), 9.0, None)), Some(0.0), "never a gain");
        assert_eq!(remaining_attenuation_db(&output(Some(false), Some(f32::NAN), 0.0, None)), None, "a broken reading is unknown");
    }

    #[test]
    fn a_muted_output_is_shown_after_a_second_and_cleared_when_unmuted() {
        let mut watch = ConditionWatch::default();
        let mut changes = polls(&mut watch, 0, 3, output(Some(false), Some(0.0), 0.0, None));
        changes.extend(polls(&mut watch, 3, 8, output(Some(true), Some(0.0), 0.0, None)));
        changes.extend(polls(&mut watch, 8, 10, output(Some(false), Some(0.0), 0.0, None)));
        assert_eq!(changes, vec![(4, Change::Raise(WarningCode::OutputMuted)), (8, Change::Clear(WarningCode::OutputMuted))]);
        // One muted poll between unmuted ones (a mute shorter than the hold) and unknown values never raise it.
        let mut brief = ConditionWatch::default();
        let mut changes = polls(&mut brief, 0, 1, output(Some(true), Some(0.0), 0.0, None));
        changes.extend(polls(&mut brief, 1, 2, output(Some(false), Some(0.0), 0.0, None)));
        changes.extend(polls(&mut brief, 2, 3, output(Some(true), Some(0.0), 0.0, None)));
        changes.extend(polls(&mut brief, 3, 4, output(None, None, 0.0, None)));
        changes.extend(polls(&mut brief, 4, 5, output(Some(true), Some(0.0), 0.0, None)));
        assert_eq!(changes, vec![]);
    }

    #[test]
    fn the_low_volume_warning_uses_the_remaining_attenuation_with_hysteresis() {
        let mut watch = ConditionWatch::default();
        // Compensated in full: nothing to warn about.
        let mut changes = polls(&mut watch, 0, 5, output(Some(false), Some(-29.72), 29.72, None));
        // -15 dB left beyond the cap: raised after 3 s.
        changes.extend(polls(&mut watch, 5, 12, output(Some(false), Some(-45.0), 30.0, None)));
        // -10 dB left: inside the band, it stays.
        changes.extend(polls(&mut watch, 12, 16, output(Some(false), Some(-40.0), 30.0, None)));
        // -8 dB left: cleared at once.
        changes.extend(polls(&mut watch, 16, 18, output(Some(false), Some(-38.0), 30.0, None)));
        // A tap proven before the volume is not attenuated.
        changes.extend(polls(&mut watch, 18, 30, output(Some(false), Some(-45.0), 0.0, Some(false))));
        assert_eq!(changes, vec![(8, Change::Raise(WarningCode::LowOutputVolume)), (16, Change::Clear(WarningCode::LowOutputVolume))]);
    }

    #[test]
    fn a_mute_replaces_the_low_volume_warning_and_a_reset_clears_both() {
        let mut watch = ConditionWatch::default();
        let mut changes = polls(&mut watch, 0, 4, output(Some(false), Some(-20.0), 0.0, None));
        changes.extend(polls(&mut watch, 4, 6, output(Some(true), Some(-20.0), 0.0, None)));
        assert_eq!(
            changes,
            vec![
                (3, Change::Raise(WarningCode::LowOutputVolume)),
                (4, Change::Clear(WarningCode::LowOutputVolume)),
                (5, Change::Raise(WarningCode::OutputMuted)),
            ]
        );
        let mut out = Vec::new();
        watch.reset(&mut out);
        assert_eq!(out, vec![Change::Clear(WarningCode::OutputMuted)]);
        watch.reset(&mut out);
        assert_eq!(out.len(), 1, "nothing left to clear");
    }

    #[test]
    fn the_keep_sound_lowering_is_the_remaining_attenuation_of_a_device_loopback_source() {
        // Question 16 A: the -70 dBFS minimum of the pause compaction goes down by what the Windows volume leaves after
        // the compensation, for a device-loopback channel only, never below -90 dBFS (the gate itself:
        // `analysis::tests::device_loopback_gate_minimum_follows_the_remaining_attenuation`).
        let low = output(Some(false), Some(-10.0), 0.0, None);
        assert_eq!(keep_sound_lowering_db(true, None), 0.0, "nothing reported yet");
        assert_eq!(keep_sound_lowering_db(true, Some(&low)), 10.0, "-80 dBFS");
        assert_eq!(keep_sound_lowering_db(true, Some(&output(Some(false), Some(-29.72), 29.72, None))), 0.0, "restored");
        assert_eq!(keep_sound_lowering_db(true, Some(&output(Some(false), Some(-45.0), 30.0, None))), 15.0, "-85 dBFS");
        assert_eq!(keep_sound_lowering_db(true, Some(&output(Some(false), Some(-60.0), 0.0, None))), 20.0, "floor -90 dBFS");
        assert_eq!(keep_sound_lowering_db(true, Some(&output(Some(false), Some(-45.0), 0.0, Some(false)))), 0.0, "tap before");
        assert_eq!(keep_sound_lowering_db(true, Some(&output(Some(false), None, 0.0, None))), 0.0, "no volume reported");
        assert_eq!(keep_sound_lowering_db(false, Some(&low)), 0.0, "an application capture keeps -70 dBFS");
    }
}

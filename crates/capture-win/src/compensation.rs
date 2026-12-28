//! Compensation of the Windows output volume in device loopback ("Весь звук ПК"; founder answer 16 Б).
//!
//! Many drivers put the loopback tap of an output endpoint after the endpoint's master volume: at the
//! founder's 14 % (-29.72 dB as the endpoint reports it) this PC looped a tone back 28.8 dB below the same
//! tone captured per process (decision D125), although the endpoint claims hardware volume support (mask
//! 0x7). The device-loopback source therefore multiplies what it captures by the inverse of the reported
//! volume, within these rules:
//!
//! - target gain = min(10^(-volume_db / 20), [`COMPENSATION_CAP_DB`] = +30 dB, about 31.6x); 0 dB while the
//!   output is muted (its loopback is digital silence anyway), while the volume is unknown, and for a volume
//!   at or above 0 dB;
//! - the gain never pushes a sample above full scale: on a block it is at most [`FULL_SCALE_LIMIT`] divided by
//!   the block's peak (it drops at the block's first sample when needed and climbs back like a volume change),
//!   and it never goes below 0 dB, so the compensation never attenuates what the device delivered;
//! - a new target (volume change, mute, a lifted limit) is reached within [`RAMP`] (20 ms) by a per-sample
//!   exponential ramp (linear in dB), so the gain never steps;
//! - proof that the tap sits before the volume (drivers that loop back at full level): a raw block peak above
//!   the volume factor times [`TAP_PROOF_MARGIN_DB`] cannot have passed that volume. Then `tap_after_volume`
//!   becomes `Some(false)` and the gain returns to 0 dB for the rest of the stream (the caller logs it once).
//!   Nothing proves "after" from one block, so it stays `None` until then. The factor is the largest volume
//!   read within the last [`VOLUME_MEMORY`] of the stream: blocks rendered just before a volume decrease are
//!   still in the queue for a moment. While the output is muted or its volume unknown nothing is proven.
//!
//! The proof margin is +3 dB rather than a +1 dB margin sized for resampler overshoot alone: this PC loops back
//! louder than the volume the endpoint reports (D125: 0.92 dB at a reported -29.72 dB, 28.8 dB below process
//! loopback; the compensated tone test: 0.55 dB at -17.26 dB). A +1 dB margin would leave 0.08 dB, so any
//! stream peaking at full scale (a system sound, a loud video after the engine's sample-rate conversion) would
//! falsely prove "before" on the founder's own PC and switch the compensation off for the whole recording. +3 dB
//! keeps 2 dB of headroom for such peaks and still proves a full-level tap within the first syllables at low
//! volumes (at -30 dB a peak above -27 dBFS proves it).
//!
//! The endpoint's `QueryHardwareSupport` flags switch nothing (this PC reports hardware volume and still loops
//! back after it); the Windows layer only logs them.
//!
//! Stream time is counted in frames (processed blocks plus the silence a loopback hands out without packets),
//! so the module is pure and platform independent (unit-tested).

use std::time::Duration;

use audio_pipeline::SourceConditions;

/// Most gain the compensation applies: +30 dB (about 31.6x), enough for the founder's 14 % (-29.72 dB).
pub const COMPENSATION_CAP_DB: f32 = 30.0;
/// No compensated sample goes above this (just under full scale).
pub const FULL_SCALE_LIMIT: f32 = 0.999;
/// A raw block peak this many dB above the volume factor proves that the loopback tap sits before the volume
/// (see the module docs for why it is 3 dB).
pub const TAP_PROOF_MARGIN_DB: f32 = 3.0;
/// A new target gain is reached within this time.
pub const RAMP: Duration = Duration::from_millis(20);
/// Fast click-free ramp used on the block that proves a pre-volume tap (W-R1).
pub const PROOF_RAMP: Duration = Duration::from_millis(5);
/// Ceiling on the proving block (-1 dBFS) so the transition neither hits full scale nor overshoots Opus (W-R1).
pub const PROOF_CEILING_DBFS: f32 = -1.0;
/// Minimum consecutive blocks above [`Compensator::proof_threshold`] required to prove a pre-volume tap (W-R1).
pub const TAP_PROOF_MIN_BLOCKS: u32 = 3;
/// Minimum sustained audio duration above [`Compensator::proof_threshold`] required to prove a pre-volume tap (W-R1).
pub const TAP_PROOF_DURATION: Duration = Duration::from_millis(80);
/// A higher volume read earlier still counts for the proof for this long of stream time.
pub const VOLUME_MEMORY: Duration = Duration::from_millis(500);

/// Ramps that would change the gain by less than this factor are skipped (about 0.001 dB).
const SAME_GAIN: f64 = 1.0e-4;

/// Decibels to a linear factor.
pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// A linear factor to decibels.
pub fn gain_to_db(gain: f32) -> f32 {
    20.0 * gain.log10()
}

/// What the recorded output endpoint reported at its last reading.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EndpointReading {
    /// `IAudioEndpointVolume::GetMute`; `None` when it could not be read.
    pub muted: Option<bool>,
    /// `IAudioEndpointVolume::GetMasterVolumeLevel` in dB (0.0 = full volume); `None` when it could not be read.
    pub volume_db: Option<f32>,
}

impl EndpointReading {
    /// Linear factor of the volume (1.0 at or above 0 dB); `None` when the volume is unknown.
    pub fn volume_factor(&self) -> Option<f32> {
        self.volume_db.filter(|db| db.is_finite()).map(|db| db_to_gain(db.min(0.0)))
    }
}

/// The gain that undoes `reading`'s volume: `min(10^(-volume_db / 20), +30 dB)`, and 1.0 (0 dB) while muted,
/// with an unknown volume or a volume at or above 0 dB.
pub fn target_gain(reading: &EndpointReading) -> f32 {
    if reading.muted == Some(true) {
        return 1.0;
    }
    match reading.volume_db {
        Some(db) if db.is_finite() => db_to_gain((-db).clamp(0.0, COMPENSATION_CAP_DB)),
        _ => 1.0,
    }
}

/// Peak absolute value of `samples` (0.0 for an empty slice; NaN values are ignored).
pub fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, &s| m.max(s.abs()))
}

/// The compensation state of one device-loopback stream (see the module docs).
#[derive(Debug, Clone)]
pub struct Compensator {
    reading: EndpointReading,
    ramp_frames: u64,
    proof_ramp_frames: u64,
    proof_min_frames: u64,
    memory_frames: u64,
    /// Frames of stream time so far.
    position: u64,
    /// Gain for the next frame (linear). f64, so that a ramp of 960 multiplications does not drift.
    gain: f64,
    /// Where the running ramp ends, its per-frame factor and the frames it has left.
    ramp_goal: f64,
    ramp_step: f64,
    ramp_left: u64,
    /// Sustained candidate proof counters: consecutive blocks and frames exceeding [`Self::proof_threshold`].
    proof_blocks: u32,
    proof_frames: u64,
    /// Sustained blocks proved that the tap sits before the volume: no compensation for the rest of the stream.
    tap_before_volume: bool,
    /// No frame has passed yet: the first target is taken at once (there is nothing to ramp from).
    fresh: bool,
    /// The largest volume factor of the readings superseded within the last [`VOLUME_MEMORY`], and the stream
    /// position up to which it counts.
    remembered_factor: f32,
    remembered_until: u64,
}

impl Compensator {
    /// A compensator for a stream of `sample_rate` frames per second (nothing read yet: 0 dB).
    pub fn new(sample_rate: u32) -> Self {
        let rate = u64::from(sample_rate.max(1));
        Self {
            reading: EndpointReading::default(),
            ramp_frames: (rate * RAMP.as_millis() as u64 / 1_000).max(1),
            proof_ramp_frames: (rate * PROOF_RAMP.as_millis() as u64 / 1_000).max(1),
            proof_min_frames: (rate * TAP_PROOF_DURATION.as_millis() as u64 / 1_000).max(1),
            memory_frames: rate * VOLUME_MEMORY.as_millis() as u64 / 1_000,
            position: 0,
            gain: 1.0,
            ramp_goal: 1.0,
            ramp_step: 1.0,
            ramp_left: 0,
            proof_blocks: 0,
            proof_frames: 0,
            tap_before_volume: false,
            fresh: true,
            remembered_factor: 0.0,
            remembered_until: 0,
        }
    }

    /// A new reading of the endpoint, taking effect at the current stream position.
    pub fn set_reading(&mut self, reading: EndpointReading) {
        if let Some(old) = self.reading.volume_factor() {
            if reading.volume_factor() != Some(old) {
                let still = if self.position <= self.remembered_until { self.remembered_factor } else { 0.0 };
                self.remembered_factor = old.max(still);
                self.remembered_until = self.position + self.memory_frames;
                // Candidate evidence from before a volume change is cleared; a proven latch stays monotone.
                self.proof_blocks = 0;
                self.proof_frames = 0;
            }
        }
        self.reading = reading;
    }

    /// The last reading.
    pub fn reading(&self) -> EndpointReading {
        self.reading
    }

    /// The volume-compensating gain wanted now, before the per-block limit (1.0 once the tap was proven to sit
    /// before the volume).
    pub fn target(&self) -> f32 {
        if self.tap_before_volume {
            1.0
        } else {
            target_gain(&self.reading)
        }
    }

    /// Gain the next frame gets, in dB (0.0 = none).
    pub fn gain_db(&self) -> f32 {
        (20.0 * self.gain.log10()) as f32
    }

    /// `Some(false)` once a block proved that the tap sits before the volume; `None` while unproven.
    pub fn tap_after_volume(&self) -> Option<bool> {
        if self.tap_before_volume {
            Some(false)
        } else {
            None
        }
    }

    /// A raw block peak above this proves that the tap sits before the volume; `None` while nothing can be
    /// proven (muted, volume unknown, already proven, or a threshold no sample can exceed).
    pub fn proof_threshold(&self) -> Option<f32> {
        if self.tap_before_volume || self.reading.muted == Some(true) {
            return None;
        }
        let current = self.reading.volume_factor()?;
        let remembered = if self.position <= self.remembered_until { self.remembered_factor } else { 0.0 };
        let threshold = current.max(remembered) * db_to_gain(TAP_PROOF_MARGIN_DB);
        (threshold < 1.0).then_some(threshold)
    }

    /// The conditions the source reports: the reading, the gain applied now and where the tap sits.
    pub fn conditions(&self) -> SourceConditions {
        SourceConditions {
            output_muted: self.reading.muted,
            output_volume_db: self.reading.volume_db,
            compensation_gain_db: self.gain_db(),
            tap_after_volume: self.tap_after_volume(),
        }
    }

    /// Compensate one block of interleaved `samples` in place. `raw_peak` is the block's peak as the device
    /// delivered it, before a surround fold (a fold adds channels up, which no volume would explain). Returns
    /// the volume factor the peak was compared with when this block proved that the tap sits before the volume.
    pub fn process(&mut self, samples: &mut [f32], channels: usize, raw_peak: f32) -> Option<f32> {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        // W-R1: require sustained consecutive blocks and stream duration above the proof threshold before
        // latching `tap_before_volume`, so a single transient spike cannot kill compensation for the stream.
        let proved = match self.proof_threshold() {
            Some(threshold) if raw_peak > threshold => {
                self.proof_blocks = self.proof_blocks.saturating_add(1);
                self.proof_frames = self.proof_frames.saturating_add(frames as u64);
                if self.proof_blocks >= TAP_PROOF_MIN_BLOCKS && self.proof_frames >= self.proof_min_frames {
                    self.tap_before_volume = true;
                    self.proof_blocks = 0;
                    self.proof_frames = 0;
                    Some(threshold / db_to_gain(TAP_PROOF_MARGIN_DB))
                } else {
                    None
                }
            }
            _ => {
                self.proof_blocks = 0;
                self.proof_frames = 0;
                None
            }
        };
        let block_peak = peak(samples);
        // The gain may lift the block's peak to the ceiling, never above it, and never attenuates.
        // On the block that proves a pre-volume tap, cap at -1 dBFS and ramp smoothly down to 0 dB over
        // `PROOF_RAMP` (5 ms) to avoid both a 0.999 full-scale slam and a 22 dB step discontinuity.
        let ceiling = if proved.is_some() { db_to_gain(PROOF_CEILING_DBFS) } else { FULL_SCALE_LIMIT };
        let limit = if block_peak > 0.0 { (ceiling / block_peak).max(1.0) } else { f32::INFINITY };
        let goal = self.target().min(limit);
        if self.fresh {
            self.jump_to(goal);
        } else if self.gain > f64::from(limit) {
            // Attack at the first sample of the block: every sample of it must stay under the ceiling.
            self.jump_to(limit);
        }
        if proved.is_some() {
            self.retarget_over(goal, self.proof_ramp_frames);
        } else {
            self.retarget(goal);
        }
        for frame in samples.chunks_exact_mut(channels) {
            // The clamp only absorbs rounding: the ramp never leaves [1, limit] by itself.
            let gain = self.next_gain().clamp(1.0, limit);
            for sample in frame {
                *sample *= gain;
            }
        }
        // Samples of an incomplete trailing frame (a block never has one) keep the gain of the last frame.
        let whole = frames * channels;
        if whole < samples.len() {
            let gain = (self.gain as f32).clamp(1.0, limit);
            for sample in &mut samples[whole..] {
                *sample *= gain;
            }
        }
        self.position += frames as u64;
        proved
    }

    /// Let `frames` of stream time pass without samples (the silence a loopback hands out while the endpoint
    /// delivers no packets): a ramp in progress moves on, a new target is taken.
    pub fn advance(&mut self, frames: u64) {
        if frames == 0 {
            return;
        }
        self.proof_blocks = 0;
        self.proof_frames = 0;
        let goal = self.target();
        if self.fresh {
            self.jump_to(goal);
        } else {
            self.retarget(goal);
        }
        if self.ramp_left > 0 {
            if frames >= self.ramp_left {
                self.gain = self.ramp_goal;
                self.ramp_left = 0;
            } else {
                self.gain *= self.ramp_step.powf(frames as f64);
                self.ramp_left -= frames;
            }
        }
        self.position += frames;
    }

    fn jump_to(&mut self, gain: f32) {
        self.gain = f64::from(gain);
        self.ramp_goal = self.gain;
        self.ramp_left = 0;
        self.fresh = false;
    }

    /// Head for `goal` within [`RAMP`], unless the running ramp already goes there.
    fn retarget(&mut self, goal: f32) {
        self.retarget_over(goal, self.ramp_frames);
    }

    /// Head for `goal` within `over_frames`, unless the running ramp already goes there.
    fn retarget_over(&mut self, goal: f32, over_frames: u64) {
        let goal = f64::from(goal);
        let over_frames = over_frames.max(1);
        if self.ramp_left > 0 && (goal / self.ramp_goal - 1.0).abs() <= SAME_GAIN {
            return;
        }
        if (goal / self.gain - 1.0).abs() <= SAME_GAIN {
            self.gain = goal;
            self.ramp_goal = goal;
            self.ramp_left = 0;
            return;
        }
        self.ramp_goal = goal;
        self.ramp_left = over_frames;
        self.ramp_step = (goal / self.gain).powf(1.0 / over_frames as f64);
    }

    /// The gain for the current frame; moves the ramp one frame on.
    fn next_gain(&mut self) -> f32 {
        let gain = self.gain;
        if self.ramp_left > 0 {
            self.ramp_left -= 1;
            self.gain = if self.ramp_left == 0 { self.ramp_goal } else { self.gain * self.ramp_step };
        }
        gain as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    /// The founder's 14 % as this PC's endpoint reports it (D125).
    const FOUNDER_DB: f32 = -29.72;

    fn reading(muted: bool, volume_db: f32) -> EndpointReading {
        EndpointReading { muted: Some(muted), volume_db: Some(volume_db) }
    }

    /// Interleaved stereo 1 kHz sine of `frames` frames at `amplitude`, continuing from `phase` (radians).
    fn sine(frames: usize, amplitude: f32, phase: &mut f32) -> Vec<f32> {
        let step = std::f32::consts::TAU * 1_000.0 / RATE as f32;
        let mut out = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            let v = amplitude * phase.sin();
            out.push(v);
            out.push(v);
            *phase = (*phase + step) % std::f32::consts::TAU;
        }
        out
    }

    /// Deterministic pseudo-random numbers in [0, 1) (xorshift64), so the property test needs no crate.
    struct Noise(u64);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 24) as f32
        }
    }

    #[test]
    fn compensation_gain_follows_the_volume_up_to_its_cap() {
        // The founder's volume: +29.72 dB, which brings a tone that came back 29.72 dB down to its level.
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, FOUNDER_DB));
        let mut phase = 0.0;
        let factor = db_to_gain(FOUNDER_DB);
        let mut block = sine(480, 0.1 * factor, &mut phase);
        let raw = peak(&block);
        assert_eq!(c.process(&mut block, 2, raw), None);
        assert!((c.gain_db() - 29.72).abs() < 0.01, "gain {} dB", c.gain_db());
        assert!((peak(&block) - 0.1).abs() < 0.001, "restored peak {}", peak(&block));

        // Below -30 dB the cap holds; mute, an unknown volume and a volume above 0 dB get no gain.
        for (r, want_db) in [
            (reading(false, -45.0), COMPENSATION_CAP_DB),
            (reading(false, -30.0), 30.0),
            (reading(false, -6.0), 6.0),
            (reading(false, 0.0), 0.0),
            (reading(false, 4.5), 0.0),
            (reading(true, FOUNDER_DB), 0.0),
            (EndpointReading { muted: Some(false), volume_db: None }, 0.0),
            (EndpointReading { muted: None, volume_db: Some(-12.0) }, 12.0),
            (EndpointReading { muted: Some(false), volume_db: Some(f32::NAN) }, 0.0),
        ] {
            let mut c = Compensator::new(RATE);
            c.set_reading(r);
            let mut quiet = sine(480, 1e-4, &mut phase);
            let raw = peak(&quiet);
            c.process(&mut quiet, 2, raw);
            assert!((c.gain_db() - want_db).abs() < 0.01, "{r:?}: gain {} dB, want {want_db}", c.gain_db());
            let conditions = c.conditions();
            assert_eq!(conditions.compensation_gain_db, c.gain_db());
            assert_eq!(conditions.output_muted, r.muted);
            assert_eq!(conditions.output_volume_db.map(f32::to_bits), r.volume_db.map(f32::to_bits));
            assert_eq!(conditions.tap_after_volume, None, "nothing proves the tap is after the volume");
        }

        // A volume change ramps to the new target within 20 ms (960 frames), per sample, without a step.
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, FOUNDER_DB));
        let mut warm = sine(480, 0.001, &mut phase);
        let raw = peak(&warm);
        c.process(&mut warm, 2, raw);
        c.set_reading(reading(false, -12.0));
        let mut gains = Vec::new();
        for _ in 0..3 {
            // A constant signal shows the gain of every frame.
            let mut block = vec![0.01f32; 480 * 2];
            c.process(&mut block, 2, 0.01);
            gains.extend(block.as_chunks::<2>().0.iter().map(|f| f[0] / 0.01));
        }
        let start = db_to_gain(29.72);
        let end = db_to_gain(12.0);
        assert!((gains[0] - start).abs() / start < 1e-4, "the ramp starts from the old gain: {}", gains[0]);
        assert!((gains[960] - end).abs() / end < 1e-4, "the target is reached after 960 frames: {}", gains[960]);
        assert!(gains[480] < start && gains[480] > end, "half-way the gain is between: {}", gains[480]);
        let worst = gains.windows(2).map(|w| (gain_to_db(w[1]) - gain_to_db(w[0])).abs()).fold(0.0f32, f32::max);
        let even = (29.72 - 12.0) / 960.0;
        assert!(worst < even * 1.01, "a step of {worst} dB between samples (an even ramp moves {even} dB)");
        assert!(gains[960..].iter().all(|&g| (g - end).abs() / end < 1e-4), "the gain stays at the target");
    }

    #[test]
    fn compensation_stops_when_a_peak_proves_the_tap_is_before_the_volume() {
        let factor = db_to_gain(FOUNDER_DB);
        let threshold = factor * db_to_gain(TAP_PROOF_MARGIN_DB);
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, FOUNDER_DB));
        assert_eq!(c.proof_threshold(), Some(threshold));
        // Peaks a tap after the volume can produce (up to the margin above the volume factor) prove nothing.
        for raw in [0.0, factor * 0.5, factor, threshold * 0.999] {
            let mut block = vec![raw; 960];
            assert_eq!(c.process(&mut block, 2, raw), None, "a peak of {raw} proves nothing");
            assert_eq!(c.tap_after_volume(), None);
        }
        let mut quiet = vec![1e-3f32; 960 * 2];
        c.process(&mut quiet, 2, 1e-3);
        assert!((c.gain_db() - 29.72).abs() < 0.01, "still compensating: {} dB", c.gain_db());

        // W-R1: a single transient block above the threshold must NOT latch tap_before_volume.
        let raw = threshold * 1.001;
        let mut transient = vec![raw; 960]; // 10 ms stereo
        assert_eq!(c.process(&mut transient, 2, raw), None, "a single 10 ms spike must not prove a pre-volume tap");
        assert_eq!(c.tap_after_volume(), None);
        // Followed by a normal quiet block: candidate counter resets, compensation stays active.
        let mut quiet_reset = vec![1e-3f32; 960 * 2];
        c.process(&mut quiet_reset, 2, 1e-3);
        assert_eq!(c.tap_after_volume(), None);
        assert!((c.gain_db() - 29.72).abs() < 0.01, "compensation recovers after transient: {} dB", c.gain_db());

        // Sustained peaks (>= TAP_PROOF_MIN_BLOCKS and >= TAP_PROOF_DURATION = 80 ms): the tap sits before volume.
        let mut compared = None;
        let mut last_block = Vec::new();
        for _ in 0..8 {
            let mut block = vec![raw; 960]; // 10 ms stereo per block -> 8 blocks = 80 ms
            if let Some(val) = c.process(&mut block, 2, raw) {
                compared = Some(val);
                last_block = block;
                break;
            }
        }
        let compared = compared.expect("sustained peaks over 80 ms prove the tap sits before the volume");
        assert!((compared - factor).abs() < 1e-6, "compared with the volume factor {factor}, got {compared}");
        assert_eq!(c.tap_after_volume(), Some(false));
        assert_eq!(c.conditions().tap_after_volume, Some(false));
        let proof_ceiling = db_to_gain(PROOF_CEILING_DBFS);
        assert!(
            peak(&last_block) <= proof_ceiling * (1.0 + 1e-5),
            "the proving block stays under -1 dBFS ({proof_ceiling}), got {}",
            peak(&last_block)
        );
        // After the 5 ms proof ramp finishes within the 10 ms proving block, gain is already back to 0 dB.
        assert!(c.gain_db().abs() < 1e-3, "back to 0 dB within 5 ms proof ramp: {} dB", c.gain_db());
        c.set_reading(reading(false, -40.0));
        let mut later = vec![1e-3f32; 960 * 2];
        c.process(&mut later, 2, 1e-3);
        assert!(c.gain_db().abs() < 1e-3 && c.proof_threshold().is_none(), "stays off for the rest of the stream");
        assert!(later.iter().all(|&s| s == 1e-3), "samples pass unchanged");

        // A block rendered before a volume decrease (still in the queue) proves nothing: the higher volume
        // counts for 0.5 s of stream time, then the new one alone (once sustained).
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, -6.0));
        let mut warm = vec![0.2f32; 960];
        c.process(&mut warm, 2, 0.2);
        c.set_reading(reading(false, FOUNDER_DB));
        let mut late = vec![0.4f32; 960];
        assert_eq!(c.process(&mut late, 2, 0.4), None, "rendered at -6 dB before the decrease");
        c.advance(u64::from(RATE / 2));
        let mut proved_after_memory = false;
        for _ in 0..8 {
            let mut loud = vec![0.4f32; 960];
            if c.process(&mut loud, 2, 0.4).is_some() {
                proved_after_memory = true;
                break;
            }
        }
        assert!(proved_after_memory, "0.5 s later only the new volume counts once sustained");

        // Muted, unknown volume, or a volume where no sample can exceed the threshold: nothing is proven.
        for r in
            [reading(true, FOUNDER_DB), EndpointReading { muted: Some(false), volume_db: None }, reading(false, -2.0), reading(false, 0.0)]
        {
            let mut c = Compensator::new(RATE);
            c.set_reading(r);
            for _ in 0..10 {
                let mut full = vec![1.0f32; 960];
                assert_eq!(c.process(&mut full, 2, 1.0), None, "{r:?}");
            }
            assert_eq!(c.tap_after_volume(), None, "{r:?}");
        }
    }

    #[test]
    fn compensated_samples_never_exceed_full_scale() {
        // Loud blocks at low volumes (a tap after the volume with a hot mix, or one before the volume that is not
        // proven yet): the gain on each block is at most 0.999 / its peak, from its first sample on, and never
        // below 0 dB.
        let mut noise = Noise(0x9E37_79B9_7F4A_7C15);
        let mut c = Compensator::new(RATE);
        let mut worst = 0.0f32;
        for i in 0..2_000 {
            // A volume change every 50 blocks, between -60 dB and 0 dB.
            if i % 50 == 0 {
                c.set_reading(reading(false, -60.0 * noise.next()));
            }
            let frames = 1 + (noise.next() * 1_000.0) as usize;
            // Block peaks from silence to just under the proof threshold of the moment (compensation stays on,
            // so the gain is as large as it gets).
            let level = c.proof_threshold().unwrap_or(1.0) * noise.next() * 0.999;
            let mut block: Vec<f32> = (0..frames * 2).map(|_| level * (2.0 * noise.next() - 1.0)).collect();
            let delivered = block.clone();
            assert_eq!(c.process(&mut block, 2, peak(&delivered)), None, "block {i} must not prove anything");
            for (out, input) in block.iter().zip(&delivered) {
                assert!(out.abs() <= FULL_SCALE_LIMIT.max(input.abs()) * (1.0 + 1e-6), "{out} from {input} (block {i})");
                assert!(out.abs() >= input.abs(), "attenuated: {out} from {input} (block {i})");
            }
            worst = worst.max(peak(&block));
        }
        assert!(worst > 0.99, "the test drove blocks into the limit (worst peak {worst})");

        // A loud block right after quiet audio at the cap: the limit holds from the block's first sample.
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, -40.0));
        let mut quiet = vec![1e-4f32; 960];
        c.process(&mut quiet, 2, 1e-4);
        assert!((c.gain_db() - COMPENSATION_CAP_DB).abs() < 0.01);
        let mut hot = vec![0.0f32; 960];
        hot[0] = 0.05;
        hot[1] = -0.05;
        c.process(&mut hot, 2, 0.05);
        assert!(peak(&hot) <= FULL_SCALE_LIMIT, "first sample {} over the limit", hot[0]);
        assert!((peak(&hot) - FULL_SCALE_LIMIT).abs() < 1e-4, "the limit is used, not less: {}", peak(&hot));
        // Material already at full scale stays as delivered (the gain never goes below 0 dB).
        let mut c = Compensator::new(RATE);
        c.set_reading(reading(false, 0.0));
        let mut full = vec![1.0f32, -1.0, 0.5, -0.5];
        c.process(&mut full, 2, 1.0);
        assert_eq!(full, vec![1.0, -1.0, 0.5, -0.5]);
    }

    #[test]
    fn silence_handed_out_without_packets_moves_the_ramp_on() {
        let mut c = Compensator::new(RATE);
        // Silence before the first packet takes the target at once.
        c.set_reading(reading(false, -20.0));
        c.advance(4_800);
        assert!((c.gain_db() - 20.0).abs() < 0.01);
        // A volume change during silence is reached once 20 ms of it passed.
        c.set_reading(reading(false, -26.0));
        c.advance(480);
        assert!(c.gain_db() > 20.0 && c.gain_db() < 26.0, "half-way: {} dB", c.gain_db());
        c.advance(480);
        assert!((c.gain_db() - 26.0).abs() < 0.01, "{} dB", c.gain_db());
        c.advance(0);
        assert!((c.gain_db() - 26.0).abs() < 0.01);
    }
}

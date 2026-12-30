//! The listening mix of the MP3 export (contract revision 5, QUESTIONS.md D154 / macOS D90). One mono track that a
//! phone, a single earbud or the person a mail goes to plays as the whole conversation, at a steady loudness. The
//! `.opus` and `.wav` exports are never processed: they stay the recording as it was made.
//!
//! Ported from `ironmemo-macos-app/crates/audio-pipeline/src/mixdown.rs` so both OSes write the same MP3 under
//! `ExportFormat::Mp3` of the shared Rev 5 enum. The only local change is an inline `power_to_dbfs` (Windows has no
//! shared `dsp` module yet).
//!
//! - Stereo recordings (L = microphone, R = system audio, AUDIO-POLICY.md §3) are summed to mono: one earbud hears the
//!   user and the other everyone else. The microphone has no echo canceller, so on loudspeakers it also picks up the
//!   other side a few tens of milliseconds late, and summed, that copy would sound like an echo. While the other side
//!   talks and the microphone is far quieter than it - its leak, not the user's own voice - the microphone is turned
//!   down by [`DUCK_DB`] ([`MonoMix`]). It turns back up within 10 ms when the user speaks.
//! - The mix is measured with ITU-R BS.1770 (K-weighting, 400 ms blocks with 75 % overlap, absolute and relative
//!   gates; [`Loudness`]) and brought to [`TARGET_LUFS`]: a mono file plays on both earbuds, about 3 LU louder than
//!   it measures, so -19 LUFS mono is heard like the -16 LKFS Apple asks of podcasts. The MP3's mix aims
//!   [`MP3_CODING_LOSS_LU`] higher, which the coding takes off again.
//! - A look-ahead limiter ([`Limiter`]) keeps every sample at or below [`CEILING_DBFS`], leaving room for the peaks
//!   MP3 coding adds (Apple: true peak at most -1 dBFS).

use std::collections::VecDeque;
use std::f64::consts::PI;

/// Integrated loudness of the listening mix (LUFS, mono).
pub const TARGET_LUFS: f64 = -19.0;
/// The MP3 export's mix aims this much above [`TARGET_LUFS`], because LAME's coding at 48 kbit/s takes about as much
/// off again (its quantizer rounds toward zero): 0.43-0.50 LU measured on test tones and on the two calls of 30.12.
pub const MP3_CODING_LOSS_LU: f64 = 0.45;
/// The normalizing gain stays within this many dB of unity.
pub const MAX_GAIN_DB: f64 = 20.0;
/// No sample of the mix goes above this level (dBFS, sample peak).
pub const CEILING_DBFS: f64 = -2.0;
/// How far the microphone is turned down while only its leak of the other side is heard.
pub const DUCK_DB: f64 = -12.0;
/// The other side counts as talking when its 20 ms frame is above this level (dBFS RMS)...
pub const DUCK_ACTIVE_DBFS: f32 = -45.0;
/// ...and the microphone counts as its leak when it is at least this much quieter in the same frame (dB).
pub const DUCK_MARGIN_DB: f32 = 10.0;
/// Turning down is slow, so a leak's onset costs little; turning back up is fast, so the user's first syllable stays.
const DUCK_ATTACK_S: f64 = 0.080;
const DUCK_RELEASE_S: f64 = 0.010;
const LIMITER_LOOKAHEAD_S: f64 = 0.005;
const LIMITER_RELEASE_S: f64 = 0.100;

/// dBFS reported for digital silence. `log10(0)` is -∞, so every level is clamped to this floor.
const DBFS_FLOOR: f32 = -120.0;

/// Converts a mean square (power) to dBFS, clamped to [`DBFS_FLOOR`]. Inlined from the macOS shared `dsp` module.
fn power_to_dbfs(mean_square: f64) -> f32 {
    if mean_square <= 0.0 || !mean_square.is_finite() {
        return DBFS_FLOOR;
    }
    let db = 10.0 * mean_square.log10();
    (db as f32).max(DBFS_FLOOR)
}

pub fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Per-sample coefficient of a one-pole smoother with time constant `seconds`.
fn one_pole(seconds: f64, rate: u32) -> f64 {
    1.0 - (-1.0 / (seconds * f64::from(rate))).exp()
}

/// The gain (linear) that brings a mix measured at `loudness` LUFS to `target_lufs`, within ±[`MAX_GAIN_DB`]; 1 when
/// nothing rose above the absolute gate (silence).
pub fn normalizing_gain(loudness: Option<f64>, target_lufs: f64) -> f32 {
    match loudness {
        Some(l) => db_to_gain((target_lufs - l).clamp(-MAX_GAIN_DB, MAX_GAIN_DB)) as f32,
        None => 1.0,
    }
}

/// Sums a recording to one channel; for stereo with the microphone ducked under its own leak of the other side.
#[derive(Debug, Clone)]
pub struct MonoMix {
    channels: usize,
    frame: usize,
    pending: Vec<f32>,
    gain: f64,
    duck: f64,
    attack: f64,
    release: f64,
}

impl MonoMix {
    pub fn new(rate: u32, channels: u16) -> Self {
        MonoMix {
            channels: usize::from(channels.max(1)),
            frame: (rate as usize / 50).max(1),
            pending: Vec::new(),
            gain: 1.0,
            duck: db_to_gain(DUCK_DB),
            attack: one_pole(DUCK_ATTACK_S, rate),
            release: one_pole(DUCK_RELEASE_S, rate),
        }
    }

    /// Appends the mono mix of the interleaved `samples` to `out`. Stereo goes in whole 20 ms frames; a partial frame
    /// waits for the next call or [`MonoMix::finish`].
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        if self.channels == 1 {
            out.extend_from_slice(samples);
            return;
        }
        self.pending.extend_from_slice(samples);
        let whole = self.pending.len() / (2 * self.frame) * (2 * self.frame);
        let pending = std::mem::take(&mut self.pending);
        for frame in pending[..whole].chunks_exact(2 * self.frame) {
            self.mix_frame(frame, out);
        }
        self.pending = pending[whole..].to_vec();
    }

    /// Mixes what is left (less than one frame).
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            self.mix_frame(&rest, out);
        }
    }

    fn mix_frame(&mut self, frame: &[f32], out: &mut Vec<f32>) {
        let n = frame.len() / 2;
        let (mut mic, mut sys) = (0f64, 0f64);
        for pair in frame.chunks_exact(2) {
            let (m, s) = (pair[0], pair[1]);
            mic += f64::from(m) * f64::from(m);
            sys += f64::from(s) * f64::from(s);
        }
        let (mic_db, sys_db) = (power_to_dbfs(mic / n as f64), power_to_dbfs(sys / n as f64));
        let target = if sys_db > DUCK_ACTIVE_DBFS && mic_db < sys_db - DUCK_MARGIN_DB { self.duck } else { 1.0 };
        let coef = if target < self.gain { self.attack } else { self.release };
        for pair in frame.chunks_exact(2) {
            let (m, s) = (pair[0], pair[1]);
            self.gain += (target - self.gain) * coef;
            out.push((f64::from(m) * self.gain + f64::from(s)) as f32);
        }
    }
}

/// One second-order section (transposed direct form II, f64).
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 3],
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 3]) -> Self {
        Biquad { b, a, z1: 0.0, z2: 0.0 }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z1;
        self.z1 = self.b[1] * x - self.a[1] * y + self.z2;
        self.z2 = self.b[2] * x - self.a[2] * y;
        y
    }
}

/// The two K-weighting filters of ITU-R BS.1770 for any sample rate: the analogue prototypes of the standard's
/// 48 kHz coefficients (high shelf about +4 dB above 1.7 kHz, then the RLB high-pass near 38 Hz) through the
/// bilinear transform, as libebur128 derives them.
fn k_weighting(rate: u32) -> (Biquad, Biquad) {
    let rate = f64::from(rate);
    let (f0, gain_db, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (PI * f0 / rate).tan();
    let vh = 10f64.powf(gain_db / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad::new(
        [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
    );
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (PI * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let highpass = Biquad::new([1.0, -2.0, 1.0], [1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0]);
    (shelf, highpass)
}

/// Integrated loudness of one channel after ITU-R BS.1770-4: K-weighted mean square in 400 ms blocks every 100 ms,
/// an absolute gate at -70 LUFS and a relative gate 10 LU below the mean of the blocks above it.
#[derive(Debug, Clone)]
pub struct Loudness {
    shelf: Biquad,
    highpass: Biquad,
    hop: usize,
    acc: f64,
    acc_n: usize,
    /// Sums of squares of the last four 100 ms steps.
    steps: VecDeque<f64>,
    /// Mean square of every 400 ms block.
    blocks: Vec<f64>,
}

impl Loudness {
    pub fn new(rate: u32) -> Self {
        let (shelf, highpass) = k_weighting(rate);
        Loudness { shelf, highpass, hop: (rate as usize / 10).max(1), acc: 0.0, acc_n: 0, steps: VecDeque::with_capacity(4), blocks: Vec::new() }
    }

    pub fn push(&mut self, samples: &[f32]) {
        for &x in samples {
            let y = self.highpass.run(self.shelf.run(f64::from(x)));
            self.acc += y * y;
            self.acc_n += 1;
            if self.acc_n == self.hop {
                if self.steps.len() == 4 {
                    self.steps.pop_front();
                }
                self.steps.push_back(self.acc);
                if self.steps.len() == 4 {
                    self.blocks.push(self.steps.iter().sum::<f64>() / (4 * self.hop) as f64);
                }
                self.acc = 0.0;
                self.acc_n = 0;
            }
        }
    }

    /// The integrated loudness (LUFS), or `None` when no 400 ms block rose above the absolute gate.
    pub fn integrated(&self) -> Option<f64> {
        let lufs = |z: f64| -0.691 + 10.0 * z.log10();
        let above: Vec<f64> = self.blocks.iter().copied().filter(|&z| z > 0.0 && lufs(z) > -70.0).collect();
        if above.is_empty() {
            return None;
        }
        let relative = lufs(above.iter().sum::<f64>() / above.len() as f64) - 10.0;
        let gated: Vec<f64> = above.into_iter().filter(|&z| lufs(z) > relative).collect();
        Some(lufs(gated.iter().sum::<f64>() / gated.len() as f64))
    }
}

/// A look-ahead peak limiter. Each sample leaves [`LIMITER_LOOKAHEAD_S`] late with a gain that is the moving
/// average, over the look-ahead, of the held minimum of the gains the coming samples need (released over
/// [`LIMITER_RELEASE_S`]); every value averaged is at most the gain the sample itself needs, so no sample leaves
/// above the ceiling, and a mix below the ceiling leaves unchanged.
#[derive(Debug, Clone)]
pub struct Limiter {
    ceiling: f64,
    look: usize,
    release: f64,
    delay: VecDeque<f32>,
    needs: VecDeque<f64>,
    window: VecDeque<(u64, f64)>,
    held: VecDeque<f64>,
    held_sum: f64,
    last: f64,
    pushed: u64,
    emitted: u64,
}

impl Limiter {
    pub fn new(rate: u32) -> Self {
        let look = ((LIMITER_LOOKAHEAD_S * f64::from(rate)).round() as usize).max(1);
        Limiter {
            ceiling: db_to_gain(CEILING_DBFS),
            look,
            release: one_pole(LIMITER_RELEASE_S, rate),
            delay: VecDeque::with_capacity(look + 1),
            needs: VecDeque::with_capacity(look + 1),
            window: VecDeque::new(),
            held: std::iter::repeat(1.0).take(look).collect(),
            held_sum: look as f64,
            last: 1.0,
            pushed: 0,
            emitted: 0,
        }
    }

    pub fn process(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        for &x in samples {
            let need = if f64::from(x.abs()) > self.ceiling { self.ceiling / f64::from(x.abs()) } else { 1.0 };
            self.delay.push_back(x);
            self.needs.push_back(need);
            self.admit(need);
            if self.pushed > self.look as u64 {
                self.emit(out);
            }
        }
    }

    pub fn finish(&mut self, out: &mut Vec<f32>) {
        while !self.delay.is_empty() {
            self.admit(1.0);
            self.emit(out);
        }
    }

    fn admit(&mut self, need: f64) {
        while self.window.back().is_some_and(|&(_, g)| g >= need) {
            self.window.pop_back();
        }
        self.window.push_back((self.pushed, need));
        self.pushed += 1;
    }

    fn emit(&mut self, out: &mut Vec<f32>) {
        let k = self.emitted;
        while self.window.front().is_some_and(|&(i, _)| i < k) {
            self.window.pop_front();
        }
        let held_min = self.window.front().map_or(1.0, |&(_, g)| g);
        self.last = held_min.min(self.last + (1.0 - self.last) * self.release);
        self.held.push_back(self.last);
        self.held_sum += self.last;
        if self.held.len() > self.look + 1 {
            self.held_sum -= self.held.pop_front().unwrap_or(0.0);
        }
        let gain = (self.held_sum / self.held.len() as f64).min(1.0);
        let (Some(x), Some(need)) = (self.delay.pop_front(), self.needs.pop_front()) else { return };
        out.push((f64::from(x) * gain.min(need)) as f32);
        self.emitted += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;

    fn sine(freq_hz: f64, peak: f64, rate: u32, start_frame: u64, frames: usize) -> Vec<f32> {
        let step = 2.0 * PI * freq_hz / f64::from(rate);
        (0..frames).map(|i| (peak * ((start_frame + i as u64) as f64 * step).sin()) as f32).collect()
    }

    fn rms_dbfs(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return DBFS_FLOOR;
        }
        let ms = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / samples.len() as f64;
        power_to_dbfs(ms)
    }

    fn peak_dbfs(samples: &[f32]) -> f32 {
        let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
        if peak <= 0.0 { DBFS_FLOOR } else { (20.0 * f64::from(peak).log10()) as f32 }
    }

    fn loudness_of(samples: &[f32], rate: u32) -> Option<f64> {
        let mut m = Loudness::new(rate);
        m.push(samples);
        m.integrated()
    }

    /// The filters derived for 48 kHz are the coefficients ITU-R BS.1770 tabulates (Tables 1 and 2).
    #[test]
    fn k_weighting_at_48_khz_is_the_standard_s_table() {
        let (shelf, hp) = k_weighting(48_000);
        let close = |a: &[f64; 3], b: [f64; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6);
        assert!(close(&shelf.b, [1.53512485958697, -2.69169618940638, 1.19839281085285]));
        assert!(close(&shelf.a, [1.0, -1.69065929318241, 0.73248077421585]));
        assert!(close(&hp.b, [1.0, -2.0, 1.0]) && close(&hp.a, [1.0, -1.99004745483398, 0.99007225036621]));
    }

    /// BS.1770: a 997 Hz sine at full scale in one channel reads -3.01 LKFS; levels follow in dB, at 16 kHz as at 48.
    #[test]
    fn a_997_hz_sine_reads_its_level_minus_3_01_at_16_and_48_khz() {
        for rate in [16_000, 48_000] {
            for peak in [1.0, 0.1, 0.01] {
                let tone = sine(997.0, peak, rate, 0, rate as usize * 5);
                let l = loudness_of(&tone, rate).expect("loud enough");
                let expected = 20.0 * peak.log10() - 3.01;
                assert!((l - expected).abs() < 0.1, "{rate} Hz, peak {peak}: {l:.3} LUFS, expected {expected:.3}");
            }
        }
    }

    #[test]
    fn the_gates_drop_silence_and_the_much_quieter_part() {
        let loud = sine(997.0, 0.1, RATE, 0, RATE as usize * 10);
        let mut with_silence = loud.clone();
        with_silence.extend(std::iter::repeat(0.0).take(RATE as usize * 10));
        let reference = loudness_of(&loud, RATE).expect("loud");
        assert!((loudness_of(&with_silence, RATE).expect("loud") - reference).abs() < 0.1);
        assert_eq!(loudness_of(&vec![0.0; RATE as usize * 3], RATE), None);
        assert_eq!(normalizing_gain(None, TARGET_LUFS), 1.0);
    }

    #[test]
    fn the_normalizing_gain_reaches_the_target_within_its_limits() {
        let db = |g: f32| 20.0 * f64::from(g).log10();
        assert!((db(normalizing_gain(Some(-25.0), TARGET_LUFS)) - 6.0).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-10.0), TARGET_LUFS)) + 9.0).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-25.0), TARGET_LUFS + MP3_CODING_LOSS_LU)) - 6.45).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-60.0), TARGET_LUFS)) - MAX_GAIN_DB).abs() < 1e-4);
    }

    #[test]
    fn the_limiter_passes_a_quiet_mix_unchanged_and_keeps_the_length() {
        let quiet = sine(440.0, 0.5, RATE, 0, 12_345);
        for split in [1, 7, 80, 1_000, 12_345] {
            let mut lim = Limiter::new(RATE);
            let mut out = Vec::new();
            for part in quiet.chunks(split) {
                lim.process(part, &mut out);
            }
            lim.finish(&mut out);
            assert_eq!(out, quiet, "split {split}");
        }
    }

    #[test]
    fn the_limiter_never_leaves_the_ceiling() {
        let ceiling = db_to_gain(CEILING_DBFS) as f32;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut noise = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0
        };
        let loud: Vec<f32> = (0..RATE as usize * 3).map(|i| noise() * if i % 4_000 < 400 { 4.0 } else { 0.7 }).collect();
        let mut lim = Limiter::new(RATE);
        let mut out = Vec::new();
        for part in loud.chunks(333) {
            lim.process(part, &mut out);
        }
        lim.finish(&mut out);
        assert_eq!(out.len(), loud.len());
        let peak = out.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak <= ceiling + 1e-6);
    }

    #[test]
    fn the_mix_ducks_the_microphone_only_under_its_own_leak() {
        let n = RATE as usize * 2;
        let far: Vec<f32> = sine(1_000.0, 0.1, RATE, 0, n);
        let delay = 640;
        let leak: Vec<f32> = (0..n).map(|i| if i >= delay { far[i - delay] * 0.178 } else { 0.0 }).collect();
        let user = sine(300.0, 0.1, RATE, 0, n);
        let interleave = |mic: &[f32], sys: &[f32]| mic.iter().zip(sys).flat_map(|(m, s)| [*m, *s]).collect::<Vec<f32>>();
        let mix = |mic: &[f32], sys: &[f32]| {
            let mut m = MonoMix::new(RATE, 2);
            let mut out = Vec::new();
            for part in interleave(mic, sys).chunks(2 * 777) {
                m.push(part, &mut out);
            }
            m.finish(&mut out);
            assert_eq!(out.len(), mic.len());
            out
        };
        let silent = vec![0.0f32; n];
        let mixed = mix(&leak, &far);
        let residue: Vec<f32> = mixed.iter().zip(&far).map(|(m, f)| m - f).collect();
        let (leak_db, residue_db) = (rms_dbfs(&leak[RATE as usize..]), rms_dbfs(&residue[RATE as usize..]));
        assert!((leak_db - residue_db - 12.0).abs() < 0.5, "leak {leak_db:.1} dBFS, in the mix {residue_db:.1} dBFS");
        assert_eq!(mix(&user, &silent), user);
        let both = mix(&user, &far);
        let user_part: Vec<f32> = both.iter().zip(&far).map(|(m, f)| m - f).collect();
        assert!((rms_dbfs(&user_part[RATE as usize..]) - rms_dbfs(&user[RATE as usize..])).abs() < 0.01);
        let mut m = MonoMix::new(RATE, 1);
        let mut out = Vec::new();
        m.push(&user, &mut out);
        m.finish(&mut out);
        assert_eq!(out, user);
        assert!(peak_dbfs(&both) < 0.0);
    }
}

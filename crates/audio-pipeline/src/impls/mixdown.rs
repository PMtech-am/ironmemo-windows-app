//! The listening mix of the MP3 export (contract revision 7, QUESTIONS.md D156 / macOS D96). One mono track that a
//! phone, a single earbud or the person a mail goes to plays as the whole conversation, at a steady loudness. The
//! `.opus` and `.wav` exports are never processed: they stay the recording as it was made.
//!
//! Ported from `ironmemo-macos-app/crates/audio-pipeline/src/mixdown.rs` so both OSes write the same MP3 under
//! `ExportFormat::Mp3`. The only local change is an inline `power_to_dbfs` (Windows has no shared `dsp` module yet)
//! and two Rust-safe swaps (`chunks_exact(2)` for `[T]::as_chunks::<2>()`; `std::iter::repeat().take()` for
//! `std::iter::repeat_n`).
//!
//! - Stereo recordings (L = microphone, R = system audio, AUDIO-POLICY.md §3) are summed to mono: played as recorded,
//!   one earbud hears only the user and the other only everyone else. The microphone has no echo canceller, so on
//!   loudspeakers it also picks up the other side a few tens of milliseconds late, and summed, that copy would sound
//!   like an echo. While the other side talks and the microphone is far quieter than it - its leak, not the user's
//!   own voice - the microphone is turned down by [`DUCK_DB`] ([`MonoMix`]). It turns back up within 10 ms when the
//!   user speaks.
//! - Before the sum the microphone gets one gain for the whole recording that brings the user's speech to the level
//!   of the other side's (contract revision 7, QUESTIONS.md D156, [`VoiceBalance`]): call apps level the far end,
//!   a desk microphone is left as it is, and on two of the three calls of 30.12 the user was 8.7 and 10.5 LU quieter
//!   than the person they talked to, so the one normalizing gain of the mix pushed the other side into the limiter
//!   and left the user quiet. Each side's level is the K-weighted mean of its speech frames (frames standing out of
//!   the channel's floor in runs of at least 100 ms, the microphone's leak frames left out, gated like BS.1770); the
//!   gain is the difference, within [`BALANCE_MAX_DB`], and only when both sides spoke for [`BALANCE_MIN_SPEECH_S`].
//!   Under the leak the microphone stays [`DUCK_DB`] below the recording, so raising the user never raises the echo.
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
/// The microphone's balance gain ([`VoiceBalance`]) stays within this many dB of unity.
pub const BALANCE_MAX_DB: f64 = 12.0;
/// A difference between the two sides smaller than this (dB) is left alone.
pub const BALANCE_DEAD_BAND_DB: f64 = 1.0;
/// Each side needs at least this much counted speech (seconds) before its level is trusted.
pub const BALANCE_MIN_SPEECH_S: f64 = 10.0;
/// A 20 ms frame is a speech candidate when it is at least this far (dB) above its channel's floor...
const SPEECH_ABOVE_FLOOR_DB: f64 = 12.0;
/// ...a floor that drops at once to a quieter frame and otherwise rises this fast (dB per second)...
const SPEECH_FLOOR_RISE_DB_PER_S: f64 = 1.0;
/// ...and when it is above this level (dB, K-weighted mean square).
const SPEECH_ABS_GATE_DB: f64 = -70.0;
/// Frames at or below this level (digital silence, a muted input) leave the floor where it is.
const SPEECH_SILENCE_DB: f64 = -90.0;
/// Candidates count only in runs at least this long: a key click or a knock is shorter.
const SPEECH_MIN_RUN_S: f64 = 0.100;
/// The level is the mean over the counted frames at most this far (dB) below their mean: BS.1770's relative gate,
/// so breaths and word endings do not pull it down.
const SPEECH_REL_GATE_DB: f64 = -10.0;
/// The histogram of counted frames: bins this wide (dB), the first starting at [`SPEECH_BIN_LOW_DB`].
const SPEECH_BIN_DB: f64 = 0.5;
const SPEECH_BIN_LOW_DB: f64 = -100.0;
/// -100 to +10 dB.
const SPEECH_BINS: usize = 220;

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

/// The duck rule of one 20 ms frame (levels in dBFS RMS): the other side talks and the microphone is far quieter
/// than it, so what the microphone hears is its leak of the other side, not the user.
fn is_leak(mic_db: f32, sys_db: f32) -> bool {
    sys_db > DUCK_ACTIVE_DBFS && mic_db < sys_db - DUCK_MARGIN_DB
}

/// Mean squares of the microphone and the system audio in an interleaved stereo frame.
fn frame_powers(frame: &[f32]) -> (f64, f64) {
    let (mut mic, mut sys) = (0f64, 0f64);
    for pair in frame.chunks_exact(2) {
        let (m, s) = (pair[0], pair[1]);
        mic += f64::from(m) * f64::from(m);
        sys += f64::from(s) * f64::from(s);
    }
    let n = (frame.len() / 2).max(1) as f64;
    (mic / n, sys / n)
}

/// Sums a recording to one channel; for stereo with the microphone ducked under its own leak of the other side and,
/// with [`MonoMix::balanced`], raised or lowered to the other side's level everywhere else.
#[derive(Debug, Clone)]
pub struct MonoMix {
    channels: usize,
    frame: usize,
    pending: Vec<f32>,
    gain: f64,
    /// The microphone's gain wherever the user may be talking: the balance gain, 1 without one.
    live: f64,
    /// The microphone's gain under its own leak: [`DUCK_DB`] below the recording, lower still when the balance turns
    /// the microphone down, never higher.
    duck: f64,
    attack: f64,
    release: f64,
}

impl MonoMix {
    /// The mix without a balance (contract revision 5, D90).
    pub fn new(rate: u32, channels: u16) -> Self {
        Self::balanced(rate, channels, 0.0)
    }

    /// The mix with the microphone `mic_gain_db` up (or down) wherever the user may be talking - the gain of
    /// [`VoiceBalance::mic_gain_db`] (D156). Under its leak the microphone stays [`DUCK_DB`] below the recording, as
    /// without a balance: raising the user's voice never raises the echo of the other side. A mono recording passes
    /// through unchanged.
    pub fn balanced(rate: u32, channels: u16, mic_gain_db: f64) -> Self {
        let live = db_to_gain(mic_gain_db);
        MonoMix {
            channels: usize::from(channels.max(1)),
            frame: (rate as usize / 50).max(1),
            pending: Vec::new(),
            gain: live,
            live,
            duck: db_to_gain(DUCK_DB) * live.min(1.0),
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
        let (mic, sys) = frame_powers(frame);
        let target = if is_leak(power_to_dbfs(mic), power_to_dbfs(sys)) { self.duck } else { self.live };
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

/// A channel's speech level (LUFS, the -0.691 of BS.1770 included) and the seconds of speech it rests on.
pub type SpeechLevel = (f64, f64);

/// The speech level of one channel: its 20 ms frames, K-weighted, counted when they stand at least
/// [`SPEECH_ABOVE_FLOOR_DB`] out of the channel's floor and above [`SPEECH_ABS_GATE_DB`] for at least
/// [`SPEECH_MIN_RUN_S`]; the level is the mean of the counted frames above BS.1770's relative gate
/// ([`SPEECH_REL_GATE_DB`]). A histogram keeps the count and the energy per [`SPEECH_BIN_DB`], so memory does not grow.
#[derive(Debug, Clone)]
struct ChannelSpeech {
    /// dB; infinite until the first frame above [`SPEECH_SILENCE_DB`], which sets it: talk that opens a recording
    /// counts from its first pause on, and a fan or a hum that opens it is never taken for talk.
    floor: f64,
    /// dB per frame.
    rise: f64,
    min_run: usize,
    run: usize,
    /// The first frames of a run (bin, mean square), counted once the run is long enough.
    pending: Vec<(usize, f64)>,
    count: Vec<u64>,
    energy: Vec<f64>,
}

impl ChannelSpeech {
    fn new(frame_s: f64) -> Self {
        let min_run = ((SPEECH_MIN_RUN_S / frame_s).round() as usize).max(1);
        ChannelSpeech {
            floor: f64::INFINITY,
            rise: SPEECH_FLOOR_RISE_DB_PER_S * frame_s,
            min_run,
            run: 0,
            pending: Vec::with_capacity(min_run),
            count: vec![0; SPEECH_BINS],
            energy: vec![0.0; SPEECH_BINS],
        }
    }

    /// One frame: its K-weighted mean square, and whether it may count at all (the microphone's leak frames may not).
    fn frame(&mut self, power: f64, may_count: bool) {
        let level = if power > 0.0 { 10.0 * power.log10() } else { f64::NEG_INFINITY };
        if level > SPEECH_SILENCE_DB {
            if level < self.floor {
                self.floor = level;
            } else {
                self.floor += self.rise;
            }
        }
        if !(may_count && level >= SPEECH_ABS_GATE_DB && level >= self.floor + SPEECH_ABOVE_FLOOR_DB) {
            self.run = 0;
            self.pending.clear();
            return;
        }
        let bin = (((level - SPEECH_BIN_LOW_DB) / SPEECH_BIN_DB).floor().max(0.0) as usize).min(SPEECH_BINS - 1);
        self.run += 1;
        if self.run < self.min_run {
            self.pending.push((bin, power));
            return;
        }
        if self.run == self.min_run {
            for (b, p) in std::mem::take(&mut self.pending) {
                self.count[b] += 1;
                self.energy[b] += p;
            }
        }
        self.count[bin] += 1;
        self.energy[bin] += power;
    }

    /// The speech level (LUFS: the -0.691 of BS.1770 included) and the seconds of speech it rests on, or `None`
    /// when nothing counted.
    fn level(&self, frame_s: f64) -> Option<SpeechLevel> {
        let (n, e) = (self.count.iter().sum::<u64>(), self.energy.iter().sum::<f64>());
        if n == 0 || e <= 0.0 {
            return None;
        }
        let gate = 10.0 * (e / n as f64).log10() + SPEECH_REL_GATE_DB;
        let first = (((gate - SPEECH_BIN_LOW_DB) / SPEECH_BIN_DB).floor().max(0.0) as usize).min(SPEECH_BINS - 1);
        let (n, e) = (self.count[first..].iter().sum::<u64>(), self.energy[first..].iter().sum::<f64>());
        if n == 0 || e <= 0.0 {
            return None;
        }
        Some((-0.691 + 10.0 * (e / n as f64).log10(), n as f64 * frame_s))
    }
}

/// Pass 1 of a stereo listening mix (contract revision 7, QUESTIONS.md D156): the speech level of each side - the
/// microphone without its leak frames ([`is_leak`], the duck rule of [`MonoMix`], on the same frames) - and from them
/// the gain that brings the user's voice to the level of the other side's.
#[derive(Debug, Clone)]
pub struct VoiceBalance {
    stereo: bool,
    frame: usize,
    frame_s: f64,
    pending: Vec<f32>,
    mic_k: (Biquad, Biquad),
    sys_k: (Biquad, Biquad),
    mic: ChannelSpeech,
    sys: ChannelSpeech,
}

impl VoiceBalance {
    pub fn new(rate: u32, channels: u16) -> Self {
        let frame = (rate as usize / 50).max(1);
        let frame_s = frame as f64 / f64::from(rate.max(1));
        VoiceBalance {
            stereo: channels == 2,
            frame,
            frame_s,
            pending: Vec::new(),
            mic_k: k_weighting(rate),
            sys_k: k_weighting(rate),
            mic: ChannelSpeech::new(frame_s),
            sys: ChannelSpeech::new(frame_s),
        }
    }

    /// Takes the interleaved `samples` (in any split: whole 20 ms frames are measured, the rest waits); a mono
    /// recording is ignored.
    pub fn push(&mut self, samples: &[f32]) {
        if !self.stereo {
            return;
        }
        self.pending.extend_from_slice(samples);
        let whole = self.pending.len() / (2 * self.frame) * (2 * self.frame);
        let pending = std::mem::take(&mut self.pending);
        for frame in pending[..whole].chunks_exact(2 * self.frame) {
            let (mic, sys) = frame_powers(frame);
            let leak = is_leak(power_to_dbfs(mic), power_to_dbfs(sys));
            let (mut km, mut ks) = (0f64, 0f64);
            for pair in frame.chunks_exact(2) {
                let (m, s) = (pair[0], pair[1]);
                let ym = self.mic_k.1.run(self.mic_k.0.run(f64::from(m)));
                let ys = self.sys_k.1.run(self.sys_k.0.run(f64::from(s)));
                km += ym * ym;
                ks += ys * ys;
            }
            self.mic.frame(km / self.frame as f64, !leak);
            self.sys.frame(ks / self.frame as f64, true);
        }
        self.pending = pending[whole..].to_vec();
    }

    /// The speech level (LUFS) and seconds of speech of the microphone without its leak, and of the system audio.
    pub fn levels(&self) -> (Option<SpeechLevel>, Option<SpeechLevel>) {
        (self.mic.level(self.frame_s), self.sys.level(self.frame_s))
    }

    /// The microphone's gain in dB for [`MonoMix::balanced`]: the system's speech level minus the microphone's,
    /// within ±[`BALANCE_MAX_DB`]; 0 for mono, when a side spoke less than [`BALANCE_MIN_SPEECH_S`], or when the two
    /// differ by less than [`BALANCE_DEAD_BAND_DB`].
    pub fn mic_gain_db(&self) -> f64 {
        match self.levels() {
            (Some((mic, mic_s)), Some((sys, sys_s))) if self.stereo && mic_s >= BALANCE_MIN_SPEECH_S && sys_s >= BALANCE_MIN_SPEECH_S => {
                let gap = sys - mic;
                if gap.abs() < BALANCE_DEAD_BAND_DB {
                    0.0
                } else {
                    gap.clamp(-BALANCE_MAX_DB, BALANCE_MAX_DB)
                }
            }
            _ => 0.0,
        }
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
        (0..frames).map(|i| (peak * ((start_frame as f64 + i as f64) * step).sin()) as f32).collect()
    }

    fn rms_dbfs(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return DBFS_FLOOR;
        }
        let mean_square = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / samples.len() as f64;
        power_to_dbfs(mean_square)
    }

    fn peak_dbfs(samples: &[f32]) -> f32 {
        let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
        if peak <= 0.0 { DBFS_FLOOR } else { (20.0 * peak.log10()).max(DBFS_FLOOR) }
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
        assert!(close(&shelf.b, [1.53512485958697, -2.69169618940638, 1.19839281085285]), "{:?}", shelf.b);
        assert!(close(&shelf.a, [1.0, -1.69065929318241, 0.73248077421585]), "{:?}", shelf.a);
        assert!(close(&hp.b, [1.0, -2.0, 1.0]) && close(&hp.a, [1.0, -1.99004745483398, 0.99007225036621]), "{:?}", hp.a);
    }

    /// BS.1770: a 997 Hz sine at full scale in one channel reads -3.01 LKFS; levels follow in dB, at 16 kHz as at 48.
    #[test]
    fn a_997_hz_sine_reads_its_level_minus_3_01_at_16_and_48_khz() {
        for rate in [16_000u32, 48_000u32] {
            for peak in [1.0f64, 0.1, 0.01] {
                let tone = sine(997.0, peak, rate, 0, rate as usize * 5);
                let l = loudness_of(&tone, rate).expect("loud enough");
                let expected = 20.0 * peak.log10() - 3.01;
                assert!((l - expected).abs() < 0.1, "{rate} Hz, peak {peak}: {l:.3} LUFS, expected {expected:.3}");
            }
        }
    }

    /// Silence is gated out (absolute gate), and a part more than 10 LU below the rest does not count (relative gate).
    #[test]
    fn the_gates_drop_silence_and_the_much_quieter_part() {
        let loud = sine(997.0, 0.1, RATE, 0, RATE as usize * 10);
        let mut with_silence = loud.clone();
        with_silence.extend(std::iter::repeat(0.0).take(RATE as usize * 10));
        let reference = loudness_of(&loud, RATE).expect("loud");
        assert!((loudness_of(&with_silence, RATE).expect("loud") - reference).abs() < 0.1);
        let mut with_quiet = loud.clone();
        with_quiet.extend(sine(997.0, 0.001, RATE, 0, RATE as usize * 10)); // 40 dB down
        assert!((loudness_of(&with_quiet, RATE).expect("loud") - reference).abs() < 0.1);
        assert_eq!(loudness_of(&vec![0.0; RATE as usize * 3], RATE), None, "digital silence has no loudness");
        assert_eq!(normalizing_gain(None, TARGET_LUFS), 1.0);
    }

    #[test]
    fn the_normalizing_gain_reaches_the_target_within_its_limits() {
        let db = |g: f32| 20.0 * f64::from(g).log10();
        assert!((db(normalizing_gain(Some(-25.0), TARGET_LUFS)) - 6.0).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-10.0), TARGET_LUFS)) + 9.0).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-25.0), TARGET_LUFS + MP3_CODING_LOSS_LU)) - 6.45).abs() < 1e-4);
        assert!((db(normalizing_gain(Some(-60.0), TARGET_LUFS)) - MAX_GAIN_DB).abs() < 1e-4, "near silence is not raised by 41 dB");
        assert!((db(normalizing_gain(Some(5.0), TARGET_LUFS)) + MAX_GAIN_DB).abs() < 1e-4);
    }

    /// A mix below the ceiling leaves the limiter unchanged, sample for sample, and as many samples leave as came in,
    /// however the input is split.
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

    /// Whatever comes in, nothing leaves above the ceiling; a lone spike is brought down to it, and the gain is back
    /// to unity a few release times later.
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
        assert!(peak <= ceiling + 1e-6, "peak {peak} over the ceiling {ceiling}");
        let mut spike = vec![0.1f32; RATE as usize * 2];
        spike[RATE as usize] = 1.0;
        let mut lim = Limiter::new(RATE);
        let mut out = Vec::new();
        lim.process(&spike, &mut out);
        lim.finish(&mut out);
        assert!((out[RATE as usize] - ceiling).abs() < 1e-6, "the spike is brought to the ceiling: {}", out[RATE as usize]);
        assert_eq!(out[RATE as usize - 200], 0.1, "12.5 ms before the spike nothing is touched yet");
        assert!((out[RATE as usize + 8_000] - 0.1).abs() < 3e-4, "0.5 s later the gain is back: {}", out[RATE as usize + 8_000]);
    }

    /// Stereo: the user alone is kept at full level, the other side alone too; the microphone's leak of the other side
    /// (as from loudspeakers: 15 dB down, 40 ms late) is turned down by about 12 dB in the mix, and the user's voice
    /// over the other side is not.
    #[test]
    fn the_mix_ducks_the_microphone_only_under_its_own_leak() {
        let n = RATE as usize * 2;
        let far: Vec<f32> = sine(1_000.0, 0.1, RATE, 0, n);
        let delay = 640; // 40 ms
        let leak: Vec<f32> = (0..n).map(|i| if i >= delay { far[i - delay] * 0.178 } else { 0.0 }).collect(); // -15 dB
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
        // The other side alone, with the leak in the microphone: the mix minus the far end is the ducked leak.
        let mixed = mix(&leak, &far);
        let residue: Vec<f32> = mixed.iter().zip(&far).map(|(m, f)| m - f).collect();
        let (leak_db, residue_db) = (rms_dbfs(&leak[RATE as usize..]), rms_dbfs(&residue[RATE as usize..]));
        assert!((leak_db - residue_db - 12.0).abs() < 0.5, "leak {leak_db:.1} dBFS, in the mix {residue_db:.1} dBFS");
        // The user alone, and the user over the other side: the microphone stays at full level.
        assert_eq!(mix(&user, &silent), user, "nothing to duck without the other side");
        let both = mix(&user, &far);
        let user_part: Vec<f32> = both.iter().zip(&far).map(|(m, f)| m - f).collect();
        assert!((rms_dbfs(&user_part[RATE as usize..]) - rms_dbfs(&user[RATE as usize..])).abs() < 0.01, "the user's voice is not ducked");
        // Mono recordings pass through.
        let mut m = MonoMix::new(RATE, 1);
        let mut out = Vec::new();
        m.push(&user, &mut out);
        m.finish(&mut out);
        assert_eq!(out, user);
        assert!(peak_dbfs(&both) < 0.0);
    }

    /// Deterministic white noise (xorshift64), uniform in [-1, 1).
    struct Noise(u64);

    impl Noise {
        fn sample(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
        }

        /// `n` samples at `rms_dbfs` (uniform noise has an RMS of 1/√3).
        fn at(&mut self, rms_dbfs: f64, n: usize) -> Vec<f32> {
            let scale = db_to_gain(rms_dbfs) * 3f64.sqrt();
            (0..n).map(|_| (self.sample() * scale) as f32).collect()
        }
    }

    /// 200 ms of pause, then 300 ms of talk: a burst is 15 of the 20 ms frames and starts on a frame. The pause comes
    /// first, as in a recording, which starts before anyone talks: talk that opens a recording counts only from its
    /// first pause on, which shows the channel's floor.
    const BURST: usize = RATE as usize * 3 / 10;
    const PAUSE: usize = RATE as usize / 5;
    /// The quiet noise under every channel (a microphone's own noise, a call's comfort noise).
    const FLOOR_DBFS: f64 = -75.0;
    /// A turn of [`conversation`]: ten bursts, 3 s of talk.
    const TURN_S: f64 = 5.0;

    /// One channel for `secs` seconds over its floor of quiet noise: talking in bursts of noise at `level` dBFS RMS, or
    /// only the floor (`None`).
    fn talk(noise: &mut Noise, level: Option<f64>, secs: f64) -> Vec<f32> {
        let n = (secs * f64::from(RATE)).round() as usize;
        let mut x = noise.at(FLOOR_DBFS, n);
        if let Some(level) = level {
            for start in (PAUSE..n).step_by(BURST + PAUSE) {
                let end = (start + BURST).min(n);
                for (s, b) in x[start..end].iter_mut().zip(noise.at(level, end - start)) {
                    *s += b;
                }
            }
        }
        x
    }

    /// A call over headphones (no leak) in `turns` turns each way, the user first: the microphone talks at `mic` dBFS
    /// while the system audio rests at its floor, then the other side talks at `sys` dBFS.
    fn conversation(noise: &mut Noise, mic: f64, sys: f64, turns: usize) -> (Vec<f32>, Vec<f32>) {
        let (mut m, mut s) = (Vec::new(), Vec::new());
        for _ in 0..turns {
            m.extend(talk(noise, Some(mic), TURN_S));
            s.extend(talk(noise, None, TURN_S));
            m.extend(talk(noise, None, TURN_S));
            s.extend(talk(noise, Some(sys), TURN_S));
        }
        (m, s)
    }

    fn stereo(mic: &[f32], sys: &[f32]) -> Vec<f32> {
        mic.iter().zip(sys).flat_map(|(m, s)| [*m, *s]).collect()
    }

    fn balance_of(samples: &[f32], channels: u16, split: usize) -> VoiceBalance {
        let mut balance = VoiceBalance::new(RATE, channels);
        for part in samples.chunks(split) {
            balance.push(part);
        }
        balance
    }

    fn mix_of(samples: &[f32], mic_gain_db: f64) -> Vec<f32> {
        let mut mix = MonoMix::balanced(RATE, 2, mic_gain_db);
        let mut out = Vec::new();
        for part in samples.chunks(2 * 777) {
            mix.push(part, &mut out);
        }
        mix.finish(&mut out);
        assert_eq!(out.len(), samples.len() / 2);
        out
    }

    /// RMS (dBFS) of `x` over the middle 180 ms of every burst of the user's turns (`side` 0) or the other side's (1).
    fn turns_rms(x: &[f32], turns: usize, side: usize) -> f32 {
        let turn = (TURN_S * f64::from(RATE)).round() as usize;
        let (from, to) = (RATE as usize * 6 / 100, RATE as usize * 24 / 100);
        let mut picked = Vec::new();
        for k in 0..turns {
            let start = (2 * k + side) * turn;
            for burst in (start + PAUSE..start + turn).step_by(BURST + PAUSE) {
                picked.extend_from_slice(&x[burst + from..burst + to]);
            }
        }
        rms_dbfs(&picked)
    }

    /// D156: a channel's speech level is the level of its talk alone - the K-weighted mean square of the talk's samples,
    /// as BS.1770 reads it - and a steady noise under it (a fan), a key click in every other pause (10 ms, 20 dB louder
    /// than the talk) and a breath in the others (120 ms, 15 dB under the talk: long enough to count, then dropped by
    /// the relative gate) leave it, and the seconds it rests on, where they were.
    #[test]
    fn the_speech_level_skips_pauses_steady_noise_and_clicks() {
        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        let clean = talk(&mut noise, Some(-30.0), 20.0); // 40 bursts: 12 s of talk
        let (mut shelf, mut hp) = k_weighting(RATE);
        let weighted: Vec<f64> = clean.iter().map(|&s| hp.run(shelf.run(f64::from(s)))).collect();
        let talk_only: Vec<f64> = (PAUSE..clean.len()).step_by(BURST + PAUSE).flat_map(|b| weighted[b..b + BURST].iter().map(|w| w * w)).collect();
        let expected = -0.691 + 10.0 * (talk_only.iter().sum::<f64>() / talk_only.len() as f64).log10();
        let mut busy = clean.clone();
        for (s, n) in busy.iter_mut().zip(noise.at(-60.0, clean.len())) {
            *s += n;
        }
        let (click, breath) = (RATE as usize / 100, RATE as usize * 12 / 100);
        for (k, start) in (0..busy.len()).step_by(BURST + PAUSE).enumerate() {
            let (at, len, level) = if k % 2 == 0 { (start + PAUSE / 2, click, -10.0) } else { (start + RATE as usize * 4 / 100, breath, -45.0) };
            for (s, n) in busy[at..at + len].iter_mut().zip(noise.at(level, len)) {
                *s += n;
            }
        }
        let sys = talk(&mut noise, None, 20.0);
        let levels = |mic: &[f32]| balance_of(&stereo(mic, &sys), 2, 4_096).levels();
        let (Some((level, secs)), None) = levels(&clean) else { panic!("{:?}", levels(&clean)) };
        assert!((level - expected).abs() < 0.2 && (secs - 12.0).abs() < 0.05, "{level:.2} LUFS over {secs:.2} s, the talk is {expected:.2}");
        let (Some((busy_level, busy_secs)), None) = levels(&busy) else { panic!("{:?}", levels(&busy)) };
        assert!((busy_level - level).abs() < 0.2 && (busy_secs - secs).abs() < 0.05, "with a fan, clicks and breaths: {busy_level:.2} LUFS over {busy_secs:.2} s");
    }

    /// D156: on loudspeakers the microphone also hears the other side (15 dB down, 40 ms late); those frames are its
    /// leak (the duck rule), not the user, so the user 9 dB under the other side is raised by 9 dB, not by the 11 dB the
    /// leak would make of it.
    #[test]
    fn the_leak_of_the_other_side_does_not_count_as_the_user() {
        let mut noise = Noise(0x6a09_e667_f3bc_c908);
        let (mut mic, sys) = conversation(&mut noise, -33.0, -24.0, 4);
        let delay = RATE as usize * 4 / 100;
        for (m, s) in mic[delay..].iter_mut().zip(&sys) {
            *m += s * 0.178; // -15 dB
        }
        let balance = balance_of(&stereo(&mic, &sys), 2, 4_096);
        let gain = balance.mic_gain_db();
        assert!((gain - 9.0).abs() < 0.3, "gain {gain:+.2} dB, speech {:?}", balance.levels());
    }

    /// D156: a microphone that hears only a steady noise and typing (10 ms key clicks, eight a second) has no speech,
    /// nor has a muted one, nor one muted for 10 s and then hearing a fan (digital silence leaves the floor where it
    /// is), so none is raised toward the other side. The other side talks only in the first 20 of the 50 s, so it is
    /// not the leak rule that keeps the clicks out.
    #[test]
    fn a_microphone_with_only_noise_or_key_clicks_is_not_raised() {
        let mut noise = Noise(0xd1b5_4a32_d192_ed03);
        let n = RATE as usize * 50;
        let mut sys = talk(&mut noise, Some(-24.0), 20.0);
        sys.extend(talk(&mut noise, None, 30.0));
        let mut typing = noise.at(-50.0, n);
        let click = RATE as usize / 100;
        let mut at = 0;
        while at + click < n {
            for (s, c) in typing[at..at + click].iter_mut().zip(noise.at(-20.0, click)) {
                *s += c;
            }
            at += RATE as usize / 8 + (noise.sample().abs() * 400.0) as usize; // 125-150 ms apart
        }
        let steady = noise.at(-50.0, n);
        let mut unmuted = vec![0.0f32; RATE as usize * 10];
        unmuted.extend(noise.at(-50.0, n - unmuted.len()));
        for (what, mic) in [("typing", typing), ("steady noise", steady), ("muted", vec![0.0; n]), ("muted, then a fan", unmuted)] {
            let balance = balance_of(&stereo(&mic, &sys), 2, 4_096);
            let (mic_speech, sys_speech) = balance.levels();
            assert_eq!(mic_speech, None, "{what}");
            assert!(sys_speech.is_some_and(|(_, secs)| (secs - 12.0).abs() < 0.05), "{what}: {sys_speech:?}");
            assert_eq!(balance.mic_gain_db(), 0.0, "{what}");
        }
    }

    /// D156: the user 9 dB under the other side is raised by 9 dB, so in the mix both voices are equally loud; the gain
    /// does not depend on how the recording arrives.
    #[test]
    fn the_user_is_raised_to_the_level_of_the_other_side() {
        let mut noise = Noise(0x2545_f491_4f6c_dd1d);
        let (mic, sys) = conversation(&mut noise, -33.0, -24.0, 4); // 12 s of talk each
        let samples = stereo(&mic, &sys);
        let balance = balance_of(&samples, 2, 2 * 777 + 1);
        let (Some((mic_level, mic_secs)), Some((sys_level, sys_secs))) = balance.levels() else { panic!("{:?}", balance.levels()) };
        assert!((mic_secs - 12.0).abs() < 0.05 && (sys_secs - 12.0).abs() < 0.05, "{mic_secs} s and {sys_secs} s of talk");
        let gain = balance.mic_gain_db();
        assert!((gain - 9.0).abs() < 0.3, "gain {gain:+.2} dB (speech at {mic_level:.2} and {sys_level:.2} LUFS)");
        assert_eq!(balance_of(&samples, 2, samples.len()).mic_gain_db(), gain, "the same gain, however the samples arrive");
        let gap = |x: &[f32]| turns_rms(x, 4, 1) - turns_rms(x, 4, 0);
        let (before, after) = (gap(&mix_of(&samples, 0.0)), gap(&mix_of(&samples, gain)));
        assert!((before - 9.0).abs() < 0.3, "before: the user {before:.2} dB under the other side");
        assert!(after.abs() < 0.3, "after: the voices {after:.2} dB apart");
    }

    /// D156: the gain stops at ±12 dB, a difference under 1 dB is left alone (one just over it is applied in full, not
    /// less the 1 dB), and a microphone louder than the other side is turned down.
    #[test]
    fn the_balance_is_capped_and_leaves_small_differences_alone() {
        let mut noise = Noise(0x0123_4567_89ab_cdef);
        for (mic, exactly) in [(-44.0, Some(BALANCE_MAX_DB)), (-24.6, Some(0.0)), (-25.5, None), (-18.0, None)] {
            let (m, s) = conversation(&mut noise, mic, -24.0, 4);
            let gain = balance_of(&stereo(&m, &s), 2, 4_096).mic_gain_db();
            match exactly {
                Some(exactly) => assert_eq!(gain, exactly, "the microphone at {mic} dBFS"),
                None => assert!((gain - (-24.0 - mic)).abs() < 0.3, "the microphone at {mic} dBFS: {gain:+.2} dB"),
            }
        }
    }

    /// D156: a side with less than 10 s of speech is not trusted, however far apart the two sides are: the mix stays as
    /// recorded.
    #[test]
    fn too_little_speech_on_a_side_leaves_the_mix_alone() {
        let mut noise = Noise(0xfeed_face_cafe_beef);
        let mut mic = talk(&mut noise, Some(-33.0), 12.5); // 25 bursts: 7.5 s of talk
        mic.extend(talk(&mut noise, None, 25.0));
        let mut sys = talk(&mut noise, None, 12.5);
        sys.extend(talk(&mut noise, Some(-24.0), 25.0)); // 15 s
        let balance = balance_of(&stereo(&mic, &sys), 2, 4_096);
        let (Some((_, mic_secs)), Some((_, sys_secs))) = balance.levels() else { panic!("{:?}", balance.levels()) };
        assert!((mic_secs - 7.5).abs() < 0.05 && (sys_secs - 15.0).abs() < 0.05, "{mic_secs} s and {sys_secs} s");
        assert_eq!(balance.mic_gain_db(), 0.0, "the user spoke 7.5 s");
        assert_eq!(balance_of(&stereo(&sys, &mic), 2, 4_096).mic_gain_db(), 0.0, "the other side spoke 7.5 s");
    }

    /// D156: with the user raised by 9 dB the microphone's leak of the other side is still turned down 12 dB under the
    /// recording - the balance never raises the echo - while the user alone and the user over the other side come out
    /// 9 dB louder; a balance that turns the microphone down by 6 dB lowers the leak with it, to 18 dB under.
    #[test]
    fn raising_the_user_never_raises_the_leak() {
        let n = RATE as usize * 2;
        let far: Vec<f32> = sine(1_000.0, 0.1, RATE, 0, n);
        let delay = 640; // 40 ms
        let leak: Vec<f32> = (0..n).map(|i| if i >= delay { far[i - delay] * 0.178 } else { 0.0 }).collect(); // -15 dB
        let user = sine(300.0, 0.1, RATE, 0, n);
        let silent = vec![0.0f32; n];
        let s = RATE as usize; // after the gain has settled
        for (gain, leak_down) in [(9.0, 12.0), (-6.0, 18.0)] {
            let mixed = mix_of(&stereo(&leak, &far), gain);
            let residue: Vec<f32> = mixed.iter().zip(&far).map(|(m, f)| m - f).collect();
            let (leak_db, residue_db) = (rms_dbfs(&leak[s..]), rms_dbfs(&residue[s..]));
            assert!((leak_db - residue_db - leak_down).abs() < 0.5, "{gain:+} dB: leak {leak_db:.1} dBFS, in the mix {residue_db:.1} dBFS");
            let alone = mix_of(&stereo(&user, &silent), gain);
            assert!((rms_dbfs(&alone[s..]) - rms_dbfs(&user[s..]) - gain as f32).abs() < 0.01, "{gain:+} dB: the user alone");
            let both = mix_of(&stereo(&user, &far), gain);
            let user_part: Vec<f32> = both.iter().zip(&far).map(|(m, f)| m - f).collect();
            assert!((rms_dbfs(&user_part[s..]) - rms_dbfs(&user[s..]) - gain as f32).abs() < 0.01, "{gain:+} dB: the user over the other side");
        }
    }

    /// D156: a mono recording has no second voice to balance - no levels, no gain - and a balanced mix still passes it
    /// through unchanged.
    #[test]
    fn a_mono_recording_has_no_balance() {
        let mut noise = Noise(0x5555_aaaa_3333_cccc);
        let x = talk(&mut noise, Some(-40.0), 30.0);
        let balance = balance_of(&x, 1, 4_096);
        assert_eq!(balance.levels(), (None, None), "a mono recording has no levels");
        assert_eq!(balance.mic_gain_db(), 0.0);
        let mut mix = MonoMix::balanced(RATE, 1, 9.0);
        let mut out = Vec::new();
        mix.push(&x, &mut out);
        mix.finish(&mut out);
        assert!(out == x, "a balanced mix passes a mono recording through unchanged");
    }
}

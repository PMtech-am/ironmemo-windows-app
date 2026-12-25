//! Analysis thread: VAD speech map on both channels and the two silence watchdogs (AUDIO-POLICY.md
//! "Пороги и эвристики"). It sees exactly the recorded samples in order, so every decision is made on the
//! recorded timeline.
//!
//! * Speech map: earshot on L and on R; a frame is speech when either side speaks. Spans get 300 ms of
//!   pre-roll and 500 ms of hangover; closed spans are written to the outbox at once (they survive a crash).
//! * `silenceFromSource`: R below RMS 1e-4 for `silence_watchdog_secs` while the microphone VAD saw speech
//!   within that window; cleared when R has sound again.
//! * `microphoneSilent`: L below RMS 1e-6 for 120 s while the microphone is recorded and not muted.
//! * Empty recording: both channels below RMS 1e-4 over the whole recording.
//! * `speakerEcho` (D60): the microphone channel repeats the remote one - speakers reaching the microphone, or a
//!   "Stereo Mix" input chosen as the microphone. Amplitude envelopes of L and R in 10 ms blocks; once a second
//!   5 s of L are correlated with R shifted so that L is behind R by up to 500 ms (an echo: raised after 3 checks
//!   in a row at >= 0.6 while R carries varying sound) or ahead of R by up to 1 s (R repeats the microphone: the
//!   other side's echo or "Listen to this device" - not our speakers, never raised); cleared after 20 clean
//!   checks in a row. Checks pause while the microphone is muted or not recorded.

use std::collections::VecDeque;
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

use super::{Reporter, SharedOutbox};
use crate::impls::util::{lock, samples_to_ms};
use crate::impls::vad::EarshotVad;
use crate::{Result, SpeechSpan, Vad, VadFrame, WarningCode, PIPELINE_SAMPLE_RATE};

const RATE: u64 = PIPELINE_SAMPLE_RATE as u64;
/// Frames queued between the mixer and the analysis thread (10 s of audio).
const QUEUE: usize = 500;
/// Watchdog window: 100 ms.
const WINDOW: usize = 4_800;
const PREROLL: u64 = RATE * 300 / 1_000;
const HANGOVER: u64 = RATE / 2;
/// "Silence" of the remote channel for `silenceFromSource`.
const REMOTE_SILENCE_RMS: f64 = 1e-4;
/// "Digital zero" of the microphone for `microphoneSilent`.
const MIC_SILENCE_RMS: f64 = 1e-6;
const MIC_SILENCE_SAMPLES: u64 = 120 * RATE;
/// Below this RMS on both channels over the whole recording the recording is "empty".
const EMPTY_RMS: f64 = 1e-4;
/// Speaker echo (D60): envelope block of 10 ms.
const ECHO_BLOCK: usize = 480;
/// Envelope blocks in one check window (5 s).
const ECHO_WINDOW: usize = 500;
/// Largest delay of the microphone copy behind the remote channel (500 ms, Bluetooth speakers included).
const ECHO_MAX_LAG: usize = 50;
/// Largest lead of the microphone over the remote channel that is searched (1 s): when R repeats the microphone
/// (the other side's echo, "Listen to this device"), the best match lies there and the sound is not from our
/// speakers.
const ECHO_MAX_LEAD: usize = 100;
/// A lead of up to two blocks still counts as "behind": two captures of one render mix (a "Stereo Mix" input and
/// the loopback) can be a block apart.
const ECHO_JITTER: usize = 2;
/// Envelope history one check needs.
const ECHO_HISTORY: usize = ECHO_WINDOW + ECHO_MAX_LAG + ECHO_MAX_LEAD;
/// One check per second.
const ECHO_STEP: usize = 100;
/// A remote block carries sound from this RMS (-60 dBFS) ...
const ECHO_ACTIVE_RMS: f64 = 1e-3;
/// ... a check needs sound in at least 30 % of its window ...
const ECHO_ACTIVE_SHARE: f64 = 0.3;
/// ... and a remote envelope that varies like speech or music (standard deviation at least 10 % of the mean), not
/// a steady tone or noise.
const ECHO_MIN_VARIATION: f64 = 0.1;
/// Correlation that counts as an echo ...
const ECHO_RHO: f64 = 0.6;
/// ... and below which a check is clean.
const ECHO_CLEAN_RHO: f64 = 0.4;
/// Echo checks in a row that raise the warning.
const ECHO_RAISE_CHECKS: u32 = 3;
/// Clean checks in a row that clear it.
const ECHO_CLEAR_CHECKS: u32 = 20;
/// Envelopes flatter than this (standard deviation) carry no timing to correlate.
const ECHO_FLAT: f64 = 1e-12;
/// A microphone envelope this far below the remote one (mean RMS, -30 dB) holds no echo worth a warning (D79): the
/// correlation is blind to level, and a headset's crosstalk or what leaks out of headphones (40-60 dB down) follows
/// the remote channel as closely as an echo from speakers.
const ECHO_MIC_FLOOR: f64 = 0.0316;

pub(crate) enum AnaMsg {
    /// One interleaved stereo frame; `samples` frames of it are recorded audio; `mic_live` = the microphone
    /// is recorded and not muted.
    Frame {
        pcm: Arc<Vec<f32>>,
        samples: u32,
        mic_live: bool,
    },
    Finish,
}

pub(crate) struct AnalysisSetup {
    pub outbox: SharedOutbox,
    pub reporter: Arc<Reporter>,
    pub recording_id: String,
    pub store_spans: bool,
    pub silence_watchdog_secs: u32,
}

/// Result of a finished analysis.
#[derive(Debug, Clone, Default)]
pub(crate) struct AnalysisReport {
    /// Both channels were digital silence over the whole recording.
    pub empty: bool,
    /// Speech in the stored spans (ms).
    pub speech_ms: u64,
}

pub(crate) struct AnalysisHandle {
    pub tx: SyncSender<AnaMsg>,
    pub join: Option<JoinHandle<AnalysisReport>>,
}

pub(crate) fn spawn(setup: AnalysisSetup) -> Result<AnalysisHandle> {
    let (tx, rx) = mpsc::sync_channel::<AnaMsg>(QUEUE);
    let mic_vad = EarshotVad::new(PIPELINE_SAMPLE_RATE)?;
    let rem_vad = EarshotVad::new(PIPELINE_SAMPLE_RATE)?;
    let join = std::thread::Builder::new().name("im-analysis".into()).spawn(move || {
        let mut a = Analysis::new(setup, mic_vad, rem_vad);
        while let Ok(msg) = rx.recv() {
            match msg {
                AnaMsg::Frame { pcm, samples, mic_live } => a.frame(&pcm, samples as usize, mic_live),
                AnaMsg::Finish => break,
            }
        }
        a.finish()
    })?;
    Ok(AnalysisHandle { tx, join: Some(join) })
}

struct Analysis {
    setup: AnalysisSetup,
    watchdog: u64,
    mic_vad: EarshotVad,
    rem_vad: EarshotVad,
    mic_frames: Vec<VadFrame>,
    rem_frames: Vec<VadFrame>,
    left: Vec<f32>,
    right: Vec<f32>,
    pos: u64,
    span: Option<(u64, u64)>,
    speech_ms: u64,
    last_mic_speech: Option<u64>,
    win_n: usize,
    win_l: f64,
    win_r: f64,
    win_live: bool,
    remote_silent_since: Option<u64>,
    mic_silent_since: Option<u64>,
    total_l: f64,
    total_r: f64,
    echo: EchoDetector,
}

impl Analysis {
    fn new(setup: AnalysisSetup, mic_vad: EarshotVad, rem_vad: EarshotVad) -> Self {
        let watchdog = u64::from(setup.silence_watchdog_secs) * RATE;
        Self {
            setup,
            watchdog,
            mic_vad,
            rem_vad,
            mic_frames: Vec::new(),
            rem_frames: Vec::new(),
            left: Vec::with_capacity(960),
            right: Vec::with_capacity(960),
            pos: 0,
            span: None,
            speech_ms: 0,
            last_mic_speech: None,
            win_n: 0,
            win_l: 0.0,
            win_r: 0.0,
            win_live: true,
            remote_silent_since: None,
            mic_silent_since: None,
            total_l: 0.0,
            total_r: 0.0,
            echo: EchoDetector::new(),
        }
    }

    fn frame(&mut self, pcm: &[f32], samples: usize, mic_live: bool) {
        let samples = samples.min(pcm.len() / 2);
        self.left.clear();
        self.right.clear();
        for f in pcm[..samples * 2].as_chunks::<2>().0 {
            self.left.push(f[0]);
            self.right.push(f[1]);
        }
        self.mic_frames.clear();
        self.rem_frames.clear();
        if let Err(e) = self.mic_vad.push(&self.left, &mut self.mic_frames) {
            tracing::warn!(error = %e, "VAD failed on the microphone channel");
        }
        if let Err(e) = self.rem_vad.push(&self.right, &mut self.rem_frames) {
            tracing::warn!(error = %e, "VAD failed on the remote channel");
        }
        // Both detectors see the same number of samples, so their frames pair up one to one.
        let pairs: Vec<(VadFrame, bool)> = self.mic_frames.iter().zip(self.rem_frames.iter()).map(|(m, r)| (*m, r.speech)).collect();
        for (m, remote_speech) in pairs {
            self.vad_frame(m.start_sample, u64::from(m.len), m.speech || remote_speech, m.speech);
        }
        for i in 0..samples {
            let l = f64::from(self.left[i]);
            let r = f64::from(self.right[i]);
            self.win_l += l * l;
            self.win_r += r * r;
            self.total_l += l * l;
            self.total_r += r * r;
            self.win_live &= mic_live;
            self.win_n += 1;
            self.pos += 1;
            if let Some(change) = self.echo.sample(l, r, mic_live) {
                self.echo_change(change);
            }
            if self.win_n == WINDOW {
                self.window();
            }
        }
    }

    fn vad_frame(&mut self, start: u64, len: u64, speech: bool, mic_speech: bool) {
        let end = start + len;
        if mic_speech {
            self.last_mic_speech = Some(end);
        }
        match (speech, self.span) {
            (true, Some((s, last))) if start <= last + HANGOVER + PREROLL => self.span = Some((s, end)),
            (true, Some((s, last))) => {
                self.close_span(s, last + HANGOVER);
                self.span = Some((start.saturating_sub(PREROLL), end));
            }
            (true, None) => self.span = Some((start.saturating_sub(PREROLL), end)),
            (false, Some((s, last))) if start >= last + HANGOVER + PREROLL => {
                self.close_span(s, last + HANGOVER);
                self.span = None;
            }
            (false, _) => {}
        }
    }

    fn close_span(&mut self, start: u64, end: u64) {
        let end = end.min(self.pos.max(start));
        if end <= start {
            return;
        }
        let span = SpeechSpan { start_ms: samples_to_ms(start), end_ms: samples_to_ms(end) };
        self.speech_ms += span.end_ms - span.start_ms;
        if self.setup.store_spans {
            if let Err(e) = lock(&self.setup.outbox).add_speech_spans(&self.setup.recording_id, &[span]) {
                tracing::warn!(error = %e, "could not store a speech span");
            }
        }
    }

    fn window(&mut self) {
        let n = self.win_n as f64;
        let rms_l = (self.win_l / n).sqrt();
        let rms_r = (self.win_r / n).sqrt();
        let end = self.pos;
        let start = end - self.win_n as u64;
        let reporter = Arc::clone(&self.setup.reporter);

        if rms_r < REMOTE_SILENCE_RMS {
            let since = *self.remote_silent_since.get_or_insert(start);
            let speech_in_window = self.last_mic_speech.is_some_and(|m| m + self.watchdog >= end);
            if end - since >= self.watchdog && speech_in_window {
                reporter.raise(
                    WarningCode::SilenceFromSource,
                    "No sound from the selected source while the microphone hears speech.",
                    samples_to_ms(end),
                );
            }
        } else {
            self.remote_silent_since = None;
            reporter.clear(WarningCode::SilenceFromSource, samples_to_ms(end));
        }

        if self.win_live {
            if rms_l < MIC_SILENCE_RMS {
                let since = *self.mic_silent_since.get_or_insert(start);
                if end - since >= MIC_SILENCE_SAMPLES {
                    reporter.raise(
                        WarningCode::MicrophoneSilent,
                        "The microphone delivers silence (muted at the device or blocked by the system?).",
                        samples_to_ms(end),
                    );
                }
            } else {
                self.mic_silent_since = None;
                reporter.clear(WarningCode::MicrophoneSilent, samples_to_ms(end));
            }
        } else {
            self.mic_silent_since = None;
        }

        self.win_n = 0;
        self.win_l = 0.0;
        self.win_r = 0.0;
        self.win_live = true;
    }

    /// Raise or clear `speakerEcho` (the reporter ignores repeats).
    fn echo_change(&self, change: EchoChange) {
        let at_ms = samples_to_ms(self.pos);
        let (correlation, lag) = self.echo.last;
        match change {
            EchoChange::Raise => {
                let message = "The microphone repeats the PC sound (speakers reaching the microphone, or a Stereo Mix input).";
                if self.setup.reporter.raise(WarningCode::SpeakerEcho, message, at_ms) {
                    tracing::info!(correlation, delay_ms = lag * 10, "speaker echo: the microphone repeats the remote channel");
                }
            }
            EchoChange::Clear => {
                if self.setup.reporter.clear(WarningCode::SpeakerEcho, at_ms) {
                    tracing::info!(correlation, "speaker echo gone");
                }
            }
        }
    }

    fn finish(mut self) -> AnalysisReport {
        if let Some((s, last)) = self.span.take() {
            self.close_span(s, last + HANGOVER);
        }
        let n = self.pos.max(1) as f64;
        let empty = (self.total_l / n).sqrt() < EMPTY_RMS && (self.total_r / n).sqrt() < EMPTY_RMS;
        AnalysisReport { empty, speech_ms: self.speech_ms }
    }
}

/// Outcome of one speaker-echo check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EchoCheck {
    /// The microphone repeats the remote channel.
    Echo,
    /// No echo: low correlation, or R repeats the microphone.
    Clean,
    /// Neither (for example the user talks over an echo).
    Unclear,
}

/// What the `speakerEcho` warning should do after a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EchoChange {
    Raise,
    Clear,
}

/// Best correlations of one check.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Correlation {
    /// Best correlation with L behind R (lags -`ECHO_JITTER`..=`ECHO_MAX_LAG` blocks).
    echo: f64,
    /// Its lag in blocks (positive: L behind R).
    lag: isize,
    /// Best correlation with L ahead of R by more than the jitter (`f64::NEG_INFINITY` when R is flat there).
    lead: f64,
}

impl Correlation {
    fn verdict(&self) -> EchoCheck {
        if self.echo >= ECHO_RHO && self.echo >= self.lead {
            EchoCheck::Echo
        } else if self.echo < ECHO_CLEAN_RHO || self.lead > self.echo {
            EchoCheck::Clean
        } else {
            EchoCheck::Unclear
        }
    }
}

/// Speaker-echo detector (D60), fed with every recorded frame.
struct EchoDetector {
    env_l: VecDeque<f64>,
    env_r: VecDeque<f64>,
    live: VecDeque<bool>,
    sum_l: f64,
    sum_r: f64,
    n: usize,
    block_live: bool,
    since_check: usize,
    echo_run: u32,
    clean_run: u32,
    /// Best echo-zone correlation and its lag (blocks) of the last check, for the log.
    last: (f64, isize),
}

impl EchoDetector {
    fn new() -> Self {
        Self {
            env_l: VecDeque::with_capacity(ECHO_HISTORY + 1),
            env_r: VecDeque::with_capacity(ECHO_HISTORY + 1),
            live: VecDeque::with_capacity(ECHO_HISTORY + 1),
            sum_l: 0.0,
            sum_r: 0.0,
            n: 0,
            block_live: true,
            since_check: 0,
            echo_run: 0,
            clean_run: 0,
            last: (0.0, 0),
        }
    }

    /// One recorded frame (`live`: the microphone is recorded and not muted). Returns `Raise` after every echo
    /// check once enough were in a row, `Clear` after every clean check once enough were in a row.
    fn sample(&mut self, l: f64, r: f64, live: bool) -> Option<EchoChange> {
        self.sum_l += l * l;
        self.sum_r += r * r;
        self.block_live &= live;
        self.n += 1;
        if self.n < ECHO_BLOCK {
            return None;
        }
        let n = self.n as f64;
        self.env_l.push_back((self.sum_l / n).sqrt());
        self.env_r.push_back((self.sum_r / n).sqrt());
        self.live.push_back(self.block_live);
        if self.env_l.len() > ECHO_HISTORY {
            self.env_l.pop_front();
            self.env_r.pop_front();
            self.live.pop_front();
        }
        self.sum_l = 0.0;
        self.sum_r = 0.0;
        self.n = 0;
        self.block_live = true;
        self.since_check += 1;
        if self.env_l.len() < ECHO_HISTORY || self.since_check < ECHO_STEP {
            return None;
        }
        self.since_check = 0;
        match self.check()? {
            EchoCheck::Echo => {
                self.clean_run = 0;
                self.echo_run = self.echo_run.saturating_add(1);
                (self.echo_run >= ECHO_RAISE_CHECKS).then_some(EchoChange::Raise)
            }
            EchoCheck::Clean => {
                self.echo_run = 0;
                self.clean_run = self.clean_run.saturating_add(1);
                (self.clean_run >= ECHO_CLEAR_CHECKS).then_some(EchoChange::Clear)
            }
            EchoCheck::Unclear => {
                self.echo_run = 0;
                self.clean_run = 0;
                None
            }
        }
    }

    /// One check over the history; `None` when it cannot decide (the microphone muted or not recorded in the
    /// window, the remote channel without varying sound). Undecided checks keep the runs as they are, except that
    /// a muted window ends a run of echo checks (D79: the setup may have changed meanwhile, headphones put on). A
    /// microphone far below the remote channel or in digital silence is a clean check (D79).
    fn check(&mut self) -> Option<EchoCheck> {
        let window = ECHO_MAX_LAG..ECHO_MAX_LAG + ECHO_WINDOW;
        if !self.live.range(window.clone()).all(|&live| live) {
            self.echo_run = 0;
            return None;
        }
        let r = &*self.env_r.make_contiguous();
        let active = r[window.clone()].iter().filter(|&&v| v >= ECHO_ACTIVE_RMS).count();
        if (active as f64) < ECHO_ACTIVE_SHARE * ECHO_WINDOW as f64 {
            return None;
        }
        let (mean_r, sd_r) = mean_sd(&r[window.clone()]);
        if sd_r < ECHO_MIN_VARIATION * mean_r {
            return None;
        }
        let l = &*self.env_l.make_contiguous();
        let (mean_l, sd_l) = mean_sd(&l[window]);
        if mean_l < ECHO_MIC_FLOOR * mean_r || sd_l <= ECHO_FLAT {
            return Some(EchoCheck::Clean);
        }
        let best = correlate(l, r)?;
        self.last = (best.echo, best.lag);
        Some(best.verdict())
    }
}

/// Pearson correlation of the L window `l[ECHO_MAX_LAG..ECHO_MAX_LAG + ECHO_WINDOW]` with R shifted by every lag
/// from -`ECHO_MAX_LEAD` to `ECHO_MAX_LAG` blocks (L at block `i` against R at block `i - lag`); `None` when the
/// history is short or an envelope is flat.
fn correlate(l: &[f64], r: &[f64]) -> Option<Correlation> {
    if l.len() < ECHO_HISTORY || r.len() < ECHO_HISTORY {
        return None;
    }
    let x = &l[ECHO_MAX_LAG..ECHO_MAX_LAG + ECHO_WINDOW];
    let (mean_x, sd_x) = mean_sd(x);
    if sd_x <= ECHO_FLAT {
        return None;
    }
    let max_lag = ECHO_MAX_LAG as isize;
    let jitter = ECHO_JITTER as isize;
    let mut echo = (f64::NEG_INFINITY, 0isize);
    let mut lead = f64::NEG_INFINITY;
    for lag in -(ECHO_MAX_LEAD as isize)..=max_lag {
        let start = (max_lag - lag) as usize;
        let y = &r[start..start + ECHO_WINDOW];
        let (mean_y, sd_y) = mean_sd(y);
        if sd_y <= ECHO_FLAT {
            continue;
        }
        let cov = x.iter().zip(y).map(|(a, b)| (a - mean_x) * (b - mean_y)).sum::<f64>() / ECHO_WINDOW as f64;
        let rho = cov / (sd_x * sd_y);
        if lag >= -jitter {
            if rho > echo.0 {
                echo = (rho, lag);
            }
        } else if rho > lead {
            lead = rho;
        }
    }
    echo.0.is_finite().then_some(Correlation { echo: echo.0, lag: echo.1, lead })
}

/// Mean and population standard deviation.
fn mean_sd(x: &[f64]) -> (f64, f64) {
    let n = x.len().max(1) as f64;
    let mean = x.iter().sum::<f64>() / n;
    let var = x.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n;
    (mean, var.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// splitmix64 noise in [-1, 1] at sample `i`.
    fn noise(seed: u64, i: u64) -> f64 {
        let mut x = seed ^ i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        (x >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }

    /// A syllabic "voice": noise switched on and off in runs of 150-600 ms with a level per run, silent before 0.
    struct Voice {
        seed: u64,
        /// (end sample, level; 0 = off) of every run.
        runs: Vec<(usize, f64)>,
    }

    impl Voice {
        fn new(seed: u64, seconds: usize) -> Self {
            let total = seconds * RATE as usize;
            let mut runs = Vec::new();
            let mut end = 0usize;
            let mut k = 0u64;
            while end < total {
                end += ((0.15 + 0.45 * (noise(seed ^ 0xA5A5, k) + 1.0) / 2.0) * RATE as f64) as usize;
                let level = if k.is_multiple_of(2) { 0.3 + 0.7 * (noise(seed ^ 0x5A5A, k) + 1.0) / 2.0 } else { 0.0 };
                runs.push((end, level));
                k += 1;
            }
            Self { seed, runs }
        }

        /// Sample `i` delayed by `delay` samples.
        fn at(&self, i: usize, delay: usize) -> f64 {
            let Some(i) = i.checked_sub(delay) else {
                return 0.0;
            };
            let run = self.runs.partition_point(|&(end, _)| end <= i);
            let level = self.runs.get(run).map_or(0.0, |&(_, level)| level);
            0.3 * level * noise(self.seed, i as u64)
        }
    }

    const MS: usize = RATE as usize / 1_000;

    /// Feed `seconds` of frames and return every change of the warning state with its time in seconds.
    fn run(seconds: usize, frame: impl Fn(usize) -> (f64, f64, bool)) -> Vec<(f64, EchoChange)> {
        let mut detector = EchoDetector::new();
        let mut changes: Vec<(f64, EchoChange)> = Vec::new();
        for i in 0..seconds * RATE as usize {
            let (l, r, live) = frame(i);
            if let Some(change) = detector.sample(l, r, live) {
                if changes.last().map(|&(_, c)| c) != Some(change) && (change == EchoChange::Raise || !changes.is_empty()) {
                    changes.push((i as f64 / RATE as f64, change));
                }
            }
        }
        changes
    }

    #[test]
    fn the_correlation_finds_the_delay_of_an_echo() {
        let voice = Voice::new(1, 8);
        let envelope = |delay: usize| -> Vec<f64> {
            (0..ECHO_HISTORY)
                .map(|b| {
                    let s: f64 = (0..ECHO_BLOCK).map(|k| voice.at(b * ECHO_BLOCK + k, delay).powi(2)).sum();
                    (s / ECHO_BLOCK as f64).sqrt()
                })
                .collect()
        };
        let r = envelope(0);
        let echo = correlate(&envelope(120 * MS), &r).expect("correlation");
        assert_eq!(echo.lag, 12, "120 ms = 12 blocks: {echo:?}");
        assert!(echo.echo > 0.95 && echo.echo > echo.lead, "{echo:?}");
        assert_eq!(echo.verdict(), EchoCheck::Echo);
        let repeat = correlate(&r, &envelope(400 * MS)).expect("correlation");
        assert!(repeat.lead > 0.95 && repeat.lead > repeat.echo, "R repeats the microphone 400 ms late: {repeat:?}");
        assert_eq!(repeat.verdict(), EchoCheck::Clean);
        assert_eq!(correlate(&[0.0; ECHO_HISTORY], &r), None, "a flat microphone envelope decides nothing");
    }

    #[test]
    fn speakers_reaching_the_microphone_raise_the_echo_warning_and_headphones_clear_it() {
        let remote = Voice::new(1, 80);
        // 25 s with the remote voice 120 ms late at -10 dB plus room noise, then headphones: room noise only.
        let changes = run(80, |i| {
            let room = 0.01 * noise(99, i as u64);
            let l = if i < 25 * RATE as usize { 0.3 * remote.at(i, 120 * MS) + room } else { room };
            (l, remote.at(i, 0), true)
        });
        assert_eq!(changes.len(), 2, "raised, then cleared: {changes:?}");
        assert_eq!(changes[0].1, EchoChange::Raise);
        assert!((6.5..=10.0).contains(&changes[0].0), "raised at {:.1} s", changes[0].0);
        assert_eq!(changes[1].1, EchoChange::Clear);
        assert!((26.0..=60.0).contains(&changes[1].0), "cleared at {:.1} s", changes[1].0);
    }

    #[test]
    fn a_stereo_mix_input_and_bluetooth_speakers_raise_it() {
        let remote = Voice::new(4, 15);
        let mix = run(15, |i| (remote.at(i, 0), remote.at(i, 0), true));
        assert!(matches!(mix.first(), Some(&(t, EchoChange::Raise)) if t <= 10.0), "Stereo Mix as the microphone: {mix:?}");
        let late = run(15, |i| (0.3 * remote.at(i, 300 * MS) + 0.01 * noise(5, i as u64), remote.at(i, 0), true));
        assert!(matches!(late.first(), Some(&(t, EchoChange::Raise)) if t <= 10.0), "speakers 300 ms late: {late:?}");
    }

    #[test]
    fn independent_voices_and_a_remote_side_repeating_the_microphone_never_raise_it() {
        let me = Voice::new(2, 60);
        let them = Voice::new(3, 60);
        let room = |i: usize| 0.01 * noise(7, i as u64);
        assert_eq!(run(60, |i| (me.at(i, 0) + room(i), them.at(i, 0), true)), vec![], "two voices");
        // The other side's speakers send my voice back 400 ms late (their echo, not ours) ...
        assert_eq!(run(60, |i| (me.at(i, 0) + room(i), 0.3 * me.at(i, 400 * MS) + 0.002 * noise(8, i as u64), true)), vec![]);
        // ... and "Listen to this device" plays the microphone 30 ms late.
        assert_eq!(run(60, |i| (me.at(i, 0) + room(i), 0.5 * me.at(i, 30 * MS), true)), vec![]);
    }

    #[test]
    fn a_muted_microphone_and_a_steady_remote_tone_are_not_checked() {
        let remote = Voice::new(6, 20);
        assert_eq!(run(20, |i| (remote.at(i, 0), remote.at(i, 0), false)), vec![], "muted microphone");
        let tone = |i: usize| 0.5 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / RATE as f64).sin();
        assert_eq!(run(20, |i| (tone(i), tone(i), true)), vec![], "a steady tone has no envelope to match");
    }

    #[test]
    fn a_faint_copy_of_the_remote_channel_is_no_echo_but_a_louder_one_is() {
        // D79: a headset's crosstalk 40 dB down follows the remote channel as closely as an echo (the correlation is
        // blind to level) and raised the warning for someone wearing headphones; 20 dB down it still counts.
        let remote = Voice::new(9, 30);
        let hiss = |i: usize| 0.0001 * noise(10, i as u64);
        let faint = run(30, |i| (0.01 * remote.at(i, 30 * MS) + hiss(i), remote.at(i, 0), true));
        assert_eq!(faint, vec![], "crosstalk 40 dB down");
        let louder = run(30, |i| (0.1 * remote.at(i, 30 * MS) + hiss(i), remote.at(i, 0), true));
        assert!(matches!(louder.first(), Some(&(t, EchoChange::Raise)) if t <= 10.0), "20 dB down: {louder:?}");
    }

    #[test]
    fn a_microphone_gone_silent_clears_the_warning() {
        // D79: digital silence on the microphone (a hardware mute switch) has a flat envelope, and so has a stream
        // stuck at a constant value; such a check decided nothing, so the warning stayed up for the rest of the
        // recording.
        let remote = Voice::new(11, 60);
        for stuck in [0.0, 0.05] {
            let changes = run(60, |i| {
                let l = if i < 15 * RATE as usize { 0.3 * remote.at(i, 120 * MS) + 0.01 * noise(12, i as u64) } else { stuck };
                (l, remote.at(i, 0), true)
            });
            assert_eq!(changes.len(), 2, "{stuck}: raised, then cleared: {changes:?}");
            assert_eq!(changes[0].1, EchoChange::Raise);
            assert_eq!(changes[1].1, EchoChange::Clear);
            assert!(changes[1].0 <= 45.0, "{stuck}: cleared at {:.1} s", changes[1].0);
        }
    }

    #[test]
    fn muting_ends_a_run_of_echo_checks() {
        // D79: two echo checks, then 13 s muted. The first live check afterwards continued the old run and raised the
        // warning at once (26.5 s); now the run starts over and needs three checks again.
        let remote = Voice::new(13, 40);
        let changes = run(40, |i| {
            let muted = (7 * RATE as usize..20 * RATE as usize).contains(&i);
            (0.3 * remote.at(i, 120 * MS) + 0.01 * noise(14, i as u64), remote.at(i, 0), !muted)
        });
        assert!(matches!(changes.first(), Some(&(t, EchoChange::Raise)) if t >= 28.0), "{changes:?}");
    }
}

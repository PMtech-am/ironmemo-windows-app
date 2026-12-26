//! Analysis thread: VAD speech map on both channels and the two silence watchdogs (AUDIO-POLICY.md
//! "Пороги и эвристики"). It sees exactly the recorded samples in order, so every decision is made on the
//! recorded timeline.
//!
//! * Speech map: earshot on L and on R; a frame is speech when either side speaks. Spans get 300 ms of
//!   pre-roll and 500 ms of hangover. The spans written to the outbox (they survive a crash) and used by the pause
//!   compaction of the upload copy are "sound to keep" (D83): a 16 ms frame also counts when either channel carries
//!   audible sound, 6 dB above its noise floor (the quietest frame of the last 1.5 s) and above -70 dBFS, so a short
//!   word the detector scores low (a whisper, voiceless sounds) is never cut. `speech_ms` counts speech only. An
//!   open span is stored in parts every 5 s of audio, so a crash never loses a span that was still open (LA2); a
//!   failed write is retried at the next store and at the end (LA4).
//! * Keep-sound minimum of the remote channel (revision 2, question 16 A): for a device-loopback source the mixer
//!   lowers the -70 dBFS minimum by the attenuation the Windows volume leaves after the source's compensation, to
//!   -90 dBFS at most ([`AnaMsg::RemoteMinimum`], [`remote_minimum_rms`]); the microphone channel keeps -70 dBFS.
//! * The outbox never holds this thread (question 32): a store waits for it at most `outbox_wait` once, and while a
//!   stalled disk keeps it busy later stores only look whether it is free (every frame), so the warnings keep working;
//!   spans still unsaved at the end go to the closer, which stores them once the encoder is done.
//! * A gap (audio the mixer dropped while this queue was stalled, [`AnaMsg::Gap`]) counts as sound to keep, so the pause
//!   compaction never cuts audio that was not analysed, and as no speech; the detectors, the watchdogs and the echo
//!   check start over after it.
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
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::disk::{Handoff, Progress};
use super::{lock_within, Reporter, SharedOutbox};
use crate::impls::util::samples_to_ms;
use crate::impls::vad::{EarshotVad, VAD_FRAME, VAD_RATE};
use crate::{Result, SpeechSpan, Vad, VadFrame, WarningCode, PIPELINE_SAMPLE_RATE};

const RATE: u64 = PIPELINE_SAMPLE_RATE as u64;
/// Frames queued between the mixer and the analysis thread (10 s of audio).
const QUEUE: usize = 500;
/// Watchdog window: 100 ms.
const WINDOW: usize = 4_800;
const PREROLL: u64 = RATE * 300 / 1_000;
const HANGOVER: u64 = RATE / 2;
/// One VAD frame on the recorded timeline (earshot: 256 samples at 16 kHz = 768 at 48 kHz); the sound gate uses the
/// same frames, so the two decisions pair up by start sample.
const GATE_FRAME: usize = VAD_FRAME * (PIPELINE_SAMPLE_RATE / VAD_RATE) as usize;
/// Sound to keep (D83): a frame is audible on a channel above this RMS (-70 dBFS; the remote channel of a
/// device-loopback source down to [`ACTIVITY_FLOOR_RMS`], question 16 A) ...
const ACTIVITY_MIN_RMS: f64 = 3.16e-4;
/// The lowest the remote channel's minimum goes (-90 dBFS).
const ACTIVITY_FLOOR_RMS: f64 = 3.16e-5;
/// ... and at least this factor (6 dB) above the channel's noise floor ...
const ACTIVITY_MARGIN: f64 = 2.0;
/// ... the quietest frame of the last 1.5 s (94 frames of 16 ms): a word shorter than that keeps the pause before it
/// in the window, while the floor follows a noise that grows within 1.5 s.
const ACTIVITY_FLOOR_FRAMES: usize = 94;
/// The recorded part of an open sound-to-keep span is stored every 5 s of audio (LA2): a crash loses at most that
/// much of the map, never a whole span that was still open.
const STORE_EVERY: u64 = 5 * RATE;
/// Frames one side of the VAD / gate merge may run ahead before its frames are fed alone (1 s); in practice the
/// detector is at most one frame ahead of the gate.
const MERGE_SLACK: usize = 64;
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
    /// `samples` of recorded audio the mixer dropped while this queue was stalled (question 32).
    Gap {
        samples: u64,
    },
    /// The keep-sound minimum (RMS) of the remote channel from the next frame on (question 16 A).
    RemoteMinimum {
        rms: f64,
    },
    Finish,
}

pub(crate) struct AnalysisSetup {
    pub outbox: SharedOutbox,
    pub reporter: Arc<Reporter>,
    pub recording_id: String,
    pub store_spans: bool,
    pub silence_watchdog_secs: u32,
    /// How long a store waits for the outbox before it counts as busy (question 32).
    pub outbox_wait: Duration,
    /// Busy while queued spans wait for the outbox (the mixer's disk watch reads it).
    pub outbox_progress: Arc<Progress>,
}

/// Result of a finished analysis.
#[derive(Debug, Clone, Default)]
pub(crate) struct AnalysisReport {
    /// Both channels were digital silence over the whole recording.
    pub empty: bool,
    /// Speech (ms): the speech detector's spans. The stored spans (sound to keep, D83) can be longer.
    pub speech_ms: u64,
    /// Keep spans the outbox did not take (busy, or an error): the closer stores them.
    pub unsaved: Vec<SpeechSpan>,
}

pub(crate) struct AnalysisHandle {
    /// The mixer's side of the queue (bounded waits, question 32).
    pub queue: Handoff<AnaMsg>,
    pub join: Option<JoinHandle<AnalysisReport>>,
}

/// Start the analysis thread; the mixer counts its queue as stalled once it has taken nothing for `stall_after`.
pub(crate) fn spawn(setup: AnalysisSetup, stall_after: Duration) -> Result<AnalysisHandle> {
    let (tx, rx) = mpsc::sync_channel::<AnaMsg>(QUEUE);
    let mic_vad = EarshotVad::new(PIPELINE_SAMPLE_RATE)?;
    let rem_vad = EarshotVad::new(PIPELINE_SAMPLE_RATE)?;
    let progress = Arc::new(Progress::new());
    let taken = Arc::clone(&progress);
    let join = std::thread::Builder::new().name("im-analysis".into()).spawn(move || {
        let mut a = Analysis::new(setup, mic_vad, rem_vad);
        while let Ok(msg) = rx.recv() {
            taken.took();
            match msg {
                AnaMsg::Frame { pcm, samples, mic_live } => a.frame(&pcm, samples as usize, mic_live),
                AnaMsg::Gap { samples } => a.gap(samples),
                AnaMsg::RemoteMinimum { rms } => a.gate.min_r = rms.clamp(ACTIVITY_FLOOR_RMS, ACTIVITY_MIN_RMS),
                AnaMsg::Finish => break,
            }
            taken.idle();
        }
        a.finish()
    })?;
    Ok(AnalysisHandle { queue: Handoff::new("analysis", tx, progress, stall_after), join: Some(join) })
}

/// Keep-sound minimum (RMS) of the remote channel lowered by `lowering_db` (question 16 A): -70 dBFS for 0, never
/// below -90 dBFS.
pub(crate) fn remote_minimum_rms(lowering_db: f32) -> f64 {
    let lowering = if lowering_db.is_finite() { f64::from(lowering_db).max(0.0) } else { 0.0 };
    (ACTIVITY_MIN_RMS * 10f64.powf(-lowering / 20.0)).clamp(ACTIVITY_FLOOR_RMS, ACTIVITY_MIN_RMS)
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
    /// Speech spans (speech detector only): `speech_ms`.
    speech_span: SpanTracker,
    /// Sound-to-keep spans (speech or audible sound): stored, used by the pause compaction (D83).
    keep_span: SpanTracker,
    gate: ActivityGate,
    /// VAD decisions (start, length, speech on either side) waiting for the gate frame of the same start.
    pending_vad: VecDeque<(u64, u64, bool)>,
    /// Gate decisions (start, length, audible on either side) waiting for the VAD frame of the same start.
    pending_gate: VecDeque<(u64, u64, bool)>,
    /// End of the last frame fed to the span maps; a later frame never starts before it.
    fed: u64,
    /// End (samples) of the keep spans handed to the outbox so far; the open span is stored from here (LA2).
    stored_until: u64,
    /// Recorded position of the next store of the open keep span.
    next_store: u64,
    /// Keep spans whose write failed, retried at every store and at the end (LA4).
    unsaved: Vec<SpeechSpan>,
    /// The outbox did not answer the last store (a stalled disk holds it): every frame looks again, without waiting.
    outbox_busy: bool,
    /// Recorded position where the detectors were last reset (after a gap): their frame positions start there.
    vad_origin: u64,
    /// Samples of gaps (audio this thread never got), left out of the empty-recording check.
    skipped: u64,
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
            speech_span: SpanTracker::default(),
            keep_span: SpanTracker::default(),
            gate: ActivityGate::new(),
            pending_vad: VecDeque::new(),
            pending_gate: VecDeque::new(),
            fed: 0,
            stored_until: 0,
            next_store: STORE_EVERY,
            unsaved: Vec::new(),
            outbox_busy: false,
            vad_origin: 0,
            skipped: 0,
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
        for (m, r) in self.mic_frames.iter().zip(self.rem_frames.iter()) {
            let start = self.vad_origin + m.start_sample;
            if m.speech {
                self.last_mic_speech = Some(start + u64::from(m.len));
            }
            self.pending_vad.push_back((start, u64::from(m.len), m.speech || r.speech));
        }
        for i in 0..samples {
            let l = f64::from(self.left[i]);
            let r = f64::from(self.right[i]);
            if let Some(frame) = self.gate.sample(l, r) {
                self.pending_gate.push_back(frame);
            }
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
        self.merge_frames(MERGE_SLACK);
        if self.pos >= self.next_store {
            self.next_store = self.pos + STORE_EVERY;
            self.store_open_span();
        } else if self.outbox_busy {
            self.flush_spans();
        }
    }

    /// `samples` of recorded audio this thread never got (the mixer dropped them while this queue was stalled, question
    /// 32). The stretch is kept as sound (the pause compaction never cuts audio that was not analysed) and counts as no
    /// speech; the detectors start over after it (their frames are placed from here on), and so do the silence
    /// watchdogs and the echo check, which cannot know what the stretch held. The gate keeps its noise floors.
    fn gap(&mut self, samples: u64) {
        if samples == 0 {
            return;
        }
        // Everything before the gap is decided first; the detectors' unfinished frame is dropped (as at the end).
        if let Some(frame) = self.gate.flush() {
            self.pending_gate.push_back(frame);
        }
        self.merge_frames(0);
        let start = self.pos;
        self.span_frame(start, samples, false, true);
        self.pos += samples;
        self.skipped += samples;
        self.gate.skip_to(self.pos);
        self.mic_vad.reset();
        self.rem_vad.reset();
        self.vad_origin = self.pos;
        self.win_n = 0;
        self.win_l = 0.0;
        self.win_r = 0.0;
        self.win_live = true;
        self.remote_silent_since = None;
        self.mic_silent_since = None;
        self.echo = EchoDetector::new();
        if self.pos >= self.next_store {
            self.next_store = self.pos + STORE_EVERY;
            self.store_open_span();
        }
    }

    /// Feed both span maps in time order with every frame that has its VAD and its gate decision. Both cut the
    /// timeline into the same 16 ms frames, but either can be one frame ahead at the end of a block of audio (the
    /// detector's decimator completes a frame two samples early). A frame without a partner of the same start, or
    /// one whose side runs more than `slack` frames ahead (never expected; 0 at the end), is fed with the decision it
    /// has.
    fn merge_frames(&mut self, slack: usize) {
        loop {
            let (start, len, speech, audible) = match (self.pending_vad.front().copied(), self.pending_gate.front().copied()) {
                (Some(v), Some(g)) if v.0 == g.0 => {
                    self.pending_vad.pop_front();
                    self.pending_gate.pop_front();
                    (v.0, v.1, v.2, g.2)
                }
                (Some(v), Some(g)) if g.0 < v.0 => {
                    self.pending_gate.pop_front();
                    (g.0, g.1, false, g.2)
                }
                (Some(v), Some(_)) => {
                    self.pending_vad.pop_front();
                    (v.0, v.1, v.2, false)
                }
                (Some(v), None) if self.pending_vad.len() > slack => {
                    self.pending_vad.pop_front();
                    (v.0, v.1, v.2, false)
                }
                (None, Some(g)) if self.pending_gate.len() > slack => {
                    self.pending_gate.pop_front();
                    (g.0, g.1, false, g.2)
                }
                _ => break,
            };
            self.span_frame(start, len, speech, audible);
        }
    }

    fn span_frame(&mut self, start: u64, len: u64, speech: bool, audible: bool) {
        // A late frame (its side fell more than the slack behind) covers time already decided.
        if start < self.fed {
            return;
        }
        self.fed = start + len;
        if let Some((s, e)) = self.speech_span.frame(start, len, speech) {
            self.count_speech(s, e);
        }
        if let Some((s, e)) = self.keep_span.frame(start, len, speech || audible) {
            self.queue_span(s, e);
            self.flush_spans();
        }
    }

    /// A closed span clamped to the recorded timeline; `None` when nothing of it was recorded.
    fn clamp(&self, start: u64, end: u64) -> Option<SpeechSpan> {
        let end = end.min(self.pos.max(start));
        (end > start).then(|| SpeechSpan { start_ms: samples_to_ms(start), end_ms: samples_to_ms(end) })
    }

    fn count_speech(&mut self, start: u64, end: u64) {
        if let Some(span) = self.clamp(start, end) {
            self.speech_ms += span.end_ms - span.start_ms;
        }
    }

    /// Queue the part of a keep span not stored yet, clamped to the recorded timeline. The parts of one span are
    /// contiguous and never overlap, so their sum is the span's length.
    fn queue_span(&mut self, start: u64, end: u64) {
        let start = start.max(self.stored_until);
        let end = end.min(self.pos);
        if end > start {
            self.unsaved.push(SpeechSpan { start_ms: samples_to_ms(start), end_ms: samples_to_ms(end) });
            self.stored_until = end;
        }
    }

    /// Hand the recorded part of the open keep span to the outbox (LA2): after a crash the map ends at most
    /// `STORE_EVERY` before the audio, not where the last pause was.
    fn store_open_span(&mut self) {
        if let Some((start, last)) = self.keep_span.open() {
            self.queue_span(start, last + HANGOVER);
        }
        self.flush_spans();
    }

    /// Write the queued keep spans in one transaction; after a failure they stay queued for the next try (LA4). The
    /// outbox is waited for at most `outbox_wait`, once: while it stays busy (a stalled disk holds it, question 32) a
    /// try only looks whether it is free, so this thread never waits for the disk, and the outbox counts as not
    /// answering from the first try that found it busy until a store returns.
    fn flush_spans(&mut self) -> bool {
        if !self.setup.store_spans {
            self.unsaved.clear();
        }
        if self.unsaved.is_empty() {
            self.outbox_busy = false;
            self.setup.outbox_progress.idle();
            return true;
        }
        let wait = if self.outbox_busy { Duration::ZERO } else { self.setup.outbox_wait };
        self.setup.outbox_progress.begin();
        let Some(mut outbox) = lock_within(&self.setup.outbox, wait) else {
            if !self.outbox_busy {
                tracing::warn!(queued = self.unsaved.len(), "the outbox does not answer; the speech spans are stored once it does");
                self.outbox_busy = true;
            }
            return false;
        };
        let stored = outbox.add_speech_spans(&self.setup.recording_id, &self.unsaved);
        drop(outbox);
        self.outbox_busy = false;
        self.setup.outbox_progress.idle();
        match stored {
            Ok(()) => {
                self.unsaved.clear();
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, queued = self.unsaved.len(), "could not store speech spans; trying again later");
                false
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
        if let Some(frame) = self.gate.flush() {
            self.pending_gate.push_back(frame);
        }
        // Everything left, in time order: the last partial frame has only its gate decision (the detector drops it).
        self.merge_frames(0);
        if let Some((s, e)) = self.speech_span.finish() {
            self.count_speech(s, e);
        }
        if let Some((s, e)) = self.keep_span.finish() {
            self.queue_span(s, e);
        }
        if !self.flush_spans() {
            tracing::warn!(queued = self.unsaved.len(), "speech spans not stored yet; the closer stores them once the encoder is done");
        }
        // The outbox is the closer's from here on.
        self.setup.outbox_progress.idle();
        let n = self.pos.saturating_sub(self.skipped).max(1) as f64;
        let empty = (self.total_l / n).sqrt() < EMPTY_RMS && (self.total_r / n).sqrt() < EMPTY_RMS;
        AnalysisReport { empty, speech_ms: self.speech_ms, unsaved: std::mem::take(&mut self.unsaved) }
    }
}

/// Spans over frames in time order: a span starts `PREROLL` before its first active frame and ends `HANGOVER` after
/// its last one; active stretches closer than `PREROLL + HANGOVER` merge.
#[derive(Debug, Default)]
struct SpanTracker {
    /// (start, end of the last active frame) of the open span, in samples.
    span: Option<(u64, u64)>,
}

impl SpanTracker {
    /// One frame; returns the span this frame closed (start, end in samples).
    fn frame(&mut self, start: u64, len: u64, active: bool) -> Option<(u64, u64)> {
        let end = start + len;
        match (active, self.span) {
            (true, Some((s, last))) if start <= last + HANGOVER + PREROLL => {
                self.span = Some((s, end));
                None
            }
            (true, Some((s, last))) => {
                self.span = Some((start.saturating_sub(PREROLL), end));
                Some((s, last + HANGOVER))
            }
            (true, None) => {
                self.span = Some((start.saturating_sub(PREROLL), end));
                None
            }
            (false, Some((s, last))) if start >= last + HANGOVER + PREROLL => {
                self.span = None;
                Some((s, last + HANGOVER))
            }
            (false, _) => None,
        }
    }

    /// The open span: (start, end of its last active frame).
    fn open(&self) -> Option<(u64, u64)> {
        self.span
    }

    /// Close the open span at the end of the recording.
    fn finish(&mut self) -> Option<(u64, u64)> {
        self.span.take().map(|(s, last)| (s, last + HANGOVER))
    }
}

/// Minimum of the last `cap` values (monotonic queue).
#[derive(Debug)]
struct MinWindow {
    cap: u64,
    next: u64,
    queue: VecDeque<(u64, f64)>,
}

impl MinWindow {
    fn new(cap: usize) -> Self {
        Self { cap: cap as u64, next: 0, queue: VecDeque::with_capacity(cap) }
    }

    /// Add a value; returns the minimum of the last `cap` values, this one included.
    fn push(&mut self, value: f64) -> f64 {
        while self.queue.back().is_some_and(|&(_, v)| v >= value) {
            self.queue.pop_back();
        }
        self.queue.push_back((self.next, value));
        while self.queue.front().is_some_and(|&(i, _)| i + self.cap <= self.next) {
            self.queue.pop_front();
        }
        self.next += 1;
        self.queue.front().map_or(value, |&(_, v)| v)
    }
}

/// Sound to keep (D83): cuts the recorded timeline into `GATE_FRAME` frames and calls a frame audible when either
/// channel's RMS is above its minimum (`ACTIVITY_MIN_RMS`; the remote channel's `min_r` can be lower, question 16 A)
/// and at least `ACTIVITY_MARGIN` times that channel's noise floor (the quietest of its last `ACTIVITY_FLOOR_FRAMES`
/// frames, this one included). A steady noise stays below its own floor plus 6 dB; a word on top of it, or any sound
/// after digital silence, does not.
#[derive(Debug)]
struct ActivityGate {
    start: u64,
    n: usize,
    sum_l: f64,
    sum_r: f64,
    floor_l: MinWindow,
    floor_r: MinWindow,
    /// Minimum RMS of the remote channel ([`remote_minimum_rms`]).
    min_r: f64,
}

impl ActivityGate {
    fn new() -> Self {
        Self {
            start: 0,
            n: 0,
            sum_l: 0.0,
            sum_r: 0.0,
            floor_l: MinWindow::new(ACTIVITY_FLOOR_FRAMES),
            floor_r: MinWindow::new(ACTIVITY_FLOOR_FRAMES),
            min_r: ACTIVITY_MIN_RMS,
        }
    }

    /// Go on at recorded position `pos` after a gap (the unfinished frame was flushed); the noise floors stay.
    fn skip_to(&mut self, pos: u64) {
        self.start = pos;
        self.n = 0;
        self.sum_l = 0.0;
        self.sum_r = 0.0;
    }

    /// One recorded stereo frame; returns (start, length, audible) when it completes a gate frame.
    fn sample(&mut self, l: f64, r: f64) -> Option<(u64, u64, bool)> {
        self.sum_l += l * l;
        self.sum_r += r * r;
        self.n += 1;
        (self.n == GATE_FRAME).then(|| self.close())
    }

    /// The last, shorter frame at the end of the recording; `None` when it is empty.
    fn flush(&mut self) -> Option<(u64, u64, bool)> {
        (self.n > 0).then(|| self.close())
    }

    fn close(&mut self) -> (u64, u64, bool) {
        let n = self.n as f64;
        let left = audible(&mut self.floor_l, (self.sum_l / n).sqrt(), ACTIVITY_MIN_RMS);
        let right = audible(&mut self.floor_r, (self.sum_r / n).sqrt(), self.min_r);
        let frame = (self.start, self.n as u64, left || right);
        self.start += self.n as u64;
        self.n = 0;
        self.sum_l = 0.0;
        self.sum_r = 0.0;
        frame
    }
}

/// One channel's frame RMS against its noise floor (which this frame updates) and its minimum.
fn audible(floor: &mut MinWindow, rms: f64, minimum: f64) -> bool {
    let rms = if rms.is_finite() { rms } else { 0.0 };
    let quietest = floor.push(rms);
    rms > minimum && rms >= ACTIVITY_MARGIN * quietest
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
    use crate::impls::util::lock;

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

    /// Uniform noise with the given RMS in dBFS at sample `i`.
    fn noise_db(seed: u64, db: f64, i: usize) -> f64 {
        10f64.powf(db / 20.0) * 3f64.sqrt() * noise(seed, i as u64)
    }

    /// Gate decisions over `seconds` of `signal` on the remote channel (microphone in digital silence).
    fn gate_frames(seconds: f64, signal: impl Fn(usize) -> f64) -> Vec<bool> {
        let mut gate = ActivityGate::new();
        (0..(seconds * RATE as f64) as usize).filter_map(|i| gate.sample(0.0, signal(i))).map(|(_, _, audible)| audible).collect()
    }

    /// Gate frame index at `secs` seconds.
    fn at(secs: f64) -> usize {
        (secs * RATE as f64) as usize / GATE_FRAME
    }

    #[test]
    fn the_sound_gate_marks_a_word_over_steady_noise_and_not_the_noise() {
        // D83: steady noise at -65 dBFS with a 0.3 s whisper-like burst at -55 dBFS on top at 2.0 s.
        let burst = 2 * RATE as usize..2 * RATE as usize + 3 * RATE as usize / 10;
        let frames = gate_frames(4.0, |i| noise_db(21, -65.0, i) + if burst.contains(&i) { noise_db(22, -55.0, i) } else { 0.0 });
        assert_eq!(GATE_FRAME, 768, "one VAD frame at 48 kHz");
        assert!(frames[..at(2.0)].iter().all(|a| !a), "steady noise before the burst is not sound to keep");
        assert!(frames[at(2.0) + 1..at(2.3)].iter().all(|&a| a), "the burst 10 dB above the floor is audible");
        assert!(frames[at(2.4)..].iter().all(|a| !a), "the noise after the burst is not audible again");
    }

    #[test]
    fn after_digital_silence_any_sound_above_minus_70_dbfs_is_audible() {
        let quiet = |db: f64| {
            gate_frames(2.0, move |i| if (RATE as usize..RATE as usize * 13 / 10).contains(&i) { noise_db(23, db, i) } else { 0.0 })
        };
        let whisper = quiet(-60.0);
        assert!(whisper[..at(1.0)].iter().all(|a| !a), "digital silence is not audible");
        assert!(whisper[at(1.0) + 1..at(1.3)].iter().all(|&a| a), "a -60 dBFS whisper after silence is audible");
        assert!(quiet(-75.0).iter().all(|a| !a), "-75 dBFS stays below the -70 dBFS minimum");
    }

    #[test]
    fn the_noise_floor_follows_a_louder_noise_within_one_and_a_half_seconds() {
        let frames = gate_frames(6.0, |i| if i < 2 * RATE as usize { noise_db(24, -65.0, i) } else { noise_db(25, -50.0, i) });
        assert!(frames[at(2.0) + 1..at(3.4)].iter().all(|&a| a), "the step to -50 dBFS is audible while the old floor is in the window");
        assert!(frames[at(3.6)..].iter().all(|a| !a), "1.5 s later the louder noise is the floor");
        let mut window = MinWindow::new(3);
        let mins: Vec<f64> = [5.0, 3.0, 4.0, 6.0, 7.0, 1.0].iter().map(|&v| window.push(v)).collect();
        assert_eq!(mins, vec![5.0, 3.0, 3.0, 3.0, 4.0, 1.0], "minimum of the last three values");
    }

    #[test]
    fn device_loopback_gate_minimum_follows_the_remaining_attenuation() {
        use super::super::conditions::keep_sound_lowering_db;
        use crate::SourceConditions;
        // Question 16 A: "Весь звук ПК" recorded while the Windows volume attenuates what the loopback captures.
        let output = |volume_db: f32, compensation_gain_db: f32, tap_after_volume: Option<bool>| SourceConditions {
            output_muted: Some(false),
            output_volume_db: Some(volume_db),
            compensation_gain_db,
            tap_after_volume,
        };
        let minimum = |device_loopback: bool, c: SourceConditions| remote_minimum_rms(keep_sound_lowering_db(device_loopback, Some(&c)));
        let dbfs = |rms: f64| 20.0 * rms.log10();
        let near = |rms: f64, want: f64| (dbfs(rms) - want).abs() < 0.01;
        assert!(near(minimum(true, output(-10.0, 0.0, None)), -80.0), "-10 dB left: -80 dBFS");
        assert!(near(minimum(true, output(-20.0, 0.0, None)), -90.0), "-20 dB left: -90 dBFS");
        assert!(near(minimum(true, output(-45.0, 30.0, None)), -85.0), "-15 dB left beyond the +30 dB cap: -85 dBFS");
        assert!(near(minimum(true, output(-60.0, 0.0, None)), -90.0), "never below -90 dBFS");
        assert!(near(minimum(true, output(-20.0, 20.0, None)), -70.0), "restored by the compensation: -70 dBFS");
        assert!(near(minimum(true, output(-20.0, 0.0, Some(false))), -70.0), "a tap before the volume: -70 dBFS");
        assert!(near(minimum(false, output(-20.0, 0.0, None)), -70.0), "an application capture: -70 dBFS");
        assert!(near(remote_minimum_rms(f32::NAN), -70.0) && near(remote_minimum_rms(-5.0), -70.0), "never above -70 dBFS");
        // The gate: a quiet word (-82 dBFS for 0.3 s at 1 s, after digital silence) on one channel.
        let word = |i: usize| if (RATE as usize..RATE as usize * 13 / 10).contains(&i) { noise_db(51, -82.0, i) } else { 0.0 };
        let hiss = |i: usize| noise_db(52, -85.0, i);
        let frames = |min_r: f64, microphone: bool, signal: &dyn Fn(usize) -> f64| -> Vec<bool> {
            let mut gate = ActivityGate::new();
            gate.min_r = min_r;
            (0..2 * RATE as usize)
                .filter_map(|i| if microphone { gate.sample(signal(i), 0.0) } else { gate.sample(0.0, signal(i)) })
                .map(|(_, _, audible)| audible)
                .collect()
        };
        let lowered = minimum(true, output(-20.0, 0.0, None));
        let kept = frames(lowered, false, &word);
        assert!(kept[at(1.0) + 1..at(1.3)].iter().all(|&a| a), "kept on the remote channel of the attenuated output");
        assert!(kept[..at(1.0)].iter().chain(&kept[at(1.3) + 1..]).all(|a| !a), "digital silence is not sound");
        assert!(frames(ACTIVITY_MIN_RMS, false, &word).iter().all(|a| !a), "cut at the -70 dBFS minimum");
        assert!(frames(minimum(true, output(-20.0, 20.0, None)), false, &word).iter().all(|a| !a), "compensated: cut");
        assert!(frames(lowered, true, &word).iter().all(|a| !a), "the microphone channel keeps -70 dBFS");
        // The 6 dB rule stays: steady noise above the lowered minimum is not sound to keep.
        assert!(frames(lowered, false, &hiss).iter().all(|a| !a), "steady -85 dBFS noise stays below its floor plus 6 dB");
    }

    struct NoEvents;

    impl crate::EventSink for NoEvents {
        fn emit(&self, _: crate::AppEvent) {}
    }

    /// An analysis of recording "rec" on a fresh outbox in a temp folder (the recording row is not created yet).
    fn analysis_rig() -> (tempfile::TempDir, SharedOutbox, Analysis) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = crate::impls::outbox::SqliteOutbox::open(&dir.path().join("outbox.sqlite3")).expect("outbox");
        let outbox: SharedOutbox = Arc::new(std::sync::Mutex::new(Box::new(db)));
        let setup = AnalysisSetup {
            outbox: Arc::clone(&outbox),
            reporter: Arc::new(super::super::Reporter::new(Arc::new(NoEvents), 0)),
            recording_id: "rec".into(),
            store_spans: true,
            silence_watchdog_secs: 30,
            outbox_wait: Duration::from_millis(50),
            outbox_progress: Arc::new(Progress::new()),
        };
        let vad = || EarshotVad::new(PIPELINE_SAMPLE_RATE).expect("vad");
        (dir, outbox, Analysis::new(setup, vad(), vad()))
    }

    fn create_recording(outbox: &SharedOutbox, dir: &tempfile::TempDir) {
        lock(outbox)
            .create_recording(&crate::NewRecording {
                id: "rec".into(),
                created_at_ms: 0,
                title: "Test".into(),
                source_label: "Test".into(),
                source_kind: crate::SourceKind::SystemOutput,
                dir: dir.path().join("rec"),
                consent_confirmed: true,
                notice_copied: false,
            })
            .expect("recording");
    }

    /// Feed `seconds` of `signal` on the remote channel (microphone silent) in blocks of 20 ms.
    fn feed(a: &mut Analysis, seconds: f64, signal: impl Fn(usize) -> f64) {
        let block = 960;
        let first = a.pos as usize;
        for b in 0..(seconds * RATE as f64) as usize / block {
            let pcm: Vec<f32> = (0..block).flat_map(|k| [0.0, signal(first + b * block + k) as f32]).collect();
            a.frame(&pcm, block, true);
        }
    }

    fn stored(outbox: &SharedOutbox) -> Vec<SpeechSpan> {
        lock(outbox).speech_spans("rec").expect("spans")
    }

    #[test]
    fn an_open_span_reaches_the_outbox_every_five_seconds() {
        // LA2: sound without a pause for 60 s (noise switching between -20 and -50 dBFS every 0.25 s) keeps one span
        // open the whole time; its recorded part is stored every 5 s, so a crash loses at most the last 5 s of the map.
        let (dir, outbox, mut a) = analysis_rig();
        create_recording(&outbox, &dir);
        feed(&mut a, 60.0, |i| noise_db(31, if (i / 12_000).is_multiple_of(2) { -20.0 } else { -50.0 }, i));
        let open = stored(&outbox);
        assert!(open.len() >= 10, "stored in parts while open: {open:?}");
        assert!(open.windows(2).all(|w| w[0].end_ms == w[1].start_ms), "the parts are contiguous: {open:?}");
        let end = open.last().map_or(0, |s| s.end_ms);
        assert!(end + 5_020 >= 60_000, "the stored map ends at most 5 s before the audio, at {end} ms");
        a.finish();
        let done = stored(&outbox);
        assert!(done.windows(2).all(|w| w[0].end_ms == w[1].start_ms), "still contiguous: {done:?}");
        assert!(done[0].start_ms <= 500 && done.last().map(|s| s.end_ms) == Some(60_000), "the whole sound is kept: {done:?}");
    }

    #[test]
    fn a_failed_span_write_is_retried() {
        // LA4: the first write fails (the recording row is missing: foreign key); the span waits and lands with the
        // next store. The sound: a 0.3 s burst of noise at -30 dBFS at 1 s in digital silence.
        let (dir, outbox, mut a) = analysis_rig();
        let burst = |i: usize| if (RATE as usize..RATE as usize * 13 / 10).contains(&i) { noise_db(41, -30.0, i) } else { 0.0 };
        feed(&mut a, 4.0, burst);
        assert_eq!(a.unsaved.len(), 1, "the write failed, the span waits");
        create_recording(&outbox, &dir);
        feed(&mut a, 1.5, burst);
        assert!(a.unsaved.is_empty(), "retried at the next store (5 s)");
        let spans = stored(&outbox);
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert!((650..=750).contains(&spans[0].start_ms) && (1_750..=1_850).contains(&spans[0].end_ms), "{spans:?}");
        a.finish();
        assert_eq!(stored(&outbox), spans, "nothing else to store");
    }

    #[test]
    fn a_busy_outbox_never_holds_the_analysis_and_takes_the_spans_once_free() {
        // Question 32: a stalled disk holds the outbox (the encoder inside a commit). The analysis waits for it once (1.5 s
        // here), then only looks at every frame; the outbox counts as not answering meanwhile, and the span lands at the
        // first frame after it is free. The sound: a 0.3 s burst of noise at -30 dBFS at 1 s in digital silence.
        let (dir, outbox, mut a) = analysis_rig();
        a.setup.outbox_wait = Duration::from_millis(1_500);
        create_recording(&outbox, &dir);
        let burst = |i: usize| if (RATE as usize..RATE as usize * 13 / 10).contains(&i) { noise_db(61, -30.0, i) } else { 0.0 };
        let held = lock(&outbox);
        let started = std::time::Instant::now();
        feed(&mut a, 6.0, burst);
        let took = started.elapsed();
        assert_eq!(a.unsaved.len(), 1, "the span waits for the outbox");
        assert!(a.outbox_busy && a.setup.outbox_progress.is_busy(), "the outbox counts as not answering");
        assert!(took >= Duration::from_millis(1_400) && took < Duration::from_secs(6), "one wait of 1.5 s, then only looks: {took:?}");
        drop(held);
        feed(&mut a, 0.04, |_| 0.0);
        assert!(a.unsaved.is_empty() && !a.outbox_busy && !a.setup.outbox_progress.is_busy(), "stored at the next frame");
        let spans = stored(&outbox);
        assert_eq!(spans.len(), 1, "{spans:?}");
        assert!((650..=750).contains(&spans[0].start_ms) && (1_750..=1_850).contains(&spans[0].end_ms), "{spans:?}");
    }

    #[test]
    fn a_gap_is_kept_as_sound_and_the_detectors_start_over_after_it() {
        // Question 32: 2 s of digital silence, 10 s the analysis never got (the mixer dropped them), 3 s of silence. The gap
        // is sound to keep (the compaction must not cut audio nobody analysed) and no speech; the empty check leaves it
        // out; after it the detectors' frames line up with the gate's again.
        let (dir, outbox, mut a) = analysis_rig();
        create_recording(&outbox, &dir);
        feed(&mut a, 2.0, |_| 0.0);
        a.gap(10 * RATE);
        assert_eq!(a.pos, 12 * RATE);
        feed(&mut a, 3.0, |_| 0.0);
        assert!(a.pending_vad.len() <= 1 && a.pending_gate.len() <= 1, "paired up: {} / {}", a.pending_vad.len(), a.pending_gate.len());
        assert!(a.fed + GATE_FRAME as u64 >= 15 * RATE, "decided up to the end: {}", a.fed);
        let report = a.finish();
        // The open span is stored in contiguous parts (every 5 s of the timeline, the gap included).
        let spans = stored(&outbox);
        assert!(!spans.is_empty() && spans.windows(2).all(|w| w[0].end_ms == w[1].start_ms), "one stretch: {spans:?}");
        let (start, end) = (spans[0].start_ms, spans[spans.len() - 1].end_ms);
        assert!((1_650..=1_750).contains(&start) && (12_450..=12_550).contains(&end), "{spans:?}");
        assert_eq!(report.speech_ms, 0);
        assert!(report.empty, "what was analysed is silent");
        assert!(report.unsaved.is_empty());
    }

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

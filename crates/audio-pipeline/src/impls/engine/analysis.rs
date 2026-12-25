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

    fn finish(mut self) -> AnalysisReport {
        if let Some((s, last)) = self.span.take() {
            self.close_span(s, last + HANGOVER);
        }
        let n = self.pos.max(1) as f64;
        let empty = (self.total_l / n).sqrt() < EMPTY_RMS && (self.total_r / n).sqrt() < EMPTY_RMS;
        AnalysisReport { empty, speech_ms: self.speech_ms }
    }
}

//! The end of a recording (question 32; AUDIO-POLICY.md §5): the last writes and the final state, on a thread of its
//! own so that the mixer never waits for the disk. The closer hands the end (with the gap of audio the mixer dropped,
//! if any) to the analysis and the encoder, waits for both, stores the speech spans the outbox did not take, and writes
//! the final state: saved, discarded when shorter than the minimum, or repaired and marked interrupted when the encoder
//! failed. It joins the encoder before it writes anything, so a segment always has one writer, and it publishes the
//! outcome itself: a recording stopped on a stalled disk is completed as soon as the disk answers, also after the
//! mixer has ended, while the engine keeps the session ("stopping") until then.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use super::analysis::{AnaMsg, AnalysisHandle, AnalysisReport};
use super::encoder::{EncMsg, EncoderHandle, EncoderReport};
use super::{recover, Reporter, SessionShared, SharedOutbox, StopReason, WritingGuard};
use crate::impls::util::{lock, samples_to_ms};
use crate::{AppEvent, PipelineError, RecordingInfo, RecordingPatch, RecordingState, Result, SpeechSpan, PIPELINE_SAMPLE_RATE};

/// Everything the end of a recording needs, handed over by the mixer once the capture devices are released.
pub(crate) struct Completion {
    pub outbox: SharedOutbox,
    pub reporter: Arc<Reporter>,
    pub shared: Arc<SessionShared>,
    pub recording_id: String,
    pub reason: StopReason,
    /// Recorded samples (pauses excluded), dropped audio included: the recording keeps its length.
    pub recorded: u64,
    /// Device rates (microphone, remote) for the gap the encoder still gets.
    pub rates: (u32, u32),
    pub min_keep_seconds: u32,
    pub vad_enabled: bool,
    pub encoder: Option<EncoderHandle>,
    pub analysis: Option<AnalysisHandle>,
    /// Keeps the repair away from this recording until the final state is written (dropped with the completion).
    pub _writing: WritingGuard,
}

/// Close the recording on a thread of its own (returned); when no thread can be started, close it here and now.
pub(crate) fn start(completion: Completion) -> Option<JoinHandle<()>> {
    let slot = Arc::new(Mutex::new(Some(completion)));
    let theirs = Arc::clone(&slot);
    let spawned = std::thread::Builder::new().name("im-closer".into()).spawn(move || {
        let completion = lock(&theirs).take();
        if let Some(completion) = completion {
            completion.run();
        }
    });
    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => {
            tracing::error!(error = %e, "the closing thread could not be started; the recording is closed on the mixer thread");
            let completion = lock(&slot).take();
            if let Some(completion) = completion {
                completion.run();
            }
            None
        }
    }
}

impl Completion {
    /// Close the recording and publish the outcome.
    pub(crate) fn run(self) {
        let shared = Arc::clone(&self.shared);
        let reporter = Arc::clone(&self.reporter);
        let outcome = self.complete();
        if let Err(e) = &outcome {
            tracing::error!(error = %e, "recording finished with an error");
        }
        *lock(&shared.outcome) = Some(outcome);
        shared.finished.store(true, Ordering::SeqCst);
        // Idle only once the outcome can be reaped: whoever sees the idle status (a start, a stop that stopped waiting for
        // the disk, D118) finds the session finished.
        reporter.reset_idle();
        reporter.emit(AppEvent::RecordingsChanged);
    }

    fn complete(mut self) -> Result<RecordingInfo> {
        let analysis = self.close_analysis();
        let encoder = self.close_encoder();
        self.store_unsaved(&analysis.unsaved);
        self.finalize(&analysis, encoder)
    }

    /// The analysis gets its gap and the end. It never waits for the outbox, so this returns at once.
    fn close_analysis(&mut self) -> AnalysisReport {
        let Some(AnalysisHandle { queue, join }) = self.analysis.take() else {
            return AnalysisReport::default();
        };
        let (tx, gap) = queue.into_parts();
        if gap > 0 {
            let _ = tx.send(AnaMsg::Gap { samples: gap });
        }
        let _ = tx.send(AnaMsg::Finish);
        drop(tx);
        match join {
            Some(join) => join.join().unwrap_or_else(|_| {
                tracing::error!("analysis thread panicked");
                AnalysisReport::default()
            }),
            None => AnalysisReport::default(),
        }
    }

    /// The encoder gets its gap and the end; waiting for it is what waits for a stalled disk.
    fn close_encoder(&mut self) -> Result<EncoderReport> {
        let Some(EncoderHandle { queue, join, .. }) = self.encoder.take() else {
            return Err(PipelineError::Codec("encoder missing".into()));
        };
        let (tx, gap) = queue.into_parts();
        let (mic_rate, remote_rate) = self.rates;
        if gap > 0 {
            tracing::info!(dropped_ms = samples_to_ms(gap), "the audio dropped while the disk did not answer is written as silence");
            let _ = tx.send(EncMsg::Gap { samples: gap, mic_rate, remote_rate });
        }
        let _ = tx.send(EncMsg::Finish);
        drop(tx);
        match join {
            Some(join) => join.join().unwrap_or_else(|_| Err(PipelineError::Codec("encoder thread panicked".into()))),
            None => Err(PipelineError::Codec("encoder missing".into())),
        }
    }

    /// Speech spans the outbox did not take while the analysis ran (LA4, question 32): stored now that the encoder is
    /// done with the outbox.
    fn store_unsaved(&self, spans: &[SpeechSpan]) {
        if spans.is_empty() || !self.vad_enabled {
            return;
        }
        if let Err(e) = lock(&self.outbox).add_speech_spans(&self.recording_id, spans) {
            tracing::error!(error = %e, lost = spans.len(), "speech spans not stored: the pause compaction may cut sound of this recording");
        }
    }

    /// The final state: a failure is repaired and marked interrupted, a recording shorter than the minimum is
    /// discarded, anything else is saved.
    fn finalize(&self, analysis: &AnalysisReport, encoder: Result<EncoderReport>) -> Result<RecordingInfo> {
        let id = self.recording_id.as_str();
        let failure = match (&self.reason, &encoder) {
            (StopReason::Failed(message), _) => Some(message.clone()),
            (_, Err(e)) => Some(format!("could not write the recording: {e}")),
            _ => None,
        };
        if let Some(message) = failure {
            return recover::finalize_interrupted(&self.outbox, id, &message, false)?
                .ok_or_else(|| PipelineError::NotFound(format!("recording {id}")));
        }
        let duration_ms = samples_to_ms(self.recorded);
        let min_keep = u64::from(self.min_keep_seconds) * u64::from(PIPELINE_SAMPLE_RATE);
        if self.recorded < min_keep {
            let mut outbox = lock(&self.outbox);
            let mut info = outbox.get_recording(id)?.ok_or_else(|| PipelineError::NotFound(format!("recording {id}")))?;
            outbox.delete_recording(id)?;
            info.duration_ms = duration_ms;
            info.state = RecordingState::SavedLocal;
            info.segment_count = 0;
            info.bytes = 0;
            info.last_error = Some(format!("Discarded: shorter than {} s.", self.min_keep_seconds));
            tracing::info!(recording = %id, duration_ms, "short recording discarded");
            return Ok(info);
        }
        let patch = RecordingPatch {
            state: Some(RecordingState::SavedLocal),
            duration_ms: Some(duration_ms),
            speech_ms: self.vad_enabled.then_some(analysis.speech_ms),
            last_error: analysis.empty.then(|| "The recording is silent on both channels.".to_string()),
            ..Default::default()
        };
        let mut outbox = lock(&self.outbox);
        outbox.update_recording(id, &patch)?;
        tracing::info!(recording = %id, duration_ms, "recording saved");
        outbox.get_recording(id)?.ok_or_else(|| PipelineError::NotFound(format!("recording {id}")))
    }
}

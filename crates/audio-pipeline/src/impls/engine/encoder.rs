//! Encoder thread: one Opus encoder for the whole recording, Ogg segment files of `segment_seconds`.
//!
//! A segment row is registered in the outbox right after its file was created with the two header pages
//! and before the first audio packet (docs/06.5 §3). A new segment starts when the current one is full, or
//! — after at least one second — when the device rates change, so every row carries the real rates.
//!
//! Audio the mixer dropped while this thread did not answer (a stalled disk, question 32) arrives as a gap of that many
//! samples and is written as silent frames, so the files keep the recording's timeline (pauses, bookmarks, the speech
//! map). The thread reports what it does in a [`Progress`]: busy from taking a message until it is done with it, and
//! during every page flush, so the mixer sees a write that does not return.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::disk::{Handoff, Progress};
use super::SharedOutbox;
use crate::impls::opus::LibopusEncoder;
use crate::impls::segment::SegmentWriter;
use crate::impls::util::lock;
use crate::{OpusEncoder, Result, SegmentMeta, OPUS_FRAME_SAMPLES, OUTPUT_CHANNELS, PIPELINE_SAMPLE_RATE};

/// Frames queued between the mixer and the encoder (10 s of audio).
const QUEUE: usize = 500;
/// While idle, check the page-flush timer this often.
const IDLE_TICK: Duration = Duration::from_millis(200);
/// Rate changes start a new segment only after this many samples in the current one.
const MIN_SEGMENT_FOR_RATE_CHANGE: u64 = PIPELINE_SAMPLE_RATE as u64;

/// Work for the encoder.
pub(crate) enum EncMsg {
    /// One interleaved stereo frame of [`OPUS_FRAME_SAMPLES`]; `samples` of them are recorded audio (fewer
    /// only for the zero-padded last frame).
    Frame { pcm: Arc<Vec<f32>>, samples: u32, mic_rate: u32, remote_rate: u32 },
    /// `samples` of recorded audio the mixer dropped (question 32): written as silence.
    Gap { samples: u64, mic_rate: u32, remote_rate: u32 },
    /// Drain the encoder lookahead, seal the last segment and exit.
    Finish,
}

pub(crate) struct EncoderSetup {
    pub outbox: SharedOutbox,
    pub recording_id: String,
    pub dir: PathBuf,
    pub segment_samples: u64,
    pub encoder: LibopusEncoder,
}

/// Totals of a finished encoder.
#[derive(Debug, Clone, Default)]
pub(crate) struct EncoderReport {
    pub segments: u32,
    pub samples: u64,
    pub bytes: u64,
}

pub(crate) struct EncoderHandle {
    /// The mixer's side of the queue (bounded waits, question 32).
    pub queue: Handoff<EncMsg>,
    pub join: Option<JoinHandle<Result<EncoderReport>>>,
    pub failed: Arc<AtomicBool>,
    /// What the encoder thread does (busy inside a write that does not return).
    pub progress: Arc<Progress>,
}

/// Start the encoder thread; the mixer counts its queue as stalled once it has taken nothing for `stall_after`.
pub(crate) fn spawn(setup: EncoderSetup, stall_after: Duration) -> Result<EncoderHandle> {
    let (tx, rx) = mpsc::sync_channel::<EncMsg>(QUEUE);
    let failed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&failed);
    let progress = Arc::new(Progress::new());
    let work = Arc::clone(&progress);
    let join = std::thread::Builder::new().name("im-encoder".into()).spawn(move || {
        let mut st = State {
            outbox: setup.outbox,
            recording_id: setup.recording_id,
            dir: setup.dir,
            segment_samples: setup.segment_samples.max(u64::from(PIPELINE_SAMPLE_RATE)),
            encoder: setup.encoder,
            writer: None,
            next_index: 0,
            rates: (0, 0),
            report: EncoderReport::default(),
            packet: Vec::with_capacity(1_500),
            error: None,
            failed: flag,
        };
        loop {
            match rx.recv_timeout(IDLE_TICK) {
                Ok(msg) => {
                    work.took();
                    match msg {
                        EncMsg::Frame { pcm, samples, mic_rate, remote_rate } => {
                            if st.error.is_none() {
                                if let Err(e) = st.frame(&pcm, samples, mic_rate, remote_rate) {
                                    st.fail(e);
                                }
                            }
                        }
                        EncMsg::Gap { samples, mic_rate, remote_rate } => {
                            if st.error.is_none() {
                                if let Err(e) = st.gap(samples, mic_rate, remote_rate, &work) {
                                    st.fail(e);
                                }
                            }
                        }
                        // Busy from here on: the last writes follow.
                        EncMsg::Finish => break,
                    }
                    work.idle();
                }
                Err(RecvTimeoutError::Disconnected) => {
                    work.begin();
                    break;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(w) = st.writer.as_mut() {
                        work.begin();
                        let flushed = w.flush_if_due(Instant::now());
                        work.idle();
                        if let Err(e) = flushed {
                            st.fail(e);
                        }
                    }
                }
            }
        }
        let report = st.finish();
        work.idle();
        report
    })?;
    let queue = Handoff::new("encoder", tx, Arc::clone(&progress), stall_after);
    Ok(EncoderHandle { queue, join: Some(join), failed, progress })
}

struct State {
    outbox: SharedOutbox,
    recording_id: String,
    dir: PathBuf,
    segment_samples: u64,
    encoder: LibopusEncoder,
    writer: Option<SegmentWriter>,
    next_index: u32,
    rates: (u32, u32),
    report: EncoderReport,
    packet: Vec<u8>,
    error: Option<crate::PipelineError>,
    failed: Arc<AtomicBool>,
}

impl State {
    fn fail(&mut self, e: crate::PipelineError) {
        tracing::error!(error = %e, "segment writing failed");
        // Close the file as it is; the engine repairs and seals it like after a crash.
        self.writer = None;
        self.error = Some(e);
        self.failed.store(true, Ordering::SeqCst);
    }

    fn frame(&mut self, pcm: &[f32], samples: u32, mic_rate: u32, remote_rate: u32) -> Result<()> {
        let roll = match &self.writer {
            None => true,
            Some(w) => {
                w.duration_samples() >= self.segment_samples
                    || (w.duration_samples() >= MIN_SEGMENT_FOR_RATE_CHANGE && (mic_rate, remote_rate) != self.rates)
            }
        };
        if roll {
            self.seal_current()?;
            self.open_segment(mic_rate, remote_rate)?;
        }
        self.encoder.encode_frame(pcm, &mut self.packet)?;
        if let Some(w) = self.writer.as_mut() {
            w.write_packet(&self.packet, samples)?;
        }
        self.report.samples += u64::from(samples);
        Ok(())
    }

    /// `samples` of recorded audio the mixer dropped: silent frames of [`OPUS_FRAME_SAMPLES`] (the last one shorter only
    /// when the gap ends with the zero-padded last frame of the recording). Each frame is a step of `progress`, so a
    /// long gap written after an outage never looks like a write that does not return.
    fn gap(&mut self, samples: u64, mic_rate: u32, remote_rate: u32, progress: &Progress) -> Result<()> {
        let silence = vec![0.0f32; OPUS_FRAME_SAMPLES * usize::from(OUTPUT_CHANNELS)];
        let mut left = samples;
        while left > 0 {
            let n = left.min(OPUS_FRAME_SAMPLES as u64);
            self.frame(&silence, n as u32, mic_rate, remote_rate)?;
            left -= n;
            progress.refresh();
        }
        Ok(())
    }

    fn open_segment(&mut self, mic_rate: u32, remote_rate: u32) -> Result<()> {
        let index = self.next_index;
        let meta = SegmentMeta {
            recording_id: self.recording_id.clone(),
            index,
            path: self.dir.join(format!("seg-{index:05}.opus")),
            start_sample: self.report.samples,
            duration_samples: 0,
            mic_sample_rate: mic_rate,
            remote_sample_rate: remote_rate,
            output_sample_rate: PIPELINE_SAMPLE_RATE,
            channels: OUTPUT_CHANNELS,
            bytes: 0,
            sha256_hex: None,
            sealed: false,
        };
        let writer = SegmentWriter::create(&meta, self.encoder.pre_skip(), &[])?;
        if let Err(e) = lock(&self.outbox).add_segment(&meta) {
            drop(writer);
            let _ = std::fs::remove_file(&meta.path);
            return Err(e);
        }
        self.writer = Some(writer);
        self.next_index += 1;
        self.rates = (mic_rate, remote_rate);
        self.report.segments += 1;
        Ok(())
    }

    fn seal_current(&mut self) -> Result<()> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        let index = writer.meta().index;
        let (duration, bytes, sha) = writer.seal()?;
        lock(&self.outbox).seal_segment(&self.recording_id, index, duration, bytes, &sha)?;
        self.report.bytes += bytes;
        Ok(())
    }

    /// Push the encoder lookahead out with silent frames (they carry no recorded samples), then seal.
    fn drain_and_seal(&mut self) -> Result<()> {
        let lookahead = u64::from(self.encoder.pre_skip());
        let silence = vec![0.0f32; OPUS_FRAME_SAMPLES * usize::from(OUTPUT_CHANNELS)];
        if let Some(w) = self.writer.as_mut() {
            let target = w.duration_samples() + lookahead;
            let mut guard = 0;
            while w.decoded_samples() < target && guard < 16 {
                self.encoder.encode_frame(&silence, &mut self.packet)?;
                w.write_packet(&self.packet, 0)?;
                guard += 1;
            }
        }
        self.seal_current()
    }

    fn finish(mut self) -> Result<EncoderReport> {
        if self.error.is_none() {
            if let Err(e) = self.drain_and_seal() {
                self.fail(e);
            }
        }
        match self.error.take() {
            Some(e) => Err(e),
            None => Ok(self.report),
        }
    }
}

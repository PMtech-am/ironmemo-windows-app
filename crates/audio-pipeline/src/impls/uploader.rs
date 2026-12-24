//! Background upload queue (docs/06.5 §3): one worker thread drains the outbox's upload jobs through the
//! configured [`UploadBackend`]s.
//!
//! * Jobs are picked with [`Outbox::next_upload`] and routed by `job.backend` to the backend with that `id()`;
//!   `"local-export"` (the name used in the `UploadJob` docs) and `"local"` (the exporter's id) are the same.
//! * Each attempt assembles the upload copy ([`assemble_upload_copy`]; silence compaction is on by default
//!   like the `vadCompaction` setting, see [`UploaderHandle::set_vad_compaction`]), calls
//!   `upload(request, progress)` and emits throttled `uploadProgress` events. The staging copy is removed
//!   after every attempt (it is rebuilt byte-identically on the next one).
//! * `Uploaded` → job removed, recording `uploaded` with its `remote_id`.
//! * `RetryLater` (and transient errors: network, file system, segments not sealed yet) → exponential
//!   backoff with the backend's resume state stored: 500 ms doubling up to 30 s for the first 6 attempts like
//!   the web client, then every 5 minutes, ±10 % jitter, never sooner than the backend asked.
//! * `Rejected`, sign-in required and other permanent errors → recording `failed` with `last_error`. The job
//!   stays in the journal, parked, with its resume state; the shell's "retry" action calls
//!   [`Outbox::enqueue_upload`] (which makes it due again and keeps the state for the same backend), so a
//!   retry after topping up credits continues the same server recording instead of creating a duplicate.
//! * [`UploaderHandle::cancel`] drops a job and returns the recording to `savedLocal`. An attempt already in
//!   flight cannot be interrupted through the frozen backend trait: its result is discarded unless it uploaded.
//! * [`UploaderHandle::shutdown`] stops and joins (an attempt in flight finishes first); dropping the handle
//!   only signals the stop and lets the thread end on its own.

use std::cell::Cell;
use std::fs;
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::impls::export::{assemble_upload_copy, LOCAL_BACKEND_ID};
use crate::impls::util::{lock, unix_ms};
use crate::ipc::{AppEvent, RecordingState, UploadProgress};
use crate::{
    EventSink, Outbox, PipelineError, RecordingPatch, UploadBackend, UploadJob, UploadOutcome, UploadReceipt, UploadResume,
};

/// Backend name the `UploadJob` docs use for the local exporter (its id is [`LOCAL_BACKEND_ID`]).
pub const LOCAL_EXPORT_ALIAS: &str = "local-export";
/// First retry delay.
pub const BACKOFF_BASE_MS: u64 = 500;
/// Cap of the fast retry schedule.
pub const BACKOFF_MAX_MS: u64 = 30_000;
/// Attempts on the fast schedule (the web client gives up after these; the desktop keeps trying slowly).
pub const FAST_ATTEMPTS: u32 = 6;
/// Delay between attempts after the fast schedule is used up.
pub const SLOW_RETRY_MS: u64 = 300_000;
/// Longest delay a backend may request.
const MAX_AFTER_MS: u64 = 3_600_000;
/// Wake-up interval while nothing is due.
const IDLE_WAIT: Duration = Duration::from_secs(30);
/// Wait after the journal could not be read.
const ERROR_WAIT: Duration = Duration::from_secs(5);
/// Re-check interval for a job whose recording is still being recorded.
const BUSY_RETRY_MS: i64 = 30_000;
/// `uploadProgress` at most this often while bytes flow (the first and the last are always sent).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// `not_before_ms` of a parked job: never due until `enqueue_upload` resets it.
const PARKED: i64 = i64::MAX;

/// Upload queue worker (see the module documentation).
pub struct Uploader;

impl Uploader {
    /// Start the worker thread on its own outbox connection.
    pub fn spawn(outbox: Box<dyn Outbox>, backends: Vec<Arc<dyn UploadBackend>>, events: Arc<dyn EventSink>) -> UploaderHandle {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            compaction: AtomicBool::new(true),
        });
        let worker = Worker { outbox, backends, events, shared: Arc::clone(&shared) };
        let join = match std::thread::Builder::new().name("im-uploader".into()).spawn(move || worker.run()) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::error!(error = %e, "cannot start the upload thread; uploads stay queued");
                None
            }
        };
        UploaderHandle { shared, join }
    }
}

/// Control handle of the upload worker.
pub struct UploaderHandle {
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
}

impl UploaderHandle {
    /// Wake the worker now (after `enqueue_upload`, sign-in, or when the network is back).
    pub fn kick(&self) {
        lock(&self.shared.control).kicked = true;
        self.shared.wake.notify_all();
    }

    /// Cancel the upload of `recording_id`: the job is dropped and the recording returns to `savedLocal`.
    pub fn cancel(&self, recording_id: &str) {
        {
            let mut control = lock(&self.shared.control);
            if !control.cancels.iter().any(|id| id == recording_id) {
                control.cancels.push(recording_id.to_string());
            }
        }
        self.shared.wake.notify_all();
    }

    /// Follow the `vadCompaction` setting for the next attempts (default on).
    pub fn set_vad_compaction(&self, enabled: bool) {
        self.shared.compaction.store(enabled, Ordering::SeqCst);
    }

    /// Current compaction setting.
    pub fn vad_compaction(&self) -> bool {
        self.shared.compaction.load(Ordering::SeqCst)
    }

    /// Whether the worker thread is still running.
    pub fn is_running(&self) -> bool {
        self.join.as_ref().is_some_and(|j| !j.is_finished())
    }

    /// Stop the worker and wait for it (an attempt in flight finishes first).
    pub fn shutdown(mut self) {
        self.signal_stop();
        if let Some(handle) = self.join.take() {
            if handle.join().is_err() {
                tracing::error!("upload thread panicked");
            }
        }
    }

    fn signal_stop(&self) {
        lock(&self.shared.control).stop = true;
        self.shared.wake.notify_all();
    }
}

impl Drop for UploaderHandle {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
    compaction: AtomicBool,
}

#[derive(Default)]
struct Control {
    kicked: bool,
    stop: bool,
    cancels: Vec<String>,
}

/// What to do with a job after one pass.
enum Step {
    /// Uploaded and verified.
    Done(UploadReceipt),
    /// Transient failure: back off, keep (or replace) the resume state.
    Retry { after_ms: u64, reason: String, resume: Option<UploadResume> },
    /// Needs a user action: recording `failed`, job parked.
    Fail { message: String },
    /// The recording is still being recorded: look again later without counting an attempt.
    Busy,
    /// Stop was requested before the upload began: leave the job as it was.
    Interrupted,
}

struct Worker {
    outbox: Box<dyn Outbox>,
    backends: Vec<Arc<dyn UploadBackend>>,
    events: Arc<dyn EventSink>,
    shared: Arc<Shared>,
}

impl Worker {
    fn run(mut self) {
        self.reset_stale();
        loop {
            let (stop, cancels) = {
                let mut control = lock(&self.shared.control);
                control.kicked = false;
                (control.stop, std::mem::take(&mut control.cancels))
            };
            for id in &cancels {
                self.apply_cancel(id);
            }
            if stop {
                break;
            }
            let now = unix_ms();
            match self.outbox.next_upload(now) {
                Ok(Some(job)) => {
                    self.process(job);
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "upload queue unreadable");
                    self.wait(ERROR_WAIT);
                    continue;
                }
            }
            let wait = match self.outbox.next_upload(i64::MAX) {
                Ok(Some(next)) => {
                    let ms = u64::try_from(next.not_before_ms.saturating_sub(now)).unwrap_or(0).max(1);
                    Duration::from_millis(ms).min(IDLE_WAIT)
                }
                _ => IDLE_WAIT,
            };
            self.wait(wait);
        }
        tracing::info!("upload worker stopped");
    }

    /// Sleep until `timeout`, a kick, a cancel or the stop request.
    fn wait(&self, timeout: Duration) {
        let guard = lock(&self.shared.control);
        let result = self
            .shared
            .wake
            .wait_timeout_while(guard, timeout, |c| !c.kicked && !c.stop && c.cancels.is_empty());
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    fn stop_requested(&self) -> bool {
        lock(&self.shared.control).stop
    }

    fn cancel_requested(&self, recording_id: &str) -> bool {
        lock(&self.shared.control).cancels.iter().any(|id| id == recording_id)
    }

    /// A previous run ended during an upload (crash, kill): those recordings are queued again.
    fn reset_stale(&mut self) {
        let list = match self.outbox.list_recordings() {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list recordings at upload start");
                return;
            }
        };
        let mut changed = false;
        for rec in list.into_iter().filter(|r| r.state == RecordingState::Uploading) {
            let patch = RecordingPatch { state: Some(RecordingState::Queued), ..RecordingPatch::default() };
            match self.outbox.update_recording(&rec.id, &patch) {
                Ok(()) => changed = true,
                Err(e) => tracing::warn!(recording = %rec.id, error = %e, "cannot requeue an interrupted upload"),
            }
        }
        if changed {
            self.events.emit(AppEvent::RecordingsChanged);
        }
    }

    fn backend_for(&self, name: &str) -> Option<Arc<dyn UploadBackend>> {
        let wanted = if name == LOCAL_EXPORT_ALIAS { LOCAL_BACKEND_ID } else { name };
        self.backends
            .iter()
            .find(|b| b.id() == wanted || (b.id() == LOCAL_EXPORT_ALIAS && wanted == LOCAL_BACKEND_ID))
            .cloned()
    }

    fn process(&mut self, job: UploadJob) {
        let id = job.recording_id.clone();
        let step = match self.outbox.get_recording(&id) {
            Ok(None) => {
                if let Err(e) = self.outbox.remove_upload(&id) {
                    tracing::warn!(recording = %id, error = %e, "cannot drop the job of a deleted recording");
                }
                return;
            }
            Ok(Some(rec)) if matches!(rec.state, RecordingState::Recording | RecordingState::Paused) => Step::Busy,
            Ok(Some(_)) => match self.backend_for(&job.backend) {
                Some(backend) => self.attempt(&job, backend.as_ref()),
                None => Step::Fail { message: format!("No upload destination \"{}\" is available.", job.backend) },
            },
            Err(e) => classify(e),
        };
        if !self.apply(job, step) {
            // The journal refused the result: do not spin on the same job.
            self.wait(ERROR_WAIT);
        }
    }

    fn attempt(&mut self, job: &UploadJob, backend: &dyn UploadBackend) -> Step {
        let id = job.recording_id.as_str();
        self.set_recording(id, RecordingState::Uploading, Some(String::new()), None);
        self.events.emit(AppEvent::RecordingsChanged);
        tracing::info!(recording = %id, backend = backend.id(), attempt = job.attempts.saturating_add(1), "upload attempt");

        let compaction = self.shared.compaction.load(Ordering::SeqCst);
        let mut request = match assemble_upload_copy(self.outbox.as_ref(), id, compaction) {
            Ok(request) => request,
            Err(e) => return classify(e),
        };
        request.resume = job.resume.clone();
        if self.stop_requested() {
            remove_staging(&request.file);
            return Step::Interrupted;
        }
        self.progress(id, 0, request.file_size, RecordingState::Uploading, None);

        let last_emit: Cell<Option<Instant>> = Cell::new(None);
        let events = Arc::clone(&self.events);
        let report = |sent: u64, total: u64| {
            let now = Instant::now();
            let due = sent >= total || last_emit.get().is_none_or(|t| now.duration_since(t) >= PROGRESS_INTERVAL);
            if due {
                last_emit.set(Some(now));
                events.emit(AppEvent::UploadProgress(UploadProgress {
                    recording_id: id.to_string(),
                    sent_bytes: sent.min(total),
                    total_bytes: total,
                    state: RecordingState::Uploading,
                    message: None,
                }));
            }
        };
        let result = catch_unwind(AssertUnwindSafe(|| backend.upload(&request, &report)));
        remove_staging(&request.file);
        match result {
            Ok(Ok(UploadOutcome::Uploaded(receipt))) => Step::Done(receipt),
            Ok(Ok(UploadOutcome::RetryLater { after_ms, reason, resume })) => Step::Retry { after_ms, reason, resume: Some(resume) },
            Ok(Ok(UploadOutcome::Rejected { code, message })) => Step::Fail { message: rejected_message(&code, &message) },
            Ok(Err(e)) => classify(e),
            Err(_) => {
                tracing::error!(recording = %id, backend = backend.id(), "upload backend panicked");
                Step::Fail { message: "The upload stopped with an internal error.".into() }
            }
        }
    }

    /// Persist the result of one pass; `false` when the journal refused the job update.
    fn apply(&mut self, mut job: UploadJob, step: Step) -> bool {
        let id = job.recording_id.clone();
        let cancelled = self.cancel_requested(&id);
        match step {
            Step::Done(receipt) => {
                let removed = self.outbox.remove_upload(&id);
                if let Err(e) = &removed {
                    tracing::warn!(recording = %id, error = %e, "cannot remove the finished upload job");
                }
                self.set_recording(&id, RecordingState::Uploaded, Some(String::new()), Some(receipt.remote_id.clone()));
                tracing::info!(recording = %id, backend = %receipt.backend, bytes = receipt.bytes, "upload finished");
                self.progress(&id, receipt.bytes, receipt.bytes, RecordingState::Uploaded, None);
                self.events.emit(AppEvent::RecordingsChanged);
                removed.is_ok()
            }
            // A cancel during the attempt wins over every other result (the next loop pass applies it).
            _ if cancelled => true,
            Step::Retry { after_ms, reason, resume } => {
                job.attempts = job.attempts.saturating_add(1);
                let delay = backoff_ms(job.attempts).max(after_ms.min(MAX_AFTER_MS));
                job.not_before_ms = unix_ms().saturating_add(i64::try_from(delay).unwrap_or(i64::MAX));
                if let Some(resume) = resume {
                    job.resume = resume;
                }
                job.last_error = Some(reason.clone());
                let stored = self.outbox.update_upload(&job);
                if let Err(e) = &stored {
                    tracing::warn!(recording = %id, error = %e, "cannot store the upload retry");
                }
                self.set_recording(&id, RecordingState::Queued, Some(reason.clone()), None);
                tracing::warn!(recording = %id, attempts = job.attempts, delay_ms = delay, reason = %reason, "upload will be retried");
                let secs = delay.div_ceil(1_000);
                self.progress(&id, 0, 0, RecordingState::Queued, Some(format!("{reason} Next attempt in {secs} s.")));
                self.events.emit(AppEvent::RecordingsChanged);
                stored.is_ok()
            }
            Step::Fail { message } => {
                job.not_before_ms = PARKED;
                job.last_error = Some(message.clone());
                let stored = self.outbox.update_upload(&job);
                if let Err(e) = &stored {
                    tracing::warn!(recording = %id, error = %e, "cannot park the failed upload");
                }
                self.set_recording(&id, RecordingState::Failed, Some(message.clone()), None);
                tracing::warn!(recording = %id, reason = %message, "upload needs a user action");
                self.progress(&id, 0, 0, RecordingState::Failed, Some(message));
                self.events.emit(AppEvent::RecordingsChanged);
                stored.is_ok()
            }
            Step::Busy => {
                job.not_before_ms = unix_ms().saturating_add(BUSY_RETRY_MS);
                let stored = self.outbox.update_upload(&job);
                if let Err(e) = &stored {
                    tracing::warn!(recording = %id, error = %e, "cannot postpone the upload");
                }
                stored.is_ok()
            }
            Step::Interrupted => {
                self.set_recording(&id, RecordingState::Queued, None, None);
                self.events.emit(AppEvent::RecordingsChanged);
                true
            }
        }
    }

    fn apply_cancel(&mut self, id: &str) {
        if let Err(e) = self.outbox.remove_upload(id) {
            tracing::warn!(recording = %id, error = %e, "cannot cancel the upload");
            return;
        }
        let state = match self.outbox.get_recording(id) {
            Ok(Some(rec)) => rec.state,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(recording = %id, error = %e, "cannot read the cancelled recording");
                return;
            }
        };
        if matches!(state, RecordingState::Queued | RecordingState::Uploading | RecordingState::Failed) {
            self.set_recording(id, RecordingState::SavedLocal, Some(String::new()), None);
            tracing::info!(recording = %id, "upload cancelled");
            self.progress(id, 0, 0, RecordingState::SavedLocal, Some("Upload cancelled.".into()));
            self.events.emit(AppEvent::RecordingsChanged);
        }
    }

    fn set_recording(&mut self, id: &str, state: RecordingState, last_error: Option<String>, remote_id: Option<String>) {
        let patch = RecordingPatch { state: Some(state), last_error, remote_id, ..RecordingPatch::default() };
        if let Err(e) = self.outbox.update_recording(id, &patch) {
            tracing::warn!(recording = %id, error = %e, "cannot update the recording state");
        }
    }

    fn progress(&self, id: &str, sent: u64, total: u64, state: RecordingState, message: Option<String>) {
        self.events.emit(AppEvent::UploadProgress(UploadProgress {
            recording_id: id.to_string(),
            sent_bytes: sent,
            total_bytes: total,
            state,
            message,
        }));
    }
}

/// Errors that go away by themselves are retried (network, journal, file locks, segments not sealed yet);
/// everything else needs the user.
fn classify(e: PipelineError) -> Step {
    let text = format!("{}.", capitalize(&e.to_string()));
    match e {
        PipelineError::AuthRequired => Step::Fail { message: "Sign in to upload this recording.".into() },
        PipelineError::UploadRejected { code, message } => Step::Fail { message: rejected_message(&code, &message) },
        PipelineError::Io(ref io) if io.kind() == ErrorKind::NotFound => Step::Fail { message: text },
        PipelineError::Network(_) | PipelineError::Storage(_) | PipelineError::Io(_) | PipelineError::InvalidState(_) => {
            Step::Retry { after_ms: 0, reason: text, resume: None }
        }
        _ => Step::Fail { message: text },
    }
}

fn rejected_message(code: &str, message: &str) -> String {
    if code.is_empty() {
        message.to_string()
    } else if message.is_empty() {
        code.to_string()
    } else {
        format!("{message} ({code})")
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Delay before the next attempt after `attempts` failed ones (see the module documentation).
pub fn backoff_ms(attempts: u32) -> u64 {
    let base = if attempts > FAST_ATTEMPTS {
        SLOW_RETRY_MS
    } else {
        (BACKOFF_BASE_MS << attempts.saturating_sub(1).min(16)).min(BACKOFF_MAX_MS)
    };
    jitter(base)
}

/// ±10 % spread so many clients do not retry in lockstep; without entropy the plain delay is used.
fn jitter(ms: u64) -> u64 {
    let window = ms / 5;
    if window == 0 {
        return ms;
    }
    match getrandom::u64() {
        Ok(r) => ms - ms / 10 + r % (window + 1),
        Err(_) => ms,
    }
}

fn remove_staging(path: &std::path::Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "cannot remove the staging copy"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_thirty_seconds_then_slows_down() {
        for (attempts, base) in [(1u32, 500u64), (2, 1_000), (3, 2_000), (4, 4_000), (5, 8_000), (6, 16_000), (7, SLOW_RETRY_MS), (40, SLOW_RETRY_MS)] {
            for _ in 0..20 {
                let d = backoff_ms(attempts);
                assert!(d >= base - base / 10 && d <= base + base / 10, "attempt {attempts}: {d} ms outside {base} ±10 %");
            }
        }
    }

    #[test]
    fn errors_are_sorted_into_retry_and_user_action() {
        assert!(matches!(classify(PipelineError::Network("offline".into())), Step::Retry { .. }));
        assert!(matches!(classify(PipelineError::InvalidState("segments are not sealed".into())), Step::Retry { .. }));
        assert!(matches!(classify(PipelineError::Io(std::io::Error::other("disk"))), Step::Retry { .. }));
        assert!(matches!(classify(PipelineError::AuthRequired), Step::Fail { .. }));
        assert!(matches!(classify(PipelineError::Codec("corrupt".into())), Step::Fail { .. }));
        match classify(PipelineError::UploadRejected { code: "error.402.insufficient_credits".into(), message: "No credits".into() }) {
            Step::Fail { message } => assert_eq!(message, "No credits (error.402.insufficient_credits)"),
            _ => panic!("a rejection needs the user"),
        }
    }
}

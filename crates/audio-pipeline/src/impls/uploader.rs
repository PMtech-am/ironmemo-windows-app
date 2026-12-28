//! Background upload queue (docs/06.5 §3): one worker thread drains the outbox's upload jobs through the
//! configured [`UploadBackend`]s.
//!
//! * Jobs are picked with [`Outbox::next_upload`] and routed by `job.backend` to the backend with that `id()`;
//!   `"local-export"` (the name used in the `UploadJob` docs) and `"local"` (the exporter's id) are the same.
//! * Each attempt assembles the upload copy ([`assemble_upload_copy`]; silence compaction is on by default
//!   like the `vadCompaction` setting, see [`UploaderHandle::set_vad_compaction`]), calls
//!   `upload(request, progress)` and emits throttled `uploadProgress` events. The staging copy is removed
//!   after every attempt (it is rebuilt byte-identically on the next one): the compaction flag is pinned at a job's
//!   first attempt and kept in the journal across restarts ([`UploadJournal::pinned_compaction`]; decision D42, and a
//!   resumed upload in parts would mix parts of two copies otherwise).
//! * From assembly until the backend returns, the staging copy is held open without write or delete sharing (founder,
//!   question 33 В): no other program can change, replace or delete it between its hash and the last byte sent. The
//!   hold re-reads the copy once and checks its size and SHA-256 against the request.
//! * `Uploaded` → job removed, recording `uploaded` with its `remote_id`.
//! * `RetryLater` (and transient errors: network, file system) → exponential
//!   backoff with the backend's resume state stored: 500 ms doubling up to 30 s for the first 6 attempts like
//!   the web client, then every 5 minutes, ±10 % jitter, never sooner than the backend asked.
//! * `Rejected`, sign-in required and other permanent errors → recording `failed` with `last_error`. The job
//!   stays in the journal, parked, with its resume state; the shell's "retry" action calls
//!   [`Outbox::enqueue_upload`] (which makes it due again and keeps the state for the same backend), so a
//!   retry after topping up credits continues the same server recording instead of creating a duplicate. A recording
//!   without complete audio (no segment, or one never sealed; D87) and one whose segment fails its checksum (D94) are
//!   permanent too: no retry can change them.
//! * [`UploaderHandle::cancel`] drops a job and returns the recording to `savedLocal` (with an `uploadProgress` event
//!   even when the recording is already deleted). An attempt of that recording in flight is told to stop
//!   ([`attempt_aborted`], D90): a backend that asks sends nothing more and never finalizes; the result is discarded
//!   unless it already uploaded.
//! * [`UploaderHandle::cancel_explicit`] is the only path that also asks the server to delete an incomplete
//!   multipart upload ([`UploaderHandle::set_server_abort`]). [`UploaderHandle::cancel`] (a local delete), sign-out,
//!   [`UploaderHandle::begin_account_change`], park and shutdown do not.
//! * Warnings (D91): `offline` is raised whenever an attempt is retried because the server could not be reached
//!   (a backend reports it with [`note_transport_failure`], or returns a network error), and cleared once an attempt
//!   reaches the server again or no waiting job is left; `uploadFailed` is raised while any recording is `failed`
//!   (a refused or parked upload) and cleared once none is.
//! * [`UploaderHandle::begin_account_change`] (sign-in or sign-out; decisions D47, D69, D70) parks every server job
//!   in one journal transaction ([`UploadJournal::park_server_jobs`]) before the credential store changes and again
//!   after it, and no upload starts in between, so a job queued meanwhile is parked as well; a park the journal
//!   refuses stays pending and nothing is sent until it is stored. A parked job forgets the server recording and
//!   session of the previous sign-in: Upload then starts afresh under the account signed in at that moment (the same
//!   account finds its recording again through the `Idempotency-Key`). Local exports are left alone.
//!   [`UploaderHandle::park_all`] parks the same way without the barrier. With [`Uploader::spawn_watching`] the
//!   worker notes the account generation when a server attempt starts; once it changes, [`account_changed`] tells the
//!   backend (on the worker thread) to send nothing more for that attempt, and the retry it reports is parked
//!   instead, so an upload started under one sign-in never continues with another sign-in's credential.
//! * Founder, question 30: when the backend notes that its attempt stopped because the stored sign-in expired
//!   ([`note_session_expired`]; the IronMemo backend asks [`crate::TokenProvider::session_expired`]), the job is parked
//!   with [`SESSION_EXPIRED_MESSAGE`] instead of [`ACCOUNT_CHANGED_MESSAGE`], and while the session stays expired a
//!   later job without a credential is parked with the same text instead of "Sign in to upload this recording.".
//! * [`UploaderHandle::shutdown`] stops and joins; the attempt in flight is told to stop (D90) and its job goes back
//!   to `queued` with the resume state the backend reported, without counting an attempt. Dropping the handle only
//!   signals the stop and lets the thread end on its own.
//! * At start the recording states are brought in line with the journal (D89): `queued` or `uploading` without a job
//!   → `savedLocal` (`uploaded` when the server recording is known), with a parked job → `failed`, `uploading` with a
//!   waiting job → `queued`.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::impls::export::{assemble_upload_copy, is_integrity_error, LOCAL_BACKEND_ID};
use crate::impls::util::{lock, unix_ms};
use crate::ipc::{AppEvent, RecordingState, UploadProgress, Warning, WarningCode};
use crate::{
    EventSink, Outbox, PipelineError, RecordingPatch, Result, UploadBackend, UploadJob, UploadOutcome, UploadReceipt, UploadResume,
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
pub(crate) const PARKED: i64 = i64::MAX;

/// `lastError` of an upload parked because the sign-in changed while it ran and no sign-out or sign-in message was
/// given (an expired sign-in was removed, for example).
pub const ACCOUNT_CHANGED_MESSAGE: &str =
    "The sign-in changed during the upload. Check which account is signed in and press Upload to send this recording.";
/// `lastError` of an upload parked because the stored sign-in expired (founder, question 30): during the attempt, or
/// for a later job while the session stays expired.
pub const SESSION_EXPIRED_MESSAGE: &str = "Your session has expired. Sign in and press Upload to send this recording.";
/// `lastError` given to the transient retry when the staging copy no longer matches its hash before it is sent.
const COPY_CHANGED_MESSAGE: &str = "The upload copy changed before it was sent; it is assembled again.";
/// `lastError` of an upload whose recording has no complete audio: no segment, or one that was never sealed (D87).
pub const NO_COMPLETE_AUDIO_MESSAGE: &str = "This recording has no complete audio; export what is left or delete it.";
/// `lastError` given at start to a recording whose parked job holds no message of its own (D89).
const PARKED_MESSAGE: &str = "The upload stopped and needs your attention. Press Upload to send this recording.";
/// Text of the `offline` warning (D91).
const OFFLINE_MESSAGE: &str = "The upload server cannot be reached; uploads wait and are retried automatically.";
/// Text of the `uploadFailed` warning (D91).
const UPLOAD_FAILED_MESSAGE: &str = "An upload failed and needs your attention.";

/// How long [`UploaderHandle::begin_account_change`] waits for the first park to be stored before the credential
/// store may change (W-R5: an active server attempt is also aborted synchronously so the worker parks promptly).
const PARK_ACK_WAIT: Duration = Duration::from_secs(5);
/// Re-check interval while a sign-in or sign-out is being written.
const SWITCH_POLL: Duration = Duration::from_millis(100);

/// Reads the current account generation: it changes with every sign-in and sign-out, never with a refresh (the
/// app's token store provides it).
pub type AccountGeneration = Arc<dyn Fn() -> u64 + Send + Sync>;

/// What one [`UploadJournal::park_server_jobs`] call changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParkedJobs {
    /// Server jobs parked (waiting ones and ones parked before).
    pub jobs: usize,
    /// Recordings that became `failed` with the message (they were `queued`, `uploading` or `failed`).
    pub failed: Vec<String>,
}

/// The journal of the upload worker: the frozen [`Outbox`] plus the one operation the account guard needs (D69).
pub trait UploadJournal: Outbox {
    /// In one transaction: every job whose backend is not in `local_backends` becomes parked (never due until
    /// [`Outbox::enqueue_upload`]) with `message` as its last error and forgets its server recording, session and parts
    /// (D70); its recording becomes `failed` with `message` unless it is in another state than `queued`,
    /// `uploading` or `failed` (one still being recorded ends as `savedLocal`). Jobs of `local_backends` are not
    /// touched.
    fn park_server_jobs(&mut self, message: &str, local_backends: &[&str]) -> Result<ParkedJobs>;

    /// The job of `recording_id`, due or parked (the start-up reconciliation, D89).
    fn upload_job(&self, recording_id: &str) -> Result<Option<UploadJob>>;

    /// Number of recordings in state `failed` (the `uploadFailed` warning, D91).
    fn failed_recordings(&self) -> Result<usize>;

    /// The compaction flag the job of `recording_id` uploads with: the one stored at its first attempt, or `current`,
    /// which is stored now (decision D42: every attempt of a job sends the same bytes, also after a restart; a resumed
    /// upload in parts would mix parts of two copies otherwise). Kept while the job lives with the same backend; a park
    /// of the server jobs (D70) and a new backend forget it. Without a job, `current`.
    fn pinned_compaction(&mut self, recording_id: &str, current: bool) -> Result<bool>;
}

/// The generation a server attempt started under and the source to compare it with.
pub(crate) type AttemptSlot = Option<(u64, AccountGeneration)>;

thread_local! {
    /// The account of the attempt running on this thread (set by the worker around `UploadBackend::upload`).
    static ATTEMPT_ACCOUNT: RefCell<AttemptSlot> = const { RefCell::new(None) };
    /// The stop flag of the attempt running on this thread (D90): set by shutdown and by a cancel of its recording.
    static ATTEMPT_ABORT: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// `Some(true)` once a backend noted a transport failure during the attempt on this thread, `None` outside one
    /// (D91).
    static ATTEMPT_TRANSPORT: Cell<Option<bool>> = const { Cell::new(None) };
    /// `Some(true)` once a backend noted that the attempt on this thread stopped because the stored sign-in expired,
    /// `None` outside one (founder, question 30).
    static ATTEMPT_EXPIRED: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Whether the uploader stopped the attempt running on this thread: shutdown, or a cancel of its recording (D90).
/// Backends ask before every request and while the file goes out, send nothing more once it is set, and report a
/// retry with their resume state. Outside an attempt it is always `false`.
pub fn attempt_aborted() -> bool {
    ATTEMPT_ABORT.with_borrow(|flag| flag.as_ref().is_some_and(|f| f.load(Ordering::SeqCst)))
}

/// A backend reports that the attempt on this thread got no answer from the server (no connection, a timeout, a
/// failed TLS handshake): when the attempt is retried, the uploader raises the `offline` warning (D91). Outside an
/// attempt it does nothing.
pub fn note_transport_failure() {
    if ATTEMPT_TRANSPORT.get().is_some() {
        ATTEMPT_TRANSPORT.set(Some(true));
    }
}

/// A backend reports that the attempt on this thread stopped because the stored sign-in expired
/// ([`crate::TokenProvider::session_expired`]): the uploader parks the job with [`SESSION_EXPIRED_MESSAGE`] instead of
/// the account-changed or sign-in text (founder, question 30). Outside an attempt it does nothing.
pub fn note_session_expired() {
    if ATTEMPT_EXPIRED.get().is_some() {
        ATTEMPT_EXPIRED.set(Some(true));
    }
}

/// Whether the sign-in changed since the upload attempt running on this thread started. Backends ask before every
/// request with the credential and while the file goes out; outside an attempt, for local exports and for an
/// uploader started without a generation source it is always `false`.
pub fn account_changed() -> bool {
    ATTEMPT_ACCOUNT.with_borrow(|slot| slot.as_ref().is_some_and(|(started, generation)| generation() != *started))
}

/// Sets the attempt account of this thread for its lifetime and restores the previous one on drop (also after a
/// panic that `catch_unwind` stopped); likewise the attempt's stop flag (D90), its transport-failure note (D91) and its
/// expired-session note (question 30).
pub(crate) struct AttemptAccount {
    account: AttemptSlot,
    abort: Option<Arc<AtomicBool>>,
    transport: Option<bool>,
    expired: Option<bool>,
}

impl AttemptAccount {
    /// [`Self::enter_abortable`] without a stop flag (tests).
    #[cfg(test)]
    pub(crate) fn enter(slot: AttemptSlot) -> Self {
        Self::enter_abortable(slot, None)
    }

    /// Like [`Self::enter`], with the flag that stops the attempt (D90).
    pub(crate) fn enter_abortable(slot: AttemptSlot, abort: Option<Arc<AtomicBool>>) -> Self {
        Self {
            account: ATTEMPT_ACCOUNT.replace(slot),
            abort: ATTEMPT_ABORT.replace(abort),
            transport: ATTEMPT_TRANSPORT.replace(Some(false)),
            expired: ATTEMPT_EXPIRED.replace(Some(false)),
        }
    }

    /// Whether a backend noted a transport failure since this guard was entered (D91).
    pub(crate) fn transport_failed(&self) -> bool {
        ATTEMPT_TRANSPORT.get() == Some(true)
    }

    /// Whether a backend noted since this guard was entered that the stored sign-in expired (question 30).
    pub(crate) fn session_expired(&self) -> bool {
        ATTEMPT_EXPIRED.get() == Some(true)
    }
}

impl Drop for AttemptAccount {
    fn drop(&mut self) {
        ATTEMPT_ACCOUNT.set(self.account.take());
        ATTEMPT_ABORT.set(self.abort.take());
        ATTEMPT_TRANSPORT.set(self.transport.take());
        ATTEMPT_EXPIRED.set(self.expired.take());
    }
}

/// The staging copy held open from assembly until the backend returns (founder, question 33 В). On Windows the handle
/// shares only reading: no other program can open the copy for writing, rename it or delete it while it is held,
/// and this process keeps reading it (the backends open it again for reading). Elsewhere it is a plain read handle;
/// std has no mandatory lock there.
struct StagingHold {
    file: fs::File,
}

impl StagingHold {
    fn open(path: &Path) -> std::io::Result<Self> {
        open_held(path).map(|file| Self { file })
    }

    /// Whether the held copy has `size` bytes with SHA-256 `sha256_hex`, read through the held handle: the bytes hashed
    /// when the copy was assembled are the bytes that go out.
    fn matches(&mut self, size: u64, sha256_hex: &str) -> std::io::Result<bool> {
        if self.file.metadata()?.len() != size {
            return Ok(false);
        }
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = self.file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()).eq_ignore_ascii_case(sha256_hex))
    }
}

/// Opens the staging copy for reading and shares it only for reading (Windows `FILE_SHARE_READ`).
#[cfg(windows)]
fn open_held(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    /// `FILE_SHARE_READ` (winnt.h): other handles may read; opening for writing and deleting are refused.
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
}

/// Opens the staging copy for reading.
#[cfg(not(windows))]
fn open_held(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
}

/// Upload queue worker (see the module documentation).
pub struct Uploader;

impl Uploader {
    /// Start the worker thread on its own outbox connection (no account generation: see
    /// [`Uploader::spawn_watching`]).
    pub fn spawn(outbox: Box<dyn UploadJournal>, backends: Vec<Arc<dyn UploadBackend>>, events: Arc<dyn EventSink>) -> UploaderHandle {
        Self::spawn_watching(outbox, backends, events, None)
    }

    /// Start the worker thread on its own outbox connection; with `account`, a server attempt that sees the account
    /// generation change is parked instead of retried (see the module documentation).
    pub fn spawn_watching(
        outbox: Box<dyn UploadJournal>,
        backends: Vec<Arc<dyn UploadBackend>>,
        events: Arc<dyn EventSink>,
        account: Option<AccountGeneration>,
    ) -> UploaderHandle {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            parked: Condvar::new(),
            compaction: AtomicBool::new(true),
            server_abort: Mutex::new(None),
        });
        let worker = Worker { outbox, backends, events, shared: Arc::clone(&shared), account, offline: false, upload_failed: false };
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

    /// Cancel the upload of `recording_id`: the job is dropped and the recording returns to `savedLocal`. An attempt
    /// of that recording in flight is told to stop (D90): it sends nothing more and never finalizes.
    pub fn cancel(&self, recording_id: &str) {
        {
            let mut control = lock(&self.shared.control);
            if !control.cancels.iter().any(|id| id == recording_id) {
                control.cancels.push(recording_id.to_string());
            }
            if let Some((current, _, abort)) = &control.attempt {
                if current == recording_id {
                    abort.store(true, Ordering::SeqCst);
                }
            }
        }
        self.shared.wake.notify_all();
    }

    /// Cancel like [`Self::cancel`], and ask the server to delete an incomplete multipart upload.
    ///
    /// A local export, a missing remote id, or a single-PUT session still cancels locally and does not fail.
    /// Sign-out, a local delete, a network retry, park and shutdown stay on [`Self::cancel`] and do not call the hook.
    pub fn cancel_explicit(&self, recording_id: &str) {
        {
            let mut control = lock(&self.shared.control);
            if !control.cancels.iter().any(|id| id == recording_id) {
                control.cancels.push(recording_id.to_string());
            }
            if !control.explicit.iter().any(|id| id == recording_id) {
                control.explicit.push(recording_id.to_string());
            }
            if let Some((current, _, abort)) = &control.attempt {
                if current == recording_id {
                    abort.store(true, Ordering::SeqCst);
                }
            }
        }
        self.shared.wake.notify_all();
    }

    /// Hook invoked only from [`Self::cancel_explicit`]. `None` still cancels the local job.
    pub fn set_server_abort(&self, hook: ServerAbortHook) {
        *lock(&self.shared.server_abort) = Some(hook);
    }

    /// Park every server job ([`UploadJournal::park_server_jobs`]): it becomes `failed` with `message`, forgets the
    /// server recording of the previous sign-in and runs again only when the user presses Upload
    /// ([`Outbox::enqueue_upload`]). Local exports are left alone; an attempt in flight finishes first and, under
    /// [`Uploader::spawn_watching`], is parked with `message` too once the account generation moved. A sign-in or
    /// sign-out uses [`Self::begin_account_change`] instead, which also closes the queue while the credential changes.
    pub fn park_all(&self, message: &str) {
        request_park(&self.shared, message, false);
    }

    /// A sign-in or sign-out is about to write the credential store (decision D69): park every server job now and
    /// start no upload until [`AccountChange::finish`] (or dropping the guard) has parked once more after the write,
    /// so a job queued in between (a recording that just ended, an Upload click) is parked too instead of going out
    /// under the new sign-in. Overlapping changes keep the queue closed until the last of them is finished and its
    /// park stored. Waits up to [`PARK_ACK_WAIT`] for the first park to be stored, so a crash during the write does
    /// not leave the earlier account's uploads due under the new one; an attempt already in flight is covered by its
    /// generation check instead.
    pub fn begin_account_change(&self, message: &str) -> AccountChange {
        let epoch = {
            let mut control = lock(&self.shared.control);
            control.changes = control.changes.saturating_add(1);
            control.park_epoch += 1;
            control.park = Some(message.to_string());
            // W-R5: abort any in-flight server attempt synchronously so it stops reading/finalizing immediately
            // rather than racing past the park wait before the token generation advances. Local exports keep running.
            if let Some((_, local, abort)) = &control.attempt {
                if !*local {
                    abort.store(true, Ordering::SeqCst);
                }
            }
            control.park_epoch
        };
        self.shared.wake.notify_all();
        if self.join.is_some() {
            let guard = lock(&self.shared.control);
            let waited = self.shared.parked.wait_timeout_while(guard, PARK_ACK_WAIT, |c| c.parked_epoch < epoch && !c.stop);
            let (control, timeout) = waited.unwrap_or_else(PoisonError::into_inner);
            if timeout.timed_out() && control.parked_epoch < epoch {
                tracing::info!("the upload queue is busy; the account changes before its uploads are parked");
            }
        }
        AccountChange { shared: Arc::clone(&self.shared), message: message.to_string(), finished: false }
    }

    /// Follow the `vadCompaction` setting (default on) for jobs that have not made their first attempt yet: a job keeps
    /// the flag of its first attempt ([`UploadJournal::pinned_compaction`], D42).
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

    /// Stop the worker and wait for it. The attempt in flight is told to stop (D90); a backend that asks returns at its
    /// next check, and the job goes back to `queued` with its resume state.
    pub fn shutdown(mut self) {
        self.signal_stop();
        if let Some(handle) = self.join.take() {
            if handle.join().is_err() {
                tracing::error!("upload thread panicked");
            }
        }
    }

    fn signal_stop(&self) {
        {
            let mut control = lock(&self.shared.control);
            control.stop = true;
            // D90: the attempt in flight stops at its next check instead of running to its end.
            if let Some((_, _, abort)) = &control.attempt {
                abort.store(true, Ordering::SeqCst);
            }
        }
        self.shared.wake.notify_all();
    }
}

impl Drop for UploaderHandle {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

/// A sign-in or sign-out in progress ([`UploaderHandle::begin_account_change`]): the queue stays closed until the
/// second park, requested by [`Self::finish`] or on drop, is stored.
pub struct AccountChange {
    shared: Arc<Shared>,
    message: String,
    finished: bool,
}

impl AccountChange {
    /// The credential store has changed (or failed to): park once more and open the queue after that park is stored.
    pub fn finish(mut self) {
        self.release();
    }

    fn release(&mut self) {
        if !std::mem::replace(&mut self.finished, true) {
            request_park(&self.shared, &self.message, true);
        }
    }
}

impl Drop for AccountChange {
    fn drop(&mut self) {
        self.release();
    }
}

/// Ask the worker for a park with `message`; with `release`, the closed queue of an account change opens once this
/// park is stored.
fn request_park(shared: &Shared, message: &str, release: bool) {
    {
        let mut control = lock(&shared.control);
        control.park_epoch += 1;
        control.park = Some(message.to_string());
        if release {
            control.changes = control.changes.saturating_sub(1);
            control.release_epoch = Some(control.park_epoch);
        }
    }
    shared.wake.notify_all();
}

/// `(remote_recording_id, resume upload_id)` of an explicit user cancel. Best-effort: a failure must not keep the
/// local job. Unset for a local delete, sign-out, park and shutdown.
pub type ServerAbortHook = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;

struct Shared {
    control: Mutex<Control>,
    wake: Condvar,
    /// Signalled when a park was stored ([`Control::parked_epoch`]).
    parked: Condvar,
    compaction: AtomicBool,
    /// Set only by [`UploaderHandle::cancel_explicit`].
    server_abort: Mutex<Option<ServerAbortHook>>,
}

#[derive(Default)]
struct Control {
    kicked: bool,
    stop: bool,
    cancels: Vec<String>,
    /// Explicit user cancels (a subset of `cancels`) that also abort an incomplete server upload.
    explicit: Vec<String>,
    /// Message of a requested park that the worker has not taken yet.
    park: Option<String>,
    /// Number of the latest park request and of the latest one stored.
    park_epoch: u64,
    parked_epoch: u64,
    /// Sign-ins or sign-outs being written: no upload starts while any is (D69) ...
    changes: u32,
    /// ... nor before the park with this number, requested after the latest of them, is stored.
    release_epoch: Option<u64>,
    /// Recording, whether it is a local export, and stop flag of the attempt in flight (D90, W-R5).
    attempt: Option<(String, bool, Arc<AtomicBool>)>,
}

/// Registers the attempt in flight in [`Control::attempt`] and removes it again when the attempt ends (D90).
struct Registration(Arc<Shared>);

impl Registration {
    /// Atomically checks stop, cancel and (for server attempts) the account-change/park barrier under the same lock
    /// before registering the attempt (W-R5). Returns `None` when the attempt must not start.
    fn try_new(shared: &Arc<Shared>, recording_id: &str, local: bool) -> Option<(Self, Arc<AtomicBool>)> {
        let mut control = lock(&shared.control);
        if control.stop || control.cancels.iter().any(|id| id == recording_id) || (!local && (control.park.is_some() || control.closed())) {
            return None;
        }
        let abort = Arc::new(AtomicBool::new(false));
        control.attempt = Some((recording_id.to_string(), local, Arc::clone(&abort)));
        Some((Self(Arc::clone(shared)), abort))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.0.control).attempt = None;
    }
}

/// Whether an attempt reached the upload server (D91).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The server answered (a refusal and a busy status count), or the upload finished.
    Server,
    /// No answer at all: no connection, a timeout, a failed TLS handshake.
    Unreachable,
    /// Not known: no server attempt, a local export, a stopped attempt.
    Unknown,
}

impl Control {
    /// No upload may start: a sign-in or sign-out is being written, or the park after it is not stored yet (D69).
    fn closed(&self) -> bool {
        self.changes > 0 || self.release_epoch.is_some()
    }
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
    /// Stop, a cancel or a park was requested before the upload began: leave the job as it was (a park then parks it,
    /// a cancel drops it). With `resume`, the shutdown stopped the upload itself (D90): its resume state is stored.
    Interrupted { resume: Option<UploadResume> },
    /// The sign-in changed during the attempt: park like `Fail` and forget the server state of that sign-in (D70).
    Park { message: String },
}

struct Worker {
    outbox: Box<dyn UploadJournal>,
    backends: Vec<Arc<dyn UploadBackend>>,
    events: Arc<dyn EventSink>,
    shared: Arc<Shared>,
    /// Account generation source ([`Uploader::spawn_watching`]).
    account: Option<AccountGeneration>,
    /// The `offline` warning is raised (D91).
    offline: bool,
    /// The `uploadFailed` warning is raised (D91).
    upload_failed: bool,
}

impl Worker {
    fn run(mut self) {
        self.reset_stale();
        // A park the journal refused: retried, and nothing is dispatched until it is stored (D69, fail closed).
        let mut pending: Option<(String, u64)> = None;
        loop {
            let (stop, cancels, explicit, requested) = {
                let mut control = lock(&self.shared.control);
                control.kicked = false;
                let epoch = control.park_epoch;
                (
                    control.stop,
                    std::mem::take(&mut control.cancels),
                    std::mem::take(&mut control.explicit),
                    control.park.take().map(|message| (message, epoch)),
                )
            };
            // Journal resume first. An attempt still in flight aborts again from its fresh resume in `apply`
            // (that copy is not in the journal until the attempt returns, and a cancel discards it).
            for id in &explicit {
                self.abort_job(id);
            }
            for id in &cancels {
                self.apply_cancel(id);
            }
            if requested.is_some() {
                pending = requested;
            }
            if let Some((message, epoch)) = pending.take() {
                if self.apply_park(&message) {
                    self.park_stored(epoch);
                } else {
                    pending = Some((message, epoch));
                }
            }
            if stop {
                break;
            }
            // D91: after the last attempt, the cancels and parks, and whatever the app changed meanwhile (Upload
            // pressed, a recording deleted), the warnings follow what is left in the journal.
            self.follow_journal();
            if pending.is_some() {
                self.wait(ERROR_WAIT);
                continue;
            }
            if lock(&self.shared.control).closed() {
                self.wait_switch();
                continue;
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

    /// Sleep until `timeout`, a kick, a cancel, a park or the stop request.
    fn wait(&self, timeout: Duration) {
        let guard = lock(&self.shared.control);
        let result =
            self.shared.wake.wait_timeout_while(guard, timeout, |c| !c.kicked && !c.stop && c.cancels.is_empty() && c.park.is_none());
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    /// Sleep while a sign-in or sign-out is being written, until it ends, a park, a cancel or the stop request.
    fn wait_switch(&self) {
        let guard = lock(&self.shared.control);
        let result =
            self.shared.wake.wait_timeout_while(guard, SWITCH_POLL, |c| c.closed() && !c.stop && c.cancels.is_empty() && c.park.is_none());
        drop(result.unwrap_or_else(PoisonError::into_inner));
    }

    /// The park with number `epoch` is stored: wake [`UploaderHandle::begin_account_change`] and, when it was the
    /// park after the credential write, open the queue again.
    fn park_stored(&self, epoch: u64) {
        {
            let mut control = lock(&self.shared.control);
            control.parked_epoch = control.parked_epoch.max(epoch);
            if control.release_epoch.is_some_and(|release| epoch >= release) {
                control.release_epoch = None;
            }
        }
        self.shared.parked.notify_all();
    }

    fn stop_requested(&self) -> bool {
        lock(&self.shared.control).stop
    }

    /// A park was requested and not applied yet, or a sign-in or sign-out is being written.
    fn park_requested(&self) -> bool {
        let control = lock(&self.shared.control);
        control.park.is_some() || control.closed()
    }

    /// The account generation moved since `started` (never without a generation source).
    fn account_moved(&self, started: Option<u64>) -> bool {
        match (&self.account, started) {
            (Some(generation), Some(started)) => generation() != started,
            _ => false,
        }
    }

    fn cancel_requested(&self, recording_id: &str) -> bool {
        lock(&self.shared.control).cancels.iter().any(|id| id == recording_id)
    }

    fn explicit_requested(&self, recording_id: &str) -> bool {
        lock(&self.shared.control).explicit.iter().any(|id| id == recording_id)
    }

    /// Best-effort server abort. A missing job, a read error or a local export does not fail the local cancel.
    fn abort_job(&self, id: &str) {
        match self.outbox.upload_job(id) {
            Ok(Some(job)) if !is_local(&job.backend) => self.abort_resume(&job.resume),
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(recording = %id, error = %e, "cannot read the upload job for the server abort; the local cancel continues");
            }
        }
    }

    fn abort_resume(&self, resume: &UploadResume) {
        let hook = lock(&self.shared.server_abort).as_ref().cloned();
        if let Some(hook) = hook {
            let remote = resume.remote_recording_id.as_deref().unwrap_or("");
            hook(remote, resume.upload_id.as_deref());
        }
    }

    /// Bring the recording states in line with the journal (D89): a previous run can end during an upload (crash,
    /// kill) or between the journal write and the state write. `queued` / `uploading` without a job → `savedLocal`, or
    /// `uploaded` when the server recording is known; with a parked job → `failed` with the job's message (it waits for
    /// the user); `uploading` with a waiting job → `queued`; `queued` with a waiting job stays.
    fn reset_stale(&mut self) {
        let list = match self.outbox.list_recordings() {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list recordings at upload start");
                return;
            }
        };
        let mut changed = false;
        for rec in list.into_iter().filter(|r| matches!(r.state, RecordingState::Queued | RecordingState::Uploading)) {
            let job = match self.outbox.upload_job(&rec.id) {
                Ok(job) => job,
                Err(e) => {
                    tracing::warn!(recording = %rec.id, error = %e, "cannot read the upload job at upload start");
                    continue;
                }
            };
            let (state, last_error) = match job {
                None if rec.remote_id.as_deref().is_some_and(|r| !r.is_empty()) => (RecordingState::Uploaded, Some(String::new())),
                None => (RecordingState::SavedLocal, Some(String::new())),
                Some(job) if job.not_before_ms == PARKED => {
                    (RecordingState::Failed, Some(job.last_error.filter(|m| !m.trim().is_empty()).unwrap_or_else(|| PARKED_MESSAGE.into())))
                }
                Some(_) if rec.state == RecordingState::Uploading => (RecordingState::Queued, None),
                Some(_) => continue,
            };
            let patch = RecordingPatch { state: Some(state), last_error, ..RecordingPatch::default() };
            match self.outbox.update_recording(&rec.id, &patch) {
                Ok(()) => {
                    tracing::info!(recording = %rec.id, from = ?rec.state, to = ?state, "upload state reconciled with the journal");
                    changed = true;
                }
                Err(e) => tracing::warn!(recording = %rec.id, error = %e, "cannot reconcile the upload state"),
            }
        }
        if changed {
            self.events.emit(AppEvent::RecordingsChanged);
        }
    }

    fn backend_for(&self, name: &str) -> Option<Arc<dyn UploadBackend>> {
        let wanted = if name == LOCAL_EXPORT_ALIAS { LOCAL_BACKEND_ID } else { name };
        self.backends.iter().find(|b| b.id() == wanted || (b.id() == LOCAL_EXPORT_ALIAS && wanted == LOCAL_BACKEND_ID)).cloned()
    }

    fn process(&mut self, job: UploadJob) {
        let id = job.recording_id.clone();
        let (step, reach) = match self.outbox.get_recording(&id) {
            Ok(None) => {
                if let Err(e) = self.outbox.remove_upload(&id) {
                    tracing::warn!(recording = %id, error = %e, "cannot drop the job of a deleted recording");
                }
                return;
            }
            Ok(Some(rec)) if matches!(rec.state, RecordingState::Recording | RecordingState::Paused) => (Step::Busy, Reach::Unknown),
            Ok(Some(_)) => match self.backend_for(&job.backend) {
                Some(backend) => self.attempt(&job, backend.as_ref()),
                None => (Step::Fail { message: format!("No upload destination \"{}\" is available.", job.backend) }, Reach::Unknown),
            },
            Err(e) => (classify(e), Reach::Unknown),
        };
        let retried = matches!(step, Step::Retry { .. }) && !self.cancel_requested(&id);
        let stored = self.apply(job, step);
        self.follow_reach(reach, retried);
        if !stored {
            // The journal refused the result: do not spin on the same job.
            self.wait(ERROR_WAIT);
        }
    }

    fn attempt(&mut self, job: &UploadJob, backend: &dyn UploadBackend) -> (Step, Reach) {
        let id = job.recording_id.as_str();
        self.set_recording(id, RecordingState::Uploading, Some(String::new()), None);
        self.events.emit(AppEvent::RecordingsChanged);
        tracing::info!(recording = %id, backend = backend.id(), attempt = job.attempts.saturating_add(1), "upload attempt");

        // D42: every attempt of a job sends the same bytes, so the flag of its first attempt stays, also after a restart.
        let compaction = match self.outbox.pinned_compaction(id, self.shared.compaction.load(Ordering::SeqCst)) {
            Ok(compaction) => compaction,
            Err(e) => return (classify(e), Reach::Unknown),
        };
        let mut request = match assemble_upload_copy(self.outbox.as_ref(), id, compaction) {
            Ok(request) => request,
            // D87: no segment, or one that was never sealed (the start-up repair seals the segments of a crashed
            // recording, so this one will not change): no retry can help, the user decides.
            Err(PipelineError::InvalidState(_)) => return (Step::Fail { message: NO_COMPLETE_AUDIO_MESSAGE.into() }, Reach::Unknown),
            Err(e) => return (classify(e), Reach::Unknown),
        };
        // Question 33 В: from here until the backend returns no other program may change or delete the copy, and what
        // goes out is what was hashed.
        let mut hold = match StagingHold::open(&request.file) {
            Ok(hold) => hold,
            Err(e) => {
                remove_staging(&request.file);
                return (classify(PipelineError::Io(e)), Reach::Unknown);
            }
        };
        match hold.matches(request.file_size, &request.sha256_hex) {
            Ok(true) => {}
            Ok(false) => {
                drop(hold);
                remove_staging(&request.file);
                tracing::warn!(recording = %id, "the upload copy changed between its hash and the upload; it is assembled again");
                return (Step::Retry { after_ms: 0, reason: COPY_CHANGED_MESSAGE.into(), resume: None }, Reach::Unknown);
            }
            Err(e) => {
                drop(hold);
                remove_staging(&request.file);
                return (classify(PipelineError::Io(e)), Reach::Unknown);
            }
        }
        request.resume = job.resume.clone();
        // Noted before the park check: sign-out and sign-in store their park request before the token store moves
        // the generation, so an attempt either sees the request here or started under the old generation and is
        // parked below.
        let local = is_local(&job.backend);
        let account = if local { None } else { self.account.as_ref().map(|generation| (generation(), Arc::clone(generation))) };
        let started = account.as_ref().map(|(generation, _)| *generation);
        // D90 / W-R5: atomically check stop/cancel/account-change barrier and register the attempt under one lock.
        let Some((registration, abort)) = Registration::try_new(&self.shared, id, local) else {
            drop(hold);
            remove_staging(&request.file);
            return (Step::Interrupted { resume: None }, Reach::Unknown);
        };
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
        let (result, transport_failed, expired) = {
            let attempt = AttemptAccount::enter_abortable(account, Some(Arc::clone(&abort)));
            let result = catch_unwind(AssertUnwindSafe(|| backend.upload(&request, &report)));
            (result, attempt.transport_failed(), attempt.session_expired())
        };
        drop(registration);
        // The last PUT has ended: the copy is released, then removed.
        drop(hold);
        remove_staging(&request.file);
        let aborted = abort.load(Ordering::SeqCst);
        // D91: whether the server answered. A local export and a stopped attempt say nothing about the network.
        let reach = match &result {
            _ if local || aborted => Reach::Unknown,
            Ok(Ok(UploadOutcome::RetryLater { .. })) if transport_failed => Reach::Unreachable,
            Ok(Ok(_)) => Reach::Server,
            Ok(Err(PipelineError::Network(_))) => Reach::Unreachable,
            _ => Reach::Unknown,
        };
        let step = match result {
            Ok(Ok(UploadOutcome::Uploaded(receipt))) => Step::Done(receipt),
            Ok(Ok(UploadOutcome::RetryLater { after_ms, reason, resume })) => Step::Retry { after_ms, reason, resume: Some(resume) },
            Ok(Ok(UploadOutcome::Rejected { code, message })) => Step::Fail { message: rejected_message(&code, &message) },
            // Question 30: no credential because the stored sign-in expired. The job waits for a new sign-in with the
            // text that says so (parked like every job that needs a sign-in, its resume state kept).
            Ok(Err(PipelineError::AuthRequired)) if expired => Step::Fail { message: SESSION_EXPIRED_MESSAGE.into() },
            Ok(Err(e)) => classify(e),
            Err(_) => {
                tracing::error!(recording = %id, backend = backend.id(), "upload backend panicked");
                Step::Fail { message: "The upload stopped with an internal error.".into() }
            }
        };
        let step = match step {
            // The backend stopped sending because the sign-in changed (or a retry came back after it changed or
            // while an account change aborted this server attempt): the job waits for the user instead of continuing
            // under the new sign-in. The text of a sign-out or sign-in comes first; else the backend's note that the
            // stored sign-in expired (question 30); else the change.
            Step::Retry { .. } if !local && (self.account_moved(started) || (aborted && self.park_requested())) => {
                let fallback = if expired { SESSION_EXPIRED_MESSAGE } else { ACCOUNT_CHANGED_MESSAGE };
                let message = lock(&self.shared.control).park.clone().unwrap_or_else(|| fallback.to_string());
                tracing::info!(recording = %id, expired, "the sign-in changed during the upload; the job is parked");
                Step::Park { message }
            }
            // D90: stopped by the shutdown: back to `queued` with the resume state the backend reported, no attempt
            // counted. (Stopped by a cancel, the retry is discarded in `apply` and the cancel applied next.)
            Step::Retry { resume, .. } if aborted && self.stop_requested() => {
                tracing::info!(recording = %id, "the upload was stopped by the shutdown; it continues at the next start");
                Step::Interrupted { resume }
            }
            step => step,
        };
        (step, reach)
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
            // An explicit cancel also aborts from the resume this attempt just reported: the journal copy is older.
            _ if cancelled => {
                if self.explicit_requested(&id) && !is_local(&job.backend) {
                    let resume = match &step {
                        Step::Retry { resume: Some(resume), .. } | Step::Interrupted { resume: Some(resume) } => resume.clone(),
                        _ => job.resume.clone(),
                    };
                    self.abort_resume(&resume);
                }
                true
            }
            Step::Park { message } => {
                // The server recording and session belong to the sign-in that started the attempt (D70).
                job.resume = UploadResume::default();
                self.park_job(job, &message)
            }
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
            Step::Fail { message } => self.park_job(job, &message),
            Step::Busy => {
                job.not_before_ms = unix_ms().saturating_add(BUSY_RETRY_MS);
                let stored = self.outbox.update_upload(&job);
                if let Err(e) = &stored {
                    tracing::warn!(recording = %id, error = %e, "cannot postpone the upload");
                }
                stored.is_ok()
            }
            Step::Interrupted { resume } => {
                let mut stored = true;
                let stopped_during_upload = resume.is_some();
                if let Some(resume) = resume {
                    // D90: the next start continues from the state the backend reported; this attempt does not count.
                    job.resume = resume;
                    if let Err(e) = self.outbox.update_upload(&job) {
                        tracing::warn!(recording = %id, error = %e, "cannot store the interrupted upload");
                        stored = false;
                    }
                }
                self.set_recording(&id, RecordingState::Queued, None, None);
                if stopped_during_upload {
                    // Ends the `uploading` progress the attempt started.
                    self.progress(&id, 0, 0, RecordingState::Queued, None);
                }
                self.events.emit(AppEvent::RecordingsChanged);
                stored
            }
        }
    }

    /// Park `job` (not due until the user presses Upload) and mark its recording `failed` with `message`.
    fn park_job(&mut self, mut job: UploadJob, message: &str) -> bool {
        let id = job.recording_id.clone();
        job.not_before_ms = PARKED;
        job.last_error = Some(message.to_string());
        let stored = self.outbox.update_upload(&job);
        if let Err(e) = &stored {
            tracing::warn!(recording = %id, error = %e, "cannot park the failed upload");
        }
        self.set_recording(&id, RecordingState::Failed, Some(message.to_string()), None);
        tracing::warn!(recording = %id, reason = %message, "upload needs a user action");
        self.progress(&id, 0, 0, RecordingState::Failed, Some(message.to_string()));
        self.events.emit(AppEvent::RecordingsChanged);
        stored.is_ok()
    }

    /// Park every server job in one journal transaction (D69, D70); `false` when the journal refused it (the caller
    /// keeps the park pending and sends nothing meanwhile).
    fn apply_park(&mut self, message: &str) -> bool {
        match self.outbox.park_server_jobs(message, &[LOCAL_BACKEND_ID, LOCAL_EXPORT_ALIAS]) {
            Ok(parked) => {
                for id in &parked.failed {
                    self.progress(id, 0, 0, RecordingState::Failed, Some(message.to_string()));
                }
                if parked.jobs > 0 {
                    tracing::info!(parked = parked.jobs, "server uploads parked");
                    self.events.emit(AppEvent::RecordingsChanged);
                }
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "cannot park the server uploads; none starts until they are parked");
                false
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
            Ok(None) => {
                // D90: deleted while it was uploading (the shell cancels, then deletes): the window and the tray still
                // hold its `uploading` progress, which this event ends.
                tracing::info!(recording = %id, "upload cancelled; the recording is deleted");
                self.progress(id, 0, 0, RecordingState::SavedLocal, Some("Upload cancelled.".into()));
                return;
            }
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

    /// D91: `offline` after an attempt. Raised again after every retry for lack of an answer: the tray drops its
    /// offline mark on each `uploading` event, and the window shows the banner while the warning is active.
    fn follow_reach(&mut self, reach: Reach, retried: bool) {
        match reach {
            Reach::Unreachable if retried => {
                self.offline = true;
                self.warning(WarningCode::Offline, true, OFFLINE_MESSAGE);
            }
            Reach::Server => self.clear_offline(),
            _ => {}
        }
    }

    fn clear_offline(&mut self) {
        if std::mem::replace(&mut self.offline, false) {
            self.warning(WarningCode::Offline, false, OFFLINE_MESSAGE);
        }
    }

    /// D91: `offline` ends when no job waits any more (cancelled, parked, deleted); `uploadFailed` is active while any
    /// recording is `failed` (refused or parked: it waits for the user) and ends once none is (Upload pressed again,
    /// cancelled, deleted).
    fn follow_journal(&mut self) {
        if self.offline && matches!(self.outbox.next_upload(PARKED - 1), Ok(None)) {
            self.clear_offline();
        }
        match self.outbox.failed_recordings() {
            Ok(count) => {
                let failed = count > 0;
                if failed != self.upload_failed {
                    self.upload_failed = failed;
                    self.warning(WarningCode::UploadFailed, failed, UPLOAD_FAILED_MESSAGE);
                }
            }
            Err(e) => tracing::warn!(error = %e, "cannot count the failed uploads"),
        }
    }

    /// An upload warning: no recording position applies (`at_ms` 0); the text carries no personal data.
    fn warning(&self, code: WarningCode, active: bool, message: &str) {
        self.events.emit(AppEvent::Warning(Warning { code, message: message.to_string(), at_ms: 0, active }));
    }
}

/// Errors that go away by themselves are retried (network, journal, file locks); everything else needs the user.
/// (A recording without complete audio is caught before, D87.)
fn classify(e: PipelineError) -> Step {
    let text = format!("{}.", capitalize(&e.to_string()));
    match e {
        PipelineError::AuthRequired => Step::Fail { message: "Sign in to upload this recording.".into() },
        PipelineError::UploadRejected { code, message } => Step::Fail { message: rejected_message(&code, &message) },
        PipelineError::Io(ref io) if io.kind() == ErrorKind::NotFound => Step::Fail { message: text },
        // D94: a segment that no longer matches its checksum does not heal by waiting.
        ref e if is_integrity_error(e) => Step::Fail { message: text },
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
    let base =
        if attempts > FAST_ATTEMPTS { SLOW_RETRY_MS } else { (BACKOFF_BASE_MS << attempts.saturating_sub(1).min(16)).min(BACKOFF_MAX_MS) };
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

/// Jobs of the local exporter (both of its names): no account is involved.
fn is_local(backend: &str) -> bool {
    backend == LOCAL_BACKEND_ID || backend == LOCAL_EXPORT_ALIAS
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
        for (attempts, base) in
            [(1u32, 500u64), (2, 1_000), (3, 2_000), (4, 4_000), (5, 8_000), (6, 16_000), (7, SLOW_RETRY_MS), (40, SLOW_RETRY_MS)]
        {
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
        // D94: a segment that fails its checksum stays broken; other storage errors (a locked file) pass.
        let integrity = format!("{}segment 0 (seg-00000.opus) does not match", crate::impls::export::INTEGRITY_ERROR_PREFIX);
        match classify(PipelineError::Storage(integrity)) {
            Step::Fail { message } => assert!(message.contains("seg-00000.opus"), "{message}"),
            _ => panic!("an integrity error needs the user"),
        }
        assert!(matches!(classify(PipelineError::Storage("database is locked".into())), Step::Retry { .. }));
        match classify(PipelineError::UploadRejected { code: "error.402.insufficient_credits".into(), message: "No credits".into() }) {
            Step::Fail { message } => assert_eq!(message, "No credits (error.402.insufficient_credits)"),
            _ => panic!("a rejection needs the user"),
        }
    }

    #[test]
    fn the_account_guard_sees_a_change_only_inside_an_attempt() {
        use std::sync::atomic::AtomicU64;
        let counter = Arc::new(AtomicU64::new(7));
        let source = Arc::clone(&counter);
        let generation: AccountGeneration = Arc::new(move || source.load(Ordering::SeqCst));
        assert!(!account_changed(), "no attempt on this thread");
        {
            let _outer = AttemptAccount::enter(Some((7, Arc::clone(&generation))));
            assert!(!account_changed(), "same generation as at the start");
            counter.store(8, Ordering::SeqCst);
            assert!(account_changed(), "a sign-in or sign-out happened");
            {
                let _local = AttemptAccount::enter(None);
                assert!(!account_changed(), "a local export watches nothing");
            }
            assert!(account_changed(), "the outer attempt is restored");
        }
        assert!(!account_changed(), "cleared after the attempt");
    }

    #[test]
    fn the_expired_session_note_lives_only_inside_an_attempt() {
        // Question 30: the note of one attempt never reaches the next one, and none is kept outside an attempt.
        note_session_expired();
        {
            let attempt = AttemptAccount::enter(None);
            assert!(!attempt.session_expired(), "the note outside an attempt does not leak in");
            note_session_expired();
            assert!(attempt.session_expired());
            {
                let inner = AttemptAccount::enter(None);
                assert!(!inner.session_expired(), "a nested attempt starts clean");
            }
            assert!(attempt.session_expired(), "the outer note is restored");
        }
        let attempt = AttemptAccount::enter(None);
        assert!(!attempt.session_expired(), "every attempt starts clean");
    }

    #[test]
    fn the_staging_hold_checks_what_was_hashed() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        fs::create_dir_all(&target).expect("target tmp");
        let dir = tempfile::Builder::new().prefix("staging-hold").tempdir_in(&target).expect("temp dir");
        let path = dir.path().join("rec-upload.opus");
        fs::write(&path, b"OggS staged bytes").expect("write");
        let sha = hex::encode(Sha256::digest(b"OggS staged bytes"));
        let mut hold = StagingHold::open(&path).expect("hold");
        assert!(hold.matches(17, &sha).expect("read"));
        assert!(hold.matches(17, &sha.to_ascii_uppercase()).expect("read"), "the hash case does not matter");
        assert!(!hold.matches(18, &sha).expect("read"), "another size");
        assert!(!hold.matches(17, &"00".repeat(32)).expect("read"), "another hash");
        // This process still reads the held copy (the backends open it again).
        assert_eq!(fs::read(&path).expect("read while held"), b"OggS staged bytes");
        #[cfg(windows)]
        {
            // ERROR_SHARING_VIOLATION: neither writing nor deleting while it is held.
            let write = fs::OpenOptions::new().write(true).open(&path).expect_err("no writer while held");
            assert_eq!(write.raw_os_error(), Some(32), "{write}");
            let delete = fs::remove_file(&path).expect_err("no delete while held");
            assert_eq!(delete.raw_os_error(), Some(32), "{delete}");
        }
        drop(hold);
        fs::OpenOptions::new().write(true).open(&path).expect("writable once released");
        fs::remove_file(&path).expect("removable once released");
    }

    #[test]
    fn account_change_aborts_active_server_attempt_and_blocks_new_ones() {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            parked: Condvar::new(),
            compaction: AtomicBool::new(true),
            server_abort: Mutex::new(None),
        });
        let handle = UploaderHandle { shared: Arc::clone(&shared), join: None };
        let (reg, abort) = Registration::try_new(&shared, "rec-1", false).expect("server attempt registers");
        assert!(!abort.load(Ordering::SeqCst));
        let change = handle.begin_account_change("Account switched.");
        assert!(abort.load(Ordering::SeqCst), "active server attempt must be aborted synchronously on account change");
        drop(reg);
        // While the account change barrier is closed, new server attempts cannot register, while local exports can.
        assert!(Registration::try_new(&shared, "rec-2", false).is_none(), "server attempt blocked during account change");
        let (local_reg, local_abort) = Registration::try_new(&shared, "rec-local", true).expect("local export stays allowed");
        assert!(!local_abort.load(Ordering::SeqCst));
        drop(local_reg);
        change.finish();
    }

    #[test]
    fn explicit_cancel_is_the_only_server_abort_request() {
        let shared = Arc::new(Shared {
            control: Mutex::new(Control::default()),
            wake: Condvar::new(),
            parked: Condvar::new(),
            compaction: AtomicBool::new(true),
            server_abort: Mutex::new(None),
        });
        let handle = UploaderHandle { shared: Arc::clone(&shared), join: None };
        handle.cancel("rec-delete");
        handle.cancel_explicit("rec-user");
        {
            let control = lock(&shared.control);
            assert_eq!(control.cancels, vec!["rec-delete".to_string(), "rec-user".to_string()]);
            assert_eq!(control.explicit, vec!["rec-user".to_string()]);
            assert!(control.attempt.is_none());
        }
    }
}

//! The recording engine: [`Engine`] implements [`Recorder`] (docs/04 §3, §6-§9; AUDIO-POLICY.md).
//!
//! Threads of one recording (docs/06.5 §3):
//! * one thread per capture source calling [`CaptureSource::read`] in a loop ([`source`]), polling
//!   [`CaptureSource::health`] about once per second of delivered audio and reopening lost devices;
//! * the mixer ([`mixer`]): resamples both sources to 48 kHz, places blocks on one timeline by their
//!   monotonic timestamps (gaps and discontinuities are filled with zeros, clock drift is corrected with
//!   tiny ratio adjustments), builds the stereo frame (L = microphone, R = remote side), applies pause and
//!   mute, emits levels, runs the disk / duration / health watchdogs;
//! * the encoder ([`encoder`]): one Opus encoder for the whole recording, Ogg segments of
//!   `segment_seconds`, each registered in the outbox before its first audio byte;
//! * the analysis thread ([`analysis`]): VAD speech map on both channels and the silence watchdogs.
//!
//! Every position is counted in recorded 48 kHz samples, never in wall-clock time, so pauses, bookmarks,
//! watchdogs and the duration cap are exact and unpaced synthetic tests run faster than real time. API calls
//! carry the platform clock ([`AudioPlatform::now_ns`]); the mixer applies them at that capture position.
//!
//! No API call waits without a bound for the recording threads (D118), and no recording thread waits without a bound
//! for the disk (question 32). A disk that stops answering holds the encoder inside a write (a segment page, a SQLite
//! commit under the outbox lock), and the shell holds its recorder lock during every call.
//! * The mixer hands audio to the encoder and the analysis through bounded queues ([`disk::Handoff`]): it waits while
//!   they take audio, and once one has taken nothing for [`Timing::disk_stall_after`] with its queue full, the audio it
//!   cannot take is dropped and counted, so capture never waits for the disk. The dropped stretch reaches the encoder
//!   as a gap it writes as silence once the disk answers (the recording keeps its length and every position), and the
//!   analysis keeps a stretch it never saw as sound, so the pause compaction cannot cut it.
//! * `diskNotResponding` is shown while a writer (the encoder, the outbox, the free-space query) has not answered for
//!   [`Timing::disk_stall_after`], and cleared once they have answered again for [`Timing::disk_clear_after`].
//! * Commands wait at most [`COMMAND_WAIT`] for room in the mixer queue and for the outbox; a stop reaches the mixer
//!   through a flag even behind a full queue.
//! * At the end the mixer releases the capture devices and keep-awake at once and leaves the last writes and the final
//!   state to a closer thread ([`close`]), watching it at most [`Timing::finish_wait`]. `stop()` waits at most
//!   [`Timing::stop_wait`]; the engine keeps the session ("stopping", a start or a repair refused) until the closer has
//!   closed the recording once the disk answers: completed, or repaired when the encoder failed. A repair of any engine
//!   in the process skips a recording whose writer threads still run ([`WritingGuard`]): never two writers. Dropping
//!   the engine waits at most [`Timing::drop_wait`].

mod analysis;
mod clipping;
mod close;
mod conditions;
mod disk;
mod encoder;
pub mod fold;
mod mixer;
mod recover;
mod source;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use recover::{repair_segment, RepairedSegment};

use crate::impls::opus::LibopusEncoder;
use crate::impls::util::{civil_utc, lock, position_of, samples_to_ms, unix_ms};
use crate::ipc::Phase;
use crate::{
    AppEvent, AudioBlock, AudioPlatform, Bookmark, EngineConfig, EventSink, NewRecording, Outbox, PipelineError, Recorder, RecorderStatus,
    RecordingInfo, RecordingPatch, RecordingState, Result, SourceConditions, SourceHealth, SourceKind, SourceSpec, StartRequest, Warning,
    WarningCode, LOW_DISK_STOP_BYTES, LOW_DISK_WARN_BYTES, OUTPUT_CHANNELS, SEGMENT_SECONDS_DEFAULT, SEGMENT_SECONDS_MAX,
};

/// Outbox shared by the engine threads (the engine owns one connection, docs/06.5 §3).
pub(crate) type SharedOutbox = Arc<Mutex<Box<dyn Outbox>>>;

/// Bounded queue from the source threads and the API into the mixer (about 5 s of 10 ms blocks per source):
/// enough slack for any real-time hiccup, and back-pressure for unpaced synthetic sources.
const MIXER_QUEUE: usize = 1_024;
/// Smallest accepted segment length (docs/06.5 §2: 10..=60 s).
const SEGMENT_SECONDS_MIN: u32 = 10;
/// Accepted range of `max_duration_minutes` (the shell offers 60..=480; tests use shorter caps).
const MAX_DURATION_RANGE: std::ops::RangeInclusive<u32> = 1..=1_440;
/// How long a command (pause, resume, mute, source switch, bookmark) waits for room in the mixer queue and for the
/// outbox before it reports that the recording does not answer (D118). The mixer queue is full only when the mixer has
/// taken nothing for about 5 s, never in a merely busy moment, and the outbox stays locked only by a commit that does
/// not return (LA1).
const COMMAND_WAIT: Duration = Duration::from_secs(2);
/// Step of the bounded waits (room in the mixer queue, the outbox, the end of the mixer).
const WAIT_STEP: Duration = Duration::from_millis(2);
/// How long `stop()` waits for the mixer to close the recording (D118). A normal stop takes at most about 6 s of
/// bounded waits (2 s for the sources to reach the stop position, 3.5 s for the capture threads to end) plus the last
/// disk writes, and an external drive that went to sleep needs several seconds to spin up again. After this the call
/// returns an error and the engine keeps the session: a later call reaps the outcome once the closer has closed the
/// recording, and the status shows "stopping" until then.
const STOP_WAIT: Duration = Duration::from_secs(20);
/// How long dropping the engine (app exit) waits for a recording to close (D118). After that the mixer thread is left
/// to the ending process, and the start-up repair closes the recording at the next launch.
const DROP_WAIT: Duration = Duration::from_secs(10);
/// How long the mixer watches the closer of a recording before it leaves it to finish alone (question 32): as long as
/// a stop waits, so `diskNotResponding` is raised for a disk that stops answering during the last writes too.
const FINISH_WAIT: Duration = STOP_WAIT;
/// A writer that has not answered for this long counts as not responding (question 32): `diskNotResponding` is raised,
/// and audio its full queue cannot take is dropped. A queue holds 10 s of audio, so in a real-time recording audio is
/// lost only after the disk has not answered for 10 s plus this. The mixer waits this long at most once per outage,
/// which its own queue (about 5 s of capture) absorbs, and an external drive that has to spin up answers within it.
const DISK_STALL_AFTER: Duration = Duration::from_secs(3);
/// `diskNotResponding` is cleared once every writer has answered again for this long.
const DISK_CLEAR_AFTER: Duration = Duration::from_secs(5);

/// Deadlines of the engine (D118, question 32). The defaults are the app's; tests shorten them with
/// [`Engine::set_timing`] to simulate a stalled disk in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How long `stop()` waits for the recording to close before it answers that it closes once the disk answers.
    pub stop_wait: Duration,
    /// How long dropping the engine waits for a recording to close.
    pub drop_wait: Duration,
    /// How long the mixer watches the last writes of a stopped recording before it leaves them to the closer alone.
    pub finish_wait: Duration,
    /// A writer (the encoder, the outbox, the free-space query) that has not answered for this long counts as not
    /// responding: `diskNotResponding` is raised, and audio its full queue cannot take is dropped.
    pub disk_stall_after: Duration,
    /// `diskNotResponding` is cleared once every writer has answered again for this long.
    pub disk_clear_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            stop_wait: STOP_WAIT,
            drop_wait: DROP_WAIT,
            finish_wait: FINISH_WAIT,
            disk_stall_after: DISK_STALL_AFTER,
            disk_clear_after: DISK_CLEAR_AFTER,
        }
    }
}
/// How long the end of a session waits for the capture thread of a source switch the mixer never received, like the
/// mixer's own wait for its capture threads (D30).
const ORPHAN_WAIT: Duration = Duration::from_secs(3);
/// How far (3 s of recorded samples) a bookmark may lie ahead of the audio the mixer has emitted and still keep its
/// exact position (D116). The mixer trails the capture clock by its latency (tens of ms) and, while one source falls
/// silent, by up to the 1.5 s after which it stops waiting for that source; a mixer further behind has no audio from
/// any source, a gap it may still cut out once audio is back.
const BOOKMARK_SLACK: u64 = 3 * crate::PIPELINE_SAMPLE_RATE as u64;
/// A command found the recording not answering (D118). No paths: the UI may show it.
const NOT_RESPONDING: &str = "the recording is not responding: the disk or the recordings folder is busy; try again in a moment";
/// `stop()` stopped waiting for the mixer; the engine keeps the session until it has finished.
const STOP_PENDING: &str = "the disk is not answering; the recording is closed as soon as it answers";

/// Which side of the stereo frame a source feeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Left channel, "me".
    Mic,
    /// Right channel, "them".
    Remote,
}

/// Messages into the mixer.
pub(crate) enum MixerMsg {
    /// Captured audio of source generation `gen`.
    Block { role: Role, gen: u32, block: AudioBlock },
    /// Periodic health report; `at_ns` is the source position (end of its last block).
    Health { role: Role, gen: u32, health: SourceHealth, at_ns: u64 },
    /// The device was lost and reopened with the same spec; the next block carries `discontinuity`.
    Reopened { role: Role, gen: u32, at_ns: u64 },
    /// The device was lost and could not be reopened; the source thread has ended.
    Lost { role: Role, gen: u32, reason: String, at_ns: u64 },
    /// The device was lost and the quick reopen failed; the thread keeps retrying (microphone, system
    /// output, or an application whose process still runs while the audio side failed, D61) and sends
    /// `Reopened` once audio flows again. `warn`: show the device-lost warning (not for an application: its
    /// "application closed" text would be wrong while the process runs).
    Retrying { role: Role, gen: u32, reason: String, at_ns: u64, warn: bool },
    /// The source has delivered nothing for a while although it is being read (silent device).
    Idle { role: Role, gen: u32 },
    /// A new stream of the microphone of generation `gen` records a Bluetooth headset in hands-free mode (`active`:
    /// raise `bluetoothMic`; it follows the system default, which Windows moved to a headset, or a Bluetooth stand-in
    /// was allowed) or, while the warning is up, another microphone (clear it) (D66, D77).
    BluetoothMic { gen: u32, at_ns: u64, active: bool },
    /// The source thread stopped on request.
    Ended { role: Role, gen: u32 },
    /// Output conditions of the remote source of generation `gen`, polled with its health (revision 2, questions 15
    /// and 16); `at_ns` is the source position like [`MixerMsg::Health`].
    Conditions { gen: u32, conditions: SourceConditions, at_ns: u64 },
    /// An API command stamped with the platform clock.
    Command { at_ns: u64, cmd: Command },
}

/// API commands applied by the mixer.
pub(crate) enum Command {
    Pause,
    Resume,
    Mute(bool),
    Stop,
    SwitchRemote { gen: u32, label: String, kind: SourceKind, rate: u32, handle: source::SourceHandle },
}

/// A change of a warning that one of the engine's watchers decided (output conditions, microphone clipping, the disk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    Raise(WarningCode),
    Clear(WarningCode),
}

/// English text of a warning raised by a watcher; the window shows its own ru/en text by the code.
fn watcher_text(code: WarningCode) -> &'static str {
    match code {
        WarningCode::OutputMuted => "The output recorded as all PC audio is muted in Windows; the other side is recorded as silence.",
        WarningCode::LowOutputVolume => {
            "The Windows volume of the recorded output is low and the other side is recorded much quieter; turn the volume up."
        }
        WarningCode::MicrophoneClipping => "The microphone overloads (clipping); lower the microphone level in the Windows sound settings.",
        WarningCode::DiskNotResponding => {
            "The recordings drive is not answering; audio that cannot be written meanwhile is lost (the recording keeps its length)."
        }
        _ => "A recording warning changed.",
    }
}

/// Why a recording ended.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StopReason {
    User,
    DurationLimit,
    LowDisk,
    Failed(String),
}

/// State shared between the API side and the mixer of one recording.
pub(crate) struct SessionShared {
    pub recording_id: String,
    /// Recorded samples so far (pauses excluded).
    pub recorded: AtomicU64,
    /// The mixer has finished (stop, auto-stop or failure).
    pub finished: AtomicBool,
    /// Final row (or error) produced by the mixer.
    pub outcome: Mutex<Option<Result<RecordingInfo>>>,
    /// Gaps without audio from any source that the mixer cut out (longer than its `MAX_GAP`), as capture positions
    /// `[start, end)`: published so bookmark positions exclude them like the mixer does (LA3, D116). A leaf lock, never
    /// held while another lock is taken or a thread is waited for.
    pub gaps: Mutex<Vec<(i64, i64)>>,
    /// A stop was requested (D118). The mixer checks it on every pass of its loop, so a stop never waits behind a full
    /// queue; it takes effect at [`Self::stop_at_ns`] (written before the flag) like a queued [`Command::Stop`].
    pub stop_requested: AtomicBool,
    /// Platform clock of the stop request (the stamp a [`Command::Stop`] carries).
    pub stop_at_ns: AtomicU64,
    /// The closer thread of the recording ([`close`]), stored by the mixer right after it started it: it publishes the
    /// outcome, also after the mixer thread has ended (question 32). A leaf lock.
    pub closer: Mutex<Option<JoinHandle<()>>>,
}

impl SessionShared {
    pub(crate) fn new(recording_id: String) -> Self {
        Self {
            recording_id,
            recorded: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
            gaps: Mutex::new(Vec::new()),
            stop_requested: AtomicBool::new(false),
            stop_at_ns: AtomicU64::new(0),
            closer: Mutex::new(None),
        }
    }

    /// The closer has ended (or none was started).
    fn closer_done(&self) -> bool {
        lock(&self.closer).as_ref().is_none_or(JoinHandle::is_finished)
    }
}

/// Recordings whose writer threads (encoder, analysis, closer) still run in this process: a repair, whichever engine
/// asks, never touches them (never two writers, question 32). A leaf lock.
static WRITING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Registers a recording in [`WRITING`] for as long as it lives: from the start of the recording until its closer has
/// written the final state.
pub(crate) struct WritingGuard {
    id: String,
}

impl WritingGuard {
    pub(crate) fn new(id: &str) -> Self {
        lock(&WRITING).push(id.to_string());
        Self { id: id.to_string() }
    }
}

impl Drop for WritingGuard {
    fn drop(&mut self) {
        let mut writing = lock(&WRITING);
        if let Some(i) = writing.iter().position(|w| *w == self.id) {
            writing.swap_remove(i);
        }
    }
}

/// The writer threads of recording `id` still run in this process.
pub(crate) fn is_writing(id: &str) -> bool {
    lock(&WRITING).iter().any(|w| w == id)
}

/// Total length of the union of `ranges` below `pos` (capture positions; an open end runs to `pos`). A pause pressed
/// while no source delivered audio overlaps the gap the mixer cuts there: the overlap is counted once.
pub(crate) fn cut_before(pos: i64, ranges: impl IntoIterator<Item = (i64, Option<i64>)>) -> i64 {
    let mut clipped: Vec<(i64, i64)> = ranges.into_iter().map(|(a, b)| (a, b.map_or(pos, |b| b.min(pos)))).filter(|(a, b)| b > a).collect();
    clipped.sort_unstable();
    let mut total = 0i64;
    let mut reach = i64::MIN;
    for (a, b) in clipped {
        let from = a.max(reach);
        if b > from {
            total += b - from;
            reach = b;
        }
    }
    total
}

/// Owner of [`RecorderStatus`]: every change is pushed to the [`EventSink`] (never while the lock is held).
pub(crate) struct Reporter {
    events: Arc<dyn EventSink>,
    status: Mutex<RecorderStatus>,
}

fn idle_status(max_duration_ms: u64) -> RecorderStatus {
    RecorderStatus {
        phase: Phase::Idle,
        recording_id: None,
        title: None,
        source_label: None,
        source_kind: None,
        microphone_name: None,
        started_at_ms: None,
        elapsed_ms: 0,
        max_duration_ms,
        mic_muted: false,
        bookmark_count: 0,
        warnings: Vec::new(),
    }
}

impl Reporter {
    fn new(events: Arc<dyn EventSink>, max_duration_ms: u64) -> Self {
        Self { events, status: Mutex::new(idle_status(max_duration_ms)) }
    }

    /// Deliver one event.
    pub fn emit(&self, event: AppEvent) {
        self.events.emit(event);
    }

    /// Current status.
    pub fn snapshot(&self) -> RecorderStatus {
        lock(&self.status).clone()
    }

    /// Change the status and emit it.
    pub fn update(&self, f: impl FnOnce(&mut RecorderStatus)) {
        let snapshot = {
            let mut s = lock(&self.status);
            f(&mut s);
            s.clone()
        };
        self.emit(AppEvent::Status(snapshot));
    }

    /// Raise a warning once (no-op while the same code is active); returns whether it was raised.
    pub fn raise(&self, code: WarningCode, message: &str, at_ms: u64) -> bool {
        self.raise_if(code, message, at_ms, |_| true)
    }

    /// [`Self::raise`] when `allowed` holds for the status (checked under the same lock as the change).
    fn raise_if(&self, code: WarningCode, message: &str, at_ms: u64, allowed: impl FnOnce(&RecorderStatus) -> bool) -> bool {
        let warning = Warning { code, message: message.to_string(), at_ms, active: true };
        let snapshot = {
            let mut s = lock(&self.status);
            if !allowed(&s) || s.warnings.iter().any(|w| w.code == code) {
                return false;
            }
            s.warnings.push(warning.clone());
            s.clone()
        };
        tracing::info!(warning = ?code, at_ms, "warning raised");
        self.emit(AppEvent::Warning(warning));
        self.emit(AppEvent::Status(snapshot));
        true
    }

    /// Clear an active warning; returns whether it was active.
    pub fn clear(&self, code: WarningCode, at_ms: u64) -> bool {
        let (warning, snapshot) = {
            let mut s = lock(&self.status);
            let Some(i) = s.warnings.iter().position(|w| w.code == code) else {
                return false;
            };
            let mut w = s.warnings.remove(i);
            w.active = false;
            w.at_ms = at_ms;
            (w, s.clone())
        };
        tracing::info!(warning = ?code, at_ms, "warning cleared");
        self.emit(AppEvent::Warning(warning));
        self.emit(AppEvent::Status(snapshot));
        true
    }

    /// Back to idle (keeps the configured duration cap) and emit.
    pub fn reset_idle(&self) {
        self.update(|s| *s = idle_status(s.max_duration_ms));
    }

    /// Apply a watcher's change at `at_ms` (repeats change nothing). A raise once the status is back to idle is dropped:
    /// the mixer may still watch the last writes for a moment after the closer has published the outcome.
    pub fn apply(&self, change: Change, at_ms: u64) {
        match change {
            Change::Raise(code) => {
                self.raise_if(code, watcher_text(code), at_ms, |s| s.phase != Phase::Idle);
            }
            Change::Clear(code) => {
                self.clear(code, at_ms);
            }
        }
    }
}

/// API-side state of the running recording.
struct Session {
    shared: Arc<SessionShared>,
    tx: SyncSender<MixerMsg>,
    mixer: Option<JoinHandle<()>>,
    start_ns: u64,
    /// Pause intervals as capture positions (48 kHz samples from `start_ns`); the last one may be open.
    pauses: Vec<(i64, Option<i64>)>,
    paused: bool,
    remote_gen: u32,
    /// A stop was requested ([`Session::request_stop`]); from now on only a stop (which reaps the outcome) is taken.
    stopping: bool,
    /// Capture threads of source switches the mixer never received (its queue stayed full): asked to stop, joined when
    /// the session ends.
    orphans: Vec<source::SourceHandle>,
}

impl Session {
    fn new(shared: Arc<SessionShared>, tx: SyncSender<MixerMsg>, mixer: JoinHandle<()>, start_ns: u64) -> Self {
        Self {
            shared,
            tx,
            mixer: Some(mixer),
            start_ns,
            pauses: Vec::new(),
            paused: false,
            remote_gen: 0,
            stopping: false,
            orphans: Vec::new(),
        }
    }

    /// The recording is closed: the closer published the outcome, or the mixer and the closer both ended without doing
    /// so (a panic while finishing), which a later call must still be able to reap. The mixer stores the closer before
    /// it watches it, so a mixer that ended has stored the closer it started.
    fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::SeqCst)
            || (self.mixer.as_ref().is_none_or(JoinHandle::is_finished) && self.shared.closer_done())
    }

    fn position(&self, now_ns: u64) -> i64 {
        position_of(now_ns, self.start_ns).max(0)
    }

    /// Recorded position of capture position `pos`: the pauses and the gaps the mixer cut excluded, an overlap of the
    /// two once.
    fn recorded_at(&self, pos: i64) -> u64 {
        let gaps = lock(&self.shared.gaps);
        let cut = cut_before(pos, self.pauses.iter().copied().chain(gaps.iter().map(|&(a, b)| (a, Some(b)))));
        u64::try_from(pos - cut).unwrap_or(0)
    }

    /// Recorded position of a bookmark made at capture position `pos` (LA3, D116). A position more than
    /// [`BOOKMARK_SLACK`] ahead of the audio the mixer has emitted means that no source has delivered audio since: the
    /// bookmark may lie in a gap the mixer cuts out only once audio is back, so it lands where the recorded audio stops,
    /// which is where that gap is cut. Closer, the mixer merely trails the capture clock and the position stays exact.
    /// `recorded` is read before the gaps: the mixer publishes a gap before it emits the audio after it, so audio
    /// counted here comes with its gap, and a gap not published yet leaves the position far ahead of that audio.
    fn bookmark_position(&self, pos: i64) -> u64 {
        let emitted = self.shared.recorded.load(Ordering::SeqCst);
        let exact = self.recorded_at(pos);
        if exact > emitted.saturating_add(BOOKMARK_SLACK) {
            emitted
        } else {
            exact
        }
    }

    /// Offer `msg` to the mixer for at most [`COMMAND_WAIT`]. On failure the message comes back inside the error, so
    /// the caller can stop a capture thread it carries.
    fn offer(&self, msg: MixerMsg) -> std::result::Result<(), TrySendError<MixerMsg>> {
        let deadline = Instant::now() + COMMAND_WAIT;
        let mut msg = msg;
        loop {
            match self.tx.try_send(msg) {
                Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                    msg = back;
                    std::thread::sleep(WAIT_STEP);
                }
                other => return other,
            }
        }
    }

    /// Queue a command for the mixer, waiting at most [`COMMAND_WAIT`] for room.
    fn send(&self, msg: MixerMsg) -> Result<()> {
        self.offer(msg).map_err(|e| command_error(&e))
    }

    /// Ask the mixer, once, to stop at `at_ns`: the flag in [`SessionShared`] reaches it even behind a full queue, so
    /// the queued command is only offered, never waited for.
    fn request_stop(&mut self, at_ns: u64) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        self.shared.stop_at_ns.store(at_ns, Ordering::SeqCst);
        self.shared.stop_requested.store(true, Ordering::SeqCst);
        // Refused only when the queue is full (the flag covers that) or the mixer has finished already.
        let _ = self.tx.try_send(MixerMsg::Command { at_ns, cmd: Command::Stop });
    }

    /// Wait at most `wait` for the mixer to finish, holding no lock meanwhile.
    fn wait_finished(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if self.finished() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            std::thread::sleep((deadline - now).min(WAIT_STEP));
        }
    }

    /// Join the mixer and the closer (call once the recording is closed), then the capture threads of refused switches.
    fn join(&mut self) {
        if let Some(handle) = self.mixer.take() {
            if handle.join().is_err() {
                tracing::error!("recording engine thread panicked while finishing");
            }
        }
        let closer = lock(&self.shared.closer).take();
        if let Some(handle) = closer {
            if handle.join().is_err() {
                tracing::error!("the thread closing the recording panicked");
            }
        }
        end_orphans(&mut self.orphans);
    }

    /// Let go of a mixer or closer that did not finish while the engine is dropped: the process is ending (a closer
    /// still closes the recording if the disk answers before it ends).
    fn abandon(&mut self) {
        drop(self.mixer.take());
        drop(lock(&self.shared.closer).take());
        for handle in &mut self.orphans {
            handle.detach();
        }
    }

    fn take_outcome(&self) -> Result<RecordingInfo> {
        lock(&self.shared.outcome).take().unwrap_or_else(|| Err(PipelineError::Storage("the recording engine stopped unexpectedly".into())))
    }
}

/// The error of a command the mixer did not take.
fn command_error(e: &TrySendError<MixerMsg>) -> PipelineError {
    match e {
        TrySendError::Full(_) => PipelineError::Storage(NOT_RESPONDING.into()),
        TrySendError::Disconnected(_) => PipelineError::InvalidState("the recording has already stopped".into()),
    }
}

/// Lock the outbox, waiting at most `wait` (zero: one look); `None` while another thread holds it that long. The encoder
/// and the analysis hold it during SQLite commits, which a disk that stopped answering keeps from returning (LA1).
pub(crate) fn lock_within(outbox: &SharedOutbox, wait: Duration) -> Option<MutexGuard<'_, Box<dyn Outbox>>> {
    let deadline = Instant::now() + wait;
    loop {
        match outbox.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(WAIT_STEP),
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// Lock the outbox for an API call, waiting at most [`COMMAND_WAIT`] (D118).
fn lock_outbox(outbox: &SharedOutbox) -> Result<MutexGuard<'_, Box<dyn Outbox>>> {
    lock_within(outbox, COMMAND_WAIT).ok_or_else(|| PipelineError::Storage(NOT_RESPONDING.into()))
}

/// Wait at most [`ORPHAN_WAIT`] for the capture threads of refused switches (asked to stop already: they end once the
/// mixer queue takes their last message or the mixer is gone). One stuck in a driver call is left to finish on its own,
/// like the mixer does with its capture threads (D30).
fn end_orphans(orphans: &mut Vec<source::SourceHandle>) {
    if orphans.is_empty() {
        return;
    }
    let deadline = Instant::now() + ORPHAN_WAIT;
    while orphans.iter().any(|h| !h.finished()) && Instant::now() < deadline {
        std::thread::sleep(WAIT_STEP);
    }
    for mut handle in orphans.drain(..) {
        if handle.finished() {
            handle.join();
        } else {
            handle.detach();
        }
    }
}

/// The recording engine (see the module documentation). Constructor per docs/06.5 §3.
pub struct Engine {
    platform: Arc<dyn AudioPlatform>,
    outbox: SharedOutbox,
    reporter: Arc<Reporter>,
    config: EngineConfig,
    timing: Timing,
    session: Option<Session>,
}

/// Clamp and validate a configuration; makes `recordings_dir` absolute. The folder itself is created at
/// each start: a folder that is missing right now (an unplugged drive, an offline network share) must not
/// keep the engine — and with it history, uploads and export — from being built.
fn normalize_config(mut config: EngineConfig) -> Result<EngineConfig> {
    if config.segment_seconds == 0 {
        config.segment_seconds = SEGMENT_SECONDS_DEFAULT;
    }
    config.segment_seconds = config.segment_seconds.clamp(SEGMENT_SECONDS_MIN, SEGMENT_SECONDS_MAX);
    if !(6_000..=256_000).contains(&config.opus_bitrate) {
        return Err(PipelineError::InvalidArgument(format!("opus bitrate {} out of range", config.opus_bitrate)));
    }
    if config.max_duration_minutes == 0 {
        config.max_duration_minutes = crate::MAX_DURATION_MINUTES_DEFAULT;
    }
    config.max_duration_minutes = config.max_duration_minutes.clamp(*MAX_DURATION_RANGE.start(), *MAX_DURATION_RANGE.end());
    if config.silence_watchdog_secs == 0 {
        config.silence_watchdog_secs = crate::SILENCE_WATCHDOG_SECS;
    }
    if config.recordings_dir.as_os_str().is_empty() {
        return Err(PipelineError::InvalidArgument("recordings folder is empty".into()));
    }
    config.recordings_dir = std::path::absolute(&config.recordings_dir)?;
    Ok(config)
}

impl Engine {
    /// Engine over `platform`, journaling into `outbox` and reporting through `events`.
    pub fn new(
        platform: Arc<dyn AudioPlatform>,
        outbox: Box<dyn Outbox>,
        events: Arc<dyn EventSink>,
        config: EngineConfig,
    ) -> Result<Engine> {
        let config = normalize_config(config)?;
        let max_ms = u64::from(config.max_duration_minutes) * 60_000;
        Ok(Engine {
            platform,
            outbox: Arc::new(Mutex::new(outbox)),
            reporter: Arc::new(Reporter::new(events, max_ms)),
            config,
            timing: Timing::default(),
            session: None,
        })
    }

    /// Effective (normalized) configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Current deadlines.
    pub fn timing(&self) -> Timing {
        self.timing
    }

    /// Replace the deadlines (tests shorten them). `stop_wait` and `drop_wait` apply to the next call; the others to the
    /// next recording. Zero durations are raised to 1 ms.
    pub fn set_timing(&mut self, timing: Timing) {
        let at_least = |d: Duration| d.max(Duration::from_millis(1));
        self.timing = Timing {
            stop_wait: at_least(timing.stop_wait),
            drop_wait: at_least(timing.drop_wait),
            finish_wait: at_least(timing.finish_wait),
            disk_stall_after: at_least(timing.disk_stall_after),
            disk_clear_after: at_least(timing.disk_clear_after),
        };
    }

    /// Forget a session whose mixer already finished (auto-stop); returns its outcome.
    fn reap(&mut self) -> Option<Result<RecordingInfo>> {
        if self.session.as_ref().is_some_and(Session::finished) {
            let mut session = self.session.take()?;
            session.join();
            if !session.shared.finished.load(Ordering::SeqCst) {
                // The mixer thread ended without closing the recording (a panic while finishing): the status must not
                // stay at "stopping"; the start-up repair closes the recording.
                self.reporter.reset_idle();
            }
            return Some(session.take_outcome());
        }
        None
    }

    /// The running session that still takes commands.
    fn active(&mut self) -> Result<&mut Session> {
        self.reap();
        match self.session.as_mut() {
            None => Err(PipelineError::InvalidState("no recording is running".into())),
            Some(session) if session.stopping => Err(PipelineError::InvalidState("the recording is being stopped".into())),
            Some(session) => Ok(session),
        }
    }

    /// Journal the paused or recording state of the running recording. The mixer has taken the command and the status
    /// shows it, so a failure (the outbox busy past [`COMMAND_WAIT`], a SQLite error) is only logged: nothing reads that
    /// state before the end (the start-up repair treats both alike), and the end writes the final state (D118).
    fn journal_state(&self, id: &str, state: RecordingState) {
        let patch = RecordingPatch { state: Some(state), ..Default::default() };
        if let Err(e) = lock_outbox(&self.outbox).and_then(|mut outbox| outbox.update_recording(id, &patch)) {
            tracing::warn!(error = %e, state = ?state, "the recording state could not be journaled; the end of the recording writes it");
        }
    }

    /// Name of the microphone `id` (the default for `None`), whether it is a Bluetooth headset and whether that is in
    /// hands-free mode (narrowband).
    fn microphone_label(&self, id: Option<&str>) -> (String, bool, bool) {
        let list = self.platform.list_microphones().unwrap_or_default();
        let found = match id {
            Some(id) => list.iter().find(|m| m.device_id == id),
            None => list.iter().find(|m| m.is_default).or_else(|| list.first()),
        };
        match found {
            Some(m) => (m.name.clone(), m.is_bluetooth, m.is_hands_free),
            None => ("Microphone".to_string(), false, false),
        }
    }

    fn start_inner(&mut self, request: &StartRequest) -> Result<RecordingInfo> {
        std::fs::create_dir_all(&self.config.recordings_dir).map_err(|e| {
            PipelineError::Storage(format!("the recordings folder {} cannot be created: {e}", self.config.recordings_dir.display()))
        })?;
        let free = self.platform.free_disk_bytes(&self.config.recordings_dir)?;
        if free < LOW_DISK_STOP_BYTES {
            return Err(PipelineError::Storage(format!(
                "only {} MiB free on the recordings drive; at least {} MiB are needed",
                free / (1024 * 1024),
                LOW_DISK_STOP_BYTES / (1024 * 1024)
            )));
        }
        let encoder = LibopusEncoder::new(OUTPUT_CHANNELS, self.config.opus_bitrate)?;

        let mut remote = self.platform.open(&request.source)?;
        let remote_rate = remote.format().sample_rate;
        let (mic_name, mic_bluetooth, mic_hands_free) = self.microphone_label(request.microphone_id.as_deref());
        let mic_spec = SourceSpec::Microphone {
            device_id: request.microphone_id.clone(),
            label: mic_name.clone(),
            default_role: request.microphone_role,
        };
        // A missing or failing microphone does not stop the recording (a desktop PC without a microphone,
        // a headset that is not plugged in yet, access denied): the remote side is recorded, the warning
        // `microphoneLost` stays up, and the microphone joins as soon as it can be opened.
        let mut mic_problem: Option<String> = None;
        let mut mic = None;
        if request.record_microphone {
            match self.platform.open(&mic_spec) {
                Ok(m) => mic = Some(m),
                Err(e) => {
                    tracing::warn!(error = %e, "microphone unavailable at start; recording the remote side");
                    mic_problem = Some(e.to_string());
                }
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        let created_at_ms = unix_ms();
        let t = civil_utc(created_at_ms);
        let label = request.source.label().to_string();
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{label} {:04}-{:02}-{:02} {:02}:{:02} UTC", t.year, t.month, t.day, t.hour, t.minute));
        let dir = self.config.recordings_dir.join(format!(
            "{:04}-{:02}-{:02}_{:02}{:02}{:02}_{}",
            t.year,
            t.month,
            t.day,
            t.hour,
            t.minute,
            t.second,
            &id[..8]
        ));
        std::fs::create_dir_all(&dir)?;
        // D147: write a human-readable TITLE.txt beside the segments so the user can identify
        // the recording in Explorer (the folder name itself is a machine id for outbox stability).
        let _ = std::fs::write(
            dir.join("TITLE.txt"),
            format!(
                "{title}\r\n\r\nSource: {label}\r\nStarted: {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC\r\n",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            ),
        );
        let new = NewRecording {
            id: id.clone(),
            created_at_ms,
            title: title.clone(),
            source_label: label.clone(),
            source_kind: request.source.kind(),
            dir: dir.clone(),
            consent_confirmed: request.consent_confirmed,
            notice_copied: request.notice_copied,
        };
        // From the row's creation until the closer has written the final state, no repair touches this recording.
        let mut writing = Some(WritingGuard::new(&id));
        lock(&self.outbox).create_recording(&new)?;

        let start_ns = self.platform.now_ns();
        if let Err(e) = remote.start() {
            let _ = remote.stop();
            if let Some(m) = mic.as_mut() {
                let _ = m.stop();
            }
            let _ = lock(&self.outbox).delete_recording(&id);
            return Err(e);
        }
        if let Some(mut m) = mic.take() {
            match m.start() {
                Ok(()) => mic = Some(m),
                Err(e) => {
                    tracing::warn!(error = %e, "microphone did not start; recording the remote side");
                    let _ = m.stop();
                    mic_problem = Some(e.to_string());
                }
            }
        }
        let mic_rate = mic.as_ref().map_or(0, |m| m.format().sample_rate);
        let mic_lost = request.record_microphone && mic.is_none();

        // The status goes to "recording" before the threads run, so an early warning from them is never
        // overwritten by this reset.
        let max_ms = u64::from(self.config.max_duration_minutes) * 60_000;
        let kind = request.source.kind();
        let microphone_name = request.record_microphone.then(|| mic_name.clone());
        self.reporter.update(|s| {
            *s = idle_status(max_ms);
            s.phase = Phase::Recording;
            s.recording_id = Some(id.clone());
            s.title = Some(title.clone());
            s.source_label = Some(label.clone());
            s.source_kind = Some(kind);
            s.microphone_name = microphone_name;
            s.started_at_ms = Some(created_at_ms);
        });

        let shared = Arc::new(SessionShared::new(id.clone()));
        let (tx, rx) = mpsc::sync_channel::<MixerMsg>(MIXER_QUEUE);
        let mut spawned: Vec<source::SourceHandle> = Vec::new();
        let threads = (|| -> Result<JoinHandle<()>> {
            spawned.push(source::spawn(Arc::clone(&self.platform), remote, Role::Remote, 0, tx.clone(), source::Bluetooth::default())?);
            // A Bluetooth microphone may stand in later only if the recording starts on one (D66); the hands-free
            // warning is raised below when the microphone starts in that mode (D77).
            if let Some(m) = mic {
                let bluetooth = source::Bluetooth { accepted: mic_bluetooth, warned: mic_hands_free };
                spawned.push(source::spawn(Arc::clone(&self.platform), m, Role::Mic, 0, tx.clone(), bluetooth)?);
            } else if mic_lost {
                let bluetooth = source::Bluetooth { accepted: mic_bluetooth, warned: false };
                spawned.push(source::spawn_waiting(Arc::clone(&self.platform), mic_spec.clone(), Role::Mic, 0, tx.clone(), bluetooth)?);
            }
            let enc = encoder::spawn(
                encoder::EncoderSetup {
                    outbox: Arc::clone(&self.outbox),
                    recording_id: id.clone(),
                    dir: dir.clone(),
                    segment_samples: u64::from(self.config.segment_seconds) * u64::from(crate::PIPELINE_SAMPLE_RATE),
                    encoder,
                },
                self.timing.disk_stall_after,
            )?;
            let outbox_progress = Arc::new(disk::Progress::new());
            let ana = analysis::spawn(
                analysis::AnalysisSetup {
                    outbox: Arc::clone(&self.outbox),
                    reporter: Arc::clone(&self.reporter),
                    recording_id: id.clone(),
                    store_spans: self.config.vad_enabled,
                    silence_watchdog_secs: self.config.silence_watchdog_secs,
                    outbox_wait: self.timing.disk_stall_after,
                    outbox_progress: Arc::clone(&outbox_progress),
                },
                self.timing.disk_stall_after,
            )?;
            let setup = mixer::Setup {
                platform: Arc::clone(&self.platform),
                outbox: Arc::clone(&self.outbox),
                reporter: Arc::clone(&self.reporter),
                shared: Arc::clone(&shared),
                rx,
                config: self.config.clone(),
                timing: self.timing,
                recording_id: id.clone(),
                dir: dir.clone(),
                start_ns,
                sources: std::mem::take(&mut spawned),
                mic: request.record_microphone.then(|| mixer::TrackInit {
                    gen: 0,
                    label: mic_name.clone(),
                    kind: SourceKind::Microphone,
                    rate: mic_rate,
                    lost: mic_lost,
                }),
                remote: mixer::TrackInit { gen: 0, label: label.clone(), kind, rate: remote_rate, lost: false },
                encoder: enc,
                analysis: ana,
                outbox_progress,
                writing: writing.take().unwrap_or_else(|| WritingGuard::new(&id)),
            };
            Ok(std::thread::Builder::new().name("im-mixer".into()).spawn(move || mixer::run(setup))?)
        })();
        let mixer = match threads {
            Ok(handle) => handle,
            Err(e) => {
                for h in spawned {
                    h.stop_and_join();
                }
                let _ = lock(&self.outbox).delete_recording(&id);
                return Err(e);
            }
        };
        if let Err(e) = self.platform.set_keep_awake(true) {
            tracing::warn!(error = %e, "could not request keep-awake");
        }
        self.session = Some(Session::new(shared, tx, mixer, start_ns));

        if free < LOW_DISK_WARN_BYTES {
            self.reporter.raise(WarningCode::LowDisk, "Free disk space is low.", 0);
        }
        if let Some(problem) = &mic_problem {
            let message = format!(
                "The microphone could not be opened ({problem}); the remote side is recorded and the microphone joins when it is available."
            );
            self.reporter.raise(WarningCode::MicrophoneLost, &message, 0);
        } else if request.record_microphone && mic_hands_free {
            self.reporter.raise(
                WarningCode::BluetoothMic,
                "A Bluetooth headset microphone in hands-free mode is in use (narrowband audio).",
                0,
            );
        }
        self.reporter.emit(AppEvent::RecordingsChanged);
        tracing::info!(recording = %id, "recording started");
        let info = lock(&self.outbox).get_recording(&id)?;
        info.ok_or_else(|| PipelineError::NotFound(format!("recording {id}")))
    }
}

impl Recorder for Engine {
    fn recover(&mut self) -> Result<Vec<RecordingInfo>> {
        self.reap();
        if self.session.is_some() {
            return Err(PipelineError::InvalidState("cannot repair recordings while recording".into()));
        }
        let repaired = recover::recover_interrupted(&self.outbox)?;
        if !repaired.is_empty() {
            self.reporter.emit(AppEvent::RecordingsChanged);
        }
        Ok(repaired)
    }

    fn start(&mut self, request: &StartRequest) -> Result<RecordingInfo> {
        self.reap();
        if let Some(session) = &self.session {
            // A stop that stopped waiting for the disk (D118): its mixer still owns the recording and the outbox, and a
            // second writer must never start next to it.
            let message = if session.stopping {
                "the previous recording is still being closed because the disk is not answering; try again once it is saved"
            } else {
                "a recording is already running"
            };
            return Err(PipelineError::InvalidState(message.into()));
        }
        if !request.consent_confirmed {
            return Err(PipelineError::ConsentRequired);
        }
        if request.source.kind() == SourceKind::Microphone {
            return Err(PipelineError::InvalidArgument("the remote side must be an application or the system output".into()));
        }
        self.reporter.update(|s| s.phase = Phase::Starting);
        let result = self.start_inner(request);
        if result.is_err() {
            self.reporter.reset_idle();
        }
        result
    }

    fn switch_source(&mut self, source: &SourceSpec) -> Result<RecorderStatus> {
        if source.kind() == SourceKind::Microphone {
            return Err(PipelineError::InvalidArgument("the remote side must be an application or the system output".into()));
        }
        let platform = Arc::clone(&self.platform);
        let session = self.active()?;
        let mut new = platform.open(source)?;
        let rate = new.format().sample_rate;
        new.start()?;
        let gen = session.remote_gen + 1;
        // Used up even when the switch fails below: the thread of a refused switch may deliver a few blocks before it
        // sees its stop flag, and they must never pass for those of the next switch.
        session.remote_gen = gen;
        let handle = source::spawn(Arc::clone(&platform), new, Role::Remote, gen, session.tx.clone(), source::Bluetooth::default())?;
        let at_ns = platform.now_ns();
        let cmd = Command::SwitchRemote { gen, label: source.label().to_string(), kind: source.kind(), rate, handle };
        if let Err(refused) = session.offer(MixerMsg::Command { at_ns, cmd }) {
            let error = command_error(&refused);
            let (TrySendError::Full(msg) | TrySendError::Disconnected(msg)) = refused;
            if let MixerMsg::Command { cmd: Command::SwitchRemote { handle, .. }, .. } = msg {
                // The new source is never mixed: its thread stops it and ends once its last message is taken (or the
                // mixer is gone); it is joined when the session ends.
                handle.request_stop();
                session.orphans.push(handle);
            }
            return Err(error);
        }
        let label = source.label().to_string();
        let kind = source.kind();
        self.reporter.update(|s| {
            s.source_label = Some(label);
            s.source_kind = Some(kind);
        });
        Ok(self.status())
    }

    fn pause(&mut self) -> Result<()> {
        let at_ns = self.platform.now_ns();
        let session = self.active()?;
        if session.paused {
            return Ok(());
        }
        let pos = session.position(at_ns);
        // Nothing changes unless the mixer took the command: a refused pause is not half applied (D118).
        session.send(MixerMsg::Command { at_ns, cmd: Command::Pause })?;
        session.pauses.push((pos, None));
        session.paused = true;
        let id = session.shared.recording_id.clone();
        self.journal_state(&id, RecordingState::Paused);
        self.reporter.update(|s| s.phase = Phase::Paused);
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        let at_ns = self.platform.now_ns();
        let session = self.active()?;
        if !session.paused {
            return Ok(());
        }
        let pos = session.position(at_ns);
        session.send(MixerMsg::Command { at_ns, cmd: Command::Resume })?;
        if let Some(last) = session.pauses.last_mut() {
            last.1 = Some(pos.max(last.0));
        }
        session.paused = false;
        let id = session.shared.recording_id.clone();
        self.journal_state(&id, RecordingState::Recording);
        self.reporter.update(|s| s.phase = Phase::Recording);
        Ok(())
    }

    fn stop(&mut self) -> Result<RecordingInfo> {
        if let Some(outcome) = self.reap() {
            return outcome;
        }
        let Some(session) = self.session.as_mut() else {
            return Err(PipelineError::InvalidState("no recording is running".into()));
        };
        if !session.stopping {
            // The mixer may have ended by itself a moment ago and gone idle already: never turn that back to stopping.
            self.reporter.update(|s| {
                if s.phase != Phase::Idle {
                    s.phase = Phase::Stopping;
                }
            });
            let at_ns = self.platform.now_ns();
            session.request_stop(at_ns);
        }
        let wait = self.timing.stop_wait;
        if !session.wait_finished(wait) {
            // The session stays (D118): the closer closes the recording once the disk answers, the status shows
            // "stopping" until then, a later call reaps the outcome, and a start is refused meanwhile.
            tracing::warn!(recording = %session.shared.recording_id, "the recording did not close within {} ms; it closes once the disk answers", wait.as_millis());
            return Err(PipelineError::Storage(STOP_PENDING.into()));
        }
        self.reap().unwrap_or_else(|| Err(PipelineError::InvalidState("no recording is running".into())))
    }

    fn add_bookmark(&mut self, label: Option<String>) -> Result<Bookmark> {
        let at_ns = self.platform.now_ns();
        let session = self.active()?;
        if session.finished() {
            return Err(PipelineError::InvalidState("the recording has already stopped".into()));
        }
        let pos = session.position(at_ns);
        let at_ms = samples_to_ms(session.bookmark_position(pos));
        let bookmark = Bookmark { at_ms, label: label.map(|l| l.trim().to_string()).filter(|l| !l.is_empty()), created_at_ms: unix_ms() };
        let id = session.shared.recording_id.clone();
        lock_outbox(&self.outbox)?.add_bookmark(&id, &bookmark)?;
        self.reporter.update(|s| s.bookmark_count += 1);
        Ok(bookmark)
    }

    fn set_mic_muted(&mut self, muted: bool) -> Result<()> {
        let at_ns = self.platform.now_ns();
        let session = self.active()?;
        session.send(MixerMsg::Command { at_ns, cmd: Command::Mute(muted) })?;
        self.reporter.update(|s| s.mic_muted = muted);
        Ok(())
    }

    fn status(&self) -> RecorderStatus {
        let mut status = self.reporter.snapshot();
        if let Some(session) = &self.session {
            if !session.finished() {
                status.elapsed_ms = samples_to_ms(session.shared.recorded.load(Ordering::SeqCst));
            }
        }
        status
    }
}

impl Drop for Engine {
    /// App exit (or a rebuild of an idle engine): stop a running recording and wait at most [`Timing::drop_wait`] for it
    /// to close (D118). A recording that does not close in time (a disk that stopped answering) is left to its closer
    /// and the ending process; the start-up repair closes it at the next launch if the process ends first.
    fn drop(&mut self) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        if !session.finished() {
            let at_ns = self.platform.now_ns();
            session.request_stop(at_ns);
        }
        let wait = self.timing.drop_wait;
        if session.wait_finished(wait) {
            session.join();
        } else {
            tracing::error!(
                recording = %session.shared.recording_id,
                "the recording did not close within {} ms while the engine was dropped; it closes once the disk answers or is repaired at the next start",
                wait.as_millis()
            );
            session.abandon();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::outbox::SqliteOutbox;
    use crate::impls::synthetic::{Signal, SourceScript, SyntheticPlatform};

    const RATE: i64 = crate::PIPELINE_SAMPLE_RATE as i64;

    /// Capture position of `s` seconds.
    fn at(s: i64) -> i64 {
        s * RATE
    }

    /// Recorded samples of `s` seconds.
    fn samples(s: i64) -> u64 {
        u64::try_from(at(s)).unwrap_or(0)
    }

    #[test]
    fn cut_ranges_are_merged_so_an_overlap_counts_once() {
        // A pause pressed inside a gap the mixer cut: the overlap is cut once.
        assert_eq!(cut_before(1_000, [(100, Some(300)), (200, Some(500))]), 400);
        // A range inside another one, ranges in any order.
        assert_eq!(cut_before(1_000, [(200, Some(300)), (100, Some(900))]), 800);
        assert_eq!(cut_before(1_000, [(300, Some(400)), (100, Some(200))]), 200);
        // Only what lies below the position counts; an open pause runs up to it.
        assert_eq!(cut_before(250, [(100, Some(300)), (200, Some(500))]), 150);
        assert_eq!(cut_before(1_000, [(600, None)]), 400);
        assert_eq!(cut_before(50, [(100, Some(200)), (100, None)]), 0);
    }

    fn session(pauses: Vec<(i64, Option<i64>)>, gaps: Vec<(i64, i64)>, recorded: u64) -> Session {
        let shared = SessionShared::new("test".into());
        *lock(&shared.gaps) = gaps;
        shared.recorded.store(recorded, Ordering::SeqCst);
        let (tx, _rx) = mpsc::sync_channel(1);
        let mut session = Session::new(Arc::new(shared), tx, std::thread::spawn(|| {}), 0);
        session.pauses = pauses;
        session
    }

    #[test]
    fn a_bookmark_position_excludes_pauses_and_cut_gaps_and_waits_where_no_source_delivers() {
        // D116: a gap cut from 10 s to 140 s, a pause pressed at 70 s (inside the gap) and resumed at 150 s.
        let s = session(vec![(at(70), Some(at(150)))], vec![(at(10), at(140))], u64::MAX);
        assert_eq!(s.recorded_at(at(5)), samples(5));
        assert_eq!(s.recorded_at(at(100)), samples(10), "inside the gap: where it was cut");
        assert_eq!(s.recorded_at(at(160)), samples(20), "the overlap of the pause and the gap is cut once");
        assert_eq!(s.bookmark_position(at(160)), samples(20));
        // The mixer trails the capture clock by 10 ms: the bookmark keeps its exact position.
        let trailing = session(Vec::new(), Vec::new(), samples(2) - 480);
        assert_eq!(trailing.bookmark_position(at(2)), samples(2));
        // No source has delivered since 10 s (a gap the mixer can cut only once audio is back): a bookmark made at 70 s
        // lands where the recorded audio stops.
        let in_gap = session(Vec::new(), Vec::new(), samples(10));
        assert_eq!(in_gap.recorded_at(at(70)), samples(70));
        assert_eq!(in_gap.bookmark_position(at(70)), samples(10));
        // Once the gap is cut, a bookmark after it counts only recorded audio, exactly.
        let after = session(Vec::new(), vec![(at(10), at(140))], samples(15) - 480);
        assert_eq!(after.bookmark_position(at(145)), samples(15));
    }

    struct Quiet;

    impl EventSink for Quiet {
        fn emit(&self, _event: AppEvent) {}
    }

    fn wait_for(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    #[test]
    fn the_mixer_publishes_the_gap_it_cuts_for_the_bookmark_positions() {
        // D116: both sources are gone from 10 s to 140 s, longer than the mixer's 120 s limit, so the mixer cuts the gap;
        // the API side maps a position after it like the mixer does.
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        std::fs::create_dir_all(&target).expect("target tmp");
        let dir = tempfile::Builder::new().prefix("engine-gap").tempdir_in(&target).expect("temp dir");
        let lost = |freq_hz: f32, rate: u32, channels: u16| {
            SourceScript::new(Signal::Sine { freq_hz, amplitude: 0.5 }, rate, channels)
                .device_lost_at(Duration::from_secs(10), Duration::from_secs(130))
        };
        let platform = Arc::new(
            SyntheticPlatform::builder().unpaced().gated().microphone(lost(440.0, 16_000, 1)).app(lost(1_000.0, 48_000, 2)).build(),
        );
        let config = EngineConfig {
            recordings_dir: dir.path().join("recordings"),
            database_path: dir.path().join("outbox.sqlite3"),
            opus_bitrate: 64_000,
            ..EngineConfig::default()
        };
        let outbox = SqliteOutbox::open(&config.database_path).expect("outbox");
        let mut engine = Engine::new(platform.clone(), Box::new(outbox), Arc::new(Quiet), config).expect("engine");
        // Unpaced sources keep the encoder queue full all the time: a slow commit on a loaded machine is no stalled disk.
        engine.set_timing(Timing { disk_stall_after: Duration::from_secs(30), ..Timing::default() });
        let request = StartRequest {
            source: SyntheticPlatform::app_spec(),
            microphone_id: None,
            microphone_role: crate::MicrophoneRole::Communications,
            record_microphone: true,
            consent_confirmed: true,
            notice_copied: false,
            title: None,
        };
        engine.start(&request).expect("start");
        for (gate, recorded_ms) in [(10u64, 10_000u64), (145, 15_000)] {
            platform.advance_to(Duration::from_secs(gate));
            assert!(platform.wait_delivered(Duration::from_secs(gate), Duration::from_secs(30)), "the sources reached {gate} s");
            let reached = wait_for(Duration::from_secs(30), || engine.status().elapsed_ms + 120 >= recorded_ms);
            assert!(reached, "the engine reached {recorded_ms} ms");
        }
        let session = engine.session.as_ref().expect("session");
        let gaps = lock(&session.shared.gaps).clone();
        assert_eq!(gaps.len(), 1, "one gap published: {gaps:?}");
        let (from, to) = gaps[0];
        assert!((at(10) - RATE / 10..=at(10) + RATE / 5).contains(&from), "cut from {from}");
        assert_eq!(to, at(140), "cut up to the first audio after the gap");
        let pos = session.position(platform.now_ns());
        assert_eq!(pos, at(145));
        assert_eq!(session.recorded_at(pos), samples(145) - u64::try_from(to - from).unwrap_or(0));
        engine.stop().expect("stop");
    }
}

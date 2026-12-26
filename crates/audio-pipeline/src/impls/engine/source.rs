//! Capture thread of one source: `read()` in a loop, health poll about once per second, reopen on loss.
//!
//! A lost device is first reopened with a short backoff (about 3 s on the requested spec; a microphone or
//! an output device with an explicit id then also tries the default device). If that fails, a microphone
//! or the system output keeps being retried every [`RETRY_EVERY`] for the rest of the recording (a USB
//! headset plugged back in, a Bluetooth headset reconnecting, a driver that needs a while): the mixer gets
//! [`MixerMsg::Retrying`] once and [`MixerMsg::Reopened`] when audio flows again. An application (process
//! tree) is given up after the backoff ([`MixerMsg::Lost`]) once a failure says its process is gone; while
//! the failures come from the audio side (`DeviceInvalidated`: an audio-service restart, which some antivirus
//! products cause when their microphone protection starts) it is retried like a device, without the
//! device-lost warning (D61).
//!
//! A Bluetooth headset microphone never stands in for the requested microphone unless a Bluetooth microphone is in use
//! in this recording already: opening it would switch the headset to hands-free mode in the middle of the call
//! (docs/03; D66). The default microphone that stands in is looked up first and opened by its id, so the device
//! checked is the device opened; when the microphones cannot be listed, nothing stands in (D77). The hands-free
//! warning follows the microphone stream ([`MixerMsg::BluetoothMic`], D77): raised when a new stream records a
//! Bluetooth headset in hands-free mode (narrowband; Bluetooth LE Audio is not), cleared when it records another
//! microphone again.
//!
//! The requested device is tried on a helper thread while a stand-in records (D76): an activation can take seconds,
//! and the stand-in must keep being read meanwhile.
//!
//! A replacement stream counts as recovered only once it delivers audio: `Reopened` goes out with its
//! first block, and a replacement that fails before delivering anything is not reopened in a tight loop
//! but falls back to the slow retry. A microphone that could not be opened at the start begins in that
//! retry state ([`spawn_waiting`]).
//!
//! When the health poll reports the loss, the blocks the device captured before it are still queued in front of
//! the failure; they are read without waiting and forwarded before the reopen (D117).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{MixerMsg, Role};
use crate::{AudioBlock, AudioPlatform, CaptureSource, PipelineError, Result, SourceHealth, SourceSpec, HEALTH_POLL_INTERVAL};

/// Wait for one block at most this long, so the stop flag is seen quickly.
const READ_TIMEOUT: Duration = Duration::from_millis(20);
/// While the default device stands in for the device the recording asked for, the requested one is tried again
/// after this much audio or wall time (D59), and after twice as long after each failed try ...
const RETURN_FIRST_TRY: Duration = Duration::from_secs(5);
/// ... up to this.
const RETURN_MAX_WAIT: Duration = Duration::from_secs(60);
/// The requested device must deliver its first block within this long; until then the stand-in keeps recording
/// and the try costs nothing (the capture layer buffers about 2.5 s).
const RETURN_FIRST_BLOCK: Duration = Duration::from_millis(1_500);
/// Wait for a block of a device on trial at most this long per loop, so the stand-in keeps being read.
const TRIAL_READ_TIMEOUT: Duration = Duration::from_millis(1);
/// Report [`MixerMsg::Idle`] after this long without audio while reading.
const IDLE_AFTER: Duration = Duration::from_millis(1_500);
/// Delays between reopen attempts after a device loss (about 3 s in total).
const REOPEN_BACKOFF_MS: [u64; 7] = [0, 50, 100, 200, 400, 800, 1_600];
/// After the backoff failed, a microphone or the system output is tried again this often.
const RETRY_EVERY: Duration = Duration::from_secs(2);
/// Granularity of the waits between attempts (the stop flag is checked this often).
const STOP_POLL: Duration = Duration::from_millis(20);
/// After the health poll reported a loss, at most this many blocks still queued in front of the failure are forwarded
/// (the Windows capture layer queues 256); the bound keeps a source that never reports the end from holding the thread.
const DRAIN_MAX_BLOCKS: usize = 1_024;

/// Handle of a running source thread.
pub(crate) struct SourceHandle {
    pub role: Role,
    pub gen: u32,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SourceHandle {
    /// Ask the thread to stop (it calls `CaptureSource::stop` and sends `Ended`).
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// The thread has returned (or was already joined or detached).
    pub fn finished(&self) -> bool {
        self.join.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Wait for the thread.
    pub fn join(&mut self) {
        if let Some(handle) = self.join.take() {
            if handle.join().is_err() {
                tracing::error!(role = ?self.role, gen = self.gen, "capture thread panicked");
            }
        }
    }

    /// Stop waiting for a thread stuck in a driver call. The stop flag is set, so it ends by itself (and
    /// releases its device) once that call returns; the recording does not wait for it.
    pub fn detach(&mut self) {
        if self.join.take().is_some() {
            tracing::error!(role = ?self.role, gen = self.gen, "capture thread did not end in time; left to finish on its own");
        }
    }

    /// Stop and wait.
    pub fn stop_and_join(mut self) {
        self.request_stop();
        self.join();
    }
}

/// What a microphone thread starts with about Bluetooth (D66, D77); all false for the remote side.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Bluetooth {
    /// A Bluetooth microphone is in use in this recording already, so one may stand in.
    pub accepted: bool,
    /// The hands-free warning is up for this microphone (raised when the recording started).
    pub warned: bool,
}

/// Spawn the capture thread for a started `source`.
pub(crate) fn spawn(
    platform: Arc<dyn AudioPlatform>,
    source: Box<dyn CaptureSource>,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
    bluetooth: Bluetooth,
) -> Result<SourceHandle> {
    let spec = source.spec().clone();
    start_thread(platform, spec, Some(source), role, gen, tx, bluetooth)
}

/// Spawn a capture thread for `spec`, which could not be opened yet: it retries every [`RETRY_EVERY`] and
/// sends [`MixerMsg::Reopened`] with the first block once the device is there.
pub(crate) fn spawn_waiting(
    platform: Arc<dyn AudioPlatform>,
    spec: SourceSpec,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
    bluetooth: Bluetooth,
) -> Result<SourceHandle> {
    start_thread(platform, spec, None, role, gen, tx, bluetooth)
}

fn start_thread(
    platform: Arc<dyn AudioPlatform>,
    spec: SourceSpec,
    source: Option<Box<dyn CaptureSource>>,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
    bluetooth: Bluetooth,
) -> Result<SourceHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let name = match role {
        Role::Mic => format!("im-capture-mic-{gen}"),
        Role::Remote => format!("im-capture-remote-{gen}"),
    };
    let join = std::thread::Builder::new().name(name).spawn(move || {
        let waiting = source.is_none();
        let mut worker = Worker {
            platform,
            spec,
            role,
            gen,
            tx,
            stop: flag,
            last_end_ns: None,
            recovering: waiting,
            retrying: waiting,
            exclusive_reported: false,
            audio_side: false,
            stand_in: false,
            bluetooth_ok: bluetooth.accepted,
            headset: bluetooth.warned,
            return_wait: RETURN_FIRST_TRY,
            pending: None,
            trial: None,
            trial_open: None,
        };
        worker.run(source);
    })?;
    Ok(SourceHandle { role, gen, stop, join: Some(join) })
}

/// How one capture pass ended.
enum Exit {
    /// Stop requested, or the mixer is gone.
    Stop,
    /// The device was lost.
    Lost,
    /// The requested device is back and delivered this first block: replace the stand-in with it (D59).
    Return(Box<dyn CaptureSource>, AudioBlock),
}

/// Outcome of a reopen.
enum Reopen {
    Opened(Box<dyn CaptureSource>),
    /// Stop requested meanwhile, or the mixer is gone.
    Stopped,
    /// Given up (applications only); the reason of the last failure.
    GaveUp(String),
}

/// A lost microphone or output device may come back (plugged in again, reconnected); a process does not
/// (an application capture is retried only while its failures come from the audio side, D61).
fn retryable(spec: &SourceSpec) -> bool {
    matches!(spec, SourceSpec::Microphone { .. } | SourceSpec::SystemOutput { .. })
}

/// A failure of the audio side rather than of the captured process (D61): `DeviceInvalidated` ("the caller may
/// reopen"), which is what the Windows platform reports for an audio-service restart
/// (`AUDCLNT_E_SERVICE_NOT_RUNNING`) and an invalidated stream. The platform checks the process before it activates
/// anything, so a process that is gone fails with another error (`SourceUnavailable`, `TargetExited`).
fn audio_side_failure(error: &PipelineError) -> bool {
    matches!(error, PipelineError::DeviceInvalidated)
}

/// The microphone Windows names the default for `role` (revision 2, question 20): the "Default Device" for the
/// console role, the "Default Communication Device" for the communications role.
pub(crate) fn is_role_default(m: &crate::MicrophoneInfo, role: crate::MicrophoneRole) -> bool {
    match role {
        crate::MicrophoneRole::Console => m.is_default,
        crate::MicrophoneRole::Communications => m.is_communications_default,
    }
}

/// Specs tried by one reopen attempt: the requested one, then (a microphone or an output device with an
/// explicit id) the default device of the same kind.
fn candidates(spec: &SourceSpec) -> Vec<SourceSpec> {
    let mut list = vec![spec.clone()];
    match spec {
        SourceSpec::Microphone { device_id: Some(_), label, default_role } => {
            list.push(SourceSpec::Microphone { device_id: None, label: label.clone(), default_role: *default_role });
        }
        SourceSpec::SystemOutput { device_id: Some(_), label } => {
            list.push(SourceSpec::SystemOutput { device_id: None, label: label.clone() });
        }
        _ => {}
    }
    list
}

struct Worker {
    platform: Arc<dyn AudioPlatform>,
    /// The spec the recording asked for; every reopen tries it first.
    spec: SourceSpec,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
    stop: Arc<AtomicBool>,
    /// Timestamp of the end of the last delivered block (the source's own position).
    last_end_ns: Option<u64>,
    /// Between a loss and the first block of the replacement stream (`Reopened` is still due).
    recovering: bool,
    /// The mixer was told [`MixerMsg::Retrying`] (or the source started without a device).
    retrying: bool,
    /// The mixer was told that another application holds the device exclusively (once per outage, D58).
    exclusive_reported: bool,
    /// The last failure came from the audio side ([`audio_side_failure`], or the health poll reported a lost
    /// device), so an application capture is worth retrying (D61).
    audio_side: bool,
    /// The running stream is the default device standing in for the requested one (D59).
    stand_in: bool,
    /// A Bluetooth microphone is in use in this recording already (the recording started on one, or a stream of this
    /// thread recorded one, D66). Until then a Bluetooth default never stands in.
    bluetooth_ok: bool,
    /// The hands-free warning is up for this microphone (D77): raised at the start or by this thread.
    headset: bool,
    /// Audio or wall time to the next try of the requested device while a stand-in runs.
    return_wait: Duration,
    /// First block of the requested device after a return, forwarded before anything else is read.
    pending: Option<AudioBlock>,
    /// The requested device on trial while the stand-in keeps recording, and when the trial started.
    trial: Option<(Box<dyn CaptureSource>, Instant)>,
    /// The requested device being opened on a helper thread for a trial (D76).
    trial_open: Option<Receiver<Result<Box<dyn CaptureSource>>>>,
}

impl Worker {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn position_ns(&self) -> u64 {
        self.last_end_ns.unwrap_or_else(|| self.platform.now_ns())
    }

    /// `false` when the mixer is gone.
    fn send(&self, msg: MixerMsg) -> bool {
        self.tx.send(msg).is_ok()
    }

    /// A read or an open failed because another application holds the device exclusively: tell the mixer once
    /// per outage (D58), so the person sees that hint (close the other application) and not only "the device
    /// disappeared". `false` when the mixer is gone.
    fn note_failure(&mut self, error: &PipelineError) -> bool {
        if !matches!(error, PipelineError::ExclusiveMode) || self.exclusive_reported {
            return true;
        }
        self.exclusive_reported = true;
        let at_ns = self.position_ns();
        self.send(MixerMsg::Health { role: self.role, gen: self.gen, health: SourceHealth::ExclusiveMode, at_ns })
    }

    fn run(&mut self, first: Option<Box<dyn CaptureSource>>) {
        let mut source = match first {
            Some(source) => source,
            None => match self.retry_forever() {
                Reopen::Opened(source) => source,
                Reopen::Stopped | Reopen::GaveUp(_) => {
                    self.send(MixerMsg::Ended { role: self.role, gen: self.gen });
                    return;
                }
            },
        };
        let mut discontinuity = self.recovering;
        loop {
            let exit = self.capture(&mut *source, &mut discontinuity);
            self.end_trial();
            match exit {
                Exit::Stop => break,
                Exit::Return(next, first) => {
                    if let Err(e) = source.stop() {
                        tracing::debug!(role = ?self.role, error = %e, "stop of the stand-in device failed");
                    }
                    tracing::info!(role = ?self.role, "the requested device delivers again; leaving the default device");
                    source = next;
                    self.stand_in = false;
                    self.recovering = true;
                    self.pending = Some(first);
                    discontinuity = true;
                }
                Exit::Lost => {
                    if let Err(e) = source.stop() {
                        tracing::debug!(role = ?self.role, error = %e, "stop of the lost source failed");
                    }
                    // A replacement that failed before delivering anything is not reopened in a tight loop.
                    let outcome = if self.recovering { self.give_up_or_retry("the device failed again".into()) } else { self.reopen() };
                    match outcome {
                        Reopen::Opened(next) => {
                            source = next;
                            self.recovering = true;
                            discontinuity = true;
                        }
                        Reopen::Stopped => {
                            self.send(MixerMsg::Ended { role: self.role, gen: self.gen });
                            return;
                        }
                        Reopen::GaveUp(reason) => {
                            let at_ns = self.position_ns();
                            self.send(MixerMsg::Lost { role: self.role, gen: self.gen, reason, at_ns });
                            return;
                        }
                    }
                }
            }
        }
        if let Err(e) = source.stop() {
            tracing::warn!(role = ?self.role, error = %e, "capture stop failed");
        }
        self.send(MixerMsg::Ended { role: self.role, gen: self.gen });
    }

    /// Read and forward blocks until a stop request ([`Exit::Stop`]), a device loss ([`Exit::Lost`]) or, while
    /// the default device stands in, the return of the requested one ([`Exit::Return`]).
    fn capture(&mut self, source: &mut dyn CaptureSource, discontinuity: &mut bool) -> Exit {
        let mut audio_since_poll = Duration::ZERO;
        let mut last_poll = Instant::now();
        let mut last_data = Instant::now();
        let mut idle_reported = false;
        let mut audio_since_try = Duration::ZERO;
        let mut last_try = Instant::now();
        loop {
            if self.stopping() {
                return Exit::Stop;
            }
            let read = match self.pending.take() {
                Some(block) => Ok(Some(block)),
                None => source.read(READ_TIMEOUT),
            };
            match read {
                Ok(Some(block)) => {
                    audio_since_try += block.duration();
                    audio_since_poll += block.duration();
                    last_data = Instant::now();
                    idle_reported = false;
                    if !self.forward(source.spec(), block, discontinuity) {
                        return Exit::Stop;
                    }
                }
                Ok(None) => {
                    if !idle_reported && last_data.elapsed() >= IDLE_AFTER {
                        idle_reported = true;
                        if !self.send(MixerMsg::Idle { role: self.role, gen: self.gen }) {
                            return Exit::Stop;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(role = ?self.role, error = %e, "capture read failed; reopening");
                    self.audio_side = audio_side_failure(&e);
                    if !self.note_failure(&e) {
                        return Exit::Stop;
                    }
                    return Exit::Lost;
                }
            }
            if self.stand_in {
                if let Some(exit) = self.trial_step(&mut audio_since_try, &mut last_try) {
                    return exit;
                }
            }
            if audio_since_poll >= HEALTH_POLL_INTERVAL || last_poll.elapsed() >= HEALTH_POLL_INTERVAL {
                audio_since_poll = Duration::ZERO;
                last_poll = Instant::now();
                match source.health() {
                    health @ (SourceHealth::DeviceLost | SourceHealth::Failed(_)) => {
                        tracing::warn!(role = ?self.role, health = ?health, "capture source lost; reopening");
                        self.audio_side = matches!(health, SourceHealth::DeviceLost);
                        if !self.drain(source, discontinuity) {
                            return Exit::Stop;
                        }
                        return Exit::Lost;
                    }
                    other => {
                        let at_ns = self.position_ns();
                        if !self.send(MixerMsg::Health { role: self.role, gen: self.gen, health: other, at_ns }) {
                            return Exit::Stop;
                        }
                        // Output mute, volume and compensation of the remote source, polled with its health (revision 2,
                        // questions 15 and 16).
                        if self.role == Role::Remote {
                            let conditions = source.conditions();
                            if !self.send(MixerMsg::Conditions { gen: self.gen, conditions, at_ns }) {
                                return Exit::Stop;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Forward one captured block of the stream `spec`: the discontinuity mark of a new stream, `Reopened` (and the
    /// Bluetooth check) with the first block of a replacement, the source position. `false` when the mixer is gone.
    fn forward(&mut self, spec: &SourceSpec, mut block: AudioBlock, discontinuity: &mut bool) -> bool {
        if std::mem::take(discontinuity) {
            block.flags.discontinuity = true;
        }
        if self.recovering {
            self.recovering = false;
            self.retrying = false;
            self.exclusive_reported = false;
            tracing::info!(role = ?self.role, "capture source delivers again");
            let at_ns = block.timestamp_ns;
            if !self.send(MixerMsg::Reopened { role: self.role, gen: self.gen, at_ns }) {
                return false;
            }
            if !self.note_bluetooth(spec, at_ns) {
                return false;
            }
        }
        self.last_end_ns = Some(block.timestamp_ns.saturating_add(u64::try_from(block.duration().as_nanos()).unwrap_or(0)));
        self.send(MixerMsg::Block { role: self.role, gen: self.gen, block })
    }

    /// The health poll reported a loss (D117): the blocks captured before it are still queued in front of the failure
    /// (the Windows capture layer marks the stream failed before it queues the failure). Read them without waiting and
    /// forward them, until the source has nothing more or reports the failure itself, at most [`DRAIN_MAX_BLOCKS`].
    /// Each step is a non-blocking read and one send, like a step of the capture loop, so the time bounds of the
    /// capture threads (D30) hold. `false` when a stop was requested meanwhile or the mixer is gone.
    fn drain(&mut self, source: &mut dyn CaptureSource, discontinuity: &mut bool) -> bool {
        let mut forwarded = 0usize;
        for _ in 0..DRAIN_MAX_BLOCKS {
            if self.stopping() {
                return false;
            }
            match source.read(Duration::ZERO) {
                Ok(Some(block)) => {
                    if !self.forward(source.spec(), block, discontinuity) {
                        return false;
                    }
                    forwarded += 1;
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::debug!(role = ?self.role, error = %e, "the lost source reports its failure after its queued audio");
                    break;
                }
            }
        }
        if forwarded > 0 {
            tracing::info!(role = ?self.role, blocks = forwarded, "forwarded the audio captured before the loss");
        }
        true
    }

    /// One step of trying the requested device while the default device stands in (D59): start a trial once
    /// [`Self::return_wait`] of audio or wall time has passed, read the trial without blocking the stand-in, and
    /// return it as soon as it delivers. A trial that fails or stays silent for [`RETURN_FIRST_BLOCK`] is closed and
    /// the wait doubles (up to [`RETURN_MAX_WAIT`]), so a device that cannot work is not hammered and a working
    /// stand-in is never given up for it. The device is opened on a helper thread ([`Self::open_for_trial`], D76).
    fn trial_step(&mut self, audio: &mut Duration, since: &mut Instant) -> Option<Exit> {
        if let Some(opening) = &self.trial_open {
            let opened = match opening.try_recv() {
                Err(TryRecvError::Empty) => return None,
                Ok(opened) => opened,
                Err(TryRecvError::Disconnected) => Err(PipelineError::SourceUnavailable("the trial open ended without an answer".into())),
            };
            self.trial_open = None;
            match opened {
                Ok(source) => self.trial = Some((source, Instant::now())),
                Err(e) => {
                    tracing::debug!(role = ?self.role, error = %e, "the requested device is still unavailable");
                    self.return_wait = (self.return_wait * 2).min(RETURN_MAX_WAIT);
                    *audio = Duration::ZERO;
                    *since = Instant::now();
                }
            }
            return None;
        }
        let Some((trial, started)) = self.trial.as_mut() else {
            if *audio < self.return_wait && since.elapsed() < self.return_wait {
                return None;
            }
            *audio = Duration::ZERO;
            *since = Instant::now();
            match self.open_for_trial() {
                Ok(opening) => self.trial_open = Some(opening),
                Err(e) => {
                    tracing::warn!(role = ?self.role, error = %e, "no thread for a trial of the requested device");
                    self.return_wait = (self.return_wait * 2).min(RETURN_MAX_WAIT);
                }
            }
            return None;
        };
        let started = *started;
        match trial.read(TRIAL_READ_TIMEOUT) {
            Ok(Some(block)) => {
                let (source, _) = self.trial.take()?;
                Some(Exit::Return(source, block))
            }
            Ok(None) if started.elapsed() < RETURN_FIRST_BLOCK => None,
            outcome => {
                if let Err(e) = outcome {
                    tracing::debug!(role = ?self.role, error = %e, "the requested device failed on trial");
                }
                self.end_trial();
                self.return_wait = (self.return_wait * 2).min(RETURN_MAX_WAIT);
                *audio = Duration::ZERO;
                *since = Instant::now();
                None
            }
        }
    }

    /// Close a trial of the requested device, if one is open; an open still running on its helper thread is left to
    /// it (the helper stops the device once nobody waits for it).
    fn end_trial(&mut self) {
        self.trial_open = None;
        if let Some((mut source, _)) = self.trial.take() {
            if let Err(e) = source.stop() {
                tracing::debug!(role = ?self.role, error = %e, "stop of the device on trial failed");
            }
        }
    }

    /// Open and start the requested device on a helper thread (D76): an activation can take seconds (the Windows
    /// platform waits up to 10 s for one) and the stand-in must keep being read meanwhile. A trial tells the mixer
    /// nothing (no exclusive-mode hint while the stand-in records) and leaves [`Self::audio_side`] alone. When the
    /// answer comes after the trial was given up (a stop, a loss of the stand-in), the helper stops the device itself.
    fn open_for_trial(&self) -> std::io::Result<Receiver<Result<Box<dyn CaptureSource>>>> {
        let (tx, rx) = mpsc::sync_channel(1);
        let platform = Arc::clone(&self.platform);
        let spec = self.spec.clone();
        let role = self.role;
        std::thread::Builder::new().name(format!("im-trial-{}", self.gen)).spawn(move || {
            let opened = platform.open(&spec).and_then(|mut s| s.start().map(|()| s));
            if let Err(mpsc::SendError(Ok(mut source))) = tx.send(opened) {
                if let Err(e) = source.stop() {
                    tracing::debug!(role = ?role, error = %e, "stop of a device opened for an abandoned trial failed");
                }
            }
        })?;
        Ok(rx)
    }

    /// Open and start `spec`; an exclusive-mode refusal is reported to the mixer ([`Self::note_failure`]), and the
    /// kind of a failure is kept for the retry decision ([`Self::audio_side`]).
    fn open(&mut self, spec: &SourceSpec) -> std::result::Result<Box<dyn CaptureSource>, String> {
        match self.platform.open(spec).and_then(|mut s| s.start().map(|()| s)) {
            Ok(source) => Ok(source),
            Err(e) => {
                self.audio_side = audio_side_failure(&e);
                self.note_failure(&e);
                Err(e.to_string())
            }
        }
    }

    /// Reopen after a loss: the backoff on the requested spec and one try of the default device, then
    /// [`Self::give_up_or_retry`].
    fn reopen(&mut self) -> Reopen {
        let mut last_error = String::from("device unavailable");
        for (round, candidate) in candidates(&self.spec).iter().enumerate() {
            let spec = if round == 0 { Some(candidate.clone()) } else { self.stand_in_spec(candidate) };
            let Some(spec) = spec else { continue };
            let delays: &[u64] = if round == 0 { &REOPEN_BACKOFF_MS } else { &REOPEN_BACKOFF_MS[..1] };
            for &delay in delays {
                if !self.wait(Duration::from_millis(delay)) {
                    return Reopen::Stopped;
                }
                match self.open(&spec) {
                    Ok(source) => {
                        tracing::info!(role = ?self.role, stand_in = round > 0, "capture source reopened");
                        self.begin_stand_in(round > 0);
                        return Reopen::Opened(source);
                    }
                    Err(e) => last_error = e,
                }
            }
        }
        self.give_up_or_retry(last_error)
    }

    /// An application is retried only while its last failure came from the audio side (D61) and given up
    /// otherwise; a microphone or the system output is retried until the recording stops (the mixer hears
    /// [`MixerMsg::Retrying`] once per outage, with the device-lost warning only for a device).
    fn give_up_or_retry(&mut self, reason: String) -> Reopen {
        let device = retryable(&self.spec);
        if !device && !self.app_worth_retrying() {
            return Reopen::GaveUp(reason);
        }
        if !self.retrying {
            self.retrying = true;
            tracing::warn!(role = ?self.role, error = %reason, "capture source unavailable; retrying every {} s", RETRY_EVERY.as_secs());
            let at_ns = self.position_ns();
            if !self.send(MixerMsg::Retrying { role: self.role, gen: self.gen, reason, at_ns, warn: device }) {
                return Reopen::Stopped;
            }
        }
        self.retry_forever()
    }

    /// An application capture whose last failure came from the audio side, not from its process (D61).
    fn app_worth_retrying(&self) -> bool {
        matches!(self.spec, SourceSpec::ProcessTree { .. }) && self.audio_side
    }

    /// Try every candidate each [`RETRY_EVERY`] until one opens or the recording stops; an application is given
    /// up as soon as a try fails for a reason other than the audio side (its process is gone, D61).
    fn retry_forever(&mut self) -> Reopen {
        let list = candidates(&self.spec);
        let mut last_logged = String::new();
        loop {
            if !self.wait(RETRY_EVERY) {
                return Reopen::Stopped;
            }
            for (index, candidate) in list.iter().enumerate() {
                let spec = if index == 0 { Some(candidate.clone()) } else { self.stand_in_spec(candidate) };
                let Some(spec) = spec else { continue };
                match self.open(&spec) {
                    Ok(source) => {
                        tracing::info!(role = ?self.role, stand_in = index > 0, "capture device is available again");
                        self.begin_stand_in(index > 0);
                        return Reopen::Opened(source);
                    }
                    Err(e) if !retryable(&self.spec) && !self.app_worth_retrying() => return Reopen::GaveUp(e),
                    Err(e) if e != last_logged => {
                        tracing::debug!(role = ?self.role, error = %e, "capture device still unavailable");
                        last_logged = e;
                    }
                    Err(_) => {}
                }
            }
        }
    }

    /// What a stand-in opens for `candidate` (the default device of the requested kind), `None` when nothing may stand
    /// in (D77). The default microphone is looked up and opened by its id, so the device checked is the device opened
    /// even when Windows moves the default in between. A Bluetooth headset does not stand in unless a Bluetooth
    /// microphone is in use in this recording already: opening it would switch the headset to hands-free mode in the
    /// middle of the call (docs/03: a Bluetooth headset microphone is never picked automatically; D66). When the
    /// microphones cannot be listed or none is the default, nothing stands in unless a Bluetooth microphone is accepted
    /// anyway (fail closed). The requested microphone keeps being retried and the channel stays marked lost meanwhile.
    fn stand_in_spec(&self, candidate: &SourceSpec) -> Option<SourceSpec> {
        let SourceSpec::Microphone { device_id: None, label, default_role } = candidate else {
            return Some(candidate.clone());
        };
        if !matches!(self.role, Role::Mic) {
            return Some(candidate.clone());
        }
        let default = match self.platform.list_microphones() {
            Ok(list) => list.into_iter().find(|m| is_role_default(m, *default_role)),
            Err(e) => {
                tracing::debug!(error = %e, "the microphones cannot be listed; no default checked for a stand-in");
                None
            }
        };
        match default {
            Some(m) if m.is_bluetooth && !self.bluetooth_ok => {
                tracing::debug!("the default microphone is a Bluetooth headset; it does not stand in for the requested one");
                None
            }
            Some(m) => Some(SourceSpec::Microphone { device_id: Some(m.device_id), label: label.clone(), default_role: *default_role }),
            None if self.bluetooth_ok => Some(candidate.clone()),
            None => None,
        }
    }

    /// The microphone stream that just delivered its first block, compared with the hands-free warning (D66, D77): a
    /// Bluetooth headset in hands-free mode raises it (the stream follows the system default and Windows moved that
    /// to a headset, or a Bluetooth stand-in was allowed), any other microphone clears it. A Bluetooth microphone of
    /// either kind counts as in use from now on. Nothing changes when the microphones cannot be listed. `false` when
    /// the mixer is gone.
    fn note_bluetooth(&mut self, spec: &SourceSpec, at_ns: u64) -> bool {
        if !matches!(self.role, Role::Mic) {
            return true;
        }
        let SourceSpec::Microphone { device_id, .. } = spec else { return true };
        let Ok(list) = self.platform.list_microphones() else { return true };
        let Some(mic) = list.iter().find(|m| device_id.as_deref().map_or(m.is_default, |id| m.device_id == id)) else {
            return true;
        };
        if mic.is_bluetooth {
            self.bluetooth_ok = true;
        }
        if mic.is_hands_free == self.headset {
            return true;
        }
        self.headset = mic.is_hands_free;
        self.send(MixerMsg::BluetoothMic { gen: self.gen, at_ns, active: mic.is_hands_free })
    }

    /// The stream just opened is the default device standing in for the requested one (`true`), or the requested
    /// device itself.
    fn begin_stand_in(&mut self, stand_in: bool) {
        self.stand_in = stand_in;
        self.return_wait = RETURN_FIRST_TRY;
    }

    /// Sleep `d` in small steps; `false` when a stop was requested meanwhile.
    fn wait(&self, d: Duration) -> bool {
        let deadline = Instant::now() + d;
        loop {
            if self.stopping() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep((deadline - now).min(STOP_POLL));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impls::synthetic::{Signal, SourceScript, SyntheticPlatform};

    fn sine() -> Signal {
        Signal::Sine { freq_hz: 440.0, amplitude: 0.5 }
    }

    /// A microphone thread on which the default device stands in for `usb-headset`.
    fn standing_in(platform: SyntheticPlatform, tx: SyncSender<MixerMsg>) -> Worker {
        Worker {
            platform: Arc::new(platform),
            spec: SourceSpec::Microphone {
                device_id: Some("usb-headset".into()),
                label: "Headset".into(),
                default_role: crate::MicrophoneRole::Communications,
            },
            role: Role::Mic,
            gen: 0,
            tx,
            stop: Arc::new(AtomicBool::new(false)),
            last_end_ns: None,
            recovering: false,
            retrying: false,
            exclusive_reported: false,
            audio_side: false,
            stand_in: true,
            bluetooth_ok: false,
            headset: false,
            return_wait: RETURN_FIRST_TRY,
            pending: None,
            trial: None,
            trial_open: None,
        }
    }

    #[test]
    fn a_slow_trial_open_never_holds_up_the_stand_in() {
        // D76: the requested microphone takes 2 s to open (the Windows platform waits up to 10 s for an activation).
        // The open runs on a helper thread: every step returns at once, so the stand-in keeps being read, and the
        // trial returns the requested microphone once it delivers.
        let platform = SyntheticPlatform::builder()
            .unpaced()
            .microphone(SourceScript::new(sine(), 16_000, 1).slow_chosen_open(Duration::from_secs(2)))
            .build();
        let (tx, _rx) = mpsc::sync_channel(64);
        let mut worker = standing_in(platform, tx);
        let (mut audio, mut since) = (RETURN_FIRST_TRY, Instant::now());
        let started = Instant::now();
        let exit = loop {
            let step = Instant::now();
            let exit = worker.trial_step(&mut audio, &mut since);
            assert!(step.elapsed() < Duration::from_millis(200), "one step took {:?}", step.elapsed());
            if exit.is_some() {
                break exit;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "the trial never returned the requested microphone");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(exit, Some(Exit::Return(..))));
        assert!(started.elapsed() >= Duration::from_secs(2), "back after the slow open: {:?}", started.elapsed());
    }

    #[test]
    fn a_trial_refused_for_exclusive_mode_tells_the_mixer_nothing() {
        // D76: while the default microphone records, another application holding the requested one exclusively is no
        // news for the person: the trial sends no exclusive-mode hint and leaves the kind of the last failure alone.
        let platform = SyntheticPlatform::builder()
            .unpaced()
            .microphone(SourceScript::new(sine(), 16_000, 1).exclusive_between(Duration::ZERO, Duration::from_secs(3_600)))
            .build();
        let (tx, rx) = mpsc::sync_channel(64);
        let mut worker = standing_in(platform, tx);
        worker.audio_side = true;
        let (mut audio, mut since) = (RETURN_FIRST_TRY, Instant::now());
        let started = Instant::now();
        while worker.return_wait == RETURN_FIRST_TRY {
            assert!(worker.trial_step(&mut audio, &mut since).is_none());
            assert!(started.elapsed() < Duration::from_secs(10), "the trial never failed");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(rx.try_iter().all(|m| !matches!(m, MixerMsg::Health { health: SourceHealth::ExclusiveMode, .. })), "a hint was sent");
        assert!(!worker.exclusive_reported);
        assert!(worker.audio_side, "the kind of the stand-in's own loss is kept");
    }

    /// A device that is gone while blocks it captured before are still queued (D117): `health` reports the loss once
    /// the first block was read, `read` hands out the queued blocks and then the failure.
    struct LostWithQueuedBlocks {
        spec: SourceSpec,
        queue: std::collections::VecDeque<AudioBlock>,
        delivered: usize,
    }

    impl CaptureSource for LostWithQueuedBlocks {
        fn spec(&self) -> &SourceSpec {
            &self.spec
        }

        fn format(&self) -> crate::StreamFormat {
            crate::StreamFormat { sample_rate: 48_000, channels: 1 }
        }

        fn start(&mut self) -> Result<()> {
            Ok(())
        }

        fn read(&mut self, _timeout: Duration) -> Result<Option<AudioBlock>> {
            match self.queue.pop_front() {
                Some(block) => {
                    self.delivered += 1;
                    Ok(Some(block))
                }
                None => Err(PipelineError::DeviceInvalidated),
            }
        }

        fn stop(&mut self) -> Result<()> {
            Ok(())
        }

        fn health(&mut self) -> SourceHealth {
            if self.delivered > 0 {
                SourceHealth::DeviceLost
            } else {
                SourceHealth::Ok
            }
        }
    }

    #[test]
    fn a_loss_seen_by_the_health_poll_still_forwards_the_blocks_queued_before_it() {
        // D117: one block of 1 s (it triggers the health poll), then five blocks of 10 ms still queued in front of the
        // failure. All six reach the mixer before the thread reopens the device.
        const MS: u64 = 1_000_000;
        let block = |at_ms: u64, frames: usize| AudioBlock {
            samples: vec![0.25; frames],
            channels: 1,
            sample_rate: 48_000,
            timestamp_ns: 1_000_000_000 + at_ms * MS,
            flags: Default::default(),
        };
        let mut queue: std::collections::VecDeque<AudioBlock> = (0..5).map(|i| block(1_000 + i * 10, 480)).collect();
        queue.push_front(block(0, 48_000));
        let spec =
            SourceSpec::Microphone { device_id: None, label: "Microphone".into(), default_role: crate::MicrophoneRole::Communications };
        let mut source = LostWithQueuedBlocks { spec, queue, delivered: 0 };
        let platform = SyntheticPlatform::builder().unpaced().microphone(SourceScript::new(sine(), 48_000, 1)).build();
        let (tx, rx) = mpsc::sync_channel(64);
        let mut worker = standing_in(platform, tx);
        worker.stand_in = false;
        let mut discontinuity = false;
        let exit = worker.capture(&mut source, &mut discontinuity);
        assert!(matches!(exit, Exit::Lost), "the loss still ends the pass");
        let blocks: Vec<u64> = rx
            .try_iter()
            .filter_map(|m| match m {
                MixerMsg::Block { block, .. } => Some((block.timestamp_ns - 1_000_000_000) / MS),
                _ => None,
            })
            .collect();
        assert_eq!(blocks, vec![0, 1_000, 1_010, 1_020, 1_030, 1_040], "every block captured before the loss is forwarded");
        let end = worker.last_end_ns.expect("source position");
        assert!(end.abs_diff(1_000_000_000 + 1_050 * MS) < 1_000, "the source position is the end of the last block: {end}");
    }

    #[test]
    fn only_audio_side_failures_keep_an_application_capture_alive() {
        assert!(audio_side_failure(&PipelineError::DeviceInvalidated), "audio-service restart or invalidated stream");
        assert!(!audio_side_failure(&PipelineError::SourceUnavailable("process 7 is not running".into())));
        assert!(!audio_side_failure(&PipelineError::TargetExited));
        assert!(!audio_side_failure(&PipelineError::ExclusiveMode));
        assert!(!audio_side_failure(&PipelineError::Unsupported("old build".into())));
    }

    #[test]
    fn only_devices_are_retried_and_explicit_ids_fall_back_to_the_default() {
        let mic =
            SourceSpec::Microphone { device_id: Some("usb".into()), label: "Headset".into(), default_role: crate::MicrophoneRole::Console };
        let out = SourceSpec::SystemOutput { device_id: None, label: "All PC audio".into() };
        let app = SourceSpec::ProcessTree { root_pid: 7, root_started_at_ms: None, exe_name: "a.exe".into(), label: "A".into() };
        assert!(retryable(&mic));
        assert!(retryable(&out));
        assert!(!retryable(&app));
        assert_eq!(candidates(&mic).len(), 2);
        assert_eq!(
            candidates(&mic)[1],
            SourceSpec::Microphone { device_id: None, label: "Headset".into(), default_role: crate::MicrophoneRole::Console },
            "the fallback keeps the role"
        );
        assert_eq!(candidates(&out), vec![out.clone()]);
        let picked = SourceSpec::SystemOutput { device_id: Some("dac".into()), label: "DAC".into() };
        assert_eq!(candidates(&picked)[1], SourceSpec::SystemOutput { device_id: None, label: "DAC".into() });
        assert_eq!(candidates(&app), vec![app.clone()]);
    }
}

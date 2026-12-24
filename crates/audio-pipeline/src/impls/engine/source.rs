//! Capture thread of one source: `read()` in a loop, health poll about once per second, reopen on loss.
//!
//! A lost device is first reopened with a short backoff (about 3 s on the requested spec; a microphone or
//! an output device with an explicit id then also tries the default device). If that fails, a microphone
//! or the system output keeps being retried every [`RETRY_EVERY`] for the rest of the recording (a USB
//! headset plugged back in, a Bluetooth headset reconnecting, a driver that needs a while): the mixer gets
//! [`MixerMsg::Retrying`] once and [`MixerMsg::Reopened`] when audio flows again. An application (process
//! tree) is given up after the backoff ([`MixerMsg::Lost`]): its process is gone.
//!
//! A replacement stream counts as recovered only once it delivers audio: `Reopened` goes out with its
//! first block, and a replacement that fails before delivering anything is not reopened in a tight loop
//! but falls back to the slow retry. A microphone that could not be opened at the start begins in that
//! retry state ([`spawn_waiting`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{MixerMsg, Role};
use crate::{AudioPlatform, CaptureSource, Result, SourceHealth, SourceSpec, HEALTH_POLL_INTERVAL};

/// Wait for one block at most this long, so the stop flag is seen quickly.
const READ_TIMEOUT: Duration = Duration::from_millis(20);
/// Report [`MixerMsg::Idle`] after this long without audio while reading.
const IDLE_AFTER: Duration = Duration::from_millis(1_500);
/// Delays between reopen attempts after a device loss (about 3 s in total).
const REOPEN_BACKOFF_MS: [u64; 7] = [0, 50, 100, 200, 400, 800, 1_600];
/// After the backoff failed, a microphone or the system output is tried again this often.
const RETRY_EVERY: Duration = Duration::from_secs(2);
/// Granularity of the waits between attempts (the stop flag is checked this often).
const STOP_POLL: Duration = Duration::from_millis(20);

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

/// Spawn the capture thread for a started `source`.
pub(crate) fn spawn(
    platform: Arc<dyn AudioPlatform>,
    source: Box<dyn CaptureSource>,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
) -> Result<SourceHandle> {
    let spec = source.spec().clone();
    start_thread(platform, spec, Some(source), role, gen, tx)
}

/// Spawn a capture thread for `spec`, which could not be opened yet: it retries every [`RETRY_EVERY`] and
/// sends [`MixerMsg::Reopened`] with the first block once the device is there.
pub(crate) fn spawn_waiting(
    platform: Arc<dyn AudioPlatform>,
    spec: SourceSpec,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
) -> Result<SourceHandle> {
    start_thread(platform, spec, None, role, gen, tx)
}

fn start_thread(
    platform: Arc<dyn AudioPlatform>,
    spec: SourceSpec,
    source: Option<Box<dyn CaptureSource>>,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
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
}

/// Outcome of a reopen.
enum Reopen {
    Opened(Box<dyn CaptureSource>),
    /// Stop requested meanwhile, or the mixer is gone.
    Stopped,
    /// Given up (applications only); the reason of the last failure.
    GaveUp(String),
}

/// A lost microphone or output device may come back (plugged in again, reconnected); a process does not.
fn retryable(spec: &SourceSpec) -> bool {
    matches!(spec, SourceSpec::Microphone { .. } | SourceSpec::SystemOutput { .. })
}

/// Specs tried by one reopen attempt: the requested one, then (a microphone or an output device with an
/// explicit id) the default device of the same kind.
fn candidates(spec: &SourceSpec) -> Vec<SourceSpec> {
    let mut list = vec![spec.clone()];
    match spec {
        SourceSpec::Microphone { device_id: Some(_), label } => {
            list.push(SourceSpec::Microphone { device_id: None, label: label.clone() });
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
            match self.capture(&mut *source, &mut discontinuity) {
                Exit::Stop => break,
                Exit::Lost => {
                    if let Err(e) = source.stop() {
                        tracing::debug!(role = ?self.role, error = %e, "stop of the lost source failed");
                    }
                    // A replacement that failed before delivering anything is not reopened in a tight loop.
                    let outcome =
                        if self.recovering { self.give_up_or_retry("the device failed again".into()) } else { self.reopen() };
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

    /// Read and forward blocks until a stop request ([`Exit::Stop`]) or a device loss ([`Exit::Lost`]).
    fn capture(&mut self, source: &mut dyn CaptureSource, discontinuity: &mut bool) -> Exit {
        let mut audio_since_poll = Duration::ZERO;
        let mut last_poll = Instant::now();
        let mut last_data = Instant::now();
        let mut idle_reported = false;
        loop {
            if self.stopping() {
                return Exit::Stop;
            }
            match source.read(READ_TIMEOUT) {
                Ok(Some(mut block)) => {
                    if std::mem::take(discontinuity) {
                        block.flags.discontinuity = true;
                    }
                    if self.recovering {
                        self.recovering = false;
                        self.retrying = false;
                        tracing::info!(role = ?self.role, "capture source delivers again");
                        let at_ns = block.timestamp_ns;
                        if !self.send(MixerMsg::Reopened { role: self.role, gen: self.gen, at_ns }) {
                            return Exit::Stop;
                        }
                    }
                    audio_since_poll += block.duration();
                    last_data = Instant::now();
                    idle_reported = false;
                    self.last_end_ns =
                        Some(block.timestamp_ns.saturating_add(u64::try_from(block.duration().as_nanos()).unwrap_or(0)));
                    if !self.send(MixerMsg::Block { role: self.role, gen: self.gen, block }) {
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
                    return Exit::Lost;
                }
            }
            if audio_since_poll >= HEALTH_POLL_INTERVAL || last_poll.elapsed() >= HEALTH_POLL_INTERVAL {
                audio_since_poll = Duration::ZERO;
                last_poll = Instant::now();
                match source.health() {
                    health @ (SourceHealth::DeviceLost | SourceHealth::Failed(_)) => {
                        tracing::warn!(role = ?self.role, health = ?health, "capture source lost; reopening");
                        return Exit::Lost;
                    }
                    other => {
                        let at_ns = self.position_ns();
                        if !self.send(MixerMsg::Health { role: self.role, gen: self.gen, health: other, at_ns }) {
                            return Exit::Stop;
                        }
                    }
                }
            }
        }
    }

    /// Open and start `spec`.
    fn open(&self, spec: &SourceSpec) -> std::result::Result<Box<dyn CaptureSource>, String> {
        self.platform.open(spec).and_then(|mut s| s.start().map(|()| s)).map_err(|e| e.to_string())
    }

    /// Reopen after a loss: the backoff on the requested spec and one try of the default device, then
    /// [`Self::give_up_or_retry`].
    fn reopen(&mut self) -> Reopen {
        let mut last_error = String::from("device unavailable");
        for (round, candidate) in candidates(&self.spec).iter().enumerate() {
            let delays: &[u64] = if round == 0 { &REOPEN_BACKOFF_MS } else { &REOPEN_BACKOFF_MS[..1] };
            for &delay in delays {
                if !self.wait(Duration::from_millis(delay)) {
                    return Reopen::Stopped;
                }
                match self.open(candidate) {
                    Ok(source) => {
                        tracing::info!(role = ?self.role, "capture source reopened");
                        return Reopen::Opened(source);
                    }
                    Err(e) => last_error = e,
                }
            }
        }
        self.give_up_or_retry(last_error)
    }

    /// An application is given up; a microphone or the system output is retried until the recording stops
    /// (the mixer hears [`MixerMsg::Retrying`] once per outage).
    fn give_up_or_retry(&mut self, reason: String) -> Reopen {
        if !retryable(&self.spec) {
            return Reopen::GaveUp(reason);
        }
        if !self.retrying {
            self.retrying = true;
            tracing::warn!(role = ?self.role, error = %reason, "capture device unavailable; retrying every {} s", RETRY_EVERY.as_secs());
            let at_ns = self.position_ns();
            if !self.send(MixerMsg::Retrying { role: self.role, gen: self.gen, reason, at_ns }) {
                return Reopen::Stopped;
            }
        }
        self.retry_forever()
    }

    /// Try every candidate each [`RETRY_EVERY`] until one opens or the recording stops.
    fn retry_forever(&mut self) -> Reopen {
        let list = candidates(&self.spec);
        let mut last_logged = String::new();
        loop {
            if !self.wait(RETRY_EVERY) {
                return Reopen::Stopped;
            }
            for candidate in &list {
                match self.open(candidate) {
                    Ok(source) => {
                        tracing::info!(role = ?self.role, "capture device is available again");
                        return Reopen::Opened(source);
                    }
                    Err(e) if e != last_logged => {
                        tracing::debug!(role = ?self.role, error = %e, "capture device still unavailable");
                        last_logged = e;
                    }
                    Err(_) => {}
                }
            }
        }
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

    #[test]
    fn only_devices_are_retried_and_explicit_ids_fall_back_to_the_default() {
        let mic = SourceSpec::Microphone { device_id: Some("usb".into()), label: "Headset".into() };
        let out = SourceSpec::SystemOutput { device_id: None, label: "All PC audio".into() };
        let app = SourceSpec::ProcessTree { root_pid: 7, root_started_at_ms: None, exe_name: "a.exe".into(), label: "A".into() };
        assert!(retryable(&mic));
        assert!(retryable(&out));
        assert!(!retryable(&app));
        assert_eq!(candidates(&mic).len(), 2);
        assert_eq!(candidates(&mic)[1], SourceSpec::Microphone { device_id: None, label: "Headset".into() });
        assert_eq!(candidates(&out), vec![out.clone()]);
        let picked = SourceSpec::SystemOutput { device_id: Some("dac".into()), label: "DAC".into() };
        assert_eq!(candidates(&picked)[1], SourceSpec::SystemOutput { device_id: None, label: "DAC".into() });
        assert_eq!(candidates(&app), vec![app.clone()]);
    }
}

//! Capture thread of one source: `read()` in a loop, health poll about once per second, reopen on loss.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{MixerMsg, Role};
use crate::{AudioPlatform, CaptureSource, PipelineError, Result, SourceHealth, SourceSpec, HEALTH_POLL_INTERVAL};

/// Wait for one block at most this long, so the stop flag is seen quickly.
const READ_TIMEOUT: Duration = Duration::from_millis(20);
/// Report [`MixerMsg::Idle`] after this long without audio while reading.
const IDLE_AFTER: Duration = Duration::from_millis(1_500);
/// Delays between reopen attempts after a device loss (about 3 s in total).
const REOPEN_BACKOFF_MS: [u64; 7] = [0, 50, 100, 200, 400, 800, 1_600];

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

    /// Wait for the thread.
    pub fn join(&mut self) {
        if let Some(handle) = self.join.take() {
            if handle.join().is_err() {
                tracing::error!(role = ?self.role, gen = self.gen, "capture thread panicked");
            }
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
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let name = match role {
        Role::Mic => format!("im-capture-mic-{gen}"),
        Role::Remote => format!("im-capture-remote-{gen}"),
    };
    let join = std::thread::Builder::new().name(name).spawn(move || {
        let mut worker = Worker { platform, source, role, gen, tx, stop: flag, last_end_ns: None };
        worker.run();
    })?;
    Ok(SourceHandle { role, gen, stop, join: Some(join) })
}

struct Worker {
    platform: Arc<dyn AudioPlatform>,
    source: Box<dyn CaptureSource>,
    role: Role,
    gen: u32,
    tx: SyncSender<MixerMsg>,
    stop: Arc<AtomicBool>,
    /// Timestamp of the end of the last delivered block (the source's own position).
    last_end_ns: Option<u64>,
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

    fn run(&mut self) {
        let mut discontinuity = false;
        let mut audio_since_poll = Duration::ZERO;
        let mut last_poll = Instant::now();
        let mut last_data = Instant::now();
        let mut idle_reported = false;
        loop {
            if self.stopping() {
                break;
            }
            match self.source.read(READ_TIMEOUT) {
                Ok(Some(mut block)) => {
                    if discontinuity {
                        block.flags.discontinuity = true;
                        discontinuity = false;
                    }
                    audio_since_poll += block.duration();
                    last_data = Instant::now();
                    idle_reported = false;
                    self.last_end_ns = Some(block.timestamp_ns.saturating_add(u64::try_from(block.duration().as_nanos()).unwrap_or(0)));
                    if !self.send(MixerMsg::Block { role: self.role, gen: self.gen, block }) {
                        break;
                    }
                }
                Ok(None) => {
                    if !idle_reported && last_data.elapsed() >= IDLE_AFTER {
                        idle_reported = true;
                        if !self.send(MixerMsg::Idle { role: self.role, gen: self.gen }) {
                            break;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(role = ?self.role, error = %e, "capture read failed; reopening");
                    match self.reopen() {
                        Ok(()) => {
                            discontinuity = true;
                            audio_since_poll = Duration::ZERO;
                            last_poll = Instant::now();
                            last_data = Instant::now();
                            idle_reported = false;
                            let at_ns = self.position_ns();
                            if !self.send(MixerMsg::Reopened { role: self.role, gen: self.gen, at_ns }) {
                                break;
                            }
                            continue;
                        }
                        Err(reason) => {
                            let at_ns = self.position_ns();
                            self.send(MixerMsg::Lost { role: self.role, gen: self.gen, reason, at_ns });
                            return;
                        }
                    }
                }
            }
            if audio_since_poll >= HEALTH_POLL_INTERVAL || last_poll.elapsed() >= HEALTH_POLL_INTERVAL {
                audio_since_poll = Duration::ZERO;
                last_poll = Instant::now();
                let health = self.source.health();
                match health {
                    SourceHealth::DeviceLost | SourceHealth::Failed(_) => {
                        tracing::warn!(role = ?self.role, health = ?health, "capture source lost; reopening");
                        match self.reopen() {
                            Ok(()) => {
                                discontinuity = true;
                                let at_ns = self.position_ns();
                                if !self.send(MixerMsg::Reopened { role: self.role, gen: self.gen, at_ns }) {
                                    break;
                                }
                            }
                            Err(reason) => {
                                let at_ns = self.position_ns();
                                self.send(MixerMsg::Lost { role: self.role, gen: self.gen, reason, at_ns });
                                return;
                            }
                        }
                    }
                    other => {
                        let at_ns = self.position_ns();
                        if !self.send(MixerMsg::Health { role: self.role, gen: self.gen, health: other, at_ns }) {
                            break;
                        }
                    }
                }
            }
        }
        if let Err(e) = self.source.stop() {
            tracing::warn!(role = ?self.role, error = %e, "capture stop failed");
        }
        self.send(MixerMsg::Ended { role: self.role, gen: self.gen });
    }

    /// Reopen the same spec with backoff; a microphone falls back to the default device at the end.
    fn reopen(&mut self) -> std::result::Result<(), String> {
        let _ = self.source.stop();
        let spec = self.source.spec().clone();
        let mut candidates = vec![spec.clone()];
        if let SourceSpec::Microphone { device_id: Some(_), label } = &spec {
            candidates.push(SourceSpec::Microphone { device_id: None, label: label.clone() });
        }
        let mut last_error = String::from("device unavailable");
        for (round, candidate) in candidates.iter().enumerate() {
            let delays: &[u64] = if round == 0 { &REOPEN_BACKOFF_MS } else { &REOPEN_BACKOFF_MS[..1] };
            for &delay in delays {
                if self.stopping() {
                    return Err("stopped while reopening".into());
                }
                if delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                match self.platform.open(candidate).and_then(|mut s| s.start().map(|()| s)) {
                    Ok(source) => {
                        self.source = source;
                        tracing::info!(role = ?self.role, "capture source reopened");
                        return Ok(());
                    }
                    Err(e) => last_error = describe(&e),
                }
            }
        }
        Err(last_error)
    }
}

fn describe(e: &PipelineError) -> String {
    e.to_string()
}

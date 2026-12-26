//! `CaptureSource` over WASAPI. One worker thread per source owns every COM object of that source (MTA),
//! captures event-driven in shared mode and feeds a bounded channel; `read` receives from it.
//!
//! - Process tree: per-process loopback with include-tree, float32 / 48 kHz / stereo requested with
//!   autoconvert (PCM16 as fallback). The worker also samples the session meters of the target tree and
//!   runs the "plays but capture is silent" detector.
//! - System output: loopback of a render endpoint in its shared-mode mix format; a surround layout is
//!   folded into stereo by its channel mask. Without an endpoint id the worker records the output that
//!   carries the call (see [`crate::output`]: activity class, then audibility from the session meters) and
//!   moves when the call audio moves. The worker reads the endpoint's mute and volume every 100 ms (polling;
//!   no `IAudioEndpointVolumeCallback`, whose notifications would arrive on another thread), compensates the
//!   volume ([`crate::compensation`]), reports both through `conditions()`, and flags "another output plays
//!   while the recorded one is silent" ([`crate::detect::SilentOutputDetector`]) as protected audio.
//! - Microphone: a capture endpoint in its shared-mode mix format (no autoconvert, never exclusive). A
//!   microphone that stops delivering packets without an error is reported as lost, so it is reopened.
//!
//! Capture threads register with MMCSS ("Audio") so a busy PC does not starve them.
//!
//! Failures are explicit: exclusive use of the endpoint, an invalidated device, a changed default
//! device (for `device_id: None`) and any other HRESULT end the stream with an error from `read` and the
//! matching `health()`; a block is never fabricated.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio_pipeline::{
    AudioBlock, BlockFlags, CaptureSource, PipelineError, Result, SourceConditions, SourceHealth, SourceSpec, StreamFormat,
};
use wasapi::{
    AudioCaptureClient, AudioClient, BufferInfo, Device, DeviceEnumerator, Direction, DisconnectReason, EventCallbacks, EventRegistration,
    Handle, Role, SampleType, StreamMode, WasapiError, WaveFormat,
};
use windows::core::w;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{ENDPOINT_HARDWARE_SUPPORT_METER, ENDPOINT_HARDWARE_SUPPORT_MUTE, ENDPOINT_HARDWARE_SUPPORT_VOLUME};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};

use super::clock::qpc_now_ns;
use super::com::MtaGuard;
use super::devices::{endpoint_muted, resolve_endpoint, wasapi_error, wasapi_failure};
use super::process::{process_snapshot, ProcessHandle};
use super::sessions::{render_sessions, Session};
use crate::apps::ProcessTable;
use crate::compensation::{gain_to_db, peak, Compensator, EndpointReading};
use crate::convert::{append_f32, downmix_to_stereo, stereo_downmix_gains, PcmLayout};
use crate::detect::{SilentCaptureDetector, SilentOutputDetector, SESSION_PLAYING_PEAK};
use crate::hresult::{AudioFailure, DisconnectCause};
use crate::output::{
    activity_of_owner, audibility_matters, build_candidates, choose_output, should_move, OutputActivity, OutputCandidate, OutputEndpoint,
    SessionObservation,
};

/// Blocks buffered between the worker and `read` (one WASAPI packet each, ~10 ms): about 2.5 s.
const BLOCK_QUEUE: usize = 256;
/// Requested WASAPI buffer: 200 ms of slack for the worker thread.
const BUFFER_HNS: i64 = 2_000_000;
/// Longest wait for a buffer event before the worker checks commands and timers again. Loopback of a
/// silent endpoint delivers no packets at all, so a timeout is normal, not an error.
const EVENT_WAIT_MS: u32 = 20;
/// A jump of the packet timestamp beyond the expected position by more than this marks a discontinuity
/// (AUDIO-POLICY §3: silence is inserted only for a real gap over 40 ms, never for callback jitter).
const GAP_NS: u64 = 40_000_000;
/// A packet without a valid QPC position gets an estimated timestamp (right after the previous block).
/// When that estimate lags the clock by more than this (e.g. the first packet after loopback silence),
/// it is re-anchored to the clock and marked as a discontinuity.
const ESTIMATE_LAG_NS: u64 = 200_000_000;
/// A started microphone that delivered nothing for this long is treated as lost (shared-mode capture
/// endpoints deliver packets continuously, silence included), so the engine reopens it.
const MIC_STALL_AFTER_PACKETS: Duration = Duration::from_secs(4);
/// The same limit before the first packet: a Bluetooth headset needs a moment to switch to hands-free.
const MIC_STALL_BEFORE_FIRST_PACKET: Duration = Duration::from_secs(10);
/// A loopback without a packet for this long past its expected position is silent: silence is handed
/// out from then on (packets normally arrive every 10 ms).
const FILL_AFTER_NS: u64 = 200_000_000;
/// Silence is handed out only up to this far behind the moment the queue was found empty, so a packet
/// that becomes available later never overlaps it (the mixer would cut the overlap from the real audio):
/// endpoint loopback packets are stamped about one period before they become available, process loopback
/// ones 30-50 ms and more after a pause (D53; it was 50 ms).
const FILL_LAG_NS: u64 = 150_000_000;
/// A longer stretch means the thread did not run at all (system sleep or hibernation): it is not filled,
/// the next block starts a new alignment and the engine decides about the gap (long gaps are cut).
const FILL_MAX_NS: u64 = 5_000_000_000;
/// Longest wait for the worker thread when the source is stopped: a driver call that never returns must
/// not hang the recording; the thread is then left to end on its own.
const STOP_JOIN_WAIT: Duration = Duration::from_secs(2);
/// How often a system-output loopback opened without an endpoint id checks which output carries the call.
const OUTPUT_CHECK: Duration = Duration::from_millis(1_500);
/// Consecutive checks that must agree before that loopback moves to another output.
const OUTPUT_MOVE_CONFIRMATIONS: u8 = 2;
/// How often a source opened on the default device checks whether the default changed.
const DEFAULT_DEVICE_CHECK: Duration = Duration::from_millis(500);
/// Session meter sampling interval (process sources; all outputs' sessions for a system-output source).
const METER_SAMPLE: Duration = Duration::from_millis(50);
/// Detector evaluation window (process sources and the silent-output detector of system-output sources).
const DETECTOR_WINDOW: Duration = Duration::from_millis(250);
/// How often a system-output source reads its endpoint's mute and volume (the brief's "at most every 100 ms";
/// a volume change reaches the compensation within this plus its 20 ms ramp).
const VOLUME_POLL: Duration = Duration::from_millis(100);
/// How often a system-output source opened by id re-reads the sessions of all outputs for the silent-output
/// detector (a source without an id does so at each [`OUTPUT_CHECK`]).
const OUTPUT_SESSIONS_REFRESH: Duration = OUTPUT_CHECK;
/// How long the session meters are read when a system output opens without an id while two or more outputs
/// tie on the most call-like class (audibility then decides the first choice).
const OPEN_LISTEN: Duration = Duration::from_millis(400);
/// Re-enumeration of the target tree's sessions (the app may start playing or spawn children later). A
/// refresh takes a process snapshot (tens of ms), so it is far rarer than the meter sampling.
const SESSION_REFRESH: Duration = Duration::from_secs(3);
/// Longest wait for the worker to activate and initialise the stream.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for the worker to confirm `start`.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// What the worker opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Per-process loopback of `pid` and all its descendants.
    ProcessTree {
        /// Root process id.
        pid: u32,
    },
    /// Loopback of a render endpoint (`None` = default, followed on change).
    SystemOutput {
        /// Endpoint id.
        device_id: Option<String>,
    },
    /// A capture endpoint (`None` = the default of `role`, followed on change).
    Microphone {
        /// Endpoint id.
        device_id: Option<String>,
        /// Which Windows default `device_id: None` names (revision 2, question 20).
        role: Role,
    },
}

impl Plan {
    fn thread_name(&self) -> &'static str {
        match self {
            Plan::ProcessTree { .. } => "capture-win-process",
            Plan::SystemOutput { .. } => "capture-win-loopback",
            Plan::Microphone { .. } => "capture-win-microphone",
        }
    }

    fn context(&self) -> &'static str {
        match self {
            Plan::ProcessTree { .. } => "process loopback",
            Plan::SystemOutput { .. } => "system output loopback",
            Plan::Microphone { .. } => "microphone",
        }
    }
}

/// Terminal condition of a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fatal {
    /// Device gone, format changed, default device changed: reopen the same spec.
    DeviceLost(String),
    /// Another application holds the endpoint exclusively.
    ExclusiveMode,
    /// Anything else (message carries the HRESULT).
    Failed(String),
}

impl Fatal {
    fn from_failure(failure: AudioFailure, context: &str) -> Self {
        match failure {
            AudioFailure::DeviceLost => Fatal::DeviceLost(failure.describe(context)),
            AudioFailure::ExclusiveMode => Fatal::ExclusiveMode,
            other => Fatal::Failed(other.describe(context)),
        }
    }

    fn to_error(&self) -> PipelineError {
        match self {
            Fatal::DeviceLost(_) => PipelineError::DeviceInvalidated,
            Fatal::ExclusiveMode => PipelineError::ExclusiveMode,
            Fatal::Failed(message) => PipelineError::SourceUnavailable(message.clone()),
        }
    }

    fn to_health(&self) -> SourceHealth {
        match self {
            Fatal::DeviceLost(_) => SourceHealth::DeviceLost,
            Fatal::ExclusiveMode => SourceHealth::ExclusiveMode,
            Fatal::Failed(message) => SourceHealth::Failed(message.clone()),
        }
    }
}

/// State the worker publishes for `health()` and `conditions()`.
#[derive(Debug, Default)]
struct Shared {
    fatal: Mutex<Option<Fatal>>,
    protected_audio: AtomicBool,
    /// Mute, volume and compensation of a system-output source; `None` for other sources (the default).
    conditions: Mutex<Option<SourceConditions>>,
}

impl Shared {
    fn fatal(&self) -> Option<Fatal> {
        self.fatal.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set_fatal(&self, fatal: Fatal) {
        *self.fatal.lock().unwrap_or_else(PoisonError::into_inner) = Some(fatal);
    }

    fn conditions(&self) -> Option<SourceConditions> {
        *self.conditions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_conditions(&self, conditions: SourceConditions) {
        *self.conditions.lock().unwrap_or_else(PoisonError::into_inner) = Some(conditions);
    }
}

enum Command {
    Start(SyncSender<Result<()>>),
    Stop,
}

enum Message {
    Block(AudioBlock),
    Fatal(Fatal),
}

/// A WASAPI capture source (see the module docs).
pub(crate) struct WasapiSource {
    spec: SourceSpec,
    format: StreamFormat,
    commands: Option<mpsc::Sender<Command>>,
    blocks: Receiver<Message>,
    worker: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
    target: Option<ProcessHandle>,
    started: bool,
    stopped: bool,
    fatal: Option<Fatal>,
}

impl WasapiSource {
    /// Spawn the worker, activate and initialise the stream on it, and wait until it reports the format.
    /// `target` is the verified root process of a process-tree source (watched by `health`).
    pub(crate) fn open(spec: SourceSpec, plan: Plan, target: Option<ProcessHandle>) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<StreamFormat>>(1);
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (block_tx, block_rx) = mpsc::sync_channel::<Message>(BLOCK_QUEUE);
        let shared = Arc::new(Shared::default());
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name(plan.thread_name().to_string())
            .spawn(move || worker_main(plan, ready_tx, command_rx, block_tx, worker_shared))
            .map_err(PipelineError::Io)?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(format)) => Ok(Self {
                spec,
                format,
                commands: Some(command_tx),
                blocks: block_rx,
                worker: Some(worker),
                shared,
                target,
                started: false,
                stopped: false,
                fatal: None,
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => {
                // The worker is left to finish activation on its own; it exits as soon as it sees that the
                // command channel (dropped here) is closed.
                Err(PipelineError::SourceUnavailable("timed out while opening the audio stream".into()))
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = worker.join();
                Err(PipelineError::SourceUnavailable("the capture thread ended while opening the stream".into()))
            }
        }
    }

    fn worker_finished(&self) -> bool {
        self.worker.as_ref().is_some_and(JoinHandle::is_finished)
    }
}

impl CaptureSource for WasapiSource {
    fn spec(&self) -> &SourceSpec {
        &self.spec
    }

    fn format(&self) -> StreamFormat {
        self.format
    }

    fn start(&mut self) -> Result<()> {
        if self.stopped {
            return Err(PipelineError::InvalidState("the source was stopped; open it again".into()));
        }
        if self.started {
            return Ok(());
        }
        if self.target.as_ref().is_some_and(ProcessHandle::has_exited) {
            return Err(PipelineError::TargetExited);
        }
        let commands = self.commands.as_ref().ok_or_else(|| PipelineError::InvalidState("the source has no capture thread".into()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        commands.send(Command::Start(reply_tx)).map_err(|_| PipelineError::SourceUnavailable("the capture thread has ended".into()))?;
        match reply_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => {
                self.started = true;
                Ok(())
            }
            Ok(Err(error)) => {
                // The worker has ended; `read` and `health` keep reporting the same condition.
                self.fatal = self.shared.fatal();
                Err(error)
            }
            Err(_) => Err(PipelineError::SourceUnavailable("the capture thread did not confirm the start".into())),
        }
    }

    fn read(&mut self, timeout: Duration) -> Result<Option<AudioBlock>> {
        if let Some(fatal) = &self.fatal {
            return Err(fatal.to_error());
        }
        if self.stopped {
            return Err(PipelineError::InvalidState("the source is stopped".into()));
        }
        if !self.started {
            return Err(PipelineError::InvalidState("start the source before reading".into()));
        }
        match self.blocks.recv_timeout(timeout) {
            Ok(Message::Block(block)) => Ok(Some(block)),
            Ok(Message::Fatal(fatal)) => {
                let error = fatal.to_error();
                self.fatal = Some(fatal);
                Err(error)
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                let fatal = self.shared.fatal().unwrap_or_else(|| Fatal::Failed("the capture thread ended unexpectedly".into()));
                let error = fatal.to_error();
                self.fatal = Some(fatal);
                Err(error)
            }
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.stopped = true;
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Command::Stop);
        }
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + STOP_JOIN_WAIT;
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if !worker.is_finished() {
                tracing::error!(
                    "{:?}: the capture thread did not stop within {} s (stuck in the audio driver); left to end on its own",
                    self.spec.kind(),
                    STOP_JOIN_WAIT.as_secs()
                );
            } else if worker.join().is_err() {
                tracing::error!("{:?}: the capture thread panicked", self.spec.kind());
            }
        }
        Ok(())
    }

    fn health(&mut self) -> SourceHealth {
        if self.target.as_ref().is_some_and(ProcessHandle::has_exited) {
            return SourceHealth::TargetExited;
        }
        if let Some(fatal) = self.fatal.clone().or_else(|| self.shared.fatal()) {
            return fatal.to_health();
        }
        if self.started && !self.stopped && self.worker_finished() {
            return SourceHealth::Failed("the capture thread ended unexpectedly".into());
        }
        if self.shared.protected_audio.load(Ordering::Relaxed) {
            return SourceHealth::ProtectedAudioSuspected;
        }
        SourceHealth::Ok
    }

    /// A system-output source reports the recorded output's mute and volume and the compensation applied now
    /// (published by the worker at open and then at least every 100 ms); other sources keep the default.
    fn conditions(&mut self) -> SourceConditions {
        self.shared.conditions().unwrap_or_default()
    }
}

impl Drop for WasapiSource {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

// ---------------------------------------------------------------------------------------------------
// Worker thread
// ---------------------------------------------------------------------------------------------------

fn worker_main(
    plan: Plan,
    ready: SyncSender<Result<StreamFormat>>,
    commands: Receiver<Command>,
    blocks: SyncSender<Message>,
    shared: Arc<Shared>,
) {
    let _com = match MtaGuard::enter() {
        Ok(guard) => guard,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _mmcss = MmcssGuard::enter(plan.context());
    // Every COM object lives inside `run_worker`, so all are released before `_com` leaves the MTA.
    run_worker(&plan, &ready, &commands, &blocks, &shared);
}

/// Registration of the current thread with the Multimedia Class Scheduler ("Audio" task) for as long as
/// the guard lives: the capture thread keeps its time slices when the PC is busy. Without MMCSS (service
/// disabled, some Server editions) the thread simply runs at normal priority.
struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    fn enter(context: &str) -> Self {
        let mut task_index = 0u32;
        // SAFETY: registers the calling thread; the handle is reverted on the same thread in `drop`.
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index) } {
            Ok(handle) => Self(Some(handle)),
            Err(error) => {
                tracing::debug!("{context}: MMCSS registration unavailable: {error}");
                Self(None)
            }
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: the handle came from AvSetMmThreadCharacteristicsW on this thread.
            if let Err(error) = unsafe { AvRevertMmThreadCharacteristics(handle) } {
                tracing::debug!("MMCSS revert failed: {error}");
            }
        }
    }
}

fn run_worker(
    plan: &Plan,
    ready: &SyncSender<Result<StreamFormat>>,
    commands: &Receiver<Command>,
    blocks: &SyncSender<Message>,
    shared: &Shared,
) {
    let mut stream = match Stream::open(plan) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // The conditions are known from the open on (the engine may poll before the start).
    stream.publish_conditions(shared);
    if ready.send(Ok(stream.format())).is_err() {
        return;
    }
    // Opened, not started: the first command decides.
    match commands.recv() {
        Ok(Command::Start(reply)) => match stream.client.start_stream() {
            Ok(()) => {
                let _ = reply.send(Ok(()));
            }
            Err(error) => {
                let fatal = stream.runtime_fatal(&error);
                tracing::warn!("{}: start failed: {fatal:?}", stream.context);
                shared.set_fatal(fatal.clone());
                let _ = reply.send(Err(fatal.to_error()));
                return;
            }
        },
        Ok(Command::Stop) | Err(_) => return,
    }
    if let Err(fatal) = stream.capture_loop(commands, blocks, shared) {
        tracing::warn!("{}: stream ended: {fatal:?}", stream.context);
        shared.set_fatal(fatal.clone());
        let _ = blocks.try_send(Message::Fatal(fatal));
    }
    if let Err(error) = stream.client.stop_stream() {
        tracing::debug!("{}: stop after end of stream: {error}", stream.context);
    }
}

/// An initialised stream and its monitor, owned by the worker thread.
struct Stream {
    context: &'static str,
    client: AudioClient,
    capture: AudioCaptureClient,
    event: Handle,
    layout: PcmLayout,
    monitor: Monitor,
    raw: Vec<u8>,
    /// (left, right) gains that fold a surround output into stereo (system-output loopback with more
    /// than two channels); `None` keeps the channels as delivered.
    downmix: Option<Vec<(f32, f32)>>,
    /// The stall watchdog applies (microphones).
    stall_watch: bool,
    /// Stretches without packets are handed out as silence (loopback: a silent endpoint or application
    /// delivers no packets at all, and without blocks the recording's timeline would stand still).
    fill_silence: bool,
    /// The last block handed out was such silence.
    filling: bool,
    /// The next real packet starts a new alignment (after silence or a skipped suspend).
    resume_discontinuity: bool,
    /// When the last packet arrived.
    last_packet: Option<Instant>,
    last_start_ns: Option<u64>,
    next_expected_ns: Option<u64>,
    pending_discontinuity: bool,
    dropped_blocks: u64,
}

enum Monitor {
    Process(Box<ProcessMonitor>),
    Endpoint(Box<EndpointMonitor>),
}

fn layout_of(format: &WaveFormat) -> Result<PcmLayout> {
    let is_float = match format.get_subformat() {
        Ok(SampleType::Float) => true,
        Ok(SampleType::Int) => false,
        Err(error) => return Err(PipelineError::Format(format!("unsupported capture sub-format: {error}"))),
    };
    PcmLayout::from_wave_fields(
        is_float,
        format.get_bitspersample(),
        format.get_validbitspersample(),
        format.get_nchannels(),
        format.get_samplespersec(),
        format.get_blockalign(),
    )
    .map_err(PipelineError::Format)
}

impl Stream {
    fn open(plan: &Plan) -> Result<Self> {
        let context = plan.context();
        let (client, layout, monitor) = match plan {
            Plan::ProcessTree { pid } => {
                let (client, format) = open_process_client(*pid, context)?;
                let layout = layout_of(&format)?;
                (client, layout, Monitor::Process(Box::new(ProcessMonitor::new(*pid))))
            }
            Plan::SystemOutput { device_id } => open_endpoint_client(Direction::Render, device_id.as_deref(), Role::Console, context)?,
            Plan::Microphone { device_id, role } => open_endpoint_client(Direction::Capture, device_id.as_deref(), *role, context)?,
        };
        let downmix = match (plan, &monitor) {
            (Plan::SystemOutput { .. }, Monitor::Endpoint(endpoint)) if layout.channels > 2 => {
                let mask = endpoint.mix.get_dwchannelmask();
                tracing::info!("{context}: {}-channel output (mask {mask:#x}) folded into stereo", layout.channels);
                Some(stereo_downmix_gains(layout.channels, mask))
            }
            _ => None,
        };
        let event = client.set_get_eventhandle().map_err(|e| wasapi_error(context, &e))?;
        let capture = client.get_audiocaptureclient().map_err(|e| wasapi_error(context, &e))?;
        Ok(Self {
            context,
            client,
            capture,
            event,
            layout,
            monitor,
            raw: Vec::new(),
            downmix,
            stall_watch: matches!(plan, Plan::Microphone { .. }),
            fill_silence: !matches!(plan, Plan::Microphone { .. }),
            filling: false,
            resume_discontinuity: false,
            last_packet: None,
            last_start_ns: None,
            next_expected_ns: None,
            pending_discontinuity: false,
            dropped_blocks: 0,
        })
    }

    /// Channels of the blocks this stream hands out (2 after a surround fold).
    fn out_channels(&self) -> u16 {
        if self.downmix.is_some() {
            2
        } else {
            self.layout.channels
        }
    }

    fn format(&self) -> StreamFormat {
        StreamFormat { sample_rate: self.layout.sample_rate, channels: self.out_channels() }
    }

    fn resolve(&self, failure: AudioFailure) -> AudioFailure {
        match &self.monitor {
            Monitor::Endpoint(monitor) => monitor.resolve(failure),
            Monitor::Process(_) => failure,
        }
    }

    fn runtime_fatal(&self, error: &WasapiError) -> Fatal {
        Fatal::from_failure(self.resolve(wasapi_failure(error)), self.context)
    }

    /// The output watch of a system-output stream (`None` for microphones and process loopback).
    fn output_watch(&mut self) -> Option<&mut OutputWatch> {
        match &mut self.monitor {
            Monitor::Endpoint(monitor) => monitor.output.as_deref_mut(),
            Monitor::Process(_) => None,
        }
    }

    /// Hand the current conditions of a system-output stream to `conditions()`.
    fn publish_conditions(&mut self, shared: &Shared) {
        if let Some(output) = self.output_watch() {
            output.publish(shared);
        }
    }

    fn capture_loop(
        &mut self,
        commands: &Receiver<Command>,
        blocks: &SyncSender<Message>,
        shared: &Shared,
    ) -> std::result::Result<(), Fatal> {
        let started = Instant::now();
        let started_ns = qpc_now_ns();
        loop {
            match commands.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(Command::Start(reply)) => {
                    let _ = reply.send(Ok(()));
                }
                Err(TryRecvError::Empty) => {}
            }
            // A timeout only means "no packet yet".
            let _ = self.event.wait_for_event(EVENT_WAIT_MS);
            // Taken before the queue is emptied: whatever becomes available later is stamped after it.
            let drained_at_ns = qpc_now_ns();
            if !self.drain(blocks)? {
                return Ok(());
            }
            if self.fill_silence && !self.fill(blocks, started_ns, drained_at_ns) {
                return Ok(());
            }
            if self.stall_watch {
                self.check_stall(started, Instant::now())?;
            }
            match &mut self.monitor {
                Monitor::Endpoint(monitor) => monitor.check(shared)?,
                Monitor::Process(monitor) => monitor.tick(shared),
            }
        }
    }

    fn check_stall(&self, started: Instant, now: Instant) -> std::result::Result<(), Fatal> {
        stall_verdict(self.context, self.last_packet, started, now)
    }

    /// Hand out the silent stretch of a loopback without packets (see [`fill_plan`]). `false` when the
    /// receiving side is gone.
    fn fill(&mut self, blocks: &SyncSender<Message>, started_ns: u64, drained_at_ns: u64) -> bool {
        match fill_plan(self.next_expected_ns, started_ns, drained_at_ns, self.filling) {
            Fill::Wait => true,
            Fill::Skip { to } => {
                tracing::info!(
                    "{}: no capture for {} s (system sleep?); the gap is left to the engine",
                    self.context,
                    (to - self.next_expected_ns.unwrap_or(started_ns)) / 1_000_000_000
                );
                self.next_expected_ns = Some(to);
                self.filling = false;
                self.pending_discontinuity = true;
                self.resume_discontinuity = true;
                true
            }
            Fill::Silence { from, until } => {
                let rate = u64::from(self.layout.sample_rate);
                let frames = usize::try_from((until - from) * rate / 1_000_000_000).unwrap_or(0);
                if frames == 0 {
                    return true;
                }
                let duration_ns = frames as u64 * 1_000_000_000 / rate;
                if let Some(output) = self.output_watch() {
                    // Stream time passes for the compensation's ramp as well.
                    output.advance(frames as u64);
                }
                let block = AudioBlock {
                    samples: vec![0.0; frames * usize::from(self.out_channels())],
                    channels: self.out_channels(),
                    sample_rate: self.layout.sample_rate,
                    timestamp_ns: from,
                    flags: BlockFlags { discontinuity: self.pending_discontinuity, silent: true, timestamp_error: false },
                };
                match blocks.try_send(Message::Block(block)) {
                    Ok(()) => self.pending_discontinuity = false,
                    Err(TrySendError::Full(_)) => self.pending_discontinuity = true,
                    Err(TrySendError::Disconnected(_)) => return false,
                }
                self.last_start_ns = Some(from);
                self.next_expected_ns = Some(from + duration_ns);
                self.filling = true;
                self.resume_discontinuity = true;
                true
            }
        }
    }

    /// Read every pending packet. `Ok(false)` when the receiving side is gone.
    fn drain(&mut self, blocks: &SyncSender<Message>) -> std::result::Result<bool, Fatal> {
        loop {
            let frames = match self.capture.get_next_packet_size() {
                Ok(next) => next.unwrap_or(0) as usize,
                Err(error) => return Err(self.runtime_fatal(&error)),
            };
            if frames == 0 {
                return Ok(true);
            }
            let needed = frames * self.layout.block_align;
            if self.raw.len() < needed {
                self.raw.resize(needed.max(self.layout.block_align * 4_096), 0);
            }
            let (got, info) = match self.capture.read_from_device(&mut self.raw) {
                Ok(read) => read,
                Err(error) => return Err(self.runtime_fatal(&error)),
            };
            if got == 0 {
                return Ok(true);
            }
            self.last_packet = Some(Instant::now());
            self.filling = false;
            let block = self.make_block(got as usize, &info);
            if let Monitor::Process(monitor) = &mut self.monitor {
                monitor.observe(&block);
            }
            match blocks.try_send(Message::Block(block)) {
                Ok(()) => self.pending_discontinuity = false,
                Err(TrySendError::Full(_)) => {
                    // Never block the capture thread: drop the packet and mark the gap on the next block.
                    self.pending_discontinuity = true;
                    self.dropped_blocks += 1;
                    if self.dropped_blocks == 1 || self.dropped_blocks.is_multiple_of(500) {
                        tracing::warn!("{}: reader too slow, {} block(s) dropped so far", self.context, self.dropped_blocks);
                    }
                }
                Err(TrySendError::Disconnected(_)) => return Ok(false),
            }
        }
    }

    fn make_block(&mut self, frames: usize, info: &BufferInfo) -> AudioBlock {
        let channels = self.out_channels();
        let sample_rate = self.layout.sample_rate;
        let mut samples = Vec::with_capacity(frames * usize::from(channels));
        // Peak of the device's own channels (before a surround fold), for the compensation's proof.
        let mut raw_peak = 0.0;
        if info.flags.silent {
            // WASAPI says to ignore the data of a silent packet; zeros (not raw 0x00 bytes, which would be
            // -1.0 for unsigned 8-bit PCM) are written instead.
            samples.resize(frames * usize::from(channels), 0.0);
        } else if let Some(gains) = &self.downmix {
            let mut interleaved = Vec::with_capacity(frames * usize::from(self.layout.channels));
            append_f32(&self.layout, &self.raw[..frames * self.layout.block_align], &mut interleaved);
            raw_peak = peak(&interleaved);
            downmix_to_stereo(&interleaved, gains, &mut samples);
        } else {
            append_f32(&self.layout, &self.raw[..frames * self.layout.block_align], &mut samples);
            raw_peak = peak(&samples);
        }
        let context = self.context;
        if let Some(output) = self.output_watch() {
            output.compensate(&mut samples, channels, raw_peak, context);
        }
        let duration_ns = frames as u64 * 1_000_000_000 / u64::from(sample_rate);
        let qpc_valid = !info.flags.timestamp_error && info.timestamp != 0;
        let mut timestamp_error = !qpc_valid;
        let mut discontinuity =
            info.flags.data_discontinuity || self.pending_discontinuity || std::mem::take(&mut self.resume_discontinuity);
        let mut timestamp_ns = if qpc_valid {
            info.timestamp.saturating_mul(100)
        } else {
            let (estimate, reanchored) = estimate_timestamp(self.next_expected_ns, qpc_now_ns().saturating_sub(duration_ns));
            discontinuity |= reanchored;
            estimate
        };
        if let (true, Some(expected)) = (qpc_valid, self.next_expected_ns) {
            if timestamp_ns > expected.saturating_add(GAP_NS) {
                discontinuity = true;
            }
        }
        if let Some(last) = self.last_start_ns {
            if timestamp_ns <= last {
                timestamp_ns = last + 1;
                timestamp_error = true;
            }
        }
        self.last_start_ns = Some(timestamp_ns);
        self.next_expected_ns = Some(timestamp_ns.saturating_add(duration_ns));
        AudioBlock {
            samples,
            channels,
            sample_rate,
            timestamp_ns,
            flags: BlockFlags { discontinuity, silent: info.flags.silent, timestamp_error },
        }
    }
}

/// Microphone watchdog: a capture endpoint that stops delivering packets without any error (a wedged
/// USB, Bluetooth or virtual driver) ends the stream as a lost device, so the engine reopens it.
fn stall_verdict(context: &str, last_packet: Option<Instant>, started: Instant, now: Instant) -> std::result::Result<(), Fatal> {
    let (since, limit) = match last_packet {
        Some(at) => (at, MIC_STALL_AFTER_PACKETS),
        None => (started, MIC_STALL_BEFORE_FIRST_PACKET),
    };
    if now.saturating_duration_since(since) >= limit {
        return Err(Fatal::DeviceLost(format!("{context}: no audio packets for {} s", limit.as_secs())));
    }
    Ok(())
}

/// What a loopback without packets does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fill {
    /// Nothing yet (packets may still come).
    Wait,
    /// Hand out `[from, until)` as silence.
    Silence { from: u64, until: u64 },
    /// The thread did not run for longer than [`FILL_MAX_NS`]: continue from `to` without filling.
    Skip { to: u64 },
}

/// Silence for a loopback whose queue was found empty at `drained_at_ns`: from where the stream is
/// expected to continue (`next_expected_ns`, or the stream start) up to [`FILL_LAG_NS`] before that moment,
/// once nothing came for [`FILL_AFTER_NS`] (while `filling` already, as soon as there is anything to fill).
fn fill_plan(next_expected_ns: Option<u64>, started_ns: u64, drained_at_ns: u64, filling: bool) -> Fill {
    let from = next_expected_ns.unwrap_or(started_ns);
    let threshold = if filling { FILL_LAG_NS } else { FILL_AFTER_NS };
    if drained_at_ns < from.saturating_add(threshold) {
        return Fill::Wait;
    }
    let until = drained_at_ns - FILL_LAG_NS;
    if until <= from {
        return Fill::Wait;
    }
    if until - from > FILL_MAX_NS {
        return Fill::Skip { to: until };
    }
    Fill::Silence { from, until }
}

/// Timestamp of a packet without a valid QPC position: right after the previous block, or `clock` (now
/// minus the block length) for the first block. An estimate that lags `clock` by more than
/// [`ESTIMATE_LAG_NS`] (packets resumed after silence) is re-anchored to `clock`; the flag says so.
fn estimate_timestamp(next_expected_ns: Option<u64>, clock_ns: u64) -> (u64, bool) {
    match next_expected_ns {
        Some(expected) if clock_ns > expected.saturating_add(ESTIMATE_LAG_NS) => (clock_ns, true),
        Some(expected) => (expected, false),
        None => (clock_ns, false),
    }
}

/// Activate per-process loopback (include tree) and initialise it: float32 / 48 kHz / stereo with
/// autoconvert, PCM16 if the float format is refused. `GetMixFormat` does not work on this client.
fn open_process_client(pid: u32, context: &str) -> Result<(AudioClient, WaveFormat)> {
    let candidates =
        [WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None), WaveFormat::new(16, 16, SampleType::Int, 48_000, 2, None)];
    let mut last_error = None;
    for format in candidates {
        // `include_tree = true` is PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE (false would EXCLUDE).
        let mut client = AudioClient::new_application_loopback_client(pid, true).map_err(|e| wasapi_error(context, &e))?;
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: BUFFER_HNS };
        match client.initialize_client(&format, Direction::Capture, mode, None) {
            Ok(()) => return Ok((client, format)),
            Err(error) if wasapi_failure(&error) == AudioFailure::UnsupportedFormat => last_error = Some(error),
            Err(error) => return Err(wasapi_error(context, &error)),
        }
    }
    Err(match last_error {
        Some(error) => wasapi_error(context, &error),
        None => PipelineError::Format(format!("{context}: no capture format was accepted")),
    })
}

fn disconnect_cause(reason: DisconnectReason) -> DisconnectCause {
    match reason {
        DisconnectReason::DeviceRemoval => DisconnectCause::DeviceRemoval,
        DisconnectReason::ServerShutdown => DisconnectCause::ServerShutdown,
        DisconnectReason::FormatChanged => DisconnectCause::FormatChanged,
        DisconnectReason::SessionLogoff => DisconnectCause::SessionLogoff,
        DisconnectReason::SessionDisconnected => DisconnectCause::SessionDisconnected,
        DisconnectReason::ExclusiveModeOverride => DisconnectCause::ExclusiveModeOverride,
        DisconnectReason::Unknown => DisconnectCause::Unknown,
    }
}

/// Open an endpoint in its shared-mode mix format: loopback for a render endpoint, plain capture for a
/// capture endpoint. Without an id a capture endpoint is the default for `role`.
fn open_endpoint_client(
    flow: Direction,
    device_id: Option<&str>,
    role: Role,
    context: &'static str,
) -> Result<(AudioClient, PcmLayout, Monitor)> {
    let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error(context, &e))?;
    let follow = match (flow, device_id) {
        (_, Some(_)) => Follow::Fixed,
        (Direction::Render, None) => Follow::CallOutput { agreeing_checks: 0 },
        (Direction::Capture, None) => Follow::DefaultDevice { role },
    };
    let device = match follow {
        Follow::CallOutput { .. } => pick_call_output(&enumerator, context)?,
        _ => resolve_endpoint(&enumerator, flow, device_id, role)?,
    };
    let opened_id = device.get_id().map_err(|e| wasapi_error(context, &e))?;
    let mut client = device.get_iaudioclient().map_err(|e| wasapi_error(context, &e))?;
    let mix = client.get_mixformat().map_err(|e| wasapi_error(context, &e))?;
    let layout = layout_of(&mix)?;
    let output = (flow == Direction::Render).then(|| {
        let ranks = matches!(follow, Follow::CallOutput { .. });
        Box::new(OutputWatch::new(&device, &enumerator, layout.sample_rate, ranks, context))
    });
    let disconnect = Arc::new(AtomicU8::new(0));
    let monitor = EndpointMonitor {
        context,
        enumerator,
        device,
        device_id: opened_id,
        flow,
        follow,
        mix,
        disconnect,
        events: None,
        last_default_check: Instant::now(),
        output,
    };
    // A render endpoint initialised for capture gets AUDCLNT_STREAMFLAGS_LOOPBACK from wasapi.
    let mode = StreamMode::EventsShared { autoconvert: false, buffer_duration_hns: BUFFER_HNS };
    if let Err(error) = client.initialize_client(&monitor.mix, Direction::Capture, mode, None) {
        return Err(monitor.resolve(wasapi_failure(&error)).into_pipeline_error(context));
    }
    let mut monitor = monitor;
    monitor.events = register_disconnect(&client, &monitor.disconnect);
    Ok((client, layout, Monitor::Endpoint(Box::new(monitor))))
}

/// Listen for `OnSessionDisconnected` on our own session (tells exclusive-mode override apart from a
/// removed device). The callback only stores the reason.
fn register_disconnect(client: &AudioClient, slot: &Arc<AtomicU8>) -> Option<EventRegistration> {
    let control = client.get_audiosessioncontrol().ok()?;
    let mut callbacks = EventCallbacks::new();
    let slot = Arc::clone(slot);
    callbacks.set_disconnected_callback(move |reason| slot.store(disconnect_cause(reason).code(), Ordering::SeqCst));
    match control.register_session_notification(callbacks) {
        Ok(registration) => Some(registration),
        Err(error) => {
            tracing::debug!("session notifications unavailable: {error}");
            None
        }
    }
}

/// Which endpoint an endpoint source keeps following while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// The endpoint named by id; never moves.
    Fixed,
    /// The default device of the flow for `role` (microphone without id): reopen when that default changes.
    DefaultDevice {
        /// The default the person chose: the "Default Device" (console) or the "Default Communication Device".
        role: Role,
    },
    /// The output that carries the call (system output without id, see [`crate::output`]).
    CallOutput {
        /// Consecutive checks that found a better output.
        agreeing_checks: u8,
    },
}

/// Endpoint state kept by the worker of a system-output or microphone source.
struct EndpointMonitor {
    context: &'static str,
    enumerator: DeviceEnumerator,
    device: Device,
    device_id: String,
    flow: Direction,
    follow: Follow,
    mix: WaveFormat,
    disconnect: Arc<AtomicU8>,
    events: Option<EventRegistration>,
    last_default_check: Instant,
    /// Loopback of an output: its mute, volume and compensation, and the meters of all outputs (`None` for a
    /// microphone).
    output: Option<Box<OutputWatch>>,
}

/// An active session of another process on a render endpoint: its owner's class and its peak meter.
struct MeteredSession {
    endpoint_id: String,
    activity: OutputActivity,
    meter: Option<IAudioMeterInformation>,
    /// The meter showed sound (above [`SESSION_PLAYING_PEAK`]) since the window was last taken.
    audible: bool,
}

/// Class of the application that owns the session of `pid`: its root process's executable (`Other` when the
/// process table could not be read).
fn owner_activity(table: Option<&ProcessTable>, pid: u32) -> OutputActivity {
    let Some(table) = table else { return OutputActivity::Other };
    let root = table.find_root(pid);
    match table.get(root).or_else(|| table.get(pid)) {
        Some(entry) => activity_of_owner(&entry.exe_name, entry.package_family.as_deref()),
        None => OutputActivity::Other,
    }
}

/// Active sessions of other processes on every render endpoint, with their meters. With `classify` the owners'
/// root executables give the class (a process snapshot, tens of ms, taken only when something plays); without,
/// every session counts as [`OutputActivity::Other`].
fn metered_sessions(enumerator: &DeviceEnumerator, classify: bool) -> Vec<MeteredSession> {
    let own_pid = std::process::id();
    let sessions: Vec<Session> =
        render_sessions(enumerator, true).into_iter().filter(|s| s.active && s.pid != 0 && s.pid != own_pid).collect();
    let table = if classify && !sessions.is_empty() { process_snapshot(false).ok().map(ProcessTable::new) } else { None };
    sessions
        .into_iter()
        .filter_map(|session| {
            let activity = if classify { owner_activity(table.as_ref(), session.pid) } else { OutputActivity::Other };
            Some(MeteredSession { endpoint_id: session.endpoint_id?, activity, meter: session.meter, audible: false })
        })
        .collect()
}

/// Every active render endpoint with its default roles and its mute.
fn render_endpoints(enumerator: &DeviceEnumerator) -> Vec<OutputEndpoint> {
    let default_id = |role| enumerator.get_default_device_for_role(Direction::Render, role).ok().and_then(|d| d.get_id().ok());
    let console = default_id(Role::Console);
    let communications = default_id(Role::Communications);
    let Ok(collection) = enumerator.get_device_collection(Direction::Render) else { return Vec::new() };
    (&collection)
        .into_iter()
        .flatten()
        .filter_map(|device| {
            let id = device.get_id().ok()?;
            Some(OutputEndpoint {
                is_console_default: console.as_deref() == Some(id.as_str()),
                is_communications_default: communications.as_deref() == Some(id.as_str()),
                muted: endpoint_muted(&device) == Some(true),
                id,
            })
        })
        .collect()
}

/// The sessions of every output and their meters, read every [`METER_SAMPLE`]: which sessions were audible since
/// the window was last taken, and the highest peak on the unmuted outputs other than the recorded one.
struct OutputMeters {
    classify: bool,
    endpoints: Vec<OutputEndpoint>,
    sessions: Vec<MeteredSession>,
    last_refresh: Instant,
    last_sample: Instant,
    other_peak: Option<f32>,
}

impl OutputMeters {
    fn new(enumerator: &DeviceEnumerator, classify: bool) -> Self {
        let now = Instant::now();
        let mut meters =
            Self { classify, endpoints: Vec::new(), sessions: Vec::new(), last_refresh: now, last_sample: now, other_peak: None };
        meters.refresh(enumerator);
        meters
    }

    /// A fresh look at the endpoints and their sessions (audibility starts over).
    fn refresh(&mut self, enumerator: &DeviceEnumerator) {
        self.endpoints = render_endpoints(enumerator);
        self.sessions = metered_sessions(enumerator, self.classify);
        self.last_refresh = Instant::now();
    }

    /// Read every session meter once. The peaks of sessions on unmuted endpoints other than `recorded` count for
    /// the silent-output detector.
    fn sample(&mut self, recorded: Option<&str>) {
        let endpoints = &self.endpoints;
        let mut other_peak = self.other_peak;
        for session in &mut self.sessions {
            let Some(meter) = session.meter.as_ref() else { continue };
            // SAFETY: a read on a meter created on this thread's apartment.
            let Ok(peak) = (unsafe { meter.GetPeakValue() }) else { continue };
            if peak > SESSION_PLAYING_PEAK {
                session.audible = true;
            }
            let elsewhere = recorded.is_some_and(|id| session.endpoint_id != id);
            let muted = endpoints.iter().any(|e| e.id == session.endpoint_id && e.muted);
            if elsewhere && !muted {
                other_peak = Some(other_peak.map_or(peak, |p| p.max(peak)));
            }
        }
        self.other_peak = other_peak;
    }

    /// The highest peak on the other outputs since the previous call.
    fn take_other_peak(&mut self) -> Option<f32> {
        self.other_peak.take()
    }

    /// The candidates as heard since the last refresh.
    fn candidates(&self) -> Vec<OutputCandidate> {
        let observations: Vec<SessionObservation> = self
            .sessions
            .iter()
            .map(|s| SessionObservation { endpoint_id: s.endpoint_id.clone(), activity: s.activity, audible: s.audible })
            .collect();
        build_candidates(&self.endpoints, &observations)
    }

    /// The candidates of a running ranking: the classes from a fresh look at the sessions, the audibility from what
    /// the meters showed since the previous take (by endpoint and class); the next window starts with it.
    fn take_window(&mut self, enumerator: &DeviceEnumerator) -> Vec<OutputCandidate> {
        let heard: HashSet<(String, OutputActivity)> =
            self.sessions.iter().filter(|s| s.audible).map(|s| (s.endpoint_id.clone(), s.activity)).collect();
        self.refresh(enumerator);
        let observations: Vec<SessionObservation> = self
            .sessions
            .iter()
            .map(|s| SessionObservation {
                audible: heard.contains(&(s.endpoint_id.clone(), s.activity)),
                endpoint_id: s.endpoint_id.clone(),
                activity: s.activity,
            })
            .collect();
        build_candidates(&self.endpoints, &observations)
    }
}

/// The candidates a fresh choice sees: every output with the classes of its sessions; their meters are read
/// every [`METER_SAMPLE`] for `listen` when audibility could change the answer ([`audibility_matters`]), or in
/// any case with `always_listen`. Must run in an MTA.
pub(crate) fn sample_candidates(enumerator: &DeviceEnumerator, listen: Duration, always_listen: bool) -> Vec<OutputCandidate> {
    let mut meters = OutputMeters::new(enumerator, true);
    if !always_listen && !audibility_matters(&meters.candidates()) {
        return meters.candidates();
    }
    let started = Instant::now();
    loop {
        meters.sample(None);
        if started.elapsed() + METER_SAMPLE > listen {
            break;
        }
        std::thread::sleep(METER_SAMPLE);
    }
    meters.candidates()
}

/// The render endpoint "Весь звук ПК" records when no id is given: the one that carries the call
/// ([`choose_output`]); the console default when the list cannot be read.
fn pick_call_output(enumerator: &DeviceEnumerator, context: &str) -> Result<Device> {
    let candidates = sample_candidates(enumerator, OPEN_LISTEN, false);
    if let Some(chosen) = choose_output(&candidates).map(|i| &candidates[i]) {
        if !chosen.is_console_default {
            tracing::info!(
                "{context}: recording the output that carries the call ({:?}, audible: {}, communications default: {})",
                chosen.activity,
                chosen.audible,
                chosen.is_communications_default
            );
        }
        if let Ok(device) = resolve_endpoint(enumerator, Direction::Render, Some(&chosen.id), Role::Console) {
            return Ok(device);
        }
    }
    resolve_endpoint(enumerator, Direction::Render, None, Role::Console)
}

/// Loopback of an output endpoint ("Весь звук ПК"): the endpoint's mute and volume, their compensation, the
/// sessions and meters of every output, and the "another output plays, the recorded one is silent" detector.
/// Lives on the worker thread with the stream's other COM objects.
struct OutputWatch {
    /// The recorded endpoint's volume interface; only `Get*` calls (the source never changes a setting, D18).
    volume: Option<IAudioEndpointVolume>,
    last_volume_read: Instant,
    compensator: Compensator,
    meters: OutputMeters,
    /// The ranking of a source without an id takes the meters' windows; otherwise they are refreshed here.
    ranks: bool,
    detector: SilentOutputDetector,
    window_start: Instant,
    window_sum_squares: f64,
    window_samples: u64,
    published: Option<SourceConditions>,
}

impl OutputWatch {
    fn new(device: &Device, enumerator: &DeviceEnumerator, sample_rate: u32, ranks: bool, context: &str) -> Self {
        // SAFETY: activation on an endpoint owned by this thread's apartment; the interface stays on this thread
        // and is released with the watch.
        let volume: Option<IAudioEndpointVolume> = match unsafe { device.as_immdevice().Activate(CLSCTX_ALL, None) } {
            Ok(volume) => Some(volume),
            Err(error) => {
                tracing::warn!("{context}: the output's volume cannot be read ({error}); its loopback is not compensated");
                None
            }
        };
        if let Some(volume) = &volume {
            // SAFETY: a read on the interface activated above.
            match unsafe { volume.QueryHardwareSupport() } {
                Ok(mask) => tracing::info!(
                    "{context}: the output reports hardware support {mask:#x} (volume {}, mute {}, meter {}); the compensation \
                     follows the reported volume either way",
                    mask & ENDPOINT_HARDWARE_SUPPORT_VOLUME != 0,
                    mask & ENDPOINT_HARDWARE_SUPPORT_MUTE != 0,
                    mask & ENDPOINT_HARDWARE_SUPPORT_METER != 0
                ),
                Err(error) => tracing::debug!("{context}: QueryHardwareSupport failed: {error}"),
            }
        }
        let now = Instant::now();
        let mut watch = Self {
            volume,
            last_volume_read: now,
            compensator: Compensator::new(sample_rate),
            meters: OutputMeters::new(enumerator, ranks),
            ranks,
            detector: SilentOutputDetector::new(),
            window_start: now,
            window_sum_squares: 0.0,
            window_samples: 0,
            published: None,
        };
        watch.read_endpoint(context);
        let reading = watch.compensator.reading();
        if reading.muted == Some(true) {
            // Not an error (the user may unmute at any time), but the recording stays silent until then.
            tracing::warn!("{context}: the output device is muted, its loopback is digital silence until it is unmuted");
        }
        tracing::info!(
            "{context}: output volume {:?} dB, compensated by {:.2} dB",
            reading.volume_db,
            gain_to_db(watch.compensator.target())
        );
        watch
    }

    /// Read the recorded endpoint's mute and volume.
    fn read_endpoint(&mut self, context: &str) {
        self.last_volume_read = Instant::now();
        let Some(volume) = &self.volume else { return };
        // SAFETY: reads on an interface activated on this thread.
        let reading = unsafe {
            EndpointReading { muted: volume.GetMute().ok().map(|muted| muted.as_bool()), volume_db: volume.GetMasterVolumeLevel().ok() }
        };
        let before = self.compensator.reading();
        if reading != before && before != EndpointReading::default() {
            tracing::debug!("{context}: output {before:?} -> {reading:?}");
        }
        self.compensator.set_reading(reading);
    }

    /// Compensate one block ([`Compensator::process`]) and add it to the detector's window.
    fn compensate(&mut self, samples: &mut [f32], channels: u16, raw_peak: f32, context: &str) {
        if self.compensator.proof_threshold().is_some_and(|threshold| raw_peak > threshold) {
            // A peak the known volume cannot explain: read the endpoint again first (the volume may just have gone
            // up) before the block counts as proof that the tap sits before the volume.
            self.read_endpoint(context);
        }
        if let Some(factor) = self.compensator.process(samples, usize::from(channels), raw_peak) {
            tracing::info!(
                "{context}: a raw peak of {raw_peak:.4} is more than the output volume (factor {factor:.4}) lets through: \
                 the loopback tap sits before the volume, no compensation for the rest of this stream"
            );
        }
        self.window_sum_squares += samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>();
        self.window_samples += samples.len() as u64;
    }

    /// Stream time without packets (the silence the loopback hands out).
    fn advance(&mut self, frames: u64) {
        self.compensator.advance(frames);
    }

    /// Periodic work: the endpoint reading, the meters, the detector window and the published conditions.
    fn tick(&mut self, now: Instant, enumerator: &DeviceEnumerator, recorded: &str, shared: &Shared, context: &str) {
        if now.saturating_duration_since(self.last_volume_read) >= VOLUME_POLL {
            self.read_endpoint(context);
            self.publish(shared);
        }
        if !self.ranks && now.saturating_duration_since(self.meters.last_refresh) >= OUTPUT_SESSIONS_REFRESH {
            self.meters.refresh(enumerator);
        }
        if now.saturating_duration_since(self.meters.last_sample) >= METER_SAMPLE {
            self.meters.last_sample = now;
            self.meters.sample(Some(recorded));
        }
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed >= DETECTOR_WINDOW {
            let rms = if self.window_samples == 0 { 0.0 } else { (self.window_sum_squares / self.window_samples as f64).sqrt() as f32 };
            let was = self.detector.flagged();
            let flagged = self.detector.update(elapsed, rms, self.meters.take_other_peak());
            if flagged && !was {
                tracing::warn!("{context}: another output plays while the recorded one has been silent for 5 s");
            } else if was && !flagged {
                tracing::info!("{context}: the recorded output has sound again, or the other output fell silent");
            }
            shared.protected_audio.store(flagged, Ordering::Relaxed);
            self.window_start = now;
            self.window_sum_squares = 0.0;
            self.window_samples = 0;
        }
    }

    /// Hand the current conditions to `conditions()` when they changed.
    fn publish(&mut self, shared: &Shared) {
        let conditions = self.compensator.conditions();
        if self.published != Some(conditions) {
            shared.set_conditions(conditions);
            self.published = Some(conditions);
        }
    }
}

impl EndpointMonitor {
    fn disconnect_cause(&self) -> Option<DisconnectCause> {
        DisconnectCause::from_code(self.disconnect.load(Ordering::SeqCst))
    }

    /// Refine a "device lost" failure: the session event (which may arrive a moment after the failing
    /// call) or, failing that, a probe tells exclusive use of the endpoint apart from a vanished device.
    fn resolve(&self, failure: AudioFailure) -> AudioFailure {
        if failure != AudioFailure::DeviceLost {
            return failure;
        }
        for _ in 0..5 {
            let refined = failure.refined_by(self.disconnect_cause());
            if refined != failure {
                return refined;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.endpoint_held_exclusively() {
            AudioFailure::ExclusiveMode
        } else {
            AudioFailure::DeviceLost
        }
    }

    /// Exclusive-mode probe: initialise (never start) a fresh shared client on the same endpoint. Polling, not
    /// events (D57): an event-driven client released without `SetEventHandle` may hold the endpoint for a few
    /// seconds, which would delay the reopen that follows; the share-mode conflict shows the same either way.
    fn endpoint_held_exclusively(&self) -> bool {
        let Ok(mut probe) = self.device.get_iaudioclient() else { return false };
        let mode = StreamMode::PollingShared { autoconvert: false, buffer_duration_hns: BUFFER_HNS };
        match probe.initialize_client(&self.mix, Direction::Capture, mode, None) {
            Ok(()) => false,
            Err(error) => wasapi_failure(&error) == AudioFailure::ExclusiveMode,
        }
    }

    /// Periodic checks while running.
    fn check(&mut self, shared: &Shared) -> std::result::Result<(), Fatal> {
        if let Some(cause) = self.disconnect_cause() {
            // The session is gone: a lost device unless the reason says exclusive-mode override.
            let failure = AudioFailure::DeviceLost.refined_by(Some(cause));
            return Err(Fatal::from_failure(failure, self.context));
        }
        if let Some(output) = self.output.as_deref_mut() {
            output.tick(Instant::now(), &self.enumerator, &self.device_id, shared, self.context);
        }
        match self.follow {
            Follow::Fixed => {}
            Follow::DefaultDevice { role } => {
                if self.last_default_check.elapsed() >= DEFAULT_DEVICE_CHECK {
                    self.last_default_check = Instant::now();
                    let current = self.enumerator.get_default_device_for_role(self.flow, role).ok().and_then(|d| d.get_id().ok());
                    if current.as_deref() != Some(self.device_id.as_str()) {
                        return Err(Fatal::DeviceLost(format!("{}: the default device changed", self.context)));
                    }
                }
            }
            Follow::CallOutput { agreeing_checks } => {
                if self.last_default_check.elapsed() >= OUTPUT_CHECK {
                    self.last_default_check = Instant::now();
                    let agreeing = if self.better_output_exists() { agreeing_checks.saturating_add(1) } else { 0 };
                    if agreeing >= OUTPUT_MOVE_CONFIRMATIONS {
                        return Err(Fatal::DeviceLost(format!("{}: the call audio moved to another output", self.context)));
                    }
                    self.follow = Follow::CallOutput { agreeing_checks: agreeing };
                }
            }
        }
        Ok(())
    }

    /// Another output now carries the call better than the one being recorded ([`should_move`]): the classes
    /// of a fresh look at the sessions, the audibility heard by the meters since the previous check.
    fn better_output_exists(&mut self) -> bool {
        let Some(output) = self.output.as_deref_mut() else { return false };
        let candidates = output.meters.take_window(&self.enumerator);
        let Some(best) = choose_output(&candidates).map(|i| &candidates[i]) else { return false };
        let current = candidates.iter().find(|c| c.id == self.device_id).cloned().unwrap_or(OutputCandidate {
            id: self.device_id.clone(),
            is_console_default: false,
            is_communications_default: false,
            activity: OutputActivity::Silent,
            audible: false,
        });
        let moving = should_move(&current, best);
        if moving {
            tracing::debug!(
                "{}: {:?} (audible: {}) elsewhere beats {:?} (audible: {}) here",
                self.context,
                best.activity,
                best.audible,
                current.activity,
                current.audible
            );
        }
        moving
    }
}

/// Process-source state kept by the worker: the target tree's session meters and the detector.
struct ProcessMonitor {
    root_pid: u32,
    enumerator: Option<DeviceEnumerator>,
    sessions: Vec<Session>,
    last_refresh: Option<Instant>,
    last_meter: Instant,
    window_start: Instant,
    window_sum_squares: f64,
    window_samples: u64,
    window_peak: Option<f32>,
    detector: SilentCaptureDetector,
}

impl ProcessMonitor {
    fn new(root_pid: u32) -> Self {
        let now = Instant::now();
        Self {
            root_pid,
            enumerator: DeviceEnumerator::new().ok(),
            sessions: Vec::new(),
            last_refresh: None,
            last_meter: now,
            window_start: now,
            window_sum_squares: 0.0,
            window_samples: 0,
            window_peak: None,
            detector: SilentCaptureDetector::new(),
        }
    }

    fn observe(&mut self, block: &AudioBlock) {
        self.window_sum_squares += block.samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>();
        self.window_samples += block.samples.len() as u64;
    }

    fn refresh_sessions(&mut self) {
        let Some(enumerator) = self.enumerator.as_ref() else { return };
        // Package families are not needed for the tree walk, and skipping them keeps this refresh cheap.
        let Ok(entries) = process_snapshot(false) else { return };
        let tree: HashSet<u32> = ProcessTable::new(entries).tree(self.root_pid).into_iter().collect();
        self.sessions = render_sessions(enumerator, true).into_iter().filter(|s| tree.contains(&s.pid)).collect();
    }

    fn tick(&mut self, shared: &Shared) {
        let now = Instant::now();
        if self.last_refresh.is_none_or(|at| now.duration_since(at) >= SESSION_REFRESH) {
            self.refresh_sessions();
            self.last_refresh = Some(now);
        }
        if now.duration_since(self.last_meter) >= METER_SAMPLE {
            self.last_meter = now;
            let peak = self.sessions.iter().filter_map(Session::peak).reduce(f32::max);
            if let Some(peak) = peak {
                self.window_peak = Some(self.window_peak.map_or(peak, |w| w.max(peak)));
            }
        }
        let elapsed = now.duration_since(self.window_start);
        if elapsed >= DETECTOR_WINDOW {
            let rms = if self.window_samples == 0 { 0.0 } else { (self.window_sum_squares / self.window_samples as f64).sqrt() as f32 };
            let suspected = self.detector.update(rms, self.window_peak, elapsed);
            shared.protected_audio.store(suspected, Ordering::Relaxed);
            self.window_start = now;
            self.window_sum_squares = 0.0;
            self.window_samples = 0;
            self.window_peak = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_conditions_map_to_errors_and_health() {
        let lost = Fatal::from_failure(AudioFailure::DeviceLost, "read");
        assert!(matches!(lost.to_error(), PipelineError::DeviceInvalidated));
        assert_eq!(lost.to_health(), SourceHealth::DeviceLost);
        let exclusive = Fatal::from_failure(AudioFailure::ExclusiveMode, "read");
        assert!(matches!(exclusive.to_error(), PipelineError::ExclusiveMode));
        assert_eq!(exclusive.to_health(), SourceHealth::ExclusiveMode);
        let other = Fatal::from_failure(AudioFailure::Other(0x8889_0017_u32 as i32), "read");
        match (other.to_error(), other.to_health()) {
            (PipelineError::SourceUnavailable(e), SourceHealth::Failed(h)) => {
                assert!(e.contains("0x88890017") && h.contains("0x88890017"));
            }
            unexpected => panic!("unexpected {unexpected:?}"),
        }
    }

    #[test]
    fn a_microphone_without_packets_is_reported_lost() {
        let t0 = Instant::now();
        // Before the first packet the limit is 10 s (Bluetooth hands-free switch), then 4 s.
        assert!(stall_verdict("microphone", None, t0, t0 + Duration::from_millis(9_900)).is_ok());
        match stall_verdict("microphone", None, t0, t0 + Duration::from_secs(10)) {
            Err(Fatal::DeviceLost(message)) => assert!(message.contains("no audio packets for 10 s"), "{message}"),
            other => panic!("unexpected {other:?}"),
        }
        let last = t0 + Duration::from_secs(5);
        assert!(stall_verdict("microphone", Some(last), t0, last + Duration::from_millis(3_900)).is_ok());
        assert!(matches!(stall_verdict("microphone", Some(last), t0, last + Duration::from_secs(4)), Err(Fatal::DeviceLost(_))));
    }

    #[test]
    fn estimated_timestamps_follow_the_previous_block_until_they_lag_the_clock() {
        // First block: the clock.
        assert_eq!(estimate_timestamp(None, 5_000_000_000), (5_000_000_000, false));
        // Continuous packets: right after the previous block, even if the clock is a little ahead.
        assert_eq!(estimate_timestamp(Some(4_990_000_000), 5_000_000_000), (4_990_000_000, false));
        assert_eq!(estimate_timestamp(Some(4_800_000_000), 5_000_000_000), (4_800_000_000, false));
        // Packets resumed after 3 s of loopback silence: re-anchored to the clock, flagged.
        assert_eq!(estimate_timestamp(Some(2_000_000_000), 5_000_000_000), (5_000_000_000, true));
    }

    #[test]
    fn a_silent_loopback_is_filled_behind_the_clock_and_a_suspend_is_skipped() {
        const MS: u64 = 1_000_000;
        let start = 10_000 * MS;
        // Packets are 10 ms apart, process loopback ones may lag: an empty queue 150 ms after the expected
        // position is still normal.
        assert_eq!(fill_plan(Some(start), 0, start + 150 * MS, false), Fill::Wait);
        // Nothing for 200 ms: silence up to 150 ms before the moment the queue was found empty.
        assert_eq!(fill_plan(Some(start), 0, start + 200 * MS, false), Fill::Silence { from: start, until: start + 50 * MS });
        // Already filling: continue as soon as there is anything to fill.
        let next = start + 50 * MS;
        assert_eq!(fill_plan(Some(next), 0, next + 150 * MS, true), Fill::Wait);
        assert_eq!(fill_plan(Some(next), 0, next + 170 * MS, true), Fill::Silence { from: next, until: next + 20 * MS });
        // Nothing playing since the stream started: the stretch counts from the start.
        assert_eq!(fill_plan(None, start, start + 250 * MS, false), Fill::Silence { from: start, until: start + 100 * MS });
        // The thread did not run for a minute (sleep): no minute of zeros, the engine decides about the gap.
        assert_eq!(fill_plan(Some(start), 0, start + 60_000 * MS, true), Fill::Skip { to: start + 59_850 * MS });
        // Up to 5 s is still filled (a busy PC).
        assert!(matches!(fill_plan(Some(start), 0, start + 5_000 * MS, true), Fill::Silence { .. }));
    }

    #[test]
    fn a_late_process_loopback_packet_never_overlaps_the_filled_silence() {
        // D53: a packet that turns up after the queue was found empty is stamped up to its latency earlier;
        // process loopback reports 30-50 ms and more after a pause. Whatever the fill handed out ends before
        // such a packet, so the mixer never cuts the start of the remote side's speech.
        const MS: u64 = 1_000_000;
        let start = 10_000 * MS;
        for drained in [200, 210, 500, 1_000, 4_000].map(|d| start + d * MS) {
            for filling in [false, true] {
                if let Fill::Silence { until, .. } = fill_plan(Some(start), 0, drained, filling) {
                    for latency_ms in [10, 50, 100, 140] {
                        let stamped = drained - latency_ms * MS;
                        assert!(
                            stamped >= until,
                            "a packet {latency_ms} ms late overlaps the fill (drained at +{} ms)",
                            (drained - start) / MS
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn disconnect_reasons_map_one_to_one() {
        assert_eq!(disconnect_cause(DisconnectReason::ExclusiveModeOverride), DisconnectCause::ExclusiveModeOverride);
        assert_eq!(disconnect_cause(DisconnectReason::DeviceRemoval), DisconnectCause::DeviceRemoval);
        assert_eq!(disconnect_cause(DisconnectReason::FormatChanged), DisconnectCause::FormatChanged);
        assert_eq!(disconnect_cause(DisconnectReason::Unknown), DisconnectCause::Unknown);
    }
}

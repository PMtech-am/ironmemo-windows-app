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

mod analysis;
mod encoder;
pub mod fold;
mod mixer;
mod recover;
mod source;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub use recover::{repair_segment, RepairedSegment};

use crate::impls::opus::LibopusEncoder;
use crate::impls::util::{civil_utc, lock, position_of, samples_to_ms, unix_ms};
use crate::ipc::Phase;
use crate::{
    AppEvent, AudioBlock, AudioPlatform, Bookmark, EngineConfig, EventSink, NewRecording, Outbox, PipelineError, Recorder, RecorderStatus,
    RecordingInfo, RecordingPatch, RecordingState, Result, SourceHealth, SourceKind, SourceSpec, StartRequest, Warning, WarningCode,
    LOW_DISK_STOP_BYTES, LOW_DISK_WARN_BYTES, OUTPUT_CHANNELS, SEGMENT_SECONDS_DEFAULT, SEGMENT_SECONDS_MAX,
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
    /// An API command stamped with the platform clock.
    Command { at_ns: u64, cmd: Command },
}

/// API commands applied by the mixer.
pub(crate) enum Command {
    Pause,
    Resume,
    Mute(bool),
    Stop,
    SwitchRemote { gen: u32, label: String, rate: u32, handle: source::SourceHandle },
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
        let warning = Warning { code, message: message.to_string(), at_ms, active: true };
        let snapshot = {
            let mut s = lock(&self.status);
            if s.warnings.iter().any(|w| w.code == code) {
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
}

impl Session {
    fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::SeqCst)
    }

    fn position(&self, now_ns: u64) -> i64 {
        position_of(now_ns, self.start_ns).max(0)
    }

    /// Recorded position (pauses excluded) of capture position `pos`.
    fn recorded_at(&self, pos: i64) -> u64 {
        let mut paused = 0i64;
        for (a, b) in &self.pauses {
            let end = b.unwrap_or(i64::MAX).min(pos);
            if end > *a {
                paused += end - a;
            }
        }
        u64::try_from(pos - paused).unwrap_or(0)
    }

    fn send(&self, msg: MixerMsg) -> Result<()> {
        self.tx.send(msg).map_err(|_| PipelineError::InvalidState("the recording has already stopped".into()))
    }

    fn join(&mut self) {
        if let Some(handle) = self.mixer.take() {
            if handle.join().is_err() {
                tracing::error!("recording engine thread panicked while finishing");
            }
        }
    }

    fn take_outcome(&self) -> Result<RecordingInfo> {
        lock(&self.shared.outcome).take().unwrap_or_else(|| Err(PipelineError::Storage("the recording engine stopped unexpectedly".into())))
    }
}

/// The recording engine (see the module documentation). Constructor per docs/06.5 §3.
pub struct Engine {
    platform: Arc<dyn AudioPlatform>,
    outbox: SharedOutbox,
    reporter: Arc<Reporter>,
    config: EngineConfig,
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
            session: None,
        })
    }

    /// Effective (normalized) configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// Forget a session whose mixer already finished (auto-stop); returns its outcome.
    fn reap(&mut self) -> Option<Result<RecordingInfo>> {
        if self.session.as_ref().is_some_and(Session::finished) {
            let mut session = self.session.take()?;
            session.join();
            return Some(session.take_outcome());
        }
        None
    }

    fn active(&mut self) -> Result<&mut Session> {
        self.reap();
        self.session.as_mut().ok_or_else(|| PipelineError::InvalidState("no recording is running".into()))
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
        let mic_spec = SourceSpec::Microphone { device_id: request.microphone_id.clone(), label: mic_name.clone() };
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

        let shared = Arc::new(SessionShared {
            recording_id: id.clone(),
            recorded: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            outcome: Mutex::new(None),
        });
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
            let enc = encoder::spawn(encoder::EncoderSetup {
                outbox: Arc::clone(&self.outbox),
                recording_id: id.clone(),
                dir: dir.clone(),
                segment_samples: u64::from(self.config.segment_seconds) * u64::from(crate::PIPELINE_SAMPLE_RATE),
                encoder,
            })?;
            let ana = analysis::spawn(analysis::AnalysisSetup {
                outbox: Arc::clone(&self.outbox),
                reporter: Arc::clone(&self.reporter),
                recording_id: id.clone(),
                store_spans: self.config.vad_enabled,
                silence_watchdog_secs: self.config.silence_watchdog_secs,
            })?;
            let setup = mixer::Setup {
                platform: Arc::clone(&self.platform),
                outbox: Arc::clone(&self.outbox),
                reporter: Arc::clone(&self.reporter),
                shared: Arc::clone(&shared),
                rx,
                config: self.config.clone(),
                recording_id: id.clone(),
                dir: dir.clone(),
                start_ns,
                sources: std::mem::take(&mut spawned),
                mic: request.record_microphone.then(|| mixer::TrackInit {
                    gen: 0,
                    label: mic_name.clone(),
                    rate: mic_rate,
                    lost: mic_lost,
                }),
                remote: mixer::TrackInit { gen: 0, label: label.clone(), rate: remote_rate, lost: false },
                encoder: enc,
                analysis: ana,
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
        self.session = Some(Session { shared, tx, mixer: Some(mixer), start_ns, pauses: Vec::new(), paused: false, remote_gen: 0 });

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
        if self.session.is_some() {
            return Err(PipelineError::InvalidState("a recording is already running".into()));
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
        let handle = source::spawn(Arc::clone(&platform), new, Role::Remote, gen, session.tx.clone(), source::Bluetooth::default())?;
        let at_ns = platform.now_ns();
        let cmd = Command::SwitchRemote { gen, label: source.label().to_string(), rate, handle };
        session.send(MixerMsg::Command { at_ns, cmd })?;
        session.remote_gen = gen;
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
        session.send(MixerMsg::Command { at_ns, cmd: Command::Pause })?;
        session.pauses.push((pos, None));
        session.paused = true;
        let id = session.shared.recording_id.clone();
        lock(&self.outbox).update_recording(&id, &RecordingPatch { state: Some(RecordingState::Paused), ..Default::default() })?;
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
        lock(&self.outbox).update_recording(&id, &RecordingPatch { state: Some(RecordingState::Recording), ..Default::default() })?;
        self.reporter.update(|s| s.phase = Phase::Recording);
        Ok(())
    }

    fn stop(&mut self) -> Result<RecordingInfo> {
        if let Some(outcome) = self.reap() {
            return outcome;
        }
        let Some(mut session) = self.session.take() else {
            return Err(PipelineError::InvalidState("no recording is running".into()));
        };
        self.reporter.update(|s| s.phase = Phase::Stopping);
        let at_ns = self.platform.now_ns();
        // A send failure means the mixer already finished; its outcome is returned below.
        let _ = session.send(MixerMsg::Command { at_ns, cmd: Command::Stop });
        session.join();
        session.take_outcome()
    }

    fn add_bookmark(&mut self, label: Option<String>) -> Result<Bookmark> {
        let at_ns = self.platform.now_ns();
        let session = self.active()?;
        if session.finished() {
            return Err(PipelineError::InvalidState("the recording has already stopped".into()));
        }
        let pos = session.position(at_ns);
        let at_ms = samples_to_ms(session.recorded_at(pos));
        let bookmark = Bookmark { at_ms, label: label.map(|l| l.trim().to_string()).filter(|l| !l.is_empty()), created_at_ms: unix_ms() };
        let id = session.shared.recording_id.clone();
        lock(&self.outbox).add_bookmark(&id, &bookmark)?;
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
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            if !session.finished() {
                let at_ns = self.platform.now_ns();
                let _ = session.send(MixerMsg::Command { at_ns, cmd: Command::Stop });
            }
            session.join();
        }
    }
}

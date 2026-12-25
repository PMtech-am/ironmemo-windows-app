//! Test fakes and helpers (compiled only for `cargo test`). Temporary files go under
//! `<workspace>/target/shell-tests/` and are removed by [`TestDir`]; the real Credential Manager and the real
//! `%LOCALAPPDATA%` are never touched.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audio_pipeline::ipc::{
    AppEvent, AppSource, Bookmark, ExportFormat, ExportResult, IpcError, MicrophoneInfo, Phase, PlatformCapabilities,
    ProcessCaptureSupport, RecorderStatus, RecordingInfo, RecordingState, SourceKind, SourceSpec, StartRequest,
};
use audio_pipeline::{
    AudioBlock, AudioPlatform, BlockFlags, CaptureSource, EngineConfig, EventSink, PipelineError, Recorder, Result as PipelineResult,
    SourceHealth, StreamFormat,
};

use crate::auth::token_store::{MemoryBackend, TokenStore};
use crate::auth::AuthManager;
use crate::credits::CreditsWatch;
use crate::paths::Paths;
use crate::services::{engine_config, Exporter, HistoryStore, RecorderFactory, Services, UploadQueue};
use crate::settings::{default_settings, SettingsStore};
use crate::state::{idle_status, AppState, IndicatorState};
use crate::tray_state::{ReactorHandle, ReactorMsg};
use crate::util::lock;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh folder under `target/shell-tests`, removed on drop.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    /// Create `target/shell-tests/<name>-<pid>-<n>`.
    pub fn new(name: &str) -> Self {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("target")
            .join("shell-tests")
            .join(format!("{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("test folder");
        Self { path }
    }

    /// The folder.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Event sink that keeps every event.
#[derive(Default)]
pub struct CollectingSink {
    events: Mutex<Vec<AppEvent>>,
}

impl CollectingSink {
    /// Events so far.
    pub fn events(&self) -> Vec<AppEvent> {
        lock(&self.events).clone()
    }
}

impl EventSink for CollectingSink {
    fn emit(&self, event: AppEvent) {
        lock(&self.events).push(event);
    }
}

/// A status in `phase` recording "Zoom".
pub fn status(phase: Phase) -> RecorderStatus {
    let mut s = idle_status(240);
    s.phase = phase;
    if phase != Phase::Idle {
        s.recording_id = Some("rec-1".into());
        s.source_label = Some("Zoom".into());
        s.source_kind = Some(SourceKind::ProcessTree);
        s.elapsed_ms = 754_000;
    }
    s
}

/// A consented request to record Zoom.
pub fn start_request() -> StartRequest {
    StartRequest {
        source: SourceSpec::ProcessTree { root_pid: 1234, root_started_at_ms: None, exe_name: "Zoom.exe".into(), label: "Zoom".into() },
        microphone_id: None,
        record_microphone: true,
        consent_confirmed: true,
        notice_copied: false,
        title: None,
    }
}

/// A stored recording.
pub fn recording(id: &str) -> RecordingInfo {
    RecordingInfo {
        id: id.into(),
        title: "Zoom 2026-12-23 15:00".into(),
        created_at_ms: 1_798_056_930_000,
        duration_ms: 2_530_000,
        bytes: 48_000_000,
        speech_ms: Some(1_800_000),
        source_label: "Zoom".into(),
        source_kind: SourceKind::ProcessTree,
        state: RecordingState::SavedLocal,
        remote_id: None,
        last_error: None,
        consent_confirmed: true,
        notice_copied: true,
        segment_count: 85,
        bookmarks: Vec::new(),
    }
}

/// `secs` of a sine at `hz` with peak `level`, mono.
pub fn sine(hz: f32, level: f32, rate: u32, secs: f32) -> Vec<f32> {
    let n = (rate as f32 * secs) as usize;
    (0..n).map(|i| level * (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin()).collect()
}

/// Platform whose every source plays `signal` (stereo, 10 ms blocks at 48 kHz).
pub struct FakePlatform {
    signal: Arc<Vec<f32>>,
    gains: [f32; 2],
    tones: AtomicUsize,
}

impl FakePlatform {
    /// Sources deliver this mono signal on both channels.
    pub fn with_signal(signal: Vec<f32>) -> Self {
        Self { signal: Arc::new(signal), gains: [1.0, 1.0], tones: AtomicUsize::new(0) }
    }

    /// Scale the left and right channel (a microphone pair in opposite phase, an empty channel).
    pub fn with_channel_gains(mut self, gains: [f32; 2]) -> Self {
        self.gains = gains;
        self
    }

    /// Test tones played so far.
    pub fn tones_played(&self) -> usize {
        self.tones.load(Ordering::SeqCst)
    }
}

struct FakeSource {
    spec: SourceSpec,
    signal: Arc<Vec<f32>>,
    gains: [f32; 2],
    pos: usize,
}

impl CaptureSource for FakeSource {
    fn spec(&self) -> &SourceSpec {
        &self.spec
    }

    fn format(&self) -> StreamFormat {
        StreamFormat { sample_rate: 48_000, channels: 2 }
    }

    fn start(&mut self) -> PipelineResult<()> {
        Ok(())
    }

    fn read(&mut self, timeout: Duration) -> PipelineResult<Option<AudioBlock>> {
        if self.pos >= self.signal.len() {
            std::thread::sleep(timeout.min(Duration::from_millis(2)));
            return Ok(None);
        }
        let end = (self.pos + 480).min(self.signal.len());
        let [gl, gr] = self.gains;
        let samples = self.signal[self.pos..end].iter().flat_map(|s| [*s * gl, *s * gr]).collect();
        let timestamp_ns = self.pos as u64 * 1_000_000_000 / 48_000;
        self.pos = end;
        Ok(Some(AudioBlock { samples, channels: 2, sample_rate: 48_000, timestamp_ns, flags: BlockFlags::default() }))
    }

    fn stop(&mut self) -> PipelineResult<()> {
        Ok(())
    }

    fn health(&mut self) -> SourceHealth {
        SourceHealth::Ok
    }
}

impl AudioPlatform for FakePlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities { os_build: 26_300, process_capture: ProcessCaptureSupport::Official, system_output_capture: true }
    }

    fn list_app_sources(&self) -> PipelineResult<Vec<AppSource>> {
        Ok(Vec::new())
    }

    fn list_microphones(&self) -> PipelineResult<Vec<MicrophoneInfo>> {
        Ok(Vec::new())
    }

    fn open(&self, spec: &SourceSpec) -> PipelineResult<Box<dyn CaptureSource>> {
        Ok(Box::new(FakeSource { spec: spec.clone(), signal: self.signal.clone(), gains: self.gains, pos: 0 }))
    }

    fn now_ns(&self) -> u64 {
        0
    }

    fn free_disk_bytes(&self, _path: &Path) -> PipelineResult<u64> {
        Ok(u64::MAX)
    }

    fn set_keep_awake(&self, _active: bool) -> PipelineResult<()> {
        Ok(())
    }

    fn play_test_tone(&self, _frequency_hz: f32, _duration: Duration, _level: f32) -> PipelineResult<()> {
        self.tones.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

type Log = Arc<Mutex<Vec<String>>>;
type Store = Arc<Mutex<Vec<RecordingInfo>>>;

struct FakeRecorder {
    log: Log,
    store: Store,
    status: RecorderStatus,
    current: Option<RecordingInfo>,
    counter: usize,
}

impl FakeRecorder {
    fn new(log: Log, store: Store) -> Self {
        Self { log, store, status: idle_status(240), current: None, counter: 0 }
    }

    fn note(&self, call: &str) {
        lock(&self.log).push(call.to_string());
    }

    fn require(&self, phases: &[Phase]) -> PipelineResult<()> {
        if phases.contains(&self.status.phase) {
            Ok(())
        } else {
            Err(PipelineError::InvalidState(format!("not allowed while {:?}", self.status.phase)))
        }
    }
}

impl Recorder for FakeRecorder {
    fn recover(&mut self) -> PipelineResult<Vec<RecordingInfo>> {
        Ok(Vec::new())
    }

    fn start(&mut self, request: &StartRequest) -> PipelineResult<RecordingInfo> {
        self.require(&[Phase::Idle])?;
        if !request.consent_confirmed {
            return Err(PipelineError::ConsentRequired);
        }
        self.note("start");
        self.counter += 1;
        let mut info = recording(&format!("rec-{}-{}", self.counter, lock(&self.store).len()));
        info.state = RecordingState::Recording;
        info.consent_confirmed = request.consent_confirmed;
        info.notice_copied = request.notice_copied;
        info.source_label = request.source.label().to_string();
        info.title = request.title.clone().unwrap_or_else(|| request.source.label().to_string());
        self.status = RecorderStatus {
            phase: Phase::Recording,
            recording_id: Some(info.id.clone()),
            title: Some(info.title.clone()),
            source_label: Some(info.source_label.clone()),
            source_kind: Some(request.source.kind()),
            microphone_name: request.record_microphone.then(|| "Built-in microphone".to_string()),
            started_at_ms: Some(info.created_at_ms),
            ..idle_status(240)
        };
        self.current = Some(info.clone());
        Ok(info)
    }

    fn switch_source(&mut self, source: &SourceSpec) -> PipelineResult<RecorderStatus> {
        self.require(&[Phase::Recording, Phase::Paused])?;
        self.note("switch");
        self.status.source_label = Some(source.label().to_string());
        self.status.source_kind = Some(source.kind());
        Ok(self.status.clone())
    }

    fn pause(&mut self) -> PipelineResult<()> {
        self.require(&[Phase::Recording])?;
        self.note("pause");
        self.status.phase = Phase::Paused;
        Ok(())
    }

    fn resume(&mut self) -> PipelineResult<()> {
        self.require(&[Phase::Paused])?;
        self.note("resume");
        self.status.phase = Phase::Recording;
        Ok(())
    }

    fn stop(&mut self) -> PipelineResult<RecordingInfo> {
        self.require(&[Phase::Recording, Phase::Paused])?;
        self.note("stop");
        let mut info = self.current.take().ok_or_else(|| PipelineError::InvalidState("no recording".into()))?;
        info.state = RecordingState::SavedLocal;
        lock(&self.store).insert(0, info.clone());
        self.status = idle_status(240);
        Ok(info)
    }

    fn add_bookmark(&mut self, label: Option<String>) -> PipelineResult<Bookmark> {
        self.require(&[Phase::Recording, Phase::Paused])?;
        self.note("bookmark");
        self.status.bookmark_count += 1;
        Ok(Bookmark { at_ms: 1_000, label, created_at_ms: 1 })
    }

    fn set_mic_muted(&mut self, muted: bool) -> PipelineResult<()> {
        self.note("mute");
        self.status.mic_muted = muted;
        Ok(())
    }

    fn status(&self) -> RecorderStatus {
        self.status.clone()
    }
}

struct FakeFactory {
    log: Log,
    store: Store,
    builds: Arc<AtomicUsize>,
}

impl RecorderFactory for FakeFactory {
    fn build(&self, _config: EngineConfig) -> PipelineResult<Box<dyn Recorder>> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeRecorder::new(self.log.clone(), self.store.clone())))
    }
}

struct FakeHistory {
    store: Store,
}

impl HistoryStore for FakeHistory {
    fn list(&self) -> PipelineResult<Vec<RecordingInfo>> {
        Ok(lock(&self.store).clone())
    }

    fn get(&self, id: &str) -> PipelineResult<Option<RecordingInfo>> {
        Ok(lock(&self.store).iter().find(|r| r.id == id).cloned())
    }

    fn rename(&self, id: &str, title: &str) -> PipelineResult<()> {
        let mut store = lock(&self.store);
        let rec = store.iter_mut().find(|r| r.id == id).ok_or_else(|| PipelineError::NotFound(id.to_string()))?;
        rec.title = title.to_string();
        Ok(())
    }

    fn delete(&self, id: &str) -> PipelineResult<()> {
        lock(&self.store).retain(|r| r.id != id);
        Ok(())
    }

    fn recording_dir(&self, id: &str) -> PipelineResult<Option<PathBuf>> {
        Ok(Some(PathBuf::from("recordings").join(id)))
    }

    fn mark_notice_copied(&self, id: &str) -> PipelineResult<()> {
        if let Some(rec) = lock(&self.store).iter_mut().find(|r| r.id == id) {
            rec.notice_copied = true;
        }
        Ok(())
    }
}

struct FakeUploads {
    log: Log,
    store: Store,
}

impl FakeUploads {
    fn set_state(&self, id: &str, state: RecordingState) {
        if let Some(rec) = lock(&self.store).iter_mut().find(|r| r.id == id) {
            rec.state = state;
        }
    }
}

impl UploadQueue for FakeUploads {
    fn enqueue(&self, id: &str) -> PipelineResult<()> {
        lock(&self.log).push(format!("enqueue {id}"));
        self.set_state(id, RecordingState::Queued);
        Ok(())
    }

    fn cancel(&self, id: &str) -> PipelineResult<()> {
        lock(&self.log).push(format!("cancel {id}"));
        self.set_state(id, RecordingState::SavedLocal);
        Ok(())
    }

    fn kick(&self) {
        lock(&self.log).push("kick".into());
    }

    fn set_vad_compaction(&self, enabled: bool) {
        lock(&self.log).push(format!("vad_compaction {enabled}"));
    }

    fn account_change(&self, message: &str, change: &mut dyn FnMut()) {
        lock(&self.log).push(format!("park_all {message}"));
        change();
        lock(&self.log).push(format!("park_all again {message}"));
    }

    fn shutdown(&self) {
        lock(&self.log).push("shutdown".into());
    }
}

struct FakeExporter;

impl Exporter for FakeExporter {
    fn export(&self, id: &str, format: ExportFormat, dir: &Path) -> PipelineResult<ExportResult> {
        Ok(ExportResult {
            recording_id: id.to_string(),
            path: dir.join(format!("{id}.opus")).to_string_lossy().into_owned(),
            bytes: 1,
            format,
        })
    }
}

/// An `AppState` with fakes (or without an engine), its folder and the shared call log.
pub struct Harness {
    /// The state under test.
    pub state: AppState,
    log: Log,
    builds: Arc<AtomicUsize>,
    _reactor: Receiver<ReactorMsg>,
    _dir: TestDir,
}

impl Harness {
    fn new(
        make_services: impl FnOnce(&Paths, &crate::settings::SettingsStore, &Log, &Arc<AtomicUsize>) -> Result<Services, IpcError>,
    ) -> Self {
        let dir = TestDir::new("harness");
        let paths = Paths::new(dir.path().join("data"));
        let settings = SettingsStore::with_value(paths.settings_file(), default_settings(&dir.path().join("recordings")));
        let log: Log = Arc::default();
        let builds = Arc::new(AtomicUsize::new(0));
        let services = make_services(&paths, &settings, &log, &builds);
        let (reactor, rx) = ReactorHandle::channel();
        let state = AppState {
            paths,
            settings,
            services,
            tokens: Arc::new(TokenStore::new(Box::new(MemoryBackend::default()), None)),
            oauth: None,
            auth: AuthManager::new(),
            events: Arc::new(CollectingSink::default()),
            reactor,
            account: Mutex::default(),
            credits: CreditsWatch::default(),
            indicator: IndicatorState::default(),
            hotkeys: Mutex::default(),
            quitting: AtomicBool::new(false),
            auto_upload: Mutex::default(),
        };
        Self { state, log, builds, _reactor: rx, _dir: dir }
    }

    /// A build without the audio engine.
    pub fn without_engine() -> Self {
        Self::new(|_, _, _, _| Err(crate::error::engine_not_linked()))
    }

    /// Fake engine services.
    pub fn with_engine() -> Self {
        Self::new(|paths, settings, log, builds| {
            let store: Store = Arc::default();
            Ok(Services {
                platform: Arc::new(FakePlatform::with_signal(Vec::new())),
                recorder: Mutex::new(Box::new(FakeRecorder::new(log.clone(), store.clone()))),
                recorder_config: Mutex::new(engine_config(paths, &settings.get())),
                factory: Box::new(FakeFactory { log: log.clone(), store: store.clone(), builds: builds.clone() }),
                history: Box::new(FakeHistory { store: store.clone() }),
                uploads: Box::new(FakeUploads { log: log.clone(), store }),
                exporter: Box::new(FakeExporter),
                account: None,
            })
        })
    }

    /// Calls the fakes received, in order.
    pub fn calls(&self) -> Vec<String> {
        lock(&self.log).clone()
    }

    /// Recorders built by the factory.
    pub fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }
}

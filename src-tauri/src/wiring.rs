//! Real engine wiring (cargo feature `integrated`), written against the constructor names agreed in
//! docs/06.5 section 3. The implementations come from the capture and audio leaves; this file is compiled
//! only when the driver switches the feature on at integration.
//!
//! One SQLite connection per component (`SqliteOutbox::open` per user): the engine, the uploader, history,
//! the upload queue and the exporter each get their own. `recover()` runs once here at startup; engines
//! rebuilt later for changed settings skip it. The `vadCompaction` setting goes to the uploader through
//! `UploaderHandle::set_vad_compaction` (at startup and on every change); the uploader applies it when it
//! assembles the upload copy. A changed `apiBaseUrl` takes effect at the next app start. The uploader watches the
//! token store's account generation, and sign-out and sign-in park the waiting uploads (decision D47).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use audio_pipeline::impls::engine::Engine;
use audio_pipeline::impls::export::{export_recording, LocalExportBackend};
use audio_pipeline::impls::ironmemo::IronMemoBackend;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::uploader::{AccountGeneration, Uploader, UploaderHandle};
use audio_pipeline::ipc::{ExportFormat, ExportResult, IpcError};
use audio_pipeline::{
    AccountApi, AudioPlatform, EngineConfig, EventSink, Outbox, Recorder, RecordingInfo, RecordingPatch, RecordingState,
    Result as PipelineResult, UploadBackend,
};
use capture_win::WindowsAudioPlatform;

use crate::services::{engine_config, Exporter, HistoryStore, RecorderFactory, ServiceContext, Services, UploadQueue};
use crate::util::lock;

/// Backend id of the IronMemo API (`UploadBackend::id`).
const IRONMEMO_BACKEND: &str = "ironmemo";

struct EngineFactory {
    platform: Arc<dyn AudioPlatform>,
    events: Arc<dyn EventSink>,
    database: PathBuf,
}

impl RecorderFactory for EngineFactory {
    fn build(&self, config: EngineConfig) -> PipelineResult<Box<dyn Recorder>> {
        let outbox = SqliteOutbox::open(&self.database)?;
        let engine = Engine::new(self.platform.clone(), Box::new(outbox), self.events.clone(), config)?;
        Ok(Box::new(engine))
    }
}

struct OutboxHistory {
    outbox: Mutex<SqliteOutbox>,
}

impl HistoryStore for OutboxHistory {
    fn list(&self) -> PipelineResult<Vec<RecordingInfo>> {
        lock(&self.outbox).list_recordings()
    }

    fn get(&self, id: &str) -> PipelineResult<Option<RecordingInfo>> {
        lock(&self.outbox).get_recording(id)
    }

    fn rename(&self, id: &str, title: &str) -> PipelineResult<()> {
        let patch = RecordingPatch { title: Some(title.to_string()), ..Default::default() };
        lock(&self.outbox).update_recording(id, &patch)
    }

    fn delete(&self, id: &str) -> PipelineResult<()> {
        lock(&self.outbox).delete_recording(id)
    }

    fn recording_dir(&self, id: &str) -> PipelineResult<Option<PathBuf>> {
        let segments = lock(&self.outbox).segments(id)?;
        Ok(segments.first().and_then(|s| s.path.parent().map(Path::to_path_buf)))
    }

    fn mark_notice_copied(&self, id: &str) -> PipelineResult<()> {
        let patch = RecordingPatch { notice_copied: Some(true), ..Default::default() };
        lock(&self.outbox).update_recording(id, &patch)
    }
}

struct UploaderQueue {
    outbox: Mutex<SqliteOutbox>,
    handle: Mutex<Option<UploaderHandle>>,
}

impl UploadQueue for UploaderQueue {
    fn enqueue(&self, id: &str) -> PipelineResult<()> {
        {
            let mut outbox = lock(&self.outbox);
            outbox.enqueue_upload(id, IRONMEMO_BACKEND)?;
            let patch = RecordingPatch { state: Some(RecordingState::Queued), ..Default::default() };
            outbox.update_recording(id, &patch)?;
        }
        self.kick();
        Ok(())
    }

    fn cancel(&self, id: &str) -> PipelineResult<()> {
        if let Some(handle) = lock(&self.handle).as_ref() {
            handle.cancel(id);
        }
        Ok(())
    }

    fn kick(&self) {
        if let Some(handle) = lock(&self.handle).as_ref() {
            handle.kick();
        }
    }

    fn set_vad_compaction(&self, enabled: bool) {
        if let Some(handle) = lock(&self.handle).as_ref() {
            handle.set_vad_compaction(enabled);
        }
    }

    fn account_change(&self, message: &str, change: &mut dyn FnMut()) {
        let guard = lock(&self.handle).as_ref().map(|handle| handle.begin_account_change(message));
        change();
        if let Some(guard) = guard {
            guard.finish();
        }
    }

    fn shutdown(&self) {
        if let Some(handle) = lock(&self.handle).take() {
            handle.shutdown();
        }
    }
}

struct OutboxExporter {
    outbox: Mutex<SqliteOutbox>,
}

impl Exporter for OutboxExporter {
    fn export(&self, id: &str, format: ExportFormat, dir: &Path) -> PipelineResult<ExportResult> {
        let outbox = lock(&self.outbox);
        export_recording(&*outbox, id, format, dir)
    }
}

/// Construct the real services.
pub fn build(ctx: &ServiceContext<'_>) -> Result<Services, IpcError> {
    let platform: Arc<dyn AudioPlatform> = Arc::new(WindowsAudioPlatform::new()?);
    let database = ctx.paths.outbox_file();
    let config = engine_config(ctx.paths, ctx.settings);
    let factory = EngineFactory { platform: platform.clone(), events: ctx.events.clone(), database: database.clone() };
    let mut recorder = factory.build(config.clone())?;
    match recorder.recover() {
        Ok(repaired) if !repaired.is_empty() => tracing::info!(count = repaired.len(), "interrupted recordings repaired"),
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "interrupted recordings could not be repaired"),
    }
    let ironmemo = Arc::new(IronMemoBackend::new(ctx.settings.api_base_url.as_str(), ctx.tokens.clone())?);
    let exports = crate::paths::exports_dir(Path::new(&ctx.settings.recordings_dir));
    let backends: Vec<Arc<dyn UploadBackend>> =
        vec![ironmemo.clone() as Arc<dyn UploadBackend>, Arc::new(LocalExportBackend::new(exports))];
    let tokens = Arc::clone(&ctx.tokens);
    let account: AccountGeneration = Arc::new(move || tokens.generation());
    let handle = Uploader::spawn_watching(Box::new(SqliteOutbox::open(&database)?), backends, ctx.events.clone(), Some(account));
    handle.set_vad_compaction(ctx.settings.vad_compaction);
    Ok(Services {
        platform,
        recorder: Mutex::new(recorder),
        recorder_config: Mutex::new(config),
        factory: Box::new(factory),
        history: Box::new(OutboxHistory { outbox: Mutex::new(SqliteOutbox::open(&database)?) }),
        uploads: Box::new(UploaderQueue { outbox: Mutex::new(SqliteOutbox::open(&database)?), handle: Mutex::new(Some(handle)) }),
        exporter: Box::new(OutboxExporter { outbox: Mutex::new(SqliteOutbox::open(&database)?) }),
        account: Some(ironmemo as Arc<dyn AccountApi>),
    })
}

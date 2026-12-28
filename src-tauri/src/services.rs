//! The engine boundary: everything the shell needs from the audio side, behind traits.
//!
//! Frozen traits from `audio-pipeline` ([`AudioPlatform`], [`Recorder`], [`AccountApi`]) plus small local
//! traits for the concrete pieces the audio leaf writes in parallel: [`HistoryStore`] (outbox rows),
//! [`UploadQueue`] (outbox queue + `UploaderHandle`), [`Exporter`] (`export_recording`) and
//! [`RecorderFactory`] (`Engine::new`, so changed settings apply at the next start). The real implementations
//! are in `wiring.rs` behind the `integrated` cargo feature; without it [`build_services`] reports
//! "audio engine not linked in this build" and every engine-backed command returns that error.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use audio_pipeline::ipc::{ExportFormat, ExportResult, IpcError, Settings};
use audio_pipeline::{
    AccountApi, AudioPlatform, EngineConfig, EventSink, Recorder, RecordingInfo, Result as PipelineResult, MIN_KEEP_SECONDS,
    SILENCE_WATCHDOG_SECS,
};

use crate::auth::token_store::TokenStore;
use crate::paths::Paths;

/// Recording bitrate (decision D19, QUESTIONS.md): the Opus stereo coder keeps the microphone (L) and the meeting
/// (R) apart only from about 64 kbit/s (inter-channel leakage -14.6 dB at 48 kbit/s, about -47 dB at 64 kbit/s).
/// `OPUS_BITRATE_DEFAULT` (48 kbit/s) stays the codec default of the audio crate.
pub const RECORDING_OPUS_BITRATE: u32 = 64_000;

/// `lastError` of the uploads a sign-out parked (decision D47, QUESTIONS.md).
pub const SIGNED_OUT_MESSAGE: &str = "Signed out. Sign in and press Upload to send this recording.";
/// `lastError` of the uploads a sign-in parked: they may have been meant for another account (decision D47).
pub const SIGNED_IN_MESSAGE: &str = "You signed in. Press Upload to send this recording to the account that is signed in now.";

/// Stored recordings (the outbox rows).
pub trait HistoryStore: Send + Sync {
    /// All recordings, newest first.
    fn list(&self) -> PipelineResult<Vec<RecordingInfo>>;
    /// One recording.
    fn get(&self, id: &str) -> PipelineResult<Option<RecordingInfo>>;
    /// Change the title.
    fn rename(&self, id: &str, title: &str) -> PipelineResult<()>;
    /// Delete the rows and the segment files.
    fn delete(&self, id: &str) -> PipelineResult<()>;
    /// Folder holding the recording's segments.
    fn recording_dir(&self, id: &str) -> PipelineResult<Option<PathBuf>>;
    /// The consent notice was copied while this recording was running.
    fn mark_notice_copied(&self, id: &str) -> PipelineResult<()>;
}

/// The upload queue and its worker.
pub trait UploadQueue: Send + Sync {
    /// Queue a recording for the IronMemo backend and wake the worker.
    fn enqueue(&self, id: &str) -> PipelineResult<()>;
    /// Cancel a queued or running upload.
    fn cancel(&self, id: &str) -> PipelineResult<()>;
    /// Explicit user cancel: also asks the server to abort an incomplete multipart upload.
    fn cancel_explicit(&self, id: &str) -> PipelineResult<()> {
        self.cancel(id)
    }
    /// Retry due jobs now ("Повторить сейчас").
    fn kick(&self);
    /// "Compress pauses when uploading": applies to upload copies assembled from now on.
    fn set_vad_compaction(&self, enabled: bool);
    /// Around a sign-in or sign-out (decisions D47, D69): park every server upload with `message`, run `change` (the
    /// credential store write), park again; no upload starts in between, so one queued meanwhile is parked too.
    /// Nothing more is sent for a parked upload until the user presses Upload, and it starts afresh then (D70); local
    /// exports run on.
    fn account_change(&self, message: &str, change: &mut dyn FnMut());
    /// Stop the worker (quit).
    fn shutdown(&self);
}

/// Local export of a recording.
pub trait Exporter: Send + Sync {
    /// Write `.opus` or `.wav` into `dir`.
    fn export(&self, id: &str, format: ExportFormat, dir: &Path) -> PipelineResult<ExportResult>;
}

/// Builds a recorder for a configuration (settings changed while idle).
pub trait RecorderFactory: Send + Sync {
    /// A new recorder; `recover` is not called (it ran once at startup).
    fn build(&self, config: EngineConfig) -> PipelineResult<Box<dyn Recorder>>;
}

/// The engine-side services of a running app.
pub struct Services {
    /// Capture platform (enumeration, self-tests).
    pub platform: Arc<dyn AudioPlatform>,
    /// The recording engine.
    pub recorder: Mutex<Box<dyn Recorder>>,
    /// Configuration the current recorder was built with.
    pub recorder_config: Mutex<EngineConfig>,
    /// Rebuilds the recorder when the configuration changes.
    pub factory: Box<dyn RecorderFactory>,
    /// Stored recordings.
    pub history: Box<dyn HistoryStore>,
    /// Upload queue.
    pub uploads: Box<dyn UploadQueue>,
    /// Local export.
    pub exporter: Box<dyn Exporter>,
    /// Account queries (credits, profile).
    pub account: Option<Arc<dyn AccountApi>>,
}

/// What the wiring needs to construct the services.
pub struct ServiceContext<'a> {
    /// App data folder.
    pub paths: &'a Paths,
    /// Settings at startup.
    pub settings: &'a Settings,
    /// Event sink for the UI and tray.
    pub events: Arc<dyn EventSink>,
    /// Credentials for the IronMemo API and the account generation the uploader watches (decision D47).
    pub tokens: Arc<TokenStore>,
}

/// Engine configuration derived from the settings.
pub fn engine_config(paths: &Paths, settings: &Settings) -> EngineConfig {
    EngineConfig {
        recordings_dir: PathBuf::from(&settings.recordings_dir),
        database_path: paths.outbox_file(),
        segment_seconds: settings.segment_seconds,
        opus_bitrate: RECORDING_OPUS_BITRATE,
        max_duration_minutes: settings.max_duration_minutes,
        silence_watchdog_secs: SILENCE_WATCHDOG_SECS,
        min_keep_seconds: MIN_KEEP_SECONDS,
        vad_enabled: true,
    }
}

/// Settings that act on running services at once (the others apply at the next recording or app start).
pub fn apply_live_settings(services: &Services, before: &Settings, after: &Settings) {
    if after.vad_compaction != before.vad_compaction {
        services.uploads.set_vad_compaction(after.vad_compaction);
    }
}

/// Construct the real services (feature `integrated`).
#[cfg(feature = "integrated")]
pub fn build_services(ctx: &ServiceContext<'_>) -> Result<Services, IpcError> {
    crate::wiring::build(ctx)
}

/// Without the `integrated` feature there is no audio engine in the build.
#[cfg(not(feature = "integrated"))]
pub fn build_services(_ctx: &ServiceContext<'_>) -> Result<Services, IpcError> {
    Err(crate::error::engine_not_linked())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::default_settings;

    #[test]
    fn engine_config_follows_settings() {
        let paths = Paths::new(PathBuf::from(r"D:\Data"));
        let mut settings = default_settings(Path::new(r"D:\Rec"));
        settings.segment_seconds = 45;
        settings.max_duration_minutes = 90;
        let config = engine_config(&paths, &settings);
        assert_eq!(config.recordings_dir, PathBuf::from(r"D:\Rec"));
        assert_eq!(config.database_path, paths.outbox_file());
        assert_eq!(config.segment_seconds, 45);
        assert_eq!(config.max_duration_minutes, 90);
        assert!(config.vad_enabled, "the VAD speech map always runs; compaction only shapes the upload copy");
        assert_eq!(config.opus_bitrate, 64_000, "recordings are encoded at 64 kbit/s (D19)");
    }

    #[test]
    fn pause_compression_reaches_the_uploader_at_once() {
        let harness = crate::test_support::Harness::with_engine();
        let services = harness.state.services().expect("fake engine");
        let before = default_settings(Path::new(r"D:\Rec"));
        let mut after = before.clone();
        apply_live_settings(services, &before, &after);
        assert!(harness.calls().iter().all(|c| !c.starts_with("vad_compaction")), "nothing changed, nothing sent");
        after.vad_compaction = !before.vad_compaction;
        apply_live_settings(services, &before, &after);
        assert_eq!(
            harness.calls().last().map(String::as_str),
            Some(if after.vad_compaction { "vad_compaction true" } else { "vad_compaction false" })
        );
    }

    #[cfg(not(feature = "integrated"))]
    #[test]
    fn without_the_engine_the_services_report_it() {
        use audio_pipeline::ipc::IpcErrorCode;
        let paths = Paths::new(PathBuf::from(r"D:\Data"));
        let settings = default_settings(Path::new(r"D:\Rec"));
        let tokens =
            Arc::new(crate::auth::token_store::TokenStore::new(Box::new(crate::auth::token_store::MemoryBackend::default()), None));
        let events: Arc<dyn EventSink> = Arc::new(crate::test_support::CollectingSink::default());
        let ctx = ServiceContext { paths: &paths, settings: &settings, events, tokens };
        let err = build_services(&ctx).err().expect("no engine in this build");
        assert_eq!(err.code, IpcErrorCode::Unsupported);
        assert_eq!(err.message, crate::error::ENGINE_NOT_LINKED);
    }
}

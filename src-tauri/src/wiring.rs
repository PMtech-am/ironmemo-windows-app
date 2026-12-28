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
use audio_pipeline::impls::uploader::{AccountGeneration, ServerAbortHook, Uploader, UploaderHandle};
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

    fn cancel_explicit(&self, id: &str) -> PipelineResult<()> {
        if let Some(handle) = lock(&self.handle).as_ref() {
            handle.cancel_explicit(id);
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
        // Taken in a statement of its own (D90): the guard of an `if let` scrutinee would hold the handle lock through
        // the whole join, and a kick or cancel from another thread (a tray click, an Upload) would wait for it.
        let handle = lock(&self.handle).take();
        if let Some(handle) = handle {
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

/// The server abort of an explicit Cancel (founder decision B1), fire and forget on a thread of its own: the DELETE
/// never holds the uploader worker, and with it the local cancel, for up to the client's 60 s timeout on a bad network
/// (D140, review of PR #25). Both copies of a session may be aborted; 2xx, 404 and 410 all count as done.
fn server_abort_hook(backend: Arc<IronMemoBackend>) -> ServerAbortHook {
    Arc::new(move |remote_id: &str, upload_id: Option<&str>| {
        let backend = Arc::clone(&backend);
        let (remote_id, upload_id) = (remote_id.to_string(), upload_id.map(str::to_string));
        let spawned = std::thread::Builder::new().name("im-upload-abort".into()).spawn(move || {
            if let Err(err) = backend.abort_upload(&remote_id, upload_id.as_deref()) {
                tracing::warn!(error = %err, "explicit cancel: server abort failed; the local upload is still cancelled");
            }
        });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "explicit cancel: the server abort could not start; the local upload is still cancelled");
        }
    })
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
    handle.set_server_abort(server_abort_hook(Arc::clone(&ironmemo)));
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

/// The real outbox, history and upload queue (the uploader runs) under the shell's commands; recorder, platform and
/// exporter stay fakes.
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use audio_pipeline::impls::opus::LibopusEncoder;
    use audio_pipeline::impls::segment::SegmentWriter;
    use audio_pipeline::impls::uploader::attempt_aborted;
    use audio_pipeline::impls::util::unix_ms;
    use audio_pipeline::ipc::{AppEvent, SourceKind, TrayState};
    use audio_pipeline::{NewRecording, OpusEncoder, SegmentMeta, UploadOutcome, UploadReceipt, UploadRequest, UploadResume};

    use super::*;
    use crate::test_support::{wait_until, Harness, TestDir};

    struct TestCredential;

    impl audio_pipeline::TokenProvider for TestCredential {
        fn access_token(&self) -> PipelineResult<Option<String>> {
            Ok(Some("test-access".into()))
        }
    }

    /// D140: a server that takes the connection and never answers. The hook returns at once, and the DELETE still
    /// reaches the server from the abort thread (before, the cancel waited up to 60 s on a bad network).
    #[test]
    fn the_server_abort_never_holds_the_cancel() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let port = listener.local_addr().expect("address").port();
        let backend = Arc::new(IronMemoBackend::new(&format!("http://127.0.0.1:{port}"), Arc::new(TestCredential)).expect("backend"));
        let hook = server_abort_hook(backend);
        let remote = "0b6f7a52-3c1d-4e8f-9a0b-1c2d3e4f5a6b";
        let session = "7c1e2d3f-4a5b-4c6d-8e7f-9a0b1c2d3e4f";
        let upload_id = format!("mp:{session}#{}", "ab".repeat(32));
        let started = Instant::now();
        hook(remote, Some(&upload_id));
        let returned_after = started.elapsed();
        assert!(returned_after < Duration::from_millis(500), "the hook returned after {returned_after:?}");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("the abort thread never connected: {e}"),
            }
        };
        stream.set_nonblocking(false).expect("blocking read");
        stream.set_read_timeout(Some(Duration::from_secs(20))).expect("read timeout");
        let mut head = [0u8; 1024];
        let n = std::io::Read::read(&mut stream, &mut head).expect("request bytes");
        let request = String::from_utf8_lossy(&head[..n]);
        let line = request.lines().next().unwrap_or_default();
        assert_eq!(line, format!("DELETE /recordings/api/recordings/{remote}/multipart/{session}/abort HTTP/1.1"));
        // Unanswered: dropping the stream ends the thread with a logged error; the local cancel never waited for it.
    }

    #[test]
    fn the_server_abort_hook_sends_nothing_for_a_single_put() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let port = listener.local_addr().expect("address").port();
        let backend = Arc::new(IronMemoBackend::new(&format!("http://127.0.0.1:{port}"), Arc::new(TestCredential)).expect("backend"));
        let hook = server_abort_hook(backend);
        hook("0b6f7a52-3c1d-4e8f-9a0b-1c2d3e4f5a6b", Some("2f9c1d7e-0a3b-4c5d-9e8f-7a6b5c4d3e2f"));
        hook("0b6f7a52-3c1d-4e8f-9a0b-1c2d3e4f5a6b", None);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "a single-PUT session has no abort route: nothing may connect"
        );
    }

    /// A `savedLocal` recording of 2 s in one sealed segment (as the audio crate's upload tests make it).
    fn make_recording(outbox: &mut SqliteOutbox, root: &Path, id: &str) {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).expect("recording folder");
        outbox
            .create_recording(&NewRecording {
                id: id.to_string(),
                created_at_ms: unix_ms(),
                title: format!("Call {id}"),
                source_label: "Zoom".into(),
                source_kind: SourceKind::ProcessTree,
                dir: dir.clone(),
                consent_confirmed: true,
                notice_copied: false,
            })
            .expect("create");
        let meta = SegmentMeta {
            recording_id: id.to_string(),
            index: 0,
            path: dir.join("seg-00000.opus"),
            start_sample: 0,
            duration_samples: 0,
            mic_sample_rate: 48_000,
            remote_sample_rate: 48_000,
            output_sample_rate: 48_000,
            channels: 2,
            bytes: 0,
            sha256_hex: None,
            sealed: false,
        };
        outbox.add_segment(&meta).expect("segment");
        let mut encoder = LibopusEncoder::new(2, 48_000).expect("encoder");
        let mut writer = SegmentWriter::create(&meta, encoder.pre_skip(), &[]).expect("writer");
        let mut packet = Vec::new();
        let frame: Vec<f32> = (0..1_920usize).map(|i| 0.25 * ((i / 2) as f32 * 0.0577).sin()).collect();
        for _ in 0..100 {
            encoder.encode_frame(&frame, &mut packet).expect("encode");
            writer.write_packet(&packet, 960).expect("write");
        }
        while writer.decoded_samples() < writer.duration_samples() + u64::from(encoder.pre_skip()) {
            encoder.encode_frame(&[0.0; 1_920], &mut packet).expect("encode");
            writer.write_packet(&packet, 0).expect("write");
        }
        let (duration, bytes, sha) = writer.seal().expect("seal");
        outbox.seal_segment(id, 0, duration, bytes, &sha).expect("seal row");
        let patch = RecordingPatch { state: Some(RecordingState::SavedLocal), duration_ms: Some(2_000), ..RecordingPatch::default() };
        outbox.update_recording(id, &patch).expect("saved");
    }

    /// A harness whose history and upload queue are the real ones over a fresh outbox holding `ids`, with `backend` as
    /// the IronMemo backend.
    fn harness_with_uploader(dir: &TestDir, backend: Arc<dyn UploadBackend>, ids: &[&str]) -> Harness {
        let db = dir.path().join("outbox.sqlite3");
        let mut outbox = SqliteOutbox::open(&db).expect("outbox");
        for id in ids {
            make_recording(&mut outbox, &dir.path().join("recordings"), id);
        }
        Harness::with_queue(|events| {
            let handle = Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("outbox")), vec![backend], events.clone());
            handle.set_vad_compaction(false);
            let history = OutboxHistory { outbox: Mutex::new(SqliteOutbox::open(&db).expect("outbox")) };
            let uploads = UploaderQueue { outbox: Mutex::new(SqliteOutbox::open(&db).expect("outbox")), handle: Mutex::new(Some(handle)) };
            (Box::new(history), Box::new(uploads))
        })
    }

    /// Stays in its attempt until released, like a request that hangs; notes when the uploader asked it to stop.
    #[derive(Default)]
    struct Hangs {
        entered: AtomicBool,
        saw_stop: AtomicBool,
        released: AtomicBool,
    }

    impl UploadBackend for Hangs {
        fn id(&self) -> &'static str {
            IRONMEMO_BACKEND
        }

        fn upload(&self, _request: &UploadRequest, _progress: &dyn Fn(u64, u64)) -> PipelineResult<UploadOutcome> {
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.released.load(Ordering::SeqCst) && Instant::now() < deadline {
                if attempt_aborted() {
                    self.saw_stop.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(UploadOutcome::RetryLater { after_ms: 0, reason: "Released.".into(), resume: UploadResume::default() })
        }
    }

    #[test]
    fn stopping_the_uploader_never_holds_the_queue_against_kick_and_cancel() {
        // D90 (a): quit joins the upload worker; a tray click or an Upload meanwhile must not wait for that join.
        let dir = TestDir::new("wiring-shutdown");
        let backend = Arc::new(Hangs::default());
        let harness = harness_with_uploader(&dir, backend.clone(), &["rec-a"]);
        let uploads = &harness.state.services().expect("services").uploads;
        uploads.enqueue("rec-a").expect("queued");
        assert!(wait_until(Duration::from_secs(10), || backend.entered.load(Ordering::SeqCst)), "the attempt started");
        let answered = std::thread::scope(|scope| {
            let stopping = scope.spawn(|| uploads.shutdown());
            // The stop request reached the attempt: `shutdown` is inside the join now.
            assert!(wait_until(Duration::from_secs(5), || backend.saw_stop.load(Ordering::SeqCst)), "the attempt was told to stop");
            let (done, finished) = std::sync::mpsc::channel();
            scope.spawn(move || {
                uploads.kick();
                uploads.cancel("rec-a").expect("cancel");
                let _ = done.send(());
            });
            let answered = finished.recv_timeout(Duration::from_secs(2)).is_ok();
            backend.released.store(true, Ordering::SeqCst);
            stopping.join().expect("shutdown thread");
            answered
        });
        assert!(answered, "kick and cancel waited for the upload worker to stop");
    }

    /// Reports half the file sent, then waits until the uploader stops the attempt (D90).
    #[derive(Default)]
    struct Stalls {
        entered: AtomicBool,
        saw_stop: AtomicBool,
    }

    impl UploadBackend for Stalls {
        fn id(&self) -> &'static str {
            IRONMEMO_BACKEND
        }

        fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> PipelineResult<UploadOutcome> {
            progress(request.file_size / 2, request.file_size);
            self.entered.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if attempt_aborted() {
                    self.saw_stop.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(UploadOutcome::RetryLater { after_ms: 0, reason: "Stopped.".into(), resume: UploadResume::default() })
        }
    }

    #[test]
    fn deleting_a_recording_during_its_upload_stops_the_attempt_and_the_tray_leaves_uploading() {
        // LB2: the delete path cancels first, so the attempt stops and the uploader's "Upload cancelled." event ends the
        // tray's (and the window's) "Uploading" although the row is gone.
        let dir = TestDir::new("wiring-delete");
        let backend = Arc::new(Stalls::default());
        let harness = harness_with_uploader(&dir, backend.clone(), &["rec-a"]);
        let services = harness.state.services().expect("services");
        services.uploads.enqueue("rec-a").expect("queued");
        assert!(wait_until(Duration::from_secs(10), || backend.entered.load(Ordering::SeqCst)), "the attempt started");
        assert_eq!(harness.tray_view().state, TrayState::Uploading);

        crate::commands::delete_recording(&harness.state, "rec-a").expect("deleted");
        assert!(wait_until(Duration::from_secs(5), || backend.saw_stop.load(Ordering::SeqCst)), "the attempt was told to stop");
        let ended = || {
            harness.events().iter().any(|e| {
                matches!(e, AppEvent::UploadProgress(p) if p.recording_id == "rec-a"
                    && p.state == RecordingState::SavedLocal
                    && p.message.as_deref() == Some("Upload cancelled."))
            })
        };
        assert!(wait_until(Duration::from_secs(10), ended), "the uploader ended the upload of the deleted recording");
        let view = harness.tray_view();
        assert_eq!(view.state, TrayState::Idle);
        assert_eq!(view.upload_percent, None);
        assert_eq!(view.queued, 0);
        assert_eq!(services.history.get("rec-a").expect("history"), None);
        services.uploads.shutdown();
    }

    /// Asks to come back in a minute the first time, then accepts the file.
    #[derive(Default)]
    struct Later {
        calls: Mutex<Vec<Instant>>,
    }

    impl UploadBackend for Later {
        fn id(&self) -> &'static str {
            IRONMEMO_BACKEND
        }

        fn upload(&self, request: &UploadRequest, _progress: &dyn Fn(u64, u64)) -> PipelineResult<UploadOutcome> {
            let mut calls = lock(&self.calls);
            calls.push(Instant::now());
            if calls.len() == 1 {
                return Ok(UploadOutcome::RetryLater { after_ms: 60_000, reason: "Busy.".into(), resume: UploadResume::default() });
            }
            Ok(UploadOutcome::Uploaded(UploadReceipt {
                backend: IRONMEMO_BACKEND.into(),
                remote_id: "remote-1".into(),
                bytes: request.file_size,
                sha256_hex: request.sha256_hex.clone(),
            }))
        }
    }

    #[test]
    fn upload_on_a_queued_recording_starts_it_at_once() {
        // D104: "Retry now" on a job due a minute ahead starts it within a second.
        let dir = TestDir::new("wiring-retry-now");
        let backend = Arc::new(Later::default());
        let harness = harness_with_uploader(&dir, backend.clone(), &["rec-a"]);
        harness.state.tokens.save_refresh_token("refresh-value").expect("signed in");
        let services = harness.state.services().expect("services");
        let state_of = || services.history.get("rec-a").expect("history").map(|r| r.state);
        crate::commands::upload(&harness.state, "rec-a").expect("queued");
        let waiting = wait_until(Duration::from_secs(10), || lock(&backend.calls).len() == 1 && state_of() == Some(RecordingState::Queued));
        assert!(waiting, "the first attempt asked to come back in a minute: {:?}", state_of());

        let pressed = Instant::now();
        let info = crate::commands::upload(&harness.state, "rec-a").expect("retried");
        assert_eq!(info.state, RecordingState::Queued);
        assert!(wait_until(Duration::from_secs(3), || lock(&backend.calls).len() == 2), "the job waited for its retry time");
        let started = lock(&backend.calls)[1];
        assert!(started.duration_since(pressed) < Duration::from_secs(1), "started {:?} after the press", started.duration_since(pressed));
        assert!(wait_until(Duration::from_secs(10), || state_of() == Some(RecordingState::Uploaded)));
        services.uploads.shutdown();
    }
}

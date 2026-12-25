//! Upload queue and the IronMemo API adapter against a scripted HTTP server on 127.0.0.1 (no other network).

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audio_pipeline::impls::export::LocalExportBackend;
use audio_pipeline::impls::ironmemo::{fingerprint_v1, IronMemoBackend, FINGERPRINT_PART_SIZE};
use audio_pipeline::impls::opus::LibopusEncoder;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::segment::SegmentWriter;
use audio_pipeline::impls::uploader::{
    attempt_aborted, AccountGeneration, UploadJournal, Uploader, UploaderHandle, ACCOUNT_CHANGED_MESSAGE, NO_COMPLETE_AUDIO_MESSAGE,
};
use audio_pipeline::impls::util::{sha256_file, sha256_hex, unix_ms};
use audio_pipeline::ipc::UploadProgress;
use audio_pipeline::{
    AccountApi, AppEvent, CompletedPart, NewRecording, OpusEncoder, Outbox, PipelineError, RecordingPatch, RecordingState, Result,
    SegmentMeta, SourceKind, TokenProvider, UploadBackend, UploadOutcome, UploadRequest, UploadResume, WarningCode,
};
use common::*;
use serde_json::{json, Value};

// ------------------------------------------------------------------------------------------------
// Scripted HTTP/1.1 server (one request per connection, `Connection: close`)
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("JSON request body")
    }

    fn route(&self) -> (String, String) {
        (self.method.clone(), self.path().to_string())
    }
}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn json_answer(status: u16, body: Value) -> Answer {
    Answer { status, headers: vec![("Content-Type".into(), "application/json".into())], body: body.to_string().into_bytes() }
}

fn empty_answer(status: u16, headers: &[(&str, &str)]) -> Answer {
    Answer { status, headers: headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), body: Vec::new() }
}

struct MockServer {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(mut handler: impl FnMut(&Seen, &str) -> Answer + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1");
        listener.set_nonblocking(true).expect("non-blocking listener");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen_in, stop_in, base_in) = (Arc::clone(&seen), Arc::clone(&stop), base.clone());
        let join = thread::spawn(move || {
            while !stop_in.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => serve(stream, &mut handler, &seen_in, &base_in),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        });
        Self { base, seen, stop, join: Some(join) }
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn routes(&self) -> Vec<(String, String)> {
        self.requests().iter().map(Seen::route).collect()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn serve(mut stream: TcpStream, handler: &mut impl FnMut(&Seen, &str) -> Answer, seen: &Mutex<Vec<Seen>>, base: &str) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Some(request) = read_request(&mut stream) else {
        return;
    };
    let answer = handler(&request, base);
    seen.lock().unwrap_or_else(|p| p.into_inner()).push(request);
    let mut head = format!("HTTP/1.1 {} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n", answer.status, answer.body.len());
    for (name, value) in &answer.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&answer.body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn read_request(stream: &mut TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let target = request_line.next()?.to_string();
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let mut body = buf[header_end + 4..].to_vec();
    let length = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
    while body.len() < length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(length);
    Some(Seen { method, target, headers, body })
}

/// Hands out the scripted credentials in order; the last one repeats.
struct Credentials(Mutex<Vec<Option<String>>>);

impl Credentials {
    fn new(values: &[Option<&str>]) -> Arc<Self> {
        Arc::new(Self(Mutex::new(values.iter().map(|v| v.map(str::to_string)).collect())))
    }
}

impl TokenProvider for Credentials {
    fn access_token(&self) -> Result<Option<String>> {
        let mut values = self.0.lock().unwrap_or_else(|p| p.into_inner());
        Ok(if values.len() > 1 { values.remove(0) } else { values.first().cloned().flatten() })
    }
}

fn copy_file(dir: &Path, len: usize) -> (PathBuf, Vec<u8>) {
    let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
    let path = dir.join("upload-copy.opus");
    std::fs::write(&path, &data).expect("write the upload copy");
    (path, data)
}

fn request_for(path: &Path, data: &[u8], resume: UploadResume) -> UploadRequest {
    UploadRequest {
        recording_id: "local-1".into(),
        file: path.to_path_buf(),
        file_size: data.len() as u64,
        sha256_hex: sha256_hex(data),
        content_type: "audio/ogg".into(),
        filename: "Weekly sync.opus".into(),
        duration_ms: 61_000,
        resume,
    }
}

const WORKSPACES: &str = "/workspaces/api/v1/";
const CREATE: &str = "/recordings/api/recordings";
const SESSION: &str = "/recordings/api/recordings/rec-42/upload-sessions";
const FINALIZE: &str = "/recordings/api/recordings/rec-42/upload-sessions/up-7/finalize";
/// Finalize of the second session of the same recording.
const FINALIZE_AGAIN: &str = "/recordings/api/recordings/rec-42/upload-sessions/up-8/finalize";
/// `RecordingDetailView` of the server recording.
const RECORDING: &str = "/recordings/api/recordings/rec-42";
const STORAGE: &str = "/storage/obj-1";
/// The personal workspace of the test account (the list also holds a team space where it is only a viewer).
const WORKSPACE_ID: &str = "0192f1a4-7c3e-7b2a-9d41-5e6f7a8b9c0d";
/// Fingerprint v1 (stapel_recordings.chunked, 10 MiB parts) of `copy_file(_, 300_000)`, computed independently in
/// Python from the server's formula (D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\fingerprint-vectors.py).
const FINGERPRINT_300K: &str = "e684cee8dc8098ed7749e106b157ce242581e3cd17d1bd6024962aadfd5506a1";
/// The same for `copy_file(_, 4_096)`.
const FINGERPRINT_4K: &str = "ec729ed2bf75c7b7586e999e23abe2146735b9bc58627723651c453dfa3afbb0";

/// `POST …/upload-sessions` as the server answers it (201 with `UploadSessionResponse`), handing out `upload_id`.
fn session_answer_for(base: &str, upload_id: &str) -> Answer {
    json_answer(
        201,
        json!({
            "upload_id": upload_id,
            "recording_id": "rec-42",
            "presigned_url": format!("{base}{STORAGE}?X-Amz-Signature=s3cr3t&X-Amz-Expires=900"),
            "storage_key": "recordings/personal/rec-42/audio.opus",
            "expires_at": "2026-12-24T20:15:00Z",
            "max_size_bytes": 17_179_869_184u64
        }),
    )
}

fn session_answer(base: &str) -> Answer {
    session_answer_for(base, "up-7")
}

/// `GET /recordings/api/recordings/<id>` with the given status (`RecordingDetailView`).
fn recording_answer(status: &str) -> Answer {
    json_answer(200, json!({ "id": "rec-42", "status": status, "failure_reason": null }))
}

/// `GET /workspaces/api/v1/` in the shape of stapel-workspaces' `WorkspaceListResponse`.
fn workspaces_answer() -> Answer {
    json_answer(
        200,
        json!({
            "workspaces": [
                { "id": "0192f1a4-0000-7000-8000-000000000001", "name": "Team", "type": "work", "my_role": "viewer" },
                { "id": WORKSPACE_ID, "name": "Personal", "type": "personal", "my_role": "owner" }
            ],
            "is_guest": false,
            "default_workspace_id": "",
            "preferred_workspace_id": "",
            "can_create_workspace": true
        }),
    )
}

/// A stapel error body (`StapelErrorResponse`), as the live server answers.
fn stapel_error(status: u16, key: &str, message: &str, params: Value) -> Answer {
    json_answer(status, json!({ "localizable_error": key, "error": message, "params": params, "error_language": "en" }))
}

fn route(method: &str, path: &str) -> (String, String) {
    (method.to_string(), path.to_string())
}

/// Finalize answer after the 15-minute upload session ran out.
fn session_expired() -> Answer {
    stapel_error(400, "error.400.upload_session_expired", "The upload session expired.", json!({}))
}

/// A fresh upload of `rec-42`: the sessions hand out `up-7`, then `up-8`; `GET` of the recording answers
/// `recording`; finalize of the first session answers `first`, of the second `second`.
fn session_change_server(recording: fn() -> Answer, first: fn() -> Answer, second: fn() -> Answer) -> MockServer {
    let mut sessions = 0u32;
    MockServer::start(move |req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => {
            sessions += 1;
            session_answer_for(base, if sessions == 1 { "up-7" } else { "up-8" })
        }
        ("PUT", STORAGE) => empty_answer(200, &[]),
        ("POST", FINALIZE) => first(),
        ("GET", RECORDING) => recording(),
        ("POST", FINALIZE_AGAIN) => second(),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    })
}

// ------------------------------------------------------------------------------------------------
// IronMemo backend
// ------------------------------------------------------------------------------------------------

#[test]
fn ironmemo_backend_uploads_against_mock_server() {
    let dir = temp_dir("ironmemo-mock");
    let (file, data) = copy_file(dir.path(), 300_000);
    let server = MockServer::start(|req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42", "workspace_id": WORKSPACE_ID, "status": "created" })),
        ("POST", SESSION) => session_answer(base),
        ("PUT", STORAGE) => empty_answer(200, &[("ETag", "\"etag-1\"")]),
        ("POST", FINALIZE) => json_answer(200, json!({ "id": "rec-42", "status": "queued", "file_size_bytes": 300_000 })),
        // EntitlementResponse with the quote fields (asked for a one-hour meeting), in a combination the server's
        // `_quote` produces: 6 of the 10 free minutes left and a wallet that pays for 40 of the 60 credits the hour
        // costs (`covered_by` is "plan" or "credits" only together with `full_length_allowed: true`).
        ("GET", "/recordings/api/entitlement") => json_answer(
            200,
            json!({
                "full_length_allowed": false, "free_cap_seconds": 600, "free_used_seconds": 240, "remaining_seconds": 360,
                "can_skip_payment": false, "reason": "free_plan", "credits_required": 60, "credits_balance": 40,
                "credits_shortfall": 20, "covered_by": "none"
            }),
        ),
        // stapel-auth's UserSerializer (`username` is generated and is not a display name).
        ("GET", "/auth/api/v1/me/") => {
            json_answer(200, json!({ "id": "u-1", "username": "user_550e8400", "email": "tester@example.test", "is_anonymous": false }))
        }
        _ => stapel_error(404, "error.404.not_found", "Requested resource not found", json!({})),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(backend.id(), "ironmemo");
    let request = request_for(&file, &data, UploadResume::default());
    let progress = Mutex::new(Vec::new());
    let outcome =
        backend.upload(&request, &|sent, total| progress.lock().unwrap_or_else(|p| p.into_inner()).push((sent, total))).expect("upload");
    let receipt = match outcome {
        UploadOutcome::Uploaded(receipt) => receipt,
        other => panic!("expected an upload, got {other:?}"),
    };
    assert_eq!((receipt.backend.as_str(), receipt.remote_id.as_str()), ("ironmemo", "rec-42"));
    assert_eq!((receipt.bytes, receipt.sha256_hex.as_str()), (data.len() as u64, request.sha256_hex.as_str()));

    let seen = server.requests();
    assert_eq!(
        server.routes(),
        vec![route("GET", WORKSPACES), route("POST", CREATE), route("POST", SESSION), route("PUT", STORAGE), route("POST", FINALIZE)]
    );
    for req in &seen {
        assert!(req.header("user-agent").is_some_and(|ua| ua.starts_with("IronMemoRecorder/")));
        if req.method == "PUT" {
            assert_eq!(req.header("authorization"), None, "the API credential never goes to storage");
            assert_eq!(req.header("x-ironmemo-client"), None, "storage gets only what the presigned URL needs");
        } else {
            assert_eq!(req.header("authorization"), Some("Bearer test-access"));
            assert!(
                req.header("x-ironmemo-client").is_some_and(|c| c.starts_with("desktop-windows/")),
                "{:?}",
                req.header("x-ironmemo-client")
            );
        }
        let keyed = req.method == "POST" && req.path() == CREATE;
        assert_eq!(req.header("idempotency-key").is_some(), keyed, "only the create carries an Idempotency-Key");
    }
    assert_eq!(seen[1].header("idempotency-key"), Some("ironmemo-desktop-local-1"));
    // RecordingCreateRequest: workspace_id and title are required; source_type, filename, fingerprint,
    // allow_duplicate and diag are the optional fields this client fills.
    let create = seen[1].json();
    assert_eq!(create["workspace_id"], WORKSPACE_ID, "the personal workspace, not the team space where the account is a viewer");
    assert_eq!(create["title"], "Weekly sync");
    assert_eq!(create["source_type"], "other");
    assert_eq!(create["filename"], "Weekly sync.opus");
    assert_eq!(create["fingerprint"], FINGERPRINT_300K, "fingerprint v1, not the plain SHA-256");
    assert_ne!(create["fingerprint"], request.sha256_hex.as_str());
    assert_eq!(create["allow_duplicate"], false);
    assert_eq!(create["diag"]["file"]["size_bytes"], data.len() as u64);
    assert_eq!(create["diag"]["file"]["duration_seconds"], 61.0);
    assert_eq!(create["diag"]["file"]["extension"], "opus");
    assert_eq!(create["diag"]["file"]["mime"], "audio/ogg");
    assert_eq!(create["diag"]["client"]["os"], "windows");
    for gone in ["source", "duration_ms", "file_size_bytes", "content_type"] {
        assert!(create.get(gone).is_none(), "the server has no `{gone}` field on create");
    }
    let session = seen[2].json();
    assert_eq!(session["fingerprint"], FINGERPRINT_300K);
    assert_eq!(session["allow_duplicate"], false);
    assert_eq!(session["filename"], "Weekly sync.opus");
    let put = &seen[3];
    assert_eq!(put.body, data, "storage receives the exact file");
    assert_eq!(put.header("content-type"), Some("audio/ogg"));
    assert_eq!(put.header("content-length"), Some(data.len().to_string().as_str()), "presigned PUTs need a length, not chunks");
    assert_eq!(put.header("transfer-encoding"), None);
    assert!(put.target.contains("X-Amz-Signature=s3cr3t"), "the presigned query arrives untouched");
    assert_eq!(seen[4].json()["file_size_bytes"], data.len() as u64);
    let progress = progress.into_inner().unwrap_or_else(|p| p.into_inner());
    assert_eq!(progress.first(), Some(&(0, data.len() as u64)));
    assert_eq!(progress.last(), Some(&(data.len() as u64, data.len() as u64)));
    assert!(progress.windows(2).all(|w| w[0].0 <= w[1].0), "progress never goes back");

    // A second upload on the same backend reads the workspace list again: between uploads the person may have left
    // the workspace or another account may have signed in.
    let outcome = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("second upload");
    assert!(matches!(outcome, UploadOutcome::Uploaded(_)), "got {outcome:?}");
    assert_eq!(server.routes().iter().filter(|r| r.1 == WORKSPACES).count(), 2, "the workspace list is read at every upload");

    // Account queries against the same API.
    let before = server.requests().len();
    let entitlement = backend.entitlement().expect("entitlement");
    assert_eq!(entitlement.plan, None, "the server names no plan");
    assert_eq!(entitlement.credits_balance, Some(40.0));
    assert_eq!(entitlement.free_cap_seconds, Some(360), "what is left of the free allowance caps the next recording");
    assert_eq!(entitlement.credits_per_minute, Some(1.0), "60 credits quoted for one hour");
    assert_eq!(entitlement.can_record, None, "an hour that is not covered in full can still be recorded");
    let profile = backend.profile().expect("profile");
    assert_eq!(profile.email.as_deref(), Some("tester@example.test"));
    assert_eq!(profile.display_name, None, "a generated username is not shown as a name");
    let account: Vec<Seen> = server.requests().into_iter().skip(before).collect();
    assert_eq!(account.len(), 2);
    assert_eq!(account[0].target, "/recordings/api/entitlement?duration_seconds=3600");
    assert_eq!(account[1].target, "/auth/api/v1/me/");
    assert!(account.iter().all(|r| r.header("authorization") == Some("Bearer test-access")));
}

#[test]
fn ironmemo_backend_maps_402_to_rejected() {
    let dir = temp_dir("ironmemo-402");
    let (file, data) = copy_file(dir.path(), 4_096);
    // Out of credits when the server recording is created.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        _ => json_answer(
            402,
            json!({ "code": "error.402.insufficient_credits", "message": "Not enough credits to process this recording." }),
        ),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let outcome = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("an outcome, not an error");
    assert_eq!(
        outcome,
        UploadOutcome::Rejected {
            code: "error.402.insufficient_credits".into(),
            message: "Not enough credits to process this recording.".into()
        }
    );
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE)], "nothing is sent after the refusal");

    // Payment required when the upload session is requested (the server recording already exists).
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "recording_id": "rec-42" })),
        _ => json_answer(402, json!({ "error": { "code": "error.402.payment_required", "message": "Upgrade your plan." } })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!((code.as_str(), message.as_str()), ("error.402.payment_required", "Upgrade your plan."));
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE), route("POST", SESSION)]);

    // The e-mail wall in the live stapel shape: the server's own code and sentence reach the user.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        _ => stapel_error(403, "error.403.email_required", "Confirm your e-mail to process recordings.", json!({})),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!((code.as_str(), message.as_str()), ("error.403.email_required", "Confirm your e-mail to process recordings."));
        }
        other => panic!("expected a rejection, got {other:?}"),
    }

    // The other permanent statuses are rejections too; a body without a code gets one from the status.
    for status in [413u16, 415, 422] {
        let server = MockServer::start(move |req, _base| match req.path() {
            WORKSPACES => workspaces_answer(),
            _ => json_answer(status, json!({ "message": "refused" })),
        });
        let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
        match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
            UploadOutcome::Rejected { code, message } => assert_eq!((code, message), (format!("error.{status}"), "refused".to_string())),
            other => panic!("HTTP {status}: expected a rejection, got {other:?}"),
        }
    }

    // An account without a workspace it may write to: a clear refusal before any recording is created.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => json_answer(
            200,
            json!({ "workspaces": [{ "id": "w-view", "type": "work", "my_role": "viewer" }], "is_guest": false, "preferred_workspace_id": "w-view" }),
        ),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!(code, "client.no_workspace");
            assert!(message.contains("workspace"), "{message}");
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES)]);
}

#[test]
fn ironmemo_backend_resumes_and_maps_transient_failures() {
    let dir = temp_dir("ironmemo-resume");
    let (file, data) = copy_file(dir.path(), 50_000);
    let sha = sha256_hex(&data);

    // Attempt 1: the session request hits a busy server (503 + Retry-After) after the recording was created.
    // Attempt 2: the recording is looked up first (it still waits for its file), then the file is stored but
    // finalize fails (500). Attempt 3: only finalize is repeated.
    let script = Arc::new(Mutex::new(vec![
        (route("GET", WORKSPACES), 200u16),
        (route("POST", CREATE), 201),
        (route("POST", SESSION), 503),
        (route("GET", RECORDING), 200),
        (route("POST", SESSION), 201),
        (route("PUT", STORAGE), 200),
        (route("POST", FINALIZE), 500),
    ]));
    let script_in = Arc::clone(&script);
    let server = MockServer::start(move |req, base| {
        let mut script = script_in.lock().unwrap_or_else(|p| p.into_inner());
        if script.is_empty() || script[0].0 != req.route() {
            return json_answer(418, json!({ "code": "test.unexpected_request", "message": format!("{} {}", req.method, req.path()) }));
        }
        let (_, status) = script.remove(0);
        match (req.method.as_str(), req.path(), status) {
            (_, _, 503) => Answer { status: 503, headers: vec![("Retry-After".into(), "7".into())], body: b"busy".to_vec() },
            (_, _, 500) => json_answer(500, json!({ "code": "error.500.internal", "message": "try again" })),
            ("GET", WORKSPACES, 200) => workspaces_answer(),
            ("GET", RECORDING, 200) => recording_answer("uploading"),
            ("POST", CREATE, 201) => json_answer(201, json!({ "id": "rec-42" })),
            ("POST", SESSION, 201) => session_answer(base),
            ("PUT", STORAGE, 200) => empty_answer(200, &[("ETag", "\"etag-9\"")]),
            _ => json_answer(418, json!({ "code": "test.unexpected_script_step" })),
        }
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");

    let first = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome");
    let resume = match first {
        UploadOutcome::RetryLater { after_ms, reason, resume } => {
            assert_eq!(after_ms, 7_000, "Retry-After is honoured");
            assert!(reason.contains("503"), "reason: {reason}");
            assert_eq!(resume, UploadResume { remote_recording_id: Some("rec-42".into()), upload_id: None, completed_parts: vec![] });
            resume
        }
        other => panic!("expected a retry, got {other:?}"),
    };

    let second = backend.upload(&request_for(&file, &data, resume), &|_, _| {}).expect("outcome");
    let resume = match second {
        UploadOutcome::RetryLater { after_ms, resume, .. } => {
            assert_eq!(after_ms, 0);
            assert_eq!(resume.remote_recording_id.as_deref(), Some("rec-42"));
            assert_eq!(resume.upload_id.as_deref(), Some("up-7"));
            assert_eq!(resume.completed_parts, vec![CompletedPart { part_number: 1, etag: "\"etag-9\"".into(), sha256_hex: sha.clone() }]);
            resume
        }
        other => panic!("expected a retry, got {other:?}"),
    };
    drop(server);

    // Third attempt against a server that only knows finalize: nothing else may be requested.
    let server = MockServer::start(|req, _base| match req.route() {
        (m, p) if m == "POST" && p == FINALIZE => json_answer(200, json!({ "status": "uploaded" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let progress = Mutex::new(Vec::new());
    let third = backend
        .upload(&request_for(&file, &data, resume.clone()), &|s, t| progress.lock().unwrap_or_else(|p| p.into_inner()).push((s, t)))
        .expect("outcome");
    assert!(matches!(third, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {third:?}");
    assert_eq!(server.routes(), vec![route("POST", FINALIZE)], "no second recording, no second PUT");
    assert_eq!(progress.into_inner().unwrap_or_else(|p| p.into_inner()).last(), Some(&(50_000, 50_000)));
    assert!(script.lock().unwrap_or_else(|p| p.into_inner()).is_empty(), "the first server saw exactly its seven scripted requests");

    // A finalize that reports another file's hash: the recording is finalized with another file, it cannot take
    // this one any more, and a retry would only find it stored and count it as sent. A person decides (D74).
    let server = MockServer::start(|_req, _base| json_answer(200, json!({ "sha256": "00".repeat(32) })));
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, resume.clone()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!(code, "client.finalize_mismatch");
            assert!(message.contains("different file"), "{message}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(server.routes(), vec![route("POST", FINALIZE)], "refused at finalize, nothing sent again");

    // 401: one retry with the refreshed credential, then success.
    let server = MockServer::start(|req, base| match (req.header("authorization"), req.path()) {
        (Some("Bearer stale"), _) => json_answer(401, json!({ "code": "error.401.unauthorized" })),
        (_, WORKSPACES) => workspaces_answer(),
        (_, CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        (_, SESSION) => session_answer(base),
        (_, STORAGE) => empty_answer(200, &[]),
        _ => json_answer(200, json!({})),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("stale"), Some("fresh")])).expect("backend");
    let outcome = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(_)), "got {outcome:?}");
    let auth: Vec<Option<String>> = server.requests().iter().map(|r| r.header("authorization").map(str::to_string)).collect();
    assert_eq!(auth[0].as_deref(), Some("Bearer stale"));
    assert_eq!(auth[1].as_deref(), Some("Bearer fresh"));
    // A 401 that a refreshed credential cannot fix either, and a signed-out user, need sign-in (no request at all when
    // signed out). The same credential handed out again is a retry instead (D88, its own test below).
    let server = MockServer::start(|_req, _base| json_answer(401, json!({})));
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("old"), Some("new")])).expect("backend");
    assert!(matches!(backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}), Err(PipelineError::AuthRequired)));
    let auth: Vec<Option<String>> = server.requests().iter().map(|r| r.header("authorization").map(str::to_string)).collect();
    assert_eq!(auth, vec![Some("Bearer old".to_string()), Some("Bearer new".to_string())]);
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("first"), Some("second")])).expect("backend");
    assert!(matches!(backend.entitlement(), Err(PipelineError::AuthRequired)));
    let signed_out = IronMemoBackend::new(&server.base, Credentials::new(&[None])).expect("backend");
    let before = server.requests().len();
    assert!(matches!(signed_out.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}), Err(PipelineError::AuthRequired)));
    assert_eq!(server.requests().len(), before, "signed out: nothing is sent");

    // Storage refusing an expired address: retry with a new session, keeping the server recording.
    let server = MockServer::start(|req, base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        SESSION => session_answer(base),
        _ => Answer { status: 403, headers: vec![], body: b"<Error><Code>AccessDenied</Code></Error>".to_vec() },
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { resume, .. } => {
            assert_eq!(resume, UploadResume { remote_recording_id: Some("rec-42".into()), upload_id: None, completed_parts: vec![] });
        }
        other => panic!("expected a retry, got {other:?}"),
    }

    // An unencrypted storage address on another host is refused before anything is sent there.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        _ => json_answer(200, json!({ "presigned_url": "http://storage.example.test/obj?sig=1", "upload_id": "up-7" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, .. } => assert_eq!(code, "client.insecure_upload_url"),
        other => panic!("expected a rejection, got {other:?}"),
    }

    // Nobody listening: a network error to retry later.
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = closed.local_addr().expect("address");
    drop(closed);
    let backend = IronMemoBackend::new(&format!("http://{address}"), Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { reason, resume, .. } => {
            assert!(reason.starts_with("Network error"), "reason: {reason}");
            assert_eq!(resume, UploadResume::default());
        }
        other => panic!("expected a retry, got {other:?}"),
    }
}

#[test]
fn fingerprint_v1_matches_the_server_formula() {
    // Vectors computed in Python from stapel_recordings.chunked (fingerprint-vectors.py), on the copy_file pattern.
    let dir = temp_dir("ironmemo-fingerprint");
    for (len, part, expected) in [
        (300_000usize, FINGERPRINT_PART_SIZE, FINGERPRINT_300K),
        (50_000, 16_384, "b5bf7f6ee1aabad611ad7fd80267e5596920333da6e83233b8e6cfe7e726c3c5"),
        (32_768, 16_384, "07718b6d7e3b4531fbe60f1662e4729d7edee6231da73876311cb1be0b4b520e"),
        (0, FINGERPRINT_PART_SIZE, "6c60859ec8821da25d4b8361b17646c14a53f9621ea4b8bcb83e1f7440cda76a"),
        (4_096, FINGERPRINT_PART_SIZE, FINGERPRINT_4K),
    ] {
        let (path, data) = copy_file(dir.path(), len);
        assert_eq!(fingerprint_v1(&path, data.len() as u64, part).expect("fingerprint"), expected, "{len} bytes, {part}-byte parts");
    }
    let (path, _) = copy_file(dir.path(), 1_000);
    assert!(fingerprint_v1(&path, 2_000, 512).is_err(), "a file shorter than its recorded size is an error");
    assert!(fingerprint_v1(&path, 1_000, 0).is_err());
}

#[test]
fn ironmemo_backend_links_files_the_server_already_holds() {
    let dir = temp_dir("ironmemo-duplicates");
    let (file, data) = copy_file(dir.path(), 300_000);
    let request = request_for(&file, &data, UploadResume::default());
    let uploaded_as = |outcome: UploadOutcome| match outcome {
        UploadOutcome::Uploaded(receipt) => {
            assert_eq!((receipt.backend.as_str(), receipt.bytes), ("ironmemo", data.len() as u64));
            receipt.remote_id
        }
        other => panic!("expected an upload, got {other:?}"),
    };

    // The owner already holds the file: refused at create, nothing is created or sent.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => stapel_error(
            409,
            "error.409.recording_upload_duplicate",
            "You already uploaded this file.",
            json!({ "recording_id": "rec-old" }),
        ),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-old");
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE)]);

    // The same refusal at the upload session (the server discards the empty recording itself).
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42", "status": "created" })),
        SESSION => stapel_error(
            409,
            "error.409.recording_upload_duplicate",
            "You already uploaded this file.",
            json!({ "recording_id": "rec-old" }),
        ),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-old");
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE), route("POST", SESSION)], "no PUT");

    // A retried create returns (200) the recording an earlier try made, and that one already has its file.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(200, json!({ "id": "rec-earlier", "status": "transcribing" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-earlier");
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE)], "the file is not sent a second time");

    // A returned recording that still waits for its file takes it (status `created`).
    let server = MockServer::start(|req, base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(200, json!({ "id": "rec-42", "status": "created" })),
        SESSION => session_answer(base),
        STORAGE => empty_answer(200, &[]),
        FINALIZE => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-42");
    assert_eq!(server.routes().len(), 5);

    // A returned recording that failed (its upload was abandoned) is replaced by a create under a derived key, so a
    // lost answer to the replacement leaves no orphan behind either.
    let creates = Arc::new(Mutex::new(0u32));
    let creates_in = Arc::clone(&creates);
    let server = MockServer::start(move |req, base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => {
            let mut n = creates_in.lock().unwrap_or_else(|p| p.into_inner());
            *n += 1;
            if *n == 1 {
                json_answer(200, json!({ "id": "rec-dead", "status": "error", "failure_reason": "upload_abandoned" }))
            } else {
                json_answer(201, json!({ "id": "rec-42", "status": "created" }))
            }
        }
        SESSION => session_answer(base),
        STORAGE => empty_answer(200, &[]),
        FINALIZE => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-42");
    let seen = server.requests();
    let create_keys: Vec<Option<&str>> = seen.iter().filter(|r| r.path() == CREATE).map(|r| r.header("idempotency-key")).collect();
    assert_eq!(create_keys, vec![Some("ironmemo-desktop-local-1"), Some("ironmemo-desktop-local-1-r")]);

    // The replacement an earlier try made has failed as well: the next derived key (D73).
    let creates = Arc::new(Mutex::new(0u32));
    let creates_in = Arc::clone(&creates);
    let server = MockServer::start(move |req, base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => {
            let mut n = creates_in.lock().unwrap_or_else(|p| p.into_inner());
            *n += 1;
            match *n {
                1 => json_answer(200, json!({ "id": "rec-dead", "status": "error", "failure_reason": "upload_abandoned" })),
                2 => json_answer(200, json!({ "id": "rec-dead-r", "status": "error", "failure_reason": "upload_abandoned" })),
                _ => json_answer(201, json!({ "id": "rec-42", "status": "created" })),
            }
        }
        SESSION => session_answer(base),
        STORAGE => empty_answer(200, &[]),
        FINALIZE => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-42");
    let seen = server.requests();
    let create_keys: Vec<Option<&str>> = seen.iter().filter(|r| r.path() == CREATE).map(|r| r.header("idempotency-key")).collect();
    assert_eq!(
        create_keys,
        vec![Some("ironmemo-desktop-local-1"), Some("ironmemo-desktop-local-1-r"), Some("ironmemo-desktop-local-1-r2")]
    );
    assert_eq!(*creates.lock().unwrap_or_else(|p| p.into_inner()), 3);

    // Every key hands back a failed recording: refused after three replacements. There is no create without a key,
    // whose lost answer would leave a recording nobody can find again (D73).
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(200, json!({ "id": "rec-dead", "status": "error", "failure_reason": "upload_abandoned" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request, &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!(code, "client.recordings_failed");
            assert!(message.contains("export the recording"), "{message}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let seen = server.requests();
    let create_keys: Vec<Option<&str>> = seen.iter().filter(|r| r.path() == CREATE).map(|r| r.header("idempotency-key")).collect();
    assert_eq!(
        create_keys,
        vec![
            Some("ironmemo-desktop-local-1"),
            Some("ironmemo-desktop-local-1-r"),
            Some("ironmemo-desktop-local-1-r2"),
            Some("ironmemo-desktop-local-1-r3"),
        ]
    );
    assert_eq!(seen.len(), 5, "the workspace list and four creates, nothing sent");
}

#[test]
fn ironmemo_backend_recovers_from_workspace_and_session_changes() {
    let dir = temp_dir("ironmemo-workspace");
    let (file, data) = copy_file(dir.path(), 4_096);

    // The account left the workspace it used: the attempt is retried and the list is read again.
    let lists = Arc::new(Mutex::new(0u32));
    let lists_in = Arc::clone(&lists);
    let server = MockServer::start(move |req, base| match req.path() {
        WORKSPACES => {
            let mut n = lists_in.lock().unwrap_or_else(|p| p.into_inner());
            *n += 1;
            let id = if *n == 1 { "w-old" } else { "w-new" };
            json_answer(200, json!({ "workspaces": [{ "id": id, "type": "personal", "my_role": "owner" }] }))
        }
        CREATE if req.json()["workspace_id"] == "w-old" => {
            stapel_error(403, "error.403.forbidden_workspace", "You are not a member of this workspace.", json!({}))
        }
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        SESSION => session_answer(base),
        STORAGE => empty_answer(200, &[]),
        FINALIZE => json_answer(200, json!({})),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { resume, .. } => assert_eq!(resume, UploadResume::default(), "nothing was created"),
        other => panic!("expected a retry, got {other:?}"),
    }
    let outcome = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {outcome:?}");
    assert_eq!(*lists.lock().unwrap_or_else(|p| p.into_inner()), 2, "the workspace was looked up again");

    // Finalize after the 15-minute session ran out (400 upload_session_expired), typically at the end of a long PUT:
    // storage keeps the object under the recording's fixed key, so a fresh session is finalized without a second PUT.
    let fresh = || request_for(&file, &data, UploadResume::default());
    let queued = || json_answer(200, json!({ "id": "rec-42", "status": "queued" }));
    let server = session_change_server(|| recording_answer("uploading"), session_expired, queued);
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let outcome = backend.upload(&fresh(), &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {outcome:?}");
    let full_run = vec![
        route("GET", WORKSPACES),
        route("POST", CREATE),
        route("POST", SESSION),
        route("PUT", STORAGE),
        route("POST", FINALIZE),
        route("GET", RECORDING),
        route("POST", SESSION),
        route("POST", FINALIZE_AGAIN),
    ];
    assert_eq!(server.routes(), full_run, "one PUT: the second session is finalized on the object already stored");

    // The second session runs out as well: the next attempt sends the file again into the same recording.
    let waiting = UploadResume { remote_recording_id: Some("rec-42".into()), upload_id: None, completed_parts: vec![] };
    let server = session_change_server(|| recording_answer("uploading"), session_expired, session_expired);
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&fresh(), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { after_ms, reason, resume } => {
            assert_eq!((after_ms, &resume), (0, &waiting));
            assert!(reason.contains("twice"), "{reason}");
        }
        other => panic!("expected a retry, got {other:?}"),
    }
    assert_eq!(server.routes(), full_run);

    // Storage had no object (409 recording_invalid_state; the server dropped the session): the file is sent again.
    let server = session_change_server(
        || recording_answer("uploading"),
        || stapel_error(409, "error.409.recording_invalid_state", "The recording cannot do this now.", json!({})),
        queued,
    );
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&fresh(), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { after_ms, reason, resume } => {
            assert_eq!((after_ms, &resume), (0, &waiting));
            assert!(reason.contains("sent again"), "{reason}");
        }
        other => panic!("expected a retry, got {other:?}"),
    }
    assert_eq!(server.routes(), full_run[..5].to_vec(), "no lookup and no second session");

    // A retry of a recording that waits for its file asks first what became of it; finished on the server: linked.
    let request = request_for(&file, &data, waiting.clone());
    let server = MockServer::start(|req, _base| match (req.method.as_str(), req.path()) {
        ("GET", RECORDING) => recording_answer("queued"),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let outcome = backend.upload(&request, &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {outcome:?}");
    assert_eq!(server.routes(), vec![route("GET", RECORDING)], "a finished recording is not reopened by a new session");

    // Deleted, in a workspace this account is not in, or failed: the next attempt creates a new recording.
    for (status, body) in [
        (404, json!({ "localizable_error": "error.404.not_found", "error": "Not found.", "params": {} })),
        (
            403,
            json!({ "localizable_error": "error.403.forbidden_workspace", "error": "You are not a member of this workspace.", "params": {} }),
        ),
        (200, json!({ "id": "rec-42", "status": "error", "failure_reason": "upload_abandoned" })),
    ] {
        let answer_body = body.clone();
        let server = MockServer::start(move |req, _base| match (req.method.as_str(), req.path()) {
            ("GET", RECORDING) => json_answer(status, answer_body.clone()),
            _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
        });
        let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
        match backend.upload(&request, &|_, _| {}).expect("outcome") {
            UploadOutcome::RetryLater { after_ms, resume, .. } => {
                assert_eq!((after_ms, resume), (0, UploadResume::default()), "HTTP {status} {body}");
            }
            other => panic!("expected a retry for HTTP {status} {body}, got {other:?}"),
        }
        assert_eq!(server.routes(), vec![route("GET", RECORDING)]);
    }

    // The lookup itself is busy (503, Retry-After 7 s): the attempt waits and keeps the recording.
    let server = MockServer::start(|req, _base| match (req.method.as_str(), req.path()) {
        ("GET", RECORDING) => {
            let mut busy = stapel_error(503, "error.503.service_unavailable", "Try again shortly.", json!({}));
            busy.headers.push(("Retry-After".into(), "7".into()));
            busy
        }
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request, &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { after_ms, resume, .. } => assert_eq!((after_ms, resume), (7_000, waiting.clone())),
        other => panic!("expected a retry, got {other:?}"),
    }

    // A retry that only repeats finalize finds the session gone (404): the recording already holds the file.
    let stored = UploadResume {
        remote_recording_id: Some("rec-42".into()),
        upload_id: Some("up-7".into()),
        completed_parts: vec![CompletedPart { part_number: 1, etag: "\"etag-1\"".into(), sha256_hex: sha256_hex(&data) }],
    };
    let server = MockServer::start(|req, _base| match (req.method.as_str(), req.path()) {
        ("POST", FINALIZE) => stapel_error(404, "error.404.upload_session_not_found", "Upload session not found.", json!({})),
        ("GET", RECORDING) => recording_answer("queued"),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let outcome = backend.upload(&request_for(&file, &data, stored.clone()), &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {outcome:?}");
    assert_eq!(server.routes(), vec![route("POST", FINALIZE), route("GET", RECORDING)]);

    // Still waiting for its file there: a fresh session is finalized on the stored object, with the fingerprint the
    // finalize-only retry had skipped.
    let server = MockServer::start(|req, base| match (req.method.as_str(), req.path()) {
        ("POST", FINALIZE) => stapel_error(404, "error.404.upload_session_not_found", "Upload session not found.", json!({})),
        ("GET", RECORDING) => recording_answer("uploading"),
        ("POST", SESSION) => session_answer_for(base, "up-8"),
        ("POST", FINALIZE_AGAIN) => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let outcome = backend.upload(&request_for(&file, &data, stored), &|_, _| {}).expect("outcome");
    assert!(matches!(outcome, UploadOutcome::Uploaded(ref r) if r.remote_id == "rec-42"), "got {outcome:?}");
    let seen = server.requests();
    assert_eq!(
        seen.iter().map(Seen::route).collect::<Vec<_>>(),
        vec![route("POST", FINALIZE), route("GET", RECORDING), route("POST", SESSION), route("POST", FINALIZE_AGAIN)],
        "no PUT"
    );
    let session = seen.iter().find(|r| r.path() == SESSION).expect("the session request");
    assert_eq!(session.json()["fingerprint"], FINGERPRINT_4K);

    // The workspaces service cannot verify membership (503): a transient failure.
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        _ => stapel_error(503, "error.503.workspace_check_unavailable", "Try again shortly.", json!({})),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { reason, .. } => assert!(reason.contains("error.503.workspace_check_unavailable"), "{reason}"),
        other => panic!("expected a retry, got {other:?}"),
    }
}

// ------------------------------------------------------------------------------------------------
// Upload queue
// ------------------------------------------------------------------------------------------------

struct Call {
    at: Instant,
    request: UploadRequest,
    file_existed: bool,
}

/// Fails `failures` times with `RetryLater` (handing out resume state), then delegates to the local exporter.
struct Flaky {
    inner: LocalExportBackend,
    failures: usize,
    calls: Mutex<Vec<Call>>,
}

impl UploadBackend for Flaky {
    fn id(&self) -> &'static str {
        "flaky"
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        let n = {
            let mut calls = self.calls.lock().unwrap_or_else(|p| p.into_inner());
            calls.push(Call { at: Instant::now(), request: request.clone(), file_existed: request.file.exists() });
            calls.len()
        };
        if n <= self.failures {
            progress(request.file_size / 2, request.file_size);
            return Ok(UploadOutcome::RetryLater {
                after_ms: 0,
                reason: "Offline.".into(),
                resume: UploadResume {
                    remote_recording_id: Some("srv-1".into()),
                    upload_id: Some(format!("u-{n}")),
                    completed_parts: vec![],
                },
            });
        }
        self.inner.upload(request, progress)
    }
}

fn progress_events(events: &Collector) -> Vec<UploadProgress> {
    events
        .events()
        .into_iter()
        .filter_map(|e| match e {
            AppEvent::UploadProgress(p) => Some(p),
            _ => None,
        })
        .collect()
}

#[test]
fn uploader_retries_then_uploads() {
    let mut rig = Rig::new(default_platform(), "uploader");
    let id = record_for(&mut rig, Duration::from_secs(6));
    let export_dir = rig.dir.path().join("exported");
    let flaky = Arc::new(Flaky { inner: LocalExportBackend::new(export_dir.clone()), failures: 2, calls: Mutex::new(Vec::new()) });
    let mut watch = rig.outbox();
    let mut queue = rig.outbox();
    queue.enqueue_upload(&id, "flaky").expect("enqueue");
    let events = Arc::new(Collector::default());
    let handle = Uploader::spawn(Box::new(rig.outbox()), vec![flaky.clone() as Arc<dyn UploadBackend>], events.clone());
    handle.kick();
    let uploaded = wait_until(Duration::from_secs(30), || {
        watch.get_recording(&id).ok().flatten().is_some_and(|r| r.state == RecordingState::Uploaded)
    });
    assert!(uploaded, "state {:?}", watch.get_recording(&id).ok().flatten().map(|r| (r.state, r.last_error)));
    assert!(handle.is_running());
    handle.shutdown();

    let calls = flaky.calls.lock().unwrap_or_else(|p| p.into_inner());
    assert_eq!(calls.len(), 3, "two retries, then the upload");
    assert!(calls.iter().all(|c| c.file_existed), "each attempt gets a fresh upload copy");
    assert_eq!(calls[0].request.resume, UploadResume::default());
    assert_eq!(calls[1].request.resume.upload_id.as_deref(), Some("u-1"), "the resume state of attempt 1 is handed back");
    assert_eq!(calls[2].request.resume.upload_id.as_deref(), Some("u-2"));
    assert_eq!(calls[2].request.resume.remote_recording_id.as_deref(), Some("srv-1"));
    assert!(calls.iter().all(|c| c.request.sha256_hex == calls[0].request.sha256_hex), "the copy is byte-identical every time");
    // Backoff: about 0.5 s, then about 1 s (±10 %).
    let first_gap = calls[1].at - calls[0].at;
    let second_gap = calls[2].at - calls[1].at;
    assert!(first_gap >= Duration::from_millis(440), "first retry after {first_gap:?}");
    assert!(second_gap >= Duration::from_millis(890), "second retry after {second_gap:?}");

    let rec = watch.get_recording(&id).expect("get").expect("recording");
    assert_eq!(rec.last_error, None);
    let exported = PathBuf::from(rec.remote_id.expect("remote id = exported file"));
    assert!(exported.starts_with(&export_dir));
    assert_eq!(sha256_file(&exported).expect("hash"), calls[2].request.sha256_hex, "the delivered file is the verified copy");
    assert!(!calls[2].request.file.exists(), "the staging copy is removed after the upload");
    assert!(watch.next_upload(i64::MAX).expect("queue").is_none(), "the job is gone");

    let progress = progress_events(&events);
    let queued: Vec<&UploadProgress> = progress.iter().filter(|p| p.state == RecordingState::Queued).collect();
    assert_eq!(queued.len(), 2, "one event per retry");
    assert!(queued.iter().all(|p| p.message.as_deref().is_some_and(|m| m.starts_with("Offline.") && m.contains("Next attempt"))));
    assert!(progress.iter().any(|p| p.state == RecordingState::Uploading && p.total_bytes > 0 && p.sent_bytes == p.total_bytes));
    let last = progress.last().expect("events");
    assert_eq!((last.state, last.sent_bytes), (RecordingState::Uploaded, last.total_bytes));
    assert!(events.count(|e| matches!(e, AppEvent::RecordingsChanged)) >= 4);
}

/// Encode 2 s of tones into one sealed segment of a new recording in state `savedLocal`.
fn make_recording(outbox: &mut SqliteOutbox, root: &Path, id: &str) {
    let dir = root.join(id);
    outbox
        .create_recording(&NewRecording {
            id: id.to_string(),
            created_at_ms: unix_ms(),
            title: format!("Call {id}"),
            source_label: "Synthetic App".into(),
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
    let frame: Vec<f32> = (0..1_920usize)
        .map(|i| {
            let amplitude = if i.is_multiple_of(2) { 0.3 } else { 0.2 };
            amplitude * ((i / 2) as f32 * 0.0577).sin()
        })
        .collect();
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
    outbox
        .update_recording(
            id,
            &RecordingPatch { state: Some(RecordingState::SavedLocal), duration_ms: Some(2_000), ..RecordingPatch::default() },
        )
        .expect("saved");
}

/// Refuses for lack of credits until `allow` is set, then uploads through the local exporter.
struct Picky {
    inner: LocalExportBackend,
    allow: AtomicBool,
    calls: Mutex<Vec<UploadResume>>,
}

impl UploadBackend for Picky {
    fn id(&self) -> &'static str {
        "ironmemo"
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).push(request.resume.clone());
        if self.allow.load(Ordering::SeqCst) {
            return self.inner.upload(request, progress);
        }
        Ok(UploadOutcome::Rejected { code: "error.402.insufficient_credits".into(), message: "Not enough credits.".into() })
    }
}

/// Always asks to come back in a minute.
struct Busy;

impl UploadBackend for Busy {
    fn id(&self) -> &'static str {
        "busy"
    }

    fn upload(&self, _request: &UploadRequest, _progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        Ok(UploadOutcome::RetryLater { after_ms: 60_000, reason: "Busy.".into(), resume: UploadResume::default() })
    }
}

#[test]
fn uploader_parks_refusals_routes_local_export_and_cancels() {
    let dir = temp_dir("uploader-queue");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    for id in ["refused", "local", "busy", "orphan"] {
        make_recording(&mut outbox, &root, id);
    }
    let export_dir = dir.path().join("exported");
    let picky = Arc::new(Picky {
        inner: LocalExportBackend::new(export_dir.clone()),
        allow: AtomicBool::new(false),
        calls: Mutex::new(Vec::new()),
    });
    let local: Arc<dyn UploadBackend> = Arc::new(LocalExportBackend::new(export_dir.join("local")));
    let events = Arc::new(Collector::default());
    let handle = Uploader::spawn(
        Box::new(SqliteOutbox::open(&db).expect("open")),
        vec![picky.clone() as Arc<dyn UploadBackend>, local, Arc::new(Busy)],
        events.clone(),
    );
    assert!(handle.vad_compaction(), "compaction is on by default");
    handle.set_vad_compaction(false);
    let state = |o: &SqliteOutbox, id: &str| o.get_recording(id).ok().flatten().map(|r| (r.state, r.last_error));

    outbox.enqueue_upload("refused", "ironmemo").expect("enqueue");
    outbox.enqueue_upload("local", "local-export").expect("enqueue");
    outbox.enqueue_upload("busy", "busy").expect("enqueue");
    outbox.enqueue_upload("orphan", "nowhere").expect("enqueue");
    handle.kick();
    let settled = wait_until(Duration::from_secs(30), || {
        state(&outbox, "refused").is_some_and(|s| s.0 == RecordingState::Failed)
            && state(&outbox, "local").is_some_and(|s| s.0 == RecordingState::Uploaded)
            && state(&outbox, "busy").is_some_and(|s| s.0 == RecordingState::Queued && s.1.is_some())
            && state(&outbox, "orphan").is_some_and(|s| s.0 == RecordingState::Failed)
    });
    assert!(settled, "states: {:?}", ["refused", "local", "busy", "orphan"].map(|id| state(&outbox, id)));

    // A refusal needs the user: failed with the server's reason, the job parked (not due, not lost).
    assert_eq!(state(&outbox, "refused").and_then(|s| s.1).as_deref(), Some("Not enough credits. (error.402.insufficient_credits)"));
    assert!(state(&outbox, "orphan").and_then(|s| s.1).is_some_and(|m| m.contains("nowhere")));
    // "local-export" jobs go to the local exporter (id "local").
    let local_copy = PathBuf::from(outbox.get_recording("local").expect("get").expect("rec").remote_id.expect("remote id"));
    assert!(local_copy.starts_with(export_dir.join("local")) && local_copy.exists());
    // Only the busy job is still due later; the parked ones never become due by themselves.
    let next = outbox.next_upload(i64::MAX - 1).expect("queue").expect("busy job");
    assert_eq!((next.recording_id.as_str(), next.attempts), ("busy", 1));
    assert!(next.not_before_ms >= unix_ms() + 50_000, "the backend's delay is honoured");
    assert_eq!(picky.calls.lock().unwrap_or_else(|p| p.into_inner()).len(), 1);

    // Cancel: the busy job is dropped and its recording is local again.
    handle.cancel("busy");
    let cancelled = wait_until(Duration::from_secs(10), || state(&outbox, "busy").is_some_and(|s| s.0 == RecordingState::SavedLocal));
    assert!(cancelled, "busy: {:?}", state(&outbox, "busy"));
    assert_eq!(state(&outbox, "busy").and_then(|s| s.1), None);
    assert!(progress_events(&events).iter().any(|p| p.recording_id == "busy" && p.message.as_deref() == Some("Upload cancelled.")));

    // The user topped up and pressed retry: the parked job runs again.
    picky.allow.store(true, Ordering::SeqCst);
    outbox.enqueue_upload("refused", "ironmemo").expect("retry");
    handle.kick();
    let retried = wait_until(Duration::from_secs(30), || state(&outbox, "refused").is_some_and(|s| s.0 == RecordingState::Uploaded));
    assert!(retried, "refused: {:?}", state(&outbox, "refused"));
    assert_eq!(picky.calls.lock().unwrap_or_else(|p| p.into_inner()).len(), 2);
    handle.cancel("orphan");
    assert!(wait_until(Duration::from_secs(10), || state(&outbox, "orphan").is_some_and(|s| s.0 == RecordingState::SavedLocal)));
    handle.shutdown();
    assert!(outbox.next_upload(i64::MAX).expect("queue").is_none(), "nothing left in the queue");
    // No staging copies are left behind.
    // Only the app's own copies count: a scanner may briefly put its own temporary file next to them (seen on this
    // PC: `REFUSED-UPLOAD.OPUS.tmp`, gone a moment later), and may hold a copy that was just deleted for a moment.
    let staging = root.join(".staging");
    let ours = || -> Vec<String> {
        std::fs::read_dir(&staging)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with("-upload.opus") || n.ends_with(".part"))
                    .collect()
            })
            .unwrap_or_default()
    };
    assert!(wait_until(Duration::from_secs(3), || ours().is_empty()), "staging folder holds no upload copy: {:?}", ours());
}

// ------------------------------------------------------------------------------------------------
// Sign-out and sign-in during uploads (decision D47)
// ------------------------------------------------------------------------------------------------

/// The app's sign-out message (src-tauri `SIGNED_OUT_MESSAGE`).
const SIGNED_OUT_TEXT: &str = "Signed out. Sign in and press Upload to send this recording.";
/// The app's sign-in message (src-tauri `SIGNED_IN_MESSAGE`).
const SIGNED_IN_TEXT: &str = "You signed in. Press Upload to send this recording to the account that is signed in now.";

/// Blocks in `upload` until `release` is set, then asks to come back (as a network failure would), handing out the
/// server recording it made.
struct Gated {
    entered: AtomicBool,
    release: AtomicBool,
}

impl UploadBackend for Gated {
    fn id(&self) -> &'static str {
        "ironmemo"
    }

    fn upload(&self, _request: &UploadRequest, _progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        self.entered.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(UploadOutcome::RetryLater {
            after_ms: 0,
            reason: "Offline.".into(),
            resume: UploadResume { remote_recording_id: Some("srv-9".into()), ..UploadResume::default() },
        })
    }
}

#[test]
fn uploader_parks_waiting_server_jobs_at_sign_out_and_keeps_local_exports() {
    let dir = temp_dir("uploader-park");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    for id in ["running", "waiting", "local"] {
        make_recording(&mut outbox, &root, id);
    }
    let gated = Arc::new(Gated { entered: AtomicBool::new(false), release: AtomicBool::new(false) });
    let local: Arc<dyn UploadBackend> = Arc::new(LocalExportBackend::new(dir.path().join("exported")));
    let handle = Uploader::spawn(
        Box::new(SqliteOutbox::open(&db).expect("open")),
        vec![gated.clone() as Arc<dyn UploadBackend>, local],
        Arc::new(Collector::default()),
    );
    let state = |o: &SqliteOutbox, id: &str| o.get_recording(id).ok().flatten().map(|r| (r.state, r.last_error));

    outbox.enqueue_upload("running", "ironmemo").expect("enqueue");
    handle.kick();
    assert!(wait_until(Duration::from_secs(30), || gated.entered.load(Ordering::SeqCst)), "the first upload started");
    outbox.enqueue_upload("waiting", "ironmemo").expect("enqueue");
    outbox.enqueue_upload("local", "local-export").expect("enqueue");
    handle.park_all(SIGNED_OUT_TEXT);
    gated.release.store(true, Ordering::SeqCst);

    let settled = wait_until(Duration::from_secs(30), || {
        state(&outbox, "running").is_some_and(|s| s.0 == RecordingState::Failed)
            && state(&outbox, "waiting").is_some_and(|s| s.0 == RecordingState::Failed)
            && state(&outbox, "local").is_some_and(|s| s.0 == RecordingState::Uploaded)
    });
    assert!(settled, "states: {:?}", ["running", "waiting", "local"].map(|id| state(&outbox, id)));
    for id in ["running", "waiting"] {
        assert_eq!(state(&outbox, id).and_then(|s| s.1).as_deref(), Some(SIGNED_OUT_TEXT), "{id}");
    }
    // Parked, not lost: never due by itself. The server recording the running attempt made belongs to the sign-in
    // that is ending and is forgotten (D70): Upload starts afresh under whoever is signed in then.
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "nothing is due any more");
    let parked = outbox.next_upload(i64::MAX).expect("queue").expect("parked job");
    assert_eq!(parked.recording_id, "running", "the oldest parked job comes first");
    assert_eq!(parked.resume, UploadResume::default());
    assert_eq!(parked.last_error.as_deref(), Some(SIGNED_OUT_TEXT));
    handle.shutdown();
}

/// The upload queue with the real IronMemo adapter on a scripted server and an account generation (as the app's
/// token store provides it).
fn watched_uploader(db: &Path, base: &str, generation: &Arc<AtomicU64>) -> UploaderHandle {
    let backend = IronMemoBackend::new(base, Credentials::new(&[Some("account-a")])).expect("backend");
    let source = Arc::clone(generation);
    let account: AccountGeneration = Arc::new(move || source.load(Ordering::SeqCst));
    Uploader::spawn_watching(
        Box::new(SqliteOutbox::open(db).expect("open")),
        vec![Arc::new(backend) as Arc<dyn UploadBackend>],
        Arc::new(Collector::default()),
        Some(account),
    )
}

#[test]
fn an_upload_sends_nothing_more_once_the_sign_in_changed() {
    let dir = temp_dir("uploader-account");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "meeting");
    let generation = Arc::new(AtomicU64::new(1));
    let slot: Arc<Mutex<Option<UploaderHandle>>> = Arc::new(Mutex::new(None));
    let (server_slot, server_generation) = (Arc::clone(&slot), Arc::clone(&generation));
    // Another account signs in while the workspace list is on its way: the app closes the queue and parks, the
    // token store moves the generation, the app parks again (as `keep_grant` and `TokenStore::store_grant` do).
    let server = MockServer::start(move |req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => {
            let change = server_slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|h| h.begin_account_change(SIGNED_IN_TEXT));
            server_generation.fetch_add(1, Ordering::SeqCst);
            if let Some(change) = change {
                change.finish();
            }
            workspaces_answer()
        }
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => session_answer(base),
        ("PUT", STORAGE) => empty_answer(200, &[]),
        ("POST", FINALIZE) => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(watched_uploader(&db, &server.base, &generation));
    outbox.enqueue_upload("meeting", "ironmemo").expect("enqueue");
    if let Some(handle) = slot.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        handle.kick();
    }
    let state = |o: &SqliteOutbox| o.get_recording("meeting").ok().flatten().map(|r| (r.state, r.last_error));
    let parked = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed));
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert_eq!(state(&outbox).and_then(|s| s.1).as_deref(), Some(SIGNED_IN_TEXT));
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES)], "no create under the new sign-in");
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "parked until the user presses Upload");
    let handle = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(handle) = handle {
        handle.shutdown();
    }
}

#[test]
fn an_upload_stops_sending_the_file_once_the_sign_in_changed() {
    let dir = temp_dir("uploader-account-put");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "meeting");
    let generation = Arc::new(AtomicU64::new(1));
    let server_generation = Arc::clone(&generation);
    // The sign-in expires (or changes) right after the upload session was handed out: the file does not go to
    // storage at all (D72), and finalize does not follow under the new sign-in.
    let server = MockServer::start(move |req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => {
            server_generation.fetch_add(1, Ordering::SeqCst);
            session_answer(base)
        }
        ("PUT", STORAGE) => empty_answer(200, &[]),
        ("POST", FINALIZE) => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let handle = watched_uploader(&db, &server.base, &generation);
    outbox.enqueue_upload("meeting", "ironmemo").expect("enqueue");
    handle.kick();
    let state = |o: &SqliteOutbox| o.get_recording("meeting").ok().flatten().map(|r| (r.state, r.last_error));
    let parked = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed));
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert_eq!(state(&outbox).and_then(|s| s.1).as_deref(), Some(ACCOUNT_CHANGED_MESSAGE));
    let routes = server.routes();
    assert!(!routes.contains(&route("POST", FINALIZE)), "no finalize after the change: {routes:?}");
    assert!(!routes.contains(&route("PUT", STORAGE)), "nothing was sent to storage after the change: {routes:?}");
    let job = outbox.next_upload(i64::MAX).expect("queue").expect("parked job");
    assert_eq!(job.resume, UploadResume::default(), "the server recording of the earlier sign-in is forgotten (D70)");
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "parked until the user presses Upload");
    handle.shutdown();
}

/// A scripted server that takes a whole upload of `rec-42` and records every request.
fn full_run_server() -> MockServer {
    MockServer::start(|req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => session_answer(base),
        ("PUT", STORAGE) => empty_answer(200, &[]),
        ("POST", FINALIZE) => json_answer(200, json!({ "id": "rec-42", "status": "queued" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    })
}

#[test]
fn a_sign_in_parks_an_upload_queued_while_the_credential_is_written() {
    let dir = temp_dir("uploader-account-gap");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "late");
    let generation = Arc::new(AtomicU64::new(1));
    let server = full_run_server();
    let handle = watched_uploader(&db, &server.base, &generation);
    let state = |o: &SqliteOutbox| o.get_recording("late").ok().flatten().map(|r| (r.state, r.last_error));

    // A sign-in starts writing the credential store (as `keep_grant` does) and a recording that just ended is
    // queued in that gap, before the token store moves the generation (D69).
    let change = handle.begin_account_change(SIGNED_IN_TEXT);
    outbox.enqueue_upload("late", "ironmemo").expect("enqueue");
    handle.kick();
    thread::sleep(Duration::from_millis(500));
    assert!(server.requests().is_empty(), "nothing starts while the credential is written: {:?}", server.routes());
    assert_eq!(state(&outbox).map(|s| s.0), Some(RecordingState::Queued));
    generation.fetch_add(1, Ordering::SeqCst);
    change.finish();

    let parked = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed));
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert_eq!(state(&outbox).and_then(|s| s.1).as_deref(), Some(SIGNED_IN_TEXT));
    assert!(server.requests().is_empty(), "the job queued in the gap never went out: {:?}", server.routes());
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "parked until the user presses Upload");

    // The queue is open again: Upload sends the recording under the account signed in now.
    outbox.enqueue_upload("late", "ironmemo").expect("enqueue");
    handle.kick();
    let sent = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Uploaded));
    assert!(sent, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    handle.shutdown();
}

#[test]
fn overlapping_account_changes_keep_the_queue_closed_until_the_last_one_ends() {
    let dir = temp_dir("uploader-account-overlap");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "late");
    let generation = Arc::new(AtomicU64::new(1));
    let server = full_run_server();
    let handle = watched_uploader(&db, &server.base, &generation);
    let state = |o: &SqliteOutbox| o.get_recording("late").ok().flatten().map(|r| (r.state, r.last_error));

    // A sign-out and a sign-in overlap; the sign-out ends first while the sign-in is still being written.
    let sign_out = handle.begin_account_change(SIGNED_OUT_TEXT);
    let sign_in = handle.begin_account_change(SIGNED_IN_TEXT);
    generation.fetch_add(1, Ordering::SeqCst);
    sign_out.finish();
    // Time for the idle worker to store the sign-out's second park; a queue that opened then would send the job.
    thread::sleep(Duration::from_millis(300));
    outbox.enqueue_upload("late", "ironmemo").expect("enqueue");
    handle.kick();
    thread::sleep(Duration::from_millis(500));
    assert!(server.requests().is_empty(), "the queue stays closed while a sign-in is written: {:?}", server.routes());
    generation.fetch_add(1, Ordering::SeqCst);
    sign_in.finish();

    let parked = wait_until(Duration::from_secs(30), || {
        state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed && s.1.as_deref() == Some(SIGNED_IN_TEXT))
    });
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert!(server.requests().is_empty(), "nothing went out: {:?}", server.routes());
    handle.shutdown();
}

#[test]
fn uploads_stay_put_while_the_journal_refuses_to_park_them() {
    let dir = temp_dir("uploader-park-refused");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "meeting");
    outbox.enqueue_upload("meeting", "ironmemo").expect("enqueue");
    // Not due when the worker starts, so it waits instead of sending.
    let mut job = outbox.next_upload(i64::MAX).expect("queue").expect("job");
    job.not_before_ms = unix_ms() + 3_600_000;
    outbox.update_upload(&job).expect("postpone");
    let generation = Arc::new(AtomicU64::new(1));
    let server = full_run_server();
    let handle = watched_uploader(&db, &server.base, &generation);
    let state = |o: &SqliteOutbox| o.get_recording("meeting").ok().flatten().map(|r| (r.state, r.last_error));

    // The journal refuses to park (a full disk, a database another program locked): the park stays pending.
    let sql = rusqlite::Connection::open(&db).expect("sqlite");
    sql.execute_batch(
        "CREATE TRIGGER refuse_park BEFORE UPDATE OF not_before_ms ON uploads \
         WHEN NEW.not_before_ms = 9223372036854775807 BEGIN SELECT RAISE(ABORT, 'test: park refused'); END;",
    )
    .expect("trigger");
    handle.park_all(SIGNED_OUT_TEXT);
    // The job becomes due meanwhile: nothing may go out under the sign-in that is ending (D69, fail closed).
    job.not_before_ms = 0;
    outbox.update_upload(&job).expect("due now");
    handle.kick();
    thread::sleep(Duration::from_millis(1_500));
    assert!(server.requests().is_empty(), "nothing is sent while the park is pending: {:?}", server.routes());
    assert_eq!(state(&outbox).map(|s| s.0), Some(RecordingState::Queued));

    // The journal takes writes again: the pending park is stored, still without a request.
    sql.execute_batch("DROP TRIGGER refuse_park;").expect("drop the trigger");
    handle.kick();
    let parked = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed));
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert_eq!(state(&outbox).and_then(|s| s.1).as_deref(), Some(SIGNED_OUT_TEXT));
    assert!(server.requests().is_empty(), "the job never went out: {:?}", server.routes());
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "parked until the user presses Upload");
    handle.shutdown();
}

#[test]
fn parking_never_touches_local_exports() {
    let dir = temp_dir("uploader-park-local");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    for id in ["server", "local"] {
        make_recording(&mut outbox, &root, id);
    }
    outbox.enqueue_upload("server", "ironmemo").expect("enqueue");
    outbox.enqueue_upload("local", "local-export").expect("enqueue");
    // Neither is due while the test runs; the local export has a retry history the park must keep.
    let later = unix_ms() + 3_600_000;
    for _ in 0..2 {
        let mut job = outbox.next_upload(i64::MAX).expect("queue").expect("job");
        job.not_before_ms = later;
        if job.backend == "local-export" {
            job.attempts = 2;
            job.last_error = Some("Disk busy.".into());
        }
        outbox.update_upload(&job).expect("postpone");
    }
    // Counts every change of a local export row, whatever statement makes it.
    let sql = rusqlite::Connection::open(&db).expect("sqlite");
    sql.execute_batch(
        "CREATE TABLE probe (n INTEGER); \
         CREATE TRIGGER count_local AFTER UPDATE ON uploads WHEN OLD.backend = 'local-export' \
         BEGIN INSERT INTO probe VALUES (1); END;",
    )
    .expect("probe");
    let handle = Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("open")), Vec::new(), Arc::new(Collector::default()));
    let state = |o: &SqliteOutbox, id: &str| o.get_recording(id).ok().flatten().map(|r| r.state);

    handle.park_all(SIGNED_OUT_TEXT);
    let parked = wait_until(Duration::from_secs(30), || state(&outbox, "server") == Some(RecordingState::Failed));
    assert!(parked, "the server job is parked: {:?}", state(&outbox, "server"));
    handle.shutdown();
    let touched: i64 = sql.query_row("SELECT COUNT(*) FROM probe", [], |r| r.get(0)).expect("probe count");
    assert_eq!(touched, 0, "no statement of the park changed the local export");
    let local = outbox.next_upload(i64::MAX).expect("queue").expect("local job");
    assert_eq!((local.recording_id.as_str(), local.attempts, local.not_before_ms), ("local", 2, later));
    assert_eq!(local.last_error.as_deref(), Some("Disk busy."));
    assert_eq!(state(&outbox, "local"), Some(RecordingState::Queued));
}

#[test]
fn a_retry_under_another_sign_in_forgets_the_earlier_server_recording() {
    let dir = temp_dir("uploader-account-resume");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "meeting");
    outbox.enqueue_upload("meeting", "ironmemo").expect("enqueue");
    // An earlier attempt under this sign-in made the server recording and asked to come back later.
    let mut job = outbox.next_upload(i64::MAX).expect("queue").expect("job");
    job.resume = UploadResume { remote_recording_id: Some("rec-42".into()), ..UploadResume::default() };
    outbox.update_upload(&job).expect("store the resume");
    let generation = Arc::new(AtomicU64::new(1));
    let server_generation = Arc::clone(&generation);
    // The sign-in changes while the retry asks what became of that recording.
    let server = MockServer::start(move |req, _base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("GET", RECORDING) => {
            server_generation.fetch_add(1, Ordering::SeqCst);
            recording_answer("created")
        }
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let handle = watched_uploader(&db, &server.base, &generation);
    handle.kick();
    let state = |o: &SqliteOutbox| o.get_recording("meeting").ok().flatten().map(|r| (r.state, r.last_error));
    let parked = wait_until(Duration::from_secs(30), || state(&outbox).is_some_and(|s| s.0 == RecordingState::Failed));
    assert!(parked, "state: {:?}, routes: {:?}", state(&outbox), server.routes());
    assert_eq!(state(&outbox).and_then(|s| s.1).as_deref(), Some(ACCOUNT_CHANGED_MESSAGE));
    let routes = server.routes();
    assert!(routes.iter().all(|(method, _)| method == "GET"), "nothing created or sent under the new sign-in: {routes:?}");
    let job = outbox.next_upload(i64::MAX).expect("queue").expect("parked job");
    assert_eq!(job.resume, UploadResume::default(), "the recording of the earlier sign-in is forgotten (D70)");
    handle.shutdown();
}

// ------------------------------------------------------------------------------------------------
// Review round WP1a (D87-D95)
// ------------------------------------------------------------------------------------------------

#[test]
fn a_refused_credential_handed_out_again_is_retried_not_signed_out() {
    // D88: the provider keeps a credential until it expires, so one the server revoked early comes back unchanged.
    // That is a retry after it renews, not a sign-in request (the queue would park); it is not sent twice either.
    let dir = temp_dir("ironmemo-same-token");
    let (file, data) = copy_file(dir.path(), 4_096);
    let server = MockServer::start(|_req, _base| json_answer(401, json!({ "code": "error.401.unauthorized" })));
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("same")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("an outcome, not a sign-out") {
        UploadOutcome::RetryLater { reason, resume, .. } => {
            assert!(reason.contains("rejected the access token"), "reason: {reason}");
            assert_eq!(resume, UploadResume::default());
        }
        other => panic!("expected a retry, got {other:?}"),
    }
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES)], "the refused credential is not sent a second time");
    match backend.entitlement() {
        Err(PipelineError::Network(reason)) => assert!(reason.contains("rejected the access token"), "{reason}"),
        other => panic!("expected a transient error, got {other:?}"),
    }
}

#[test]
fn redirects_are_refused_never_followed() {
    // D93: a redirect could take the file, or a request, to an address nobody checked. The catch-all answers 200, so a
    // followed redirect would look like a stored file and a finished upload.
    let dir = temp_dir("ironmemo-redirect");
    let (file, data) = copy_file(dir.path(), 4_096);
    let server = MockServer::start(|req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => session_answer(base),
        ("PUT", STORAGE) => empty_answer(302, &[("Location", format!("{base}/elsewhere").as_str())]),
        _ => json_answer(200, json!({ "status": "uploaded" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!(code, "client.storage_redirect_refused");
            assert!(message.contains("redirect (HTTP 302)"), "{message}");
        }
        other => panic!("a redirected PUT is never a stored file: {other:?}"),
    }
    assert_eq!(
        server.routes(),
        vec![route("GET", WORKSPACES), route("POST", CREATE), route("POST", SESSION), route("PUT", STORAGE)],
        "the redirect target is never asked and finalize never sent"
    );

    // An API request answered with a redirect: refused, the target never asked, no credential sent anywhere else.
    let server = MockServer::start(|req, base| match req.path() {
        WORKSPACES => empty_answer(302, &[("Location", format!("{base}/elsewhere").as_str())]),
        "/elsewhere" => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        SESSION => session_answer(base),
        _ => json_answer(200, json!({ "status": "uploaded" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::Rejected { code, message } => {
            assert_eq!(code, "client.redirect_refused");
            assert!(message.contains("redirect (HTTP 302)"), "{message}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES)]);

    // The account queries: an error, never the redirect target's answer.
    let server = MockServer::start(|req, base| match req.path() {
        "/elsewhere" => json_answer(200, json!({ "full_length_allowed": true, "can_record": true, "email": "x@example.test" })),
        _ => empty_answer(307, &[("Location", format!("{base}/elsewhere").as_str())]),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.entitlement() {
        Err(PipelineError::Network(reason)) => assert!(reason.contains("redirect (HTTP 307)"), "{reason}"),
        other => panic!("expected an error, got {other:?}"),
    }
    match backend.profile() {
        Err(PipelineError::Network(reason)) => assert!(reason.contains("redirect (HTTP 307)"), "{reason}"),
        other => panic!("expected an error, got {other:?}"),
    }
    assert_eq!(server.routes().len(), 2, "only the two queries themselves: {:?}", server.routes());
}

fn bare_recording(outbox: &mut SqliteOutbox, root: &Path, id: &str) {
    outbox
        .create_recording(&NewRecording {
            id: id.to_string(),
            created_at_ms: unix_ms(),
            title: format!("Call {id}"),
            source_label: "Synthetic App".into(),
            source_kind: SourceKind::ProcessTree,
            dir: root.join(id),
            consent_confirmed: true,
            notice_copied: false,
        })
        .expect("create");
}

fn recording_state(outbox: &SqliteOutbox, id: &str) -> Option<(RecordingState, Option<String>)> {
    outbox.get_recording(id).ok().flatten().map(|r| (r.state, r.last_error))
}

#[test]
fn uploads_without_complete_audio_fail_at_once() {
    // D87: a saved recording without any segment, and one whose only segment was never sealed. Retrying cannot change
    // either (a crashed recording is repaired at the next start), so both wait for the user instead of being retried
    // for ever.
    let dir = temp_dir("uploader-no-audio");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    for id in ["empty", "open"] {
        bare_recording(&mut outbox, &root, id);
    }
    outbox
        .add_segment(&SegmentMeta {
            recording_id: "open".into(),
            index: 0,
            path: root.join("open").join("seg-00000.opus"),
            start_sample: 0,
            duration_samples: 0,
            mic_sample_rate: 48_000,
            remote_sample_rate: 48_000,
            output_sample_rate: 48_000,
            channels: 2,
            bytes: 0,
            sha256_hex: None,
            sealed: false,
        })
        .expect("segment");
    for id in ["empty", "open"] {
        outbox
            .update_recording(id, &RecordingPatch { state: Some(RecordingState::SavedLocal), ..RecordingPatch::default() })
            .expect("saved");
        outbox.enqueue_upload(id, "ironmemo").expect("enqueue");
    }
    let picky = Arc::new(Picky {
        inner: LocalExportBackend::new(dir.path().join("exported")),
        allow: AtomicBool::new(true),
        calls: Mutex::new(Vec::new()),
    });
    let handle = Uploader::spawn(
        Box::new(SqliteOutbox::open(&db).expect("open")),
        vec![picky.clone() as Arc<dyn UploadBackend>],
        Arc::new(Collector::default()),
    );
    let failed = wait_until(Duration::from_secs(5), || {
        ["empty", "open"].iter().all(|id| recording_state(&outbox, id).is_some_and(|s| s.0 == RecordingState::Failed))
    });
    assert!(failed, "states: {:?}", ["empty", "open"].map(|id| recording_state(&outbox, id)));
    handle.shutdown();
    for id in ["empty", "open"] {
        assert_eq!(recording_state(&outbox, id).and_then(|s| s.1).as_deref(), Some(NO_COMPLETE_AUDIO_MESSAGE), "{id}");
    }
    assert!(picky.calls.lock().unwrap_or_else(|p| p.into_inner()).is_empty(), "nothing went to the backend");
    assert!(outbox.next_upload(i64::MAX - 1).expect("queue").is_none(), "parked, not retried");
}

#[test]
fn start_up_brings_recording_states_in_line_with_the_journal() {
    // D89: what a crash between the journal write and the state write leaves behind.
    let dir = temp_dir("uploader-reconcile");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    for id in ["lost-job", "sent-before", "parked", "running", "waiting"] {
        make_recording(&mut outbox, &root, id);
    }
    let set = |o: &mut SqliteOutbox, id: &str, state: RecordingState, remote: Option<&str>| {
        let patch = RecordingPatch { state: Some(state), remote_id: remote.map(str::to_string), ..RecordingPatch::default() };
        o.update_recording(id, &patch).expect("state");
    };
    // `queued` and `uploading` without a job (one of them uploaded before: the server recording is known).
    set(&mut outbox, "lost-job", RecordingState::Queued, None);
    set(&mut outbox, "sent-before", RecordingState::Uploading, Some("srv-7"));
    // `queued` with a parked job: it waits for the user.
    outbox.enqueue_upload("parked", "ironmemo").expect("enqueue");
    let mut job = outbox.next_upload(i64::MAX).expect("queue").expect("job");
    job.not_before_ms = i64::MAX;
    job.last_error = Some(SIGNED_OUT_TEXT.into());
    outbox.update_upload(&job).expect("park");
    // `uploading` and `queued` with a job that waits (due in an hour, so the worker leaves it alone here).
    for (id, state) in [("running", RecordingState::Uploading), ("waiting", RecordingState::Queued)] {
        outbox.enqueue_upload(id, "ironmemo").expect("enqueue");
        let mut job = outbox.next_upload(0).expect("queue").expect("due job");
        assert_eq!(job.recording_id, id);
        job.not_before_ms = unix_ms() + 3_600_000;
        outbox.update_upload(&job).expect("later");
        set(&mut outbox, id, state, None);
    }
    let events = Arc::new(Collector::default());
    let handle = Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("open")), Vec::new(), events.clone());
    let expected = [
        ("lost-job", RecordingState::SavedLocal),
        ("sent-before", RecordingState::Uploaded),
        ("parked", RecordingState::Failed),
        ("running", RecordingState::Queued),
        ("waiting", RecordingState::Queued),
    ];
    let settled = wait_until(Duration::from_secs(10), || {
        expected.iter().all(|(id, state)| recording_state(&outbox, id).is_some_and(|s| s.0 == *state))
    });
    assert!(settled, "states: {:?}", expected.map(|(id, _)| (id, recording_state(&outbox, id))));
    assert!(wait_until(Duration::from_secs(5), || events.count(|e| matches!(e, AppEvent::RecordingsChanged)) >= 1));
    assert!(
        wait_until(Duration::from_secs(5), || !events.raised(WarningCode::UploadFailed).is_empty()),
        "the parked upload needs the user"
    );
    handle.shutdown();
    assert_eq!(recording_state(&outbox, "lost-job").and_then(|s| s.1), None);
    assert_eq!(outbox.get_recording("sent-before").expect("get").expect("rec").remote_id.as_deref(), Some("srv-7"));
    assert_eq!(recording_state(&outbox, "parked").and_then(|s| s.1).as_deref(), Some(SIGNED_OUT_TEXT));
    // The journal itself is not touched: the parked job stays parked, the waiting ones wait.
    let parked = outbox.upload_job("parked").expect("journal").expect("the parked job is kept");
    assert_eq!((parked.not_before_ms, parked.last_error.as_deref()), (i64::MAX, Some(SIGNED_OUT_TEXT)));
    for id in ["running", "waiting"] {
        assert!(outbox.upload_job(id).expect("journal").is_some_and(|j| j.not_before_ms < i64::MAX), "{id}");
    }
    assert!(outbox.upload_job("lost-job").expect("journal").is_none());
}

/// Stays inside `upload` like a PUT that is still sending, until the uploader stops the attempt (or 5 s pass), then
/// reports the retry a stopped backend reports, with the server state it made.
struct Stalled {
    entered: AtomicBool,
}

impl UploadBackend for Stalled {
    fn id(&self) -> &'static str {
        "ironmemo"
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        progress(request.file_size / 3, request.file_size);
        self.entered.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !attempt_aborted() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(UploadOutcome::RetryLater {
            after_ms: 0,
            reason: "The upload was interrupted.".into(),
            resume: UploadResume { remote_recording_id: Some("srv-77".into()), upload_id: Some("up-9".into()), completed_parts: vec![] },
        })
    }
}

#[test]
fn shutdown_stops_the_upload_in_flight_and_keeps_its_resume_state() {
    // D90: the app quits while a file is on its way; it does not wait for the upload to end.
    let dir = temp_dir("uploader-shutdown");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "meeting");
    outbox.enqueue_upload("meeting", "ironmemo").expect("enqueue");
    let stalled = Arc::new(Stalled { entered: AtomicBool::new(false) });
    let events = Arc::new(Collector::default());
    let handle =
        Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("open")), vec![stalled.clone() as Arc<dyn UploadBackend>], events.clone());
    assert!(wait_until(Duration::from_secs(30), || stalled.entered.load(Ordering::SeqCst)), "the upload started");
    let started = Instant::now();
    handle.shutdown();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "shutdown waited {took:?} for the upload in flight");
    assert_eq!(recording_state(&outbox, "meeting").map(|s| s.0), Some(RecordingState::Queued));
    let job = outbox.next_upload(i64::MAX - 1).expect("queue").expect("the job waits for the next start");
    assert_eq!(job.attempts, 0, "a stopped attempt does not count");
    assert_eq!(job.resume.remote_recording_id.as_deref(), Some("srv-77"), "the server recording is kept");
    assert_eq!(job.resume.upload_id.as_deref(), Some("up-9"));
    let last = progress_events(&events).into_iter().rfind(|p| p.recording_id == "meeting").expect("events");
    assert_eq!(last.state, RecordingState::Queued, "the uploading progress is ended");
}

#[test]
fn a_cancel_during_the_upload_never_finalizes_and_ends_the_progress() {
    // D90: the shell cancels, then deletes the recording, while the file is at storage. Nothing more is sent (no
    // finalize, so no server recording is processed for a deleted file), and the last progress event for the id is not
    // `uploading` any more, although the recording row is already gone.
    let dir = temp_dir("uploader-cancel-flight");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "doomed");
    let (entered, release) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (entered_in, release_in) = (Arc::clone(&entered), Arc::clone(&release));
    let server = MockServer::start(move |req, base| match (req.method.as_str(), req.path()) {
        ("GET", WORKSPACES) => workspaces_answer(),
        ("POST", CREATE) => json_answer(201, json!({ "id": "rec-42" })),
        ("POST", SESSION) => session_answer(base),
        ("PUT", STORAGE) => {
            entered_in.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !release_in.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            empty_answer(200, &[("ETag", "\"etag-1\"")])
        }
        _ => json_answer(200, json!({ "status": "uploaded" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    let events = Arc::new(Collector::default());
    let handle = Uploader::spawn(
        Box::new(SqliteOutbox::open(&db).expect("open")),
        vec![Arc::new(backend) as Arc<dyn UploadBackend>],
        events.clone(),
    );
    outbox.enqueue_upload("doomed", "ironmemo").expect("enqueue");
    handle.kick();
    assert!(wait_until(Duration::from_secs(30), || entered.load(Ordering::SeqCst)), "the file reached storage");
    handle.cancel("doomed");
    outbox.delete_recording("doomed").expect("delete");
    release.store(true, Ordering::SeqCst);
    let cancelled =
        || progress_events(&events).iter().any(|p| p.recording_id == "doomed" && p.message.as_deref() == Some("Upload cancelled."));
    assert!(wait_until(Duration::from_secs(20), cancelled), "events: {:?}", progress_events(&events));
    handle.shutdown();
    let routes = server.routes();
    assert!(routes.iter().any(|r| *r == route("PUT", STORAGE)), "{routes:?}");
    assert!(!routes.iter().any(|(_, path)| path.ends_with("/finalize")), "finalize is never sent after the cancel: {routes:?}");
    let last = progress_events(&events).into_iter().rfind(|p| p.recording_id == "doomed").expect("events");
    assert_eq!((last.state, last.message.as_deref()), (RecordingState::SavedLocal, Some("Upload cancelled.")));
    assert!(outbox.next_upload(i64::MAX).expect("queue").is_none(), "no job is left");
}

/// Fails with a network error while `failures` is above zero, then uploads through the local exporter.
struct NoNetwork {
    inner: LocalExportBackend,
    failures: AtomicU64,
}

impl UploadBackend for NoNetwork {
    fn id(&self) -> &'static str {
        "ironmemo"
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        if self.failures.load(Ordering::SeqCst) > 0 {
            self.failures.fetch_sub(1, Ordering::SeqCst);
            return Err(PipelineError::Network("connection failed".into()));
        }
        self.inner.upload(request, progress)
    }
}

fn warnings_of(events: &Collector, code: WarningCode) -> Vec<bool> {
    events
        .events()
        .into_iter()
        .filter_map(|e| match e {
            AppEvent::Warning(w) if w.code == code => Some(w.active),
            _ => None,
        })
        .collect()
}

#[test]
fn offline_is_raised_while_the_server_cannot_be_reached_and_cleared_once_it_answers() {
    // D91: two attempts without a network, then the upload goes through.
    let dir = temp_dir("uploader-offline");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "call");
    let backend = Arc::new(NoNetwork { inner: LocalExportBackend::new(dir.path().join("exported")), failures: AtomicU64::new(2) });
    let events = Arc::new(Collector::default());
    let handle = Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("open")), vec![backend as Arc<dyn UploadBackend>], events.clone());
    outbox.enqueue_upload("call", "ironmemo").expect("enqueue");
    handle.kick();
    let uploaded =
        wait_until(Duration::from_secs(20), || recording_state(&outbox, "call").is_some_and(|s| s.0 == RecordingState::Uploaded));
    assert!(uploaded, "state: {:?}", recording_state(&outbox, "call"));
    let offline = || warnings_of(&events, WarningCode::Offline);
    assert!(wait_until(Duration::from_secs(5), || offline().last() == Some(&false)), "{:?}", offline());
    handle.shutdown();
    assert_eq!(offline(), vec![true, true, false], "raised after each failed attempt, cleared after the upload");
    // The tray marks the queue offline only when the raise follows the attempt's `uploading` event.
    let order: Vec<String> = events
        .events()
        .into_iter()
        .filter_map(|e| match e {
            AppEvent::Warning(w) if w.code == WarningCode::Offline => Some(format!("offline:{}", w.active)),
            AppEvent::UploadProgress(p) => Some(format!("{:?}", p.state)),
            _ => None,
        })
        .collect();
    let first_raise = order.iter().position(|e| e == "offline:true").expect("raised");
    assert!(order[..first_raise].iter().any(|e| e == "Uploading") && order[..first_raise].iter().any(|e| e == "Queued"), "{order:?}");
}

#[test]
fn upload_failed_is_raised_while_a_recording_waits_for_the_user() {
    // D91: a refused upload raises it; Upload pressed again (after topping up) and the upload done clear it.
    let dir = temp_dir("uploader-failed-warning");
    let root = dir.path().join("recordings");
    let db = dir.path().join("outbox.sqlite3");
    let mut outbox = SqliteOutbox::open(&db).expect("open");
    make_recording(&mut outbox, &root, "refused");
    let picky = Arc::new(Picky {
        inner: LocalExportBackend::new(dir.path().join("exported")),
        allow: AtomicBool::new(false),
        calls: Mutex::new(Vec::new()),
    });
    let events = Arc::new(Collector::default());
    let handle =
        Uploader::spawn(Box::new(SqliteOutbox::open(&db).expect("open")), vec![picky.clone() as Arc<dyn UploadBackend>], events.clone());
    let failed = || warnings_of(&events, WarningCode::UploadFailed);
    outbox.enqueue_upload("refused", "ironmemo").expect("enqueue");
    handle.kick();
    assert!(wait_until(Duration::from_secs(10), || failed() == vec![true]), "{:?}", failed());
    assert_eq!(recording_state(&outbox, "refused").map(|s| s.0), Some(RecordingState::Failed));
    picky.allow.store(true, Ordering::SeqCst);
    outbox.enqueue_upload("refused", "ironmemo").expect("retry");
    handle.kick();
    let uploaded =
        wait_until(Duration::from_secs(10), || recording_state(&outbox, "refused").is_some_and(|s| s.0 == RecordingState::Uploaded));
    assert!(uploaded, "state: {:?}", recording_state(&outbox, "refused"));
    assert!(wait_until(Duration::from_secs(5), || failed() == vec![true, false]), "{:?}", failed());
    handle.shutdown();
    assert_eq!(failed(), vec![true, false], "raised once, cleared once");
}

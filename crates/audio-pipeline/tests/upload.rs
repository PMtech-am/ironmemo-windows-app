//! Upload queue and the IronMemo API adapter against a scripted HTTP server on 127.0.0.1 (no other network).

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use audio_pipeline::impls::export::LocalExportBackend;
use audio_pipeline::impls::ironmemo::{fingerprint_v1, IronMemoBackend, FINGERPRINT_PART_SIZE};
use audio_pipeline::impls::opus::LibopusEncoder;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::segment::SegmentWriter;
use audio_pipeline::impls::uploader::Uploader;
use audio_pipeline::impls::util::{sha256_file, sha256_hex, unix_ms};
use audio_pipeline::ipc::UploadProgress;
use audio_pipeline::{
    AccountApi, AppEvent, CompletedPart, NewRecording, OpusEncoder, Outbox, PipelineError, RecordingPatch, RecordingState, Result,
    SegmentMeta, SourceKind, TokenProvider, UploadBackend, UploadOutcome, UploadRequest, UploadResume,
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
const STORAGE: &str = "/storage/obj-1";
/// The personal workspace of the test account (the list also holds a team space where it is only a viewer).
const WORKSPACE_ID: &str = "0192f1a4-7c3e-7b2a-9d41-5e6f7a8b9c0d";
/// Fingerprint v1 (stapel_recordings.chunked, 10 MiB parts) of `copy_file(_, 300_000)`, computed independently in
/// Python from the server's formula (D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\fingerprint-vectors.py).
const FINGERPRINT_300K: &str = "e684cee8dc8098ed7749e106b157ce242581e3cd17d1bd6024962aadfd5506a1";

fn session_answer(base: &str) -> Answer {
    json_answer(200, json!({ "presigned_url": format!("{base}{STORAGE}?X-Amz-Signature=s3cr3t&X-Amz-Expires=900"), "upload_id": "up-7" }))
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
        // EntitlementResponse with the quote fields (asked for a one-hour meeting).
        ("GET", "/recordings/api/entitlement") => json_answer(
            200,
            json!({
                "full_length_allowed": false, "free_cap_seconds": 600, "free_used_seconds": 240, "remaining_seconds": 360,
                "can_skip_payment": false, "reason": "free_plan", "credits_required": 60, "credits_balance": 150,
                "credits_shortfall": 0, "covered_by": "credits"
            }),
        ),
        // stapel-auth's UserSerializer (`username` is generated and is not a display name).
        ("GET", "/auth/api/v1/me/") => json_answer(200, json!({ "id": "u-1", "username": "user_550e8400", "email": "tester@example.test", "is_anonymous": false })),
        _ => stapel_error(404, "error.404.not_found", "Requested resource not found", json!({})),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(backend.id(), "ironmemo");
    let request = request_for(&file, &data, UploadResume::default());
    let progress = Mutex::new(Vec::new());
    let outcome = backend.upload(&request, &|sent, total| progress.lock().unwrap_or_else(|p| p.into_inner()).push((sent, total))).expect("upload");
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
            assert!(req.header("x-ironmemo-client").is_some_and(|c| c.starts_with("desktop-windows/")), "{:?}", req.header("x-ironmemo-client"));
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

    // A second upload on the same backend reuses the workspace it found.
    let outcome = backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("second upload");
    assert!(matches!(outcome, UploadOutcome::Uploaded(_)), "got {outcome:?}");
    assert_eq!(server.routes().iter().filter(|r| r.1 == WORKSPACES).count(), 1, "the workspace list is read once");

    // Account queries against the same API.
    let before = server.requests().len();
    let entitlement = backend.entitlement().expect("entitlement");
    assert_eq!(entitlement.plan, None, "the server names no plan");
    assert_eq!(entitlement.credits_balance, Some(150.0));
    assert_eq!(entitlement.free_cap_seconds, Some(360), "what is left of the free allowance caps the next recording");
    assert_eq!(entitlement.credits_per_minute, Some(1.0), "60 credits quoted for one hour");
    assert_eq!(entitlement.can_record, None);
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
        _ => json_answer(402, json!({ "code": "error.402.insufficient_credits", "message": "Not enough credits to process this recording." })),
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
    // Attempt 2: the file is stored but finalize fails (500). Attempt 3: only finalize is repeated.
    let script = Arc::new(Mutex::new(vec![
        (route("GET", WORKSPACES), 200u16),
        (route("POST", CREATE), 201),
        (route("POST", SESSION), 503),
        (route("POST", SESSION), 200),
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
        match (req.method.as_str(), status) {
            (_, 503) => Answer { status: 503, headers: vec![("Retry-After".into(), "7".into())], body: b"busy".to_vec() },
            (_, 500) => json_answer(500, json!({ "code": "error.500.internal", "message": "try again" })),
            ("GET", 200) => workspaces_answer(),
            ("POST", 201) => json_answer(201, json!({ "id": "rec-42" })),
            ("POST", 200) => session_answer(base),
            ("PUT", 200) => empty_answer(200, &[("ETag", "\"etag-9\"")]),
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
    assert!(script.lock().unwrap_or_else(|p| p.into_inner()).is_empty(), "the first server saw exactly its six scripted requests");

    // A finalize that reports another file's hash means the upload must be repeated with a fresh session.
    let server = MockServer::start(|_req, _base| json_answer(200, json!({ "sha256": "00".repeat(32) })));
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, resume.clone()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { resume: kept, .. } => {
            assert_eq!(kept.remote_recording_id.as_deref(), Some("rec-42"));
            assert_eq!((kept.upload_id, kept.completed_parts.len()), (None, 0), "the stored file is not trusted any more");
        }
        other => panic!("expected a retry, got {other:?}"),
    }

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
    // A 401 that a refresh cannot fix, and a signed-out user, need sign-in (no request at all when signed out).
    let server = MockServer::start(|_req, _base| json_answer(401, json!({})));
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("same")])).expect("backend");
    assert!(matches!(backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}), Err(PipelineError::AuthRequired)));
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
        (4_096, FINGERPRINT_PART_SIZE, "ec729ed2bf75c7b7586e999e23abe2146735b9bc58627723651c453dfa3afbb0"),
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
        CREATE => stapel_error(409, "error.409.recording_upload_duplicate", "You already uploaded this file.", json!({ "recording_id": "rec-old" })),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    assert_eq!(uploaded_as(backend.upload(&request, &|_, _| {}).expect("outcome")), "rec-old");
    assert_eq!(server.routes(), vec![route("GET", WORKSPACES), route("POST", CREATE)]);

    // The same refusal at the upload session (the server discards the empty recording itself).
    let server = MockServer::start(|req, _base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42", "status": "created" })),
        SESSION => stapel_error(409, "error.409.recording_upload_duplicate", "You already uploaded this file.", json!({ "recording_id": "rec-old" })),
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

    // A returned recording that failed (its upload was abandoned) is replaced by one create without the key.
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
    assert_eq!(create_keys, vec![Some("ironmemo-desktop-local-1"), None]);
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

    // Finalize after the 15-minute session ran out (400 upload_session_expired): a fresh session, same recording.
    let server = MockServer::start(|req, base| match req.path() {
        WORKSPACES => workspaces_answer(),
        CREATE => json_answer(201, json!({ "id": "rec-42" })),
        SESSION => session_answer(base),
        STORAGE => empty_answer(200, &[]),
        FINALIZE => stapel_error(400, "error.400.upload_session_expired", "The upload session expired.", json!({})),
        _ => json_answer(418, json!({ "code": "test.unexpected_request" })),
    });
    let backend = IronMemoBackend::new(&server.base, Credentials::new(&[Some("test-access")])).expect("backend");
    match backend.upload(&request_for(&file, &data, UploadResume::default()), &|_, _| {}).expect("outcome") {
        UploadOutcome::RetryLater { resume, .. } => {
            assert_eq!(resume, UploadResume { remote_recording_id: Some("rec-42".into()), upload_id: None, completed_parts: vec![] });
        }
        other => panic!("expected a retry, got {other:?}"),
    }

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
                resume: UploadResume { remote_recording_id: Some("srv-1".into()), upload_id: Some(format!("u-{n}")), completed_parts: vec![] },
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
        .update_recording(id, &RecordingPatch { state: Some(RecordingState::SavedLocal), duration_ms: Some(2_000), ..RecordingPatch::default() })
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
    let picky = Arc::new(Picky { inner: LocalExportBackend::new(export_dir.clone()), allow: AtomicBool::new(false), calls: Mutex::new(Vec::new()) });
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
    let staging = root.join(".staging");
    let leftovers = std::fs::read_dir(&staging).map(|d| d.count()).unwrap_or(0);
    assert_eq!(leftovers, 0, "staging folder is empty");
}

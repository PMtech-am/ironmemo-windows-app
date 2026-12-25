//! IronMemo API adapter (PROTOCOL.md §1–1.3, docs/02 §2.1–2.3, docs/10 backend review): the simple upload path
//! (workspace → create recording → upload session → presigned PUT → finalize with `file_size_bytes`) and the account
//! queries, matched to the backend's own code (iron-recordings, iron-workspaces and iron-auth on the stapel framework).
//!
//! * HTTPS only; plain HTTP is accepted for loopback hosts (local test servers). The audio follows the same rule, and
//!   goes over plain HTTP only to a loopback host while the API itself is plain HTTP on loopback (D92). Redirects are
//!   never followed: a 3xx answer is refused with a clear message, never counted as stored (D93).
//! * The access token goes only into the `Authorization` header of API requests: never to the storage host,
//!   never into logs, errors or events. Presigned URLs are logged as scheme + host + path only. API requests carry
//!   `X-IronMemo-Client: desktop-windows/<version>` (the web app sends `web/…`, the browser extension `ext/…`).
//! * A server recording lives in a workspace the user may write to: `GET /workspaces/api/v1/` → the person's stated
//!   preferred workspace, else the instance default, else their personal workspace, else the first one with a role
//!   above viewer. The list is read again at the start of every upload (a person can leave a workspace or switch
//!   accounts between uploads) and after `error.403.forbidden_workspace`.
//! * The create carries an `Idempotency-Key` per local recording: a retried create gets back the recording the first
//!   try made (HTTP 200 instead of 201) instead of leaving an empty one behind, which the server would later mail
//!   the user about as an unfinished upload. A returned recording that already has its file counts as uploaded; a
//!   failed one is replaced by a create under a derived key (`<key>-r`), so a lost answer there leaves no orphan
//!   either; should that replacement have failed as well, one create without a key follows. A failed recording that
//!   holds this very file is refused by the server as a duplicate and linked to: running the same file again would
//!   be charged again (`allow_duplicate`), which only the person decides, on the web.
//! * `fingerprint` is fingerprint v1 (stapel_recordings.chunked, 10 MiB parts). A file the owner already holds is
//!   refused with `409 error.409.recording_upload_duplicate {recording_id}`: that counts as uploaded and the receipt
//!   names the existing server recording, so the same file is never processed (or paid for) twice.
//! * Error bodies: stapel `{localizable_error, error, params}` (code, message), also `{code, message}`,
//!   `{error: {code, message}}` and `{detail}`. The message loses control characters and the bidirectional controls
//!   before it reaches a log line, `last_error` or the window (D95).
//! * Status mapping: 401 → one more try when the provider hands out a refreshed credential, then
//!   [`PipelineError::AuthRequired`]; when it hands out the same credential again, a retry later, after it renews
//!   (D88); 402/413/415/422 and the other 4xx → [`UploadOutcome::Rejected`] with the server's
//!   error code; 408/429/5xx and transport errors → [`UploadOutcome::RetryLater`] (honouring `Retry-After`).
//!   `error.409.recording_needs_reupload` (today sent only by the transcribe-retry and unlock endpoints, which the
//!   uploader does not call) → retry with a fresh session.
//! * Resume: the server recording id, the upload session and the stored file (as part 1 with its SHA-256) are
//!   reported in [`UploadResume`], so a retry never creates a second server recording and never re-sends a
//!   file that storage already accepted (it repeats `finalize` only). A resumed recording without a stored file is
//!   looked up first (`GET …/recordings/<id>`), because a session request marks a recording as uploading again: one
//!   that already has its file counts as uploaded; a failed, deleted or unreachable one (404/410, or
//!   `error.403.forbidden_workspace` after an account change) is created again; only one that still waits for its
//!   file gets a new session.
//! * Finalize: the storage key is fixed per recording, so when the 15-minute session ran out during a long PUT
//!   (`error.400.upload_session_expired`, or 404/410 for a session the server no longer has) the recording is looked
//!   up and, while it still waits for its file, a fresh session is finalized without sending the file again (storage
//!   checks a presigned URL when the request starts, not when it ends). A `409` at finalize (the server found no
//!   stored object and dropped the session) sends the file again.
//! * Account: the profile is `GET /auth/api/v1/me/`; the entitlement is asked with a one-hour quote
//!   (`?duration_seconds=3600`), so the wallet is consulted and the per-minute price follows from the server's own
//!   number instead of a guess.
//! * Timeouts: connect 15 s; API calls 60 s in total; the audio PUT has no total limit (big files on slow
//!   links) but every transport read or write must progress within 60 s.
//! * The sign-in can change during an upload (sign-out, or a sign-in with another account; decision D47). Before
//!   and after the credential is read for a request, and while the file goes to storage, the backend asks
//!   [`account_changed`]; once it changed nothing more is sent for this upload and a retry is reported, which the
//!   uploader parks with its resume state. A request already on the network ends under the sign-in it started with.
//! * Shutdown and a cancel of the recording stop an attempt the same way ([`attempt_aborted`], D90): nothing more is
//!   sent, finalize is never called, and a retry with the resume state is reported. A transport failure (no answer
//!   at all) is noted for the uploader's `offline` warning ([`note_transport_failure`], D91).

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ureq::config::RedirectAuthHeaders;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::Url;

use crate::impls::uploader::{account_changed, attempt_aborted, note_transport_failure};
use crate::{
    AccountApi, AccountProfile, CompletedPart, Entitlement, PipelineError, Result, TokenProvider, UploadBackend, UploadOutcome,
    UploadReceipt, UploadRequest, UploadResume,
};

/// Backend id used in upload jobs.
pub const IRONMEMO_BACKEND_ID: &str = "ironmemo";
/// Name of this client towards the server (first half of [`CLIENT_TAG`], `os`/`device` of the upload diagnostics).
pub const SOURCE_TAG: &str = "desktop-windows";
/// `X-IronMemo-Client` value of every API request.
pub const CLIENT_TAG: &str = concat!("desktop-windows/", env!("CARGO_PKG_VERSION"));
/// Server code that asks for the file again.
pub const NEEDS_REUPLOAD: &str = "error.409.recording_needs_reupload";
/// Server code: the owner already holds this file; `params.recording_id` names the recording that has it.
pub const UPLOAD_DUPLICATE: &str = "error.409.recording_upload_duplicate";
/// Server code: the upload session ran out (15 minutes) before finalize.
const SESSION_EXPIRED: &str = "error.400.upload_session_expired";
/// Server code: the user is not (or no longer) a member of the workspace the recording was created in.
const FORBIDDEN_WORKSPACE: &str = "error.403.forbidden_workspace";
/// Reason of the retry an upload reports when the sign-in changed during it (the uploader parks the job).
const ACCOUNT_CHANGED: &str = "The sign-in changed during the upload.";
/// Reason of the retry an attempt reports when the uploader stopped it (shutdown or cancel, D90).
const UPLOAD_INTERRUPTED: &str = "The upload was interrupted.";
/// Reason of the retry when the server refused the credential and the provider handed out the same one again (D88).
const TOKEN_REJECTED: &str = "The server rejected the access token; the upload is retried after it renews.";
/// Part size of fingerprint v1: stapel-recordings `MULTIPART_PART_SIZE` (10 MiB; IronMemo does not override it).
pub const FINGERPRINT_PART_SIZE: u64 = 10 * 1024 * 1024;
/// Length the entitlement quote is asked for; the server's price is linear (`max(1, ceil(minutes × rate))`).
const QUOTE_SECONDS: u32 = 3_600;
/// Longest `Idempotency-Key` the server keeps.
const MAX_IDEMPOTENCY_KEY: usize = 128;
/// TCP connect limit (PROTOCOL.md §1).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Per read / per write limit of the audio PUT.
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest server delay honoured from `Retry-After`.
const MAX_RETRY_AFTER_MS: u64 = 3_600_000;
/// Server messages are cut to this many characters.
const MAX_MESSAGE_CHARS: usize = 300;
/// Largest response body read.
const MAX_BODY_BYTES: u64 = 1024 * 1024;
/// Wrappers the (not frozen) server responses may nest their fields in.
const WRAPPERS: [&str; 8] = ["data", "result", "recording", "upload_session", "session", "entitlement", "user", "profile"];
/// Text of the refusal when no workspace accepts new recordings.
const NO_WORKSPACE_MESSAGE: &str =
    "This IronMemo account has no workspace that accepts new recordings. Open IronMemo on the web once, then try again.";
/// Creates that may replace a failed recording, each under its own derived key (D73).
const REPLACEMENT_KEYS: u32 = 3;
/// Text of the refusal when every recording created for the file came back failed.
const REPLACEMENTS_FAILED_MESSAGE: &str = "The server reported every recording created for this file as failed, so it was not \
     sent again. Press Upload again tomorrow, or export the recording and upload the file on the website.";
/// Text of the refusal when finalize reports another file than the one sent (D74).
const OTHER_FILE_MESSAGE: &str =
    "The server stored a different file than the one sent. Check the recording on the website before uploading it again.";

/// The only place an HTTP agent is built (docs/04 §10.3): our ureq has `native-tls` without the default
/// rustls provider, so the TLS provider and the root store must be chosen explicitly (Windows schannel and
/// the OS trust store); the defaults would fail every HTTPS request. Redirects are never followed (D93): with
/// `max_redirects(0)` ureq 3.6 hands the 3xx answer back as it is, and the adapter refuses it; a followed redirect
/// could carry the file, or a request, to an address nobody checked, and storage's 2xx from there would count as
/// stored. `Authorization` is never carried over a redirect either, set explicitly.
fn build_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .http_status_as_error(false)
        .max_redirects(0)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_global(Some(std::time::Duration::from_secs(60)))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .user_agent(concat!("IronMemoRecorder/", env!("CARGO_PKG_VERSION")))
        .build();
    config.into()
}

/// Scheme, host, port and path of `url`: never the query (presigned signatures), fragment or user info.
pub fn redact_url(url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{}://{}:{}{}", url.scheme(), host, port, url.path()),
        None => format!("{}://{}{}", url.scheme(), host, url.path()),
    }
}

/// The host of `url` is a loopback address or `localhost`.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// HTTPS, or HTTP to a loopback host.
fn transport_allowed(url: &Url) -> bool {
    url.host().is_some() && (url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url)))
}

/// Where the audio may go (D92): HTTPS; plain HTTP only to a loopback host and only while the API itself is plain
/// HTTP on loopback (the local test servers). Against an HTTPS API the file never travels unencrypted, not even to
/// 127.0.0.1, where any local program could be listening.
fn storage_allowed(base: &Url, url: &Url) -> bool {
    match url.scheme() {
        "https" => url.host().is_some(),
        "http" => is_loopback(url) && base.scheme() == "http" && is_loopback(base),
        _ => false,
    }
}

/// Fingerprint v1 of the first `size` bytes of `path` (stapel_recordings.chunked, "identical on client and
/// server"): SHA-256 over `b"stapel-upload-v1\n"`, the size and the part size in decimal (each followed by `\n`)
/// and then the raw SHA-256 of every `part`-byte part. There is always at least one part, so an empty file
/// hashes one empty part. The upload uses [`FINGERPRINT_PART_SIZE`].
pub fn fingerprint_v1(path: &Path, size: u64, part: u64) -> std::io::Result<String> {
    if part == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the fingerprint part size must be positive"));
    }
    let mut file = File::open(path)?;
    let mut outer = Sha256::new();
    outer.update(b"stapel-upload-v1\n");
    outer.update(format!("{size}\n{part}\n").as_bytes());
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = size;
    for _ in 0..size.div_ceil(part).max(1) {
        let this_part = part.min(left);
        let mut inner = Sha256::new();
        let mut part_left = this_part;
        while part_left > 0 {
            let want = buf.len().min(usize::try_from(part_left).unwrap_or(usize::MAX));
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the file is shorter than its recorded size"));
            }
            inner.update(&buf[..n]);
            part_left -= n as u64;
        }
        left -= this_part;
        outer.update(inner.finalize());
    }
    Ok(hex::encode(outer.finalize()))
}

/// [`UploadBackend`] (id `"ironmemo"`) and [`AccountApi`] against the IronMemo API.
pub struct IronMemoBackend {
    agent: ureq::Agent,
    base: Url,
    tokens: Arc<dyn TokenProvider>,
    /// Workspace new recordings are created in, once looked up.
    workspace: Mutex<Option<String>>,
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Post,
}

/// A response read to the end.
struct Reply {
    status: u16,
    body: String,
    retry_after_ms: Option<u64>,
    etag: Option<String>,
}

/// Which part of the resume state a retry must drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forget {
    Nothing,
    Session,
    Recording,
}

/// Why an attempt stopped before the receipt.
enum Stop {
    Retry {
        after_ms: u64,
        reason: String,
        forget: Forget,
    },
    Reject {
        code: String,
        message: String,
    },
    /// The server already holds this file in the recording `remote_id`: nothing more to send.
    AlreadyStored {
        remote_id: String,
    },
    Fail(PipelineError),
}

impl From<PipelineError> for Stop {
    fn from(e: PipelineError) -> Self {
        Stop::Fail(e)
    }
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Self {
        Stop::Fail(PipelineError::Io(e))
    }
}

/// Upload session handed out by the server.
struct Session {
    storage_url: String,
    upload_id: String,
}

/// What one create request produced.
enum Created {
    /// A recording that still waits for its file.
    Fresh(String),
    /// A recording that already has the file (a duplicate, or an earlier try that got further than we knew).
    Stored(String),
    /// The recording an earlier try made under the same key failed or was deleted: it cannot take the file.
    Unusable,
}

/// What the server says about a recording an earlier attempt created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Remote {
    /// It still waits for its file (`created`, `uploading`).
    Open,
    /// It has its file (queued, processing, completed, waiting for payment …).
    Stored,
    /// Failed, deleted, unknown, or out of this account's reach: a new recording is needed.
    Gone,
}

/// How a finalize ended.
enum Finalized {
    Done,
    /// The session ran out (15 minutes) or the server no longer has it; the stored object may still be there.
    SessionGone,
}

impl IronMemoBackend {
    /// Backend for `api_base_url` (`https://…`, or `http://` to a loopback host).
    pub fn new(api_base_url: &str, tokens: Arc<dyn TokenProvider>) -> Result<Self> {
        let mut base = Url::parse(api_base_url.trim()).map_err(|e| PipelineError::InvalidArgument(format!("API base URL: {e}")))?;
        if !transport_allowed(&base) {
            return Err(PipelineError::InvalidArgument("the API base URL must use https".into()));
        }
        if base.cannot_be_a_base() || !base.username().is_empty() || base.password().is_some() {
            return Err(PipelineError::InvalidArgument("the API base URL must be a plain https address".into()));
        }
        base.set_query(None);
        base.set_fragment(None);
        Ok(Self { agent: build_agent(), base, tokens, workspace: Mutex::new(None) })
    }

    /// The API base in use (no query, no credentials).
    pub fn api_base_url(&self) -> &str {
        self.base.as_str()
    }

    /// Base URL plus percent-encoded path segments (`""` as the last segment gives a trailing slash).
    fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| PipelineError::InvalidArgument("the API base URL cannot carry a path".into()))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    /// The credential for the next request. Checked before and after the read: the token store moves the account
    /// generation before it writes a new sign-in, so a credential of another sign-in is never sent for this upload.
    /// Every API request starts here, so a stopped attempt (D90) asks for no session and never finalizes.
    fn token(&self) -> std::result::Result<String, Stop> {
        not_aborted()?;
        same_account()?;
        let token = self.tokens.access_token()?;
        same_account()?;
        match token {
            Some(t) if !t.trim().is_empty() => Ok(t),
            _ => Err(Stop::Fail(PipelineError::AuthRequired)),
        }
    }

    /// One API request with the bearer credential; on 401 one more try if the provider refreshed it.
    fn api(&self, method: Method, url: &Url, body: Option<&Value>, key: Option<&str>) -> std::result::Result<Reply, Stop> {
        let first = self.token()?;
        let reply = self.send_api(method, url, &first, body, key)?;
        if reply.status != 401 {
            return Ok(reply);
        }
        let second = self.token()?;
        if second == first {
            // D88: the provider keeps a credential until it expires, so one the server revoked or expired early comes
            // back unchanged. That is no reason to ask for a new sign-in (the queue would park); a retry asks the
            // provider again later, after it renews, and a refused new credential still ends in `AuthRequired`.
            return Err(Stop::Retry { after_ms: 0, reason: TOKEN_REJECTED.into(), forget: Forget::Nothing });
        }
        let reply = self.send_api(method, url, &second, body, key)?;
        if reply.status == 401 {
            return Err(Stop::Fail(PipelineError::AuthRequired));
        }
        Ok(reply)
    }

    fn send_api(
        &self,
        method: Method,
        url: &Url,
        credential: &str,
        body: Option<&Value>,
        key: Option<&str>,
    ) -> std::result::Result<Reply, Stop> {
        let header = format!("Bearer {credential}");
        let result = match method {
            Method::Get => self
                .agent
                .get(url.as_str())
                .header("Authorization", &header)
                .header("Accept", "application/json")
                .header("X-IronMemo-Client", CLIENT_TAG)
                .call(),
            Method::Post => {
                let mut request = self
                    .agent
                    .post(url.as_str())
                    .header("Authorization", &header)
                    .header("Accept", "application/json")
                    .header("X-IronMemo-Client", CLIENT_TAG);
                if let Some(key) = key {
                    request = request.header("Idempotency-Key", key);
                }
                match body {
                    Some(json) => request.send_json(json),
                    None => request.send_empty(),
                }
            }
        };
        match result {
            Ok(response) => read_reply(response),
            Err(e) => Err(transport_stop(&e)),
        }
    }

    fn run_upload(
        &self,
        request: &UploadRequest,
        resume: &mut UploadResume,
        progress: &dyn Fn(u64, u64),
    ) -> std::result::Result<UploadReceipt, Stop> {
        let on_disk = std::fs::metadata(&request.file)?.len();
        if on_disk != request.file_size {
            return Err(Stop::Fail(PipelineError::InvalidArgument(format!(
                "the upload copy has {on_disk} bytes, the request says {}",
                request.file_size
            ))));
        }
        let stored = resume.upload_id.is_some()
            && matches!(resume.completed_parts.as_slice(), [part] if part.part_number == 1 && part.sha256_hex == request.sha256_hex);
        // The fingerprint goes with the create and the session; a retry that only repeats finalize needs neither.
        let mut fingerprint = if resume.remote_recording_id.is_none() || !stored {
            fingerprint_v1(&request.file, request.file_size, FINGERPRINT_PART_SIZE)?
        } else {
            String::new()
        };
        // Every API call asks the provider first, so a signed-out user gets `AuthRequired` before any traffic.
        let (remote_id, created_now) = match resume.remote_recording_id.clone() {
            Some(id) => (id, false),
            None => {
                let id = self.create_recording(request, &fingerprint)?;
                resume.remote_recording_id = Some(id.clone());
                (id, true)
            }
        };

        if stored {
            progress(request.file_size, request.file_size);
        } else {
            if !created_now {
                // A session request marks the recording as uploading again, even one that is long finished (it would
                // then be swept as abandoned and the person mailed about it): ask first what became of it.
                match self.remote_state(&remote_id)? {
                    Remote::Open => {}
                    Remote::Stored => return Err(Stop::AlreadyStored { remote_id }),
                    Remote::Gone => return Err(recording_gone()),
                }
            }
            resume.upload_id = None;
            resume.completed_parts.clear();
            let session = self.create_session(&remote_id, request, &fingerprint, created_now)?;
            resume.upload_id = Some(session.upload_id.clone());
            let etag = self.put_file(&session.storage_url, request, progress)?;
            resume.completed_parts = vec![CompletedPart { part_number: 1, etag, sha256_hex: request.sha256_hex.clone() }];
        }
        let upload_id = resume.upload_id.clone().unwrap_or_default();
        if let Finalized::Done = self.finalize(&remote_id, &upload_id, request, &fingerprint)? {
            return Ok(receipt(remote_id, request));
        }
        // The session ran out, typically while a long PUT was still running. Storage keeps the object under the
        // recording's fixed key, so a fresh session is finalized without sending the file again.
        match self.remote_state(&remote_id)? {
            Remote::Open => {}
            Remote::Stored => return Ok(receipt(remote_id, request)),
            Remote::Gone => return Err(recording_gone()),
        }
        if fingerprint.is_empty() {
            fingerprint = fingerprint_v1(&request.file, request.file_size, FINGERPRINT_PART_SIZE)?;
        }
        let session = self.create_session(&remote_id, request, &fingerprint, false)?;
        resume.upload_id = Some(session.upload_id.clone());
        match self.finalize(&remote_id, &session.upload_id, request, &fingerprint)? {
            Finalized::Done => Ok(receipt(remote_id, request)),
            Finalized::SessionGone => Err(Stop::Retry {
                after_ms: 0,
                reason: "The upload session ran out twice; the file will be sent again.".into(),
                forget: Forget::Session,
            }),
        }
    }

    /// The workspace new recordings go to (looked up once per upload, see the module documentation).
    fn workspace(&self) -> std::result::Result<String, Stop> {
        if let Some(id) = self.workspace.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return Ok(id);
        }
        let url = self.url(&["workspaces", "api", "v1", ""])?;
        let reply = self.api(Method::Get, &url, None, None)?;
        if !is_success(reply.status) {
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the workspace list is not JSON"))?;
        let id =
            pick_workspace(&v).ok_or_else(|| Stop::Reject { code: "client.no_workspace".into(), message: NO_WORKSPACE_MESSAGE.into() })?;
        *self.workspace.lock().unwrap_or_else(|p| p.into_inner()) = Some(id.clone());
        Ok(id)
    }

    fn forget_workspace(&self) {
        *self.workspace.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// What became of the server recording `remote_id` (`GET /recordings/api/recordings/<id>`).
    fn remote_state(&self, remote_id: &str) -> std::result::Result<Remote, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id])?;
        let reply = self.api(Method::Get, &url, None, None)?;
        if is_success(reply.status) {
            let v = parse_json(&reply.body).ok_or_else(|| unexpected("the recording is not JSON"))?;
            return Ok(remote_from(&v));
        }
        if matches!(reply.status, 404 | 410) {
            return Ok(Remote::Gone);
        }
        if reply.status == 403 && api_error(&reply.body, reply.status).0 == FORBIDDEN_WORKSPACE {
            // Another account signed in, or this one left the workspace: create it where this account may write.
            self.forget_workspace();
            return Ok(Remote::Gone);
        }
        Err(classify(&reply))
    }

    fn create_recording(&self, request: &UploadRequest, fingerprint: &str) -> std::result::Result<String, Stop> {
        let workspace_id = self.workspace()?;
        let key = idempotency_key(&request.recording_id);
        let mut created = self.post_create(request, fingerprint, &workspace_id, key.as_deref())?;
        // The key keeps handing back the failed recording for a day. Each replacement gets a key of its own, derived
        // the same way on every try (`-r`, `-r2`, `-r3`), so a lost answer to one of them leaves no orphan behind;
        // there is no create without a key, whose lost answer could not be found again (D73).
        let mut round = 1;
        while matches!(created, Created::Unusable) && round <= REPLACEMENT_KEYS {
            let replacement = key.as_deref().map(|k| replacement_key(k, round));
            created = self.post_create(request, fingerprint, &workspace_id, replacement.as_deref())?;
            round += 1;
        }
        match created {
            Created::Fresh(id) => Ok(id),
            Created::Stored(id) => Err(Stop::AlreadyStored { remote_id: id }),
            Created::Unusable => Err(Stop::Reject { code: "client.recordings_failed".into(), message: REPLACEMENTS_FAILED_MESSAGE.into() }),
        }
    }

    fn post_create(
        &self,
        request: &UploadRequest,
        fingerprint: &str,
        workspace_id: &str,
        key: Option<&str>,
    ) -> std::result::Result<Created, Stop> {
        let url = self.url(&["recordings", "api", "recordings"])?;
        let title = Path::new(&request.filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Recording".to_string());
        let body = json!({
            "workspace_id": workspace_id,
            "title": title,
            "source_type": "other",
            "filename": request.filename,
            "fingerprint": fingerprint,
            "allow_duplicate": false,
            "diag": upload_diag(request),
        });
        let reply = self.api(Method::Post, &url, Some(&body), key)?;
        if !is_success(reply.status) {
            if let Some(id) = duplicate_of(&reply) {
                return Ok(Created::Stored(id));
            }
            if reply.status == 403 && api_error(&reply.body, reply.status).0 == FORBIDDEN_WORKSPACE {
                self.forget_workspace();
                return Err(Stop::Retry {
                    after_ms: 0,
                    reason: "The workspace for new recordings is not available any more; it will be looked up again.".into(),
                    forget: Forget::Nothing,
                });
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the new recording is not JSON"))?;
        let id = find_text(&v, &["recording_id", "id"]).ok_or_else(|| unexpected("the new recording has no id"))?;
        if reply.status != 200 || key.is_none() {
            return Ok(Created::Fresh(id));
        }
        // 200 instead of 201: the recording an earlier try made under this Idempotency-Key.
        Ok(match remote_from(&v) {
            Remote::Open => Created::Fresh(id),
            Remote::Stored => Created::Stored(id),
            Remote::Gone => Created::Unusable,
        })
    }

    fn create_session(
        &self,
        remote_id: &str,
        request: &UploadRequest,
        fingerprint: &str,
        created_now: bool,
    ) -> std::result::Result<Session, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "upload-sessions"])?;
        let body = json!({
            "fingerprint": fingerprint,
            "allow_duplicate": false,
            "filename": request.filename,
            "content_type": request.content_type,
        });
        let reply = self.api(Method::Post, &url, Some(&body), None)?;
        if !is_success(reply.status) {
            if let Some(id) = duplicate_of(&reply) {
                return Err(Stop::AlreadyStored { remote_id: id });
            }
            if matches!(reply.status, 404 | 410) && !created_now {
                return Err(recording_gone());
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the upload session is not JSON"))?;
        let storage_url =
            find_text(&v, &["presigned_url", "url", "upload_url"]).ok_or_else(|| unexpected("the upload session has no address"))?;
        let upload_id = find_text(&v, &["upload_id", "id"]).ok_or_else(|| unexpected("the upload session has no id"))?;
        Ok(Session { storage_url, upload_id })
    }

    /// PUT the file to storage (no API credential, exact `Content-Length`); returns the storage ETag.
    fn put_file(&self, storage_url: &str, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> std::result::Result<String, Stop> {
        let url = Url::parse(storage_url).map_err(|_| unexpected("the upload address is not a URL"))?;
        if !storage_allowed(&self.base, &url) {
            return Err(Stop::Reject {
                code: "client.insecure_upload_url".into(),
                message: "The server asked for an unencrypted upload; the recording was not sent.".into(),
            });
        }
        // The session was asked for under this sign-in; once it changed nothing goes out (D72). Bytes the transport
        // has already taken still reach the presigned address of that session, never with another credential.
        same_account()?;
        not_aborted()?;
        tracing::info!(storage = %redact_url(&url), bytes = request.file_size, "sending the recording to storage");
        let file = File::open(&request.file)?;
        let mut reader = ProgressReader { inner: file.take(request.file_size), sent: 0, total: request.file_size, progress };
        progress(0, request.file_size);
        let result = self
            .agent
            .put(url.as_str())
            .header("Content-Type", request.content_type.as_str())
            .header("Content-Length", request.file_size.to_string())
            .config()
            .timeout_global(None)
            .timeout_per_read(Some(IO_TIMEOUT))
            .timeout_per_write(Some(IO_TIMEOUT))
            .build()
            .send(ureq::SendBody::from_reader(&mut reader));
        let reply = match result {
            Ok(response) => read_reply(response)?,
            Err(e) => {
                // The reader stops the body once the sign-in changed or the attempt was stopped (D90): report that,
                // not a network error.
                same_account()?;
                not_aborted()?;
                return Err(transport_stop(&e));
            }
        };
        if is_success(reply.status) {
            progress(request.file_size, request.file_size);
            return Ok(reply.etag.unwrap_or_default());
        }
        let busy = matches!(reply.status, 408 | 429 | 500..=599);
        Err(match reply.status {
            // D93: storage named another address; the file was not stored here and is not sent there.
            s @ 300..=399 => Stop::Reject {
                code: "client.storage_redirect_refused".into(),
                message: format!(
                    "Storage answered with a redirect (HTTP {s}), which the app does not follow; the recording was not stored."
                ),
            },
            s if busy || matches!(s, 400 | 401 | 403 | 404) => Stop::Retry {
                after_ms: if busy { reply.retry_after_ms.unwrap_or(0) } else { 0 },
                reason: format!("Storage did not accept the upload (HTTP {s}); a new upload address will be requested."),
                forget: Forget::Session,
            },
            s => Stop::Reject { code: format!("storage.{s}"), message: default_message(s) },
        })
    }

    fn finalize(
        &self,
        remote_id: &str,
        upload_id: &str,
        request: &UploadRequest,
        fingerprint: &str,
    ) -> std::result::Result<Finalized, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "upload-sessions", upload_id, "finalize"])?;
        let reply = self.api(Method::Post, &url, Some(&json!({ "file_size_bytes": request.file_size })), None)?;
        if is_success(reply.status) {
            // Today's server echoes no hash. Should one appear and differ, the recording is finalized with another
            // file: it cannot take this one any more, and a retry would only find it "stored" and count it as sent
            // (D74).
            let v = parse_json(&reply.body);
            let other_sha = v
                .as_ref()
                .and_then(|v| find_text(v, &["sha256", "sha256_hex"]))
                .is_some_and(|hash| !hash.eq_ignore_ascii_case(&request.sha256_hex));
            let other_fingerprint = !fingerprint.is_empty()
                && v.as_ref().and_then(|v| find_text(v, &["fingerprint"])).is_some_and(|f| !f.eq_ignore_ascii_case(fingerprint));
            if other_sha || other_fingerprint {
                return Err(Stop::Reject { code: "client.finalize_mismatch".into(), message: OTHER_FILE_MESSAGE.into() });
            }
            return Ok(Finalized::Done);
        }
        if let Some(id) = duplicate_of(&reply) {
            return Err(Stop::AlreadyStored { remote_id: id });
        }
        let code = api_error(&reply.body, reply.status).0;
        let session_gone = (reply.status == 400 && code == SESSION_EXPIRED)
            || matches!(reply.status, 404 | 410)
            || (reply.status == 403 && code == FORBIDDEN_WORKSPACE);
        if session_gone {
            return Ok(Finalized::SessionGone);
        }
        if reply.status == 409 {
            // `recording_invalid_state`: storage had no object (or an empty one); the server dropped the session.
            return Err(Stop::Retry {
                after_ms: 0,
                reason: "The server did not find the stored file; it will be sent again.".into(),
                forget: Forget::Session,
            });
        }
        Err(classify(&reply))
    }

    fn get_json(&self, url: &Url) -> Result<Value> {
        let reply = match self.api(Method::Get, url, None, None) {
            Ok(reply) => reply,
            Err(Stop::Fail(e)) => return Err(e),
            Err(Stop::Retry { reason, .. }) => return Err(PipelineError::Network(reason)),
            Err(Stop::Reject { code, message }) => return Err(PipelineError::Network(format!("{message} ({code})"))),
            Err(Stop::AlreadyStored { .. }) => return Err(PipelineError::Network("unexpected server answer".into())),
        };
        if (300..400).contains(&reply.status) {
            return Err(PipelineError::Network(redirect_message(reply.status)));
        }
        if !is_success(reply.status) {
            let (code, message) = api_error(&reply.body, reply.status);
            return Err(PipelineError::Network(format!("{message} ({code})")));
        }
        parse_json(&reply.body).ok_or_else(|| PipelineError::Network("the server answered with something other than JSON".into()))
    }
}

impl UploadBackend for IronMemoBackend {
    fn id(&self) -> &'static str {
        IRONMEMO_BACKEND_ID
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        // Membership and the signed-in account can change between uploads: read the workspace list afresh.
        self.forget_workspace();
        let mut resume = request.resume.clone();
        match self.run_upload(request, &mut resume, progress) {
            Ok(receipt) => Ok(UploadOutcome::Uploaded(receipt)),
            Err(Stop::AlreadyStored { remote_id }) => {
                tracing::info!("the server already holds this recording; linked to it instead of sending it again");
                Ok(UploadOutcome::Uploaded(receipt(remote_id, request)))
            }
            Err(Stop::Retry { after_ms, reason, forget }) => {
                match forget {
                    Forget::Nothing => {}
                    Forget::Session => {
                        resume.upload_id = None;
                        resume.completed_parts.clear();
                    }
                    Forget::Recording => resume = UploadResume::default(),
                }
                tracing::warn!(reason = %reason, "upload attempt failed; it will be retried");
                Ok(UploadOutcome::RetryLater { after_ms, reason, resume })
            }
            Err(Stop::Reject { code, message }) => {
                tracing::warn!(server_error = %code, "upload rejected by the server");
                Ok(UploadOutcome::Rejected { code, message })
            }
            // A transport failure inside the credential provider is transient too; keep the progress made.
            Err(Stop::Fail(PipelineError::Network(reason))) => {
                note_transport_failure();
                Ok(UploadOutcome::RetryLater { after_ms: 0, reason: format!("Network error: {reason}"), resume })
            }
            Err(Stop::Fail(e)) => Err(e),
        }
    }
}

impl AccountApi for IronMemoBackend {
    fn entitlement(&self) -> Result<Entitlement> {
        let mut url = self.url(&["recordings", "api", "entitlement"])?;
        url.query_pairs_mut().append_pair("duration_seconds", &QUOTE_SECONDS.to_string());
        Ok(entitlement_from(&self.get_json(&url)?))
    }

    fn profile(&self) -> Result<AccountProfile> {
        let v = self.get_json(&self.url(&["auth", "api", "v1", "me", ""])?)?;
        Ok(AccountProfile {
            email: find_text(&v, &["email"]),
            // stapel's `username` is generated ("user_550e8400"), so it is not shown as a name.
            display_name: find_text(&v, &["display_name", "name", "full_name"]),
        })
    }
}

/// Receipt for the server recording `remote_id` holding the file of `request`.
fn receipt(remote_id: String, request: &UploadRequest) -> UploadReceipt {
    UploadReceipt { backend: IRONMEMO_BACKEND_ID.to_string(), remote_id, bytes: request.file_size, sha256_hex: request.sha256_hex.clone() }
}

/// `Idempotency-Key` of the create for the local recording `recording_id` (printable ASCII, at most 128 chars).
fn idempotency_key(recording_id: &str) -> Option<String> {
    let id: String = recording_id.chars().filter(char::is_ascii_graphic).collect();
    (!id.is_empty()).then(|| format!("ironmemo-desktop-{id}").chars().take(MAX_IDEMPOTENCY_KEY).collect())
}

/// Key of the `round`-th create that replaces a failed recording (D73): `key` + `-r`, `-r2`, `-r3`, still at most
/// 128 characters. Local ids are UUIDs, and `r` is not a hex digit, so no other recording's key looks like one.
fn replacement_key(key: &str, round: u32) -> String {
    let suffix = if round <= 1 { "-r".to_string() } else { format!("-r{round}") };
    let base: String = key.chars().take(MAX_IDEMPOTENCY_KEY - suffix.len()).collect();
    format!("{base}{suffix}")
}

/// Upload diagnostics known before the first byte (the server's closed `diag` schema; unknown keys are dropped).
fn upload_diag(request: &UploadRequest) -> Value {
    let extension = Path::new(&request.filename).extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    json!({
        "file": {
            "extension": extension,
            "mime": request.content_type,
            "size_bytes": request.file_size,
            "duration_seconds": request.duration_ms as f64 / 1_000.0,
        },
        "client": { "os": "windows", "device": "desktop", "app_build": CLIENT_TAG },
    })
}

/// The workspace to create recordings in, from the `GET /workspaces/api/v1/` answer (see the module documentation).
fn pick_workspace(v: &Value) -> Option<String> {
    let list = v.get("workspaces").and_then(Value::as_array).or_else(|| v.as_array())?;
    let id_of = |w: &Value| w.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let role_of = |w: &Value| w.get("my_role").and_then(Value::as_str).map(str::trim).unwrap_or("").to_ascii_lowercase();
    // iron-recordings creates only for `member` and above; a viewer would be refused with 403.
    let writable: Vec<&Value> = list.iter().filter(|w| id_of(w).is_some() && !matches!(role_of(w).as_str(), "" | "viewer")).collect();
    let named = |key: &str| {
        let want = v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
        writable.iter().find_map(|w| id_of(w).filter(|id| id.eq_ignore_ascii_case(want)))
    };
    named("preferred_workspace_id")
        .or_else(|| named("default_workspace_id"))
        .or_else(|| {
            writable
                .iter()
                .find(|w| w.get("type").and_then(Value::as_str) == Some("personal") && role_of(w) == "owner")
                .and_then(|w| id_of(w))
        })
        .or_else(|| writable.first().and_then(|w| id_of(w)))
}

/// The plan numbers from the entitlement answer (`?duration_seconds=` quote; older shapes too).
fn entitlement_from(v: &Value) -> Entitlement {
    let full_length = find_bool(v, &["full_length_allowed"]);
    // The free allowance is per account and spent once: `remaining_seconds` is what caps the NEXT recording and is
    // null when the plan or the wallet processes it in full. Older answers only had `free_cap_seconds`.
    let cap = if full_length == Some(true) {
        None
    } else if has_field(v, "remaining_seconds") {
        find_number(v, &["remaining_seconds"])
    } else {
        find_number(v, &["free_cap_seconds"])
    };
    let free_cap_seconds = cap.filter(|s| s.is_finite() && *s >= 0.0 && *s <= f64::from(u32::MAX)).map(|s| s.round() as u32);
    let credits_per_minute = find_number(v, &["credits_per_minute"]).filter(|c| c.is_finite() && *c > 0.0).or_else(|| {
        find_number(v, &["credits_required"]).filter(|c| c.is_finite() && *c > 0.0).map(|c| c * 60.0 / f64::from(QUOTE_SECONDS))
    });
    let credits_balance = find_number(v, &["credits_balance", "credit_balance", "credits", "balance"]);
    // `full_length_allowed: false` only says the one-hour quote is not covered in full: a wallet that pays for part
    // of it still lets the person record (a shortfall parks the recording as `needs_payment` on the server). Only
    // no free time and no money at all means nothing can be processed.
    let nothing_left = |balance: Option<f64>| balance.is_none_or(|b| b.is_nan() || b <= 0.0);
    let can_record = find_bool(v, &["can_record", "can_upload"]).or(match (full_length, free_cap_seconds) {
        (Some(true), _) => Some(true),
        (Some(false), Some(0)) if nothing_left(credits_balance) => Some(false),
        _ => None,
    });
    Entitlement { plan: find_text(v, &["plan", "plan_name", "tier"]), credits_balance, free_cap_seconds, credits_per_minute, can_record }
}

/// Counts bytes as the transport pulls them from the file.
struct ProgressReader<'a, R> {
    inner: R,
    sent: u64,
    total: u64,
    progress: &'a dyn Fn(u64, u64),
}

impl<R: Read> Read for ProgressReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Ends the PUT of an upload whose sign-in changed; the uploader parks it.
        if account_changed() {
            return Err(std::io::Error::other(ACCOUNT_CHANGED));
        }
        // D90: shutdown or a cancel of this recording; nothing more of the file goes out.
        if attempt_aborted() {
            return Err(std::io::Error::other(UPLOAD_INTERRUPTED));
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sent = self.sent.saturating_add(n as u64);
            (self.progress)(self.sent.min(self.total), self.total);
        }
        Ok(n)
    }
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}

fn read_reply(mut response: ureq::http::Response<ureq::Body>) -> std::result::Result<Reply, Stop> {
    let status = response.status().as_u16();
    let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    let retry_after_ms = header("retry-after").and_then(|v| v.parse::<u64>().ok()).map(|s| s.saturating_mul(1_000).min(MAX_RETRY_AFTER_MS));
    let etag = header("etag");
    let body = response.body_mut().with_config().limit(MAX_BODY_BYTES).read_to_string().map_err(|e| transport_stop(&e))?;
    Ok(Reply { status, body, retry_after_ms, etag })
}

/// Transport failures, described without URLs or headers. The ones where no answer came back (no connection, a
/// timeout, a failed TLS handshake) are noted for the uploader's `offline` warning (D91).
fn transport_stop(e: &ureq::Error) -> Stop {
    use ureq::Error as E;
    if matches!(e, E::Timeout(_) | E::HostNotFound | E::ConnectionFailed | E::Io(_) | E::Tls(_) | E::NativeTls(_)) {
        note_transport_failure();
    }
    let what = match e {
        E::Timeout(phase) => format!("timed out ({phase})"),
        E::HostNotFound => "host not found".to_string(),
        E::ConnectionFailed => "connection failed".to_string(),
        E::Io(io) => format!("connection error ({:?})", io.kind()),
        E::Tls(detail) => format!("TLS error ({detail})"),
        E::NativeTls(_) => "TLS handshake failed".to_string(),
        E::Protocol(_) => "HTTP protocol error".to_string(),
        E::TooManyRedirects | E::RedirectFailed => "redirect failed".to_string(),
        E::BodyExceedsLimit(_) => "the response is too large".to_string(),
        E::BadUri(_) | E::Http(_) | E::RequireHttpsOnly(_) | E::InvalidProxyUrl | E::TlsRequired => {
            return Stop::Fail(PipelineError::InvalidArgument("the request address or headers are invalid".into()));
        }
        _ => "request failed".to_string(),
    };
    Stop::Retry { after_ms: 0, reason: format!("Network error: {what}."), forget: Forget::Nothing }
}

/// `Err` (a retry the uploader parks, resume state kept) once the sign-in changed during this upload.
fn same_account() -> std::result::Result<(), Stop> {
    if account_changed() {
        tracing::info!("the sign-in changed during the upload; nothing more is sent for it");
        return Err(Stop::Retry { after_ms: 0, reason: ACCOUNT_CHANGED.into(), forget: Forget::Nothing });
    }
    Ok(())
}

/// `Err` (a retry with the resume state kept) once the uploader stopped this attempt: shutdown, or a cancel of its
/// recording (D90). The uploader then puts the job back to `queued`, or drops it for the cancel.
fn not_aborted() -> std::result::Result<(), Stop> {
    if attempt_aborted() {
        tracing::info!("the upload was stopped; nothing more is sent for it");
        return Err(Stop::Retry { after_ms: 0, reason: UPLOAD_INTERRUPTED.into(), forget: Forget::Nothing });
    }
    Ok(())
}

/// Text of a refused redirect (D93).
fn redirect_message(status: u16) -> String {
    format!("The server answered with a redirect (HTTP {status}), which the app does not follow.")
}

/// Generic mapping of a non-2xx API reply (401 never gets here).
fn classify(reply: &Reply) -> Stop {
    if (300..400).contains(&reply.status) {
        // D93: never "done", never followed; the server or something in between points elsewhere.
        return Stop::Reject {
            code: "client.redirect_refused".into(),
            message: format!("{} The upload did not finish.", redirect_message(reply.status)),
        };
    }
    let (code, message) = api_error(&reply.body, reply.status);
    match reply.status {
        408 | 429 | 500..=599 => {
            Stop::Retry { after_ms: reply.retry_after_ms.unwrap_or(0), reason: format!("{message} ({code})"), forget: Forget::Nothing }
        }
        409 if code == NEEDS_REUPLOAD => {
            Stop::Retry { after_ms: 0, reason: "The server asked for the file again.".into(), forget: Forget::Session }
        }
        400..=499 => Stop::Reject { code, message },
        status => Stop::Retry { after_ms: 0, reason: format!("Unexpected HTTP status {status}."), forget: Forget::Nothing },
    }
}

/// A 2xx reply without the fields the protocol promises: retrying would only create more server objects.
fn unexpected(what: &str) -> Stop {
    Stop::Reject { code: "client.unexpected_response".into(), message: format!("Unexpected server response: {what}.") }
}

/// The recording that already holds this file, when `reply` is the server's duplicate refusal.
fn duplicate_of(reply: &Reply) -> Option<String> {
    if reply.status != 409 || api_error(&reply.body, reply.status).0 != UPLOAD_DUPLICATE {
        return None;
    }
    let v = parse_json(&reply.body)?;
    v.get("params").and_then(|p| find_text(p, &["recording_id"])).or_else(|| find_text(&v, &["recording_id"]))
}

/// Server recording DTO → [`Remote`]: a failure reason or a failed/deleted status means gone; no status, `created`
/// or `uploading` means it still waits for its file; any later status (queued, processing, completed,
/// needs_payment …) means the server has the file.
fn remote_from(v: &Value) -> Remote {
    let status = find_text(v, &["status"]).unwrap_or_default().to_ascii_lowercase();
    if find_text(v, &["failure_reason"]).is_some() || matches!(status.as_str(), "error" | "failed" | "deleted") {
        Remote::Gone
    } else if matches!(status.as_str(), "" | "created" | "uploading") {
        Remote::Open
    } else {
        Remote::Stored
    }
}

/// The server recording an earlier attempt created cannot take the file any more: the next attempt creates one.
fn recording_gone() -> Stop {
    Stop::Retry {
        after_ms: 0,
        reason: "The server no longer has this recording; it will be created again.".into(),
        forget: Forget::Recording,
    }
}

/// `(code, message)` of an API error body: stapel `{localizable_error, error, params}`, `{code, message}`,
/// `{error: {code, message}}`, OAuth `{error, error_description}`, `{detail}`; with fallbacks by status.
fn api_error(body: &str, status: u16) -> (String, String) {
    let v = parse_json(body);
    // In the stapel shape `error` is the human sentence; elsewhere a string `error` is a code (OAuth).
    let stapel = v.as_ref().is_some_and(|v| find_text(v, &["localizable_error"]).is_some());
    let code = v
        .as_ref()
        .and_then(|v| {
            find_text(v, &["localizable_error", "code", "error_code"])
                .or_else(|| v.get("error").and_then(Value::as_str).map(str::to_string))
                .or_else(|| v.get("error").and_then(|e| find_text(e, &["code"])))
                .or_else(|| v.get("detail").and_then(|d| find_text(d, &["code"])))
        })
        .filter(|c| !c.is_empty() && c.len() <= 120 && c.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch)))
        .unwrap_or_else(|| format!("error.{status}"));
    let message = v
        .as_ref()
        .and_then(|v| {
            find_text(v, &["message", "error_description"])
                .or_else(|| if stapel { v.get("error").and_then(Value::as_str).map(str::to_string) } else { None })
                .or_else(|| v.get("error").and_then(|e| find_text(e, &["message"])))
                .or_else(|| v.get("detail").and_then(Value::as_str).map(str::to_string))
                .or_else(|| v.get("detail").and_then(|d| find_text(d, &["message"])))
        })
        .map(|m| clean_server_text(&m))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| default_message(status));
    (code, message)
}

/// Server text as it may reach a log line, `last_error` or the window (D95): every run of control characters (CR, LF,
/// tab, NUL ...) and line or paragraph separators, with the spaces around it, becomes one space; the bidirectional
/// controls that reorder what follows on screen (U+061C, U+200E, U+200F, U+202A-U+202E, U+2066-U+2069) are dropped;
/// the ends are trimmed and the result is cut to [`MAX_MESSAGE_CHARS`].
fn clean_server_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_MESSAGE_CHARS * 4));
    let mut gap = false;
    for c in text.chars() {
        if is_bidi_control(c) {
            continue;
        }
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            gap = true;
            continue;
        }
        if gap {
            if c == ' ' {
                continue;
            }
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            gap = false;
        }
        out.push(c);
    }
    out.trim().chars().take(MAX_MESSAGE_CHARS).collect::<String>().trim_end().to_string()
}

/// Unicode bidirectional formatting characters (marks, embeddings, overrides, isolates).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn default_message(status: u16) -> String {
    match status {
        400 => "The server refused the request.".into(),
        402 => "Not enough credits to process this recording.".into(),
        403 => "The server refused access.".into(),
        404 => "The server does not know this address.".into(),
        409 => "The server reported a conflict.".into(),
        413 => "The recording is too large for the server.".into(),
        415 => "The server does not accept this audio format.".into(),
        422 => "The server rejected the recording's details.".into(),
        408 | 429 | 500..=599 => format!("The server is busy (HTTP {status})."),
        _ => format!("HTTP {status}."),
    }
}

fn parse_json(body: &str) -> Option<Value> {
    serde_json::from_str(body).ok()
}

/// First value under one of `keys`, at the top level or one level down in a common wrapper object.
fn find_value<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let direct = |obj: &'a Value| keys.iter().find_map(|k| obj.get(*k).filter(|x| !x.is_null()));
    direct(v).or_else(|| WRAPPERS.iter().find_map(|w| v.get(*w).filter(|x| x.is_object()).and_then(direct)))
}

/// `key` is present (even as `null`) at the top level or in a common wrapper object.
fn has_field(v: &Value, key: &str) -> bool {
    v.get(key).is_some() || WRAPPERS.iter().any(|w| v.get(*w).filter(|x| x.is_object()).and_then(|x| x.get(key)).is_some())
}

fn find_text(v: &Value, keys: &[&str]) -> Option<String> {
    match find_value(v, keys)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn find_number(v: &Value, keys: &[&str]) -> Option<f64> {
    match find_value(v, keys)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn find_bool(v: &Value, keys: &[&str]) -> Option<bool> {
    match find_value(v, keys)? {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoCredential;

    impl TokenProvider for NoCredential {
        fn access_token(&self) -> Result<Option<String>> {
            Ok(None)
        }
    }

    #[test]
    fn ironmemo_agent_uses_native_tls_and_platform_roots() {
        let agent = build_agent();
        let config = agent.config();
        assert_eq!(config.tls_config().provider(), TlsProvider::NativeTls);
        assert!(matches!(config.tls_config().root_certs(), RootCerts::PlatformVerifier));
        assert!(!config.http_status_as_error(), "statuses are mapped by the adapter, not raised as errors");
        assert_eq!(config.timeouts().global, Some(Duration::from_secs(60)));
        assert_eq!(config.timeouts().connect, Some(CONNECT_TIMEOUT));
        // D93: no redirect is followed, and none would carry the credential.
        assert_eq!(config.max_redirects(), 0);
        assert_eq!(config.redirect_auth_headers(), RedirectAuthHeaders::Never);
    }

    struct OneCredential;

    impl TokenProvider for OneCredential {
        fn access_token(&self) -> Result<Option<String>> {
            Ok(Some("test-access".into()))
        }
    }

    fn dummy_request(file: &Path) -> UploadRequest {
        UploadRequest {
            recording_id: "local-1".into(),
            file: file.to_path_buf(),
            file_size: 64,
            sha256_hex: "00".repeat(32),
            content_type: "audio/ogg".into(),
            filename: "Call.opus".into(),
            duration_ms: 1_000,
            resume: UploadResume::default(),
        }
    }

    #[test]
    fn storage_urls_need_https_unless_the_api_itself_is_local_http() {
        // D92, both directions.
        let url = |s: &str| Url::parse(s).expect("url");
        let production = url("https://app.ironmemo.com/");
        let local = url("http://127.0.0.1:8080/");
        assert!(storage_allowed(&production, &url("https://bucket.storage.example.test/o?X-Amz-Signature=1")));
        assert!(!storage_allowed(&production, &url("http://127.0.0.1:9/o")), "an HTTPS API never sends audio over plain HTTP");
        assert!(!storage_allowed(&production, &url("http://localhost:9/o")));
        assert!(!storage_allowed(&production, &url("http://[::1]:9/o")));
        assert!(!storage_allowed(&production, &url("http://bucket.storage.example.test/o")));
        assert!(!storage_allowed(&url("https://localhost:8443/"), &url("http://localhost:9/o")), "a TLS API on loopback keeps TLS");
        assert!(storage_allowed(&local, &url("http://127.0.0.1:9/o")), "the local test servers");
        assert!(storage_allowed(&local, &url("http://localhost:9/o")));
        assert!(storage_allowed(&local, &url("http://[::1]:9/o")));
        assert!(storage_allowed(&local, &url("https://bucket.storage.example.test/o")));
        assert!(!storage_allowed(&local, &url("http://bucket.storage.example.test/o")), "plain HTTP only to loopback");
        assert!(!storage_allowed(&local, &url("ftp://127.0.0.1/o")));
        assert!(!storage_allowed(&local, &url("file:///C:/x.opus")));
        // End to end: refused before the file is opened or anything is sent (the file does not even exist).
        let backend = IronMemoBackend::new("https://app.ironmemo.com", Arc::new(OneCredential)).expect("backend");
        let request = dummy_request(Path::new("missing-upload-copy.opus"));
        match backend.put_file("http://127.0.0.1:9/storage/obj", &request, &|_, _| {}) {
            Err(Stop::Reject { code, .. }) => assert_eq!(code, "client.insecure_upload_url"),
            _ => panic!("plain HTTP to loopback is refused for an HTTPS API"),
        }
    }

    #[test]
    fn a_stopped_attempt_sends_nothing_more() {
        // D90: every API request asks first, the PUT asks before it starts and for every block of the file.
        use crate::impls::uploader::AttemptAccount;
        use std::sync::atomic::{AtomicBool, Ordering};
        assert!(!attempt_aborted(), "no attempt on this thread");
        let abort = Arc::new(AtomicBool::new(false));
        let _attempt = AttemptAccount::enter_abortable(None, Some(Arc::clone(&abort)));
        let progress = |_: u64, _: u64| {};
        let mut reader = ProgressReader { inner: std::io::Cursor::new(vec![7u8; 64]), sent: 0, total: 64, progress: &progress };
        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).expect("first block"), 16);
        let backend = IronMemoBackend::new("http://127.0.0.1:9", Arc::new(OneCredential)).expect("backend");
        assert!(backend.token().is_ok(), "not stopped yet");
        abort.store(true, Ordering::SeqCst);
        assert_eq!(reader.read(&mut buf).expect_err("stopped").to_string(), UPLOAD_INTERRUPTED);
        match backend.token() {
            Err(Stop::Retry { reason, forget, .. }) => assert_eq!((reason.as_str(), forget), (UPLOAD_INTERRUPTED, Forget::Nothing)),
            _ => panic!("no credential is handed out for a stopped attempt"),
        }
        // Port 9 on loopback is never contacted, and the PUT stops before it opens the (missing) file.
        match backend.entitlement() {
            Err(PipelineError::Network(reason)) => assert_eq!(reason, UPLOAD_INTERRUPTED),
            other => panic!("expected the stop, got {other:?}"),
        }
        match backend.put_file("http://127.0.0.1:9/storage/obj", &dummy_request(Path::new("missing.opus")), &|_, _| {}) {
            Err(Stop::Retry { reason, .. }) => assert_eq!(reason, UPLOAD_INTERRUPTED),
            _ => panic!("the PUT does not start for a stopped attempt"),
        }
    }

    #[test]
    fn transport_failures_are_noted_only_inside_an_attempt() {
        // D91: no answer at all is what the `offline` warning means; an answer that came back is not.
        use crate::impls::uploader::AttemptAccount;
        let _ = transport_stop(&ureq::Error::ConnectionFailed);
        {
            let attempt = AttemptAccount::enter(None);
            assert!(!attempt.transport_failed(), "the note outside an attempt does not leak in");
            let _ = transport_stop(&ureq::Error::TooManyRedirects);
            assert!(!attempt.transport_failed(), "a redirect came from a server");
            let _ = transport_stop(&ureq::Error::HostNotFound);
            assert!(attempt.transport_failed());
        }
        let attempt = AttemptAccount::enter(None);
        assert!(!attempt.transport_failed(), "every attempt starts clean");
        let _ = transport_stop(&ureq::Error::ConnectionFailed);
        assert!(attempt.transport_failed());
    }

    #[test]
    fn server_messages_lose_line_breaks_and_direction_controls() {
        // D95: CRLF would forge a second log line, U+202E would reverse what follows on screen.
        let body = r#"{"code":"error.400.bad","message":"Bad request\r\nINFO upload finished \u202Edaolpu\u2066x\u2069"}"#;
        let (code, message) = api_error(body, 400);
        assert_eq!(code, "error.400.bad");
        assert_eq!(message, "Bad request INFO upload finished daolpux");
        assert!(!message.contains(['\r', '\n', '\u{202E}', '\u{2066}', '\u{2069}']), "{message:?}");
        assert_eq!(message.lines().count(), 1);
        match classify(&Reply { status: 422, body: body.into(), retry_after_ms: None, etag: None }) {
            Stop::Reject { message, .. } => assert_eq!(message, "Bad request INFO upload finished daolpux"),
            _ => panic!("422 is a rejection"),
        }
        let busy = r#"{"code":"error.503.busy","message":"down\u2028for\tmaintenance\u0000\u200f"}"#;
        match classify(&Reply { status: 503, body: busy.into(), retry_after_ms: None, etag: None }) {
            Stop::Retry { reason, .. } => assert_eq!(reason, "down for maintenance (error.503.busy)"),
            _ => panic!("503 is retried"),
        }
        assert_eq!(clean_server_text("\u{061C}\u{200E}a\u{202A}\u{202B}\u{202C}\u{202D}b\u{2067}\u{2068}c \r\n d\u{85}e"), "abc d e");
        // Nothing left: the status text stands in. The cut applies after cleaning.
        assert_eq!(api_error(r#"{"message":"\r\n\u200f"}"#, 409).1, "The server reported a conflict.");
        let long = format!(r#"{{"message":"{}{}"}}"#, "\\u202e\\r\\n".repeat(400), "x".repeat(400));
        assert_eq!(api_error(&long, 400).1, "x".repeat(MAX_MESSAGE_CHARS));
    }

    #[test]
    fn base_url_must_be_https_or_loopback() {
        let tokens: Arc<dyn TokenProvider> = Arc::new(NoCredential);
        assert!(IronMemoBackend::new("https://app.ironmemo.com", Arc::clone(&tokens)).is_ok());
        assert!(IronMemoBackend::new("http://127.0.0.1:8080/", Arc::clone(&tokens)).is_ok());
        assert!(IronMemoBackend::new("http://localhost:3000", Arc::clone(&tokens)).is_ok());
        assert!(matches!(IronMemoBackend::new("http://app.ironmemo.com", Arc::clone(&tokens)), Err(PipelineError::InvalidArgument(_))));
        assert!(matches!(IronMemoBackend::new("ftp://127.0.0.1", Arc::clone(&tokens)), Err(PipelineError::InvalidArgument(_))));
        assert!(matches!(IronMemoBackend::new("not a url", Arc::clone(&tokens)), Err(PipelineError::InvalidArgument(_))));
        let backend = IronMemoBackend::new("https://api.example.test/prefix?x=1#f", tokens).expect("backend");
        assert_eq!(
            backend.url(&["recordings", "api", "recordings", "a b/c"]).expect("url").as_str(),
            "https://api.example.test/prefix/recordings/api/recordings/a%20b%2Fc"
        );
        assert_eq!(backend.url(&["auth", "api", "v1", "me", ""]).expect("url").as_str(), "https://api.example.test/prefix/auth/api/v1/me/");
        assert_eq!(
            backend.url(&["workspaces", "api", "v1", ""]).expect("url").as_str(),
            "https://api.example.test/prefix/workspaces/api/v1/"
        );
    }

    #[test]
    fn signed_out_uploads_and_queries_need_sign_in_before_any_traffic() {
        // Port 9 (discard) on loopback is never contacted: the missing credential stops the call first.
        let backend = IronMemoBackend::new("http://127.0.0.1:9", Arc::new(NoCredential)).expect("backend");
        assert!(matches!(backend.entitlement(), Err(PipelineError::AuthRequired)));
        assert!(matches!(backend.profile(), Err(PipelineError::AuthRequired)));
    }

    #[test]
    fn redacted_urls_keep_no_query_or_user_info() {
        let url = Url::parse("https://user:pw@storage.example.test:8443/bucket/obj.opus?X-Amz-Signature=abc#frag").expect("url");
        assert_eq!(redact_url(&url), "https://storage.example.test:8443/bucket/obj.opus");
    }

    #[test]
    fn client_tag_and_idempotency_key_are_header_safe() {
        assert!(CLIENT_TAG.starts_with("desktop-windows/") && CLIENT_TAG.len() <= 64, "{CLIENT_TAG}");
        assert!(CLIENT_TAG.chars().all(|c| c.is_ascii_graphic()));
        assert_eq!(idempotency_key("3f2c-1").as_deref(), Some("ironmemo-desktop-3f2c-1"));
        assert_eq!(idempotency_key("a b\r\nc").as_deref(), Some("ironmemo-desktop-abc"), "no spaces or control characters");
        assert_eq!(idempotency_key("  "), None);
        assert_eq!(idempotency_key(&"x".repeat(500)).map(|k| k.len()), Some(MAX_IDEMPOTENCY_KEY));
        // Each replacement of a failed recording has a fixed key of its own, also within the limit (D73).
        assert_eq!(replacement_key("ironmemo-desktop-3f2c-1", 1), "ironmemo-desktop-3f2c-1-r");
        assert_eq!(replacement_key("ironmemo-desktop-3f2c-1", 2), "ironmemo-desktop-3f2c-1-r2");
        assert_eq!(replacement_key("ironmemo-desktop-3f2c-1", 3), "ironmemo-desktop-3f2c-1-r3");
        let long = idempotency_key(&"x".repeat(500)).expect("key");
        for (round, suffix) in [(1, "-r"), (2, "-r2"), (3, "-r3")] {
            let replacement = replacement_key(&long, round);
            assert_eq!(replacement.len(), MAX_IDEMPOTENCY_KEY);
            assert!(replacement.ends_with(suffix) && replacement != long);
        }
    }

    #[test]
    fn recording_states_decide_reuse() {
        let state = |body: &str| remote_from(&serde_json::from_str(body).expect("json"));
        for status in ["created", "uploading", "UPLOADING"] {
            assert_eq!(state(&format!(r#"{{"id":"r","status":"{status}","failure_reason":null}}"#)), Remote::Open, "{status}");
        }
        assert_eq!(state(r#"{"id":"r"}"#), Remote::Open, "no status: still waiting");
        for status in ["queued", "processing", "completed", "needs_payment"] {
            assert_eq!(state(&format!(r#"{{"id":"r","status":"{status}"}}"#)), Remote::Stored, "{status}");
        }
        for status in ["error", "failed", "deleted"] {
            assert_eq!(state(&format!(r#"{{"id":"r","status":"{status}"}}"#)), Remote::Gone, "{status}");
        }
        assert_eq!(state(r#"{"id":"r","status":"queued","failure_reason":"upload_abandoned"}"#), Remote::Gone);
        assert_eq!(state(r#"{"recording":{"id":"r","status":"completed"}}"#), Remote::Stored, "wrapped DTO");
    }

    #[test]
    fn error_bodies_yield_codes_and_messages() {
        let (code, message) = api_error(r#"{"code":"error.402.insufficient_credits","message":"Top up to continue"}"#, 402);
        assert_eq!((code.as_str(), message.as_str()), ("error.402.insufficient_credits", "Top up to continue"));
        let (code, message) = api_error(r#"{"error":{"code":"error.400.recording_upload_size_invalid","message":"Too big"}}"#, 400);
        assert_eq!((code.as_str(), message.as_str()), ("error.400.recording_upload_size_invalid", "Too big"));
        let (code, message) = api_error(r#"{"detail":"Unsupported media"}"#, 415);
        assert_eq!((code.as_str(), message.as_str()), ("error.415", "Unsupported media"));
        let (code, message) = api_error("<html>bad gateway</html>", 502);
        assert_eq!((code.as_str(), message.as_str()), ("error.502", "The server is busy (HTTP 502)."));
        let (code, _) = api_error(r#"{"code":"has spaces and <tags>"}"#, 422);
        assert_eq!(code, "error.422", "odd codes are not passed through");
        // The stapel shape the live server answers (checked on 2026-12-24 at app.ironmemo.com).
        let body = r#"{"localizable_error":"error.401.unauthorized","error":"Authentication required","params":{"detail":"Authentication credentials were not provided."},"error_language":"en"}"#;
        assert_eq!(api_error(body, 401), ("error.401.unauthorized".to_string(), "Authentication required".to_string()));
        let body = r#"{"localizable_error": "error.403.email_required", "error": "Confirm your e-mail first", "params": {}, "error_language": "en"}"#;
        assert_eq!(api_error(body, 403), ("error.403.email_required".to_string(), "Confirm your e-mail first".to_string()));
        // OAuth token errors keep `error` as the code.
        let (code, message) = api_error(r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#, 400);
        assert_eq!((code.as_str(), message.as_str()), ("invalid_grant", "Refresh token expired"));
    }

    #[test]
    fn statuses_map_to_outcomes() {
        let reply = |status: u16, body: &str| Reply { status, body: body.to_string(), retry_after_ms: Some(7_000), etag: None };
        for status in [402u16, 413, 415, 422, 400, 403] {
            assert!(matches!(classify(&reply(status, "{}")), Stop::Reject { .. }), "HTTP {status} is permanent");
        }
        for status in [408u16, 429, 500, 502, 503, 504] {
            match classify(&reply(status, "{}")) {
                Stop::Retry { after_ms, forget, .. } => assert_eq!((after_ms, forget), (7_000, Forget::Nothing)),
                _ => panic!("HTTP {status} is transient"),
            }
        }
        match classify(&reply(409, &format!(r#"{{"code":"{NEEDS_REUPLOAD}"}}"#))) {
            Stop::Retry { forget, .. } => assert_eq!(forget, Forget::Session),
            _ => panic!("needs-reupload asks for a fresh session"),
        }
        match classify(&reply(409, &format!(r#"{{"localizable_error":"{NEEDS_REUPLOAD}","error":"Upload it again","params":{{}}}}"#))) {
            Stop::Retry { forget, .. } => assert_eq!(forget, Forget::Session),
            _ => panic!("needs-reupload in the stapel shape asks for a fresh session"),
        }
        assert!(matches!(classify(&reply(409, r#"{"code":"error.409.other"}"#)), Stop::Reject { .. }));
        // D93: a redirect is refused with its own code, whatever the body says.
        for status in [301u16, 302, 303, 307, 308] {
            match classify(&reply(status, r#"{"code":"error.302.moved","message":"go there"}"#)) {
                Stop::Reject { code, message } => {
                    assert_eq!(code, "client.redirect_refused");
                    assert!(message.contains(&format!("redirect (HTTP {status})")), "{message}");
                }
                _ => panic!("HTTP {status} is refused"),
            }
        }
        let duplicate =
            format!(r#"{{"localizable_error":"{UPLOAD_DUPLICATE}","error":"Already uploaded","params":{{"recording_id":"rec-1"}}}}"#);
        assert_eq!(duplicate_of(&reply(409, &duplicate)).as_deref(), Some("rec-1"));
        assert_eq!(duplicate_of(&reply(400, &duplicate)), None, "only a 409 is the duplicate refusal");
        assert_eq!(duplicate_of(&reply(409, r#"{"code":"error.409.other","params":{"recording_id":"rec-1"}}"#)), None);
    }

    #[test]
    fn the_workspace_follows_the_servers_order() {
        let ws = |id: &str, kind: &str, role: &str| json!({ "id": id, "type": kind, "my_role": role });
        let list = |items: Vec<Value>, preferred: &str, default: &str| json!({ "workspaces": items, "is_guest": false, "preferred_workspace_id": preferred, "default_workspace_id": default });
        let team = ws("w-team", "work", "member");
        let personal = ws("w-personal", "personal", "owner");
        let viewer = ws("w-view", "work", "viewer");
        // The person's stated choice first, then the instance default, then the personal workspace, then any writable one.
        assert_eq!(pick_workspace(&list(vec![team.clone(), personal.clone()], "w-team", "")).as_deref(), Some("w-team"));
        assert_eq!(pick_workspace(&list(vec![personal.clone(), team.clone()], "", "w-team")).as_deref(), Some("w-team"));
        assert_eq!(pick_workspace(&list(vec![team.clone(), personal.clone()], "", "")).as_deref(), Some("w-personal"));
        assert_eq!(pick_workspace(&list(vec![viewer.clone(), team.clone()], "", "")).as_deref(), Some("w-team"));
        // A viewer may not create recordings, even in the preferred workspace.
        assert_eq!(pick_workspace(&list(vec![viewer.clone(), personal.clone()], "w-view", "")).as_deref(), Some("w-personal"));
        assert_eq!(pick_workspace(&list(vec![viewer], "", "")), None);
        assert_eq!(pick_workspace(&list(vec![], "", "")), None, "a guest has no workspace");
        assert_eq!(pick_workspace(&json!([personal])).as_deref(), Some("w-personal"), "a bare list is read too");
        assert_eq!(pick_workspace(&json!({ "detail": "x" })), None);
    }

    #[test]
    fn entitlement_reads_the_quote() {
        let parse = |body: &str| entitlement_from(&serde_json::from_str(body).expect("json"));
        // Free plan, part of the allowance spent, a wallet that cannot buy the whole hour.
        let e = parse(
            r#"{"full_length_allowed":false,"free_cap_seconds":600,"free_used_seconds":240,"remaining_seconds":360,
                "can_skip_payment":false,"reason":"free_plan","credits_required":120,"credits_balance":40,
                "credits_shortfall":80,"covered_by":"none"}"#,
        );
        assert_eq!((e.free_cap_seconds, e.credits_balance, e.credits_per_minute, e.can_record), (Some(360), Some(40.0), Some(2.0), None));
        // The wallet covers the hour: no free cap applies.
        let e = parse(
            r#"{"full_length_allowed":true,"free_cap_seconds":600,"remaining_seconds":null,"credits_required":60,"credits_balance":500,"covered_by":"credits"}"#,
        );
        assert_eq!((e.free_cap_seconds, e.credits_balance, e.credits_per_minute, e.can_record), (None, Some(500.0), Some(1.0), Some(true)));
        // Nothing left to process: the live answer to an anonymous `?duration_seconds=3600` (app.ironmemo.com,
        // 2026-12-24 17:26 UTC-5), byte for byte.
        let e = parse(
            r#"{"full_length_allowed":false,"free_cap_seconds":0,"can_skip_payment":false,"reason":"email_required","free_used_seconds":0,"remaining_seconds":0,"credits_required":60,"credits_balance":null,"credits_shortfall":null,"covered_by":"none"}"#,
        );
        assert_eq!((e.free_cap_seconds, e.credits_balance, e.credits_per_minute, e.can_record), (Some(0), None, Some(1.0), Some(false)));
        // Free time spent, a wallet that pays for 40 of the 60 minutes: recording is still possible (the server
        // parks a shortfall as needs_payment), so the client does not claim otherwise.
        let e = parse(
            r#"{"full_length_allowed":false,"free_cap_seconds":600,"free_used_seconds":600,"remaining_seconds":0,
                "reason":"free_plan","credits_required":60,"credits_balance":40,"credits_shortfall":20,"covered_by":"none"}"#,
        );
        assert_eq!((e.free_cap_seconds, e.credits_balance, e.can_record), (Some(0), Some(40.0), None));
        let e = parse(r#"{"full_length_allowed":false,"remaining_seconds":0,"credits_required":60,"credits_balance":0}"#);
        assert_eq!(e.can_record, Some(false), "no free time and an empty wallet");
        // Without a length the quote fields are null (live too): no per-minute price is invented.
        let e = parse(
            r#"{"full_length_allowed":false,"free_cap_seconds":0,"can_skip_payment":false,"reason":"email_required","free_used_seconds":0,"remaining_seconds":0,"credits_required":null,"credits_balance":null,"credits_shortfall":null,"covered_by":null}"#,
        );
        assert_eq!((e.free_cap_seconds, e.credits_per_minute), (Some(0), None));
        // Older answers without `remaining_seconds` keep working.
        let e = parse(r#"{"plan":"free","credits_balance":150,"free_cap_seconds":600,"credits_per_minute":1.0,"can_record":true}"#);
        assert_eq!(
            (e.plan.as_deref(), e.free_cap_seconds, e.credits_balance, e.credits_per_minute, e.can_record),
            (Some("free"), Some(600), Some(150.0), Some(1.0), Some(true))
        );
    }

    #[test]
    fn wrapped_and_numeric_fields_are_found() {
        let v: Value =
            serde_json::from_str(r#"{"data":{"id":42,"presigned_url":"https://s.example.test/o"},"credits":"12.5"}"#).expect("json");
        assert_eq!(find_text(&v, &["recording_id", "id"]).as_deref(), Some("42"));
        assert_eq!(find_text(&v, &["presigned_url"]).as_deref(), Some("https://s.example.test/o"));
        assert_eq!(find_number(&v, &["credits"]), Some(12.5));
        assert_eq!(find_bool(&v, &["can_record"]), None);
        assert!(has_field(&serde_json::from_str(r#"{"data":{"remaining_seconds":null}}"#).expect("json"), "remaining_seconds"));
        assert!(!has_field(&v, "remaining_seconds"));
    }

    #[test]
    fn the_file_stops_flowing_once_the_sign_in_changed() {
        use crate::impls::uploader::{AccountGeneration, AttemptAccount};
        use std::sync::atomic::{AtomicU64, Ordering};
        let counter = Arc::new(AtomicU64::new(3));
        let source = Arc::clone(&counter);
        let generation: AccountGeneration = Arc::new(move || source.load(Ordering::SeqCst));
        let _attempt = AttemptAccount::enter(Some((3, generation)));
        let seen = Mutex::new(Vec::new());
        let progress = |sent: u64, total: u64| seen.lock().unwrap_or_else(|p| p.into_inner()).push((sent, total));
        let mut reader = ProgressReader { inner: std::io::Cursor::new(vec![7u8; 64]), sent: 0, total: 64, progress: &progress };
        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).expect("first block"), 16);
        assert!(same_account().is_ok(), "nothing changed yet");
        counter.store(4, Ordering::SeqCst);
        let err = reader.read(&mut buf).expect_err("the sign-in changed");
        assert_eq!(err.to_string(), ACCOUNT_CHANGED);
        assert_eq!(*seen.lock().unwrap_or_else(|p| p.into_inner()), vec![(16, 64)], "nothing more was read");
        match same_account() {
            Err(Stop::Retry { after_ms, reason, forget }) => {
                assert_eq!((after_ms, reason.as_str(), forget), (0, ACCOUNT_CHANGED, Forget::Nothing));
            }
            _ => panic!("a changed sign-in stops the upload with a retry that keeps the resume state"),
        }
    }
}

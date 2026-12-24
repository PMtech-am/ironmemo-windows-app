//! IronMemo API adapter (PROTOCOL.md §1–1.3, docs/02 §2.1–2.3): the simple upload path (create recording →
//! upload session → presigned PUT → finalize with `file_size_bytes`) and the account queries.
//!
//! * HTTPS only; plain HTTP is accepted for loopback hosts (local test servers).
//! * The access token goes only into the `Authorization` header of API requests: never to the storage host,
//!   never into logs, errors or events. Presigned URLs are logged as scheme + host + path only.
//! * Status mapping: 401 → [`PipelineError::AuthRequired`] (after one retry when the provider hands out a
//!   refreshed credential); 402/413/415/422 and the other 4xx → [`UploadOutcome::Rejected`] with the server's
//!   error code; 408/429/5xx and transport errors → [`UploadOutcome::RetryLater`] (honouring `Retry-After`).
//!   `error.409.recording_needs_reupload` and an expired upload session → retry with a fresh session.
//! * Resume: the server recording id, the upload session and the stored file (as part 1 with its SHA-256) are
//!   reported in [`UploadResume`], so a retry never creates a second server recording and never re-sends a
//!   file that storage already accepted (it repeats `finalize` only).
//! * Timeouts: connect 15 s; API calls 60 s in total; the audio PUT has no total limit (big files on slow
//!   links) but every transport read or write must progress within 60 s.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::Url;

use crate::{
    AccountApi, AccountProfile, CompletedPart, Entitlement, PipelineError, Result, TokenProvider, UploadBackend, UploadOutcome,
    UploadReceipt, UploadRequest, UploadResume,
};

/// Backend id used in upload jobs.
pub const IRONMEMO_BACKEND_ID: &str = "ironmemo";
/// Source tag sent with new server recordings.
pub const SOURCE_TAG: &str = "desktop-windows";
/// Server code that asks for the file again.
pub const NEEDS_REUPLOAD: &str = "error.409.recording_needs_reupload";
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

/// The only place an HTTP agent is built (docs/04 §10.3): our ureq has `native-tls` without the default
/// rustls provider, so the TLS provider and the root store must be chosen explicitly (Windows schannel and
/// the OS trust store); the defaults would fail every HTTPS request.
fn build_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .http_status_as_error(false)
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

/// HTTPS, or HTTP to a loopback host.
fn transport_allowed(url: &Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => return false,
    };
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}

/// [`UploadBackend`] (id `"ironmemo"`) and [`AccountApi`] against the IronMemo API.
pub struct IronMemoBackend {
    agent: ureq::Agent,
    base: Url,
    tokens: Arc<dyn TokenProvider>,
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
    Retry { after_ms: u64, reason: String, forget: Forget },
    Reject { code: String, message: String },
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
        Ok(Self { agent: build_agent(), base, tokens })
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

    fn token(&self) -> std::result::Result<String, Stop> {
        match self.tokens.access_token()? {
            Some(t) if !t.trim().is_empty() => Ok(t),
            _ => Err(Stop::Fail(PipelineError::AuthRequired)),
        }
    }

    /// One API request with the bearer credential; on 401 one more try if the provider refreshed it.
    fn api(&self, method: Method, url: &Url, body: Option<&Value>) -> std::result::Result<Reply, Stop> {
        let first = self.token()?;
        let reply = self.send_api(method, url, &first, body)?;
        if reply.status != 401 {
            return Ok(reply);
        }
        let second = self.token()?;
        if second == first {
            return Err(Stop::Fail(PipelineError::AuthRequired));
        }
        let reply = self.send_api(method, url, &second, body)?;
        if reply.status == 401 {
            return Err(Stop::Fail(PipelineError::AuthRequired));
        }
        Ok(reply)
    }

    fn send_api(&self, method: Method, url: &Url, credential: &str, body: Option<&Value>) -> std::result::Result<Reply, Stop> {
        let header = format!("Bearer {credential}");
        let result = match (method, body) {
            (Method::Get, _) => self.agent.get(url.as_str()).header("Authorization", &header).header("Accept", "application/json").call(),
            (Method::Post, Some(json)) => {
                self.agent.post(url.as_str()).header("Authorization", &header).header("Accept", "application/json").send_json(json)
            }
            (Method::Post, None) => {
                self.agent.post(url.as_str()).header("Authorization", &header).header("Accept", "application/json").send_empty()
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
        // Every API call asks the provider first, so a signed-out user gets `AuthRequired` before any traffic.
        let (remote_id, created_now) = match resume.remote_recording_id.clone() {
            Some(id) => (id, false),
            None => {
                let id = self.create_recording(request)?;
                resume.remote_recording_id = Some(id.clone());
                (id, true)
            }
        };

        let stored = resume.upload_id.is_some()
            && matches!(resume.completed_parts.as_slice(), [part] if part.part_number == 1 && part.sha256_hex == request.sha256_hex);
        if stored {
            progress(request.file_size, request.file_size);
        } else {
            resume.upload_id = None;
            resume.completed_parts.clear();
            let session = self.create_session(&remote_id, request, created_now)?;
            resume.upload_id = Some(session.upload_id.clone());
            let etag = self.put_file(&session.storage_url, request, progress)?;
            resume.completed_parts = vec![CompletedPart { part_number: 1, etag, sha256_hex: request.sha256_hex.clone() }];
        }
        let upload_id = resume.upload_id.clone().unwrap_or_default();
        self.finalize(&remote_id, &upload_id, request)?;
        Ok(UploadReceipt {
            backend: IRONMEMO_BACKEND_ID.to_string(),
            remote_id,
            bytes: request.file_size,
            sha256_hex: request.sha256_hex.clone(),
        })
    }

    fn create_recording(&self, request: &UploadRequest) -> std::result::Result<String, Stop> {
        let url = self.url(&["recordings", "api", "recordings"])?;
        let title = Path::new(&request.filename)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Recording".to_string());
        let body = json!({
            "title": title,
            "filename": request.filename,
            "duration_ms": request.duration_ms,
            "duration_seconds": request.duration_ms as f64 / 1_000.0,
            "content_type": request.content_type,
            "file_size_bytes": request.file_size,
            "fingerprint": request.sha256_hex,
            "source": SOURCE_TAG,
        });
        let reply = self.api(Method::Post, &url, Some(&body))?;
        if !is_success(reply.status) {
            return Err(classify(&reply));
        }
        parse_json(&reply.body)
            .and_then(|v| find_text(&v, &["recording_id", "id"]))
            .ok_or_else(|| unexpected("the new recording has no id"))
    }

    fn create_session(&self, remote_id: &str, request: &UploadRequest, created_now: bool) -> std::result::Result<Session, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "upload-sessions"])?;
        let body = json!({ "fingerprint": request.sha256_hex, "allow_duplicate": false });
        let reply = self.api(Method::Post, &url, Some(&body))?;
        if !is_success(reply.status) {
            if matches!(reply.status, 404 | 410) && !created_now {
                return Err(Stop::Retry {
                    after_ms: 0,
                    reason: "The server no longer has this recording; it will be created again.".into(),
                    forget: Forget::Recording,
                });
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the upload session is not JSON"))?;
        let storage_url = find_text(&v, &["presigned_url", "url", "upload_url"]).ok_or_else(|| unexpected("the upload session has no address"))?;
        let upload_id = find_text(&v, &["upload_id", "id"]).ok_or_else(|| unexpected("the upload session has no id"))?;
        Ok(Session { storage_url, upload_id })
    }

    /// PUT the file to storage (no API credential, exact `Content-Length`); returns the storage ETag.
    fn put_file(&self, storage_url: &str, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> std::result::Result<String, Stop> {
        let url = Url::parse(storage_url).map_err(|_| unexpected("the upload address is not a URL"))?;
        if !transport_allowed(&url) {
            return Err(Stop::Reject {
                code: "client.insecure_upload_url".into(),
                message: "The server asked for an unencrypted upload; the recording was not sent.".into(),
            });
        }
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
            Err(e) => return Err(transport_stop(&e)),
        };
        if is_success(reply.status) {
            progress(request.file_size, request.file_size);
            return Ok(reply.etag.unwrap_or_default());
        }
        let busy = matches!(reply.status, 408 | 429 | 500..=599);
        Err(match reply.status {
            s if busy || matches!(s, 400 | 401 | 403 | 404) => Stop::Retry {
                after_ms: if busy { reply.retry_after_ms.unwrap_or(0) } else { 0 },
                reason: format!("Storage did not accept the upload (HTTP {s}); a new upload address will be requested."),
                forget: Forget::Session,
            },
            s => Stop::Reject { code: format!("storage.{s}"), message: default_message(s) },
        })
    }

    fn finalize(&self, remote_id: &str, upload_id: &str, request: &UploadRequest) -> std::result::Result<(), Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "upload-sessions", upload_id, "finalize"])?;
        let reply = self.api(Method::Post, &url, Some(&json!({ "file_size_bytes": request.file_size })))?;
        if is_success(reply.status) {
            let echoed = parse_json(&reply.body).and_then(|v| find_text(&v, &["sha256", "sha256_hex", "fingerprint"]));
            if let Some(hash) = echoed {
                if !hash.eq_ignore_ascii_case(&request.sha256_hex) {
                    return Err(Stop::Retry {
                        after_ms: 0,
                        reason: "The server stored a different file; it will be sent again.".into(),
                        forget: Forget::Session,
                    });
                }
            }
            return Ok(());
        }
        if matches!(reply.status, 404 | 409 | 410) {
            return Err(Stop::Retry {
                after_ms: 0,
                reason: "The upload session expired; the file will be sent again.".into(),
                forget: Forget::Session,
            });
        }
        Err(classify(&reply))
    }

    fn get_json(&self, url: &Url) -> Result<Value> {
        let reply = match self.api(Method::Get, url, None) {
            Ok(reply) => reply,
            Err(Stop::Fail(e)) => return Err(e),
            Err(Stop::Retry { reason, .. }) => return Err(PipelineError::Network(reason)),
            Err(Stop::Reject { code, message }) => return Err(PipelineError::Network(format!("{message} ({code})"))),
        };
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
        let mut resume = request.resume.clone();
        match self.run_upload(request, &mut resume, progress) {
            Ok(receipt) => Ok(UploadOutcome::Uploaded(receipt)),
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
                Ok(UploadOutcome::RetryLater { after_ms: 0, reason: format!("Network error: {reason}"), resume })
            }
            Err(Stop::Fail(e)) => Err(e),
        }
    }
}

impl AccountApi for IronMemoBackend {
    fn entitlement(&self) -> Result<Entitlement> {
        let v = self.get_json(&self.url(&["recordings", "api", "entitlement"])?)?;
        Ok(Entitlement {
            plan: find_text(&v, &["plan", "plan_name", "tier"]),
            credits_balance: find_number(&v, &["credits_balance", "credit_balance", "credits", "balance"]),
            free_cap_seconds: find_number(&v, &["free_cap_seconds"])
                .filter(|s| s.is_finite() && *s >= 0.0 && *s <= f64::from(u32::MAX))
                .map(|s| s.round() as u32),
            credits_per_minute: find_number(&v, &["credits_per_minute"]),
            can_record: find_bool(&v, &["can_record", "can_upload"]),
        })
    }

    fn profile(&self) -> Result<AccountProfile> {
        let v = self.get_json(&self.url(&["me", ""])?)?;
        Ok(AccountProfile {
            email: find_text(&v, &["email"]),
            display_name: find_text(&v, &["display_name", "name", "full_name", "username"]),
        })
    }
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
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|e| transport_stop(&e))?;
    Ok(Reply { status, body, retry_after_ms, etag })
}

/// Transport failures, described without URLs or headers.
fn transport_stop(e: &ureq::Error) -> Stop {
    use ureq::Error as E;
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

/// Generic mapping of a non-2xx API reply (401 never gets here).
fn classify(reply: &Reply) -> Stop {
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

/// `(code, message)` of an API error body (`{code, message}`, `{error: {code, message}}`, `{detail}`),
/// with fallbacks by status.
fn api_error(body: &str, status: u16) -> (String, String) {
    let v = parse_json(body);
    let code = v
        .as_ref()
        .and_then(|v| {
            find_text(v, &["code", "error_code"])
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
                .or_else(|| v.get("error").and_then(|e| find_text(e, &["message"])))
                .or_else(|| v.get("detail").and_then(Value::as_str).map(str::to_string))
                .or_else(|| v.get("detail").and_then(|d| find_text(d, &["message"])))
        })
        .map(|m| m.trim().chars().take(MAX_MESSAGE_CHARS).collect::<String>())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| default_message(status));
    (code, message)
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
        assert_eq!(backend.url(&["recordings", "api", "recordings", "a b/c"]).expect("url").as_str(), "https://api.example.test/prefix/recordings/api/recordings/a%20b%2Fc");
        assert_eq!(backend.url(&["me", ""]).expect("url").as_str(), "https://api.example.test/prefix/me/");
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
        assert!(matches!(classify(&reply(409, r#"{"code":"error.409.other"}"#)), Stop::Reject { .. }));
    }

    #[test]
    fn wrapped_and_numeric_fields_are_found() {
        let v: Value = serde_json::from_str(r#"{"data":{"id":42,"presigned_url":"https://s.example.test/o"},"credits":"12.5"}"#).expect("json");
        assert_eq!(find_text(&v, &["recording_id", "id"]).as_deref(), Some("42"));
        assert_eq!(find_text(&v, &["presigned_url"]).as_deref(), Some("https://s.example.test/o"));
        assert_eq!(find_number(&v, &["credits"]), Some(12.5));
        assert_eq!(find_bool(&v, &["can_record"]), None);
    }
}

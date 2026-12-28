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
//!   either; should that replacement have failed as well, the next derived keys follow (`-r2`, `-r3`), and there is no
//!   create without a key (D73). A failed recording that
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
//!   uploader does not call) → retry with a fresh session. `error.409.recording_invalid_state` when a session is asked
//!   for (a finalize of an earlier attempt whose answer was lost can complete in between, founder answers, question 22
//!   e) → the recording is looked up: one that holds the file counts as uploaded, a gone one is created again, and only
//!   for one that still waits does the refusal stand.
//! * Session race (question 22 e): a recording the server shows as `uploading` but with a `file_size_bytes` holds its
//!   file (only finalize writes that size; a session request of a racing retry put the status back): it counts as
//!   stored, and the regression is logged with the server recording id, as is a finalize that answers `uploading`.
//! * Multipart fallback (founder, question 14): every recording goes up with one PUT first. Only when that PUT broke
//!   after body bytes went out (a transport break mid-body, 408, 5xx, S3 `RequestTimeout`/`IncompleteBody`, or 403
//!   after the whole body once the address had expired) and the file is larger than one part (10 MiB) does the
//!   recording switch to the server's verified multipart upload for its next attempts, and it stays there until it is
//!   uploaded. The mode lives in [`UploadResume::upload_id`] (`"mp:"`, then `"mp:<session>#<fingerprint>"`) and the
//!   parts the store holds in `completed_parts`. An attempt continues the session it noted, finds a lost one by the
//!   fingerprint, or starts one; the store's own part list decides which parts are sent (again); each part gets an
//!   address bound to its SHA-256 and goes up with exactly the headers the server named; complete names every part
//!   with its ETag and SHA-256. An attempt never calls the abort endpoint (on this server it deletes the recording).
//!   Only [`IronMemoBackend::abort_upload`], and only from an explicit user cancel, sends that DELETE.
//! * The account change of an upload that stopped because the stored sign-in expired
//!   ([`TokenProvider::session_expired`]) is noted for the uploader, which then says that the session expired
//!   (founder, question 30).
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

use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ureq::config::RedirectAuthHeaders;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use url::Url;

use crate::impls::uploader::{account_changed, attempt_aborted, note_session_expired, note_transport_failure};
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
/// Server code: the recording is in a state that takes no file now (for example it already holds one).
const INVALID_STATE: &str = "error.409.recording_invalid_state";
/// Server code: complete was asked before every part was stored at its expected size.
const PARTS_MISSING: &str = "error.409.recording_upload_parts_missing";
/// Server code: a stored part (`params.part_number`), or with 0 the whole file, does not match the declared digests.
const PART_MISMATCH: &str = "error.409.recording_upload_part_mismatch";
/// Mark of the multipart mode in [`UploadResume::upload_id`] (founder, question 14): `"mp:"` alone = send in parts, no
/// session yet; `"mp:<session>#<fingerprint>"` = the multipart session `<session>`, started for the file with that
/// fingerprint v1. Any other value is the session of the single PUT.
const PARTS_MARK: &str = "mp:";
/// Largest part size taken from the server (S3 allows 5 GiB per part).
const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// Most parts one upload may have (stapel-recordings `MAX_MULTIPART_PARTS`).
const MAX_PARTS: u64 = 10_000;
/// Tries of one part within an attempt before the uploader's backoff takes over.
const PART_TRIES: u32 = 3;
/// Waits before the second and the third try of a part.
const PART_WAITS_MS: [u64; 2] = [1_000, 3_000];
/// Longest `Retry-After` waited out between two tries of a part; a longer one ends the attempt.
const MAX_PART_WAIT_MS: u64 = 30_000;
/// Slices a wait within an attempt is cut into, so a stop or a changed sign-in ends it at once (D90, D47).
const WAIT_SLICE: Duration = Duration::from_millis(100);
/// Lifetime of a single-PUT session when its answer does not tell (stapel `UPLOAD_SESSION_TTL_SECONDS`).
const SESSION_TTL: Duration = Duration::from_secs(900);
/// Longest session lifetime believed from an answer.
const MAX_SESSION_LIFETIME: u64 = 86_400;
/// Headers of a minted part address that are never copied onto the storage request: framing, host, credentials.
const NOT_COPIED_HEADERS: [&str; 7] = ["host", "content-length", "transfer-encoding", "connection", "authorization", "cookie", "expect"];
/// Retry reason added when a broken single PUT moves the recording to parts.
const TO_PARTS_NOTE: &str = "The next attempt sends the recording in 10 MB parts.";
/// Retry reason added when a refusal in parts mode sends the recording back to one piece.
const TO_SINGLE_NOTE: &str = "The next attempt sends the recording in one piece.";
/// Server code: the multipart session's deadline passed (24 hours after the last part address was handed out).
const UPLOAD_EXPIRED: &str = "error.409.recording_upload_expired";
/// Text of the refusal when the server hands out a plain-HTTP storage address for an HTTPS API (D92).
const INSECURE_UPLOAD_MESSAGE: &str = "The server asked for an unencrypted upload; the recording was not sent.";
/// Longest header value copied from a minted part address.
const MAX_HEADER_VALUE: usize = 1_024;
/// Month names of an HTTP date.
const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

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
    hash_parts(path, size, part, |_| {})
}

/// Fingerprint v1 (see [`fingerprint_v1`]), handing the raw SHA-256 of every part to `each` in order.
fn hash_parts(path: &Path, size: u64, part: u64, mut each: impl FnMut(&[u8])) -> std::io::Result<String> {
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
        let digest = inner.finalize();
        each(&digest);
        outer.update(digest);
    }
    Ok(hex::encode(outer.finalize()))
}

/// SHA-256 (lowercase hex) of `len` bytes of `path` from `offset`: one part read again from disk.
fn hash_range(path: &Path, offset: u64, len: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut part = file.take(len);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut read = 0u64;
    loop {
        let n = part.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        read += n as u64;
    }
    if read != len {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the file is shorter than its recorded size"));
    }
    Ok(hex::encode(hasher.finalize()))
}

/// The upload copy cut into the server's parts: fingerprint v1 together with every part's SHA-256 (one pass over the
/// file), which is what a verified multipart upload binds each part address to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PartPlan {
    size: u64,
    part_size: u64,
    /// SHA-256 of every part in order, lowercase hex.
    digests: Vec<String>,
    fingerprint: String,
}

impl PartPlan {
    /// Plan of the first `size` bytes of `path` in parts of `part_size` bytes (at most [`MAX_PARTS`] parts).
    fn hash(path: &Path, size: u64, part_size: u64) -> std::io::Result<Self> {
        if !part_size_fits(part_size, size) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the part size does not fit the file"));
        }
        let mut digests = Vec::with_capacity(usize::try_from(size.div_ceil(part_size).max(1)).unwrap_or(1));
        let fingerprint = hash_parts(path, size, part_size, |digest| digests.push(hex::encode(digest)))?;
        Ok(Self { size, part_size, digests, fingerprint })
    }

    /// Number of parts (at least one).
    fn total(&self) -> u32 {
        u32::try_from(self.digests.len()).unwrap_or(u32::MAX)
    }

    /// Offset and length of the 1-based part `n`.
    fn range(&self, n: u32) -> (u64, u64) {
        let offset = u64::from(n.saturating_sub(1)).saturating_mul(self.part_size);
        (offset, self.part_size.min(self.size.saturating_sub(offset)))
    }

    /// SHA-256 of the 1-based part `n` (empty outside the plan).
    fn digest(&self, n: u32) -> &str {
        usize::try_from(n).ok().and_then(|n| n.checked_sub(1)).and_then(|i| self.digests.get(i)).map_or("", String::as_str)
    }

    /// Bytes of the parts in `parts` (each counted once).
    fn bytes_of(&self, parts: &[CompletedPart]) -> u64 {
        let mut numbers: Vec<u32> = parts.iter().map(|p| p.part_number).filter(|n| (1..=self.total()).contains(n)).collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers.iter().map(|&n| self.range(n).1).sum()
    }

    /// The server's session cuts this copy the same way: the same part size and the same number of parts.
    fn fits(&self, manifest: &Manifest) -> bool {
        manifest.part_size == self.part_size && manifest.total_parts == u64::from(self.total())
    }
}

/// A part size the multipart path can work with for a `size`-byte file: positive, at most [`MAX_PART_SIZE`], and at
/// most [`MAX_PARTS`] parts.
fn part_size_fits(part_size: u64, size: u64) -> bool {
    part_size > 0 && part_size <= MAX_PART_SIZE && size.div_ceil(part_size) <= MAX_PARTS
}

/// 64 lowercase hex digits (a SHA-256 or a fingerprint v1).
fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// [`UploadBackend`] (id `"ironmemo"`) and [`AccountApi`] against the IronMemo API.
pub struct IronMemoBackend {
    agent: ureq::Agent,
    base: Url,
    tokens: Arc<dyn TokenProvider>,
    /// Workspace new recordings are created in, once looked up.
    workspace: Mutex<Option<String>>,
    /// Part size the multipart path assumes until the server names its own ([`FINGERPRINT_PART_SIZE`]).
    part_size: u64,
}

#[derive(Clone, Copy)]
enum Method {
    Get,
    Post,
    Delete,
}

/// A response read to the end.
struct Reply {
    status: u16,
    body: String,
    retry_after_ms: Option<u64>,
    etag: Option<String>,
    /// The `Date` header (the server's clock).
    date: Option<String>,
}

/// Which part of the resume state a retry must drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forget {
    Nothing,
    /// The upload session and the parts: the next attempt sends the file in one piece.
    Session,
    /// The server recording (and the session); a recording in parts mode stays in it.
    Recording,
    /// The session and the parts; the next attempt sends the file in parts, in a new multipart session (question 14).
    ToParts,
}

/// How a recording is sent (founder, question 14), read from its resume state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// One PUT of the whole file (a plain session id, or none yet).
    Single,
    /// The server's verified multipart upload, with the session an earlier attempt noted, if any.
    Parts(Option<PartsSession>),
}

/// A multipart session in the resume state, with the fingerprint of the file it was started for: a file that changed
/// since (a renamed recording, an app update) never continues another file's session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PartsSession {
    upload_id: String,
    fingerprint: String,
}

/// The mode the resume state is in (see [`PARTS_MARK`]).
fn mode_of(resume: &UploadResume) -> Mode {
    let Some(rest) = resume.upload_id.as_deref().and_then(|id| id.strip_prefix(PARTS_MARK)) else {
        return Mode::Single;
    };
    let session = rest
        .rsplit_once('#')
        .filter(|(id, fingerprint)| !id.is_empty() && is_sha256_hex(fingerprint))
        .map(|(id, fingerprint)| PartsSession { upload_id: id.to_string(), fingerprint: fingerprint.to_string() });
    Mode::Parts(session)
}

/// [`UploadResume::upload_id`] of parts mode with `session` (see [`PARTS_MARK`]).
fn parts_id(session: Option<&PartsSession>) -> String {
    match session {
        Some(s) => format!("{PARTS_MARK}{}#{}", s.upload_id, s.fingerprint),
        None => PARTS_MARK.to_string(),
    }
}

/// Session id of a well-formed multipart resume (`mp:<plain id>#<sha256>`).
///
/// A single-PUT id, a bare `mp:`, or `mp:<id>` without a fingerprint is not a session the abort route can name.
/// The returned id is the path segment, never the `mp:` wrapper.
fn multipart_session_for_abort(upload_id: Option<&str>) -> Option<&str> {
    let rest = upload_id?.strip_prefix(PARTS_MARK)?;
    let (id, fingerprint) = rest.rsplit_once('#')?;
    if is_plain_id(id) && is_sha256_hex(fingerprint) {
        Some(id)
    } else {
        None
    }
}

fn stop_to_error(stop: Stop) -> PipelineError {
    match stop {
        Stop::Fail(e) => e,
        Stop::Retry { reason, .. } => PipelineError::Network(reason),
        Stop::Reject { code, message } => PipelineError::UploadRejected { code, message },
        Stop::AlreadyStored { remote_id } => PipelineError::InvalidState(format!("the recording {remote_id} is already stored")),
    }
}

/// What the server says about a multipart session (its part list, a lookup, or the start).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Manifest {
    upload_id: String,
    part_size: u64,
    total_parts: u64,
    /// Parts the store holds at their expected size (the server lists no other).
    stored: Vec<StoredPart>,
}

/// One part the store holds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredPart {
    part_number: u32,
    /// The store's ETag, without quotes.
    etag: String,
    /// The store's own SHA-256 of the part, when it reports one.
    sha256: Option<String>,
}

/// An address minted for one part, with the headers its PUT must carry exactly.
struct PartUrl {
    url: Url,
    headers: Vec<(String, String)>,
}

/// A multipart session the attempt asked about.
enum SessionState {
    Live(Manifest),
    /// Superseded, deleted, finalized or expired, or out of this account's reach.
    Gone,
}

/// Why one part did not go up.
enum PartFailure {
    /// Worth another try of the same part: a transport break, 408, 429, 5xx, S3 `RequestTimeout` or `SlowDown`.
    Transient { after_ms: u64, reason: String },
    /// Storage refused the address (403): minted again once.
    UrlRefused { reason: String },
    /// Storage refused the bytes for their digest: the part is read from disk again once.
    DigestRefused { reason: String },
    /// Ends the attempt as it is (a stop, a changed sign-in, a refusal).
    Stop(Stop),
}

/// How a complete ended.
enum Completed {
    Done,
    /// Not every part is stored at its expected size.
    Missing,
    /// A stored part (or, with 0, the whole file) does not match the declared digests.
    Mismatch(u32),
    /// The session can no longer be completed.
    Gone,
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
    /// When its presigned address runs out, on this PC's monotonic clock (`expires_at` minus the answer's `Date`, both the
    /// server's clock, counted from the moment the answer arrived; else stapel's 15 minutes).
    valid_until: Instant,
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
        Ok(Self { agent: build_agent(), base, tokens, workspace: Mutex::new(None), part_size: FINGERPRINT_PART_SIZE })
    }

    /// The part size the multipart path assumes until the server names its own in `part_size_bytes` (stapel's
    /// `MULTIPART_PART_SIZE`, 10 MiB, which IronMemo does not override). A recording moves to parts only when it is
    /// larger than one part. Tests use small parts to send small files in several; the server's size always wins.
    #[doc(hidden)]
    pub fn with_part_size(mut self, bytes: u64) -> Self {
        self.part_size = bytes.clamp(1, MAX_PART_SIZE);
        self
    }

    /// The API base in use (no query, no credentials).
    pub fn api_base_url(&self) -> &str {
        self.base.as_str()
    }

    /// Best-effort abort of an incomplete multipart upload. For an explicit user cancel only.
    ///
    /// Sends `DELETE /recordings/api/recordings/{remote_id}/multipart/{session}/abort` when `upload_id` is a
    /// well-formed multipart session (`mp:<session>#<sha256>`). The trailing `abort` segment is the view that
    /// soft-deletes a recording with no file (`MultipartUploadAbortView`). A missing remote id, a remote id that
    /// is not a path segment, a single-PUT session, or parts mode before a session exists returns `Ok` and sends
    /// nothing. `2xx` (including 204), 404 and 410 count as done. Anything else is returned; the caller still
    /// cancels the local job. Attempts, retries, sign-out and a local delete never call this.
    pub fn abort_upload(&self, remote_id: &str, upload_id: Option<&str>) -> Result<()> {
        let Some(session) = multipart_session_for_abort(upload_id) else {
            return Ok(());
        };
        if remote_id.is_empty() {
            return Ok(());
        }
        if !is_plain_id(remote_id) {
            tracing::warn!("explicit cancel: remote id is not a path segment; the local upload is still cancelled");
            return Ok(());
        }
        let url = self.url(&["recordings", "api", "recordings", remote_id, "multipart", session, "abort"])?;
        tracing::info!(remote_id, session, "explicit cancel: aborting the incomplete multipart upload");
        let reply = match self.api(Method::Delete, &url, None, None) {
            Ok(reply) => reply,
            Err(stop) => return Err(stop_to_error(stop)),
        };
        if is_success(reply.status) || matches!(reply.status, 404 | 410) {
            return Ok(());
        }
        let (code, message) = api_error(&reply.body, reply.status);
        Err(PipelineError::UploadRejected { code, message })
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
            Method::Delete => self
                .agent
                .delete(url.as_str())
                .header("Authorization", &header)
                .header("Accept", "application/json")
                .header("X-IronMemo-Client", CLIENT_TAG)
                .call(),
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
        // Question 14: a recording whose single PUT broke during the body goes up in parts until it is uploaded. It
        // never gets a single-PUT session again, which would supersede the multipart upload on the server.
        if let Mode::Parts(noted) = mode_of(resume) {
            return self.run_parts(request, resume, noted, progress);
        }
        let stored = resume.upload_id.as_deref().is_some_and(|id| !id.is_empty())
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
            let etag = self.put_file(&session, request, progress)?;
            resume.completed_parts = vec![CompletedPart { part_number: 1, etag, sha256_hex: request.sha256_hex.clone() }];
        }
        let upload_id = resume.upload_id.clone().unwrap_or_default();
        if let Finalized::Done = self.finalize(&remote_id, &upload_id, request, &fingerprint)? {
            return Ok(receipt(remote_id, request));
        }
        // W-R2: the session ran out before finalize. Do not assume an undocumented fixed storage key survived
        // session expiry with intact bytes: verify remote state, switch large files to resumable multipart, or
        // create a fresh session and re-PUT the file before finalizing.
        match self.remote_state(&remote_id)? {
            Remote::Open => {}
            Remote::Stored => return Ok(receipt(remote_id, request)),
            Remote::Gone => return Err(recording_gone()),
        }
        if request.file_size > self.part_size {
            return Err(Stop::Retry {
                after_ms: 0,
                reason: format!("The upload session ran out before finalize; continuing in parts. {TO_PARTS_NOTE}"),
                forget: Forget::ToParts,
            });
        }
        if fingerprint.is_empty() {
            fingerprint = fingerprint_v1(&request.file, request.file_size, FINGERPRINT_PART_SIZE)?;
        }
        resume.upload_id = None;
        resume.completed_parts.clear();
        let session = self.create_session(&remote_id, request, &fingerprint, false)?;
        resume.upload_id = Some(session.upload_id.clone());
        let etag = self.put_file(&session, request, progress)?;
        resume.completed_parts = vec![CompletedPart { part_number: 1, etag, sha256_hex: request.sha256_hex.clone() }];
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
        self.recording(remote_id).map(|(state, _)| state)
    }

    /// [`Self::remote_state`] with the workspace the recording lives in (its `workspace_id`, which the multipart lookup
    /// needs).
    fn recording(&self, remote_id: &str) -> std::result::Result<(Remote, Option<String>), Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id])?;
        let reply = self.api(Method::Get, &url, None, None)?;
        if is_success(reply.status) {
            let v = parse_json(&reply.body).ok_or_else(|| unexpected("the recording is not JSON"))?;
            return Ok((remote_from(&v), find_text(&v, &["workspace_id"]).filter(|id| is_plain_id(id))));
        }
        if matches!(reply.status, 404 | 410) {
            return Ok((Remote::Gone, None));
        }
        if reply.status == 403 && api_error(&reply.body, reply.status).0 == FORBIDDEN_WORKSPACE {
            // Another account signed in, or this one left the workspace: create it where this account may write.
            self.forget_workspace();
            return Ok((Remote::Gone, None));
        }
        Err(classify(&reply))
    }

    /// A session request the server refused with `recording_invalid_state` (question 22 e): a finalize of an earlier
    /// attempt whose answer was lost can complete in between, so the recording is asked what it holds. One that has its
    /// file counts as uploaded, a gone one is created again, and only for one that still waits does the refusal stand.
    fn refused_for_state(&self, remote_id: &str, reply: &Reply) -> Stop {
        match self.remote_state(remote_id) {
            Ok(Remote::Stored) => {
                tracing::info!(remote_recording = %remote_id, "the server already holds the file of this recording; no new session");
                Stop::AlreadyStored { remote_id: remote_id.to_string() }
            }
            Ok(Remote::Gone) => recording_gone(),
            Ok(Remote::Open) => classify(reply),
            Err(stop) => stop,
        }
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
        let answered = Instant::now();
        if !is_success(reply.status) {
            if let Some(id) = duplicate_of(&reply) {
                return Err(Stop::AlreadyStored { remote_id: id });
            }
            if matches!(reply.status, 404 | 410) && !created_now {
                return Err(recording_gone());
            }
            if reply.status == 409 && api_error(&reply.body, reply.status).0 == INVALID_STATE {
                return Err(self.refused_for_state(remote_id, &reply));
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the upload session is not JSON"))?;
        let storage_url =
            find_text(&v, &["presigned_url", "url", "upload_url"]).ok_or_else(|| unexpected("the upload session has no address"))?;
        let upload_id = find_text(&v, &["upload_id", "id"]).ok_or_else(|| unexpected("the upload session has no id"))?;
        // A plain session id never starts with the parts mark (it would read as parts mode on the next attempt).
        if upload_id.starts_with(PARTS_MARK) {
            return Err(unexpected("the upload session id is not a plain id"));
        }
        Ok(Session { storage_url, upload_id, valid_until: answered + session_lifetime(&reply, &v) })
    }

    /// PUT the file to storage (no API credential, exact `Content-Length`); returns the storage ETag. A failure that
    /// broke the body of a file larger than one part moves the recording to parts for its next attempts
    /// ([`switch_to_parts`], founder question 14).
    fn put_file(&self, session: &Session, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> std::result::Result<String, Stop> {
        let url = Url::parse(&session.storage_url).map_err(|_| unexpected("the upload address is not a URL"))?;
        if !storage_allowed(&self.base, &url) {
            return Err(Stop::Reject { code: "client.insecure_upload_url".into(), message: INSECURE_UPLOAD_MESSAGE.into() });
        }
        // The session was asked for under this sign-in; once it changed nothing goes out (D72). Bytes the transport
        // has already taken still reach the presigned address of that session, never with another credential.
        same_account()?;
        not_aborted()?;
        tracing::info!(storage = %redact_url(&url), bytes = request.file_size, "sending the recording to storage");
        let file = File::open(&request.file)?;
        let mut reader = ProgressReader {
            inner: file.take(request.file_size),
            sent: 0,
            total: request.file_size,
            base: 0,
            len: request.file_size,
            progress,
        };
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
        // Body bytes the transport took from the file before the PUT ended (research C.2: P3).
        let sent = reader.sent;
        let reply = match result {
            Ok(response) => read_reply(response)?,
            Err(e) => {
                // The reader stops the body once the sign-in changed or the attempt was stopped (D90): report that,
                // not a network error.
                same_account()?;
                not_aborted()?;
                let stop = transport_stop(&e);
                return Err(match stop {
                    Stop::Retry { after_ms, reason, .. } if switch_to_parts(request.file_size, self.part_size, sent, None, None, false) => {
                        tracing::info!(
                            sent,
                            bytes = request.file_size,
                            "the link broke during the body; the recording goes up in parts from now on"
                        );
                        Stop::Retry { after_ms, reason: format!("{reason} {TO_PARTS_NOTE}"), forget: Forget::ToParts }
                    }
                    stop => stop,
                });
            }
        };
        if is_success(reply.status) {
            progress(request.file_size, request.file_size);
            return Ok(reply.etag.unwrap_or_default());
        }
        let busy = matches!(reply.status, 408 | 429 | 500..=599);
        let (s3_code, s3_message) = s3_error(&reply.body);
        // Measured on this PC's monotonic clock from the session answer (research C.2: T4), or said by storage itself.
        let url_expired =
            Instant::now() >= session.valid_until || s3_message.as_deref().is_some_and(|m| m.to_ascii_lowercase().contains("expired"));
        let what = match &s3_code {
            Some(code) => format!("HTTP {} {code}", reply.status),
            None => format!("HTTP {}", reply.status),
        };
        if switch_to_parts(request.file_size, self.part_size, sent, Some(reply.status), s3_code.as_deref(), url_expired) {
            tracing::info!(
                status = reply.status,
                sent,
                bytes = request.file_size,
                "storage broke the upload during the body; the recording goes up in parts from now on"
            );
            return Err(Stop::Retry {
                after_ms: if busy { reply.retry_after_ms.unwrap_or(0) } else { 0 },
                reason: format!("Storage did not accept the upload ({what}). {TO_PARTS_NOTE}"),
                forget: Forget::ToParts,
            });
        }
        Err(match reply.status {
            // D93: storage named another address; the file was not stored here and is not sent there.
            s @ 300..=399 => storage_redirect(s),
            s if busy || matches!(s, 400 | 401 | 403 | 404) => Stop::Retry {
                after_ms: if busy { reply.retry_after_ms.unwrap_or(0) } else { 0 },
                reason: format!("Storage did not accept the upload ({what}); a new upload address will be requested."),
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
            check_finished(parse_json(&reply.body).as_ref(), remote_id, request, fingerprint)?;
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

    /// The recording in the server's verified multipart upload (founder, question 14; research E.3). The session an
    /// earlier attempt noted continues while it lives and was started for this very copy (same fingerprint, same
    /// parts); one an attempt lost is found by the fingerprint; otherwise one is started (which supersedes any other).
    /// The store's own part list decides which parts go up (again); complete names every part with its ETag and
    /// SHA-256. Never a single-PUT session, and an attempt never calls the abort endpoint: the first would supersede
    /// the parts, and the second deletes the recording. An explicit user cancel calls [`Self::abort_upload`] instead.
    fn run_parts(
        &self,
        request: &UploadRequest,
        resume: &mut UploadResume,
        noted: Option<PartsSession>,
        progress: &dyn Fn(u64, u64),
    ) -> std::result::Result<UploadReceipt, Stop> {
        // A part sent again never moves the bar back (research E.5).
        let reached = Cell::new(0u64);
        let forward = |sent: u64, total: u64| {
            if sent >= reached.get() {
                reached.set(sent);
                progress(sent, total);
            }
        };
        // The noted session as the server sees it now. The recording is not looked up first: one the sweep marked as
        // abandoned after six silent hours stays resumable while its session lives (research A.3).
        let mut live = None;
        if let (Some(remote_id), Some(session)) = (resume.remote_recording_id.as_deref(), noted.as_ref()) {
            if let SessionState::Live(manifest) = self.manifest(remote_id, &session.upload_id)? {
                live = Some(manifest);
            }
        }
        let part_size =
            live.as_ref().map(|m| m.part_size).filter(|&size| part_size_fits(size, request.file_size)).unwrap_or(self.part_size);
        let mut plan = PartPlan::hash(&request.file, request.file_size, part_size)?;
        let mut current = live
            .zip(noted.as_ref())
            .filter(|(manifest, session)| session.fingerprint == plan.fingerprint && plan.fits(manifest))
            .map(|(manifest, session)| (manifest, session.upload_id.clone()));
        let (remote_id, created_now) = match resume.remote_recording_id.clone() {
            Some(id) => (id, false),
            None => {
                // The create's duplicate check uses fingerprint v1 at 10 MiB, as every client sends it.
                let fingerprint = if plan.part_size == FINGERPRINT_PART_SIZE {
                    plan.fingerprint.clone()
                } else {
                    fingerprint_v1(&request.file, request.file_size, FINGERPRINT_PART_SIZE)?
                };
                let id = self.create_recording(request, &fingerprint)?;
                resume.remote_recording_id = Some(id.clone());
                (id, true)
            }
        };
        if current.is_none() && !created_now {
            // A new session marks the recording as uploading again: never for one that already holds its file.
            let (state, workspace) = self.recording(&remote_id)?;
            match state {
                Remote::Open => {}
                Remote::Stored => return Err(Stop::AlreadyStored { remote_id }),
                Remote::Gone => return Err(recording_gone()),
            }
            // Parts mode without a session: the attempt that started one may have ended before its answer, or its
            // resume, was stored. The server finds that session by the fingerprint of this copy.
            if noted.is_none() {
                if let Some(workspace) = workspace.as_deref() {
                    if let Some(upload_id) = self.lookup_parts(workspace, &plan.fingerprint, &remote_id)? {
                        if let SessionState::Live(manifest) = self.manifest(&remote_id, &upload_id)? {
                            if plan.fits(&manifest) {
                                current = Some((manifest, upload_id));
                            }
                        }
                    }
                }
            }
        }
        let (manifest, upload_id) = match current {
            Some(found) => found,
            None => {
                let mut started = self.start_parts(&remote_id, request, &plan, created_now)?;
                if started.part_size != plan.part_size {
                    // The server cuts at another size and froze the fingerprint it was given: hash again at its size
                    // and start once more (the new session supersedes the first).
                    if !part_size_fits(started.part_size, request.file_size) {
                        return Err(unexpected("the part size of the upload in parts does not fit the recording"));
                    }
                    plan = PartPlan::hash(&request.file, request.file_size, started.part_size)?;
                    started = self.start_parts(&remote_id, request, &plan, created_now)?;
                }
                if !plan.fits(&started) {
                    return Err(Stop::Retry {
                        after_ms: 0,
                        reason: "The server cut the recording into parts differently than announced; the upload in parts starts \
                                 again."
                            .into(),
                        forget: Forget::ToParts,
                    });
                }
                let upload_id = started.upload_id.clone();
                (started, upload_id)
            }
        };
        // Parts noted for another session say nothing about this one.
        if noted.as_ref().is_none_or(|s| s.upload_id != upload_id) {
            resume.completed_parts.clear();
        }
        resume.upload_id = Some(parts_id(Some(&PartsSession { upload_id: upload_id.clone(), fingerprint: plan.fingerprint.clone() })));
        resume.completed_parts = trusted_parts(&plan, &manifest, &resume.completed_parts);
        forward(plan.bytes_of(&resume.completed_parts), request.file_size);
        self.send_parts(&remote_id, &upload_id, request, &plan, &mut resume.completed_parts, &forward)?;
        let (mut missing_round, mut mismatch_round) = (false, false);
        loop {
            match self.complete_parts(&remote_id, &upload_id, request, &plan, &resume.completed_parts)? {
                Completed::Done => {
                    forward(request.file_size, request.file_size);
                    tracing::info!(remote_recording = %remote_id, parts = plan.total(), "upload in parts completed");
                    return Ok(receipt(remote_id, request));
                }
                Completed::Missing if !missing_round => {
                    // The store's list is the authority (research A.4): read it again and send what it lacks.
                    missing_round = true;
                    let SessionState::Live(manifest) = self.manifest(&remote_id, &upload_id)? else {
                        return Err(self.parts_session_ended(&remote_id));
                    };
                    resume.completed_parts = trusted_parts(&plan, &manifest, &resume.completed_parts);
                    self.send_parts(&remote_id, &upload_id, request, &plan, &mut resume.completed_parts, &forward)?;
                }
                Completed::Missing => {
                    // The list and complete keep disagreeing after the parts went up again: one piece ends the loop.
                    return Err(Stop::Retry {
                        after_ms: 0,
                        reason: format!("The server still misses parts that were sent again. {TO_SINGLE_NOTE}"),
                        forget: Forget::Session,
                    });
                }
                Completed::Mismatch(n) if (1..=plan.total()).contains(&n) && !mismatch_round => {
                    mismatch_round = true;
                    resume.completed_parts.retain(|p| p.part_number != n);
                    self.send_parts(&remote_id, &upload_id, request, &plan, &mut resume.completed_parts, &forward)?;
                }
                Completed::Mismatch(_) => {
                    return Err(Stop::Retry {
                        after_ms: 0,
                        reason: "The stored parts do not make up this recording; the next attempt starts a new upload in parts.".into(),
                        forget: Forget::ToParts,
                    });
                }
                Completed::Gone => return Err(self.parts_session_ended(&remote_id)),
            }
        }
    }

    /// Every part of `plan` not in `parts`, in order. Each part that went up is added to `parts` at once, so a retry
    /// keeps it (the uploader stores the resume of every attempt).
    fn send_parts(
        &self,
        remote_id: &str,
        upload_id: &str,
        request: &UploadRequest,
        plan: &PartPlan,
        parts: &mut Vec<CompletedPart>,
        progress: &dyn Fn(u64, u64),
    ) -> std::result::Result<(), Stop> {
        for n in 1..=plan.total() {
            if parts.iter().any(|p| p.part_number == n) {
                continue;
            }
            let part = self.send_part(remote_id, upload_id, request, plan, n, plan.bytes_of(parts), progress)?;
            parts.push(part);
            parts.sort_by_key(|p| p.part_number);
        }
        Ok(())
    }

    /// Part `n` to storage within this attempt (research E.4): an address bound to its SHA-256, then up to
    /// [`PART_TRIES`] PUTs for a transient failure, one fresh address after a refused one, and one read from disk again
    /// after a refused digest. What is still failing after that goes to the uploader's backoff.
    #[allow(clippy::too_many_arguments)]
    fn send_part(
        &self,
        remote_id: &str,
        upload_id: &str,
        request: &UploadRequest,
        plan: &PartPlan,
        n: u32,
        base: u64,
        progress: &dyn Fn(u64, u64),
    ) -> std::result::Result<CompletedPart, Stop> {
        let digest = plan.digest(n).to_string();
        let Some(mut address) = self.mint(remote_id, upload_id, n, &digest)? else {
            return Err(self.parts_session_ended(remote_id));
        };
        let (mut tries, mut reminted, mut reread) = (0u32, false, false);
        loop {
            tries += 1;
            let failure = match self.put_part(&address, request, plan, n, base, progress) {
                Ok(etag) => return Ok(CompletedPart { part_number: n, etag, sha256_hex: digest }),
                Err(failure) => failure,
            };
            match failure {
                PartFailure::Stop(stop) => return Err(stop),
                PartFailure::Transient { after_ms, reason } => {
                    let index = usize::try_from(tries.saturating_sub(1)).unwrap_or(0).min(PART_WAITS_MS.len() - 1);
                    let wait = if after_ms > 0 { after_ms } else { PART_WAITS_MS[index] };
                    if tries >= PART_TRIES || wait > MAX_PART_WAIT_MS {
                        return Err(Stop::Retry { after_ms, reason, forget: Forget::Nothing });
                    }
                    tracing::info!(part = n, attempt = tries, wait_ms = wait, reason = %reason, "a part did not go up; it is sent again");
                    pause(wait)?;
                }
                PartFailure::UrlRefused { reason } => {
                    if reminted {
                        // Refused twice: a signing problem on the server is no reason to keep the recording in parts.
                        return Err(Stop::Retry { after_ms: 0, reason: format!("{reason} {TO_SINGLE_NOTE}"), forget: Forget::Session });
                    }
                    reminted = true;
                    address = match self.mint(remote_id, upload_id, n, &digest)? {
                        Some(fresh) => fresh,
                        None => return Err(self.parts_session_ended(remote_id)),
                    };
                }
                PartFailure::DigestRefused { reason } => {
                    let (offset, len) = plan.range(n);
                    if hash_range(&request.file, offset, len)? != digest {
                        return Err(Stop::Retry {
                            after_ms: 0,
                            reason: "The upload copy changed while it was sent; it is assembled and sent again.".into(),
                            forget: Forget::ToParts,
                        });
                    }
                    if reread {
                        return Err(Stop::Retry { after_ms: 0, reason: format!("{reason} {TO_SINGLE_NOTE}"), forget: Forget::Session });
                    }
                    reread = true;
                }
            }
        }
    }

    /// An address for part `n`, bound to its SHA-256 (`POST …/multipart/<session>/parts`); `None` when the session can
    /// no longer take parts. Every such request moves the session's deadline to 24 hours from now and is the
    /// heartbeat the server's abandoned-upload sweep looks for (research A.3).
    fn mint(&self, remote_id: &str, upload_id: &str, n: u32, sha256_hex: &str) -> std::result::Result<Option<PartUrl>, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "multipart", upload_id, "parts"])?;
        let body = json!({ "parts": [{ "part_number": n, "sha256": sha256_hex }] });
        let reply = self.api(Method::Post, &url, Some(&body), None)?;
        if !is_success(reply.status) {
            if parts_session_gone(&reply) {
                return Ok(None);
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the part address is not JSON"))?;
        let item = find_value(&v, &["parts"])
            .and_then(Value::as_array)
            .and_then(|list| list.iter().find(|p| p.get("part_number").and_then(Value::as_u64) == Some(u64::from(n))))
            .ok_or_else(|| unexpected("the answer has no address for the part"))?;
        let address = item.get("presigned_url").and_then(Value::as_str).ok_or_else(|| unexpected("the part has no address"))?;
        let url = Url::parse(address.trim()).map_err(|_| unexpected("the part address is not a URL"))?;
        if !storage_allowed(&self.base, &url) {
            return Err(Stop::Reject { code: "client.insecure_upload_url".into(), message: INSECURE_UPLOAD_MESSAGE.into() });
        }
        let headers = item
            .get("headers")
            .and_then(Value::as_object)
            .map(|named| {
                named
                    .iter()
                    .filter_map(|(name, value)| Some((name.trim().to_string(), value.as_str()?.trim().to_string())))
                    .filter(|(name, value)| copyable_header(name, value))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Some(PartUrl { url, headers }))
    }

    /// PUT part `n` of the copy to its minted address with exactly the minted headers and its `Content-Length`: no
    /// credential and no `Content-Type` (the type was set when the session started, and the address signs only the
    /// minted headers); returns the store's ETag.
    fn put_part(
        &self,
        part: &PartUrl,
        request: &UploadRequest,
        plan: &PartPlan,
        n: u32,
        base: u64,
        progress: &dyn Fn(u64, u64),
    ) -> std::result::Result<String, PartFailure> {
        // The address was minted under this sign-in; once it changed nothing more goes out (D72), as for one piece.
        same_account().map_err(PartFailure::Stop)?;
        not_aborted().map_err(PartFailure::Stop)?;
        let (offset, len) = plan.range(n);
        let open = || -> std::io::Result<File> {
            let mut file = File::open(&request.file)?;
            file.seek(SeekFrom::Start(offset))?;
            Ok(file)
        };
        let file = open().map_err(|e| PartFailure::Stop(e.into()))?;
        let mut reader = ProgressReader { inner: file.take(len), sent: 0, total: request.file_size, base, len, progress };
        let mut put = self.agent.put(part.url.as_str());
        for (name, value) in &part.headers {
            put = put.header(name.as_str(), value.as_str());
        }
        let result = put
            .header("Content-Length", len.to_string())
            .config()
            .timeout_global(None)
            .timeout_per_read(Some(IO_TIMEOUT))
            .timeout_per_write(Some(IO_TIMEOUT))
            .build()
            .send(ureq::SendBody::from_reader(&mut reader));
        let reply = match result {
            Ok(response) => read_reply(response).map_err(transient)?,
            Err(e) => {
                // The reader ends the body once the sign-in changed or the attempt was stopped (D90): report that.
                same_account().map_err(PartFailure::Stop)?;
                not_aborted().map_err(PartFailure::Stop)?;
                return Err(transient(transport_stop(&e)));
            }
        };
        if is_success(reply.status) {
            // Complete needs a non-blank ETag; for a verified upload the server uses the store's own (research A.4).
            let etag = reply.etag.as_deref().map(|e| e.trim().trim_matches('"').trim()).filter(|e| !e.is_empty()).map(str::to_string);
            return Ok(etag.unwrap_or_else(|| plan.digest(n).to_string()));
        }
        let (s3_code, _) = s3_error(&reply.body);
        let reason = match &s3_code {
            Some(code) => format!("Storage did not accept part {n} (HTTP {} {code}).", reply.status),
            None => format!("Storage did not accept part {n} (HTTP {}).", reply.status),
        };
        Err(match reply.status {
            s @ 300..=399 => PartFailure::Stop(storage_redirect(s)),
            408 | 429 | 500..=599 => PartFailure::Transient { after_ms: reply.retry_after_ms.unwrap_or(0), reason },
            400 if matches!(s3_code.as_deref(), Some("RequestTimeout" | "IncompleteBody" | "SlowDown")) => {
                PartFailure::Transient { after_ms: 0, reason }
            }
            400 if matches!(s3_code.as_deref(), Some("BadDigest" | "InvalidDigest" | "XAmzContentSHA256Mismatch")) => {
                PartFailure::DigestRefused { reason }
            }
            403 | 404 => PartFailure::UrlRefused { reason },
            400 | 401 => {
                PartFailure::Stop(Stop::Retry { after_ms: 0, reason: format!("{reason} {TO_SINGLE_NOTE}"), forget: Forget::Session })
            }
            s => PartFailure::Stop(Stop::Reject { code: format!("storage.{s}"), message: default_message(s) }),
        })
    }

    /// `POST …/multipart/<session>/complete` with every part's number, ETag and SHA-256, in order.
    fn complete_parts(
        &self,
        remote_id: &str,
        upload_id: &str,
        request: &UploadRequest,
        plan: &PartPlan,
        parts: &[CompletedPart],
    ) -> std::result::Result<Completed, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "multipart", upload_id, "complete"])?;
        let list: Vec<Value> =
            parts.iter().map(|p| json!({ "part_number": p.part_number, "etag": p.etag, "sha256": p.sha256_hex })).collect();
        let reply = self.api(Method::Post, &url, Some(&json!({ "parts": list })), None)?;
        if is_success(reply.status) {
            check_finished(parse_json(&reply.body).as_ref(), remote_id, request, &plan.fingerprint)?;
            return Ok(Completed::Done);
        }
        // Not raised by today's server at complete; handled like finalize does.
        if let Some(id) = duplicate_of(&reply) {
            return Err(Stop::AlreadyStored { remote_id: id });
        }
        let code = api_error(&reply.body, reply.status).0;
        if reply.status == 409 && code == PARTS_MISSING {
            return Ok(Completed::Missing);
        }
        if reply.status == 409 && code == PART_MISMATCH {
            return Ok(Completed::Mismatch(mismatched_part(&reply.body)));
        }
        if parts_session_gone(&reply) {
            return Ok(Completed::Gone);
        }
        Err(classify(&reply))
    }

    /// The part list of a multipart session (`GET …/multipart/<session>/parts`): the authority for what the store holds.
    fn manifest(&self, remote_id: &str, upload_id: &str) -> std::result::Result<SessionState, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "multipart", upload_id, "parts"])?;
        let reply = self.api(Method::Get, &url, None, None)?;
        if is_success(reply.status) {
            let v = parse_json(&reply.body).ok_or_else(|| unexpected("the part list is not JSON"))?;
            return manifest_from(&v, Some(upload_id)).map(SessionState::Live).ok_or_else(|| unexpected("the part list has no session"));
        }
        if parts_session_gone(&reply) {
            return Ok(SessionState::Gone);
        }
        Err(classify(&reply))
    }

    /// The multipart session of `remote_id` the server knows by this copy's fingerprint (an attempt whose answer, or
    /// journal write, was lost started it), while it is in progress. Only a shortcut: an answer that does not name a
    /// session of this very recording, or a refused lookup, leads to a new session.
    fn lookup_parts(&self, workspace_id: &str, fingerprint: &str, remote_id: &str) -> std::result::Result<Option<String>, Stop> {
        let mut url = self.url(&["recordings", "api", "recordings", "uploads", "lookup"])?;
        url.query_pairs_mut().append_pair("fingerprint", fingerprint).append_pair("workspace_id", workspace_id);
        let reply = self.api(Method::Get, &url, None, None)?;
        if !is_success(reply.status) {
            tracing::info!(status = reply.status, "the lookup of an upload in parts was refused; a new one is started");
            return Ok(None);
        }
        let Some(v) = parse_json(&reply.body) else {
            return Ok(None);
        };
        let found = find_bool(&v, &["found"]) == Some(true);
        let in_progress = find_text(&v, &["state"]).is_some_and(|s| s.eq_ignore_ascii_case("in_progress"));
        let ours = find_text(&v, &["recording_id"]).is_some_and(|id| id == remote_id);
        Ok(find_text(&v, &["upload_id"]).filter(|id| found && in_progress && ours && is_plain_id(id)))
    }

    /// `POST …/recordings/<id>/multipart` with the exact size and this copy's fingerprint (a verified upload, research
    /// A.2): the store's upload is created and every other open session of the recording is superseded.
    fn start_parts(
        &self,
        remote_id: &str,
        request: &UploadRequest,
        plan: &PartPlan,
        created_now: bool,
    ) -> std::result::Result<Manifest, Stop> {
        let url = self.url(&["recordings", "api", "recordings", remote_id, "multipart"])?;
        let body = json!({
            "file_size_bytes": request.file_size,
            "content_type": request.content_type,
            "filename": request.filename,
            "fingerprint": plan.fingerprint,
            "allow_duplicate": false,
        });
        let reply = self.api(Method::Post, &url, Some(&body), None)?;
        if !is_success(reply.status) {
            if let Some(id) = duplicate_of(&reply) {
                return Err(Stop::AlreadyStored { remote_id: id });
            }
            if matches!(reply.status, 404 | 410) && !created_now {
                return Err(recording_gone());
            }
            if reply.status == 409 && api_error(&reply.body, reply.status).0 == INVALID_STATE {
                return Err(self.refused_for_state(remote_id, &reply));
            }
            return Err(classify(&reply));
        }
        let v = parse_json(&reply.body).ok_or_else(|| unexpected("the upload in parts is not JSON"))?;
        let manifest = manifest_from(&v, None).ok_or_else(|| unexpected("the upload in parts has no session"))?;
        tracing::info!(
            remote_recording = %remote_id,
            parts = manifest.total_parts,
            part_bytes = manifest.part_size,
            "upload in parts started"
        );
        Ok(manifest)
    }

    /// The multipart session ended under this attempt (superseded, expired, finalized): what the recording holds decides.
    /// One that has its file counts as uploaded, a gone one is created again, and one that still waits gets a new
    /// session in parts on the next attempt.
    fn parts_session_ended(&self, remote_id: &str) -> Stop {
        match self.remote_state(remote_id) {
            Ok(Remote::Stored) => Stop::AlreadyStored { remote_id: remote_id.to_string() },
            Ok(Remote::Gone) => recording_gone(),
            Ok(Remote::Open) => Stop::Retry {
                after_ms: 0,
                reason: "The upload session in parts ended; the next attempt starts a new one.".into(),
                forget: Forget::ToParts,
            },
            Err(stop) => stop,
        }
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
        let result = self.run_upload(request, &mut resume, progress);
        if let Err(stop) = &result {
            // Founder, question 30: the token store removes a sign-in the server no longer renews, which moves the
            // account generation (or leaves no credential at all). Noted for the uploader, which then says that the
            // session expired instead of that the sign-in changed.
            let signed_out = account_changed() || matches!(stop, Stop::Fail(PipelineError::AuthRequired));
            if signed_out && self.tokens.session_expired() {
                note_session_expired();
            }
        }
        match result {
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
                    Forget::Recording => {
                        // Question 14: a recording in parts stays in parts when it has to be created again.
                        let parts = matches!(mode_of(&resume), Mode::Parts(_));
                        resume = UploadResume::default();
                        if parts {
                            resume.upload_id = Some(PARTS_MARK.to_string());
                        }
                    }
                    Forget::ToParts => {
                        resume.upload_id = Some(PARTS_MARK.to_string());
                        resume.completed_parts.clear();
                    }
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

/// Counts bytes as the transport pulls them from the file: `len` bytes (the file, or one part of it) on top of `base`
/// bytes already sent, of `total`.
struct ProgressReader<'a, R> {
    inner: R,
    sent: u64,
    total: u64,
    base: u64,
    len: u64,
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
            (self.progress)(self.base.saturating_add(self.sent.min(self.len)).min(self.total), self.total);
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
    let date = header("date");
    let body = response.body_mut().with_config().limit(MAX_BODY_BYTES).read_to_string().map_err(|e| transport_stop(&e))?;
    Ok(Reply { status, body, retry_after_ms, etag, date })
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
/// needs_payment …) means the server has the file. Session race (founder, question 22 e): `uploading` with a
/// `file_size_bytes` holds its file too, because only finalize writes that size; a session request of a racing retry
/// put the status back. That regression is logged with the server recording id.
fn remote_from(v: &Value) -> Remote {
    let status = find_text(v, &["status"]).unwrap_or_default().to_ascii_lowercase();
    if find_text(v, &["failure_reason"]).is_some()
        || matches!(status.as_str(), "error" | "failed" | "deleted" | "aborted" | "expired" | "cancelled")
    {
        Remote::Gone
    } else if status == "uploading" && find_u64(v, &["file_size_bytes"]).is_some_and(|size| size > 0) {
        let remote = find_text(v, &["id", "recording_id"]).unwrap_or_default();
        tracing::warn!(
            remote_recording = %remote,
            "the server shows a recording that holds its file as uploading (session race, question 22 e); it counts as uploaded"
        );
        Remote::Stored
    } else if matches!(status.as_str(), "" | "created" | "uploading" | "pending" | "initiated") {
        Remote::Open
    } else if matches!(
        status.as_str(),
        "queued"
            | "processing"
            | "transcribing"
            | "analyzing"
            | "summarizing"
            | "completed"
            | "ready"
            | "needs_payment"
            | "uploaded"
            | "stored"
            | "done"
    ) || find_u64(v, &["file_size_bytes"]).is_some_and(|size| size > 0)
    {
        Remote::Stored
    } else {
        tracing::warn!(status = %status, "unrecognized server recording status without stored size; treating as open");
        Remote::Open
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

/// D93: storage named another address; the file was not stored here and is not sent there.
fn storage_redirect(status: u16) -> Stop {
    Stop::Reject {
        code: "client.storage_redirect_refused".into(),
        message: format!("Storage answered with a redirect (HTTP {status}), which the app does not follow; the recording was not stored."),
    }
}

/// D74 and the session race (question 22 e) on the answer of a finished upload (finalize, complete). Today's server
/// echoes no hash; should one appear and differ, the recording was finished with another file: it cannot take this one
/// any more, and a retry would only find it "stored" and count it as sent. A status still `uploading` is logged with
/// the server recording id.
fn check_finished(v: Option<&Value>, remote_id: &str, request: &UploadRequest, fingerprint: &str) -> std::result::Result<(), Stop> {
    let other_sha =
        v.and_then(|v| find_text(v, &["sha256", "sha256_hex"])).is_some_and(|hash| !hash.eq_ignore_ascii_case(&request.sha256_hex));
    let other_fingerprint =
        !fingerprint.is_empty() && v.and_then(|v| find_text(v, &["fingerprint"])).is_some_and(|f| !f.eq_ignore_ascii_case(fingerprint));
    let other_size = v.and_then(|v| find_u64(v, &["file_size_bytes"])).is_some_and(|size| size != request.file_size);
    if other_sha || other_fingerprint || other_size {
        return Err(Stop::Reject { code: "client.finalize_mismatch".into(), message: OTHER_FILE_MESSAGE.into() });
    }
    if v.and_then(|v| find_text(v, &["status"])).is_some_and(|s| s.eq_ignore_ascii_case("uploading")) {
        tracing::warn!(
            remote_recording = %remote_id,
            "the server answered the finished upload with the status uploading (session race, question 22 e)"
        );
    }
    Ok(())
}

/// Research C.2: whether a failed single PUT moves the recording to parts for its next attempts. All of: the file
/// needs more than one part, body bytes went out (`sent`), and storage broke the body: a transport error before the
/// whole body went out (`status` `None`), 408, 5xx, 400 with S3 `RequestTimeout` or `IncompleteBody`, or 403 after the
/// whole body once the address had expired. Everything else keeps today's handling; API answers never get here.
fn switch_to_parts(file_size: u64, part_size: u64, sent: u64, status: Option<u16>, s3_code: Option<&str>, url_expired: bool) -> bool {
    if file_size <= part_size || sent == 0 {
        return false;
    }
    match status {
        None => sent < file_size,
        Some(408 | 500..=599) => true,
        Some(400) => matches!(s3_code, Some("RequestTimeout" | "IncompleteBody")),
        Some(403) => sent >= file_size && url_expired,
        Some(_) => false,
    }
}

/// `<Code>` and `<Message>` of an S3 error body (`<Error><Code>RequestTimeout</Code><Message>…</Message></Error>`): the
/// code only when it is one plain word, the message cleaned like every server text (D95).
fn s3_error(body: &str) -> (Option<String>, Option<String>) {
    let code = xml_element(body, "Code")
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_string);
    let message = xml_element(body, "Message").map(clean_server_text).filter(|m| !m.is_empty());
    (code, message)
}

/// Text of the first `<name>…</name>` in `body`.
fn xml_element<'a>(body: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = body.find(open.as_str())? + open.len();
    let end = start + body[start..].find(format!("</{name}>").as_str())?;
    Some(&body[start..end])
}

/// A SHA-256 as the store reports it, as lowercase hex: 64 hex digits, or the 44-character base64 S3 uses for
/// `ChecksumSHA256`.
fn sha256_hex_of(text: &str) -> Option<String> {
    let text = text.trim();
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(text.to_ascii_lowercase());
    }
    base64_decode(text).filter(|raw| raw.len() == 32).map(hex::encode)
}

/// Standard base64 with padding (RFC 4648 §4).
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        Some(u32::from(v))
    };
    let quads = bytes.len() / 4;
    let mut out = Vec::with_capacity(quads * 3);
    for (i, quad) in bytes.chunks(4).enumerate() {
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && i + 1 != quads) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = (n << 6) | value(c)?;
        }
        n <<= 6 * pad as u32;
        out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8][..3 - pad]);
    }
    Some(out)
}

/// A minted header the part PUT carries as it is (research A.4): a token name that is not framing, the host or a
/// credential, and a printable value.
fn copyable_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.!#$%&'*+^`|~".contains(&b))
        && !NOT_COPIED_HEADERS.iter().any(|h| h.eq_ignore_ascii_case(name))
        && value.len() <= MAX_HEADER_VALUE
        && value.bytes().all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
}

/// An id the server handed out that goes into a path, a query or the resume state: 1 to 128 ASCII letters, digits, `-`
/// or `_` (the server's ids are UUIDs).
fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The parts the store holds that this attempt counts as sent (research E.3, step 4): listed at their expected size
/// (the server lists no other) and with the digest of this copy's part, either the store's own SHA-256 or, when the
/// store reports none, the digest an earlier attempt journaled for that part. Each keeps the store's ETag.
fn trusted_parts(plan: &PartPlan, manifest: &Manifest, journaled: &[CompletedPart]) -> Vec<CompletedPart> {
    let mut parts: Vec<CompletedPart> = manifest
        .stored
        .iter()
        .filter(|p| (1..=plan.total()).contains(&p.part_number))
        .filter(|p| {
            let digest = plan.digest(p.part_number);
            match &p.sha256 {
                Some(stored) => stored == digest,
                None => journaled.iter().any(|j| j.part_number == p.part_number && j.sha256_hex == digest),
            }
        })
        .map(|p| CompletedPart { part_number: p.part_number, etag: p.etag.clone(), sha256_hex: plan.digest(p.part_number).to_string() })
        .collect();
    parts.sort_by_key(|p| p.part_number);
    parts.dedup_by_key(|p| p.part_number);
    parts
}

/// [`Manifest`] of a multipart answer (the start, a part list): `upload_id` (else `fallback_id`), `part_size_bytes`,
/// `total_parts` and the parts the store holds (`uploaded_parts`).
fn manifest_from(v: &Value, fallback_id: Option<&str>) -> Option<Manifest> {
    let upload_id = find_text(v, &["upload_id"]).or_else(|| fallback_id.map(str::to_string)).filter(|id| is_plain_id(id))?;
    let part_size = find_u64(v, &["part_size_bytes"]).filter(|&size| size > 0)?;
    let total_parts = find_u64(v, &["total_parts"]).filter(|&total| total > 0)?;
    let stored = find_value(v, &["uploaded_parts"])
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(stored_part).collect())
        .unwrap_or_default();
    Some(Manifest { upload_id, part_size, total_parts, stored })
}

/// One `uploaded_parts` entry: `part_number`, the store's `etag` (quotes stripped) and its `sha256`, if any.
fn stored_part(v: &Value) -> Option<StoredPart> {
    let part_number = v.get("part_number").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).filter(|&n| n >= 1)?;
    let etag = v.get("etag").and_then(Value::as_str).map(|e| e.trim().trim_matches('"').trim().to_string()).filter(|e| !e.is_empty())?;
    let sha256 = v.get("sha256").and_then(Value::as_str).and_then(sha256_hex_of);
    Some(StoredPart { part_number, etag, sha256 })
}

/// A multipart answer that says the session can no longer be used: superseded, aborted or deleted (404, 410),
/// expired or finalized (409 `recording_upload_expired` or `recording_invalid_state`), or out of this account's reach
/// (403 `forbidden_workspace`).
fn parts_session_gone(reply: &Reply) -> bool {
    let code = || api_error(&reply.body, reply.status).0;
    matches!(reply.status, 404 | 410)
        || (reply.status == 409 && matches!(code().as_str(), UPLOAD_EXPIRED | INVALID_STATE))
        || (reply.status == 400 && code() == SESSION_EXPIRED)
        || (reply.status == 403 && code() == FORBIDDEN_WORKSPACE)
}

/// `params.part_number` of a `recording_upload_part_mismatch` refusal; 0 (the whole file) when it names none.
fn mismatched_part(body: &str) -> u32 {
    parse_json(body)
        .and_then(|v| v.get("params").and_then(|p| p.get("part_number")).and_then(Value::as_u64))
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

/// A stop of one part's PUT as a part failure: a retry that keeps everything (a transport error) is worth another try.
fn transient(stop: Stop) -> PartFailure {
    match stop {
        Stop::Retry { after_ms, reason, forget: Forget::Nothing } => PartFailure::Transient { after_ms, reason },
        other => PartFailure::Stop(other),
    }
}

/// Waits `ms` within an attempt in [`WAIT_SLICE`] steps: a stop or a changed sign-in ends it at once (D90, D47).
fn pause(ms: u64) -> std::result::Result<(), Stop> {
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        not_aborted()?;
        same_account()?;
        let now = Instant::now();
        if now >= until {
            return Ok(());
        }
        std::thread::sleep(WAIT_SLICE.min(until - now));
    }
}

/// How long a presigned address handed out in `reply` stays valid, on the server's own clock: its `expires_at` minus
/// the answer's `Date`, so a PC clock that is off does not matter. Without both, stapel's 15 minutes.
fn session_lifetime(reply: &Reply, v: &Value) -> Duration {
    let expires = find_text(v, &["expires_at"]).and_then(|t| t.parse::<i64>().ok().or_else(|| unix_from_iso8601(&t)));
    let now = reply.date.as_deref().and_then(unix_from_http_date);
    match (expires, now) {
        (Some(expires), Some(now)) => {
            Duration::from_secs(u64::try_from(expires.saturating_sub(now)).unwrap_or(0).min(MAX_SESSION_LIFETIME))
        }
        _ => SESSION_TTL,
    }
}

/// Seconds since 1970 of an RFC 3339 time as the server writes it (`2026-12-26T17:04:05.123456Z`, `…+00:00`,
/// `…-05:00`; also with a space for the `T`, no zone meaning UTC). The fraction is dropped.
fn unix_from_iso8601(text: &str) -> Option<i64> {
    let b = text.trim().as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (year, month, day) = (digits(&b[0..4])?, digits(&b[5..7])?, digits(&b[8..10])?);
    let (hour, minute, second) = (digits(&b[11..13])?, digits(&b[14..16])?, digits(&b[17..19])?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut zone = &b[19..];
    if let Some(fraction) = zone.strip_prefix(b".") {
        let n = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        zone = &fraction[n..];
    }
    let offset = match zone {
        [] | [b'Z' | b'z'] => 0,
        [sign, h1, h2, b':', m1, m2] | [sign, h1, h2, m1, m2] if matches!(sign, b'+' | b'-') => {
            let minutes = digits(&[*h1, *h2])? * 60 + digits(&[*m1, *m2])?;
            if *sign == b'+' {
                minutes * 60
            } else {
                -minutes * 60
            }
        }
        _ => return None,
    };
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second - offset)
}

/// Seconds since 1970 of an HTTP `Date` in the IMF-fixdate form servers send (`Sun, 06 Nov 1994 08:49:37 GMT`,
/// RFC 9110 §5.6.7). The obsolete forms are not read; a session then falls back to its default lifetime.
fn unix_from_http_date(text: &str) -> Option<i64> {
    let b = text.trim().as_bytes();
    if b.len() != 29 || &b[3..5] != b", " || b[7] != b' ' || b[11] != b' ' || b[16] != b' ' || b[19] != b':' || b[22] != b':' {
        return None;
    }
    if &b[25..] != b" GMT" {
        return None;
    }
    let day = digits(&b[5..7])?;
    let month = i64::try_from(MONTHS.iter().position(|m| m.as_bytes() == &b[8..11])?).ok()? + 1;
    let year = digits(&b[12..16])?;
    let (hour, minute, second) = (digits(&b[17..19])?, digits(&b[20..22])?, digits(&b[23..25])?);
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar (H. Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let year_of_era = y - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A run of ASCII digits as a number.
fn digits(b: &[u8]) -> Option<i64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    b.iter().try_fold(0i64, |n, c| n.checked_mul(10)?.checked_add(i64::from(c - b'0')))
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

fn find_u64(v: &Value, keys: &[&str]) -> Option<u64> {
    match find_value(v, keys)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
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

    /// A single-PUT session at `storage_url` that is valid for its default lifetime.
    fn session_at(storage_url: &str) -> Session {
        Session { storage_url: storage_url.into(), upload_id: "u-1".into(), valid_until: Instant::now() + SESSION_TTL }
    }

    fn reply(status: u16, body: &str) -> Reply {
        Reply { status, body: body.to_string(), retry_after_ms: None, etag: None, date: None }
    }

    /// A temp folder under the worktree's target folder (on D:), removed on drop.
    fn temp_dir(prefix: &str) -> tempfile::TempDir {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        std::fs::create_dir_all(&target).expect("target tmp");
        tempfile::Builder::new().prefix(prefix).tempdir_in(&target).expect("temp dir")
    }

    /// `len` bytes that differ from part to part.
    fn sample_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31) ^ (i >> 7)) as u8).collect()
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
        match backend.put_file(&session_at("http://127.0.0.1:9/storage/obj"), &request, &|_, _| {}) {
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
        let mut reader =
            ProgressReader { inner: std::io::Cursor::new(vec![7u8; 64]), sent: 0, total: 64, base: 0, len: 64, progress: &progress };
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
        match backend.put_file(&session_at("http://127.0.0.1:9/storage/obj"), &dummy_request(Path::new("missing.opus")), &|_, _| {}) {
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
        match classify(&reply(422, body)) {
            Stop::Reject { message, .. } => assert_eq!(message, "Bad request INFO upload finished daolpux"),
            _ => panic!("422 is a rejection"),
        }
        let busy = r#"{"code":"error.503.busy","message":"down\u2028for\tmaintenance\u0000\u200f"}"#;
        match classify(&reply(503, busy)) {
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
        // Question 22 e: only finalize writes the size, so `uploading` with one holds its file.
        assert_eq!(state(r#"{"id":"r","status":"uploading","file_size_bytes":12345}"#), Remote::Stored);
        assert_eq!(state(r#"{"id":"r","status":"uploading","file_size_bytes":"12345"}"#), Remote::Stored);
        assert_eq!(state(r#"{"id":"r","status":"uploading","file_size_bytes":null}"#), Remote::Open);
        assert_eq!(state(r#"{"id":"r","status":"uploading","file_size_bytes":0}"#), Remote::Open);
        assert_eq!(state(r#"{"id":"r","status":"uploading","file_size_bytes":12345,"failure_reason":"upload_abandoned"}"#), Remote::Gone);
        // W-R2: unrecognized status without stored size is never silently treated as Stored.
        assert_eq!(state(r#"{"id":"r","status":"mystery_state"}"#), Remote::Open);
        assert_eq!(state(r#"{"id":"r","status":"mystery_state","file_size_bytes":12345}"#), Remote::Stored);
        for status in ["aborted", "expired", "cancelled"] {
            assert_eq!(state(&format!(r#"{{"id":"r","status":"{status}"}}"#)), Remote::Gone, "{status}");
        }
    }

    #[test]
    fn live_guest_entitlement_payload_parses_as_blocked_with_derived_rate() {
        let v: Value = serde_json::from_str(
            r#"{"full_length_allowed":false,"free_cap_seconds":0,"can_skip_payment":false,"reason":"email_required","free_used_seconds":0,"remaining_seconds":0,"credits_required":60,"credits_balance":null,"credits_shortfall":null,"covered_by":"none"}"#,
        )
        .expect("json");
        let e = entitlement_from(&v);
        assert_eq!(e.credits_balance, None);
        assert_eq!(e.free_cap_seconds, Some(0));
        assert_eq!(e.credits_per_minute, Some(1.0));
        assert_eq!(e.can_record, Some(false));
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
        let reply = |status: u16, body: &str| Reply { retry_after_ms: Some(7_000), ..reply(status, body) };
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
        let mut reader =
            ProgressReader { inner: std::io::Cursor::new(vec![7u8; 64]), sent: 0, total: 64, base: 0, len: 64, progress: &progress };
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

    #[test]
    fn part_plans_agree_with_fingerprint_v1_and_cut_exact_ranges() {
        let dir = temp_dir("part-plan");
        let path = dir.path().join("copy.opus");
        let bytes = sample_bytes(40_000);
        std::fs::write(&path, &bytes).expect("write");
        let plan = PartPlan::hash(&path, 40_000, 16_384).expect("plan");
        assert_eq!(plan.fingerprint, fingerprint_v1(&path, 40_000, 16_384).expect("fingerprint"));
        assert_eq!(plan.total(), 3);
        assert_eq!((plan.range(1), plan.range(2), plan.range(3)), ((0, 16_384), (16_384, 16_384), (32_768, 7_232)));
        for n in 1..=3 {
            let (offset, len) = plan.range(n);
            let slice = &bytes[usize::try_from(offset).expect("offset")..usize::try_from(offset + len).expect("end")];
            assert_eq!(plan.digest(n), hex::encode(Sha256::digest(slice)), "part {n}");
            assert_eq!(hash_range(&path, offset, len).expect("range"), plan.digest(n));
        }
        assert_eq!((plan.digest(0), plan.digest(4)), ("", ""));
        let part = |n: u32| CompletedPart { part_number: n, etag: "e".into(), sha256_hex: String::new() };
        assert_eq!(plan.bytes_of(&[part(3), part(1), part(1), part(9)]), 16_384 + 7_232, "each part once, unknown ones not at all");
        // The fingerprint binds the part size: the same bytes cut at 10 MiB give another one.
        assert_ne!(plan.fingerprint, fingerprint_v1(&path, 40_000, FINGERPRINT_PART_SIZE).expect("fingerprint"));
        // An exact multiple ends with a full part; an empty copy is one empty part.
        let exact = PartPlan::hash(&path, 32_768, 16_384).expect("plan");
        assert_eq!((exact.total(), exact.range(2)), (2, (16_384, 16_384)));
        let empty = PartPlan::hash(&path, 0, 16_384).expect("plan");
        assert_eq!((empty.total(), empty.range(1), empty.digest(1)), (1, (0, 0), hex::encode(Sha256::digest(b"")).as_str()));
        assert!(hash_range(&path, 39_000, 2_000).is_err(), "a range past the end is refused");
        assert!(PartPlan::hash(&path, 40_000, 3).is_err(), "more than 10 000 parts");
        assert!(part_size_fits(FINGERPRINT_PART_SIZE, 16 * 1024 * 1024 * 1024), "16 GiB is 1639 parts");
        assert!(!part_size_fits(0, 1) && !part_size_fits(MAX_PART_SIZE + 1, 1));
    }

    #[test]
    fn resume_ids_carry_the_mode_and_the_session() {
        let fingerprint = "ab".repeat(32);
        let resume = |id: &str| UploadResume {
            remote_recording_id: Some("rec-1".into()),
            upload_id: Some(id.to_string()),
            completed_parts: Vec::new(),
        };
        assert_eq!(mode_of(&UploadResume::default()), Mode::Single);
        assert_eq!(mode_of(&resume("8f14e45f-ceea-467a-9575-1a5a8d0b4a2b")), Mode::Single, "a single-PUT session id");
        assert_eq!(mode_of(&resume("mp:")), Mode::Parts(None));
        let session = PartsSession { upload_id: "mp-1".into(), fingerprint: fingerprint.clone() };
        let id = parts_id(Some(&session));
        assert_eq!(id, format!("mp:mp-1#{fingerprint}"));
        assert_eq!(mode_of(&resume(&id)), Mode::Parts(Some(session)));
        assert_eq!(parts_id(None), "mp:");
        // A damaged mark still means parts mode, only without a session to continue.
        for damaged in [
            "mp:mp-1".to_string(),
            format!("mp:#{fingerprint}"),
            format!("mp:mp-1#{}", "AB".repeat(32)),
            format!("mp:mp-1#{}", "ab".repeat(31)),
        ] {
            assert_eq!(mode_of(&resume(&damaged)), Mode::Parts(None), "{damaged}");
        }
    }

    #[test]
    fn only_a_broken_storage_body_switches_to_parts() {
        let (big, part) = (40_000u64, 16_384u64);
        // T1: the link broke mid-body; not before the first byte (offline) and not after the last (the answer was lost).
        assert!(switch_to_parts(big, part, 1, None, None, false));
        assert!(switch_to_parts(big, part, big - 1, None, None, false));
        assert!(!switch_to_parts(big, part, 0, None, None, false));
        assert!(!switch_to_parts(big, part, big, None, None, false));
        // T2 and T3.
        for status in [408u16, 500, 502, 503, 504] {
            assert!(switch_to_parts(big, part, 100, Some(status), None, false), "HTTP {status}");
        }
        assert!(switch_to_parts(big, part, 100, Some(400), Some("RequestTimeout"), false));
        assert!(switch_to_parts(big, part, 100, Some(400), Some("IncompleteBody"), false));
        assert!(!switch_to_parts(big, part, 100, Some(400), Some("BadDigest"), false));
        assert!(!switch_to_parts(big, part, 100, Some(400), None, false));
        // T4: 403 only after the whole body, once the address had expired.
        assert!(switch_to_parts(big, part, big, Some(403), Some("AccessDenied"), true));
        assert!(!switch_to_parts(big, part, big, Some(403), Some("AccessDenied"), false));
        assert!(!switch_to_parts(big, part, big - 1, Some(403), Some("AccessDenied"), true));
        // Never for other refusals, for a file of one part, or with nothing sent.
        for status in [401u16, 404, 409, 411, 413, 429] {
            assert!(!switch_to_parts(big, part, big, Some(status), None, true), "HTTP {status}");
        }
        assert!(!switch_to_parts(part, part, 100, Some(503), None, false), "one part is the same single request");
        assert!(!switch_to_parts(big, part, 0, Some(503), None, false));
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>RequestTimeout</Code><Message>Your socket connection \
                    to the server was not read from or written to within the timeout period.</Message><RequestId>1</RequestId></Error>";
        let (code, message) = s3_error(body);
        assert_eq!(code.as_deref(), Some("RequestTimeout"));
        assert!(message.is_some_and(|m| m.starts_with("Your socket connection")));
        assert_eq!(s3_error("<Error><Code>Bad Code<x></Code></Error>").0, None, "a code that is not one plain word");
        assert_eq!(
            s3_error("<Error><Message>Request has expired\r\nINFO forged</Message></Error>").1.as_deref(),
            Some("Request has expired INFO forged")
        );
        assert_eq!(s3_error("not xml"), (None, None));
        assert_eq!(s3_error("<Code>unterminated"), (None, None));
    }

    #[test]
    fn server_clocks_are_read_exactly() {
        // RFC 9110's own example.
        assert_eq!(unix_from_http_date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(784_111_777));
        assert_eq!(unix_from_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        let at = unix_from_http_date("Sat, 26 Dec 2026 17:04:05 GMT").expect("date");
        for iso in [
            "2026-12-26T17:04:05Z",
            "2026-12-26T17:04:05.123456+00:00",
            "2026-12-26T12:04:05-05:00",
            "2026-12-26 17:04:05",
            "2026-12-26T22:34:05+0530",
        ] {
            assert_eq!(unix_from_iso8601(iso), Some(at), "{iso}");
        }
        assert_eq!(
            unix_from_iso8601("2024-03-01T00:00:00Z").zip(unix_from_iso8601("2024-02-29T00:00:00Z")).map(|(a, b)| a - b),
            Some(86_400)
        );
        for bad in [
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 36 Nov 1994 08:49:37 GMT",
        ] {
            assert_eq!(unix_from_http_date(bad), None, "{bad}");
        }
        for bad in ["2026-13-01T00:00:00Z", "2026-12-26T17:04:05+0", "2026-12-26T17:04:05.", "26.12.2026", "2026-12-26T17:04:05Zjunk"] {
            assert_eq!(unix_from_iso8601(bad), None, "{bad}");
        }
        // The address lives as long as the server's own clock says, whatever this PC's clock shows.
        let dated = Reply { date: Some("Sat, 26 Dec 2026 17:04:05 GMT".into()), ..reply(201, "{}") };
        let expiring = |at: &str| json!({ "upload_id": "u", "expires_at": at });
        assert_eq!(session_lifetime(&dated, &expiring("2026-12-26T17:19:05Z")), Duration::from_secs(900));
        assert_eq!(session_lifetime(&dated, &expiring("2026-12-26T12:05:05-05:00")), Duration::from_secs(60));
        assert_eq!(session_lifetime(&dated, &expiring("2026-12-26T17:00:00Z")), Duration::ZERO, "already past");
        assert_eq!(session_lifetime(&dated, &expiring("2027-12-26T17:00:00Z")), Duration::from_secs(MAX_SESSION_LIFETIME));
        assert_eq!(session_lifetime(&reply(201, "{}"), &expiring("2026-12-26T17:19:05Z")), SESSION_TTL, "no Date header");
        assert_eq!(session_lifetime(&dated, &json!({ "upload_id": "u" })), SESSION_TTL, "no expires_at");
    }

    #[test]
    fn store_digests_minted_headers_and_ids_are_read_strictly() {
        // RFC 4648 §10.
        for (text, plain) in
            [("Zg==", "f"), ("Zm8=", "fo"), ("Zm9v", "foo"), ("Zm9vYg==", "foob"), ("Zm9vYmE=", "fooba"), ("Zm9vYmFy", "foobar")]
        {
            assert_eq!(base64_decode(text).as_deref(), Some(plain.as_bytes()), "{text}");
        }
        for bad in ["", "Zg=", "Z===", "Zg==Zg==", "Zm9*"] {
            assert_eq!(base64_decode(bad), None, "{bad}");
        }
        // SHA-256 of nothing, in the base64 S3 reports for ChecksumSHA256 and in hex.
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(sha256_hex_of("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=").as_deref(), Some(empty));
        assert_eq!(sha256_hex_of(&empty.to_ascii_uppercase()).as_deref(), Some(empty));
        assert_eq!(sha256_hex_of("Zm9v"), None, "three bytes are no SHA-256");
        assert_eq!(sha256_hex_of(&"g".repeat(64)), None);
        // Minted headers go out as they are, except framing, the host and credentials.
        assert!(copyable_header("x-amz-checksum-sha256", "47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="));
        assert!(copyable_header("x-amz-sdk-checksum-algorithm", "SHA256"));
        assert!(copyable_header("Content-Type", "audio/ogg"));
        for name in ["Host", "content-length", "Transfer-Encoding", "Connection", "Authorization", "Cookie", "Expect"] {
            assert!(!copyable_header(name, "x"), "{name}");
        }
        assert!(!copyable_header("x-amz-meta-a", "a\r\nInjected: 1"), "no header injection");
        assert!(!copyable_header("bad header", "v"));
        assert!(!copyable_header("", "v"));
        assert!(!copyable_header("x-long", &"a".repeat(MAX_HEADER_VALUE + 1)));
        // Ids that go into paths and the resume state.
        assert!(is_plain_id("mp-1") && is_plain_id("8f14e45f-ceea-467a-9575-1a5a8d0b4a2b"));
        for bad in ["", "a/b", "..", "a b", "mp:1", "a#b"] {
            assert!(!is_plain_id(bad), "{bad}");
        }
        assert!(!is_plain_id(&"x".repeat(129)));
    }

    #[test]
    fn the_store_part_list_decides_which_parts_count() {
        let dir = temp_dir("trusted-parts");
        let path = dir.path().join("copy.opus");
        std::fs::write(&path, sample_bytes(40_000)).expect("write");
        let plan = PartPlan::hash(&path, 40_000, 16_384).expect("plan");
        let v = json!({
            "upload_id": "mp-1", "recording_id": "rec-1", "part_size_bytes": 16_384, "total_parts": 3,
            "uploaded_parts": [
                { "part_number": 1, "etag": "\"e1\"", "size": 16_384, "sha256": plan.digest(1) },
                { "part_number": 2, "etag": "e2", "size": 16_384, "sha256": "00".repeat(32) },
                { "part_number": 3, "etag": "e3", "size": 7_232, "sha256": null },
                { "part_number": 0, "etag": "e0", "sha256": null },
                { "part_number": 4, "etag": "e4", "sha256": null },
                { "part_number": 1, "etag": " ", "sha256": null }
            ],
            "missing": [2], "parts": []
        });
        let manifest = manifest_from(&v, None).expect("manifest");
        assert!(plan.fits(&manifest));
        assert_eq!(
            manifest.stored.iter().map(|p| p.part_number).collect::<Vec<_>>(),
            vec![1, 2, 3, 4],
            "part 0 and a blank ETag are dropped"
        );
        // Part 1: the store's digest is this copy's. Part 2: another digest. Part 3: none, so only a journaled one counts.
        let numbers = |parts: &[CompletedPart]| parts.iter().map(|p| (p.part_number, p.etag.clone())).collect::<Vec<_>>();
        assert_eq!(numbers(&trusted_parts(&plan, &manifest, &[])), vec![(1, "e1".to_string())]);
        let journaled = [CompletedPart { part_number: 3, etag: "old".into(), sha256_hex: plan.digest(3).into() }];
        let trusted = trusted_parts(&plan, &manifest, &journaled);
        assert_eq!(numbers(&trusted), vec![(1, "e1".to_string()), (3, "e3".to_string())], "the store's ETag wins");
        assert!(trusted.iter().all(|p| p.sha256_hex == plan.digest(p.part_number)));
        let other_copy = [CompletedPart { part_number: 3, etag: "old".into(), sha256_hex: "11".repeat(32) }];
        assert_eq!(trusted_parts(&plan, &manifest, &other_copy).len(), 1, "a journaled digest of another copy does not count");
        // Digests the store reports in base64 count the same.
        let raw = hex::decode(plan.digest(2)).expect("hex");
        let in_base64 = json!({ "upload_id": "mp-1", "part_size_bytes": 16_384, "total_parts": 3,
            "uploaded_parts": [{ "part_number": 2, "etag": "e2", "sha256": base64(&raw) }] });
        assert_eq!(numbers(&trusted_parts(&plan, &manifest_from(&in_base64, None).expect("manifest"), &[])), vec![(2, "e2".to_string())]);
        // Wrapped answers and numbers as text are read; a session without the promised fields is none.
        let wrapped = json!({ "data": { "upload_id": "mp-2", "part_size_bytes": "16384", "total_parts": 3, "parts": [] } });
        assert_eq!(manifest_from(&wrapped, None).map(|m| (m.upload_id, m.part_size)), Some(("mp-2".into(), 16_384)));
        assert_eq!(
            manifest_from(&json!({ "part_size_bytes": 16_384, "total_parts": 3 }), Some("mp-1")).map(|m| m.upload_id),
            Some("mp-1".into())
        );
        assert!(manifest_from(&json!({ "upload_id": "mp/1", "part_size_bytes": 1, "total_parts": 1 }), None).is_none());
        assert!(manifest_from(&json!({ "upload_id": "mp-1", "part_size_bytes": 0, "total_parts": 1 }), None).is_none());
        assert!(manifest_from(&json!({ "upload_id": "mp-1", "part_size_bytes": 1 }), None).is_none());
    }

    #[test]
    fn multipart_answers_that_end_a_session() {
        let error = |status: u16, code: &str| reply(status, &format!(r#"{{"localizable_error":"{code}","error":"x","params":{{}}}}"#));
        for (status, code) in [
            (404, "error.404.upload_session_not_found"),
            (404, "error.404.recording_not_found"),
            (409, UPLOAD_EXPIRED),
            (409, INVALID_STATE),
            (403, FORBIDDEN_WORKSPACE),
        ] {
            assert!(parts_session_gone(&error(status, code)), "{status} {code}");
        }
        for (status, code) in [
            (409, PARTS_MISSING),
            (409, PART_MISMATCH),
            (403, "error.403.email_required"),
            (503, "error.503.recording_upload_unverifiable"),
        ] {
            assert!(!parts_session_gone(&error(status, code)), "{status} {code}");
        }
        assert_eq!(mismatched_part(r#"{"localizable_error":"error.409.recording_upload_part_mismatch","params":{"part_number":7}}"#), 7);
        assert_eq!(mismatched_part(r#"{"localizable_error":"error.409.recording_upload_part_mismatch","params":{"part_number":0}}"#), 0);
        assert_eq!(mismatched_part(r#"{"params":{}}"#), 0);
        assert_eq!(mismatched_part("not json"), 0);
    }

    #[test]
    fn abort_upload_sends_nothing_without_a_multipart_session() {
        let backend = IronMemoBackend::new("https://app.ironmemo.com", Arc::new(OneCredential)).expect("backend");
        let fp = "ab".repeat(32);
        let session = format!("mp:session-1#{fp}");
        assert_eq!(multipart_session_for_abort(None), None);
        assert_eq!(multipart_session_for_abort(Some("")), None);
        assert_eq!(multipart_session_for_abort(Some("mp:")), None);
        assert_eq!(multipart_session_for_abort(Some("up-7")), None);
        assert_eq!(multipart_session_for_abort(Some("mp:session-1")), None);
        assert_eq!(multipart_session_for_abort(Some(&format!("mp:#{fp}"))), None);
        assert_eq!(multipart_session_for_abort(Some(&session)), Some("session-1"));
        // None of these open a socket. A regression that always DELETEs would block on the network.
        assert!(backend.abort_upload("", None).is_ok());
        assert!(backend.abort_upload("rec-1", Some("up-7")).is_ok());
        assert!(backend.abort_upload("rec-1", None).is_ok());
        assert!(backend.abort_upload("", Some(&session)).is_ok());
        assert!(backend.abort_upload("rec/1", Some(&session)).is_ok());
    }

    /// Standard base64 with padding, for the store's digests in these tests.
    fn base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
                } else {
                    out.push('=');
                }
            }
        }
        out
    }
}

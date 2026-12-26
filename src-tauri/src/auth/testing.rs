//! Test doubles of the sign-in modules: JWTs made at run time (never written out in the source), a scripted sign-in
//! server ([`FakeApi`]), a window side that records the pages it was asked to open ([`FakeHost`]), a loopback HTTP
//! server with scripted answers for the real client ([`ScriptedServer`]) and a capture of the log ([`capture_logs`]).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};
use url::Url;

use super::signin::LoginHost;
use super::stapel::{self, Capabilities, QrPoll, QrTicket, Renewed, StapelApi, StapelError, TokenPair, TotpAnswer, Verified};
use crate::test_support::Gate;
use crate::util::lock;

/// A JWT with these claims (unsigned: the app never verifies one).
pub(crate) fn jwt(claims: Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(json!({ "alg": "HS256", "typ": "JWT" }).to_string());
    let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("{header}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"test-signature"))
}

/// Unix seconds now.
pub(crate) fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A token pair as the server hands it out: an access JWT for `email` valid for an hour, a refresh JWT valid for a week.
pub(crate) fn pair_for(email: &str, guest: bool) -> TokenPair {
    let now = now_s();
    TokenPair {
        access: jwt(json!({ "token_type": "access", "exp": now + 3600, "iat": now, "email": email, "is_anonymous": guest })),
        refresh: jwt(json!({ "token_type": "refresh", "exp": now + 604_800, "iat": now, "jti": format!("r-{email}") })),
    }
}

/// The production agent configuration without proxy discovery and with a shorter time limit.
pub(crate) fn loopback_agent() -> ureq::Agent {
    crate::auth::http::token_agent_config()
        .user_agent(stapel::USER_AGENT)
        .timeout_global(Some(Duration::from_secs(10)))
        .proxy(None)
        .build()
        .into()
}

type Script<T> = Mutex<VecDeque<Result<T, StapelError>>>;

/// The next scripted answer; the last one repeats.
fn next<T: Clone>(script: &Script<T>, call: &str) -> Result<T, StapelError> {
    let mut queue = lock(script);
    match queue.len() {
        0 => panic!("the fake sign-in server has no answer for {call}"),
        1 => queue[0].clone(),
        _ => queue.pop_front().unwrap_or_else(|| panic!("the fake sign-in server lost its answers for {call}")),
    }
}

fn set<T>(script: &Script<T>, answers: Vec<Result<T, StapelError>>) {
    *lock(script) = answers.into();
}

/// A refusal as the server sends it.
pub(crate) fn refusal(status: u16, key: &str) -> StapelError {
    StapelError::refusal(status, Some(&json!({ "localizable_error": key, "error": "text for people", "params": {} })))
}

/// A refusal with `params`.
pub(crate) fn refusal_with(status: u16, key: &str, params: Value) -> StapelError {
    StapelError::refusal(status, Some(&json!({ "localizable_error": key, "error": "text for people", "params": params })))
}

/// The sign-in server as scripted by a test: every call takes the next answer of its script (the last one repeats),
/// is written to the call log, and waits at a gate when the test holds that call.
pub(crate) struct FakeApi {
    base: Url,
    capabilities: Script<Capabilities>,
    generate: Script<(String, String, Duration)>,
    status: Script<QrPoll>,
    reject: Script<()>,
    request: Script<Option<String>>,
    verify: Script<Verified>,
    totp: Script<Verified>,
    renew: Script<Renewed>,
    logout: Script<()>,
    calls: Mutex<Vec<String>>,
    gates: Mutex<HashMap<&'static str, Arc<Gate>>>,
}

impl FakeApi {
    /// A server on the production base that offers both methods and accepts rejects and logouts.
    pub(crate) fn new() -> Self {
        let both = Capabilities {
            qr: true,
            email: true,
            email_code_length: Some(6),
            totp_code_length: Some(6),
            ttl_seconds: Some(600),
            resend_cooldown_seconds: Some(30),
        };
        Self {
            base: Url::parse(stapel::DEFAULT_AUTH_BASE).unwrap_or_else(|_| panic!("the production base is a URL")),
            capabilities: Mutex::new(VecDeque::from([Ok(both)])),
            generate: Mutex::default(),
            status: Mutex::default(),
            reject: Mutex::new(VecDeque::from([Ok(())])),
            request: Mutex::default(),
            verify: Mutex::default(),
            totp: Mutex::default(),
            renew: Mutex::default(),
            logout: Mutex::new(VecDeque::from([Ok(())])),
            calls: Mutex::default(),
            gates: Mutex::default(),
        }
    }

    pub(crate) fn set_capabilities(&self, answer: Result<Capabilities, StapelError>) {
        set(&self.capabilities, vec![answer]);
    }
    pub(crate) fn on_generate(&self, answers: Vec<Result<(String, String, Duration), StapelError>>) {
        set(&self.generate, answers);
    }
    pub(crate) fn on_status(&self, answers: Vec<Result<QrPoll, StapelError>>) {
        set(&self.status, answers);
    }
    pub(crate) fn on_request(&self, answers: Vec<Result<Option<String>, StapelError>>) {
        set(&self.request, answers);
    }
    pub(crate) fn on_verify(&self, answers: Vec<Result<Verified, StapelError>>) {
        set(&self.verify, answers);
    }
    pub(crate) fn on_totp(&self, answers: Vec<Result<Verified, StapelError>>) {
        set(&self.totp, answers);
    }
    pub(crate) fn on_renew(&self, answers: Vec<Result<Renewed, StapelError>>) {
        set(&self.renew, answers);
    }

    /// From now on `call` waits at the returned gate until the test opens it.
    pub(crate) fn hold(&self, call: &'static str) -> Arc<Gate> {
        let gate = Arc::new(Gate::default());
        lock(&self.gates).insert(call, gate.clone());
        gate
    }

    /// Calls so far, in order, with their arguments (`qr_status <key>`, `email_verify <email> <code>`, ...).
    pub(crate) fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }

    /// Calls so far that start with `prefix`.
    pub(crate) fn calls_of(&self, prefix: &str) -> Vec<String> {
        self.calls().into_iter().filter(|c| c.starts_with(prefix)).collect()
    }

    fn enter(&self, call: &'static str, entry: String) {
        lock(&self.calls).push(entry);
        let gate = lock(&self.gates).get(call).cloned();
        if let Some(gate) = gate {
            gate.wait();
        }
    }
}

impl StapelApi for FakeApi {
    fn base(&self) -> &Url {
        &self.base
    }

    fn capabilities(&self) -> Result<Capabilities, StapelError> {
        self.enter("capabilities", "capabilities".into());
        next(&self.capabilities, "capabilities")
    }

    fn qr_generate(&self) -> Result<QrTicket, StapelError> {
        self.enter("qr_generate", "qr_generate".into());
        next(&self.generate, "qr_generate").map(|(key, nonce, expires_in)| QrTicket { key, nonce, expires_in })
    }

    fn qr_status(&self, key: &str, nonce: &str) -> Result<QrPoll, StapelError> {
        self.enter("qr_status", format!("qr_status {key} {nonce}"));
        next(&self.status, "qr_status")
    }

    fn qr_reject(&self, key: &str) -> Result<(), StapelError> {
        self.enter("qr_reject", format!("qr_reject {key}"));
        next(&self.reject, "qr_reject")
    }

    fn email_request(&self, email: &str) -> Result<Option<String>, StapelError> {
        self.enter("email_request", format!("email_request {email}"));
        next(&self.request, "email_request")
    }

    fn email_verify(&self, email: &str, code: &str) -> Result<Verified, StapelError> {
        self.enter("email_verify", format!("email_verify {email} {code}"));
        next(&self.verify, "email_verify")
    }

    fn totp_verify(&self, challenge: &str, answer: &TotpAnswer) -> Result<Verified, StapelError> {
        let entry = match answer {
            TotpAnswer::Code(code) => format!("totp_verify {challenge} code {code}"),
            TotpAnswer::BackupCode(backup) => format!("totp_verify {challenge} backup {backup}"),
        };
        self.enter("totp_verify", entry);
        next(&self.totp, "totp_verify")
    }

    fn refresh(&self, refresh: &str) -> Result<Renewed, StapelError> {
        self.enter("refresh", format!("refresh {refresh}"));
        next(&self.renew, "refresh")
    }

    fn logout(&self, refresh: &str) -> Result<(), StapelError> {
        self.enter("logout", format!("logout {refresh}"));
        next(&self.logout, "logout")
    }
}

/// The window side of a sign-in in tests: records the pages it was asked to open and how often the main window was
/// shown; refuses to open a page while `refuse` is set.
#[derive(Default)]
pub(crate) struct FakeHost {
    opened: Mutex<Vec<String>>,
    shown: AtomicUsize,
    pub(crate) refuse: AtomicBool,
}

impl FakeHost {
    /// Pages opened so far.
    pub(crate) fn opened(&self) -> Vec<String> {
        lock(&self.opened).clone()
    }

    /// Times the main window was shown.
    pub(crate) fn shown(&self) -> usize {
        self.shown.load(Ordering::SeqCst)
    }
}

impl LoginHost for FakeHost {
    fn open_browser(&self, url: &str) -> Result<(), String> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err("no browser".to_string());
        }
        lock(&self.opened).push(url.to_string());
        Ok(())
    }

    fn show_main_window(&self) {
        self.shown.fetch_add(1, Ordering::SeqCst);
    }
}

/// An answer of the [`ScriptedServer`].
pub(crate) enum Reply {
    /// HTTP `status` with this body and extra header lines (`Name: value`).
    Answer { status: u16, content_type: &'static str, body: String, headers: Vec<String> },
    /// The connection is closed after the request was read, without an answer (a lost answer).
    Drop,
}

impl Reply {
    /// A JSON answer.
    pub(crate) fn json(status: u16, body: Value) -> Self {
        Self::json_with(status, body, Vec::new())
    }

    /// A JSON answer with extra header lines.
    pub(crate) fn json_with(status: u16, body: Value, headers: Vec<String>) -> Self {
        Self::Answer { status, content_type: "application/json", body: body.to_string(), headers }
    }

    /// Any other answer.
    pub(crate) fn raw(status: u16, content_type: &'static str, body: &str) -> Self {
        Self::Answer { status, content_type, body: body.to_string(), headers: Vec::new() }
    }

    fn same(&self) -> Self {
        match self {
            Self::Answer { status, content_type, body, headers } => {
                Self::Answer { status: *status, content_type, body: body.clone(), headers: headers.clone() }
            }
            Self::Drop => Self::Drop,
        }
    }
}

/// A request the [`ScriptedServer`] received.
#[derive(Debug, Clone)]
pub(crate) struct Received {
    /// `GET`, `POST`.
    pub(crate) method: String,
    /// The path with the base (`/auth/api/v1/qr/generate/`).
    pub(crate) path: String,
    /// Header lines, names in lower case.
    pub(crate) headers: Vec<(String, String)>,
    /// The body.
    pub(crate) body: String,
}

impl Received {
    /// The value of header `name` (lower case); several values are joined by `, `.
    pub(crate) fn header(&self, name: &str) -> Option<String> {
        let values: Vec<&str> = self.headers.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str()).collect();
        (!values.is_empty()).then(|| values.join(", "))
    }
}

/// Base path of the scripted server (as on the production server).
const SCRIPTED_BASE_PATH: &str = "/auth/api/v1/";

type Routes = HashMap<(String, String), VecDeque<Reply>>;

/// An HTTP server on 127.0.0.1 answering scripted replies per method and path below `/auth/api/v1/` (the last reply of a
/// route repeats; an unknown route answers 404 like the server with a method switched off). It records every request
/// and stops when dropped.
pub(crate) struct ScriptedServer {
    base: Url,
    received: Arc<Mutex<Vec<Received>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ScriptedServer {
    /// Serve `routes`: `(method, path below the base, replies)`.
    pub(crate) fn start(routes: Vec<(&str, &str, Vec<Reply>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("no loopback port: {e}"));
        listener.set_nonblocking(true).unwrap_or_else(|e| panic!("the listener cannot poll: {e}"));
        let address = listener.local_addr().unwrap_or_else(|e| panic!("no listener address: {e}"));
        let base = Url::parse(&format!("http://{address}{SCRIPTED_BASE_PATH}")).unwrap_or_else(|e| panic!("bad base: {e}"));
        let routes: Routes = routes
            .into_iter()
            .map(|(method, path, replies)| ((method.to_string(), format!("{SCRIPTED_BASE_PATH}{path}")), replies.into()))
            .collect();
        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let (received, stop) = (received.clone(), stop.clone());
            std::thread::Builder::new()
                .name("scripted-sign-in-server".into())
                .spawn(move || serve(&listener, routes, &received, &stop))
                .unwrap_or_else(|e| panic!("the scripted server cannot start: {e}"))
        };
        Self { base, received, stop, worker: Some(worker) }
    }

    /// `http://127.0.0.1:<port>/auth/api/v1/`.
    pub(crate) fn base(&self) -> Url {
        self.base.clone()
    }

    /// Requests so far, in order.
    pub(crate) fn requests(&self) -> Vec<Received> {
        lock(&self.received).clone()
    }
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve(listener: &TcpListener, mut routes: Routes, received: &Mutex<Vec<Received>>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = answer(stream, &mut routes, received);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn answer(stream: TcpStream, routes: &mut Routes, received: &Mutex<Vec<Received>>) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut parts = first.split_whitespace();
    let (method, target) = (parts.next().unwrap_or_default().to_string(), parts.next().unwrap_or_default().to_string());
    let mut headers = Vec::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim().to_string());
            if name == "content-length" {
                length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let path = target.split('?').next().unwrap_or_default().to_string();
    lock(received).push(Received {
        method: method.clone(),
        path: path.clone(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    });

    let reply = match routes.get_mut(&(method, path)) {
        Some(queue) if queue.len() > 1 => queue.pop_front().unwrap_or(Reply::Drop),
        Some(queue) => queue.front().map_or(Reply::Drop, Reply::same),
        None => Reply::json(404, json!({ "detail": "Not found." })),
    };
    let mut stream = stream;
    match reply {
        Reply::Drop => stream.shutdown(Shutdown::Both),
        Reply::Answer { status, content_type, body, headers } => {
            let mut head = format!(
                "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                if status < 400 { "OK" } else { "Refused" },
                body.len()
            );
            for line in &headers {
                head.push_str(line);
                head.push_str("\r\n");
            }
            head.push_str("\r\n");
            stream.write_all(head.as_bytes())?;
            stream.write_all(body.as_bytes())?;
            stream.flush()
        }
    }
}

/// Everything `work` logs at any level, also from the threads the sign-in starts (they carry the dispatcher along).
///
/// tracing caches per call site whether any dispatcher listens. While only one dispatcher is registered it asks the
/// default of whichever thread reaches a call site first, so a call site first reached by a test running in parallel
/// (whose default listens to nothing) would stay off for the capture too. With a second registered dispatcher it asks
/// every registered one, the capture included; `_second` is that one and lives as long as the capture.
pub(crate) fn capture_logs<T>(work: impl FnOnce() -> T) -> (T, String) {
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = {
        let buffer = buffer.clone();
        move || LogBuffer(buffer.clone())
    };
    let subscriber = tracing_subscriber::fmt()
        .with_writer(writer)
        .without_time()
        .with_ansi(false)
        .with_thread_names(true)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let result = tracing::subscriber::with_default(subscriber, work);
    let text = String::from_utf8_lossy(&lock(&buffer)).into_owned();
    (result, text)
}

struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_capture_sees_the_caller_and_the_threads_it_starts() {
        let ((), log) = capture_logs(|| {
            tracing::info!(answer = 42, "a line from the test thread");
            let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
            std::thread::spawn(move || tracing::dispatcher::with_default(&dispatch, || tracing::warn!("a line from a worker")))
                .join()
                .unwrap_or_else(|_| panic!("the worker panicked"));
        });
        assert!(log.contains("a line from the test thread") && log.contains("answer=42"), "{log:?}");
        assert!(log.contains("a line from a worker"), "{log:?}");
    }
}

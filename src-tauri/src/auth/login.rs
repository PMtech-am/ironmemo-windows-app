//! [`AuthManager`]: the one sign-in in progress, the sign-in services of this build and what the window may choose from
//! (founder answer 13).
//!
//! A new attempt replaces the one in progress, and a cancel or a sign-out ends it; every attempt has an id, and a worker
//! or a step that went to the network writes its result only while its id is still the one in progress (the same idea
//! as the account generation of D71). Phase changes are published as `AppEvent::Login` while the slot is held, so a
//! state of a replaced attempt can never follow the `Cancelled` that ended it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use audio_pipeline::ipc::{AppEvent, LoginMethod, LoginPhase, LoginState};
use audio_pipeline::EventSink;
use url::Url;

use super::http::TokenEndpoint;
use super::stapel::{Capabilities, StapelApi};
use super::{pkce, AuthError, DeepLinkOutcome, OAuthConfig, LOGIN_TTL};
use crate::util::{lock, now_ms};

/// How often a browser confirmation is polled (the server's documentation asks for every 5 s).
pub const BROWSER_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Cached server capabilities are fetched again after this long.
pub const CAPABILITIES_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// The sign-in servers of this build, set once at start (tests set fakes).
#[derive(Clone, Default)]
pub struct SignInServices {
    /// The IronMemo sign-in server (browser confirmation, e-mail code, renewal and server logout).
    pub stapel: Option<Arc<dyn StapelApi>>,
    /// The OAuth token endpoint of the fallback (code exchange).
    pub oauth: Option<Arc<dyn TokenEndpoint>>,
}

/// Wakes and stops the worker of an attempt (the browser poll, the OAuth deadline).
#[derive(Default)]
pub struct StopSignal {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl StopSignal {
    /// Stop the worker; it returns at its next wait or check.
    pub fn stop(&self) {
        *lock(&self.stopped) = true;
        self.changed.notify_all();
    }

    /// The worker was stopped.
    pub fn is_stopped(&self) -> bool {
        *lock(&self.stopped)
    }

    /// Wait up to `timeout`; `true` when the worker was stopped (at once or meanwhile).
    pub fn wait(&self, timeout: Duration) -> bool {
        let stopped = lock(&self.stopped);
        let (stopped, _) = self.changed.wait_timeout_while(stopped, timeout, |s| !*s).unwrap_or_else(PoisonError::into_inner);
        *stopped
    }
}

/// Memory-only values of an attempt.
enum Secret {
    /// Waiting for the server's first answer.
    Starting,
    /// A browser confirmation: the QR key, its device cookie, the page opened and when the key ends.
    Browser { key: String, nonce: String, scan_url: Url, deadline: Instant },
    /// An e-mail code was sent to `email` (the address as typed).
    EmailCode { email: String },
    /// The e-mail code was accepted; the account asks for its second factor.
    TwoFactor { email: String, challenge: String, width: u8, deadline: Instant },
    /// The OAuth fallback: PKCE state and verifier.
    Oauth { state: String, verifier: String, started: Instant },
}

/// The sign-in in progress.
struct Attempt {
    id: u64,
    method: LoginMethod,
    /// The state published last (`None` until the first one).
    state: Option<LoginState>,
    secret: Secret,
    /// A server step of this attempt is on the network (a second one is refused meanwhile).
    busy: bool,
    stop: Arc<StopSignal>,
}

/// An attempt that left the slot (replaced, cancelled, finished); its worker is already stopped.
pub struct Ended {
    /// Its method.
    pub method: LoginMethod,
    /// It had published a state (the window knows it).
    pub published: bool,
    /// The QR key of a browser confirmation, to reject at the server.
    pub browser_key: Option<String>,
}

impl Attempt {
    fn end(self) -> Ended {
        self.stop.stop();
        let browser_key = match self.secret {
            Secret::Browser { key, .. } => Some(key),
            _ => None,
        };
        Ended { method: self.method, published: self.state.is_some(), browser_key }
    }
}

/// A server step `submit_login_code` may run now.
pub struct Step {
    /// The attempt.
    pub id: u64,
    /// The state published last (the base of the next one).
    pub current: LoginState,
    /// What the code is checked against.
    pub kind: StepKind,
}

/// What a typed code is for.
pub enum StepKind {
    /// The e-mail code sent to `email`.
    EmailCode {
        /// The address as typed.
        email: String,
    },
    /// The second factor after the e-mail code.
    TwoFactor {
        /// The address as typed.
        email: String,
        /// The server's challenge (memory only).
        challenge: String,
        /// Digits of an authenticator code.
        width: u8,
        /// When the challenge ends.
        deadline: Instant,
    },
}

/// Why no step can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepRefusal {
    /// No code was asked for (no sign-in in `codeSent` or `twoFactorRequired`).
    NothingToCheck,
    /// A step of this sign-in is still on the network.
    Busy,
}

struct CachedCapabilities {
    value: Capabilities,
    fetched: Instant,
}

/// The sign-in methods in display order (founder answer 13): the browser confirmation and the e-mail code side by side
/// when the sign-in server offers them (both while its capabilities are unknown: an attempt then reports
/// `unavailable`), and OAuth only as the fallback, when it is configured and the browser confirmation is not offered.
pub fn offered_methods(stapel: bool, capabilities: Option<&Capabilities>, browser_gone: bool, oauth: bool) -> Vec<LoginMethod> {
    let browser = stapel && !browser_gone && capabilities.is_none_or(|c| c.qr);
    let email = stapel && capabilities.is_none_or(|c| c.email);
    let mut methods = Vec::with_capacity(2);
    if browser {
        methods.push(LoginMethod::Browser);
    }
    if email {
        methods.push(LoginMethod::EmailCode);
    }
    if oauth && !browser {
        methods.push(LoginMethod::Oauth);
    }
    methods
}

/// The sign-in in progress and the sign-in services (managed in `AppState::auth`).
pub struct AuthManager {
    services: Mutex<SignInServices>,
    slot: Mutex<Option<Attempt>>,
    next_id: AtomicU64,
    capabilities: Mutex<Option<CachedCapabilities>>,
    /// The browser confirmation answered 404 (switched off at the server): not offered until the app restarts.
    browser_gone: AtomicBool,
    poll_every_ms: AtomicU64,
}

impl Default for AuthManager {
    fn default() -> Self {
        Self {
            services: Mutex::default(),
            slot: Mutex::new(None),
            next_id: AtomicU64::new(0),
            capabilities: Mutex::new(None),
            browser_gone: AtomicBool::new(false),
            poll_every_ms: AtomicU64::new(u64::try_from(BROWSER_POLL_INTERVAL.as_millis()).unwrap_or(5_000)),
        }
    }
}

impl AuthManager {
    /// No sign-in services (local mode only) until [`Self::configure`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the sign-in services of this build.
    pub fn configure(&self, services: SignInServices) {
        *lock(&self.services) = services;
    }

    /// The IronMemo sign-in server, when this build has one.
    pub fn stapel(&self) -> Option<Arc<dyn StapelApi>> {
        lock(&self.services).stapel.clone()
    }

    /// The OAuth token endpoint, when OAuth is configured.
    pub fn oauth_endpoint(&self) -> Option<Arc<dyn TokenEndpoint>> {
        lock(&self.services).oauth.clone()
    }

    /// The methods the window may offer now (no network access); `oauth_configured` says whether this build has an
    /// OAuth client.
    pub fn login_methods(&self, oauth_configured: bool) -> Vec<LoginMethod> {
        let stapel = self.stapel().is_some();
        let capabilities = self.capabilities();
        offered_methods(stapel, capabilities.as_ref(), self.browser_gone.load(Ordering::SeqCst), oauth_configured)
    }

    /// The capabilities fetched last, if any.
    pub fn capabilities(&self) -> Option<Capabilities> {
        lock(&self.capabilities).as_ref().map(|c| c.value)
    }

    /// Fetch the server's capabilities (network) and keep them; `true` when they differ from the ones kept before. A
    /// failed fetch keeps what was known (logged).
    pub fn refresh_capabilities(&self) -> bool {
        let Some(api) = self.stapel() else {
            return false;
        };
        match api.capabilities() {
            Ok(value) => {
                let mut cached = lock(&self.capabilities);
                let changed = cached.as_ref().is_none_or(|c| c.value != value);
                *cached = Some(CachedCapabilities { value, fetched: Instant::now() });
                drop(cached);
                tracing::info!(browser = value.qr, email_code = value.email, "sign-in capabilities loaded");
                changed
            }
            Err(err) => {
                tracing::info!(status = ?err.status, error_key = %err.key, detail = err.detail, "sign-in capabilities could not be fetched");
                false
            }
        }
    }

    /// [`Self::refresh_capabilities`] when none are kept or they are older than [`CAPABILITIES_MAX_AGE`].
    pub fn refresh_capabilities_if_stale(&self) -> bool {
        let stale = lock(&self.capabilities).as_ref().is_none_or(|c| c.fetched.elapsed() >= CAPABILITIES_MAX_AGE);
        stale && self.refresh_capabilities()
    }

    /// The browser confirmation is switched off at the server: stop offering it until the app restarts. `true` when
    /// this changed the methods on offer.
    pub fn mark_browser_unavailable(&self) -> bool {
        !self.browser_gone.swap(true, Ordering::SeqCst)
    }

    /// How often a browser confirmation is polled.
    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_every_ms.load(Ordering::SeqCst))
    }

    /// Poll faster (tests).
    #[cfg(test)]
    pub fn set_poll_interval(&self, interval: Duration) {
        self.poll_every_ms.store(u64::try_from(interval.as_millis()).unwrap_or(u64::MAX), Ordering::SeqCst);
    }

    /// Start an attempt of `method`. The attempt it replaces is stopped and returned for the caller to report.
    pub fn begin(&self, method: LoginMethod) -> (u64, Arc<StopSignal>, Option<Ended>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let stop = Arc::new(StopSignal::default());
        let attempt = Attempt { id, method, state: None, secret: Secret::Starting, busy: false, stop: stop.clone() };
        let replaced = lock(&self.slot).replace(attempt).map(Attempt::end);
        (id, stop, replaced)
    }

    /// End the attempt in progress (cancel, sign-out, a sign-in that finished another way).
    pub fn take(&self) -> Option<Ended> {
        lock(&self.slot).take().map(Attempt::end)
    }

    /// End attempt `id` when it is still the one in progress.
    pub fn take_if(&self, id: u64) -> Option<Ended> {
        let mut slot = lock(&self.slot);
        if slot.as_ref().is_some_and(|a| a.id == id) {
            slot.take().map(Attempt::end)
        } else {
            None
        }
    }

    /// Attempt `id` is still the one in progress.
    pub fn is_current(&self, id: u64) -> bool {
        lock(&self.slot).as_ref().is_some_and(|a| a.id == id)
    }

    /// The state attempt `id` published last.
    pub fn current_state(&self, id: u64) -> Option<LoginState> {
        lock(&self.slot).as_ref().filter(|a| a.id == id).and_then(|a| a.state.clone())
    }

    /// Publish `next` for attempt `id`: kept (and the attempt ended when the phase is final: succeeded, failed, expired,
    /// cancelled), logged and sent as `AppEvent::Login` while the slot is held. `false` when `id` is no longer in
    /// progress (nothing is sent then). Clears the attempt's busy mark.
    pub fn publish(&self, id: u64, next: LoginState, events: &dyn EventSink) -> bool {
        let mut slot = lock(&self.slot);
        let Some(attempt) = slot.as_mut().filter(|a| a.id == id) else {
            return false;
        };
        attempt.busy = false;
        attempt.state = Some(next.clone());
        if is_final(next.phase) {
            if let Some(done) = slot.take() {
                done.stop.stop();
            }
        }
        log_state(&next);
        events.emit(AppEvent::Login(next));
        true
    }

    /// Keep the browser confirmation of attempt `id` (key, device cookie, page, end); `false` when it was replaced or
    /// cancelled meanwhile.
    pub fn arm_browser(&self, id: u64, key: String, nonce: String, scan_url: Url, deadline: Instant) -> bool {
        let mut slot = lock(&self.slot);
        match slot.as_mut().filter(|a| a.id == id) {
            Some(attempt) => {
                attempt.secret = Secret::Browser { key, nonce, scan_url, deadline };
                true
            }
            None => false,
        }
    }

    /// What the browser poll of attempt `id` needs: the key, the device cookie and when the key ends.
    pub fn browser_poll_target(&self, id: u64) -> Option<(String, String, Instant)> {
        match lock(&self.slot).as_ref().filter(|a| a.id == id).map(|a| &a.secret) {
            Some(Secret::Browser { key, nonce, deadline, .. }) => Some((key.clone(), nonce.clone(), *deadline)),
            _ => None,
        }
    }

    /// The page of a browser confirmation that waits with at least `min_left` to go, and its state ("Open the browser
    /// again" reopens the same link instead of starting over).
    pub fn waiting_browser_link(&self, min_left: Duration) -> Option<(Url, LoginState)> {
        let slot = lock(&self.slot);
        let attempt = slot.as_ref()?;
        let state = attempt.state.as_ref().filter(|s| s.phase == LoginPhase::WaitingForBrowser)?;
        match &attempt.secret {
            Secret::Browser { scan_url, deadline, .. } if deadline.saturating_duration_since(Instant::now()) >= min_left => {
                Some((scan_url.clone(), state.clone()))
            }
            _ => None,
        }
    }

    /// Mark a resend: the e-mail attempt in `codeSent` for the same address (any letter case) becomes busy and its id is
    /// returned; `None` when there is none (a new attempt starts then).
    pub fn claim_resend(&self, email: &str) -> Option<u64> {
        let mut slot = lock(&self.slot);
        let attempt = slot.as_mut()?;
        let same = matches!(&attempt.secret, Secret::EmailCode { email: sent } if sent.eq_ignore_ascii_case(email));
        let waiting = attempt.state.as_ref().is_some_and(|s| s.phase == LoginPhase::CodeSent);
        if same && waiting && !attempt.busy {
            attempt.busy = true;
            Some(attempt.id)
        } else {
            None
        }
    }

    /// A code went to `email` for attempt `id`: keep the address and publish `sent` (phase `codeSent`).
    pub fn arm_email(&self, id: u64, email: &str, sent: LoginState, events: &dyn EventSink) -> bool {
        {
            let mut slot = lock(&self.slot);
            match slot.as_mut().filter(|a| a.id == id) {
                Some(attempt) => attempt.secret = Secret::EmailCode { email: email.to_string() },
                None => return false,
            }
        }
        self.publish(id, sent, events)
    }

    /// The account asks for its second factor: keep the challenge and publish `asked` (phase `twoFactorRequired`).
    pub fn arm_two_factor(
        &self,
        id: u64,
        challenge: String,
        width: u8,
        deadline: Instant,
        asked: LoginState,
        events: &dyn EventSink,
    ) -> bool {
        {
            let mut slot = lock(&self.slot);
            let Some(attempt) = slot.as_mut().filter(|a| a.id == id) else {
                return false;
            };
            let email = match &attempt.secret {
                Secret::EmailCode { email } | Secret::TwoFactor { email, .. } => email.clone(),
                _ => return false,
            };
            attempt.secret = Secret::TwoFactor { email, challenge, width, deadline };
        }
        self.publish(id, asked, events)
    }

    /// Begin a `submit_login_code` step: the attempt in `codeSent` or `twoFactorRequired` becomes busy until its next
    /// published state.
    pub fn begin_step(&self) -> Result<Step, StepRefusal> {
        let mut slot = lock(&self.slot);
        let attempt = slot.as_mut().ok_or(StepRefusal::NothingToCheck)?;
        let current = attempt.state.clone().ok_or(StepRefusal::NothingToCheck)?;
        let kind = match (&attempt.secret, current.phase) {
            (Secret::EmailCode { email }, LoginPhase::CodeSent) => StepKind::EmailCode { email: email.clone() },
            (Secret::TwoFactor { email, challenge, width, deadline }, LoginPhase::TwoFactorRequired) => {
                StepKind::TwoFactor { email: email.clone(), challenge: challenge.clone(), width: *width, deadline: *deadline }
            }
            _ => return Err(StepRefusal::NothingToCheck),
        };
        if attempt.busy {
            return Err(StepRefusal::Busy);
        }
        attempt.busy = true;
        Ok(Step { id: attempt.id, current, kind })
    }

    /// Prepare the OAuth fallback for attempt `id`: PKCE values in memory, the authorization URL returned and the
    /// waiting state kept (not published yet). `Ok(None)` when the attempt was replaced meanwhile.
    pub fn arm_oauth(&self, id: u64, config: &OAuthConfig, now: Instant) -> Result<Option<(Url, LoginState)>, AuthError> {
        let pair = pkce::new_pair().map_err(|_| AuthError::Random)?;
        let state = pkce::new_state().map_err(|_| AuthError::Random)?;
        let url = config.authorization_request(&pair.challenge, &state);
        let ttl_ms = i64::try_from(LOGIN_TTL.as_millis()).unwrap_or(i64::MAX);
        let waiting = LoginState {
            expires_at_ms: Some(now_ms().saturating_add(ttl_ms)),
            ..LoginState::new(LoginMethod::Oauth, LoginPhase::WaitingForBrowser)
        };
        let mut slot = lock(&self.slot);
        match slot.as_mut().filter(|a| a.id == id) {
            Some(attempt) => {
                attempt.secret = Secret::Oauth { state, verifier: pair.verifier, started: now };
                Ok(Some((url, waiting)))
            }
            None => Ok(None),
        }
    }

    /// An OAuth sign-in waits for its callback.
    pub fn is_oauth_pending(&self, now: Instant) -> bool {
        matches!(lock(&self.slot).as_ref().map(|a| &a.secret), Some(Secret::Oauth { started, .. }) if now.duration_since(*started) <= LOGIN_TTL)
    }

    /// Classify a deep link and, for a valid callback of the OAuth sign-in in progress, hand out the code and verifier
    /// exactly once (the attempt leaves the slot then).
    pub fn handle_callback(&self, raw: &str, now: Instant) -> DeepLinkOutcome {
        let Ok(url) = Url::parse(raw) else {
            return DeepLinkOutcome::Ignored;
        };
        let is_callback = url.scheme() == "ironmemo"
            && url.host_str() == Some("auth")
            && url.path() == "/callback"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none();
        if !is_callback {
            return DeepLinkOutcome::Ignored;
        }
        let mut state: Option<String> = None;
        let mut code: Option<String> = None;
        let mut error: Option<String> = None;
        let mut duplicated = false;
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "state" => &mut state,
                "code" => &mut code,
                "error" => &mut error,
                _ => continue,
            };
            if slot.is_some() {
                duplicated = true;
            }
            *slot = Some(value.into_owned());
        }

        let mut slot = lock(&self.slot);
        let Some(Secret::Oauth { state: expected, started, .. }) = slot.as_ref().map(|a| &a.secret) else {
            return DeepLinkOutcome::NoPendingLogin;
        };
        if now.duration_since(*started) > LOGIN_TTL {
            if let Some(stale) = slot.take() {
                stale.stop.stop();
            }
            return DeepLinkOutcome::NoPendingLogin;
        }
        let state_ok = !duplicated && state.as_deref().is_some_and(|s| pkce::constant_time_eq(s, expected));
        if !state_ok {
            return DeepLinkOutcome::StateMismatch;
        }
        let Some(attempt) = slot.take() else {
            return DeepLinkOutcome::NoPendingLogin;
        };
        attempt.stop.stop();
        let Secret::Oauth { verifier, .. } = attempt.secret else {
            return DeepLinkOutcome::NoPendingLogin;
        };
        if let Some(error) = error {
            return DeepLinkOutcome::Denied(super::sanitize_error_code(&error));
        }
        match code.filter(|c| !c.is_empty()) {
            Some(code) => DeepLinkOutcome::Callback { code, verifier },
            None => DeepLinkOutcome::Denied("missing_code".to_string()),
        }
    }
}

/// Phases after which the attempt is over.
pub fn is_final(phase: LoginPhase) -> bool {
    matches!(phase, LoginPhase::Succeeded | LoginPhase::Failed | LoginPhase::Expired | LoginPhase::Cancelled)
}

/// The log line of a published state: method, phase and error only (never an address, a code or a key).
pub fn log_state(state: &LoginState) {
    tracing::info!(method = ?state.method, phase = ?state.phase, error = ?state.error, "sign-in phase changed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::REDIRECT_URI;
    use crate::test_support::CollectingSink;

    fn config() -> OAuthConfig {
        OAuthConfig::from_values(
            Some("https://login.example.test/oauth/authorize"),
            Some("https://login.example.test/oauth/token"),
            Some("ironmemo-desktop"),
        )
        .unwrap()
        .unwrap()
    }

    /// An OAuth attempt in progress; returns its authorization URL.
    fn begin_oauth(auth: &AuthManager, now: Instant) -> Url {
        let (id, _stop, _) = auth.begin(LoginMethod::Oauth);
        let (url, waiting) = auth.arm_oauth(id, &config(), now).unwrap().expect("still current");
        assert!(auth.publish(id, waiting, &CollectingSink::default()));
        url
    }

    fn state_of(url: &Url) -> String {
        url.query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()).unwrap()
    }

    fn callback(code: &str, state: &str) -> String {
        let mut url = Url::parse(REDIRECT_URI).unwrap();
        url.query_pairs_mut().append_pair("code", code).append_pair("state", state);
        url.to_string()
    }

    fn caps(qr: bool, email: bool) -> Capabilities {
        Capabilities { qr, email, ..Capabilities::default() }
    }

    #[test]
    fn login_methods_offer_browser_and_email_code_and_oauth_only_as_fallback() {
        use LoginMethod::{Browser, EmailCode, Oauth};
        // Capabilities unknown (the fetch failed or did not run yet): both stapel methods, never OAuth beside them.
        assert_eq!(offered_methods(true, None, false, false), vec![Browser, EmailCode]);
        assert_eq!(
            offered_methods(true, None, false, true),
            vec![Browser, EmailCode],
            "OAuth is never shown next to a working browser method"
        );
        assert_eq!(offered_methods(true, Some(&caps(true, true)), false, true), vec![Browser, EmailCode]);
        // The browser confirmation is off at the server: OAuth steps in, only when configured.
        assert_eq!(offered_methods(true, Some(&caps(false, true)), false, true), vec![EmailCode, Oauth]);
        assert_eq!(offered_methods(true, Some(&caps(false, true)), false, false), vec![EmailCode]);
        assert_eq!(offered_methods(true, Some(&caps(true, true)), true, true), vec![EmailCode, Oauth], "a 404 removed the browser method");
        assert_eq!(offered_methods(true, Some(&caps(true, false)), false, false), vec![Browser]);
        assert_eq!(offered_methods(true, Some(&caps(false, false)), false, false), Vec::<LoginMethod>::new());
        // No sign-in server in this build: OAuth alone when configured, else nothing (local mode).
        assert_eq!(offered_methods(false, None, false, true), vec![Oauth]);
        assert_eq!(offered_methods(false, None, false, false), Vec::<LoginMethod>::new());

        // The manager applies the same rule to what it knows.
        let auth = AuthManager::new();
        assert_eq!(auth.login_methods(true), vec![Oauth], "not configured yet");
        let api = Arc::new(crate::auth::testing::FakeApi::new());
        auth.configure(SignInServices { stapel: Some(api.clone()), oauth: None });
        assert_eq!(auth.login_methods(true), vec![Browser, EmailCode]);
        api.set_capabilities(Ok(caps(false, true)));
        assert!(auth.refresh_capabilities(), "the capabilities changed");
        assert_eq!(auth.login_methods(true), vec![EmailCode, Oauth]);
        api.set_capabilities(Err(crate::auth::stapel::StapelError::network("the connection failed")));
        assert!(!auth.refresh_capabilities(), "a failed fetch keeps what was known");
        assert_eq!(auth.login_methods(false), vec![EmailCode]);
        api.set_capabilities(Ok(caps(true, true)));
        assert!(!auth.refresh_capabilities_if_stale(), "fresh capabilities are not fetched again");
        assert!(auth.refresh_capabilities());
        assert!(auth.mark_browser_unavailable(), "the first 404 changes the offer");
        assert!(!auth.mark_browser_unavailable());
        assert_eq!(auth.login_methods(true), vec![EmailCode, Oauth], "until the app restarts");
    }

    #[test]
    fn deep_link_rejects_wrong_state() {
        let auth = AuthManager::new();
        let now = Instant::now();
        let url = begin_oauth(&auth, now);
        let state = state_of(&url);

        assert!(matches!(auth.handle_callback(&callback("c1", "forged-state"), now), DeepLinkOutcome::StateMismatch));
        let missing = format!("{REDIRECT_URI}?code=c1");
        assert!(matches!(auth.handle_callback(&missing, now), DeepLinkOutcome::StateMismatch));
        let doubled = format!("{}&state=other", callback("c1", &state));
        assert!(matches!(auth.handle_callback(&doubled, now), DeepLinkOutcome::StateMismatch));
        assert!(auth.is_oauth_pending(now), "a forged callback must not cancel the real sign-in");

        match auth.handle_callback(&callback("c1", &state), now) {
            DeepLinkOutcome::Callback { code, verifier } => {
                assert_eq!(code, "c1");
                assert_eq!(verifier.len(), 43);
            }
            other => panic!("expected a callback, got {other:?}"),
        }
        assert!(
            matches!(auth.handle_callback(&callback("c1", &state), now), DeepLinkOutcome::NoPendingLogin),
            "a callback is accepted only once"
        );
    }

    #[test]
    fn deep_link_ignores_other_paths() {
        let auth = AuthManager::new();
        let now = Instant::now();
        let state = state_of(&begin_oauth(&auth, now));
        for raw in [
            format!("ironmemo://auth/other?code=c&state={state}"),
            format!("ironmemo://auth/callback/extra?code=c&state={state}"),
            format!("ironmemo://evil/callback?code=c&state={state}"),
            format!("ironmemo://auth:99/callback?code=c&state={state}"),
            format!("https://auth/callback?code=c&state={state}"),
            format!("ironmemo2://auth/callback?code=c&state={state}"),
            "not a url".to_string(),
            "ironmemo://".to_string(),
        ] {
            assert!(matches!(auth.handle_callback(&raw, now), DeepLinkOutcome::Ignored), "{raw} must be ignored");
        }
        assert!(auth.is_oauth_pending(now));
    }

    #[test]
    fn expired_or_denied_logins_end_the_attempt() {
        let auth = AuthManager::new();
        let start = Instant::now();
        let state = state_of(&begin_oauth(&auth, start));
        let late = start + LOGIN_TTL + Duration::from_secs(1);
        assert!(matches!(auth.handle_callback(&callback("c", &state), late), DeepLinkOutcome::NoPendingLogin));
        assert!(!auth.is_oauth_pending(late));

        let state = state_of(&begin_oauth(&auth, start));
        let denied = format!("{REDIRECT_URI}?error=Access_Denied%3Cscript%3E&state={state}");
        match auth.handle_callback(&denied, start) {
            DeepLinkOutcome::Denied(code) => assert_eq!(code, "access_deniedscript"),
            other => panic!("expected denial, got {other:?}"),
        }
        assert!(!auth.is_oauth_pending(start));
        assert!(matches!(auth.handle_callback(&callback("c", "x"), start), DeepLinkOutcome::NoPendingLogin));

        // A callback while another method is in progress is not an OAuth callback.
        let (_id, _stop, _) = auth.begin(LoginMethod::Browser);
        assert!(matches!(auth.handle_callback(&callback("c", &state), start), DeepLinkOutcome::NoPendingLogin));
    }

    #[test]
    fn only_the_attempt_in_progress_publishes_and_a_final_phase_ends_it() {
        let auth = AuthManager::new();
        let events = CollectingSink::default();
        let (first, first_stop, none) = auth.begin(LoginMethod::Browser);
        assert!(none.is_none());
        let (second, _stop, replaced) = auth.begin(LoginMethod::EmailCode);
        let replaced = replaced.expect("the first attempt was replaced");
        assert_eq!(replaced.method, LoginMethod::Browser);
        assert!(!replaced.published, "it never told the window anything");
        assert!(first_stop.is_stopped(), "its worker was stopped");
        assert!(!auth.publish(first, LoginState::new(LoginMethod::Browser, LoginPhase::WaitingForBrowser), &events));
        assert!(events.events().is_empty(), "a replaced attempt sends nothing");

        let sent = LoginState { code_length: Some(6), ..LoginState::new(LoginMethod::EmailCode, LoginPhase::CodeSent) };
        assert!(auth.arm_email(second, "Jane@Example.com", sent, &events));
        assert_eq!(auth.claim_resend("jane@example.com"), Some(second), "the same address in any letter case is a resend");
        assert_eq!(auth.claim_resend("jane@example.com"), None, "not while the resend is on the network");
        assert_eq!(auth.begin_step().err(), Some(StepRefusal::Busy));
        let again = LoginState { code_length: Some(6), ..LoginState::new(LoginMethod::EmailCode, LoginPhase::CodeSent) };
        assert!(auth.publish(second, again, &events));
        let step = auth.begin_step().expect("a code can be checked");
        assert!(matches!(step.kind, StepKind::EmailCode { ref email } if email == "Jane@Example.com"));
        assert_eq!(auth.begin_step().err(), Some(StepRefusal::Busy), "one check at a time");
        assert!(auth.publish(second, LoginState::new(LoginMethod::EmailCode, LoginPhase::Failed), &events));
        assert!(!auth.is_current(second), "a final phase ends the attempt");
        assert_eq!(auth.begin_step().err(), Some(StepRefusal::NothingToCheck));
        let phases: Vec<LoginPhase> =
            events.events().iter().filter_map(|e| if let AppEvent::Login(s) = e { Some(s.phase) } else { None }).collect();
        assert_eq!(phases, vec![LoginPhase::CodeSent, LoginPhase::CodeSent, LoginPhase::Failed]);
    }

    #[test]
    fn the_stop_signal_wakes_a_waiting_worker() {
        let signal = Arc::new(StopSignal::default());
        assert!(!signal.wait(Duration::from_millis(1)), "not stopped yet");
        let waiter = {
            let signal = signal.clone();
            std::thread::spawn(move || {
                let started = Instant::now();
                (signal.wait(Duration::from_secs(10)), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        signal.stop();
        let (stopped, waited) = waiter.join().unwrap();
        assert!(stopped);
        assert!(waited < Duration::from_secs(5), "woken at once, not after the timeout: {waited:?}");
        assert!(signal.is_stopped());
    }
}

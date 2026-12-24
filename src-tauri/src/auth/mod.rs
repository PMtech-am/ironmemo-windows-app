//! Sign-in: OAuth 2.0 authorization code + PKCE through the system browser (PROTOCOL.md section 1.1).
//!
//! Configuration (which client to use) comes from three values, each read first from the process environment
//! at run time and then from the same variable at build time (`option_env!`, so CI can bake them into release
//! builds): `IRONMEMO_OAUTH_AUTHORIZE_URL`, `IRONMEMO_OAUTH_TOKEN_URL`, `IRONMEMO_OAUTH_CLIENT_ID`. While any
//! of them is missing, `Account.loginAvailable` is false and the app works in local mode (record + export).
//! The backend has no public PKCE client yet (docs/02 section 2.2), so release builds stay in that state until
//! the values exist.
//!
//! Flow: [`AuthManager::begin`] creates verifier, challenge and state (memory only) and returns the
//! authorization URL; the browser redirects to `ironmemo://auth/callback?code=..&state=..`; single-instance
//! forwards it to the running app and the deep-link plugin delivers it to [`AuthManager::handle_callback`];
//! the code is exchanged at the token endpoint ([`http::TokenEndpoint`]) and the refresh value goes to the
//! Credential Manager ([`token_store::TokenStore`]). No value of this flow is ever logged.

pub mod http;
pub mod pkce;
pub mod token_store;

use std::time::{Duration, Instant};

use url::Url;

use crate::util::lock;

/// The only redirect the app accepts.
pub const REDIRECT_URI: &str = "ironmemo://auth/callback";
/// A login attempt expires after this long (the browser tab was abandoned).
pub const LOGIN_TTL: Duration = Duration::from_secs(600);
/// Authorization endpoint configuration variable.
pub const AUTHORIZE_URL_ENV: &str = "IRONMEMO_OAUTH_AUTHORIZE_URL";
/// Token endpoint configuration variable.
pub const TOKEN_URL_ENV: &str = "IRONMEMO_OAUTH_TOKEN_URL";
/// OAuth client id configuration variable.
pub const CLIENT_ID_ENV: &str = "IRONMEMO_OAUTH_CLIENT_ID";
/// Longest accepted OAuth error code in a callback (it is logged).
const MAX_ERROR_CODE_LEN: usize = 64;

/// Sign-in failures. Messages never contain codes, verifiers or credentials.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// No OAuth client is configured in this build.
    #[error("sign-in is not configured in this build")]
    NotConfigured,
    /// The server refused the grant (expired, revoked or already used).
    #[error("the sign-in server refused the grant")]
    InvalidGrant,
    /// DNS, TLS, timeout or connection failure.
    #[error("network error during sign-in: {0}")]
    Network(String),
    /// The server answered with something unexpected.
    #[error("unexpected sign-in server response: {0}")]
    Protocol(String),
    /// Windows Credential Manager failed.
    #[error("credential store error: {0}")]
    Store(String),
    /// The OS random generator failed.
    #[error("the system random generator failed")]
    Random,
}

/// The OAuth client the app signs in with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConfig {
    /// Authorization endpoint.
    pub authorize_url: Url,
    /// Token endpoint.
    pub token_url: Url,
    /// Public client id.
    pub client_id: String,
}

/// `https` only; plain `http` is accepted for loopback test servers.
fn endpoint_url(value: &str) -> Result<Url, String> {
    let url = Url::parse(value.trim()).map_err(|_| "not a valid URL".to_string())?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err("must use https".to_string()),
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("must not contain credentials or a fragment".to_string());
    }
    Ok(url)
}

impl OAuthConfig {
    /// Validate the three values; `Ok(None)` when any is missing (sign-in unavailable).
    pub fn from_values(authorize_url: Option<&str>, token_url: Option<&str>, client_id: Option<&str>) -> Result<Option<Self>, String> {
        fn present(value: Option<&str>) -> Option<&str> {
            value.map(str::trim).filter(|v| !v.is_empty())
        }
        let (Some(authorize), Some(token), Some(client)) = (present(authorize_url), present(token_url), present(client_id)) else {
            return Ok(None);
        };
        if client.len() > 256 || client.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err("OAuth client id is not valid".to_string());
        }
        let authorize_url = endpoint_url(authorize).map_err(|e| format!("authorization URL {e}"))?;
        let token_url = endpoint_url(token).map_err(|e| format!("token endpoint URL {e}"))?;
        if token_url.query().is_some() {
            return Err("token endpoint URL must not contain a query".to_string());
        }
        Ok(Some(Self { authorize_url, token_url, client_id: client.to_string() }))
    }

    /// Run-time environment first, then the build-time values. Invalid values disable sign-in (logged).
    pub fn from_environment() -> Option<Self> {
        let read = |name: &str, baked: Option<&'static str>| -> Option<String> {
            std::env::var(name).ok().filter(|v| !v.trim().is_empty()).or_else(|| baked.map(str::to_string))
        };
        let authorize = read(AUTHORIZE_URL_ENV, option_env!("IRONMEMO_OAUTH_AUTHORIZE_URL"));
        let token = read(TOKEN_URL_ENV, option_env!("IRONMEMO_OAUTH_TOKEN_URL"));
        let client = read(CLIENT_ID_ENV, option_env!("IRONMEMO_OAUTH_CLIENT_ID"));
        match Self::from_values(authorize.as_deref(), token.as_deref(), client.as_deref()) {
            Ok(config) => config,
            Err(problem) => {
                tracing::warn!(problem = %problem, "sign-in configuration rejected; local mode only");
                None
            }
        }
    }

    /// The browser URL of a login attempt.
    pub fn authorization_request(&self, challenge: &str, state: &str) -> Url {
        let mut url = self.authorize_url.clone();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", REDIRECT_URI)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
        url
    }
}

struct PendingLogin {
    state: String,
    verifier: String,
    started: Instant,
}

/// What a deep link turned out to be.
pub enum DeepLinkOutcome {
    /// Not `ironmemo://auth/callback`: ignored (logged only as "unsupported deep link").
    Ignored,
    /// A callback while no login is in progress (or it expired).
    NoPendingLogin,
    /// `state` missing or different: possible forgery; the pending login stays valid.
    StateMismatch,
    /// The user or the server cancelled; carries the sanitised OAuth error code.
    Denied(String),
    /// Exchange `code` with `verifier` at the token endpoint.
    Callback {
        /// Authorization code (never logged).
        code: String,
        /// PKCE verifier of this attempt (never logged).
        verifier: String,
    },
}

impl std::fmt::Debug for DeepLinkOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ignored => f.write_str("Ignored"),
            Self::NoPendingLogin => f.write_str("NoPendingLogin"),
            Self::StateMismatch => f.write_str("StateMismatch"),
            Self::Denied(reason) => write!(f, "Denied({reason})"),
            Self::Callback { .. } => f.write_str("Callback(..)"),
        }
    }
}

/// Holds the one login attempt in progress.
#[derive(Default)]
pub struct AuthManager {
    pending: std::sync::Mutex<Option<PendingLogin>>,
}

impl AuthManager {
    /// New manager without a pending login.
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a login: returns the URL to open in the system browser. A previous attempt is replaced.
    pub fn begin(&self, config: &OAuthConfig, now: Instant) -> Result<Url, AuthError> {
        let pair = pkce::new_pair().map_err(|_| AuthError::Random)?;
        let state = pkce::new_state().map_err(|_| AuthError::Random)?;
        let url = config.authorization_request(&pair.challenge, &state);
        *lock(&self.pending) = Some(PendingLogin { state, verifier: pair.verifier, started: now });
        Ok(url)
    }

    /// Forget the attempt in progress (logout, window closed).
    pub fn cancel(&self) {
        *lock(&self.pending) = None;
    }

    /// A login attempt is waiting for its callback.
    pub fn is_pending(&self, now: Instant) -> bool {
        lock(&self.pending).as_ref().is_some_and(|p| now.duration_since(p.started) <= LOGIN_TTL)
    }

    /// Classify a deep link and, for a valid callback, hand out the code and verifier exactly once.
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

        let mut pending = lock(&self.pending);
        let Some(current) = pending.as_ref() else {
            return DeepLinkOutcome::NoPendingLogin;
        };
        if now.duration_since(current.started) > LOGIN_TTL {
            *pending = None;
            return DeepLinkOutcome::NoPendingLogin;
        }
        let state_ok = !duplicated && state.as_deref().is_some_and(|s| pkce::constant_time_eq(s, &current.state));
        if !state_ok {
            return DeepLinkOutcome::StateMismatch;
        }
        let Some(attempt) = pending.take() else {
            return DeepLinkOutcome::NoPendingLogin;
        };
        if let Some(error) = error {
            return DeepLinkOutcome::Denied(sanitize_error_code(&error));
        }
        match code.filter(|c| !c.is_empty()) {
            Some(code) => DeepLinkOutcome::Callback { code, verifier: attempt.verifier },
            None => DeepLinkOutcome::Denied("missing_code".to_string()),
        }
    }
}

/// Keep `[a-z0-9_]` of an OAuth error code (RFC 6749 codes are of that form), bounded in length.
fn sanitize_error_code(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(MAX_ERROR_CODE_LEN)
        .collect::<String>()
        .to_ascii_lowercase();
    if cleaned.is_empty() {
        "unknown_error".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> OAuthConfig {
        OAuthConfig::from_values(
            Some("https://login.example.test/oauth/authorize"),
            Some("https://login.example.test/oauth/token"),
            Some("ironmemo-desktop"),
        )
        .unwrap()
        .unwrap()
    }

    fn state_of(url: &Url) -> String {
        url.query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()).unwrap()
    }

    fn callback(code: &str, state: &str) -> String {
        let mut url = Url::parse(REDIRECT_URI).unwrap();
        url.query_pairs_mut().append_pair("code", code).append_pair("state", state);
        url.to_string()
    }

    #[test]
    fn deep_link_rejects_wrong_state() {
        let auth = AuthManager::new();
        let now = Instant::now();
        let url = auth.begin(&config(), now).unwrap();
        let state = state_of(&url);

        assert!(matches!(auth.handle_callback(&callback("c1", "forged-state"), now), DeepLinkOutcome::StateMismatch));
        let missing = format!("{REDIRECT_URI}?code=c1");
        assert!(matches!(auth.handle_callback(&missing, now), DeepLinkOutcome::StateMismatch));
        let doubled = format!("{}&state=other", callback("c1", &state));
        assert!(matches!(auth.handle_callback(&doubled, now), DeepLinkOutcome::StateMismatch));
        assert!(auth.is_pending(now), "a forged callback must not cancel the real login");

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
        let state = state_of(&auth.begin(&config(), now).unwrap());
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
        assert!(auth.is_pending(now));
    }

    #[test]
    fn expired_or_denied_logins_end_the_attempt() {
        let auth = AuthManager::new();
        let start = Instant::now();
        let state = state_of(&auth.begin(&config(), start).unwrap());
        let late = start + LOGIN_TTL + Duration::from_secs(1);
        assert!(matches!(auth.handle_callback(&callback("c", &state), late), DeepLinkOutcome::NoPendingLogin));
        assert!(!auth.is_pending(late));

        let state = state_of(&auth.begin(&config(), start).unwrap());
        let denied = format!("{REDIRECT_URI}?error=Access_Denied%3Cscript%3E&state={state}");
        match auth.handle_callback(&denied, start) {
            DeepLinkOutcome::Denied(code) => assert_eq!(code, "access_deniedscript"),
            other => panic!("expected denial, got {other:?}"),
        }
        assert!(!auth.is_pending(start));
        assert!(matches!(auth.handle_callback(&callback("c", "x"), start), DeepLinkOutcome::NoPendingLogin));
    }

    #[test]
    fn authorization_request_carries_pkce_parameters() {
        let url = config().authorization_request("CHAL", "STATE");
        let pairs: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["response_type"], "code");
        assert_eq!(pairs["client_id"], "ironmemo-desktop");
        assert_eq!(pairs["redirect_uri"], REDIRECT_URI);
        assert_eq!(pairs["code_challenge"], "CHAL");
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["state"], "STATE");
        assert_eq!(url.host_str(), Some("login.example.test"));
    }

    #[test]
    fn configuration_requires_all_values_and_https() {
        assert_eq!(OAuthConfig::from_values(None, Some("https://a.test/t"), Some("id")), Ok(None));
        assert_eq!(OAuthConfig::from_values(Some(" "), Some("https://a.test/t"), Some("id")), Ok(None));
        assert!(OAuthConfig::from_values(Some("http://a.test/a"), Some("https://a.test/t"), Some("id")).is_err());
        assert!(OAuthConfig::from_values(Some("https://a.test/a"), Some("https://a.test/t?x=1"), Some("id")).is_err());
        assert!(OAuthConfig::from_values(Some("https://a.test/a"), Some("https://a.test/t"), Some("bad id")).is_err());
        let local = OAuthConfig::from_values(Some("http://127.0.0.1:9/a"), Some("http://localhost:9/t"), Some("id"));
        assert!(matches!(local, Ok(Some(_))));
    }
}

//! Sign-in (founder answer 13, docs/14-sign-in.md). The person chooses between a confirmation in the browser where
//! they are signed in to IronMemo (the server's QR `login_request`) and a one-time code sent to their e-mail (followed by
//! the account's second factor when it has one); both come from the IronMemo sign-in server, stapel-auth ([`stapel`]).
//! OAuth 2.0 with PKCE through the `ironmemo://auth/callback` deep link (PROTOCOL.md section 1.1) stays as the fallback
//! and is offered only when its client is configured and the browser confirmation is unavailable.
//!
//! Configuration (founder answer 35): the sign-in server base `IRONMEMO_AUTH_BASE` (default
//! [`stapel::DEFAULT_AUTH_BASE`]) and the three OAuth values `IRONMEMO_OAUTH_AUTHORIZE_URL`, `IRONMEMO_OAUTH_TOKEN_URL`,
//! `IRONMEMO_OAUTH_CLIENT_ID`. Release builds read only the values baked in at build time (`option_env!`); debug builds
//! may override them from the environment at run time ([`sign_in_setting`]). While an OAuth value is missing, OAuth is
//! not offered; the backend has no public client for it yet (docs/02 section 2.2).
//!
//! One sign-in is in progress at a time ([`login::AuthManager`], flows in [`signin`]); its secrets (the QR key and its
//! device cookie, the e-mail address, the second-factor challenge, the PKCE verifier) live only in memory, and the
//! refresh credential goes to the Credential Manager together with its kind ([`token_store::TokenStore`]). No value of
//! these flows is ever logged: only phase changes and the server's error keys are.

pub mod http;
pub mod login;
pub mod pkce;
pub mod signin;
pub mod stapel;
pub mod token_store;

#[cfg(test)]
pub(crate) mod testing;

use std::time::Duration;

use url::Url;

pub use login::AuthManager;

/// The only redirect the app accepts.
pub const REDIRECT_URI: &str = "ironmemo://auth/callback";
/// An OAuth sign-in attempt expires after this long (the browser tab was abandoned).
pub const LOGIN_TTL: Duration = Duration::from_secs(600);
/// Authorization endpoint configuration variable.
pub const AUTHORIZE_URL_ENV: &str = "IRONMEMO_OAUTH_AUTHORIZE_URL";
/// Token endpoint configuration variable.
pub const TOKEN_URL_ENV: &str = "IRONMEMO_OAUTH_TOKEN_URL";
/// OAuth client id configuration variable.
pub const CLIENT_ID_ENV: &str = "IRONMEMO_OAUTH_CLIENT_ID";
/// Sign-in server base configuration variable (debug builds only at run time).
pub const AUTH_BASE_ENV: &str = "IRONMEMO_AUTH_BASE";
/// This is a release build: only baked sign-in values count (founder answer 35).
pub const RELEASE_BUILD: bool = !cfg!(debug_assertions);
/// Longest accepted OAuth error code in a callback (it is logged).
const MAX_ERROR_CODE_LEN: usize = 64;

/// Why the sign-in server refused a stored sign-in at renewal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantRefusal {
    /// The sign-in ran out (its refresh credential expired): the window says "session expired, sign in again"
    /// (founder answer 30).
    Expired,
    /// The sign-in was ended elsewhere (signed out on the website, a password change, a reused credential).
    Ended,
    /// The account is disabled.
    Disabled,
}

impl std::fmt::Display for GrantRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Expired => "expired",
            Self::Ended => "ended elsewhere",
            Self::Disabled => "account disabled",
        })
    }
}

/// Sign-in failures. Messages never contain codes, verifiers, keys or credentials.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// The sign-in method is not configured in this build (no OAuth client, no sign-in server).
    #[error("sign-in is not configured in this build")]
    NotConfigured,
    /// The server refused the stored grant.
    #[error("the sign-in server refused the grant ({0})")]
    InvalidGrant(GrantRefusal),
    /// DNS, TLS, timeout or connection failure, or a server that is busy for now (408, 429, 5xx).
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

/// Which server issued a stored sign-in; it decides how the sign-in is renewed and ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// The IronMemo sign-in server (browser confirmation or e-mail code): renewed at `token/refresh/`, ended at
    /// `logout/`.
    Stapel,
    /// The OAuth fallback, and every sign-in stored before kinds existed.
    Oauth,
}

/// A sign-in setting (founder answer 35). Release builds take only the value baked in at build time (`baked`, from
/// `option_env!`) and never read the environment; debug builds take the run-time value (`runtime`, read only then)
/// before the baked one. Blank values count as missing.
pub fn sign_in_setting(release: bool, runtime: impl FnOnce() -> Option<String>, baked: Option<&str>) -> Option<String> {
    let present = |value: &str| Some(value.trim().to_string()).filter(|v| !v.is_empty());
    let baked = baked.and_then(present);
    if release {
        return baked;
    }
    runtime().as_deref().and_then(present).or(baked)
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

/// Validate a sign-in server base: `https` (plain `http` only on loopback), no query, a trailing `/` added so that the
/// endpoint paths are joined below it.
pub fn auth_base(value: &str) -> Result<Url, String> {
    let mut url = endpoint_url(value)?;
    if url.query().is_some() {
        return Err("must not contain a query".to_string());
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

/// The sign-in server base of this build: release builds use the baked base (`IRONMEMO_AUTH_BASE` at build time, else
/// [`stapel::DEFAULT_AUTH_BASE`]); debug builds may override it with `IRONMEMO_AUTH_BASE` at run time. `env` reads a
/// run-time variable. An invalid value disables the browser confirmation and the e-mail code (logged), rather than
/// falling back to another server.
pub fn auth_base_from_sources(release: bool, env: &dyn Fn(&str) -> Option<String>) -> Option<Url> {
    let baked = option_env!("IRONMEMO_AUTH_BASE").unwrap_or(stapel::DEFAULT_AUTH_BASE);
    let value = sign_in_setting(release, || env(AUTH_BASE_ENV), Some(baked))?;
    match auth_base(&value) {
        Ok(url) => Some(url),
        Err(problem) => {
            tracing::warn!(problem = %problem, "sign-in server address rejected; browser and e-mail sign-in unavailable");
            None
        }
    }
}

/// [`auth_base_from_sources`] for this build and this process.
pub fn auth_base_from_environment() -> Option<Url> {
    auth_base_from_sources(RELEASE_BUILD, &|name| std::env::var(name).ok())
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

impl OAuthConfig {
    /// Validate the three values; `Ok(None)` when any is missing (OAuth unavailable).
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

    /// The OAuth client of a build (founder answer 35): release builds read only the baked values, debug builds the
    /// run-time environment (`env`) first. Invalid values disable OAuth (logged).
    pub fn from_sources(release: bool, env: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let authorize = sign_in_setting(release, || env(AUTHORIZE_URL_ENV), option_env!("IRONMEMO_OAUTH_AUTHORIZE_URL"));
        let token = sign_in_setting(release, || env(TOKEN_URL_ENV), option_env!("IRONMEMO_OAUTH_TOKEN_URL"));
        let client = sign_in_setting(release, || env(CLIENT_ID_ENV), option_env!("IRONMEMO_OAUTH_CLIENT_ID"));
        match Self::from_values(authorize.as_deref(), token.as_deref(), client.as_deref()) {
            Ok(config) => config,
            Err(problem) => {
                tracing::warn!(problem = %problem, "OAuth configuration rejected; OAuth sign-in unavailable");
                None
            }
        }
    }

    /// [`Self::from_sources`] for this build and this process.
    pub fn from_environment() -> Option<Self> {
        Self::from_sources(RELEASE_BUILD, &|name| std::env::var(name).ok())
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

/// What a deep link turned out to be.
pub enum DeepLinkOutcome {
    /// Not `ironmemo://auth/callback`: ignored (logged only as "unsupported deep link").
    Ignored,
    /// A callback while no OAuth sign-in is in progress (or it expired).
    NoPendingLogin,
    /// `state` missing or different: possible forgery; the pending sign-in stays valid.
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

/// Keep `[a-z0-9_]` of an OAuth error code (RFC 6749 codes are of that form), bounded in length.
fn sanitize_error_code(raw: &str) -> String {
    let cleaned: String =
        raw.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(MAX_ERROR_CODE_LEN).collect::<String>().to_ascii_lowercase();
    if cleaned.is_empty() {
        "unknown_error".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn release_builds_read_only_baked_sign_in_values() {
        // The decision itself: a release build never reads the environment, a debug build prefers it.
        let read = Cell::new(0);
        let runtime = || {
            read.set(read.get() + 1);
            Some("http://127.0.0.1:9/elsewhere/".to_string())
        };
        assert_eq!(sign_in_setting(true, runtime, Some("https://baked.example/")), Some("https://baked.example/".into()));
        assert_eq!(sign_in_setting(true, runtime, None), None, "nothing baked: nothing, whatever the environment says");
        assert_eq!(read.get(), 0, "a release build did not even read the environment");
        assert_eq!(sign_in_setting(false, runtime, Some("https://baked.example/")), Some("http://127.0.0.1:9/elsewhere/".into()));
        assert_eq!(read.get(), 1);
        assert_eq!(sign_in_setting(false, || Some("  ".into()), Some("https://baked.example/")), Some("https://baked.example/".into()));
        assert_eq!(sign_in_setting(false, || None, Some(" ")), None, "blank values count as missing");

        // Applied to the OAuth client and the sign-in server: the release rule ignores a planted environment.
        let planted = |name: &str| -> Option<String> {
            match name {
                AUTHORIZE_URL_ENV => Some("http://127.0.0.1:9/authorize".into()),
                TOKEN_URL_ENV => Some("http://127.0.0.1:9/token".into()),
                CLIENT_ID_ENV => Some("planted-client".into()),
                AUTH_BASE_ENV => Some("http://127.0.0.1:9/auth/api/v1/".into()),
                _ => None,
            }
        };
        let baked_oauth = OAuthConfig::from_values(
            option_env!("IRONMEMO_OAUTH_AUTHORIZE_URL"),
            option_env!("IRONMEMO_OAUTH_TOKEN_URL"),
            option_env!("IRONMEMO_OAUTH_CLIENT_ID"),
        )
        .ok()
        .flatten();
        assert_eq!(OAuthConfig::from_sources(true, &planted), baked_oauth, "release: only the baked OAuth client");
        let debug = OAuthConfig::from_sources(false, &planted).expect("debug builds take the environment");
        assert_eq!(debug.client_id, "planted-client");
        let baked_base = auth_base(option_env!("IRONMEMO_AUTH_BASE").unwrap_or(stapel::DEFAULT_AUTH_BASE)).unwrap();
        assert_eq!(auth_base_from_sources(true, &planted), Some(baked_base.clone()), "release: only the baked sign-in server");
        assert_eq!(auth_base_from_sources(false, &planted).unwrap().as_str(), "http://127.0.0.1:9/auth/api/v1/");
        assert_eq!(auth_base_from_sources(false, &|_| None), Some(baked_base));
        assert_eq!(auth_base_from_sources(false, &|_| Some("http://evil.example/auth/".into())), None, "no plain http off loopback");
    }

    #[test]
    fn the_sign_in_server_base_is_https_with_a_trailing_slash() {
        assert_eq!(auth_base("https://app.ironmemo.com/auth/api/v1").unwrap().as_str(), "https://app.ironmemo.com/auth/api/v1/");
        assert_eq!(auth_base(stapel::DEFAULT_AUTH_BASE).unwrap().as_str(), stapel::DEFAULT_AUTH_BASE);
        assert!(auth_base("http://app.ironmemo.com/auth/api/v1/").is_err());
        assert!(auth_base("https://app.ironmemo.com/auth/api/v1/?x=1").is_err());
        assert!(auth_base("https://user:pw@app.ironmemo.com/auth/api/v1/").is_err());
        assert!(auth_base("not a url").is_err());
        assert_eq!(auth_base("http://127.0.0.1:8080/auth/api/v1/").unwrap().port(), Some(8080));
    }

    #[test]
    fn authorization_request_carries_pkce_parameters() {
        let config = OAuthConfig::from_values(
            Some("https://login.example.test/oauth/authorize"),
            Some("https://login.example.test/oauth/token"),
            Some("ironmemo-desktop"),
        )
        .unwrap()
        .unwrap();
        let url = config.authorization_request("CHAL", "STATE");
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

    #[test]
    fn oauth_error_codes_are_sanitised() {
        assert_eq!(sanitize_error_code("Access_Denied<script>"), "access_deniedscript");
        assert_eq!(sanitize_error_code("<>"), "unknown_error");
        assert_eq!(sanitize_error_code(&"a".repeat(100)).len(), MAX_ERROR_CODE_LEN);
    }
}

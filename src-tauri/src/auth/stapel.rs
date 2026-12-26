//! Client of the IronMemo sign-in server, stapel-auth (base [`DEFAULT_AUTH_BASE`]; research-signin-opus.md sections
//! A-C, docs/14-sign-in.md): the browser confirmation (QR `login_request`), the e-mail code and its second-factor step,
//! the renewal with rotation and the server logout.
//!
//! It shares the token agent's configuration ([`super::http::token_agent_config`]: native TLS with the Windows trust
//! store, redirects never followed) and adds a user agent that names Windows, so the website's session list shows the
//! platform. Sign-in calls carry no `Authorization` header and no cookie: ureq is built without a cookie store, every
//! `Set-Cookie` of an answer is ignored, and the only cookie ever sent is the QR device cookie `stapel_qr_<key>` on the
//! status poll, set by hand. Errors are read only from the envelope `{localizable_error, error, params}` (the key and
//! the HTTP status, plus `params.retry_after` and `params.attempts_remaining`); the server's `error` text is never used
//! or logged. Transport failures are reduced to a fixed phrase: their text may name the address, which holds the QR key.

use std::fmt;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde_json::{json, Value};
use url::Url;

use super::http::{token_agent_config, DEFAULT_EXPIRES_IN};
use super::{AuthError, GrantRefusal};

/// The sign-in server of release builds.
pub const DEFAULT_AUTH_BASE: &str = "https://app.ironmemo.com/auth/api/v1/";
/// User agent of sign-in calls: the website's session list recognises Windows only from `Windows NT x.y`.
pub const USER_AGENT: &str = concat!("IronMemoRecorder/", env!("CARGO_PKG_VERSION"), " (Windows NT 10.0; Win64; x64)");
/// Time limit of a sign-in call (QR, e-mail code, second factor, capabilities).
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(20);
/// Time limit of a renewal: well inside the server's 10 s grace window plus one immediate retry (research C.3).
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(15);
/// Time limit of the best-effort server logout.
pub const LOGOUT_TIMEOUT: Duration = Duration::from_secs(10);
/// A refresh credential whose own expiry is at most this many seconds away counts as expired (clock skew).
pub const EXPIRY_SKEW_SECS: i64 = 60;
/// Largest answer read.
const MAX_ANSWER_BYTES: u64 = 64 * 1024;
/// Lifetime of a QR key when the server does not say (`TTL = 300` in stapel-auth).
const DEFAULT_QR_TTL: Duration = Duration::from_secs(300);
/// Lifetime of a second-factor challenge when the server does not say.
const DEFAULT_CHALLENGE_TTL: Duration = Duration::from_secs(300);
/// Longest error key kept (they are logged).
const MAX_KEY_LEN: usize = 96;

/// Too many codes requested (`params.retry_after`).
pub const KEY_RATE_LIMIT: &str = "error.429.rate_limit";
/// The address is blocked for a while (`params.retry_after`).
pub const KEY_BLOCKED: &str = "error.422.blocked";
/// Too many wrong codes (`params.retry_after`).
pub const KEY_ACCOUNT_LOCKED: &str = "error.423.account_locked";
/// Wrong code.
pub const KEY_INVALID_CODE: &str = "error.400.invalid_code";
/// Wrong code (`params.attempts_remaining`).
pub const KEY_INVALID_CODE_ATTEMPTS: &str = "error.400.invalid_code_attempts";
/// The e-mail code expired.
pub const KEY_CODE_EXPIRED: &str = "error.400.code_expired";
/// No new accounts.
pub const KEY_REGISTRATION_CLOSED: &str = "error.403.registration_closed";
/// The account must change its password on the website first.
pub const KEY_PASSWORD_CHANGE_REQUIRED: &str = "error.403.password_change_required";
/// The account must set up its second factor on the website first.
pub const KEY_MFA_ENROLLMENT_REQUIRED: &str = "error.403.mfa_enrollment_required";
/// The account is disabled.
pub const KEY_ACCOUNT_DISABLED: &str = "error.401.account_disabled";
/// The QR poll came without the right device cookie.
pub const KEY_QR_DEVICE_MISMATCH: &str = "error.403.qr_device_mismatch";
/// Bad, forged or expired refresh credential.
pub const KEY_REFRESH_INVALID: &str = "error.401.refresh_invalid";
/// Refresh credential revoked (signed out elsewhere, password change, reuse).
pub const KEY_REFRESH_REVOKED: &str = "error.401.refresh_revoked";
/// No refresh credential sent.
pub const KEY_REFRESH_NOT_PROVIDED: &str = "error.401.refresh_not_provided";

/// A refused or failed call. Never carries a credential, an address, a code or the server's own text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StapelError {
    /// HTTP status of the answer; `None` when no answer arrived (DNS, TLS, connection, timeout).
    pub status: Option<u16>,
    /// The envelope's `localizable_error` (for example `error.429.rate_limit`), reduced to `[a-z0-9._]`; empty when the
    /// answer had none.
    pub key: String,
    /// `params.retry_after` in seconds.
    pub retry_after: Option<u64>,
    /// `params.attempts_remaining`.
    pub attempts_remaining: Option<u32>,
    /// What went wrong, in fixed words for the log.
    pub detail: &'static str,
}

impl StapelError {
    /// No answer arrived.
    pub fn network(detail: &'static str) -> Self {
        Self { status: None, key: String::new(), retry_after: None, attempts_remaining: None, detail }
    }

    /// An answer the client cannot use (a success without the expected fields, a redirect).
    pub fn unusable(status: u16, detail: &'static str) -> Self {
        Self { status: Some(status), key: String::new(), retry_after: None, attempts_remaining: None, detail }
    }

    /// A refusal read from the error envelope.
    pub fn refusal(status: u16, body: Option<&Value>) -> Self {
        let key = body
            .and_then(|b| b.get("localizable_error"))
            .and_then(Value::as_str)
            .map(|k| {
                k.chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_')
                    .take(MAX_KEY_LEN)
                    .collect::<String>()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        let params = body.and_then(|b| b.get("params"));
        let number = |name: &str| match params.and_then(|p| p.get(name)) {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            _ => None,
        };
        Self {
            status: Some(status),
            key,
            retry_after: number("retry_after"),
            attempts_remaining: number("attempts_remaining").and_then(|n| u32::try_from(n).ok()),
            detail: "the sign-in server refused the request",
        }
    }

    /// No answer arrived.
    pub fn is_network(&self) -> bool {
        self.status.is_none()
    }

    /// The refusal has this key.
    pub fn is(&self, key: &str) -> bool {
        self.key == key
    }
}

impl fmt::Display for StapelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            None => write!(f, "{}", self.detail),
            Some(status) if self.key.is_empty() => write!(f, "{} (HTTP {status})", self.detail),
            Some(status) => write!(f, "{} (HTTP {status}, {})", self.detail, self.key),
        }
    }
}

impl std::error::Error for StapelError {}

/// What the sign-in server offers (`GET capabilities/`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// `login.qr`: the browser confirmation.
    pub qr: bool,
    /// `login.email`: the e-mail code.
    pub email: bool,
    /// `otp.email_code_length`.
    pub email_code_length: Option<u8>,
    /// `otp.totp_code_length`.
    pub totp_code_length: Option<u8>,
    /// `otp.ttl_seconds`: how long an e-mail code works.
    pub ttl_seconds: Option<u64>,
    /// `otp.resend_cooldown_seconds`: the wait before another code.
    pub resend_cooldown_seconds: Option<u64>,
}

/// A new browser confirmation (`POST qr/generate/`). Memory only; never printed.
pub struct QrTicket {
    /// The QR key (`[A-Za-z0-9_-]{16,64}`).
    pub key: String,
    /// The device cookie value of `stapel_qr_<key>`.
    pub nonce: String,
    /// How long the key works.
    pub expires_in: Duration,
}

impl fmt::Debug for QrTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrTicket").field("expires_in", &self.expires_in).finish_non_exhaustive()
    }
}

/// A token pair of a finished sign-in. Memory only (the refresh credential then goes to the Credential Manager).
#[derive(Clone)]
pub struct TokenPair {
    /// Access credential.
    pub access: String,
    /// Refresh credential.
    pub refresh: String,
}

impl fmt::Debug for TokenPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenPair(..)")
    }
}

/// A renewal (`POST token/refresh/`): the new access credential and the rotated refresh credential.
#[derive(Clone)]
pub struct Renewed {
    /// Access credential.
    pub access: String,
    /// The rotated refresh credential (`None`: the server kept the old one).
    pub refresh: Option<String>,
}

impl fmt::Debug for Renewed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Renewed(..)")
    }
}

/// The status of a browser confirmation (`GET qr/<key>/status/`).
#[derive(Debug, Clone)]
pub enum QrPoll {
    /// Not confirmed yet.
    Pending,
    /// Declined in the browser.
    Rejected,
    /// The key ended (its time ran out, it was collected, or the approving session ended).
    Expired,
    /// Confirmed: the pair, handed out once.
    Fulfilled(TokenPair),
}

/// What an e-mail code or a second-factor code led to.
#[derive(Debug, Clone)]
pub enum Verified {
    /// Signed in (`LOGGED_IN`, `REGISTERED`).
    SignedIn {
        /// The pair.
        tokens: TokenPair,
        /// The server removed credentials somebody had set on the account before its e-mail was proved.
        credentials_removed: bool,
    },
    /// The account asks for its second factor (`TOTP_REQUIRED`).
    SecondFactor {
        /// The challenge (memory only).
        challenge: String,
        /// How long it works.
        expires_in: Duration,
    },
    /// The account must finish a step on the website first (`FIRST_LOGIN_REQUIRED`).
    FinishOnWeb,
}

/// The second-factor answer.
pub enum TotpAnswer {
    /// An authenticator code.
    Code(String),
    /// A backup code.
    BackupCode(String),
}

/// The sign-in server as the flows see it (a fake in tests).
pub trait StapelApi: Send + Sync {
    /// The base every path is joined to (the scan page is built from it, never from the server's `scan_url`).
    fn base(&self) -> &Url;
    /// `GET capabilities/`.
    fn capabilities(&self) -> Result<Capabilities, StapelError>;
    /// `POST qr/generate/ {"type":"login_request"}`: the key and the device cookie.
    fn qr_generate(&self) -> Result<QrTicket, StapelError>;
    /// `GET qr/<key>/status/` with `Cookie: stapel_qr_<key>=<nonce>`.
    fn qr_status(&self, key: &str, nonce: &str) -> Result<QrPoll, StapelError>;
    /// `POST qr/<key>/reject/`.
    fn qr_reject(&self, key: &str) -> Result<(), StapelError>;
    /// `POST email/request/ {"email","for_current_account":false}`: the server's masked address, if it sent one.
    fn email_request(&self, email: &str) -> Result<Option<String>, StapelError>;
    /// `POST email/verify/ {"email","code","for_current_account":false}`.
    fn email_verify(&self, email: &str, code: &str) -> Result<Verified, StapelError>;
    /// `POST totp/challenge/verify/ {"challenge_token","code" | "backup_code"}`.
    fn totp_verify(&self, challenge: &str, answer: &TotpAnswer) -> Result<Verified, StapelError>;
    /// `POST token/refresh/ {"refresh"}`.
    fn refresh(&self, refresh: &str) -> Result<Renewed, StapelError>;
    /// `POST logout/ {"refresh_token"}`.
    fn logout(&self, refresh: &str) -> Result<(), StapelError>;
}

/// A QR key as the server makes them (`secrets.token_urlsafe(20)`, 27 characters) within a safe margin.
pub fn valid_qr_key(key: &str) -> bool {
    (16..=64).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The page a browser confirmation opens: `<base>qr/<key>/scan/`, from the base of this build and never from the
/// server's `scan_url` (behind a proxy its scheme may be `http`, research A.11).
pub fn scan_url(base: &Url, key: &str) -> Option<Url> {
    if !valid_qr_key(key) {
        return None;
    }
    base.join(&format!("qr/{key}/scan/")).ok()
}

/// A cookie value (RFC 6265 cookie-octets), bounded.
fn valid_cookie_value(value: &str) -> bool {
    (1..=512).contains(&value.len()) && value.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E))
}

/// The device cookie `stapel_qr_<key>` among the `Set-Cookie` lines of an answer; every other cookie is ignored.
pub fn nonce_cookie(set_cookies: &[String], key: &str) -> Option<String> {
    let name = format!("stapel_qr_{key}");
    set_cookies
        .iter()
        .find_map(|line| {
            let pair = line.split(';').next()?.trim();
            let (cookie, value) = pair.split_once('=')?;
            (cookie.trim() == name).then(|| value.trim().trim_matches('"').to_string())
        })
        .filter(|value| valid_cookie_value(value))
}

/// Claims of a JWT read without verifying it: enough to schedule renewals and to refuse a guest pair. A value that is
/// not a JWT gives `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JwtClaims {
    /// `exp` (Unix seconds).
    pub exp: Option<i64>,
    /// `iat` (Unix seconds).
    pub iat: Option<i64>,
    /// `email`.
    pub email: Option<String>,
    /// `is_anonymous`: a guest account.
    pub is_anonymous: bool,
}

/// [`JwtClaims`] of `token`.
pub fn jwt_claims(token: &str) -> Option<JwtClaims> {
    let mut parts = token.split('.');
    let (_header, payload, _signature) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let claims = value.as_object()?;
    let time = |name: &str| claims.get(name).and_then(Value::as_f64).filter(|t| t.is_finite()).map(|t| t as i64);
    Some(JwtClaims {
        exp: time("exp"),
        iat: time("iat"),
        email: claims.get("email").and_then(Value::as_str).filter(|e| !e.is_empty() && e.len() <= 320).map(str::to_string),
        is_anonymous: claims.get("is_anonymous").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// How long an access credential works, from its claims (no `expires_in` in stapel answers). When the local clock
/// agrees with the token (`iat <= now < exp`) the time left; when it does not, the token's own span `exp - iat`, so a
/// wrong clock cannot turn every renewal into an immediate one; [`DEFAULT_EXPIRES_IN`] without usable claims.
pub fn access_lifetime(access: &str, now_s: i64) -> Duration {
    let Some(claims) = jwt_claims(access) else {
        return DEFAULT_EXPIRES_IN;
    };
    let seconds = match (claims.exp, claims.iat) {
        (Some(exp), Some(iat)) if exp > iat => {
            if (iat..exp).contains(&now_s) {
                exp - now_s
            } else {
                exp - iat
            }
        }
        (Some(exp), None) if exp > now_s => exp - now_s,
        _ => return DEFAULT_EXPIRES_IN,
    };
    Duration::from_secs(u64::try_from(seconds).unwrap_or(0))
}

/// The refresh credential's own expiry has passed (within [`EXPIRY_SKEW_SECS`]); unknown counts as not passed.
pub fn refresh_expired(refresh: &str, now_s: i64) -> bool {
    jwt_claims(refresh).and_then(|c| c.exp).is_some_and(|exp| exp <= now_s.saturating_add(EXPIRY_SKEW_SECS))
}

/// A refused stapel renewal for the token store (research C.2): `refresh_invalid`, `refresh_revoked` and
/// `refresh_not_provided` end the sign-in as expired when the credential's own expiry has passed and as ended elsewhere
/// otherwise (the server does not tell them apart); `account_disabled` as disabled; 408, 429 and 5xx are network
/// trouble; anything else is a protocol failure.
pub fn refresh_refusal(err: &StapelError, refresh: &str, now_s: i64) -> AuthError {
    match err.status {
        None => AuthError::Network(err.detail.to_string()),
        Some(401) if [KEY_REFRESH_INVALID, KEY_REFRESH_REVOKED, KEY_REFRESH_NOT_PROVIDED].contains(&err.key.as_str()) => {
            AuthError::InvalidGrant(if refresh_expired(refresh, now_s) { GrantRefusal::Expired } else { GrantRefusal::Ended })
        }
        Some(401) if err.is(KEY_ACCOUNT_DISABLED) => AuthError::InvalidGrant(GrantRefusal::Disabled),
        Some(status @ (408 | 429 | 500..=599)) => AuthError::Network(format!("the sign-in server answered HTTP {status}")),
        Some(_) => AuthError::Protocol(err.to_string()),
    }
}

/// The agent of sign-in calls: the token agent's configuration with the Windows user agent.
pub fn stapel_agent() -> ureq::Agent {
    token_agent_config().user_agent(USER_AGENT).build().into()
}

/// A transport failure in fixed words (the error's own text may carry the address, and so the QR key).
fn transport_detail(err: &ureq::Error) -> &'static str {
    match err {
        ureq::Error::Timeout(_) => "the request timed out",
        ureq::Error::HostNotFound => "the server name could not be resolved",
        ureq::Error::ConnectionFailed | ureq::Error::Io(_) => "the connection failed",
        ureq::Error::Tls(_) | ureq::Error::NativeTls(_) => "the secure connection failed",
        ureq::Error::BodyExceedsLimit(_) => "the answer was too large",
        _ => "the request failed",
    }
}

struct Answer {
    status: u16,
    body: Option<Value>,
    set_cookies: Vec<String>,
}

impl Answer {
    /// The JSON of a success; a redirect or a refusal as an error.
    fn json(&self) -> Result<&Value, StapelError> {
        match self.status {
            200..=299 => self.body.as_ref().ok_or_else(|| StapelError::unusable(self.status, "the answer was not JSON")),
            300..=399 => Err(StapelError::unusable(self.status, "the sign-in server answered with a redirect; redirects are not followed")),
            status => Err(StapelError::refusal(status, self.body.as_ref())),
        }
    }
}

/// The sign-in server over ureq.
pub struct StapelClient {
    agent: ureq::Agent,
    base: Url,
}

impl StapelClient {
    /// Production client on `base` (validated by [`super::auth_base`]).
    pub fn new(base: Url) -> Self {
        Self::with_agent(stapel_agent(), base)
    }

    /// Client with a given agent (tests use one without proxy discovery).
    pub fn with_agent(agent: ureq::Agent, base: Url) -> Self {
        Self { agent, base }
    }

    /// One call: `body` is sent as JSON on a POST (a GET when `None`); `cookie` only on the QR status poll.
    fn call(&self, path: &str, body: Option<Value>, cookie: Option<String>, timeout: Duration) -> Result<Answer, StapelError> {
        let url = self.base.join(path).map_err(|_| StapelError::network("the sign-in address could not be built"))?;
        let sent = match body {
            None => {
                let mut request =
                    self.agent.get(url.as_str()).config().timeout_global(Some(timeout)).build().header("Accept", "application/json");
                if let Some(cookie) = cookie {
                    request = request.header("Cookie", cookie);
                }
                request.call()
            }
            Some(body) => self
                .agent
                .post(url.as_str())
                .config()
                .timeout_global(Some(timeout))
                .build()
                .header("Accept", "application/json")
                .send_json(body),
        };
        let mut response = sent.map_err(|e| StapelError::network(transport_detail(&e)))?;
        let status = response.status().as_u16();
        let set_cookies =
            response.headers().get_all("set-cookie").iter().filter_map(|v| v.to_str().ok()).map(str::to_string).collect::<Vec<_>>();
        let body = response.body_mut().with_config().limit(MAX_ANSWER_BYTES).read_json::<Value>().ok();
        Ok(Answer { status, body, set_cookies })
    }
}

/// A non-empty string field.
fn text(value: &Value, name: &str) -> Option<String> {
    value.get(name).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string)
}

/// Seconds within `1..=3600`, else `fallback`.
fn seconds(value: &Value, name: &str, fallback: Duration) -> Duration {
    value.get(name).and_then(Value::as_u64).filter(|s| (1..=3600).contains(s)).map(Duration::from_secs).unwrap_or(fallback)
}

/// What an e-mail or second-factor answer of `status` says.
fn verified(status: u16, value: &Value) -> Result<Verified, StapelError> {
    if let Some(tokens) = value.get("tokens") {
        let (Some(access), Some(refresh)) = (text(tokens, "access"), text(tokens, "refresh")) else {
            return Err(StapelError::unusable(status, "the sign-in answer has no usable pair"));
        };
        let credentials_removed = value.get("credentials_removed").and_then(Value::as_array).is_some_and(|removed| !removed.is_empty());
        return Ok(Verified::SignedIn { tokens: TokenPair { access, refresh }, credentials_removed });
    }
    match value.get("status").and_then(Value::as_str) {
        Some("TOTP_REQUIRED") => {
            let challenge = text(value, "challenge_token")
                .filter(|c| c.len() <= 4096)
                .ok_or_else(|| StapelError::unusable(status, "the second-factor answer has no challenge"))?;
            Ok(Verified::SecondFactor { challenge, expires_in: seconds(value, "expires_in", DEFAULT_CHALLENGE_TTL) })
        }
        Some("FIRST_LOGIN_REQUIRED") => Ok(Verified::FinishOnWeb),
        _ => Err(StapelError::unusable(status, "the sign-in answer is not one the app knows")),
    }
}

impl StapelApi for StapelClient {
    fn base(&self) -> &Url {
        &self.base
    }

    fn capabilities(&self) -> Result<Capabilities, StapelError> {
        let answer = self.call("capabilities/", None, None, SIGN_IN_TIMEOUT)?;
        let value = answer.json()?;
        let Some(login) = value.get("login").filter(|l| l.is_object()) else {
            return Err(StapelError::unusable(answer.status, "the capabilities have no login section"));
        };
        let otp = value.get("otp");
        let flag = |name: &str| login.get(name).and_then(Value::as_bool).unwrap_or(false);
        let number = |name: &str| otp.and_then(|o| o.get(name)).and_then(Value::as_u64);
        let width = |name: &str| number(name).and_then(|n| u8::try_from(n).ok());
        Ok(Capabilities {
            qr: flag("qr"),
            email: flag("email"),
            email_code_length: width("email_code_length"),
            totp_code_length: width("totp_code_length"),
            ttl_seconds: number("ttl_seconds"),
            resend_cooldown_seconds: number("resend_cooldown_seconds"),
        })
    }

    fn qr_generate(&self) -> Result<QrTicket, StapelError> {
        let answer = self.call("qr/generate/", Some(json!({ "type": "login_request" })), None, SIGN_IN_TIMEOUT)?;
        let value = answer.json()?;
        let key = text(value, "key")
            .filter(|k| valid_qr_key(k))
            .ok_or_else(|| StapelError::unusable(answer.status, "the answer has no usable key"))?;
        let nonce = nonce_cookie(&answer.set_cookies, &key)
            .ok_or_else(|| StapelError::unusable(answer.status, "the answer has no device cookie for its key"))?;
        Ok(QrTicket { key, nonce, expires_in: seconds(value, "expires_in", DEFAULT_QR_TTL) })
    }

    fn qr_status(&self, key: &str, nonce: &str) -> Result<QrPoll, StapelError> {
        if !valid_qr_key(key) || !valid_cookie_value(nonce) {
            return Err(StapelError::network("the browser confirmation is not usable"));
        }
        let answer = self.call(&format!("qr/{key}/status/"), None, Some(format!("stapel_qr_{key}={nonce}")), SIGN_IN_TIMEOUT)?;
        let value = answer.json()?;
        match value.get("status").and_then(Value::as_str) {
            Some("pending") => Ok(QrPoll::Pending),
            Some("rejected") => Ok(QrPoll::Rejected),
            Some("expired") => Ok(QrPoll::Expired),
            Some("fulfilled") => match (text(value, "access_token"), text(value, "refresh_token")) {
                (Some(access), Some(refresh)) => Ok(QrPoll::Fulfilled(TokenPair { access, refresh })),
                _ => Err(StapelError::unusable(answer.status, "the confirmation came without a usable pair")),
            },
            _ => Err(StapelError::unusable(answer.status, "the confirmation status is not one the app knows")),
        }
    }

    fn qr_reject(&self, key: &str) -> Result<(), StapelError> {
        if !valid_qr_key(key) {
            return Err(StapelError::network("the browser confirmation is not usable"));
        }
        self.call(&format!("qr/{key}/reject/"), Some(json!({})), None, LOGOUT_TIMEOUT)?.json().map(|_| ())
    }

    fn email_request(&self, email: &str) -> Result<Option<String>, StapelError> {
        let answer = self.call("email/request/", Some(json!({ "email": email, "for_current_account": false })), None, SIGN_IN_TIMEOUT)?;
        Ok(text(answer.json()?, "target").filter(|t| t.len() <= 320))
    }

    fn email_verify(&self, email: &str, code: &str) -> Result<Verified, StapelError> {
        let body = json!({ "email": email, "code": code, "for_current_account": false });
        let answer = self.call("email/verify/", Some(body), None, SIGN_IN_TIMEOUT)?;
        verified(answer.status, answer.json()?)
    }

    fn totp_verify(&self, challenge: &str, answer: &TotpAnswer) -> Result<Verified, StapelError> {
        let body = match answer {
            TotpAnswer::Code(code) => json!({ "challenge_token": challenge, "code": code }),
            TotpAnswer::BackupCode(backup) => json!({ "challenge_token": challenge, "backup_code": backup }),
        };
        let reply = self.call("totp/challenge/verify/", Some(body), None, SIGN_IN_TIMEOUT)?;
        verified(reply.status, reply.json()?)
    }

    fn refresh(&self, refresh: &str) -> Result<Renewed, StapelError> {
        let body = json!({ "refresh": refresh });
        let answer = match self.call("token/refresh/", Some(body.clone()), None, REFRESH_TIMEOUT) {
            // A lost answer is retried at once, inside the server's 10 s grace window for the previous credential.
            Err(err) if err.is_network() => {
                tracing::info!(detail = err.detail, "the sign-in renewal did not reach the server; trying once more");
                self.call("token/refresh/", Some(body), None, REFRESH_TIMEOUT)?
            }
            other => other?,
        };
        let value = answer.json()?;
        let access = text(value, "access").ok_or_else(|| StapelError::unusable(answer.status, "the renewal has no access credential"))?;
        Ok(Renewed { access, refresh: text(value, "refresh") })
    }

    fn logout(&self, refresh: &str) -> Result<(), StapelError> {
        self.call("logout/", Some(json!({ "refresh_token": refresh })), None, LOGOUT_TIMEOUT)?.json().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::testing::{jwt, now_s, Reply, ScriptedServer};

    fn client(server: &ScriptedServer) -> StapelClient {
        StapelClient::with_agent(crate::auth::testing::loopback_agent(), server.base())
    }

    const KEY: &str = "Qk7wXz2mNpR4sT6vY8aB1cD";
    const NONCE: &str = "n0nce-Value_With-43-Chars-xxxxxxxxxxxxxxxxx";

    fn generate_reply(key: &str, cookies: &[String]) -> Reply {
        let mut headers: Vec<String> = cookies.iter().map(|c| format!("Set-Cookie: {c}")).collect();
        headers.push("X-Frame-Options: DENY".into());
        Reply::json_with(
            201,
            json!({
                "key": key,
                "type": "login_request",
                "expires_in": 300,
                "scan_url": format!("http://evil.example/auth/api/v1/qr/{key}/scan/"),
                "redirect_url": null,
                "allow_unauthenticated_scanner": false
            }),
            headers,
        )
    }

    #[test]
    fn qr_generate_takes_the_key_and_the_nonce_cookie() {
        let cookies = vec![
            "stapel_hint=1; Path=/".to_string(),
            format!("stapel_qr_{KEY}={NONCE}; expires=Sat, 26 Dec 2026 12:05:00 GMT; HttpOnly; Max-Age=300; Path=/; SameSite=Lax"),
        ];
        let server = ScriptedServer::start(vec![("POST", "qr/generate/", vec![generate_reply(KEY, &cookies)])]);
        let ticket = client(&server).qr_generate().expect("a ticket");
        assert_eq!(ticket.key, KEY);
        assert_eq!(ticket.nonce, NONCE, "the device cookie of this key, not the other cookie");
        assert_eq!(ticket.expires_in, Duration::from_secs(300));

        let request = server.requests().pop().expect("one request");
        assert_eq!((request.method.as_str(), request.path.as_str()), ("POST", "/auth/api/v1/qr/generate/"));
        assert_eq!(serde_json::from_str::<Value>(&request.body).unwrap(), json!({ "type": "login_request" }), "only the type");
        assert_eq!(request.header("authorization"), None, "no credentials on a sign-in call");
        assert_eq!(request.header("cookie"), None, "no cookie on the generate call");
        assert!(request.header("user-agent").unwrap_or_default().contains("(Windows NT 10.0; Win64; x64)"));

        // A key the app would not use, or no device cookie for the key: no ticket.
        let bad_key = ScriptedServer::start(vec![("POST", "qr/generate/", vec![generate_reply("short", &cookies)])]);
        assert!(matches!(client(&bad_key).qr_generate(), Err(StapelError { status: Some(201), .. })));
        let other_cookie = vec![format!("stapel_qr_SomeOtherKey1234567890={NONCE}; Path=/")];
        let no_cookie = ScriptedServer::start(vec![("POST", "qr/generate/", vec![generate_reply(KEY, &other_cookie)])]);
        let err = client(&no_cookie).qr_generate().unwrap_err();
        assert_eq!(err.status, Some(201));
        assert!(err.detail.contains("device cookie"), "{err}");
        // Switched off at the server: the route answers 404.
        let gone = ScriptedServer::start(vec![]);
        assert_eq!(client(&gone).qr_generate().unwrap_err().status, Some(404));
    }

    #[test]
    fn qr_status_polls_with_only_the_device_cookie() {
        let pair = (jwt(json!({ "exp": now_s() + 3600, "email": "jane@example.com" })), jwt(json!({ "exp": now_s() + 604_800 })));
        let path = format!("qr/{KEY}/status/");
        let server = ScriptedServer::start(vec![(
            "GET",
            path.as_str(),
            vec![
                Reply::json(200, json!({ "status": "pending", "access_token": null, "refresh_token": null })),
                Reply::json(200, json!({ "status": "rejected" })),
                Reply::json(200, json!({ "status": "expired" })),
                Reply::json(403, json!({ "localizable_error": KEY_QR_DEVICE_MISMATCH, "error": "x", "params": {} })),
                Reply::json(200, json!({ "status": "fulfilled", "access_token": pair.0, "refresh_token": pair.1 })),
            ],
        )]);
        let api = client(&server);
        assert!(matches!(api.qr_status(KEY, NONCE), Ok(QrPoll::Pending)));
        assert!(matches!(api.qr_status(KEY, NONCE), Ok(QrPoll::Rejected)));
        assert!(matches!(api.qr_status(KEY, NONCE), Ok(QrPoll::Expired)));
        let mismatch = api.qr_status(KEY, NONCE).unwrap_err();
        assert_eq!((mismatch.status, mismatch.key.as_str()), (Some(403), KEY_QR_DEVICE_MISMATCH));
        match api.qr_status(KEY, NONCE) {
            Ok(QrPoll::Fulfilled(tokens)) => assert_eq!((tokens.access, tokens.refresh), pair.clone()),
            other => panic!("expected the pair, got {other:?}"),
        }
        for request in server.requests() {
            assert_eq!(request.path, format!("/auth/api/v1/qr/{KEY}/status/"));
            assert_eq!(request.header("cookie").as_deref(), Some(format!("stapel_qr_{KEY}={NONCE}").as_str()), "exactly the device cookie");
            assert_eq!(request.header("authorization"), None);
        }
        assert!(api.qr_status("bad/key", NONCE).is_err(), "a key that is not one is never put into a path");
    }

    #[test]
    fn errors_are_read_from_the_envelope_only() {
        let envelope = |key: &str, params: Value| json!({ "localizable_error": key, "error": "Ошибка для людей", "params": params, "error_language": "ru" });
        let server = ScriptedServer::start(vec![
            (
                "POST",
                "email/request/",
                vec![Reply::json(429, envelope(KEY_RATE_LIMIT, json!({ "retry_after": 1740, "retry_after_minutes": 29 })))],
            ),
            ("POST", "email/verify/", vec![Reply::json(400, envelope(KEY_INVALID_CODE_ATTEMPTS, json!({ "attempts_remaining": "3" })))]),
            ("POST", "totp/challenge/verify/", vec![Reply::raw(502, "text/html", "<html>Bad gateway</html>")]),
            ("POST", "logout/", vec![Reply::json_with(302, json!({}), vec!["Location: https://elsewhere.example/".into()])]),
        ]);
        let api = client(&server);
        let limited = api.email_request("jane@example.com").unwrap_err();
        assert_eq!((limited.status, limited.key.as_str(), limited.retry_after), (Some(429), KEY_RATE_LIMIT, Some(1740)));
        assert!(!limited.to_string().contains("Ошибка"), "the server's text is never used: {limited}");
        let wrong = api.email_verify("jane@example.com", "12345678").unwrap_err();
        assert_eq!((wrong.key.as_str(), wrong.attempts_remaining), (KEY_INVALID_CODE_ATTEMPTS, Some(3)));
        let gateway = api.totp_verify("challenge", &TotpAnswer::Code("123456".into())).unwrap_err();
        assert_eq!((gateway.status, gateway.key.as_str()), (Some(502), ""), "an answer that is not an envelope");
        let redirect = api.logout("refresh").unwrap_err();
        assert_eq!(redirect.status, Some(302));
        assert!(redirect.detail.contains("redirect"));
        // Nothing listens: a network error in fixed words.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = Url::parse(&format!("http://{}/auth/api/v1/", closed.local_addr().unwrap())).unwrap();
        drop(closed);
        let offline = StapelClient::with_agent(crate::auth::testing::loopback_agent(), base).capabilities().unwrap_err();
        assert!(offline.is_network());
        assert_eq!(offline.detail, "the connection failed");
    }

    #[test]
    fn e_mail_and_second_factor_calls_send_exactly_their_fields() {
        let pair = json!({ "access": "a-1", "refresh": "r-1" });
        let server = ScriptedServer::start(vec![
            (
                "GET",
                "capabilities/",
                vec![Reply::json(
                    200,
                    json!({
                        "login": { "qr": true, "email": true, "password": false },
                        "otp": { "email_code_length": 4, "totp_code_length": 6, "ttl_seconds": 600, "resend_cooldown_seconds": 30 }
                    }),
                )],
            ),
            ("POST", "email/request/", vec![Reply::json(200, json!({ "message": "sent", "target": "j***@example.com" }))]),
            (
                "POST",
                "email/verify/",
                vec![
                    Reply::json(200, json!({ "status": "TOTP_REQUIRED", "challenge_token": "ch-1", "expires_in": 300 })),
                    Reply::json(200, json!({ "status": "REGISTERED", "user": {}, "tokens": pair, "credentials_removed": ["password"] })),
                ],
            ),
            (
                "POST",
                "totp/challenge/verify/",
                vec![
                    Reply::json(
                        200,
                        json!({ "status": "FIRST_LOGIN_REQUIRED", "requires": "password_change", "challenge_token": "x", "expires_in": 600 }),
                    ),
                    Reply::json(200, json!({ "status": "LOGGED_IN", "user": {}, "tokens": pair })),
                ],
            ),
        ]);
        let api = client(&server);
        let caps = api.capabilities().unwrap();
        assert_eq!(
            caps,
            Capabilities {
                qr: true,
                email: true,
                email_code_length: Some(4),
                totp_code_length: Some(6),
                ttl_seconds: Some(600),
                resend_cooldown_seconds: Some(30)
            }
        );
        assert_eq!(api.email_request("jane@example.com").unwrap().as_deref(), Some("j***@example.com"));
        assert!(
            matches!(api.email_verify("jane@example.com", "1234"), Ok(Verified::SecondFactor { ref challenge, expires_in }) if challenge == "ch-1" && expires_in == Duration::from_secs(300))
        );
        assert!(matches!(api.email_verify("jane@example.com", "1234"), Ok(Verified::SignedIn { credentials_removed: true, .. })));
        assert!(matches!(api.totp_verify("ch-1", &TotpAnswer::BackupCode("ab12-cd34".into())), Ok(Verified::FinishOnWeb)));
        assert!(matches!(
            api.totp_verify("ch-1", &TotpAnswer::Code("123456".into())),
            Ok(Verified::SignedIn { credentials_removed: false, .. })
        ));

        let bodies: Vec<(String, Value)> = server
            .requests()
            .into_iter()
            .filter(|r| r.method == "POST")
            .map(|r| (r.path.clone(), serde_json::from_str(&r.body).unwrap()))
            .collect();
        assert_eq!(bodies[0], ("/auth/api/v1/email/request/".into(), json!({ "email": "jane@example.com", "for_current_account": false })));
        assert_eq!(bodies[1].1, json!({ "email": "jane@example.com", "code": "1234", "for_current_account": false }));
        assert_eq!(
            bodies[3],
            ("/auth/api/v1/totp/challenge/verify/".into(), json!({ "challenge_token": "ch-1", "backup_code": "ab12-cd34" }))
        );
        assert_eq!(bodies[4].1, json!({ "challenge_token": "ch-1", "code": "123456" }));
        for request in server.requests() {
            assert_eq!(request.header("authorization"), None, "{}", request.path);
            assert_eq!(request.header("cookie"), None, "{}", request.path);
        }
    }

    #[test]
    fn a_renewal_is_retried_once_after_a_lost_answer_and_rotates() {
        let server = ScriptedServer::start(vec![
            ("POST", "token/refresh/", vec![Reply::Drop, Reply::json(200, json!({ "refresh": "r-2", "access": "a-2" }))]),
            ("POST", "logout/", vec![Reply::json(200, json!({ "message": "Successfully logged out" }))]),
        ]);
        let api = client(&server);
        let renewed = api.refresh("r-1").expect("the retry got through");
        assert_eq!((renewed.access.as_str(), renewed.refresh.as_deref()), ("a-2", Some("r-2")));
        let sent: Vec<Value> = server.requests().iter().map(|r| serde_json::from_str(&r.body).unwrap()).collect();
        assert_eq!(
            sent,
            vec![json!({ "refresh": "r-1" }), json!({ "refresh": "r-1" })],
            "the same credential twice, inside the grace window"
        );
        api.logout("r-2").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&server.requests()[2].body).unwrap(),
            json!({ "refresh_token": "r-2" }),
            "logout names its field refresh_token"
        );

        // Two lost answers in a row: a network error, not a third try.
        let lost = ScriptedServer::start(vec![("POST", "token/refresh/", vec![Reply::Drop])]);
        assert!(client(&lost).refresh("r-1").unwrap_err().is_network());
        assert_eq!(lost.requests().len(), 2);
    }

    #[test]
    fn jwt_claims_are_read_without_verification() {
        let token =
            jwt(json!({ "exp": 2_000_000_000, "iat": 1_999_996_400, "email": "jane@example.com", "is_anonymous": false, "user_id": 7 }));
        let claims = jwt_claims(&token).unwrap();
        assert_eq!(
            claims,
            JwtClaims { exp: Some(2_000_000_000), iat: Some(1_999_996_400), email: Some("jane@example.com".into()), is_anonymous: false }
        );
        assert!(jwt_claims(&jwt(json!({ "is_anonymous": true }))).unwrap().is_anonymous);
        for bad in ["", "a.b", "a.b.c.d", "x.!!!.y", "opaque-refresh-value"] {
            assert_eq!(jwt_claims(bad), None, "{bad}");
        }
        // The lifetime: the time left while the clock agrees with the token, its own span when it does not.
        assert_eq!(access_lifetime(&token, 1_999_998_200), Duration::from_secs(1_800));
        assert_eq!(access_lifetime(&token, 2_100_000_000), Duration::from_secs(3_600), "a clock far ahead does not make it expire at once");
        assert_eq!(access_lifetime("opaque", 0), DEFAULT_EXPIRES_IN);
        assert!(refresh_expired(&jwt(json!({ "exp": now_s() + 30 })), now_s()), "within the skew");
        assert!(!refresh_expired(&jwt(json!({ "exp": now_s() + 3_600 })), now_s()));
        assert!(!refresh_expired("opaque", now_s()), "unknown is not expired");
    }

    #[test]
    fn scan_pages_and_device_cookies_are_checked() {
        let base = Url::parse(DEFAULT_AUTH_BASE).unwrap();
        assert_eq!(scan_url(&base, KEY).unwrap().as_str(), format!("https://app.ironmemo.com/auth/api/v1/qr/{KEY}/scan/"));
        for bad in ["", "short", "../../../../evil.example/xxxxxxxxxx", "key/with/slashes/xxxxxxxx", &"k".repeat(65)] {
            assert_eq!(scan_url(&base, bad), None, "{bad}");
        }
        let quoted = vec![format!("stapel_qr_{KEY}=\"{NONCE}\"; Path=/")];
        assert_eq!(nonce_cookie(&quoted, KEY).as_deref(), Some(NONCE));
        assert_eq!(nonce_cookie(&[format!("stapel_qr_{KEY}=bad value; Path=/")], KEY), None, "not a cookie value");
        assert_eq!(nonce_cookie(&[format!("stapel_qr_{KEY}=; Path=/")], KEY), None, "empty");
    }
}

//! The sign-in flows (founder answer 13, docs/14-sign-in.md): the browser confirmation (the server's QR
//! `login_request`), the e-mail code followed by the account's second factor, and the OAuth fallback.
//!
//! One attempt is in progress at a time ([`AuthManager`](super::AuthManager)): a new attempt, a cancel or a sign-out
//! ends the one in progress, every phase change goes out as `AppEvent::Login`, and the account follows as
//! `AppEvent::Account` once a sign-in is kept. A worker or a step that went to the network writes its result only while
//! its attempt is still the one in progress; a token pair that arrives for an attempt that ended meanwhile is logged out
//! at the server at once, so no session is left behind.
//!
//! Nothing of a sign-in is logged except its method, its phases, the server's error keys and HTTP statuses: never the
//! QR key, its device cookie, the page opened, the e-mail address, a code, the challenge or a credential.

use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_pipeline::ipc::{AppEvent, IpcError, LoginError, LoginMethod, LoginPhase, LoginState};

use super::http::TokenGrant;
use super::login::{log_state, Ended, StepKind, StepRefusal, StopSignal};
use super::stapel::{
    self, Capabilities, QrPoll, StapelApi, StapelError, TokenPair, TotpAnswer, Verified, KEY_ACCOUNT_DISABLED, KEY_CODE_EXPIRED,
    KEY_INVALID_CODE, KEY_INVALID_CODE_ATTEMPTS, KEY_MFA_ENROLLMENT_REQUIRED, KEY_PASSWORD_CHANGE_REQUIRED, KEY_QR_DEVICE_MISMATCH,
    KEY_REGISTRATION_CLOSED,
};
use super::{AuthError, DeepLinkOutcome, OAuthConfig, TokenKind, LOGIN_TTL};
use crate::account::{self, AccountCache};
use crate::error::{internal, invalid_argument, invalid_state, unsupported};
use crate::state::AppState;
use crate::util::{lock, now_ms};

/// Digits of a code when the server does not say.
const DEFAULT_CODE_LENGTH: u8 = 6;
/// Code widths believed from the server's capabilities.
const CODE_LENGTHS: RangeInclusive<u8> = 4..=8;
/// How long an e-mail code works when the server does not say (stapel `otp.ttl_seconds`).
const DEFAULT_CODE_TTL: Duration = Duration::from_secs(600);
/// The wait before another e-mail code when the server does not say (stapel `otp.resend_cooldown_seconds`).
const DEFAULT_RESEND_COOLDOWN: Duration = Duration::from_secs(30);
/// Longest e-mail code sent to the server.
const MAX_EMAIL_CODE_DIGITS: usize = 8;
/// Accepted length of a backup code.
const BACKUP_CODE_LENGTHS: RangeInclusive<usize> = 4..=64;
/// "Open the browser again" reopens the waiting page while at least this much of it is left.
const MIN_LINK_LEFT: Duration = Duration::from_secs(30);
/// Longest e-mail address (RFC 5321).
const MAX_EMAIL_LEN: usize = 254;
/// Longest wait believed from `params.retry_after`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);
/// A second-factor answer without a code (the app always sends one).
const KEY_CODE_REQUIRED: &str = "error.400.code_required";

/// What a sign-in needs from the window side (a fake in tests).
pub trait LoginHost: Send + Sync {
    /// Open `url` in the system browser; the error text never names the URL.
    fn open_browser(&self, url: &str) -> Result<(), String>;
    /// Bring the main window up (a sign-in finished).
    fn show_main_window(&self);
}

/// `start_login`: the browser confirmation, or the OAuth fallback; an e-mail code is asked for with [`request_code`].
/// Only a method the window may offer is accepted ([`account::login_methods`]).
pub fn start(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, method: LoginMethod) -> Result<LoginState, IpcError> {
    if method == LoginMethod::EmailCode {
        return Err(invalid_argument("an e-mail code is requested with request_login_code"));
    }
    // The person asked for a sign-in: the methods the server offers are fetched now, not at start-up.
    known_capabilities(state);
    if !account::login_methods(state).contains(&method) {
        return Err(unsupported("this sign-in method is not available in this build"));
    }
    match (method, state.oauth.as_ref()) {
        (LoginMethod::Oauth, Some(config)) => start_oauth(state, host, config),
        (LoginMethod::Oauth, None) => Err(unsupported("this sign-in method is not available in this build")),
        _ => start_browser(state, host),
    }
}

/// `login` (contract revision 1): the browser confirmation when it is offered, else the OAuth fallback.
pub fn legacy_login(state: &Arc<AppState>, host: &Arc<dyn LoginHost>) -> Result<(), IpcError> {
    // The methods on offer are fetched first, as in `start`, so the OAuth fallback is picked at once when the server
    // switched the browser confirmation off.
    known_capabilities(state);
    let offered = account::login_methods(state);
    let method = [LoginMethod::Browser, LoginMethod::Oauth]
        .into_iter()
        .find(|m| offered.contains(m))
        .ok_or_else(|| unsupported("sign-in in the browser is not available in this build"))?;
    start(state, host, method).map(|_| ())
}

/// `cancel_login`, and the first step of a sign-out: the attempt in progress ends `cancelled`, its worker stops, and a
/// browser confirmation is withdrawn at the server.
pub fn cancel(state: &AppState) {
    report_ended(state, state.auth.take());
}

/// The sign-out also ends a stapel sign-in at the server: `POST logout/` in the background, best effort; an OAuth
/// sign-in has no such call.
pub fn server_logout(state: &AppState, credential: Option<(TokenKind, String)>) {
    if let (Some((TokenKind::Stapel, refresh)), Some(api)) = (credential, state.auth.stapel()) {
        logout_detached(api, refresh);
    }
}

/// `request_login_code`: send a one-time code to `email`. The same address while its code waits asks for another code
/// on the same attempt (the server enforces the wait); any other address starts a new attempt. An empty address, or
/// one that is clearly not an address, ends `failed` / `invalidEmail` here (contract: "empty or not an address"),
/// without touching the attempt in progress and without an event.
pub fn request_code(state: &Arc<AppState>, email: &str) -> Result<LoginState, IpcError> {
    let email = email.trim();
    let rules = code_rules(known_capabilities(state));
    if !account::login_methods(state).contains(&LoginMethod::EmailCode) {
        return Err(unsupported("sign-in with an e-mail code is not available in this build"));
    }
    if !plausible_email(email) {
        return Ok(failed(LoginMethod::EmailCode, LoginError::InvalidEmail));
    }
    let api = state.auth.stapel().ok_or_else(|| unsupported("sign-in with an e-mail code is not available in this build"))?;
    let (id, resend) = match state.auth.claim_resend(email) {
        Some(id) => (id, true),
        None => {
            let (id, _stop, replaced) = state.auth.begin(LoginMethod::EmailCode);
            report_ended(state, replaced);
            (id, false)
        }
    };
    match api.email_request(email) {
        Ok(target) => {
            let sent = LoginState {
                email: Some(target.unwrap_or_else(|| email.to_string())),
                code_length: Some(rules.email_width),
                expires_at_ms: Some(ms_after(rules.ttl)),
                retry_after_ms: Some(ms_after(rules.cooldown)),
                ..LoginState::new(LoginMethod::EmailCode, LoginPhase::CodeSent)
            };
            Ok(if state.auth.arm_email(id, email, sent.clone(), state.events.as_ref()) { sent } else { cancelled(LoginMethod::EmailCode) })
        }
        Err(err) => {
            log_refusal(&err, "the e-mail code could not be sent");
            let error = request_refusal(&err);
            let retry = retry_at(&err);
            let next = match state.auth.current_state(id).filter(|_| resend) {
                // A resend that did not go through keeps the code that was sent.
                Some(current) => noted(LoginState { retry_after_ms: retry.or(current.retry_after_ms), ..current }, error),
                None => noted(LoginState { retry_after_ms: retry, ..LoginState::new(LoginMethod::EmailCode, LoginPhase::Failed) }, error),
            };
            Ok(settle(state, id, next))
        }
    }
}

/// `submit_login_code`: check the e-mail code, or the second factor in `twoFactorRequired`.
pub fn submit_code(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, code: &str) -> Result<LoginState, IpcError> {
    let typed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    if typed.is_empty() {
        return Err(invalid_argument("code is empty"));
    }
    let step = state.auth.begin_step().map_err(|refusal| match refusal {
        StepRefusal::NothingToCheck => invalid_state("no sign-in code was requested"),
        StepRefusal::Busy => invalid_state("a sign-in step is still running"),
    })?;
    let Some(api) = state.auth.stapel() else {
        return Ok(settle(state, step.id, failed(LoginMethod::EmailCode, LoginError::Unavailable)));
    };
    Ok(match step.kind {
        StepKind::EmailCode { email } => verify_email(state, host, &api, step.id, step.current, &email, &typed),
        StepKind::TwoFactor { challenge, width, deadline, .. } => {
            let factor = SecondFactor { challenge: &challenge, width, deadline };
            verify_second_factor(state, host, &api, step.id, step.current, &factor, &typed)
        }
    })
}

/// A deep link: only `ironmemo://auth/callback` of the OAuth sign-in in progress is accepted.
pub fn handle_deep_link(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, raw: &str) {
    match state.auth.handle_callback(raw, Instant::now()) {
        DeepLinkOutcome::Ignored => tracing::info!("unsupported deep link"),
        DeepLinkOutcome::NoPendingLogin => tracing::info!("sign-in callback ignored: no sign-in in progress"),
        DeepLinkOutcome::StateMismatch => tracing::warn!("sign-in callback rejected: it does not belong to this sign-in"),
        DeepLinkOutcome::Denied(reason) => {
            tracing::info!(reason = %reason, "sign-in cancelled or refused by the server");
            announce(state, failed(LoginMethod::Oauth, LoginError::Declined));
        }
        DeepLinkOutcome::Callback { code, verifier } => {
            finish_oauth(state, host, &code, &verifier);
        }
    }
}

// ------------------------------------------------------------------------------------------------ browser confirmation

fn start_browser(state: &Arc<AppState>, host: &Arc<dyn LoginHost>) -> Result<LoginState, IpcError> {
    // "Open the browser again" while a confirmation waits: the same page, not a new confirmation.
    if let Some((page, waiting)) = state.auth.waiting_browser_link(MIN_LINK_LEFT) {
        host.open_browser(page.as_str()).map_err(|_| internal("the browser could not be opened"))?;
        return Ok(waiting);
    }
    let api = state.auth.stapel().ok_or_else(|| unsupported("this sign-in method is not available in this build"))?;
    let (id, stop, replaced) = state.auth.begin(LoginMethod::Browser);
    report_ended(state, replaced);
    let ticket = match api.qr_generate() {
        Ok(ticket) => ticket,
        Err(err) => return Ok(browser_refused(state, id, &err)),
    };
    // The page comes from the base of this build and the key, never from the server's `scan_url`.
    let Some(page) = stapel::scan_url(api.base(), &ticket.key) else {
        tracing::warn!("the browser confirmation came with a key the app does not use");
        return Ok(settle(state, id, failed(LoginMethod::Browser, LoginError::Unexpected)));
    };
    let deadline = Instant::now() + ticket.expires_in;
    let waiting = LoginState {
        expires_at_ms: Some(ms_after(ticket.expires_in)),
        ..LoginState::new(LoginMethod::Browser, LoginPhase::WaitingForBrowser)
    };
    if !state.auth.arm_browser(id, ticket.key.clone(), ticket.nonce, page.clone(), deadline) {
        reject_detached(api, ticket.key);
        return Ok(cancelled(LoginMethod::Browser));
    }
    if host.open_browser(page.as_str()).is_err() {
        report_ended(state, state.auth.take_if(id));
        return Err(internal("the browser could not be opened"));
    }
    if !state.auth.publish(id, waiting.clone(), state.events.as_ref()) {
        return Ok(cancelled(LoginMethod::Browser));
    }
    let worker = {
        let (state, host, api) = (state.clone(), host.clone(), api.clone());
        move || browser_worker(&state, &host, &api, id, &stop)
    };
    if !spawn_named("sign-in-browser", worker) {
        let next = settle(state, id, failed(LoginMethod::Browser, LoginError::Unexpected));
        reject_detached(api, ticket.key);
        return Ok(next);
    }
    Ok(waiting)
}

/// `POST qr/generate/` did not give a confirmation.
fn browser_refused(state: &AppState, id: u64, err: &StapelError) -> LoginState {
    log_refusal(err, "the browser confirmation could not start");
    let error = match err.status {
        None => LoginError::Network,
        Some(404 | 408 | 429 | 500..=599) => LoginError::Unavailable,
        Some(_) => LoginError::Unexpected,
    };
    // Switched off at the server: the method leaves the offer before the window hears the attempt ended.
    let gone = err.status == Some(404) && state.auth.mark_browser_unavailable();
    let next = settle(state, id, failed(LoginMethod::Browser, error));
    if gone {
        announce_account(state);
    }
    next
}

/// What a status answer means for a waiting browser confirmation.
enum Waiting {
    /// Keep polling, with this note under the waiting state (none, no connection, a busy server).
    Still(Option<LoginError>),
    /// The attempt ends in this state.
    Over(LoginState),
    /// The method is switched off at the server.
    Gone,
}

/// Poll the browser confirmation of attempt `id` every [`AuthManager::poll_interval`](super::AuthManager::poll_interval)
/// until it is confirmed, declined, expired or ended here.
fn browser_worker(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, api: &Arc<dyn StapelApi>, id: u64, stop: &StopSignal) {
    let mut note: Option<LoginError> = None;
    loop {
        let Some((key, nonce, deadline)) = state.auth.browser_poll_target(id) else {
            return;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if stop.wait(state.auth.poll_interval().min(left)) {
            return;
        }
        let answer = api.qr_status(&key, &nonce);
        if stop.is_stopped() || !state.auth.is_current(id) {
            // The attempt ended while the poll was on the network: a pair that came is of no use.
            if let Ok(QrPoll::Fulfilled(pair)) = answer {
                logout_detached(api.clone(), pair.refresh);
            }
            return;
        }
        let waiting = match answer {
            Ok(QrPoll::Pending) => Waiting::Still(None),
            Ok(QrPoll::Fulfilled(pair)) => {
                if state.auth.take_if(id).is_some() {
                    finish_stapel(state, host, api, LoginMethod::Browser, pair);
                } else {
                    logout_detached(api.clone(), pair.refresh);
                }
                return;
            }
            Ok(QrPoll::Rejected) => Waiting::Over(failed(LoginMethod::Browser, LoginError::Declined)),
            Ok(QrPoll::Expired) => Waiting::Over(expired(LoginMethod::Browser, LoginError::LinkExpired)),
            Err(err) => {
                log_refusal(&err, "the browser confirmation could not be checked");
                match err.status {
                    None => Waiting::Still(Some(LoginError::Network)),
                    Some(408 | 429 | 500..=599) => Waiting::Still(Some(LoginError::Unavailable)),
                    Some(404) => Waiting::Gone,
                    Some(403) if err.is(KEY_QR_DEVICE_MISMATCH) => Waiting::Over(failed(LoginMethod::Browser, LoginError::DeviceMismatch)),
                    Some(_) => Waiting::Over(failed(LoginMethod::Browser, LoginError::Unexpected)),
                }
            }
        };
        match waiting {
            Waiting::Over(next) => {
                settle(state, id, next);
                return;
            }
            Waiting::Gone => {
                // The method leaves the offer (until the app restarts) before the window hears the attempt ended.
                let changed = state.auth.mark_browser_unavailable();
                settle(state, id, failed(LoginMethod::Browser, LoginError::Unavailable));
                if changed {
                    announce_account(state);
                }
                return;
            }
            Waiting::Still(_) if Instant::now() >= deadline => {
                settle(state, id, expired(LoginMethod::Browser, LoginError::LinkExpired));
                return;
            }
            Waiting::Still(now) if now != note => {
                note = now;
                let Some(current) = state.auth.current_state(id) else {
                    return;
                };
                let plain = LoginState { error: None, message: None, ..current };
                let next = match note {
                    Some(error) => noted(plain, error),
                    None => plain,
                };
                if !state.auth.publish(id, next, state.events.as_ref()) {
                    return;
                }
            }
            Waiting::Still(_) => {}
        }
    }
}

// ------------------------------------------------------------------------------------------------ e-mail code

/// What the person typed is checked against the e-mail code.
fn verify_email(
    state: &Arc<AppState>,
    host: &Arc<dyn LoginHost>,
    api: &Arc<dyn StapelApi>,
    id: u64,
    current: LoginState,
    email: &str,
    typed: &str,
) -> LoginState {
    if typed.len() > MAX_EMAIL_CODE_DIGITS || !typed.bytes().all(|b| b.is_ascii_digit()) {
        return settle(state, id, noted(current, LoginError::InvalidCode));
    }
    let answer = api.email_verify(email, typed);
    if !state.auth.is_current(id) {
        return ended_meanwhile(api, answer);
    }
    match answer {
        Ok(Verified::SignedIn { tokens, credentials_removed }) => {
            if state.auth.take_if(id).is_none() {
                logout_detached(api.clone(), tokens.refresh);
                return cancelled(LoginMethod::EmailCode);
            }
            if credentials_removed {
                tracing::info!("the server removed sign-in methods that were set on the account before its e-mail was proved");
            }
            finish_stapel(state, host, api, LoginMethod::EmailCode, tokens)
        }
        Ok(Verified::SecondFactor { challenge, expires_in }) => {
            let width = code_rules(state.auth.capabilities()).totp_width;
            let asked = LoginState {
                expires_at_ms: Some(ms_after(expires_in)),
                code_length: Some(width),
                email: current.email,
                ..LoginState::new(LoginMethod::EmailCode, LoginPhase::TwoFactorRequired)
            };
            let deadline = Instant::now() + expires_in;
            if state.auth.arm_two_factor(id, challenge, width, deadline, asked.clone(), state.events.as_ref()) {
                asked
            } else {
                cancelled(LoginMethod::EmailCode)
            }
        }
        Ok(Verified::FinishOnWeb) => settle(state, id, failed(LoginMethod::EmailCode, LoginError::FinishOnWeb)),
        Err(err) => {
            log_refusal(&err, "the e-mail code was not accepted");
            let next = match err.status {
                None => noted(current, LoginError::Network),
                Some(400) if err.is(KEY_INVALID_CODE) || err.is(KEY_INVALID_CODE_ATTEMPTS) => {
                    noted(LoginState { attempts_remaining: err.attempts_remaining, ..current }, LoginError::InvalidCode)
                }
                Some(400) if err.is(KEY_CODE_EXPIRED) => noted(current, LoginError::CodeExpired),
                Some(400) => noted(current, LoginError::InvalidCode),
                Some(422 | 423) => noted(LoginState { retry_after_ms: retry_at(&err), ..current }, LoginError::TooManyAttempts),
                Some(429) => noted(LoginState { retry_after_ms: retry_at(&err), ..current }, LoginError::RateLimited),
                Some(500..=599) => noted(current, LoginError::Unavailable),
                Some(status) => failed(LoginMethod::EmailCode, step_refusal(status, &err)),
            };
            settle(state, id, next)
        }
    }
}

/// The second factor of an attempt in `twoFactorRequired`.
struct SecondFactor<'a> {
    challenge: &'a str,
    width: u8,
    deadline: Instant,
}

/// What the person typed is checked as the second factor: digits of the authenticator width as a code, anything else
/// as a backup code.
fn verify_second_factor(
    state: &Arc<AppState>,
    host: &Arc<dyn LoginHost>,
    api: &Arc<dyn StapelApi>,
    id: u64,
    current: LoginState,
    factor: &SecondFactor<'_>,
    typed: &str,
) -> LoginState {
    if Instant::now() >= factor.deadline {
        return settle(state, id, expired(LoginMethod::EmailCode, LoginError::CodeExpired));
    }
    let answer = if typed.len() == usize::from(factor.width) && typed.bytes().all(|b| b.is_ascii_digit()) {
        TotpAnswer::Code(typed.to_string())
    } else if BACKUP_CODE_LENGTHS.contains(&typed.len()) && typed.bytes().all(|b| b.is_ascii_graphic()) {
        TotpAnswer::BackupCode(typed.to_string())
    } else {
        return settle(state, id, noted(current, LoginError::InvalidCode));
    };
    let reply = api.totp_verify(factor.challenge, &answer);
    if !state.auth.is_current(id) {
        return ended_meanwhile(api, reply);
    }
    match reply {
        Ok(Verified::SignedIn { tokens, .. }) => {
            if state.auth.take_if(id).is_none() {
                logout_detached(api.clone(), tokens.refresh);
                return cancelled(LoginMethod::EmailCode);
            }
            finish_stapel(state, host, api, LoginMethod::EmailCode, tokens)
        }
        Ok(Verified::FinishOnWeb) => settle(state, id, failed(LoginMethod::EmailCode, LoginError::FinishOnWeb)),
        // A second challenge after the second factor is not part of the protocol.
        Ok(Verified::SecondFactor { .. }) => settle(state, id, failed(LoginMethod::EmailCode, LoginError::Unexpected)),
        Err(err) => {
            log_refusal(&err, "the second factor was not accepted");
            let next = match err.status {
                None => noted(current, LoginError::Network),
                // The server says "wrong code" also for a challenge that ran out.
                Some(400) if (err.is(KEY_INVALID_CODE) || err.is(KEY_INVALID_CODE_ATTEMPTS)) && Instant::now() >= factor.deadline => {
                    expired(LoginMethod::EmailCode, LoginError::CodeExpired)
                }
                Some(400) if err.is(KEY_INVALID_CODE) || err.is(KEY_INVALID_CODE_ATTEMPTS) => {
                    noted(LoginState { attempts_remaining: err.attempts_remaining, ..current }, LoginError::InvalidCode)
                }
                Some(400) if err.is(KEY_CODE_REQUIRED) => failed(LoginMethod::EmailCode, LoginError::Unexpected),
                Some(400) => noted(current, LoginError::InvalidCode),
                Some(422 | 423) => noted(LoginState { retry_after_ms: retry_at(&err), ..current }, LoginError::TooManyAttempts),
                Some(429) => noted(LoginState { retry_after_ms: retry_at(&err), ..current }, LoginError::RateLimited),
                Some(500..=599) => noted(current, LoginError::Unavailable),
                Some(status) => failed(LoginMethod::EmailCode, step_refusal(status, &err)),
            };
            settle(state, id, next)
        }
    }
}

/// A code step whose attempt ended while it was on the network: a pair it got is logged out again.
fn ended_meanwhile(api: &Arc<dyn StapelApi>, answer: Result<Verified, StapelError>) -> LoginState {
    if let Ok(Verified::SignedIn { tokens, .. }) = answer {
        logout_detached(api.clone(), tokens.refresh);
    }
    cancelled(LoginMethod::EmailCode)
}

/// A refusal of a code step that ends the attempt.
fn step_refusal(status: u16, err: &StapelError) -> LoginError {
    match status {
        403 if err.is(KEY_PASSWORD_CHANGE_REQUIRED) || err.is(KEY_MFA_ENROLLMENT_REQUIRED) => LoginError::FinishOnWeb,
        403 if err.is(KEY_REGISTRATION_CLOSED) => LoginError::RegistrationClosed,
        401 if err.is(KEY_ACCOUNT_DISABLED) => LoginError::AccountDisabled,
        _ => LoginError::Unexpected,
    }
}

/// A refused `POST email/request/`.
fn request_refusal(err: &StapelError) -> LoginError {
    match err.status {
        None => LoginError::Network,
        Some(429) => LoginError::RateLimited,
        Some(422 | 423) => LoginError::TooManyAttempts,
        Some(400) if err.key.contains("captcha") => LoginError::Unavailable,
        Some(400) => LoginError::InvalidEmail,
        Some(403) if err.is(KEY_REGISTRATION_CLOSED) => LoginError::RegistrationClosed,
        Some(401) if err.is(KEY_ACCOUNT_DISABLED) => LoginError::AccountDisabled,
        Some(403 | 404 | 500..=599) => LoginError::Unavailable,
        Some(_) => LoginError::Unexpected,
    }
}

/// An address with something on both sides of an `@`, no spaces or control characters, within the length limit.
fn plausible_email(email: &str) -> bool {
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && email.len() <= MAX_EMAIL_LEN && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The code rules of the sign-in server.
#[derive(Debug, Clone, Copy)]
struct CodeRules {
    email_width: u8,
    totp_width: u8,
    ttl: Duration,
    cooldown: Duration,
}

/// The rules from the server's capabilities within sane bounds, else the stapel defaults.
fn code_rules(capabilities: Option<Capabilities>) -> CodeRules {
    let caps = capabilities.unwrap_or_default();
    let width = |w: Option<u8>| w.filter(|w| CODE_LENGTHS.contains(w)).unwrap_or(DEFAULT_CODE_LENGTH);
    CodeRules {
        email_width: width(caps.email_code_length),
        totp_width: width(caps.totp_code_length),
        ttl: caps.ttl_seconds.filter(|s| (60..=3600).contains(s)).map_or(DEFAULT_CODE_TTL, Duration::from_secs),
        cooldown: caps.resend_cooldown_seconds.filter(|s| *s <= 3600).map_or(DEFAULT_RESEND_COOLDOWN, Duration::from_secs),
    }
}

/// The server's capabilities, fetched now when none are known yet or they are older than `CAPABILITIES_MAX_AGE` (a
/// change of the methods on offer is announced). Only a sign-in the person started gets here: the app opens no
/// connection before that while nobody is signed in (local mode, docs/07 section 7).
fn known_capabilities(state: &AppState) -> Option<Capabilities> {
    if state.auth.refresh_capabilities_if_stale() {
        announce_account(state);
    }
    state.auth.capabilities()
}

// ------------------------------------------------------------------------------------------------ OAuth fallback

fn start_oauth(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, config: &OAuthConfig) -> Result<LoginState, IpcError> {
    let (id, stop, replaced) = state.auth.begin(LoginMethod::Oauth);
    report_ended(state, replaced);
    let (page, waiting) = match state.auth.arm_oauth(id, config, Instant::now()) {
        Ok(Some(armed)) => armed,
        Ok(None) => return Ok(cancelled(LoginMethod::Oauth)),
        Err(err) => {
            state.auth.take_if(id);
            return Err(internal(err.to_string()));
        }
    };
    if host.open_browser(page.as_str()).is_err() {
        state.auth.take_if(id);
        return Err(internal("the browser could not be opened"));
    }
    if !state.auth.publish(id, waiting.clone(), state.events.as_ref()) {
        return Ok(cancelled(LoginMethod::Oauth));
    }
    let watcher = {
        let state = state.clone();
        move || {
            if !stop.wait(LOGIN_TTL) {
                settle(&state, id, expired(LoginMethod::Oauth, LoginError::LinkExpired));
            }
        }
    };
    spawn_named("sign-in-oauth-deadline", watcher);
    Ok(waiting)
}

/// Exchange the code of a valid callback (its attempt already left the slot) and keep the sign-in.
fn finish_oauth(state: &Arc<AppState>, host: &Arc<dyn LoginHost>, code: &str, verifier: &str) -> LoginState {
    let exchanged = state.auth.oauth_endpoint().ok_or(AuthError::NotConfigured).and_then(|endpoint| endpoint.exchange_code(code, verifier));
    match exchanged {
        Ok(grant) => {
            let email = stapel::jwt_claims(&grant.access_token).and_then(|c| c.email);
            finish(state, host, LoginMethod::Oauth, TokenKind::Oauth, &grant, email, None)
        }
        Err(err) => {
            tracing::warn!(error = %err, "sign-in failed");
            let error = if matches!(err, AuthError::Network(_)) { LoginError::Network } else { LoginError::Unexpected };
            announce(state, failed(LoginMethod::Oauth, error))
        }
    }
}

// ------------------------------------------------------------------------------------------------ finishing

/// Finish a sign-in of the sign-in server whose attempt already left the slot: a pair of a guest session is logged out
/// and refused, any other is kept as a stapel sign-in.
fn finish_stapel(
    state: &Arc<AppState>,
    host: &Arc<dyn LoginHost>,
    api: &Arc<dyn StapelApi>,
    method: LoginMethod,
    pair: TokenPair,
) -> LoginState {
    let claims = stapel::jwt_claims(&pair.access).unwrap_or_default();
    if claims.is_anonymous || stapel::jwt_claims(&pair.refresh).is_some_and(|c| c.is_anonymous) {
        tracing::info!(method = ?method, "a guest session confirmed the sign-in; refused");
        logout_detached(api.clone(), pair.refresh);
        return announce(state, failed(method, LoginError::GuestAccount));
    }
    let grant = TokenGrant {
        expires_in: stapel::access_lifetime(&pair.access, now_ms() / 1000),
        access_token: pair.access,
        refresh_token: Some(pair.refresh),
    };
    finish(state, host, method, TokenKind::Stapel, &grant, claims.email, Some(api))
}

/// Keep a new sign-in whose attempt already left the slot, then tell the window: `succeeded`, the account, the main
/// window, and the profile fetched in the background. A sign-in that cannot be kept fails, and a stapel one is logged
/// out at the server again.
fn finish(
    state: &Arc<AppState>,
    host: &Arc<dyn LoginHost>,
    method: LoginMethod,
    kind: TokenKind,
    grant: &TokenGrant,
    email: Option<String>,
    api: Option<&Arc<dyn StapelApi>>,
) -> LoginState {
    if let Err(err) = crate::shell::keep_grant(state, kind, grant) {
        tracing::warn!(error = %err, method = ?method, "the new sign-in could not be kept");
        if let (Some(api), Some(refresh)) = (api, grant.refresh_token.clone()) {
            logout_detached(api.clone(), refresh);
        }
        return announce(state, failed(method, LoginError::Unexpected));
    }
    // One sign-in at a time: an attempt started meanwhile is over now.
    report_ended(state, state.auth.take());
    // The numbers of the previous account must not show under the new one.
    *lock(&state.account) = AccountCache { email, ..AccountCache::default() };
    if state.settings.get().local_mode && state.tokens.is_signed_in() {
        if let Err(err) = state.settings.update(|s| s.local_mode = false) {
            tracing::warn!(error = %err, "local mode could not be switched off after sign-in");
        }
    }
    tracing::info!(method = ?method, "signed in");
    let done = announce(state, LoginState::new(method, LoginPhase::Succeeded));
    announce_account(state);
    let background = state.clone();
    spawn_named("account-refresh", move || {
        let snapshot = account::refresh(&background);
        background.events.emit(AppEvent::Account(snapshot));
    });
    host.show_main_window();
    done
}

// ------------------------------------------------------------------------------------------------ helpers

/// Report an attempt that left the slot: its browser confirmation is withdrawn at the server, and the window hears
/// `cancelled` when it knew the attempt.
fn report_ended(state: &AppState, ended: Option<Ended>) {
    let Some(ended) = ended else {
        return;
    };
    if let (Some(key), Some(api)) = (ended.browser_key, state.auth.stapel()) {
        reject_detached(api, key);
    }
    if ended.published {
        announce(state, cancelled(ended.method));
    }
}

/// Publish `next` for attempt `id`; `cancelled` when the attempt ended meanwhile (nothing is sent then).
fn settle(state: &AppState, id: u64, next: LoginState) -> LoginState {
    if state.auth.publish(id, next.clone(), state.events.as_ref()) {
        next
    } else {
        cancelled(next.method)
    }
}

/// Send a state of an attempt that already left the slot (its last one).
fn announce(state: &AppState, next: LoginState) -> LoginState {
    log_state(&next);
    state.events.emit(AppEvent::Login(next.clone()));
    next
}

/// Send the account snapshot.
fn announce_account(state: &AppState) {
    state.events.emit(AppEvent::Account(account::snapshot(state)));
}

/// End a sign-in at the server in the background (best effort; a failure is only logged).
fn logout_detached(api: Arc<dyn StapelApi>, refresh: String) {
    spawn_named("sign-in-logout", move || {
        if let Err(err) = api.logout(&refresh) {
            log_refusal(&err, "the server-side sign-out did not go through");
        }
    });
}

/// Withdraw a browser confirmation at the server in the background (best effort).
fn reject_detached(api: Arc<dyn StapelApi>, key: String) {
    spawn_named("sign-in-reject", move || {
        if let Err(err) = api.qr_reject(&key) {
            log_refusal(&err, "the browser confirmation could not be withdrawn");
        }
    });
}

/// Log a refusal: the HTTP status, the server's error key and a fixed detail only.
fn log_refusal(err: &StapelError, what: &'static str) {
    tracing::info!(status = ?err.status, error_key = %err.key, detail = err.detail, "{what}");
}

/// Run `work` on a named thread that logs where its caller logs; `false` when the thread could not start (logged).
fn spawn_named(name: &'static str, work: impl FnOnce() + Send + 'static) -> bool {
    let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
    match std::thread::Builder::new().name(name.to_string()).spawn(move || tracing::dispatcher::with_default(&dispatch, work)) {
        Ok(_) => true,
        Err(err) => {
            tracing::warn!(error = %err, task = name, "a sign-in background task could not start");
            false
        }
    }
}

/// Unix ms `wait` from now.
fn ms_after(wait: Duration) -> i64 {
    now_ms().saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX))
}

/// `params.retry_after` as a time (Unix ms).
fn retry_at(err: &StapelError) -> Option<i64> {
    err.retry_after.map(|secs| ms_after(Duration::from_secs(secs).min(MAX_RETRY_AFTER)))
}

fn failed(method: LoginMethod, error: LoginError) -> LoginState {
    noted(LoginState::new(method, LoginPhase::Failed), error)
}

fn expired(method: LoginMethod, error: LoginError) -> LoginState {
    noted(LoginState::new(method, LoginPhase::Expired), error)
}

fn cancelled(method: LoginMethod) -> LoginState {
    LoginState::new(method, LoginPhase::Cancelled)
}

/// `state` with `error` and its English fallback text.
fn noted(mut state: LoginState, error: LoginError) -> LoginState {
    state.error = Some(error);
    state.message = Some(message(&state, error));
    state
}

/// The English fallback text of `error` in `state` (research F.6); the window shows its own text for each code, and the
/// server's own text is never passed on.
fn message(state: &LoginState, error: LoginError) -> String {
    let wait = state.retry_after_ms.map(|at| wait_text(at.saturating_sub(now_ms())));
    let waiting = state.phase == LoginPhase::WaitingForBrowser;
    let text = match error {
        LoginError::InvalidEmail => "Enter a valid e-mail address.",
        LoginError::InvalidCode => {
            let base = if state.phase == LoginPhase::TwoFactorRequired {
                "That code is not right."
            } else {
                "That code is not right. Check the latest e-mail."
            };
            return match state.attempts_remaining {
                Some(1) => format!("{base} 1 attempt left."),
                Some(n) => format!("{base} {n} attempts left."),
                None => base.to_string(),
            };
        }
        LoginError::CodeExpired if state.phase == LoginPhase::Expired => "The sign-in has expired. Request a new code.",
        LoginError::CodeExpired => "The code has expired. Send a new one.",
        LoginError::TooManyAttempts => {
            return wait
                .map_or_else(|| "Too many attempts. Try again later.".to_string(), |w| format!("Too many attempts. Try again in {w}."));
        }
        LoginError::RateLimited => {
            return wait.map_or_else(
                || "Too many codes requested. Try again later.".to_string(),
                |w| format!("Too many codes requested. Try again in {w}."),
            );
        }
        LoginError::Declined => "Sign-in was declined in the browser.",
        LoginError::LinkExpired => "The sign-in request has expired. Start again.",
        LoginError::DeviceMismatch => "The browser confirmation did not reach this app. Try again or use an e-mail code.",
        LoginError::GuestAccount => "Sign in to your IronMemo account in the browser (not as a guest), then try again.",
        LoginError::AccountDisabled => "This account is disabled. Contact IronMemo support.",
        LoginError::RegistrationClosed => "New accounts cannot be created right now.",
        LoginError::FinishOnWeb => "Finish setting up your account at app.ironmemo.com, then sign in here.",
        LoginError::Unavailable if waiting => "IronMemo is not answering right now. Still waiting for the confirmation.",
        LoginError::Unavailable => "This sign-in method is unavailable right now. Try the other one.",
        LoginError::Network if waiting => "No connection to IronMemo. Still waiting for the confirmation.",
        LoginError::Network => "No connection to IronMemo. Check the internet and try again.",
        LoginError::Unexpected => "Sign-in failed. Try again.",
    };
    text.to_string()
}

/// "45 seconds", "29 minutes", "2 hours" (rounded up).
fn wait_text(ms: i64) -> String {
    let secs = u64::try_from(ms).unwrap_or(0).div_ceil(1000).max(1);
    let (n, unit) = if secs < 60 {
        (secs, "second")
    } else if secs < 3600 {
        (secs.div_ceil(60), "minute")
    } else {
        (secs.div_ceil(3600), "hour")
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::login::{is_final, SignInServices};
    use crate::auth::stapel::{StapelClient, KEY_ACCOUNT_LOCKED, KEY_BLOCKED, KEY_RATE_LIMIT, KEY_REFRESH_INVALID};
    use crate::auth::testing::{
        capture_logs, jwt, loopback_agent, now_s, pair_for, refusal, refusal_with, FakeApi, FakeHost, Reply, ScriptedServer,
    };
    use crate::auth::token_store::{MemoryBackend, RefreshRoutes, TokenStore};
    use crate::test_support::{wait_until, Harness};
    use audio_pipeline::ipc::{Account, IpcErrorCode};
    use audio_pipeline::TokenProvider;
    use serde_json::json;
    use url::Url;

    const KEY: &str = "Qk7wXz2mNpR4sT6vY8aB1cD";
    const KEY_2: &str = "Zr9pLm3nQ5tV7xB2dF4hJ6k";
    const NONCE: &str = "device-cookie-value-for-tests-only-1234567";
    const EMAIL: &str = "jane@example.com";
    const MASKED: &str = "j***@example.com";
    const WAIT: Duration = Duration::from_secs(5);

    fn harness_with(api: &Arc<FakeApi>) -> Harness {
        let harness = Harness::without_engine();
        harness.state.auth.configure(SignInServices { stapel: Some(api.clone()), oauth: None });
        harness.state.auth.set_poll_interval(Duration::from_millis(5));
        harness
    }

    fn host() -> (Arc<FakeHost>, Arc<dyn LoginHost>) {
        let fake = Arc::new(FakeHost::default());
        let host: Arc<dyn LoginHost> = fake.clone();
        (fake, host)
    }

    fn logins(harness: &Harness) -> Vec<LoginState> {
        harness.events().into_iter().filter_map(|e| if let AppEvent::Login(s) = e { Some(s) } else { None }).collect()
    }

    fn phases(harness: &Harness) -> Vec<(LoginPhase, Option<LoginError>)> {
        logins(harness).iter().map(|s| (s.phase, s.error)).collect()
    }

    fn accounts(harness: &Harness) -> Vec<Account> {
        harness.events().into_iter().filter_map(|e| if let AppEvent::Account(a) = e { Some(a) } else { None }).collect()
    }

    /// Waits until the last published phase is `phase` and returns that state.
    fn reach(harness: &Harness, phase: LoginPhase) -> LoginState {
        assert!(
            wait_until(WAIT, || logins(harness).last().is_some_and(|s| s.phase == phase)),
            "never reached {phase:?}: {:?}",
            phases(harness)
        );
        logins(harness).pop().unwrap_or_else(|| LoginState::new(LoginMethod::Browser, phase))
    }

    fn ticket(key: &str, secs: u64) -> Result<(String, String, Duration), StapelError> {
        Ok((key.to_string(), NONCE.to_string(), Duration::from_secs(secs)))
    }

    /// `at_ms` is about `from_now` away.
    fn close_to(at_ms: Option<i64>, from_now: Duration) -> bool {
        let expected = ms_after(from_now);
        at_ms.is_some_and(|at| (at - expected).abs() < 5_000)
    }

    /// A harness whose e-mail attempt waits in `codeSent` for [`EMAIL`].
    fn code_sent(api: &Arc<FakeApi>) -> Harness {
        let harness = harness_with(api);
        api.on_request(vec![Ok(Some(MASKED.into()))]);
        assert_eq!(request_code(&harness.state, EMAIL).unwrap().phase, LoginPhase::CodeSent);
        harness
    }

    /// A harness whose e-mail attempt waits in `twoFactorRequired` with a challenge good for `expires_in`.
    fn second_factor(api: &Arc<FakeApi>, expires_in: Duration) -> Harness {
        let harness = code_sent(api);
        api.on_verify(vec![Ok(Verified::SecondFactor { challenge: "challenge-1".into(), expires_in })]);
        let (_fake, host) = host();
        assert_eq!(submit_code(&harness.state, &host, "123456").unwrap().phase, LoginPhase::TwoFactorRequired);
        harness
    }

    /// One browser confirmation whose polls get `answers` (the last repeats); returns once its attempt ended.
    fn confirm_with(answers: Vec<Result<QrPoll, StapelError>>, ttl: Duration) -> (Harness, Arc<FakeApi>) {
        let api = Arc::new(FakeApi::new());
        api.on_generate(vec![Ok((KEY.to_string(), NONCE.to_string(), ttl))]);
        api.on_status(answers);
        let harness = harness_with(&api);
        let (_fake, host) = host();
        assert_eq!(start(&harness.state, &host, LoginMethod::Browser).unwrap().phase, LoginPhase::WaitingForBrowser);
        assert!(wait_until(WAIT, || logins(&harness).last().is_some_and(|s| is_final(s.phase))), "{:?}", phases(&harness));
        (harness, api)
    }

    #[test]
    fn a_browser_confirmation_signs_in_with_a_stapel_sign_in() {
        let api = Arc::new(FakeApi::new());
        let pair = pair_for(EMAIL, false);
        api.on_generate(vec![ticket(KEY, 300)]);
        api.on_status(vec![Ok(QrPoll::Pending), Ok(QrPoll::Pending), Ok(QrPoll::Fulfilled(pair.clone()))]);
        let harness = harness_with(&api);
        harness.state.settings.update(|s| s.local_mode = true).unwrap();
        let (fake, host) = host();
        let waiting = start(&harness.state, &host, LoginMethod::Browser).unwrap();
        assert!(close_to(waiting.expires_at_ms, Duration::from_secs(300)));
        assert_eq!(fake.opened(), vec![format!("{}qr/{KEY}/scan/", stapel::DEFAULT_AUTH_BASE)]);
        reach(&harness, LoginPhase::Succeeded);
        assert_eq!(phases(&harness), vec![(LoginPhase::WaitingForBrowser, None), (LoginPhase::Succeeded, None)]);
        assert_eq!(harness.state.tokens.load_credential().unwrap(), Some((TokenKind::Stapel, pair.refresh.clone())));
        assert_eq!(harness.state.tokens.access_token().unwrap(), Some(pair.access.clone()), "the access credential is used at once");
        // The first account event is the methods on offer, fetched when the sign-in started; the signed-in one follows.
        let first = accounts(&harness).into_iter().next().expect("the methods were announced");
        assert!(!first.signed_in && first.login_methods == vec![LoginMethod::Browser, LoginMethod::EmailCode], "{first:?}");
        let account = accounts(&harness).into_iter().find(|a| a.signed_in).expect("the account follows");
        assert!(account.signed_in && !account.local_mode, "{account:?}");
        assert_eq!(account.email.as_deref(), Some(EMAIL));
        assert!(wait_until(WAIT, || fake.shown() == 1), "the main window comes up");
        assert!(api.calls_of("qr_status").iter().all(|c| c == &format!("qr_status {KEY} {NONCE}")));
    }

    #[test]
    fn a_guest_confirmation_is_refused_and_logged_out() {
        for (access_guest, refresh_guest) in [(true, false), (false, true)] {
            let api = Arc::new(FakeApi::new());
            let now = now_s();
            let guest = TokenPair {
                access: jwt(json!({ "exp": now + 3600, "iat": now, "is_anonymous": access_guest })),
                refresh: jwt(json!({ "exp": now + 604_800, "iat": now, "is_anonymous": refresh_guest })),
            };
            api.on_generate(vec![ticket(KEY, 300)]);
            api.on_status(vec![Ok(QrPoll::Pending), Ok(QrPoll::Fulfilled(guest.clone()))]);
            let harness = harness_with(&api);
            let (fake, host) = host();
            start(&harness.state, &host, LoginMethod::Browser).unwrap();
            let refused = reach(&harness, LoginPhase::Failed);
            assert_eq!(refused.error, Some(LoginError::GuestAccount));
            assert!(refused.message.unwrap_or_default().contains("not as a guest"));
            assert!(
                wait_until(WAIT, || api.calls_of("logout") == vec![format!("logout {}", guest.refresh)]),
                "the guest pair is logged out at the server: {:?}",
                api.calls()
            );
            assert!(!harness.state.tokens.is_signed_in(), "nothing was kept");
            assert_eq!(harness.state.tokens.load_credential().unwrap(), None);
            assert!(accounts(&harness).iter().all(|a| !a.signed_in));
            assert_eq!(fake.shown(), 0);
        }
    }

    #[test]
    fn qr_status_answers_map_to_login_states() {
        use LoginError::{Declined, DeviceMismatch, LinkExpired, Network, Unavailable, Unexpected};
        use LoginPhase::{Expired, Failed, WaitingForBrowser};
        let long = Duration::from_secs(300);
        let waiting = (WaitingForBrowser, None);
        for (answers, last) in [
            (vec![Ok(QrPoll::Pending), Ok(QrPoll::Rejected)], (Failed, Some(Declined))),
            (vec![Ok(QrPoll::Expired)], (Expired, Some(LinkExpired))),
            (vec![Err(refusal(403, KEY_QR_DEVICE_MISMATCH))], (Failed, Some(DeviceMismatch))),
            (vec![Err(refusal(403, "error.403.forbidden"))], (Failed, Some(Unexpected))),
            (vec![Err(refusal(400, "error.400.validation_error"))], (Failed, Some(Unexpected))),
        ] {
            let (harness, _api) = confirm_with(answers, long);
            assert_eq!(phases(&harness), vec![waiting, last]);
            assert!(!harness.state.tokens.is_signed_in());
        }

        // No connection, or a busy server: a quiet note while it keeps polling, gone with the next good answer.
        let answers =
            vec![Err(StapelError::network("the connection failed")), Err(refusal(503, "")), Ok(QrPoll::Pending), Ok(QrPoll::Rejected)];
        let (harness, api) = confirm_with(answers, long);
        assert_eq!(
            phases(&harness),
            vec![waiting, (WaitingForBrowser, Some(Network)), (WaitingForBrowser, Some(Unavailable)), waiting, (Failed, Some(Declined))]
        );
        assert_eq!(api.calls_of("qr_status").len(), 4, "it kept polling");
        let states = logins(&harness);
        assert_eq!(states[1].expires_at_ms, states[0].expires_at_ms, "a note keeps the countdown");
        assert!(states[1].message.as_deref().unwrap_or_default().contains("Still waiting"));

        // Switched off at the server: unavailable, and the method leaves the offer.
        let (harness, _api) = confirm_with(vec![Err(refusal(404, ""))], long);
        assert_eq!(phases(&harness), vec![waiting, (Failed, Some(Unavailable))]);
        assert!(!account::login_methods(&harness.state).contains(&LoginMethod::Browser));
        assert!(
            wait_until(WAIT, || accounts(&harness).last().is_some_and(|a| !a.login_methods.contains(&LoginMethod::Browser))),
            "the window hears of it"
        );

        // The confirmation runs out while it waits: expired, also without the server saying so (300 ms leave room for
        // several polls even on a busy machine).
        let (harness, api) = confirm_with(vec![Ok(QrPoll::Pending)], Duration::from_millis(300));
        assert_eq!(phases(&harness), vec![waiting, (Expired, Some(LinkExpired))]);
        assert!(api.calls_of("qr_status").len() >= 2, "it polled until the deadline");
        assert!(api.calls_of("qr_status").iter().all(|c| c == &format!("qr_status {KEY} {NONCE}")), "every poll carried the device cookie");
    }

    #[test]
    fn scan_url_comes_from_the_baked_base_not_the_server_answer() {
        let production = Url::parse(stapel::DEFAULT_AUTH_BASE).unwrap();
        assert_eq!(stapel::scan_url(&production, KEY).unwrap().as_str(), format!("https://app.ironmemo.com/auth/api/v1/qr/{KEY}/scan/"));

        // The server's answer names another page (a proxy that rewrites the scheme, or worse): the app opens its own.
        let generate = Reply::json_with(
            201,
            json!({ "key": KEY, "type": "login_request", "expires_in": 300, "scan_url": format!("http://evil.example/auth/api/v1/qr/{KEY}/scan/") }),
            vec![format!("Set-Cookie: stapel_qr_{KEY}={NONCE}; HttpOnly; Path=/")],
        );
        let server = ScriptedServer::start(vec![
            ("POST", "qr/generate/", vec![generate]),
            ("POST", &format!("qr/{KEY}/reject/"), vec![Reply::json(200, json!({ "status": "rejected" }))]),
        ]);
        let api: Arc<dyn StapelApi> = Arc::new(StapelClient::with_agent(loopback_agent(), server.base()));
        let harness = Harness::without_engine();
        harness.state.auth.configure(SignInServices { stapel: Some(api), oauth: None });
        let (fake, browser) = host();
        let waiting = start(&harness.state, &browser, LoginMethod::Browser).unwrap();
        assert_eq!(waiting.phase, LoginPhase::WaitingForBrowser);
        let expected = server.base().join(&format!("qr/{KEY}/scan/")).unwrap().to_string();
        assert_eq!(fake.opened(), vec![expected.clone()]);
        assert!(!expected.contains("evil.example"));

        // "Open the browser again" opens the same page; no second confirmation is made.
        assert_eq!(start(&harness.state, &browser, LoginMethod::Browser).unwrap().expires_at_ms, waiting.expires_at_ms);
        assert_eq!(fake.opened(), vec![expected.clone(), expected]);
        assert_eq!(server.requests().iter().filter(|r| r.path.ends_with("/qr/generate/")).count(), 1);
        cancel(&harness.state);
        assert!(wait_until(WAIT, || server.requests().iter().any(|r| r.path == format!("/auth/api/v1/qr/{KEY}/reject/"))));

        // A key the app does not use never makes a page.
        let api = Arc::new(FakeApi::new());
        api.on_generate(vec![ticket("../../evil.example/x", 300)]);
        let harness = harness_with(&api);
        let (fake, host) = host();
        let state = start(&harness.state, &host, LoginMethod::Browser).unwrap();
        assert_eq!((state.phase, state.error), (LoginPhase::Failed, Some(LoginError::Unexpected)));
        assert!(fake.opened().is_empty());
    }

    #[test]
    fn email_code_request_maps_every_answer() {
        use LoginError::{InvalidEmail, Network, RateLimited, RegistrationClosed, TooManyAttempts, Unavailable, Unexpected};
        let api = Arc::new(FakeApi::new());
        api.set_capabilities(Ok(Capabilities {
            qr: true,
            email: true,
            email_code_length: Some(4),
            totp_code_length: Some(6),
            ttl_seconds: Some(900),
            resend_cooldown_seconds: Some(45),
        }));
        let harness = harness_with(&api);
        let long = format!("{}@example.com", "j".repeat(250));
        for typed in ["   ", "jane.example.com", "@example.com", "jane@", "ja ne@example.com", "jane@exa\u{7}mple.com", long.as_str()] {
            let state = request_code(&harness.state, typed).unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::Failed, Some(InvalidEmail)), "{typed}");
        }
        assert!(api.calls_of("email_request").is_empty(), "nothing was sent");
        assert!(logins(&harness).is_empty(), "nothing was published");

        // Sent: the masked address, and the width, lifetime and resend wait of the capabilities.
        api.on_request(vec![Ok(Some(MASKED.into()))]);
        let sent = request_code(&harness.state, "  Jane@Example.com ").unwrap();
        assert_eq!(sent.phase, LoginPhase::CodeSent);
        assert_eq!(sent.email.as_deref(), Some(MASKED));
        assert_eq!(sent.code_length, Some(4));
        assert!(close_to(sent.expires_at_ms, Duration::from_secs(900)), "{sent:?}");
        assert!(close_to(sent.retry_after_ms, Duration::from_secs(45)), "{sent:?}");
        assert_eq!(api.calls_of("email_request"), vec!["email_request Jane@Example.com"], "trimmed, otherwise as typed");
        assert_eq!(logins(&harness).last(), Some(&sent));

        // The same address again asks for another code on the same attempt; a refusal keeps the code that was sent.
        api.on_request(vec![Err(refusal_with(429, KEY_RATE_LIMIT, json!({ "retry_after": 1740, "retry_after_minutes": 29 })))]);
        let limited = request_code(&harness.state, "jane@example.com").unwrap();
        assert_eq!((limited.phase, limited.error), (LoginPhase::CodeSent, Some(RateLimited)));
        assert!(close_to(limited.retry_after_ms, Duration::from_secs(1740)));
        assert_eq!((limited.email.as_deref(), limited.code_length), (Some(MASKED), Some(4)));
        assert!(limited.message.as_deref().unwrap_or_default().contains("29 minutes"), "{limited:?}");
        assert!(phases(&harness).iter().all(|(p, _)| *p != LoginPhase::Cancelled), "a resend does not start over");

        // A fresh request ends with each refusal.
        for (answer, error) in [
            (StapelError::network("the connection failed"), Network),
            (refusal_with(429, KEY_RATE_LIMIT, json!({ "retry_after": 60 })), RateLimited),
            (refusal_with(422, KEY_BLOCKED, json!({ "retry_after": 600 })), TooManyAttempts),
            (refusal(400, "error.400.captcha_required"), Unavailable),
            (refusal(400, "error.400.validation_error"), InvalidEmail),
            (refusal(403, KEY_REGISTRATION_CLOSED), RegistrationClosed),
            (refusal(403, "error.403.forbidden"), Unavailable),
            (refusal(404, ""), Unavailable),
            (refusal(500, "error.500.send_failed"), Unavailable),
            (refusal(503, "error.503.verification_unavailable"), Unavailable),
            (refusal(418, ""), Unexpected),
        ] {
            api.on_request(vec![Err(answer)]);
            let state = request_code(&harness.state, "other@example.com").unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::Failed, Some(error)), "{state:?}");
            assert_eq!(state.retry_after_ms.is_some(), matches!(error, RateLimited | TooManyAttempts), "{state:?}");
        }

        // The server stopped offering the e-mail code.
        api.set_capabilities(Ok(Capabilities { qr: true, email: false, ..Capabilities::default() }));
        assert!(harness.state.auth.refresh_capabilities());
        assert_eq!(request_code(&harness.state, EMAIL).unwrap_err().code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn email_code_verify_maps_every_answer() {
        use LoginError::{
            AccountDisabled, CodeExpired, FinishOnWeb, InvalidCode, Network, RateLimited, RegistrationClosed, TooManyAttempts, Unavailable,
            Unexpected,
        };
        let api = Arc::new(FakeApi::new());
        let (fake, host) = host();
        let idle = harness_with(&api);
        assert_eq!(submit_code(&idle.state, &host, "123456").unwrap_err().code, IpcErrorCode::InvalidState, "no code was requested");

        let harness = code_sent(&api);
        assert_eq!(submit_code(&harness.state, &host, " \t ").unwrap_err().code, IpcErrorCode::InvalidArgument);
        for typed in ["12a456", "123456789", "\u{661}\u{662}\u{663}\u{664}\u{665}\u{666}"] {
            let state = submit_code(&harness.state, &host, typed).unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::CodeSent, Some(InvalidCode)), "checked here first: {typed}");
        }
        assert!(api.calls_of("email_verify").is_empty());

        // Answers that keep the code: the person may try again.
        for (answer, error) in [
            (refusal_with(400, KEY_INVALID_CODE_ATTEMPTS, json!({ "attempts_remaining": 2 })), InvalidCode),
            (refusal(400, KEY_INVALID_CODE), InvalidCode),
            (refusal(400, KEY_CODE_EXPIRED), CodeExpired),
            (refusal(400, "error.400.validation_error"), InvalidCode),
            (refusal_with(423, KEY_ACCOUNT_LOCKED, json!({ "retry_after": 900 })), TooManyAttempts),
            (refusal_with(422, KEY_BLOCKED, json!({ "retry_after": 900 })), TooManyAttempts),
            (refusal_with(429, KEY_RATE_LIMIT, json!({ "retry_after": 60 })), RateLimited),
            (refusal(503, "error.503.verification_unavailable"), Unavailable),
            (StapelError::network("the request timed out"), Network),
        ] {
            api.on_verify(vec![Err(answer)]);
            let state = submit_code(&harness.state, &host, " 123 456 ").unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::CodeSent, Some(error)), "{state:?}");
            assert_eq!((state.email.as_deref(), state.code_length), (Some(MASKED), Some(6)));
        }
        assert!(api.calls_of("email_verify").iter().all(|c| c == &format!("email_verify {EMAIL} 123456")), "{:?}", api.calls());
        let counted = logins(&harness).into_iter().find(|s| s.attempts_remaining.is_some()).expect("the tries left are shown");
        assert_eq!(counted.attempts_remaining, Some(2));
        assert!(counted.message.unwrap_or_default().ends_with("2 attempts left."));
        let locked: Vec<LoginState> = logins(&harness).into_iter().filter(|s| s.error == Some(TooManyAttempts)).collect();
        assert_eq!(locked.len(), 2);
        assert!(locked.iter().all(|s| close_to(s.retry_after_ms, Duration::from_secs(900))), "{locked:?}");

        // Answers that end the attempt.
        for (answer, error) in [
            (Err(refusal(403, KEY_PASSWORD_CHANGE_REQUIRED)), FinishOnWeb),
            (Err(refusal(403, KEY_MFA_ENROLLMENT_REQUIRED)), FinishOnWeb),
            (Ok(Verified::FinishOnWeb), FinishOnWeb),
            (Err(refusal(401, KEY_ACCOUNT_DISABLED)), AccountDisabled),
            (Err(refusal(403, KEY_REGISTRATION_CLOSED)), RegistrationClosed),
            (Err(refusal(418, "")), Unexpected),
        ] {
            let harness = code_sent(&api);
            api.on_verify(vec![answer]);
            let state = submit_code(&harness.state, &host, "123456").unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::Failed, Some(error)));
            assert!(!harness.state.tokens.is_signed_in());
            assert_eq!(submit_code(&harness.state, &host, "123456").unwrap_err().code, IpcErrorCode::InvalidState, "the attempt is over");
        }

        // The right code signs in with a stapel sign-in; the account follows.
        let harness = code_sent(&api);
        let pair = pair_for(EMAIL, false);
        api.on_verify(vec![Ok(Verified::SignedIn { tokens: pair.clone(), credentials_removed: true })]);
        let done = submit_code(&harness.state, &host, "123456").unwrap();
        assert_eq!(done.phase, LoginPhase::Succeeded);
        assert_eq!(harness.state.tokens.load_credential().unwrap(), Some((TokenKind::Stapel, pair.refresh.clone())));
        let account = accounts(&harness).into_iter().last().expect("the account follows");
        assert!(account.signed_in);
        assert_eq!(account.email.as_deref(), Some(EMAIL), "the e-mail of the sign-in itself");
        assert_eq!(fake.shown(), 1, "the main window comes up");
    }

    #[test]
    fn totp_step_signs_in_or_keeps_the_challenge() {
        use LoginError::{AccountDisabled, CodeExpired, FinishOnWeb, InvalidCode, Network, TooManyAttempts, Unavailable, Unexpected};
        let api = Arc::new(FakeApi::new());
        let (_fake, host) = host();
        let harness = code_sent(&api);
        api.on_verify(vec![Ok(Verified::SecondFactor { challenge: "challenge-1".into(), expires_in: Duration::from_secs(300) })]);
        let asked = submit_code(&harness.state, &host, "123456").unwrap();
        assert_eq!(asked.phase, LoginPhase::TwoFactorRequired);
        assert_eq!(asked.code_length, Some(6), "the authenticator width");
        assert!(close_to(asked.expires_at_ms, Duration::from_secs(300)));
        assert_eq!(asked.email.as_deref(), Some(MASKED));
        let published = serde_json::to_string(&logins(&harness)).unwrap();
        assert!(!published.contains("challenge-1"), "the challenge stays in memory");

        for typed in ["12".to_string(), "ab\u{7f}cd".to_string(), "x".repeat(65)] {
            let state = submit_code(&harness.state, &host, &typed).unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::TwoFactorRequired, Some(InvalidCode)), "checked here first: {typed}");
        }
        assert!(api.calls_of("totp_verify").is_empty());

        // Wrong, locked, busy or offline: the challenge stays.
        for (typed, answer, error) in [
            ("123456", refusal(400, KEY_INVALID_CODE), InvalidCode),
            ("12345678", refusal_with(400, KEY_INVALID_CODE_ATTEMPTS, json!({ "attempts_remaining": 1 })), InvalidCode),
            ("abcd-efgh", refusal_with(423, KEY_ACCOUNT_LOCKED, json!({ "retry_after": 300 })), TooManyAttempts),
            ("654321", refusal(500, ""), Unavailable),
            ("654321", StapelError::network("the connection failed"), Network),
            ("654321", refusal(400, "error.400.validation_error"), InvalidCode),
        ] {
            api.on_totp(vec![Err(answer)]);
            let state = submit_code(&harness.state, &host, typed).unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::TwoFactorRequired, Some(error)), "{typed}: {state:?}");
            assert_eq!(state.code_length, Some(6));
        }
        assert_eq!(
            api.calls_of("totp_verify"),
            vec![
                "totp_verify challenge-1 code 123456",
                "totp_verify challenge-1 backup 12345678",
                "totp_verify challenge-1 backup abcd-efgh",
                "totp_verify challenge-1 code 654321",
                "totp_verify challenge-1 code 654321",
                "totp_verify challenge-1 code 654321",
            ],
            "digits of the authenticator width go as a code, anything else as a backup code"
        );
        let last_try = logins(&harness).into_iter().find(|s| s.attempts_remaining == Some(1)).expect("the last try is shown");
        assert_eq!(last_try.message.as_deref(), Some("That code is not right. 1 attempt left."));

        // The right code signs in.
        api.on_totp(vec![Ok(Verified::SignedIn { tokens: pair_for(EMAIL, false), credentials_removed: false })]);
        assert_eq!(submit_code(&harness.state, &host, "123456").unwrap().phase, LoginPhase::Succeeded);
        assert!(harness.state.tokens.is_signed_in());

        // Answers that end it.
        for (answer, error) in [
            (Ok(Verified::FinishOnWeb), FinishOnWeb),
            (Err(refusal(401, KEY_ACCOUNT_DISABLED)), AccountDisabled),
            (Err(refusal(403, KEY_PASSWORD_CHANGE_REQUIRED)), FinishOnWeb),
            (Err(refusal(400, KEY_CODE_REQUIRED)), Unexpected),
            (Err(refusal(418, "")), Unexpected),
        ] {
            let harness = second_factor(&api, Duration::from_secs(300));
            api.on_totp(vec![answer]);
            let state = submit_code(&harness.state, &host, "123456").unwrap();
            assert_eq!((state.phase, state.error), (LoginPhase::Failed, Some(error)));
            assert!(!harness.state.tokens.is_signed_in());
        }

        // A challenge that ran out ends the attempt without asking the server.
        let harness = second_factor(&api, Duration::ZERO);
        let asked_before = api.calls_of("totp_verify").len();
        let state = submit_code(&harness.state, &host, "123456").unwrap();
        assert_eq!((state.phase, state.error), (LoginPhase::Expired, Some(CodeExpired)));
        assert_eq!(api.calls_of("totp_verify").len(), asked_before);

        // One that runs out while the answer is on the way: "wrong code" then means it expired. (A second is ample for
        // the step to reach the server before the end, even on a busy machine.)
        let harness = second_factor(&api, Duration::from_secs(1));
        let gate = api.hold("totp_verify");
        api.on_totp(vec![Err(refusal(400, KEY_INVALID_CODE))]);
        let submitting = {
            let (state, host) = (harness.state.clone(), host.clone());
            std::thread::spawn(move || submit_code(&state, &host, "123456"))
        };
        assert!(gate.wait_entered(WAIT));
        std::thread::sleep(Duration::from_millis(1100));
        gate.open();
        let state = submitting.join().unwrap().unwrap();
        assert_eq!((state.phase, state.error), (LoginPhase::Expired, Some(CodeExpired)));
    }

    #[test]
    fn a_new_sign_in_cancels_the_one_in_progress() {
        use LoginMethod::{Browser, EmailCode};
        use LoginPhase::{Cancelled, CodeSent, WaitingForBrowser};
        let api = Arc::new(FakeApi::new());
        api.on_generate(vec![ticket(KEY, 300), ticket(KEY_2, 300)]);
        api.on_status(vec![Ok(QrPoll::Rejected)]);
        let gate = api.hold("qr_status");
        let harness = harness_with(&api);
        let (fake, host) = host();

        // A browser confirmation waits, its poll on the network; an e-mail code is asked for meanwhile.
        start(&harness.state, &host, Browser).unwrap();
        assert!(gate.wait_entered(WAIT));
        api.on_request(vec![Ok(None)]);
        let sent = request_code(&harness.state, EMAIL).unwrap();
        assert_eq!(sent.phase, CodeSent);
        assert_eq!(sent.email.as_deref(), Some(EMAIL), "no masked address from the server: the one typed");
        assert!(wait_until(WAIT, || api.calls_of("qr_reject") == vec![format!("qr_reject {KEY}")]), "the confirmation is withdrawn");
        // The old poll comes back "declined": its attempt is over, so nothing is published for it.
        gate.open();
        std::thread::sleep(Duration::from_millis(100));
        let seen = |harness: &Harness| logins(harness).iter().map(|s| (s.method, s.phase)).collect::<Vec<_>>();
        assert_eq!(seen(&harness), vec![(Browser, WaitingForBrowser), (Browser, Cancelled), (EmailCode, CodeSent)]);
        let polls = api.calls_of("qr_status").len();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(api.calls_of("qr_status").len(), polls, "its worker stopped");

        // A browser confirmation started now cancels the e-mail code, and a cancel ends that one.
        api.on_status(vec![Ok(QrPoll::Pending)]);
        assert_eq!(start(&harness.state, &host, Browser).unwrap().phase, WaitingForBrowser);
        cancel(&harness.state);
        assert_eq!(seen(&harness)[3..], [(EmailCode, Cancelled), (Browser, WaitingForBrowser), (Browser, Cancelled)]);
        assert!(wait_until(WAIT, || api.calls_of("qr_reject") == vec![format!("qr_reject {KEY}"), format!("qr_reject {KEY_2}")]));
        assert_eq!(submit_code(&harness.state, &host, "123456").unwrap_err().code, IpcErrorCode::InvalidState, "the code went with it");
        cancel(&harness.state);
        assert_eq!(seen(&harness).len(), 6, "cancelling nothing sends nothing");
        assert_eq!(fake.opened().len(), 2);
        assert!(!harness.state.tokens.is_signed_in());
    }

    #[test]
    fn a_pair_that_arrives_after_a_cancel_is_logged_out() {
        let api = Arc::new(FakeApi::new());
        let pair = pair_for(EMAIL, false);
        api.on_generate(vec![ticket(KEY, 300)]);
        api.on_status(vec![Ok(QrPoll::Fulfilled(pair.clone()))]);
        let gate = api.hold("qr_status");
        let harness = harness_with(&api);
        let (_fake, host) = host();
        start(&harness.state, &host, LoginMethod::Browser).unwrap();
        assert!(gate.wait_entered(WAIT));
        cancel(&harness.state);
        assert_eq!(logins(&harness).last().map(|s| s.phase), Some(LoginPhase::Cancelled));
        gate.open();
        assert!(wait_until(WAIT, || api.calls_of("logout") == vec![format!("logout {}", pair.refresh)]), "{:?}", api.calls());
        assert!(!harness.state.tokens.is_signed_in());
        assert_eq!(logins(&harness).last().map(|s| s.phase), Some(LoginPhase::Cancelled), "nothing follows the cancel");
    }

    #[test]
    fn only_offered_methods_start() {
        let api = Arc::new(FakeApi::new());
        let harness = harness_with(&api);
        let (fake, host) = host();
        assert_eq!(start(&harness.state, &host, LoginMethod::EmailCode).unwrap_err().code, IpcErrorCode::InvalidArgument);
        assert_eq!(start(&harness.state, &host, LoginMethod::Oauth).unwrap_err().code, IpcErrorCode::Unsupported, "no OAuth client");

        // `login` starts the browser confirmation while it is offered.
        api.on_generate(vec![ticket(KEY, 300)]);
        api.on_status(vec![Ok(QrPoll::Pending)]);
        legacy_login(&harness.state, &host).unwrap();
        assert_eq!(api.calls_of("qr_generate").len(), 1);
        assert_eq!(fake.opened().len(), 1);
        cancel(&harness.state);

        // A browser that cannot be opened: an error for the window, the confirmation withdrawn, nothing waiting.
        fake.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(start(&harness.state, &host, LoginMethod::Browser).unwrap_err().code, IpcErrorCode::Internal);
        assert!(wait_until(WAIT, || api.calls_of("qr_reject").len() == 2));
        assert!(harness.state.auth.waiting_browser_link(Duration::ZERO).is_none());

        // The server switched the browser confirmation off: neither `start_login` nor `login` offer it.
        api.set_capabilities(Ok(Capabilities { qr: false, email: true, ..Capabilities::default() }));
        assert!(harness.state.auth.refresh_capabilities());
        assert_eq!(start(&harness.state, &host, LoginMethod::Browser).unwrap_err().code, IpcErrorCode::Unsupported);
        assert_eq!(legacy_login(&harness.state, &host).unwrap_err().code, IpcErrorCode::Unsupported);
    }

    #[test]
    fn nothing_is_fetched_before_the_person_starts_a_sign_in() {
        // Local mode (docs/07 section 7): signed out, the app opens no connection on its own. The start-up refresh
        // (`shell.rs`, thread `account-refresh`) asks nothing; the window offers what the build has.
        let api = Arc::new(FakeApi::new());
        let harness = harness_with(&api);
        let snapshot = account::refresh(&harness.state);
        assert!(api.calls().is_empty(), "the start-up refresh reached the sign-in server: {:?}", api.calls());
        assert_eq!(snapshot.login_methods, vec![LoginMethod::Browser, LoginMethod::EmailCode]);

        // The person picks the browser confirmation: the methods on offer are asked for first, once.
        api.set_capabilities(Ok(Capabilities { qr: false, email: true, ..Capabilities::default() }));
        let (_fake, host) = host();
        assert_eq!(start(&harness.state, &host, LoginMethod::Browser).unwrap_err().code, IpcErrorCode::Unsupported);
        assert_eq!(api.calls(), vec!["capabilities".to_string()], "only the methods were asked for");
        assert_eq!(
            accounts(&harness).last().map(|a| a.login_methods.clone()),
            Some(vec![LoginMethod::EmailCode]),
            "the window hears the change"
        );

        // Fresh capabilities are not fetched again by the next attempt.
        assert_eq!(start(&harness.state, &host, LoginMethod::Browser).unwrap_err().code, IpcErrorCode::Unsupported);
        assert_eq!(api.calls_of("capabilities").len(), 1);
    }

    /// Exchanges any code for a fixed OAuth grant.
    struct FakeTokenEndpoint;

    impl crate::auth::http::TokenEndpoint for FakeTokenEndpoint {
        fn exchange_code(&self, code: &str, _verifier: &str) -> Result<TokenGrant, AuthError> {
            if code == "offline" {
                return Err(AuthError::Network("the connection failed".into()));
            }
            Ok(TokenGrant {
                access_token: "oauth-access".into(),
                refresh_token: Some("oauth-refresh".into()),
                expires_in: Duration::from_secs(3600),
            })
        }
        fn refresh(&self, _refresh_token: &str) -> Result<TokenGrant, AuthError> {
            Err(AuthError::Protocol("unused".into()))
        }
    }

    #[test]
    fn the_oauth_fallback_signs_in_through_the_deep_link() {
        let config = OAuthConfig::from_values(
            Some("https://login.example.test/oauth/authorize"),
            Some("https://login.example.test/oauth/token"),
            Some("ironmemo-desktop"),
        )
        .unwrap()
        .unwrap();
        let harness = Harness::without_engine();
        harness.state.auth.configure(SignInServices { stapel: None, oauth: Some(Arc::new(FakeTokenEndpoint)) });
        let (fake, host) = host();
        let callback = |page: &str, code: &str| {
            let state = Url::parse(page).unwrap().query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()).unwrap();
            format!("{}?code={code}&state={state}", crate::auth::REDIRECT_URI)
        };

        // A denied sign-in ends declined.
        let waiting = start_oauth(&harness.state, &host, &config).unwrap();
        assert_eq!((waiting.method, waiting.phase), (LoginMethod::Oauth, LoginPhase::WaitingForBrowser));
        let page = fake.opened().pop().unwrap();
        let state = Url::parse(&page).unwrap().query_pairs().find(|(k, _)| k == "state").map(|(_, v)| v.into_owned()).unwrap();
        handle_deep_link(&harness.state, &host, &format!("{}?error=access_denied&state={state}", crate::auth::REDIRECT_URI));
        assert_eq!(logins(&harness).last().map(|s| (s.phase, s.error)), Some((LoginPhase::Failed, Some(LoginError::Declined))));

        // An exchange that does not reach the server.
        start_oauth(&harness.state, &host, &config).unwrap();
        handle_deep_link(&harness.state, &host, &callback(&fake.opened().pop().unwrap(), "offline"));
        assert_eq!(logins(&harness).last().map(|s| (s.phase, s.error)), Some((LoginPhase::Failed, Some(LoginError::Network))));

        // The callback of the attempt signs in with an OAuth sign-in.
        start_oauth(&harness.state, &host, &config).unwrap();
        handle_deep_link(&harness.state, &host, &callback(&fake.opened().pop().unwrap(), "good-code"));
        assert_eq!(logins(&harness).last().map(|s| s.phase), Some(LoginPhase::Succeeded));
        assert_eq!(harness.state.tokens.load_credential().unwrap(), Some((TokenKind::Oauth, "oauth-refresh".to_string())));
        assert_eq!(fake.shown(), 1);
        assert!(accounts(&harness).iter().any(|a| a.signed_in));
    }

    #[test]
    fn sign_in_secrets_never_reach_the_log() {
        let now = now_s();
        let browser_access = jwt(json!({ "exp": now + 3600, "iat": now, "email": "browser.person@example.com", "is_anonymous": false }));
        let browser_refresh = jwt(json!({ "exp": now + 604_800, "iat": now, "jti": "browser-refresh" }));
        let code_access = jwt(json!({ "exp": now + 3600, "iat": now, "email": EMAIL }));
        let code_refresh = jwt(json!({ "exp": now + 604_800, "iat": now, "jti": "code-refresh" }));
        let renewed_access = jwt(json!({ "exp": now + 3600, "iat": now, "jti": "renewed-access" }));
        let rotated_refresh = jwt(json!({ "exp": now + 604_800, "iat": now, "jti": "rotated-refresh" }));
        let challenge = "challenge-value-that-must-stay-in-memory";
        let (email_code, totp_code, backup_code) = ("482916", "731045", "zx81-kq55");
        let error = |key: &str| json!({ "localizable_error": key, "error": "text for people", "params": {} });
        let server = ScriptedServer::start(vec![
            (
                "GET",
                "capabilities/",
                vec![Reply::json(
                    200,
                    json!({ "login": { "qr": true, "email": true }, "otp": { "email_code_length": 6, "totp_code_length": 6, "ttl_seconds": 600, "resend_cooldown_seconds": 30 } }),
                )],
            ),
            (
                "POST",
                "qr/generate/",
                vec![
                    Reply::json_with(
                        201,
                        json!({ "key": KEY, "type": "login_request", "expires_in": 300, "scan_url": "http://elsewhere.example/" }),
                        vec![format!("Set-Cookie: stapel_qr_{KEY}={NONCE}; HttpOnly; Path=/; SameSite=Lax")],
                    ),
                    Reply::json_with(
                        201,
                        json!({ "key": KEY_2, "type": "login_request", "expires_in": 300 }),
                        vec![format!("Set-Cookie: stapel_qr_{KEY_2}={NONCE}; HttpOnly; Path=/")],
                    ),
                ],
            ),
            (
                "GET",
                &format!("qr/{KEY}/status/"),
                vec![
                    Reply::json(200, json!({ "status": "pending" })),
                    Reply::json(200, json!({ "status": "fulfilled", "access_token": browser_access, "refresh_token": browser_refresh })),
                ],
            ),
            ("GET", &format!("qr/{KEY_2}/status/"), vec![Reply::json(200, json!({ "status": "pending" }))]),
            ("POST", &format!("qr/{KEY_2}/reject/"), vec![Reply::json(200, json!({ "status": "rejected" }))]),
            ("POST", "email/request/", vec![Reply::json(200, json!({ "message": "sent", "target": MASKED }))]),
            (
                "POST",
                "email/verify/",
                vec![Reply::json(200, json!({ "status": "TOTP_REQUIRED", "challenge_token": challenge, "expires_in": 300 }))],
            ),
            (
                "POST",
                "totp/challenge/verify/",
                vec![
                    Reply::json(400, error(KEY_INVALID_CODE)),
                    Reply::json(
                        200,
                        json!({ "status": "LOGGED_IN", "user": { "email": EMAIL }, "tokens": { "access": code_access, "refresh": code_refresh } }),
                    ),
                ],
            ),
            (
                "POST",
                "token/refresh/",
                vec![
                    Reply::json(200, json!({ "access": renewed_access, "refresh": rotated_refresh })),
                    Reply::json(401, error(KEY_REFRESH_INVALID)),
                ],
            ),
            ("POST", "logout/", vec![Reply::json(200, json!({ "message": "Successfully logged out" }))]),
        ]);
        let api: Arc<dyn StapelApi> = Arc::new(StapelClient::with_agent(loopback_agent(), server.base()));
        let harness = Harness::without_engine();
        harness.state.auth.configure(SignInServices { stapel: Some(api.clone()), oauth: None });
        harness.state.auth.set_poll_interval(Duration::from_millis(5));
        let (fake, host) = host();
        let posted = |tail: &str| server.requests().iter().filter(|r| r.path.ends_with(tail)).count();

        let ((), log) = capture_logs(|| {
            // The browser confirmation from start to finish, then a sign-out that ends it at the server too.
            start(&harness.state, &host, LoginMethod::Browser).unwrap();
            reach(&harness, LoginPhase::Succeeded);
            assert_eq!(posted("/capabilities/"), 1, "the methods are asked for once, when the sign-in starts");
            // The account refresh after the sign-in (thread `account-refresh`) reports before the sign-out.
            assert!(
                wait_until(WAIT, || accounts(&harness).iter().filter(|a| a.signed_in).count() >= 2),
                "the account refresh after the sign-in"
            );
            crate::commands::sign_out(&harness.state).unwrap();
            assert!(wait_until(WAIT, || posted("/logout/") == 1));
            // Another confirmation, withdrawn.
            start(&harness.state, &host, LoginMethod::Browser).unwrap();
            cancel(&harness.state);
            assert!(wait_until(WAIT, || posted("/reject/") == 1));
            // The e-mail code with the second factor: a wrong backup code, then the authenticator code.
            assert_eq!(request_code(&harness.state, EMAIL).unwrap().phase, LoginPhase::CodeSent);
            assert_eq!(submit_code(&harness.state, &host, email_code).unwrap().phase, LoginPhase::TwoFactorRequired);
            assert_eq!(submit_code(&harness.state, &host, backup_code).unwrap().error, Some(LoginError::InvalidCode));
            assert_eq!(submit_code(&harness.state, &host, totp_code).unwrap().phase, LoginPhase::Succeeded);
            // Renewals: one rotates, the next one is refused.
            let routes: Arc<dyn crate::auth::token_store::Refresher> = Arc::new(RefreshRoutes { stapel: Some(api.clone()), oauth: None });
            let store = TokenStore::new(Box::new(MemoryBackend::default()), Some(routes.clone()));
            store.save_credential(TokenKind::Stapel, &code_refresh).unwrap();
            assert_eq!(store.access_token().unwrap(), Some(renewed_access.clone()));
            let refused = TokenStore::new(Box::new(MemoryBackend::default()), Some(routes));
            refused.save_credential(TokenKind::Stapel, &rotated_refresh).unwrap();
            assert_eq!(refused.access_token().unwrap(), None);
            // Let the background work of the second sign-in finish its logging.
            assert!(wait_until(WAIT, || accounts(&harness).iter().filter(|a| a.signed_in).count() >= 4));
            std::thread::sleep(Duration::from_millis(100));
        });

        let page = server.base().join(&format!("qr/{KEY}/scan/")).unwrap().to_string();
        for secret in [
            KEY,
            KEY_2,
            NONCE,
            page.as_str(),
            browser_access.as_str(),
            browser_refresh.as_str(),
            code_access.as_str(),
            code_refresh.as_str(),
            renewed_access.as_str(),
            rotated_refresh.as_str(),
            challenge,
            email_code,
            totp_code,
            backup_code,
            EMAIL,
            MASKED,
            "browser.person@example.com",
            "stapel_qr_",
            "for_current_account",
            "challenge_token",
            "backup_code",
            "refresh_token",
        ] {
            assert!(!log.contains(secret), "the log holds {secret:?}:\n{log}");
        }
        // The log is not empty: phases, error keys and statuses are there.
        assert!(log.matches("sign-in phase changed").count() >= 8, "{log}");
        for expected in [
            "phase=WaitingForBrowser",
            "phase=TwoFactorRequired",
            "phase=Succeeded",
            "signed in",
            KEY_INVALID_CODE,
            "error.401.refresh_invalid",
        ] {
            assert!(log.contains(expected), "the log lacks {expected:?}:\n{log}");
        }
        assert_eq!(fake.opened(), vec![page.clone(), server.base().join(&format!("qr/{KEY_2}/scan/")).unwrap().to_string()]);
    }
}

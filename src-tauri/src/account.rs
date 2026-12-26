//! Account snapshot for the UI (`Account`, never containing credentials) and its cache of API numbers.

use audio_pipeline::ipc::{Account, LoginMethod};
use audio_pipeline::{Entitlement, TokenProvider};

use crate::state::AppState;
use crate::util::{lock, now_ms};

/// Numbers last fetched from the IronMemo API.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountCache {
    /// Account e-mail.
    pub email: Option<String>,
    /// Plan and credits.
    pub entitlement: Option<Entitlement>,
    /// When they were fetched (Unix ms).
    pub checked_at_ms: Option<i64>,
}

/// Compose the snapshot; credits are shown only while signed in, the "session expired" notice only while signed
/// out (revision 2, question 30).
pub fn build(signed_in: bool, local_mode: bool, login_methods: Vec<LoginMethod>, session_expired: bool, cache: &AccountCache) -> Account {
    let entitlement = if signed_in { cache.entitlement.clone().unwrap_or_default() } else { Entitlement::default() };
    Account {
        signed_in,
        local_mode,
        login_available: !login_methods.is_empty(),
        login_methods,
        session_expired: session_expired && !signed_in,
        email: if signed_in { cache.email.clone() } else { None },
        plan: entitlement.plan,
        credits_balance: entitlement.credits_balance,
        free_cap_seconds: entitlement.free_cap_seconds,
        credits_per_minute: entitlement.credits_per_minute,
        checked_at_ms: if signed_in { cache.checked_at_ms } else { None },
    }
}

/// Current snapshot without network access.
pub fn snapshot(state: &AppState) -> Account {
    let signed_in = state.tokens.is_signed_in();
    let local_mode = state.settings.get().local_mode;
    let cache = lock(&state.account).clone();
    build(signed_in, local_mode, login_methods(state), state.tokens.session_expired(), &cache)
}

/// Sign-in methods the window may offer now, in display order (founder answer 13): the browser confirmation and the
/// e-mail code when the sign-in server offers them, the OAuth fallback only when its client is configured and the
/// browser confirmation is not offered ([`crate::auth::login::offered_methods`]). No network access.
pub fn login_methods(state: &AppState) -> Vec<LoginMethod> {
    state.auth.login_methods(state.oauth.is_some())
}

/// Remember fresh entitlement numbers.
pub fn store_entitlement(state: &AppState, entitlement: Entitlement) {
    let mut cache = lock(&state.account);
    cache.entitlement = Some(entitlement);
    cache.checked_at_ms = Some(now_ms());
}

/// Fetch profile and entitlement when signed in and the API is linked, then return the snapshot. Failures keep what
/// was known. The sign-in server's capabilities are not fetched here: while nobody is signed in the app opens no
/// connection until the person starts a sign-in (local mode, docs/07 section 7); a sign-in fetches them first
/// (`auth::signin::known_capabilities`).
pub fn refresh(state: &AppState) -> Account {
    if state.tokens.is_signed_in() {
        if let Some(api) = state.services().ok().and_then(|s| s.account.clone()) {
            match api.profile() {
                Ok(profile) => lock(&state.account).email = profile.email,
                Err(err) => tracing::warn!(error = %err, "account profile could not be fetched"),
            }
            match api.entitlement() {
                Ok(entitlement) => store_entitlement(state, entitlement),
                Err(err) => tracing::warn!(error = %err, "credits could not be fetched"),
            }
        }
    }
    snapshot(state)
}

/// Forget cached numbers (logout).
pub fn clear(state: &AppState) {
    *lock(&state.account) = AccountCache::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credits_are_hidden_while_signed_out() {
        let cache = AccountCache {
            email: Some("user@example.com".into()),
            entitlement: Some(Entitlement { plan: Some("Pro".into()), credits_balance: Some(1240.0), ..Default::default() }),
            checked_at_ms: Some(1),
        };
        let signed_in = build(true, false, vec![LoginMethod::Oauth], false, &cache);
        assert_eq!(signed_in.credits_balance, Some(1240.0));
        assert_eq!(signed_in.email.as_deref(), Some("user@example.com"));
        let signed_out = build(false, true, Vec::new(), false, &cache);
        assert!(!signed_out.signed_in && signed_out.local_mode && !signed_out.login_available);
        assert_eq!(signed_out.credits_balance, None);
        assert_eq!(signed_out.email, None);
        assert_eq!(signed_out.checked_at_ms, None);
        assert!(signed_in.login_available && signed_in.login_methods == vec![LoginMethod::Oauth]);
        assert!(!signed_out.session_expired);
        assert!(build(false, false, Vec::new(), true, &cache).session_expired, "signed out after a refused refresh");
        assert!(!build(true, false, Vec::new(), true, &cache).session_expired, "never shown while signed in");
    }
}

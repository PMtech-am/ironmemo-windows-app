//! Credits check before and during a recording (PROTOCOL.md section 1.2).
//!
//! Before the start, [`precheck`] judges the last known numbers (fetched at startup, sign-in and during
//! recordings) without network access; when they are low the recording starts with `WarningCode::LowCredits`
//! raised. Then, when the user is signed in and the API is linked, a background thread reads `entitlement()`
//! right after the start and every 5 minutes, refreshes the account pill and raises (or clears) the warning.
//! Credits never block or delay a recording: only processing costs credits, and the local file is always kept.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audio_pipeline::ipc::{AppEvent, Phase, Warning, WarningCode};
use audio_pipeline::{AccountApi, Entitlement};

use crate::state::AppState;
use crate::util::lock;

/// Warn when the balance covers less than this many more minutes after the audio recorded so far.
pub const LOW_CREDITS_MINUTES: f64 = 30.0;
/// Warn when the recording so far needs this share of the balance (docs/05 section 3.2: 80 %).
pub const CONSUMED_WARNING_SHARE: f64 = 0.8;
/// Interval of the check during a recording.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(300);
/// English fallback of the warning.
pub const LOW_CREDITS_MESSAGE: &str = "Credits may not cover processing of this recording";

/// `true` when the credits will probably not cover processing the recording.
pub fn credits_low(entitlement: &Entitlement, recorded_minutes: f64) -> bool {
    if entitlement.can_record == Some(false) {
        return true;
    }
    let Some(balance) = entitlement.credits_balance.filter(|b| b.is_finite()) else {
        return false;
    };
    if balance <= 0.0 {
        return true;
    }
    let Some(per_minute) = entitlement.credits_per_minute.filter(|c| c.is_finite() && *c > 0.0) else {
        return false;
    };
    let needed = recorded_minutes.max(0.0) * per_minute;
    let minutes_left = (balance - needed) / per_minute;
    minutes_left < LOW_CREDITS_MINUTES || needed >= CONSUMED_WARNING_SHARE * balance
}

/// Pre-check before a start: the last known numbers say the credits will probably not cover processing.
pub fn precheck(state: &AppState) -> bool {
    if !state.tokens.is_signed_in() {
        return false;
    }
    let cached = lock(&state.account).entitlement.clone();
    cached.is_some_and(|entitlement| credits_low(&entitlement, 0.0))
}

fn low_credits_warning(at_ms: u64, active: bool) -> AppEvent {
    AppEvent::Warning(Warning { code: WarningCode::LowCredits, message: LOW_CREDITS_MESSAGE.to_string(), at_ms, active })
}

/// The background check of the running recording.
#[derive(Default)]
pub struct CreditsWatch {
    stop: Mutex<Option<mpsc::Sender<()>>>,
}

impl CreditsWatch {
    /// Start checking for the recording that just started (no-op when signed out or without the API);
    /// `low_at_start` is the result of [`precheck`], raised at once.
    pub fn start(&self, state: Arc<AppState>, low_at_start: bool) {
        self.stop();
        if low_at_start {
            state.events.emit(low_credits_warning(0, true));
        }
        let Some(api) = state.services().ok().and_then(|s| s.account.clone()) else {
            return;
        };
        if !state.tokens.is_signed_in() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        *lock(&self.stop) = Some(tx);
        let spawned = std::thread::Builder::new()
            .name("credits-check".to_string())
            .spawn(move || watch(&state, api.as_ref(), &rx, low_at_start));
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "credits check thread could not start");
        }
    }

    /// Stop the check (dropping the sender wakes the thread).
    pub fn stop(&self) {
        lock(&self.stop).take();
    }
}

fn watch(state: &AppState, api: &dyn AccountApi, stop: &mpsc::Receiver<()>, warned_at_start: bool) {
    let mut warned = warned_at_start;
    loop {
        let status = crate::recording::status(state);
        if status.phase == Phase::Idle {
            break;
        }
        match api.entitlement() {
            Ok(entitlement) => {
                crate::account::store_entitlement(state, entitlement.clone());
                state.events.emit(AppEvent::Account(crate::account::snapshot(state)));
                let low = credits_low(&entitlement, status.elapsed_ms as f64 / 60_000.0);
                if low != warned {
                    warned = low;
                    state.events.emit(low_credits_warning(status.elapsed_ms, low));
                }
            }
            Err(err) => tracing::warn!(error = %err, "credits check failed"),
        }
        match stop.recv_timeout(CHECK_INTERVAL) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(balance: Option<f64>, per_minute: Option<f64>, can_record: Option<bool>) -> Entitlement {
        Entitlement { credits_balance: balance, credits_per_minute: per_minute, can_record, ..Default::default() }
    }

    #[test]
    fn low_credit_thresholds() {
        assert!(!credits_low(&ent(Some(1240.0), Some(1.0), None), 0.0), "20 h of credits");
        assert!(credits_low(&ent(Some(20.0), Some(1.0), None), 0.0), "under 30 minutes left");
        assert!(credits_low(&ent(Some(100.0), Some(1.0), None), 75.0), "the recording needs 75 % and leaves 25 min");
        assert!(credits_low(&ent(Some(1000.0), Some(1.0), None), 800.0), "80 % of the balance consumed");
        assert!(credits_low(&ent(Some(0.0), None, None), 0.0));
        assert!(credits_low(&ent(None, None, Some(false)), 0.0));
        assert!(!credits_low(&ent(None, Some(1.0), Some(true)), 600.0), "unknown balance: no warning");
        assert!(!credits_low(&ent(Some(50.0), None, None), 0.0), "unknown price: no warning");
    }

    #[test]
    fn precheck_uses_the_last_known_numbers_only_while_signed_in() {
        let harness = crate::test_support::Harness::with_engine();
        let state = &harness.state;
        lock(&state.account).entitlement = Some(ent(Some(5.0), Some(1.0), None));
        assert!(!precheck(state), "signed out: no credits check");
        state.tokens.save_refresh_token("refresh-value").unwrap();
        assert!(precheck(state), "5 minutes of credits left");
        lock(&state.account).entitlement = Some(ent(Some(1240.0), Some(1.0), None));
        assert!(!precheck(state));
        lock(&state.account).entitlement = None;
        assert!(!precheck(state), "nothing known yet: the check after the start decides");
    }
}

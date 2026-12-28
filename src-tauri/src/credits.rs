//! Credits check before and during a recording (PROTOCOL.md section 1.2).
//!
//! Before the start, [`precheck`] judges the last known numbers (fetched at startup, sign-in and during
//! recordings) without network access; when they are low, or the balance or the price is unknown (D138), the
//! recording starts with `WarningCode::LowCredits` raised. Then, when the user is signed in and the API is linked, a background thread reads `entitlement()`
//! right after the start and every 5 minutes, refreshes the account pill and raises (or clears) the warning.
//! Credits never block or delay a recording: only processing costs credits, and the local file is always kept.
//!
//! Each check belongs to one recording (D107): an answer that arrives after that recording ended, or after the next one
//! started, still refreshes the account pill but raises or clears no warning.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use audio_pipeline::ipc::{AppEvent, Phase, RecorderStatus, Warning, WarningCode};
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

/// How long a recording the server's `can_record: true` vouches for: the entitlement answer quotes one hour
/// (`QUOTE_SECONDS` in audio-pipeline's `impls/ironmemo.rs`).
pub const VOUCHED_MINUTES: f64 = 60.0;

/// `true` when the credits will probably not cover processing the recording.
///
/// Fails closed (D138, review W-R8 / issue #8): without the balance or the price the minutes left cannot be worked
/// out and the upload may end in a 402, so the warning is raised unless the server itself says the account may record
/// and upload (`can_record: true`) and the recording is still within the hour that answer quoted.
pub fn credits_low(entitlement: &Entitlement, recorded_minutes: f64) -> bool {
    if entitlement.can_record == Some(false) {
        return true;
    }
    let balance = entitlement.credits_balance.filter(|b| b.is_finite());
    if balance.is_some_and(|b| b <= 0.0) {
        return true;
    }
    let per_minute = entitlement.credits_per_minute.filter(|c| c.is_finite() && *c > 0.0);
    let (Some(balance), Some(per_minute)) = (balance, per_minute) else {
        let vouched = entitlement.can_record == Some(true) && recorded_minutes <= VOUCHED_MINUTES;
        return !vouched;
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
    /// Start checking for the recording `recording_id` that just started (no-op when signed out or without the API);
    /// `low_at_start` is the result of [`precheck`], raised at once.
    pub fn start(&self, state: Arc<AppState>, recording_id: &str, low_at_start: bool) {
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
        let id = recording_id.to_string();
        let spawned = std::thread::Builder::new()
            .name("credits-check".to_string())
            .spawn(move || watch(&state, api.as_ref(), &rx, &id, low_at_start, CHECK_INTERVAL));
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "credits check thread could not start");
        }
    }

    /// Stop the check (dropping the sender wakes the thread).
    pub fn stop(&self) {
        lock(&self.stop).take();
    }
}

/// The recorder reports recording `id` as running: starting, recording or paused. One being sealed (a stop that waits
/// for the disk can take 20 s, D118), one that ended, or the next one, does not count.
fn reports(status: &RecorderStatus, id: &str) -> bool {
    matches!(status.phase, Phase::Starting | Phase::Recording | Phase::Paused) && status.recording_id.as_deref() == Some(id)
}

/// The check of recording `id` still stands (D107): its stop channel is open (Stop, quit and the next start close it)
/// and the recorder still reports that recording (one the engine ended by itself closes no channel).
fn still_current(state: &AppState, stop: &mpsc::Receiver<()>, id: &str) -> bool {
    matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) && reports(&crate::recording::status(state), id)
}

/// The check of recording `recording_id`, every `interval` until it ends.
fn watch(state: &AppState, api: &dyn AccountApi, stop: &mpsc::Receiver<()>, recording_id: &str, warned_at_start: bool, interval: Duration) {
    let mut warned = warned_at_start;
    loop {
        let status = crate::recording::status(state);
        if !reports(&status, recording_id) {
            break;
        }
        match api.entitlement() {
            Ok(entitlement) => {
                crate::account::store_entitlement(state, entitlement.clone());
                state.events.emit(AppEvent::Account(crate::account::snapshot(state)));
                let low = credits_low(&entitlement, status.elapsed_ms as f64 / 60_000.0);
                // The answer may arrive after the recording ended or the next one started: a stale clear must not hide
                // the next recording's warning, and a stale raise must not show in it.
                if low != warned && still_current(state, stop, recording_id) {
                    warned = low;
                    state.events.emit(low_credits_warning(status.elapsed_ms, low));
                }
            }
            Err(err) => tracing::warn!(error = %err, "credits check failed"),
        }
        match stop.recv_timeout(interval) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{start_request, wait_until, Gate, Harness};
    use audio_pipeline::AccountProfile;

    fn ent(balance: Option<f64>, per_minute: Option<f64>, can_record: Option<bool>) -> Entitlement {
        Entitlement { credits_balance: balance, credits_per_minute: per_minute, can_record, ..Default::default() }
    }

    /// Answers 5 minutes of credits (low) once the test opens its gate.
    struct GatedAccount {
        gate: Arc<Gate>,
    }

    impl AccountApi for GatedAccount {
        fn entitlement(&self) -> audio_pipeline::Result<Entitlement> {
            self.gate.wait();
            Ok(ent(Some(5.0), Some(1.0), None))
        }

        fn profile(&self) -> audio_pipeline::Result<AccountProfile> {
            Ok(AccountProfile::default())
        }
    }

    fn gated() -> (Harness, Arc<Gate>, Arc<GatedAccount>) {
        let gate = Arc::new(Gate::default());
        let api = Arc::new(GatedAccount { gate: gate.clone() });
        let harness = Harness::with_account(api.clone());
        harness.state.tokens.save_refresh_token("refresh-value").unwrap();
        (harness, gate, api)
    }

    fn low_credit_warnings(harness: &Harness) -> Vec<bool> {
        harness
            .events()
            .iter()
            .filter_map(|e| match e {
                AppEvent::Warning(w) if w.code == WarningCode::LowCredits => Some(w.active),
                _ => None,
            })
            .collect()
    }

    fn answered(harness: &Harness) -> bool {
        harness.events().iter().any(|e| matches!(e, AppEvent::Account(_)))
    }

    #[test]
    fn a_late_answer_raises_nothing_after_the_recording_stopped() {
        let (harness, gate, _api) = gated();
        let info = crate::recording::start(&harness.state, &start_request()).unwrap();
        harness.state.credits.start(harness.state.clone(), &info.id, false);
        assert!(gate.wait_entered(Duration::from_secs(5)), "the check asked the server");
        crate::recording::stop(&harness.state).unwrap();
        gate.open();
        assert!(wait_until(Duration::from_secs(5), || answered(&harness)), "the answer still refreshes the account pill");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(low_credit_warnings(&harness), Vec::<bool>::new());
    }

    #[test]
    fn a_check_whose_recording_was_stopped_raises_nothing_while_the_engine_still_reports_it() {
        let (harness, gate, api) = gated();
        let info = crate::recording::start(&harness.state, &start_request()).unwrap();
        let (tx, rx) = mpsc::channel();
        let state: &AppState = &harness.state;
        let id = info.id.clone();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || watch(state, api.as_ref(), &rx, &id, false, Duration::from_millis(20)));
            assert!(gate.wait_entered(Duration::from_secs(5)));
            // Stop closed the channel; the engine (still sealing) reports the recording a moment longer.
            drop(tx);
            gate.open();
            worker.join().expect("check thread");
        });
        assert!(answered(&harness));
        assert_eq!(low_credit_warnings(&harness), Vec::<bool>::new());
    }

    #[test]
    fn a_check_answered_while_the_engine_seals_the_recording_raises_nothing() {
        let (harness, gate, api) = gated();
        let info = crate::recording::start(&harness.state, &start_request()).unwrap();
        let stop_gate = harness.hold_stop();
        let (tx, rx) = mpsc::channel();
        let state: &AppState = &harness.state;
        let id = info.id.clone();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || watch(state, api.as_ref(), &rx, &id, false, Duration::from_millis(20)));
            assert!(gate.wait_entered(Duration::from_secs(5)), "the check asked the server");
            let stopping = scope.spawn(|| crate::recording::stop(state));
            assert!(stop_gate.wait_entered(Duration::from_secs(5)), "the stop reached the engine");
            // The engine pushes the sealing status (its Reporter emits every change); Stop has not returned, so the
            // check's channel is still open.
            let mut sealing = crate::recording::status(state);
            sealing.phase = Phase::Stopping;
            state.events.emit(AppEvent::Status(sealing));
            gate.open();
            worker.join().expect("check thread");
            stop_gate.open();
            stopping.join().expect("stop thread").expect("stopped");
        });
        drop(tx);
        assert!(answered(&harness), "the answer still refreshes the account pill");
        assert_eq!(low_credit_warnings(&harness), Vec::<bool>::new());
    }

    #[test]
    fn a_check_of_a_recording_that_ended_by_itself_raises_nothing_in_the_next_one() {
        let (harness, gate, api) = gated();
        let first = crate::recording::start(&harness.state, &start_request()).unwrap();
        let (tx, rx) = mpsc::channel();
        let state: &AppState = &harness.state;
        let id = first.id.clone();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || watch(state, api.as_ref(), &rx, &id, false, Duration::from_millis(20)));
            assert!(gate.wait_entered(Duration::from_secs(5)));
            // The engine ended the first recording (duration cap) and the next one started; no channel was closed.
            {
                let services = state.services().expect("fake engine");
                let mut recorder = lock(&services.recorder);
                recorder.stop().expect("ended");
                recorder.start(&start_request()).expect("next");
            }
            gate.open();
            worker.join().expect("check thread");
        });
        drop(tx);
        assert!(answered(&harness));
        assert_ne!(crate::recording::status(&harness.state).recording_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(low_credit_warnings(&harness), Vec::<bool>::new());
    }

    #[test]
    fn the_check_warns_its_own_running_recording() {
        let (harness, gate, api) = gated();
        gate.open();
        let info = crate::recording::start(&harness.state, &start_request()).unwrap();
        let (tx, rx) = mpsc::channel();
        let state: &AppState = &harness.state;
        let id = info.id.clone();
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || watch(state, api.as_ref(), &rx, &id, false, Duration::from_millis(20)));
            assert!(wait_until(Duration::from_secs(5), || !low_credit_warnings(&harness).is_empty()), "the warning is raised");
            drop(tx);
            worker.join().expect("check thread");
        });
        assert_eq!(low_credit_warnings(&harness), vec![true], "raised once");
    }

    #[test]
    fn low_credit_thresholds() {
        assert!(!credits_low(&ent(Some(1240.0), Some(1.0), None), 0.0), "20 h of credits");
        assert!(credits_low(&ent(Some(20.0), Some(1.0), None), 0.0), "under 30 minutes left");
        assert!(credits_low(&ent(Some(100.0), Some(1.0), None), 75.0), "the recording needs 75 % and leaves 25 min");
        assert!(credits_low(&ent(Some(1000.0), Some(1.0), None), 800.0), "80 % of the balance consumed");
        assert!(credits_low(&ent(Some(0.0), None, None), 0.0));
        assert!(credits_low(&ent(None, None, Some(false)), 0.0));
        assert!(credits_low(&ent(Some(0.0), Some(1.0), Some(true)), 0.0), "an empty wallet is low whatever else is said");
    }

    #[test]
    fn unknown_numbers_fail_closed_unless_the_server_vouches_for_the_quoted_hour() {
        // D138 (issue #8): an unknown price or balance used to read as "enough" and let a 402 surprise the upload.
        assert!(credits_low(&ent(Some(50.0), None, None), 0.0), "unknown price");
        assert!(credits_low(&ent(Some(5_000.0), Some(f64::NAN), None), 0.0), "an unreadable price is an unknown one");
        assert!(credits_low(&ent(Some(5_000.0), Some(-1.0), None), 0.0), "a negative price is an unknown one");
        assert!(credits_low(&ent(None, Some(1.0), None), 0.0), "unknown balance");
        assert!(credits_low(&ent(Some(f64::INFINITY), Some(1.0), None), 0.0), "an unreadable balance is an unknown one");
        assert!(credits_low(&ent(None, None, None), 0.0), "nothing known");
        // The server's own `can_record: true` covers the hour its answer quoted, and no longer.
        assert!(!credits_low(&ent(Some(50.0), None, Some(true)), 0.0));
        assert!(!credits_low(&ent(None, Some(1.0), Some(true)), VOUCHED_MINUTES));
        assert!(credits_low(&ent(None, Some(1.0), Some(true)), VOUCHED_MINUTES + 1.0));
        assert!(credits_low(&ent(Some(50.0), None, Some(true)), 600.0));
        // Known numbers decide as before, whatever `can_record` says (short of false).
        assert!(!credits_low(&ent(Some(1240.0), Some(1.0), Some(true)), 0.0));
        assert!(credits_low(&ent(Some(20.0), Some(1.0), Some(true)), 0.0));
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
        lock(&state.account).entitlement = Some(ent(Some(1240.0), None, None));
        assert!(precheck(state), "a known balance without a price: the start warns (D138)");
        lock(&state.account).entitlement = None;
        assert!(!precheck(state), "nothing known yet: the check after the start decides");
    }
}

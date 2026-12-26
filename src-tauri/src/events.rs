//! `TauriEventSink`: the app's [`EventSink`]. Every [`AppEvent`] goes to the windows on the single channel
//! `app-event`, except the ones [`main_window_only`] keeps from the indicator; status, warnings and upload progress
//! also go to the tray thread. `emit` never blocks: Tauri queues the script evaluation and the tray channel is
//! unbounded.
//!
//! The deep-link plugin broadcasts its own `deep-link://new-url` event (the callback URL with `code` and `state`) to
//! every window; scoping that needs the frozen capabilities (`core:event:allow-listen` is not scoped there). The code
//! is single-use and worthless without the PKCE verifier, which stays in Rust.
//!
//! [`RememberingSink`] wraps the app's sink and notes in an [`EventMemory`] what passes: the last status (answered by
//! `get_status` while an engine call holds the recorder, D118) and the active upload warnings (merged into that answer,
//! so a window opened after the uploader raised them still shows them, D91).

use std::sync::{Arc, Mutex};

use audio_pipeline::ipc::{AppEvent, RecorderStatus, Warning, WarningCode, EVENT_APP};
use audio_pipeline::EventSink;
use tauri::{AppHandle, Emitter};

use crate::main_window::MAIN_WINDOW;
use crate::tray_state::{tray_relevant, ReactorHandle};
use crate::util::lock;

/// Warnings of the upload queue, kept for windows that open later (D91): the uploader raises each once and clears it
/// once, and the window learns of them only from those events.
pub const UPLOAD_WARNINGS: [WarningCode; 2] = [WarningCode::Offline, WarningCode::UploadFailed];

/// What the shell remembers of the events it delivered.
#[derive(Default)]
pub struct EventMemory {
    status: Mutex<Option<RecorderStatus>>,
    upload_warnings: Mutex<Vec<Warning>>,
}

impl EventMemory {
    /// Note an event on its way to the windows and the tray.
    pub fn observe(&self, event: &AppEvent) {
        match event {
            AppEvent::Status(status) => *lock(&self.status) = Some(status.clone()),
            AppEvent::Warning(warning) if UPLOAD_WARNINGS.contains(&warning.code) => {
                let mut active = lock(&self.upload_warnings);
                active.retain(|w| w.code != warning.code);
                if warning.active {
                    active.push(warning.clone());
                }
            }
            _ => {}
        }
    }

    /// The status pushed last (by the engine on every change, by the shell after each command).
    pub fn last_status(&self) -> Option<RecorderStatus> {
        lock(&self.status).clone()
    }

    /// The upload warnings active now.
    pub fn upload_warnings(&self) -> Vec<Warning> {
        lock(&self.upload_warnings).clone()
    }

    /// `status` plus the active upload warnings it does not carry (the snapshot a window reads, D91).
    pub fn with_upload_warnings(&self, mut status: RecorderStatus) -> RecorderStatus {
        for warning in self.upload_warnings() {
            if !status.warnings.iter().any(|w| w.code == warning.code) {
                status.warnings.push(warning);
            }
        }
        status
    }
}

/// An [`EventSink`] that notes every event in an [`EventMemory`] before passing it on.
pub struct RememberingSink {
    memory: Arc<EventMemory>,
    inner: Arc<dyn EventSink>,
}

impl RememberingSink {
    /// Note events in `memory`, deliver them through `inner`.
    pub fn new(memory: Arc<EventMemory>, inner: Arc<dyn EventSink>) -> Self {
        Self { memory, inner }
    }
}

impl EventSink for RememberingSink {
    fn emit(&self, event: AppEvent) {
        self.memory.observe(&event);
        self.inner.emit(event);
    }
}

/// Events only the main window receives: levels (the indicator draws no meters), the account and the sign-in
/// progress, which carry the e-mail address the indicator has no use for (S11 / D100; revision 2, question 13).
pub fn main_window_only(event: &AppEvent) -> bool {
    matches!(event, AppEvent::Levels(_) | AppEvent::Account(_) | AppEvent::Login(_))
}

/// Delivers engine and shell events to the UI and the tray.
pub struct TauriEventSink {
    app: AppHandle,
    reactor: ReactorHandle,
}

impl TauriEventSink {
    /// Sink for `app`, forwarding tray-relevant events to `reactor`.
    pub fn new(app: AppHandle, reactor: ReactorHandle) -> Self {
        Self { app, reactor }
    }
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: AppEvent) {
        let delivered =
            if main_window_only(&event) { self.app.emit_to(MAIN_WINDOW, EVENT_APP, &event) } else { self.app.emit(EVENT_APP, &event) };
        if let Err(err) = delivered {
            tracing::debug!(error = %err, "event not delivered to the windows");
        }
        if tray_relevant(&event) {
            self.reactor.event(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{build, AccountCache};
    use audio_pipeline::ipc::{Levels, LoginMethod, LoginPhase, LoginState, View};

    #[test]
    fn the_account_and_the_levels_reach_only_the_main_window() {
        let cache = AccountCache { email: Some("jane@example.com".into()), ..AccountCache::default() };
        let account = build(true, false, vec![LoginMethod::Oauth], false, &cache);
        assert_eq!(account.email.as_deref(), Some("jane@example.com"));
        assert!(main_window_only(&AppEvent::Account(account)), "the e-mail address never reaches the indicator");
        let login = LoginState {
            method: LoginMethod::EmailCode,
            phase: LoginPhase::CodeSent,
            expires_at_ms: Some(1),
            email: Some("jane@example.com".into()),
            retry_after_ms: None,
            message: None,
        };
        assert!(main_window_only(&AppEvent::Login(login)), "nor does the sign-in progress, which carries it too");
        let levels = Levels { me_rms_db: -20.0, me_peak_db: -10.0, them_rms_db: -30.0, them_peak_db: -12.0 };
        assert!(main_window_only(&AppEvent::Levels(levels)));
        assert!(!main_window_only(&AppEvent::Status(crate::state::idle_status(240))), "the indicator draws the status");
        assert!(!main_window_only(&AppEvent::RecordingsChanged));
        assert!(!main_window_only(&AppEvent::Navigate(View::Home)));
    }

    fn warning(code: WarningCode, active: bool) -> AppEvent {
        AppEvent::Warning(Warning { code, message: format!("{code:?}"), at_ms: 0, active })
    }

    #[test]
    fn the_memory_keeps_the_last_status_and_the_active_upload_warnings() {
        let collected = Arc::new(crate::test_support::CollectingSink::default());
        let memory = Arc::new(EventMemory::default());
        let sink = RememberingSink::new(memory.clone(), collected.clone());
        assert_eq!(memory.last_status(), None);

        let mut recording = crate::state::idle_status(240);
        recording.phase = audio_pipeline::ipc::Phase::Recording;
        sink.emit(AppEvent::Status(recording.clone()));
        sink.emit(warning(WarningCode::Offline, true));
        sink.emit(warning(WarningCode::UploadFailed, true));
        sink.emit(warning(WarningCode::LowCredits, true));
        sink.emit(warning(WarningCode::Offline, false));
        assert_eq!(collected.events().len(), 5, "every event is passed on");
        assert_eq!(memory.last_status(), Some(recording));
        let kept: Vec<WarningCode> = memory.upload_warnings().iter().map(|w| w.code).collect();
        assert_eq!(kept, vec![WarningCode::UploadFailed], "only the upload warnings, only while active");

        let idle = memory.with_upload_warnings(crate::state::idle_status(240));
        assert_eq!(idle.warnings.iter().map(|w| (w.code, w.active)).collect::<Vec<_>>(), vec![(WarningCode::UploadFailed, true)]);
        let twice = memory.with_upload_warnings(idle);
        assert_eq!(twice.warnings.len(), 1, "a warning the status carries is not added again");
    }
}

//! `TauriEventSink`: the app's [`EventSink`]. Every [`AppEvent`] goes to the windows on the single channel
//! `app-event` (levels only to the main window: the indicator does not draw meters); status, warnings and
//! upload progress also go to the tray thread. `emit` never blocks: Tauri queues the script evaluation and the
//! tray channel is unbounded.

use audio_pipeline::ipc::{AppEvent, EVENT_APP};
use audio_pipeline::EventSink;
use tauri::{AppHandle, Emitter};

use crate::main_window::MAIN_WINDOW;
use crate::tray_state::{tray_relevant, ReactorHandle};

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
        let delivered = match &event {
            AppEvent::Levels(_) => self.app.emit_to(MAIN_WINDOW, EVENT_APP, &event),
            _ => self.app.emit(EVENT_APP, &event),
        };
        if let Err(err) = delivered {
            tracing::debug!(error = %err, "event not delivered to the windows");
        }
        if tray_relevant(&event) {
            self.reactor.event(event);
        }
    }
}

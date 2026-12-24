//! Global hotkeys from `Settings.hotkeys` (docs/05 section 8): start/stop, bookmark, pause/resume.
//!
//! A hotkey another application already owns is skipped with a warning at startup, never a crash; changing
//! hotkeys in the settings is all-or-nothing (on failure the previous set is restored and the update is
//! refused). Start/stop while idle opens the record tab instead of starting: consent has to be confirmed
//! there first. Handlers run on the main thread, so the work is moved to a blocking worker.

use std::collections::HashMap;
use std::sync::Arc;

use audio_pipeline::ipc::{Hotkeys, Phase, View};
use tauri::{AppHandle, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutEvent, ShortcutState};

use crate::settings::parse_hotkey;
use crate::state::{AppState, HotkeyAction};
use crate::util::lock;

fn bindings(hotkeys: &Hotkeys) -> [(&str, HotkeyAction); 3] {
    [
        (hotkeys.start_stop.as_str(), HotkeyAction::StartStop),
        (hotkeys.bookmark.as_str(), HotkeyAction::Bookmark),
        (hotkeys.pause_resume.as_str(), HotkeyAction::PauseResume),
    ]
}

/// Register what can be registered; returns one message per hotkey that failed.
pub fn register_lenient(app: &AppHandle, state: &AppState, hotkeys: &Hotkeys) -> Vec<String> {
    let manager = app.global_shortcut();
    if let Err(err) = manager.unregister_all() {
        tracing::debug!(error = %err, "previous hotkeys could not be released");
    }
    let mut map = HashMap::new();
    let mut problems = Vec::new();
    for (accelerator, action) in bindings(hotkeys) {
        match parse_hotkey(accelerator) {
            Ok(Some(shortcut)) => match manager.register(shortcut) {
                Ok(()) => {
                    map.insert(shortcut.id(), action);
                }
                Err(err) => problems.push(format!("{accelerator}: {err}")),
            },
            Ok(None) => {}
            Err(problem) => problems.push(problem),
        }
    }
    *lock(&state.hotkeys) = map;
    problems
}

/// Register exactly `hotkeys` or nothing: on failure every hotkey is released and the message returned.
pub fn register_strict(app: &AppHandle, state: &AppState, hotkeys: &Hotkeys) -> Result<(), String> {
    let manager = app.global_shortcut();
    if let Err(err) = manager.unregister_all() {
        tracing::debug!(error = %err, "previous hotkeys could not be released");
    }
    let mut map = HashMap::new();
    for (accelerator, action) in bindings(hotkeys) {
        let Some(shortcut) = parse_hotkey(accelerator)? else {
            continue;
        };
        if let Err(err) = manager.register(shortcut) {
            if let Err(release) = manager.unregister_all() {
                tracing::debug!(error = %release, "hotkeys could not be released after a failure");
            }
            lock(&state.hotkeys).clear();
            return Err(format!("hotkey \"{accelerator}\" is taken by another application ({err})"));
        }
        map.insert(shortcut.id(), action);
    }
    *lock(&state.hotkeys) = map;
    Ok(())
}

/// Plugin handler (main thread): run the action of a pressed hotkey on a worker.
pub fn on_shortcut(app: &AppHandle, shortcut: &Shortcut, event: ShortcutEvent) {
    if event.state != ShortcutState::Pressed {
        return;
    }
    let id = shortcut.id();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(state) = app.try_state::<Arc<AppState>>().map(|s| s.inner().clone()) else {
            return;
        };
        let action = lock(&state.hotkeys).get(&id).copied();
        if let Some(action) = action {
            run_action(&app, &state, action);
        }
    });
}

fn run_action(app: &AppHandle, state: &AppState, action: HotkeyAction) {
    let phase = crate::recording::status(state).phase;
    let result = match (action, phase) {
        (HotkeyAction::StartStop, Phase::Idle) => crate::main_window::show(app, state, Some(View::Home)),
        (HotkeyAction::StartStop, Phase::Recording | Phase::Paused) => crate::recording::stop(state).map(drop),
        (HotkeyAction::PauseResume, Phase::Recording | Phase::Paused) => crate::recording::toggle_pause(state).map(drop),
        (HotkeyAction::Bookmark, Phase::Recording | Phase::Paused) => crate::recording::bookmark(state, None).map(drop),
        _ => Ok(()),
    };
    if let Err(err) = result {
        tracing::warn!(error = %err, action = ?action, "hotkey action failed");
    }
}

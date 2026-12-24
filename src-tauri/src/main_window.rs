//! The main window (360x520, docs/05 section 3): created on demand from its `tauri.conf.json` entry
//! (`create: false`), placed at the bottom-right corner of the primary work area (next to the tray). Its close
//! button destroys the webview to free memory while the app keeps running in the tray (see
//! `RunEvent::ExitRequested` in `shell.rs`). A new window learns its first screen from an initialization
//! script (`window.__IRONMEMO_INITIAL_VIEW__`); an existing one gets `AppEvent::Navigate`.
//!
//! Windows are never built on the main thread (Tauri deadlocks there on Windows): commands call this from
//! blocking workers, tray and hotkey handlers dispatch to a worker first.

use audio_pipeline::ipc::{AppEvent, IpcError, View, EVENT_APP};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WebviewWindowBuilder};

use crate::error::{internal, runtime};
use crate::state::AppState;

/// Label of the main window (capability `default`).
pub const MAIN_WINDOW: &str = "main";
/// Gap between the window and the work-area edges (physical pixels).
const EDGE_MARGIN: i32 = 12;
/// WebView2 switches for every window of the app (decision D21). An explicit value replaces wry's default
/// `--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection`, so it repeats those three features in the one
/// `--disable-features` list Chromium honours, and turns off the runtime's own background traffic: the component
/// updater (measured: `edge.microsoft.com:443` within 150 s of an idle start) and configuration fetches, domain
/// reliability reports and hyperlink pings. The UI is local (bundled assets on Tauri's own protocol, CSP
/// `connect-src` IPC only) and needs none of them. Windows sharing one WebView2 data folder must pass identical
/// switches, so the indicator uses this constant too. Measured by `tests-e2e/measure-network.ps1` (docs/07).
pub const WEBVIEW2_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
     --disable-background-networking --disable-component-update --disable-domain-reliability --no-pings";

/// Show (or create) the main window, optionally on a given screen.
pub fn show(app: &AppHandle, state: &AppState, view: Option<View>) -> Result<(), IpcError> {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        if let Err(err) = window.unminimize() {
            tracing::debug!(error = %err, "main window could not be restored");
        }
        window.show().map_err(|e| runtime("the main window could not be shown", &e))?;
        if let Err(err) = window.set_focus() {
            tracing::debug!(error = %err, "main window could not take focus");
        }
        if let Some(view) = view {
            app.emit_to(MAIN_WINDOW, EVENT_APP, AppEvent::Navigate(view))
                .map_err(|e| runtime("the main window could not switch screens", &e))?;
        }
        return Ok(());
    }
    let initial = view.unwrap_or(if state.settings.get().onboarding_completed { View::Home } else { View::Onboarding });
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN_WINDOW)
        .cloned()
        .ok_or_else(|| internal("the main window configuration is missing"))?;
    let view_json = serde_json::to_string(&initial).map_err(|e| internal(e.to_string()))?;
    let window = WebviewWindowBuilder::from_config(app, &config)
        .map_err(|e| runtime("the main window could not be prepared", &e))?
        .additional_browser_args(WEBVIEW2_BROWSER_ARGS)
        .initialization_script(format!("window.__IRONMEMO_INITIAL_VIEW__ = {view_json};"))
        .build()
        .map_err(|e| runtime("the main window could not be created", &e))?;
    place_bottom_right(app, &window);
    window.show().map_err(|e| runtime("the main window could not be shown", &e))?;
    if let Err(err) = window.set_focus() {
        tracing::debug!(error = %err, "main window could not take focus");
    }
    Ok(())
}

/// Hide the main window (it stays alive; the close button destroys it instead).
pub fn hide(app: &AppHandle) -> Result<(), IpcError> {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        window.hide().map_err(|e| runtime("the main window could not be hidden", &e))?;
    }
    Ok(())
}

fn place_bottom_right(app: &AppHandle, window: &WebviewWindow) {
    let (Ok(Some(monitor)), Ok(size)) = (app.primary_monitor(), window.outer_size()) else {
        return;
    };
    let area = monitor.work_area();
    let x = area.position.x + area.size.width as i32 - size.width as i32 - EDGE_MARGIN;
    let y = area.position.y + area.size.height as i32 - size.height as i32 - EDGE_MARGIN;
    if let Err(err) = window.set_position(PhysicalPosition::new(x.max(area.position.x), y.max(area.position.y))) {
        tracing::debug!(error = %err, "main window could not be placed");
    }
}

#[cfg(test)]
mod tests {
    use super::WEBVIEW2_BROWSER_ARGS;

    #[test]
    fn webview2_switches_keep_the_wry_defaults_and_stop_background_traffic() {
        let switches: Vec<&str> = WEBVIEW2_BROWSER_ARGS.split_whitespace().collect();
        let lists: Vec<&str> = switches.iter().filter_map(|s| s.strip_prefix("--disable-features=")).collect();
        assert_eq!(lists.len(), 1, "Chromium honours only the last --disable-features list: keep one");
        for feature in ["msWebOOUI", "msPdfOOUI", "msSmartScreenProtection"] {
            assert!(lists[0].split(',').any(|f| f == feature), "{feature} must stay disabled (wry default)");
        }
        for switch in ["--disable-background-networking", "--disable-component-update", "--disable-domain-reliability", "--no-pings"] {
            assert!(switches.contains(&switch), "{switch} is missing");
        }
        assert_eq!(WEBVIEW2_BROWSER_ARGS.split(' ').count(), switches.len(), "single spaces between switches");
    }
}

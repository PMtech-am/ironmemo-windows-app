//! The main window (360x520, docs/05 section 3): created on demand from its `tauri.conf.json` entry
//! (`create: false`), placed at the bottom-right corner of the primary work area (next to the tray). Its close
//! button destroys the webview to free memory while the app keeps running in the tray (see
//! `RunEvent::ExitRequested` in `shell.rs`). A new window learns its first screen from an initialization
//! script (`window.__IRONMEMO_INITIAL_VIEW__`); an existing one gets `AppEvent::Navigate`.
//!
//! Windows are never built on the main thread (Tauri deadlocks there on Windows): commands call this from
//! blocking workers, tray and hotkey handlers dispatch to a worker first.

use audio_pipeline::ipc::{AppEvent, IpcError, View, EVENT_APP};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Url, WebviewWindow, WebviewWindowBuilder};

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

/// Navigation guard of every window (S11 / D100): a window may show only the app's own pages, so a script can never
/// turn the frameless, trusted window into a remote page without an address bar. Allowed: the app origin
/// (`http://tauri.localhost` as Tauri serves it on Windows, `https://tauri.localhost` with the HTTPS scheme,
/// `tauri://localhost` elsewhere) and, in development builds only, the dev server origin (`dev_url`).
pub fn navigation_allowed(url: &Url, dev_url: Option<&Url>) -> bool {
    let plain = url.username().is_empty() && url.password().is_none() && url.port().is_none();
    let app_origin = match url.scheme() {
        "http" | "https" => plain && url.host_str() == Some("tauri.localhost"),
        "tauri" => plain && url.host_str() == Some("localhost"),
        _ => false,
    };
    app_origin || dev_url.is_some_and(|dev| dev.origin() == url.origin() && url.username().is_empty() && url.password().is_none())
}

/// The dev server URL (`build.devUrl`), only in development builds (`cfg(dev)`: the `tauri` crate built without
/// `custom-protocol`).
pub fn dev_url(app: &AppHandle) -> Option<Url> {
    #[cfg(dev)]
    {
        app.config().build.dev_url.clone()
    }
    #[cfg(not(dev))]
    {
        let _ = app;
        None
    }
}

/// The [`navigation_allowed`] handler for a window builder; a refused navigation is logged without its path or query.
pub fn navigation_guard(app: &AppHandle) -> impl Fn(&Url) -> bool + Send + 'static {
    let dev = dev_url(app);
    move |url: &Url| {
        let allowed = navigation_allowed(url, dev.as_ref());
        if !allowed {
            tracing::warn!(
                scheme = url.scheme(),
                host = url.host_str().unwrap_or(""),
                "a window tried to leave the app; navigation refused"
            );
        }
        allowed
    }
}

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
    let initial = view.unwrap_or(if state.settings.snapshot().onboarding_completed { View::Home } else { View::Onboarding });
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
        .on_navigation(navigation_guard(app))
        .build()
        .map_err(|e| runtime("the main window could not be created", &e))?;
    fit_to_work_area(app, &window);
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

/// Inner height (physical pixels) that lets a window of `outer` × `inner` height fit a work area of
/// `area` height with `margin` above and below; `None` when it fits already. The content area scrolls, so
/// a shorter window keeps every control reachable.
fn fitted_inner_height(outer: u32, inner: u32, area: u32, margin: u32) -> Option<u32> {
    let room = area.saturating_sub(2 * margin);
    if outer <= room {
        return None;
    }
    let chrome = outer.saturating_sub(inner);
    Some(room.saturating_sub(chrome).max(inner / 2))
}

/// A small screen with large scaling (1280×720 at 125 %, a tablet) would cut off the fixed 360×520 window
/// at the bottom: it is made shorter to fit the work area of the primary monitor.
fn fit_to_work_area(app: &AppHandle, window: &WebviewWindow) {
    let (Ok(Some(monitor)), Ok(outer), Ok(inner)) = (app.primary_monitor(), window.outer_size(), window.inner_size()) else {
        return;
    };
    let margin = EDGE_MARGIN.unsigned_abs();
    if let Some(height) = fitted_inner_height(outer.height, inner.height, monitor.work_area().size.height, margin) {
        tracing::info!(height, "main window shortened to fit the screen");
        if let Err(err) = window.set_size(PhysicalSize::new(inner.width, height)) {
            tracing::debug!(error = %err, "main window could not be resized to fit");
        }
    }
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
    use super::{fitted_inner_height, navigation_allowed, Url, WEBVIEW2_BROWSER_ARGS};

    #[test]
    fn windows_may_only_show_the_app_pages() {
        let url = |s: &str| Url::parse(s).unwrap();
        for app in
            ["http://tauri.localhost/", "http://tauri.localhost/index.html", "https://tauri.localhost/indicator.html", "tauri://localhost/"]
        {
            assert!(navigation_allowed(&url(app), None), "{app}");
        }
        for away in [
            "https://phish.example/login",
            "http://tauri.localhost.evil.example/",
            "http://evil.tauri.localhost/",
            "http://tauri.localhost:8080/",
            "http://user@tauri.localhost/",
            "http://localhost:5173/",
            "http://127.0.0.1/",
            "file:///C:/Users/Jane/x.html",
            "data:text/html,hi",
            "javascript:alert(1)",
            "about:blank",
            "tauri://evil/",
        ] {
            assert!(!navigation_allowed(&url(away), None), "{away}");
        }
        // The dev server only when a development build passes its URL.
        let dev = url("http://localhost:5173");
        assert!(navigation_allowed(&url("http://localhost:5173/index.html"), Some(&dev)));
        assert!(!navigation_allowed(&url("http://localhost:5174/"), Some(&dev)));
        assert!(!navigation_allowed(&url("https://localhost:5173/"), Some(&dev)));
        assert!(!navigation_allowed(&url("https://phish.example/"), Some(&dev)));
    }

    #[test]
    fn the_window_is_shortened_only_when_the_screen_is_too_small() {
        // 100 %: 520 + 32 px of frame on a 1032 px work area fits.
        assert_eq!(fitted_inner_height(552, 520, 1_032, 12), None);
        // 1280x720 at 125 %: 650 + 40 px of frame on a 660 px work area -> 660 - 24 - 40.
        assert_eq!(fitted_inner_height(690, 650, 660, 12), Some(596));
        // Never below half of the designed height.
        assert_eq!(fitted_inner_height(690, 650, 200, 12), Some(325));
    }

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

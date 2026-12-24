//! Floating recording indicator (docs/05 section 4): a 180x36 pill, always on top, no frame, no taskbar
//! button, not focusable (clicking it never steals focus from the call), created when a recording starts and
//! destroyed when it ends. It cannot be hidden (part of informing participants); it can shrink to a 24 px dot.
//!
//! The page (`indicator.html`, capability `indicator`) has no window permissions beyond dragging, so the dot
//! mode is signalled through the document title (`IronMemo indicator dot` / `IronMemo indicator`) and resized
//! here, anchored at the right edge. Moves are tracked from `WindowEvent::Moved` and the last full-size
//! position is saved to `Settings.indicator_position` when the indicator closes. The default position is the
//! top-right corner of the primary monitor's work area.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use audio_pipeline::ipc::{IndicatorPosition, IpcError};
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

use crate::error::runtime;
use crate::state::AppState;
use crate::util::lock;

/// Window label (capability `indicator`).
pub const INDICATOR_WINDOW: &str = "indicator";
/// Full size in logical pixels.
pub const FULL_SIZE: (f64, f64) = (180.0, 36.0);
/// Dot size in logical pixels.
pub const DOT_SIZE: (f64, f64) = (24.0, 24.0);
/// Document title of the full pill.
pub const FULL_TITLE: &str = "IronMemo indicator";
/// Document title of the dot.
pub const DOT_TITLE: &str = "IronMemo indicator dot";
/// Default gap to the work-area corner (logical pixels).
const EDGE_MARGIN: f64 = 16.0;

/// Open the indicator (no-op when it is already open).
pub fn open(app: &AppHandle, state: &Arc<AppState>) -> Result<(), IpcError> {
    if let Some(window) = app.get_webview_window(INDICATOR_WINDOW) {
        return window.show().map_err(|e| runtime("the indicator could not be shown", &e));
    }
    state.indicator.dot.store(false, Ordering::SeqCst);
    let title_state = state.clone();
    // The page may not read settings (capability `indicator`), so it gets the UI language from the shell.
    let lang = match crate::i18n::resolve(state.settings.get().language) {
        crate::i18n::Lang::Ru => "ru",
        crate::i18n::Lang::En => "en",
    };
    let window = WebviewWindowBuilder::new(app, INDICATOR_WINDOW, WebviewUrl::App("indicator.html".into()))
        .additional_browser_args(crate::main_window::WEBVIEW2_BROWSER_ARGS)
        .initialization_script(format!("window.__IRONMEMO_LANG__ = '{lang}';"))
        .title(FULL_TITLE)
        .inner_size(FULL_SIZE.0, FULL_SIZE.1)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .closable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .focusable(false)
        .visible(false)
        .on_document_title_changed(move |window, title| on_title_changed(&window, &title, &title_state))
        .build()
        .map_err(|e| runtime("the indicator could not be created", &e))?;

    let saved = (*lock(&state.indicator.position)).or(state.settings.get().indicator_position);
    let position = saved.filter(|p| on_some_monitor(app, *p)).or_else(|| default_position(app));
    if let Some(p) = position {
        if let Err(err) = window.set_position(PhysicalPosition::new(p.x, p.y)) {
            tracing::debug!(error = %err, "indicator could not be placed");
        }
        *lock(&state.indicator.position) = Some(p);
    }
    let move_state = state.clone();
    let move_app = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::Moved(pos) = event {
            remember_position(&move_app, &move_state, *pos);
        }
    });
    window.show().map_err(|e| runtime("the indicator could not be shown", &e))
}

/// Close the indicator and save its position.
pub fn close(app: &AppHandle, state: &AppState) {
    let Some(window) = app.get_webview_window(INDICATOR_WINDOW) else {
        return;
    };
    persist_position(state);
    if let Err(err) = window.destroy() {
        tracing::warn!(error = %err, "indicator could not be closed");
    }
}

/// Save the last position if it changed.
pub fn persist_position(state: &AppState) {
    let Some(position) = *lock(&state.indicator.position) else {
        return;
    };
    if state.settings.get().indicator_position == Some(position) {
        return;
    }
    if let Err(err) = state.settings.update(|s| s.indicator_position = Some(position)) {
        tracing::warn!(error = %err, "indicator position could not be saved");
    }
}

fn physical_width(window: &WebviewWindow, logical: f64) -> i32 {
    let scale = window.scale_factor().unwrap_or(1.0);
    (logical * scale).round() as i32
}

/// Track the full-size top-left corner (in dot mode it is derived from the dot's right edge).
fn remember_position(app: &AppHandle, state: &AppState, pos: PhysicalPosition<i32>) {
    let mut x = pos.x;
    if state.indicator.dot.load(Ordering::SeqCst) {
        if let Some(window) = app.get_webview_window(INDICATOR_WINDOW) {
            if let Ok(size) = window.outer_size() {
                x = pos.x + size.width as i32 - physical_width(&window, FULL_SIZE.0);
            }
        }
    }
    *lock(&state.indicator.position) = Some(IndicatorPosition { x, y: pos.y });
}

fn on_title_changed(window: &WebviewWindow, title: &str, state: &AppState) {
    let dot = match title {
        DOT_TITLE => true,
        FULL_TITLE => false,
        _ => return,
    };
    if state.indicator.dot.swap(dot, Ordering::SeqCst) == dot {
        return;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    let (w, h) = if dot { DOT_SIZE } else { FULL_SIZE };
    let right = pos.x + size.width as i32;
    if let Err(err) = window.set_size(LogicalSize::new(w, h)) {
        tracing::debug!(error = %err, "indicator could not be resized");
        return;
    }
    if let Err(err) = window.set_position(PhysicalPosition::new(right - physical_width(window, w), pos.y)) {
        tracing::debug!(error = %err, "indicator could not be moved after resizing");
    }
}

fn on_some_monitor(app: &AppHandle, p: IndicatorPosition) -> bool {
    let Ok(monitors) = app.available_monitors() else {
        return false;
    };
    monitors.iter().any(|m| {
        let (pos, size) = (m.position(), m.size());
        let (x, y) = (p.x + 8, p.y + 8);
        x >= pos.x && y >= pos.y && x < pos.x + size.width as i32 && y < pos.y + size.height as i32
    })
}

fn default_position(app: &AppHandle) -> Option<IndicatorPosition> {
    let monitor = app.primary_monitor().ok().flatten()?;
    let area = monitor.work_area();
    let scale = monitor.scale_factor();
    let width = (FULL_SIZE.0 * scale).round() as i32;
    let margin = (EDGE_MARGIN * scale).round() as i32;
    Some(IndicatorPosition {
        x: area.position.x + area.size.width as i32 - width - margin,
        y: area.position.y + margin,
    })
}

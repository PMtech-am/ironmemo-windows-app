//! Floating recording indicator (docs/05 section 4): a 180x36 pill, always on top, no frame, no taskbar
//! button, not focusable (clicking it never steals focus from the call), created when a recording starts and
//! destroyed when it ends. It cannot be hidden (part of informing participants); it can shrink to a 24 px dot.
//!
//! The page (`indicator.html`, capability `indicator`) has no window permissions beyond dragging, so the dot
//! mode is signalled through the document title (`IronMemo indicator dot` / `IronMemo indicator`) and resized
//! here, anchored at the right edge. Moves are tracked from `WindowEvent::Moved` and the last full-size
//! position is saved to `Settings.indicator_position` when the indicator closes. The default position is the
//! top-right corner of the primary monitor's work area.
//!
//! The whole indicator always stays inside the work area of its nearest monitor (S4 / D99, [`clamp_to_work_area`]):
//! when it opens (whatever position settings.json holds), after every move, after the dot/full resize, and when
//! Windows reports a scale or resolution change (`ScaleFactorChanged`). Tauri 2.13 has no display-change event; when
//! a monitor is removed Windows moves its windows itself, and that move is clamped like any other.

use std::sync::atomic::{AtomicBool, Ordering};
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

/// A window or a monitor work area in physical pixels (virtual-screen coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    /// Left.
    pub x: i32,
    /// Top.
    pub y: i32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl ScreenRect {
    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    /// Area shared with `other`.
    fn overlap(&self, other: &ScreenRect) -> i64 {
        let w = (self.right().min(other.right()) - i64::from(self.x.max(other.x))).max(0);
        let h = (self.bottom().min(other.bottom()) - i64::from(self.y.max(other.y))).max(0);
        w.saturating_mul(h)
    }

    /// Squared gap to `other` (0 when they touch or overlap; saturates for absurd coordinates).
    fn gap(&self, other: &ScreenRect) -> i64 {
        let dx = (i64::from(other.x) - self.right()).max(i64::from(self.x) - other.right()).max(0);
        let dy = (i64::from(other.y) - self.bottom()).max(i64::from(self.y) - other.bottom()).max(0);
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }
}

/// Top-left corner that puts the whole of `window` inside one of `work_areas` (S4 / D99): the work area the window
/// overlaps most, or the nearest one when it overlaps none (its monitor was disconnected, or it sits under the
/// taskbar). A window larger than the area is aligned with its top-left corner. `None` without a usable work area.
pub fn clamp_to_work_area(window: ScreenRect, work_areas: &[ScreenRect]) -> Option<IndicatorPosition> {
    let usable = || work_areas.iter().filter(|a| a.width > 0 && a.height > 0);
    let area = match usable().max_by_key(|a| a.overlap(&window)) {
        Some(best) if best.overlap(&window) > 0 => best,
        _ => usable().min_by_key(|a| a.gap(&window))?,
    };
    let clamp = |start: i32, size: u32, from: i32, span: u32| {
        let last = i64::from(from) + i64::from(span) - i64::from(size);
        let value = i64::from(start).min(last).max(i64::from(from));
        i32::try_from(value).unwrap_or(from)
    };
    Some(IndicatorPosition { x: clamp(window.x, window.width, area.x, area.width), y: clamp(window.y, window.height, area.y, area.height) })
}

/// Work areas of every monitor (empty when they cannot be read).
fn work_areas(app: &AppHandle) -> Vec<ScreenRect> {
    app.available_monitors()
        .map(|monitors| {
            monitors
                .iter()
                .map(|m| {
                    let area = m.work_area();
                    ScreenRect { x: area.position.x, y: area.position.y, width: area.size.width, height: area.size.height }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Set while [`keep_on_screen`] moves the window: the `Moved` event of its own move needs no second pass.
static KEEPING_ON_SCREEN: AtomicBool = AtomicBool::new(false);

/// Move the indicator back inside its work area if any part of it left.
fn keep_on_screen(app: &AppHandle, window: &WebviewWindow) {
    if KEEPING_ON_SCREEN.load(Ordering::SeqCst) {
        return;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    let rect = ScreenRect { x: pos.x, y: pos.y, width: size.width, height: size.height };
    let Some(p) = clamp_to_work_area(rect, &work_areas(app)) else {
        return;
    };
    if (p.x, p.y) != (pos.x, pos.y) {
        KEEPING_ON_SCREEN.store(true, Ordering::SeqCst);
        if let Err(err) = window.set_position(PhysicalPosition::new(p.x, p.y)) {
            tracing::debug!(error = %err, "indicator could not be moved back on screen");
        }
        KEEPING_ON_SCREEN.store(false, Ordering::SeqCst);
    }
}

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
        .on_navigation(crate::main_window::navigation_guard(app))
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
    let wanted = saved.or_else(|| default_position(app));
    // The whole pill goes inside a work area, whatever settings.json holds (D99).
    let position = match (wanted, window.outer_size()) {
        (Some(p), Ok(size)) => {
            clamp_to_work_area(ScreenRect { x: p.x, y: p.y, width: size.width, height: size.height }, &work_areas(app)).or(Some(p))
        }
        (wanted, _) => wanted,
    };
    if let Some(p) = position {
        if let Err(err) = window.set_position(PhysicalPosition::new(p.x, p.y)) {
            tracing::debug!(error = %err, "indicator could not be placed");
        }
        *lock(&state.indicator.position) = Some(p);
    }
    let move_state = state.clone();
    let move_app = app.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(pos) => {
            remember_position(&move_app, &move_state, *pos);
            if let Some(window) = move_app.get_webview_window(INDICATOR_WINDOW) {
                keep_on_screen(&move_app, &window);
            }
        }
        WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
            if let Some(window) = move_app.get_webview_window(INDICATOR_WINDOW) {
                keep_on_screen(&move_app, &window);
            }
        }
        _ => {}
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
    // Growing back from the dot at the left edge of a monitor would push the pill off it.
    keep_on_screen(window.app_handle(), window);
}

fn default_position(app: &AppHandle) -> Option<IndicatorPosition> {
    let monitor = app.primary_monitor().ok().flatten()?;
    let area = monitor.work_area();
    let scale = monitor.scale_factor();
    let width = (FULL_SIZE.0 * scale).round() as i32;
    let margin = (EDGE_MARGIN * scale).round() as i32;
    Some(IndicatorPosition { x: area.position.x + area.size.width as i32 - width - margin, y: area.position.y + margin })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pill(x: i32, y: i32) -> ScreenRect {
        ScreenRect { x, y, width: 180, height: 36 }
    }

    fn area(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
        ScreenRect { x, y, width, height }
    }

    fn at(x: i32, y: i32) -> Option<IndicatorPosition> {
        Some(IndicatorPosition { x, y })
    }

    #[test]
    fn the_whole_indicator_stays_inside_the_work_area() {
        // 1920x1080 primary monitor with a 40 px taskbar at the bottom.
        let primary = [area(0, 0, 1920, 1040)];
        assert_eq!(clamp_to_work_area(pill(100, 100), &primary), at(100, 100), "inside: unchanged");
        // Overflow at the right and the bottom: the review's `R - 9, B - 9` corner.
        assert_eq!(clamp_to_work_area(pill(1911, 1071), &primary), at(1740, 1004));
        // Under the taskbar band: on the monitor, below its work area.
        assert_eq!(clamp_to_work_area(pill(800, 1050), &primary), at(800, 1004));
        // Above and left of the screen.
        assert_eq!(clamp_to_work_area(pill(-50, -20), &primary), at(0, 0));
        // Taskbar on the left: the work area starts at x = 48.
        assert_eq!(clamp_to_work_area(pill(10, 10), &[area(48, 0, 1872, 1080)]), at(48, 10));
    }

    #[test]
    fn negative_coordinates_and_a_disconnected_monitor() {
        // A monitor on the left of the primary one has negative coordinates.
        let both = [area(0, 0, 1920, 1040), area(-1920, 0, 1920, 1080)];
        assert_eq!(clamp_to_work_area(pill(-500, 300), &both), at(-500, 300), "fully on the left monitor");
        // Across the seam: kept on the monitor it overlaps most.
        assert_eq!(clamp_to_work_area(pill(-120, 300), &both), at(-180, 300));
        assert_eq!(clamp_to_work_area(pill(-60, 300), &both), at(0, 300));
        // The left monitor was disconnected: a position saved on it lands on the nearest monitor left.
        let primary = [area(0, 0, 1920, 1040)];
        assert_eq!(clamp_to_work_area(pill(-1500, 300), &primary), at(0, 300));
        // Absurd values from a hand-edited settings.json neither overflow nor escape.
        assert_eq!(clamp_to_work_area(pill(i32::MAX - 10, i32::MIN + 10), &primary), at(1740, 0));
    }

    #[test]
    fn without_a_usable_monitor_nothing_is_clamped() {
        assert_eq!(clamp_to_work_area(pill(5, 5), &[]), None);
        assert_eq!(clamp_to_work_area(pill(5, 5), &[area(0, 0, 0, 0)]), None);
        // A pill wider than a tiny work area is aligned with its top-left corner.
        assert_eq!(clamp_to_work_area(pill(500, 500), &[area(0, 0, 100, 20)]), at(0, 0));
    }
}

//! Tray icon, menu and tooltip (docs/05 section 2) plus the thread that keeps them, and the floating
//! indicator, in step with the recorder.
//!
//! The thread ("tray-reactor") folds status, warning and upload events into a [`TrayTracker`]; on a change
//! it swaps icon, menu and tooltip, emits `AppEvent::Tray`, and opens or closes the indicator when a
//! recording starts or ends. While recording it animates the red dot (8 frames per 1.2 s) unless Windows
//! animations are off. Menus per state follow docs/05; deviations: Offline and Error also offer Open/Quit or
//! Stop so the user is never stuck, and "Quit" while uploading is a submenu whose single item confirms. The tracker
//! starts from the stored recordings (D109), and "Retry" makes every waiting upload due now (D104).
//!
//! In the Store package the thread also keeps [`crate::store_update`] (D145): it asks the Store on a worker when a
//! check falls due, shows the restart question on another worker, adds "Restart to update" to the idle menus while an
//! update waits, and restarts only while the app is quiet.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_pipeline::ipc::{AppEvent, Phase, TrayState, View, EVENT_APP};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::i18n::{self, Lang};
use crate::state::AppState;
use crate::store_update::{self, Advisor, AfterRestart, Answer, Probe, UpdateSource};
use crate::tray_icons::{self, ICON_SIZE, PULSE_FRAMES, PULSE_FRAME_MS};
use crate::tray_state::{startup_tracker, EndWatcher, ReactorMsg, TrayTracker, TrayView};

/// Tray icon id.
pub const TRAY_ID: &str = "ironmemo";

/// Menu item ids.
mod ids {
    pub const START: &str = "start";
    pub const OPEN: &str = "open";
    pub const HISTORY: &str = "history";
    pub const SETTINGS: &str = "settings";
    pub const QUIT: &str = "quit";
    pub const QUIT_CONFIRM: &str = "quit-confirm";
    pub const PAUSE: &str = "pause";
    pub const RESUME: &str = "resume";
    pub const BOOKMARK: &str = "bookmark";
    pub const STOP: &str = "stop";
    pub const RETRY: &str = "retry";
    pub const RESTART_UPDATE: &str = "restart-update";
}

/// Which menu a view needs (rebuilt only when this changes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MenuKey {
    state: TrayState,
    recording: bool,
    lang: Lang,
    /// A Store update waits for a restart (D145).
    update: bool,
}

fn menu_key(view: &TrayView, lang: Lang, update: bool) -> MenuKey {
    MenuKey { state: view.state, recording: view.phase != Phase::Idle, lang, update }
}

fn build_menu(app: &AppHandle, key: MenuKey) -> tauri::Result<Menu<Wry>> {
    let t = i18n::menu(key.lang);
    let menu = Menu::new(app)?;
    let item = |id: &str, text: &str| MenuItem::with_id(app, id, text, true, None::<&str>);
    let separator = || PredefinedMenuItem::separator(app);
    // D145: offered in the menus of a quiet app only (never while recording or uploading).
    let restart_update = || -> tauri::Result<()> {
        if key.update {
            menu.append(&item(ids::RESTART_UPDATE, t.restart_update)?)?;
        }
        Ok(())
    };
    match (key.state, key.recording) {
        (TrayState::Idle, _) => {
            menu.append(&item(ids::START, t.start)?)?;
            menu.append(&item(ids::OPEN, t.open)?)?;
            menu.append(&item(ids::HISTORY, t.history)?)?;
            menu.append(&item(ids::SETTINGS, t.settings)?)?;
            menu.append(&separator()?)?;
            restart_update()?;
            menu.append(&item(ids::QUIT, t.quit)?)?;
        }
        (TrayState::Recording, _) => {
            menu.append(&item(ids::PAUSE, t.pause)?)?;
            menu.append(&item(ids::BOOKMARK, t.bookmark)?)?;
            menu.append(&item(ids::STOP, t.stop)?)?;
            menu.append(&separator()?)?;
            menu.append(&item(ids::OPEN, t.open)?)?;
        }
        (TrayState::Paused, _) => {
            menu.append(&item(ids::RESUME, t.resume)?)?;
            menu.append(&item(ids::STOP, t.stop)?)?;
            menu.append(&separator()?)?;
            menu.append(&item(ids::OPEN, t.open)?)?;
        }
        (TrayState::Uploading, _) => {
            menu.append(&item(ids::OPEN, t.open)?)?;
            menu.append(&item(ids::HISTORY, t.history)?)?;
            menu.append(&separator()?)?;
            let quit = Submenu::with_id(app, ids::QUIT, t.quit, true)?;
            quit.append(&item(ids::QUIT_CONFIRM, t.quit_confirm)?)?;
            menu.append(&quit)?;
        }
        (TrayState::Offline, _) => {
            menu.append(&item(ids::RETRY, t.retry)?)?;
            menu.append(&item(ids::HISTORY, t.history)?)?;
            menu.append(&separator()?)?;
            menu.append(&item(ids::OPEN, t.open)?)?;
            restart_update()?;
            menu.append(&item(ids::QUIT, t.quit)?)?;
        }
        (TrayState::Error, true) => {
            menu.append(&item(ids::OPEN, t.open)?)?;
            menu.append(&item(ids::STOP, t.stop)?)?;
        }
        (TrayState::Error, false) => {
            menu.append(&item(ids::OPEN, t.open)?)?;
            menu.append(&item(ids::HISTORY, t.history)?)?;
            menu.append(&separator()?)?;
            restart_update()?;
            menu.append(&item(ids::QUIT, t.quit)?)?;
        }
    }
    Ok(menu)
}

fn icon(view: &TrayView, frame: Option<usize>) -> Image<'static> {
    Image::new_owned(tray_icons::render(view, frame), ICON_SIZE, ICON_SIZE)
}

/// Create the tray icon in its idle state.
pub fn create(app: &AppHandle, lang: Lang) -> tauri::Result<TrayIcon> {
    let view = TrayTracker::new().view();
    let menu = build_menu(app, menu_key(&view, lang, false))?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon(&view, None))
        .tooltip(i18n::tooltip(lang, &view))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_menu_event(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                on_menu_event(tray.app_handle(), ids::OPEN);
            }
        })
        .build(app)
}

/// Menu handler (main thread): run the action on a worker.
fn on_menu_event(app: &AppHandle, id: &str) {
    let app = app.clone();
    let id = id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(state) = app.try_state::<Arc<AppState>>().map(|s| s.inner().clone()) else {
            return;
        };
        if let Err(err) = menu_action(&app, &state, &id) {
            tracing::warn!(error = %err, item = %id, "tray action failed");
        }
    });
}

fn menu_action(app: &AppHandle, state: &AppState, id: &str) -> Result<(), audio_pipeline::ipc::IpcError> {
    use crate::main_window::show;
    match id {
        ids::START => show(app, state, Some(View::Home)),
        ids::OPEN => {
            let idle = crate::recording::status(state).phase == Phase::Idle;
            let view = (idle && has_failed_upload(state)).then_some(View::History);
            show(app, state, view)
        }
        ids::HISTORY => show(app, state, Some(View::History)),
        ids::SETTINGS => show(app, state, Some(View::Settings)),
        ids::PAUSE | ids::RESUME => crate::recording::toggle_pause(state).map(drop),
        ids::BOOKMARK => crate::recording::bookmark(state, None).map(drop),
        ids::STOP => crate::recording::stop(state).map(drop),
        ids::RETRY => crate::commands::retry_queued_uploads(state).map(drop),
        ids::RESTART_UPDATE => {
            state.reactor.restart_for_update();
            Ok(())
        }
        ids::QUIT | ids::QUIT_CONFIRM => {
            crate::shell::quit(app, state);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn has_failed_upload(state: &AppState) -> bool {
    state
        .services()
        .ok()
        .and_then(|s| s.history.list().ok())
        .is_some_and(|list| list.iter().any(|r| r.state == audio_pipeline::RecordingState::Failed))
}

/// Start the tray thread.
pub fn spawn_reactor(app: AppHandle, state: Arc<AppState>, lang: Lang, rx: Receiver<ReactorMsg>) {
    let spawned = std::thread::Builder::new().name("tray-reactor".to_string()).spawn(move || {
        let mut reactor = Reactor::new(app, state, lang);
        reactor.run(&rx);
    });
    if let Err(err) = spawned {
        tracing::error!(error = %err, "tray thread could not start");
    }
}

struct Reactor {
    app: AppHandle,
    state: Arc<AppState>,
    tracker: TrayTracker,
    lang: Lang,
    shown: TrayView,
    menu: Option<MenuKey>,
    tooltip: String,
    icon_key: Option<(TrayState, u8, usize)>,
    frame: usize,
    animate: bool,
    indicator_open: bool,
    ended: EndWatcher,
    /// The Store package's update watch (D145); `None` in every other channel.
    updates: Option<Updates>,
}

/// Where the Store answer comes from and when to ask (D145).
struct Updates {
    source: Arc<dyn UpdateSource>,
    advisor: Advisor,
}

/// Watch Windows staging a newer version of the Store package (D145), on a short-lived thread: the subscription itself
/// lasts for the process, and its events reach the tray thread through `handle`.
fn start_staging_watch(handle: crate::tray_state::ReactorHandle) {
    let spawned = std::thread::Builder::new().name("store-watch".to_string()).spawn(move || {
        let staged = handle.clone();
        match crate::os::watch_store_staging(move |version| staged.update_staged(version)) {
            Ok(()) => tracing::info!("watching for Store updates staged while the app runs"),
            Err(why) => tracing::info!(reason = %why, "Store updates staged while the app runs are not watched"),
        }
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "the Store update watch could not start");
    }
}

/// Read the memo a restart for a Store update left (D145): log whether the update applied, and keep the restart
/// question away for a day either way (a restart that did not apply it must not bring the question back at once).
fn after_update_restart(state: &AppState, advisor: &mut Advisor) {
    let Some(memo) = store_update::take_restart_memo(&state.paths.update_restart_memo()) else {
        return;
    };
    let version = crate::os::package_version();
    match store_update::after_restart(&memo, version.as_deref(), store_update::unix_now()) {
        Some(AfterRestart::Applied { from }) => {
            tracing::info!(from = %from, version = ?version, "the Store update applied with the restart")
        }
        Some(AfterRestart::NotApplied) => {
            tracing::warn!(version = ?version, "the restart did not apply the Store update; the restart question waits a day")
        }
        Some(AfterRestart::Unknown) => {
            tracing::info!(version = ?version, "restarted for a Store update; the versions could not be compared")
        }
        None => {
            tracing::debug!("an old restart memo was removed");
            return;
        }
    }
    advisor.snooze_after_restart(Instant::now());
}

impl Reactor {
    fn new(app: AppHandle, state: Arc<AppState>, lang: Lang) -> Self {
        // Seeded on this thread, before the first refresh (D109): the outbox read never delays the start-up.
        let tracker = startup_tracker(&state);
        let shown = tracker.view();
        let mut updates = store_update::platform_source(&crate::os::distribution())
            .map(|source| Updates { source, advisor: Advisor::new(Instant::now()) });
        if let Some(updates) = updates.as_mut() {
            start_staging_watch(state.reactor.clone());
            after_update_restart(&state, &mut updates.advisor);
        }
        Self {
            app,
            state,
            tracker,
            lang,
            shown,
            menu: None,
            tooltip: String::new(),
            icon_key: None,
            frame: 0,
            animate: crate::os::animations_enabled(),
            indicator_open: false,
            ended: EndWatcher::default(),
            updates,
        }
    }

    fn pulsing(&self) -> bool {
        self.animate && self.shown.state == TrayState::Recording && self.shown.phase == Phase::Recording
    }

    fn run(&mut self, rx: &Receiver<ReactorMsg>) {
        self.refresh();
        loop {
            let now = Instant::now();
            self.updates_tick(now);
            let base = if self.pulsing() { Duration::from_millis(PULSE_FRAME_MS) } else { Duration::from_secs(3600) };
            let timeout = self.updates.as_ref().and_then(|u| u.advisor.next_wake(now)).map_or(base, |wake| wake.min(base));
            match rx.recv_timeout(timeout) {
                Ok(ReactorMsg::Event(event)) => {
                    if let Some(id) = self.ended.observe(&event) {
                        self.recording_ended(id);
                    }
                    if self.tracker.apply(&event) {
                        self.refresh();
                    }
                }
                Ok(ReactorMsg::LanguageChanged) => {
                    self.lang = i18n::resolve(self.state.settings.get().language);
                    self.menu = None;
                    self.tooltip.clear();
                    self.refresh();
                }
                Ok(ReactorMsg::Forget(id)) => {
                    self.tracker.forget_recording(&id);
                    self.refresh();
                }
                Ok(ReactorMsg::StoreChecked(probe)) => self.store_checked(probe),
                Ok(ReactorMsg::UpdateStaged(version)) => self.update_staged(&version),
                Ok(ReactorMsg::UpdateAnswer(answer)) => self.update_answer(answer),
                Ok(ReactorMsg::RestartForUpdate) => self.restart_for_update(),
                Ok(ReactorMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if self.pulsing() {
                        self.frame = (self.frame + 1) % PULSE_FRAMES;
                        self.set_icon(true);
                    }
                }
            }
        }
    }

    fn tray(&self) -> Option<TrayIcon> {
        self.app.tray_by_id(TRAY_ID)
    }

    /// "Upload automatically after Stop" also for recordings the engine ended itself (duration cap, low disk);
    /// Stop from the UI, tray, hotkey or quit already queued it, and the second request is a no-op. The outbox
    /// work runs on a short-lived worker so the tray never waits for it.
    fn recording_ended(&self, id: String) {
        if self.state.is_quitting() {
            return;
        }
        let state = self.state.clone();
        let spawned = std::thread::Builder::new().name("auto-upload".to_string()).spawn(move || {
            crate::recording::queue_auto_upload(&state, &id);
        });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "automatic upload thread could not start");
        }
    }

    fn set_icon(&mut self, force: bool) {
        let view = &self.shown;
        let key = (view.state, view.upload_percent.unwrap_or(0) / 5, view.queued.min(10));
        if !force && self.icon_key == Some(key) {
            return;
        }
        self.icon_key = Some(key);
        let frame = self.pulsing().then_some(self.frame);
        if let Some(tray) = self.tray() {
            if let Err(err) = tray.set_icon(Some(icon(view, frame))) {
                tracing::debug!(error = %err, "tray icon could not be updated");
            }
        }
    }

    fn refresh(&mut self) {
        let view = self.tracker.view();
        let active = view.phase != Phase::Idle;
        if active != self.indicator_open && !self.state.is_quitting() {
            self.indicator_open = active;
            if active {
                if let Err(err) = crate::indicator::open(&self.app, &self.state) {
                    tracing::warn!(error = %err, "recording indicator could not be opened");
                }
            } else {
                crate::indicator::close(&self.app, &self.state);
            }
        }
        let state_changed = view.state != self.shown.state || self.icon_key.is_none();
        let phase_changed = view.phase != self.shown.phase;
        self.shown = view;
        if state_changed || phase_changed {
            self.animate = crate::os::animations_enabled();
            self.frame = 0;
            if let Err(err) = self.app.emit(EVENT_APP, AppEvent::Tray(self.shown.state)) {
                tracing::debug!(error = %err, "tray state event not delivered");
            }
        }
        self.set_icon(state_changed || phase_changed);
        let update = self.updates.as_ref().is_some_and(|u| u.advisor.ready().is_some());
        let key = menu_key(&self.shown, self.lang, update);
        if self.menu != Some(key) {
            match build_menu(&self.app, key) {
                Ok(menu) => {
                    if let Some(tray) = self.tray() {
                        if let Err(err) = tray.set_menu(Some(menu)) {
                            tracing::debug!(error = %err, "tray menu could not be updated");
                        }
                    }
                    self.menu = Some(key);
                }
                Err(err) => tracing::warn!(error = %err, "tray menu could not be built"),
            }
        }
        let tooltip = i18n::tooltip(self.lang, &self.shown);
        if tooltip != self.tooltip {
            if let Some(tray) = self.tray() {
                if let Err(err) = tray.set_tooltip(Some(tooltip.as_str())) {
                    tracing::debug!(error = %err, "tray tooltip could not be updated");
                }
            }
            self.tooltip = tooltip;
        }
    }

    /// D145: tell the advisor whether the app is quiet, then send out a Store check or the restart question when one
    /// falls due. Both run on short-lived workers and answer through the tray channel.
    fn updates_tick(&mut self, now: Instant) {
        let quiet = store_update::quiet(&self.shown);
        let lang = self.lang;
        let handle = self.state.reactor.clone();
        let quitting = self.state.is_quitting();
        let Some(updates) = self.updates.as_mut().filter(|_| !quitting) else {
            return;
        };
        updates.advisor.observe(quiet, now);
        if updates.advisor.check_due(now) {
            updates.advisor.check_started(now);
            let (source, answer_to) = (updates.source.clone(), handle.clone());
            let spawned =
                std::thread::Builder::new().name("store-check".to_string()).spawn(move || answer_to.store_checked(source.probe()));
            if let Err(err) = spawned {
                tracing::warn!(error = %err, "the Store update check could not start");
                updates.advisor.check_finished(&Probe::NoAnswer("no thread".to_string()));
            }
        }
        if updates.advisor.prompt_due(now) {
            updates.advisor.prompt_shown();
            let texts = i18n::update_prompt(lang);
            let spawned = std::thread::Builder::new().name("update-question".to_string()).spawn(move || {
                let answer = if crate::os::ask_restart(texts) == Some(true) { Answer::Restart } else { Answer::Later };
                handle.update_answer(answer);
            });
            if let Err(err) = spawned {
                tracing::warn!(error = %err, "the restart question could not be shown");
                updates.advisor.answered(Answer::Later, now);
            }
        }
    }

    fn store_checked(&mut self, probe: Probe) {
        match &probe {
            Probe::Answer { waiting, queue, offered } => {
                tracing::info!(waiting, queue = %queue, offered = ?offered, "Store update check")
            }
            Probe::NoAnswer(reason) => tracing::info!(reason = %reason, "Store update check: no answer"),
            Probe::Ineligible(reason) => tracing::info!(reason = %reason, "Store update check: not a Store package, no more checks"),
        }
        if let Some(updates) = self.updates.as_mut() {
            updates.advisor.check_finished(&probe);
        }
        self.refresh();
    }

    fn update_staged(&mut self, version: &str) {
        tracing::info!(version = %version, "Windows staged a newer version of the app; it applies at the next start");
        if let Some(updates) = self.updates.as_mut() {
            updates.advisor.staged();
        }
        self.refresh();
    }

    fn update_answer(&mut self, answer: Answer) {
        tracing::info!(answer = ?answer, "the restart question was answered");
        if let Some(updates) = self.updates.as_mut() {
            updates.advisor.answered(answer, Instant::now());
        }
        if answer == Answer::Restart {
            self.restart_for_update();
        }
    }

    /// Restart only while quiet: a recording or upload that began after the question or menu appeared is never cut.
    fn restart_for_update(&mut self) {
        if self.updates.is_none() || self.state.is_quitting() {
            return;
        }
        if !store_update::quiet(&self.shown) {
            tracing::info!(state = ?self.shown.state, "restart for the Store update postponed: recording or uploading");
            return;
        }
        let (app, state) = (self.app.clone(), self.state.clone());
        let spawned =
            std::thread::Builder::new().name("update-restart".to_string()).spawn(move || crate::shell::restart_for_update(&app, &state));
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "the restart for the Store update could not start");
        }
    }
}

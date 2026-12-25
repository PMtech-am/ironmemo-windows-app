//! App lifecycle: plugins, startup, deep links and sign-in, settings side effects, safe quit.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use audio_pipeline::ipc::{AppEvent, IpcError, Phase, ProcessCaptureSupport, SelfTestKind, SelfTestResult, Settings, SettingsPatch};
use audio_pipeline::EventSink;
use tauri::{AppHandle, Manager, RunEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_opener::OpenerExt;
use tracing_appender::non_blocking::WorkerGuard;

use crate::auth::http::{TokenEndpoint, TokenGrant, UreqTokenEndpoint};
use crate::auth::token_store::{platform_backend, TokenStore};
use crate::auth::{AuthError, AuthManager, DeepLinkOutcome, OAuthConfig};
use crate::credits::CreditsWatch;
use crate::error::{internal, invalid_argument, invalid_state, unsupported};
use crate::events::TauriEventSink;
use crate::paths::{self, Paths};
use crate::services::{build_services, ServiceContext};
use crate::settings::{self, SettingsStore};
use crate::state::{AppState, IndicatorState};
use crate::tray_state::ReactorHandle;
use crate::util::lock;
use crate::{account, hotkeys, i18n, indicator, logging, main_window, recording, self_test, tray};

/// Argument the autostart entry passes: start in the tray without opening the window.
pub const AUTOSTART_ARG: &str = "--autostart";

/// Keeps the log writer alive; dropped at exit to flush.
struct LogGuard(Mutex<Option<WorkerGuard>>);

/// Build and run the app.
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| on_second_instance(app)))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().with_handler(hotkeys::on_shortcut).build())
        .plugin(tauri_plugin_autostart::Builder::new().args([AUTOSTART_ARG]).build())
        .plugin(tauri_plugin_opener::Builder::new().open_js_links_on_click(false).build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .invoke_handler(crate::commands::handler())
        .setup(|app| {
            // Tauri turns a setup error into a panic, and the panic hook logs only its location.
            setup(app.handle()).inspect_err(|err| {
                tracing::error!(error = %err, "the app could not start");
                eprintln!("IronMemo Recorder could not start: {err}");
            })
        });
    match builder.build(tauri::generate_context!()) {
        Ok(app) => app.run(on_run_event),
        Err(err) => {
            tracing::error!(error = %err, "the app could not start");
            eprintln!("IronMemo Recorder could not start: {err}");
            std::process::exit(1);
        }
    }
}

fn setup(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let data_dir = paths::resolve_data_dir(std::env::var_os(paths::DATA_DIR_ENV), app.path().app_local_data_dir().ok())
        .ok_or("no folder for app data")?;
    std::fs::create_dir_all(&data_dir)?;
    let paths = Paths::new(data_dir);
    let guard = logging::init(&paths.logs_dir());
    app.manage(LogGuard(Mutex::new(guard)));
    logging::install_panic_hook();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        distribution = %crate::os::distribution(),
        os_build = crate::os::os_build(),
        "IronMemo Recorder starting"
    );

    let recordings_default = paths::default_recordings_dir_for_run(
        std::env::var_os(paths::DATA_DIR_ENV).as_deref(),
        app.path().document_dir().ok(),
        &paths.data_dir,
    );
    let store = SettingsStore::open(paths.settings_file(), &settings::default_settings(&recordings_default));
    let current = store.get();

    let oauth = OAuthConfig::from_environment();
    let endpoint = oauth.as_ref().map(|c| Arc::new(UreqTokenEndpoint::new(&c.token_url, &c.client_id)) as Arc<dyn TokenEndpoint>);
    let tokens = Arc::new(TokenStore::new(platform_backend(), endpoint));
    tracing::info!(sign_in_available = oauth.is_some(), "sign-in configuration loaded");

    let (reactor, reactor_rx) = ReactorHandle::channel();
    let events: Arc<dyn EventSink> = Arc::new(TauriEventSink::new(app.clone(), reactor.clone()));
    let services = build_services(&ServiceContext { paths: &paths, settings: &current, events: events.clone(), tokens: tokens.clone() });
    match &services {
        Ok(_) => tracing::info!("audio engine ready"),
        Err(err) => tracing::warn!(reason = %err.message, "audio engine unavailable"),
    }

    let state = Arc::new(AppState {
        paths,
        settings: store,
        services,
        tokens,
        oauth,
        auth: AuthManager::new(),
        events,
        reactor,
        account: Mutex::default(),
        credits: CreditsWatch::default(),
        indicator: IndicatorState::default(),
        hotkeys: Mutex::default(),
        quitting: AtomicBool::new(false),
        auto_upload: Mutex::default(),
    });
    app.manage(state.clone());

    let lang = i18n::resolve(current.language);
    tray::create(app, lang)?;
    tray::spawn_reactor(app.clone(), state.clone(), lang, reactor_rx);

    let deep_link_app = app.clone();
    app.deep_link().on_open_url(move |event| {
        for url in event.urls() {
            handle_deep_link(&deep_link_app, url.as_str());
        }
    });
    if let Ok(Some(urls)) = app.deep_link().get_current() {
        for url in urls {
            handle_deep_link(app, url.as_str());
        }
    }

    for problem in hotkeys::register_lenient(app, &state, &current.hotkeys) {
        tracing::warn!(problem = %problem, "a global hotkey was not registered");
    }
    sync_autostart(app, current.launch_at_login);

    if state.tokens.is_signed_in() {
        let background = state.clone();
        let spawned = std::thread::Builder::new().name("account-refresh".to_string()).spawn(move || {
            let snapshot = account::refresh(&background);
            background.events.emit(AppEvent::Account(snapshot));
        });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "account refresh thread could not start");
        }
    }

    if !std::env::args().any(|a| a == AUTOSTART_ARG) {
        // The tray is up already: a window failure must not end the app (the tray reopens the window).
        if let Err(err) = main_window::show(app, &state, None) {
            tracing::error!(error = %err, "the main window could not be shown at startup");
        }
    }
    Ok(())
}

fn on_run_event(app: &AppHandle, event: RunEvent) {
    match event {
        // Closing the last window keeps the app in the tray; only `quit` (exit code set) ends it.
        RunEvent::ExitRequested { code: None, api, .. } => api.prevent_exit(),
        RunEvent::Exit => {
            // The event loop also ends without `quit`: Windows shuts down or logs off, or Restart Manager (an
            // installer update) closes the app — tao reports `WM_ENDSESSION` here and calls
            // `process::exit` right after. Seal a running recording while there is still time; whatever is
            // cut short is repaired as "interrupted" at the next start.
            if let Some(state) = shared_state(app) {
                if !state.quitting.swap(true, Ordering::SeqCst) && recording::status(&state).phase != Phase::Idle {
                    tracing::info!("the app is being closed by Windows; sealing the recording");
                    if let Err(err) = recording::stop(&state) {
                        tracing::warn!(error = %err, "the recording could not be sealed at exit");
                    }
                }
            }
            if let Some(guard) = app.try_state::<LogGuard>() {
                lock(&guard.0).take();
            }
        }
        _ => {}
    }
}

fn shared_state(app: &AppHandle) -> Option<Arc<AppState>> {
    app.try_state::<Arc<AppState>>().map(|s| s.inner().clone())
}

/// A second launch (also how Windows delivers `ironmemo://` links): bring the main window up. The
/// arguments are not logged (a callback URL carries the authorization code).
fn on_second_instance(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(state) = shared_state(&app) {
            if let Err(err) = main_window::show(&app, &state, None) {
                tracing::warn!(error = %err, "main window could not be shown for a second launch");
            }
        }
    });
}

fn sync_autostart(app: &AppHandle, desired: bool) {
    let manager = app.autolaunch();
    match manager.is_enabled() {
        Ok(enabled) if enabled == desired => {}
        Ok(_) => {
            let changed = if desired { manager.enable() } else { manager.disable() };
            if let Err(err) = changed {
                tracing::warn!(error = %err, "start with Windows could not be synchronised");
            }
        }
        Err(err) => tracing::warn!(error = %err, "start with Windows state could not be read"),
    }
}

/// Handle a deep link: only `ironmemo://auth/callback` of the login in progress is accepted.
pub fn handle_deep_link(app: &AppHandle, raw: &str) {
    // The listener may run on the main thread; settings and window work belong on a worker.
    let app = app.clone();
    let raw = raw.to_string();
    tauri::async_runtime::spawn_blocking(move || deep_link_worker(&app, &raw));
}

fn deep_link_worker(app: &AppHandle, raw: &str) {
    let Some(state) = shared_state(app) else {
        return;
    };
    match state.auth.handle_callback(raw, Instant::now()) {
        DeepLinkOutcome::Ignored => tracing::info!("unsupported deep link"),
        DeepLinkOutcome::NoPendingLogin => tracing::info!("sign-in callback ignored: no sign-in in progress"),
        DeepLinkOutcome::StateMismatch => tracing::warn!("sign-in callback rejected: it does not belong to this sign-in"),
        DeepLinkOutcome::Denied(reason) => {
            tracing::info!(reason = %reason, "sign-in cancelled or refused by the server");
            state.events.emit(AppEvent::Account(account::snapshot(&state)));
        }
        DeepLinkOutcome::Callback { code, verifier } => finish_login(app, &state, &code, &verifier),
    }
}

fn finish_login(app: &AppHandle, state: &AppState, code: &str, verifier: &str) {
    let exchanged = state.tokens.endpoint().ok_or(AuthError::NotConfigured).and_then(|endpoint| {
        let grant = endpoint.exchange_code(code, verifier)?;
        keep_grant(state, &grant)
    });
    match exchanged {
        Ok(()) => {
            tracing::info!("signed in");
            if state.settings.get().local_mode && state.tokens.is_signed_in() {
                if let Err(err) = state.settings.update(|s| s.local_mode = false) {
                    tracing::warn!(error = %err, "local mode could not be switched off after sign-in");
                }
            }
            let snapshot = account::refresh(state);
            state.events.emit(AppEvent::Account(snapshot));
        }
        Err(err) => {
            tracing::warn!(error = %err, "sign-in failed");
            state.events.emit(AppEvent::Account(account::snapshot(state)));
        }
    }
    if let Err(err) = main_window::show(app, state, None) {
        tracing::debug!(error = %err, "main window could not be shown after sign-in");
    }
}

/// Keep a new sign-in (the code exchange now, a QR sign-in later). The uploads still waiting may have been meant for
/// another account, so they are parked before the new credential is written and again after it, with no upload
/// starting in between (decisions D47, D69); an upload in flight stops with the sign-in message once the store moves
/// the account generation.
pub(crate) fn keep_grant(state: &AppState, grant: &TokenGrant) -> Result<(), AuthError> {
    if grant.refresh_token.as_deref().is_none_or(str::is_empty) {
        // Without it the account would count as signed out at once (`is_signed_in` reads the stored one).
        return Err(AuthError::Protocol("the server returned no refresh credential".to_string()));
    }
    let mut stored = Ok(());
    let mut write = || stored = state.tokens.store_grant(grant).map_err(|e| AuthError::Store(e.0));
    match state.services() {
        Ok(services) => services.uploads.account_change(crate::services::SIGNED_IN_MESSAGE, &mut write),
        Err(_) => write(),
    }
    stored
}

/// `login`: open the system browser on the authorization page.
pub fn begin_login(app: &AppHandle, state: &AppState) -> Result<(), IpcError> {
    let config = state.oauth.as_ref().ok_or_else(|| unsupported("sign-in is not configured in this build"))?;
    let url = state.auth.begin(config, Instant::now()).map_err(|e| internal(e.to_string()))?;
    app.opener().open_url(url.as_str(), None::<&str>).map_err(|_| {
        state.auth.cancel();
        internal("the browser could not be opened")
    })
}

/// `update_settings`: validate, create the folder, apply side effects (hotkeys, start with Windows), persist.
/// A failure after a side effect undoes the side effects already applied, so the system never keeps a setting
/// the file does not have (for example a start-with-Windows entry the user never got).
pub fn update_settings(app: &AppHandle, state: &AppState, patch: &SettingsPatch) -> Result<Settings, IpcError> {
    let mut guard = state.settings.lock();
    let current = guard.clone();
    let next = settings::apply_patch(&current, patch);
    settings::validate(&next)?;
    if next == current {
        return Ok(current);
    }
    if next.recordings_dir != current.recordings_dir {
        std::fs::create_dir_all(&next.recordings_dir).map_err(|e| crate::error::io("the recordings folder could not be created", &e))?;
    }
    let hotkeys_changed = next.hotkeys != current.hotkeys;
    let autostart_changed = next.launch_at_login != current.launch_at_login;
    let undo = |hotkeys: bool, autostart: bool| {
        if autostart {
            let manager = app.autolaunch();
            let restored = if current.launch_at_login { manager.enable() } else { manager.disable() };
            if let Err(err) = restored {
                tracing::warn!(error = %err, "start with Windows could not be restored");
            }
        }
        if hotkeys {
            for left in hotkeys::register_lenient(app, state, &current.hotkeys) {
                tracing::warn!(problem = %left, "a previous hotkey could not be restored");
            }
        }
    };
    if hotkeys_changed {
        if let Err(problem) = hotkeys::register_strict(app, state, &next.hotkeys) {
            undo(true, false);
            return Err(invalid_argument(problem));
        }
    }
    if autostart_changed {
        let manager = app.autolaunch();
        let changed = if next.launch_at_login { manager.enable() } else { manager.disable() };
        if let Err(err) = changed {
            undo(hotkeys_changed, false);
            return Err(internal(format!("start with Windows could not be changed: {err}")));
        }
    }
    let saved = match state.settings.commit(&mut guard, next) {
        Ok(saved) => saved,
        Err(err) => {
            undo(hotkeys_changed, autostart_changed);
            return Err(err);
        }
    };
    drop(guard);
    if let Ok(services) = state.services() {
        crate::services::apply_live_settings(services, &current, &saved);
    }
    if saved.language != current.language {
        state.reactor.language_changed();
    }
    if saved.local_mode != current.local_mode || saved.api_base_url != current.api_base_url {
        state.events.emit(AppEvent::Account(account::snapshot(state)));
    }
    Ok(saved)
}

/// `run_self_test`: refused during a recording; plays the microphone clip back; records the per-process
/// result on experimental Windows builds.
pub fn run_self_test(state: &AppState, kind: SelfTestKind, device_id: Option<String>) -> Result<SelfTestResult, IpcError> {
    let services = state.services()?;
    if recording::status(state).phase != Phase::Idle {
        return Err(invalid_state("self-tests cannot run during a recording"));
    }
    let result = self_test::run(services.platform.as_ref(), kind, device_id, &state.paths.self_test_dir(), state.events.as_ref())?;
    if let Some(clip) = result.clip_path.as_deref().filter(|_| result.peak_db > self_test::PLAYBACK_MIN_PEAK_DB) {
        if !crate::os::play_wav_async(Path::new(clip)) {
            tracing::warn!("microphone test clip could not be played back");
        }
    }
    if kind == SelfTestKind::ProcessLoopback && services.platform.capabilities().process_capture == ProcessCaptureSupport::Experimental {
        state.settings.update(|s| s.process_capture_self_test = Some(result.ok))?;
    }
    Ok(result)
}

/// Quit safely: seal a running recording, stop the uploader, save the indicator position, then exit.
pub fn quit(app: &AppHandle, state: &AppState) {
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!("quitting");
    if let Ok(services) = state.services() {
        let phase = recording::status(state).phase;
        if phase != Phase::Idle {
            if let Err(err) = recording::stop(state) {
                tracing::warn!(error = %err, "the recording could not be sealed before quitting");
            }
        }
        services.uploads.shutdown();
    }
    state.credits.stop();
    indicator::close(app, state);
    state.reactor.shutdown();
    if let Err(err) = app.global_shortcut().unregister_all() {
        tracing::debug!(error = %err, "hotkeys could not be released at quit");
    }
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_support::Harness;

    fn grant(refresh: Option<&str>) -> TokenGrant {
        TokenGrant { access_token: "access-b".into(), refresh_token: refresh.map(str::to_string), expires_in: Duration::from_secs(300) }
    }

    #[test]
    fn a_new_sign_in_parks_the_waiting_uploads_first() {
        let harness = Harness::with_engine();
        let before = harness.state.tokens.generation();
        assert!(keep_grant(&harness.state, &grant(Some("refresh-b"))).is_ok());
        assert!(harness.state.tokens.is_signed_in());
        assert_ne!(harness.state.tokens.generation(), before, "the uploader sees the account change");
        // Parked before the credential write and again after it (the fake runs the write in between, D69).
        let calls = harness.calls();
        let first = calls.iter().position(|c| *c == format!("park_all {}", crate::services::SIGNED_IN_MESSAGE));
        let again = calls.iter().position(|c| *c == format!("park_all again {}", crate::services::SIGNED_IN_MESSAGE));
        assert!(first.is_some() && again > first, "calls: {calls:?}");
    }

    #[test]
    fn a_sign_in_without_a_refresh_credential_changes_nothing() {
        for refresh in [None, Some("")] {
            let harness = Harness::with_engine();
            let before = harness.state.tokens.generation();
            assert!(matches!(keep_grant(&harness.state, &grant(refresh)), Err(AuthError::Protocol(_))));
            assert!(!harness.state.tokens.is_signed_in());
            assert_eq!(harness.state.tokens.generation(), before);
            assert!(harness.calls().iter().all(|c| !c.starts_with("park_all")), "calls: {:?}", harness.calls());
        }
    }
}

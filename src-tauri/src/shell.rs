//! App lifecycle: plugins, startup, deep links and sign-in, settings side effects, safe quit.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use audio_pipeline::ipc::{
    AppEvent, Hotkeys, IpcError, LoginMethod, LoginState, Phase, ProcessCaptureSupport, SelfTestKind, SelfTestResult, Settings,
    SettingsPatch,
};
use audio_pipeline::EventSink;
use tauri::{AppHandle, Manager, RunEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_opener::OpenerExt;
use tracing_appender::non_blocking::WorkerGuard;

use crate::auth::http::{TokenEndpoint, TokenGrant, UreqTokenEndpoint};
use crate::auth::login::SignInServices;
use crate::auth::signin::{self, LoginHost};
use crate::auth::stapel::{StapelApi, StapelClient};
use crate::auth::token_store::{platform_backend, RefreshRoutes, TokenStore};
use crate::auth::{auth_base_from_environment, AuthError, AuthManager, OAuthConfig, TokenKind};
use crate::credits::CreditsWatch;
use crate::error::{internal, invalid_argument, invalid_state};
use crate::events::{EventMemory, RememberingSink, TauriEventSink};
use crate::os::MACHINE_RUN_KEY;
use crate::paths::{self, Paths};
use crate::self_test::SelfTestGate;
use crate::services::{build_services, ServiceContext};
use crate::settings::{self, FolderKind, FolderSource, SettingsStore};
use crate::state::{AppState, IndicatorState};
use crate::tray_state::ReactorHandle;
use crate::util::lock;
use crate::{account, hotkeys, i18n, indicator, logging, main_window, recording, self_test, tray};

/// Argument the autostart entry passes: start in the tray without opening the window.
pub const AUTOSTART_ARG: &str = "--autostart";
/// Why start with Windows is not turned on in an elevated run (D114).
pub const ELEVATED_AUTOSTART: &str = "start with Windows cannot be turned on while IronMemo Recorder runs as administrator: the \
     entry would start it for every user of this PC. Start IronMemo Recorder normally and turn it on again";
/// Why start with Windows stays on after it was turned off (D114).
pub const MACHINE_AUTOSTART: &str = "start with Windows stays on for every user of this PC: the entry was made while IronMemo \
     Recorder ran as administrator, and only an administrator can remove it";

/// The microphone self-test runs one at a time and not in a loop (D102).
static SELF_TESTS: SelfTestGate = SelfTestGate::new();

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
    // Missing folders are created owner-only; an existing one is left as it is (founder answer 33).
    crate::folder_acl::create_private_dir_all(&data_dir)?;
    let paths = Paths::new(data_dir);
    let guard = logging::init(&paths.logs_dir());
    app.manage(LogGuard(Mutex::new(guard)));
    logging::install_panic_hook();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        distribution = %crate::os::distribution(),
        os_build = crate::os::os_build(),
        elevated = crate::os::process_elevated(),
        "IronMemo Recorder starting"
    );
    // Versions before D102 kept the last microphone test clip; none is written any more.
    self_test::remove_legacy_clip(&paths.self_test_dir());

    let recordings_default = paths::default_recordings_dir_for_run(
        std::env::var_os(paths::DATA_DIR_ENV).as_deref(),
        app.path().document_dir().ok(),
        &paths.data_dir,
    );
    let store = SettingsStore::open(paths.settings_file(), &settings::default_settings(&recordings_default));
    let current = store.get();

    // Founder answer 35: a release build reads only the sign-in values baked in at build time.
    let oauth = OAuthConfig::from_environment();
    let endpoint = oauth.as_ref().map(|c| Arc::new(UreqTokenEndpoint::new(&c.token_url, &c.client_id)) as Arc<dyn TokenEndpoint>);
    let stapel = auth_base_from_environment().map(|base| Arc::new(StapelClient::new(base)) as Arc<dyn StapelApi>);
    let routes = RefreshRoutes { stapel: stapel.clone(), oauth: endpoint.clone() };
    let tokens = Arc::new(TokenStore::new(platform_backend(), Some(Arc::new(routes))));
    tracing::info!(sign_in_server = stapel.is_some(), oauth = oauth.is_some(), "sign-in configuration loaded");

    let (reactor, reactor_rx) = ReactorHandle::channel();
    let memory = Arc::new(EventMemory::default());
    let events: Arc<dyn EventSink> =
        Arc::new(RememberingSink::new(memory.clone(), Arc::new(TauriEventSink::new(app.clone(), reactor.clone()))));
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
        memory,
        reactor,
        account: Mutex::default(),
        credits: CreditsWatch::default(),
        indicator: IndicatorState::default(),
        hotkeys: Mutex::default(),
        quitting: AtomicBool::new(false),
        auto_upload: Mutex::default(),
    });
    state.auth.configure(SignInServices { stapel, oauth: endpoint });
    // A renewal the server refused removed the sign-in: the window shows "signed out", or "session expired" (founder
    // answer 30). The store holds the state weakly, so neither keeps the other alive.
    let weak = Arc::downgrade(&state);
    state.tokens.set_session_notifier(Arc::new(move || {
        if let Some(state) = weak.upgrade() {
            state.events.emit(AppEvent::Account(account::snapshot(&state)));
        }
    }));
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
    sync_autostart_at_start(&state.settings, &PluginAutostart { app });

    // When signed in, the account numbers. Signed out, nothing goes to the network (local mode, docs/07 section 7): the
    // sign-in server is asked for its methods only when the person starts a sign-in.
    let background = state.clone();
    let spawned = std::thread::Builder::new().name("account-refresh".to_string()).spawn(move || {
        let snapshot = account::refresh(&background);
        background.events.emit(AppEvent::Account(snapshot));
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "account refresh thread could not start");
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
                if !state.quitting.swap(true, Ordering::SeqCst) {
                    if recording::settled_status(&state).phase != Phase::Idle {
                        tracing::info!("the app is being closed by Windows; sealing the recording");
                        if let Err(err) = recording::stop(&state) {
                            tracing::warn!(error = %err, "the recording could not be sealed at exit");
                        }
                    }
                    state.tokens.store_pending();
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

/// Start with Windows as the shell drives it: the autostart plugin in the app, a fake in tests. The plugin writes the
/// Run value under `HKLM` first and falls back to `HKCU` only when that is denied (auto-launch `Dynamic` mode), and
/// its removal silently keeps an `HKLM` value it may not delete (S7).
pub(crate) trait Autostart {
    /// A Run value of this app exists (either hive).
    fn is_enabled(&self) -> Result<bool, String>;
    /// Write (`true`) or remove (`false`) the Run value.
    fn set(&self, enabled: bool) -> Result<(), String>;
    /// This process runs elevated.
    fn elevated(&self) -> bool;
    /// A Run value of this app for every user ([`MACHINE_RUN_KEY`]) exists.
    fn machine_entry(&self) -> bool;
}

/// The autostart plugin of the running app.
struct PluginAutostart<'a> {
    app: &'a AppHandle,
}

impl Autostart for PluginAutostart<'_> {
    fn is_enabled(&self) -> Result<bool, String> {
        self.app.autolaunch().is_enabled().map_err(|e| e.to_string())
    }

    fn set(&self, enabled: bool) -> Result<(), String> {
        let manager = self.app.autolaunch();
        if enabled { manager.enable() } else { manager.disable() }.map_err(|e| e.to_string())
    }

    fn elevated(&self) -> bool {
        crate::os::process_elevated()
    }

    fn machine_entry(&self) -> bool {
        // The plugin names the Run value after the product name (tauri-plugin-autostart 2.7.0 `Builder::build`).
        crate::os::machine_run_value_exists(&self.app.package_info().name)
    }
}

/// What the start-up synchronisation of start with Windows did (D114).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutostartSync {
    /// Elevated run: nothing was read or written.
    SkippedElevated,
    /// Windows already matched the setting.
    InSync,
    /// The Run value was written or removed.
    Changed,
    /// Reading or changing failed (logged).
    Failed,
    /// The setting is off, but an entry for every user remains that only an administrator can remove (logged).
    MachineEntryRemains,
    /// settings.json could not be read (D105): the setting in memory is a default, so nothing was read or written.
    SkippedSettingsUnread,
}

/// [`sync_autostart_with`] at start-up, unless settings.json could not be read (D105): the setting in memory is then a
/// default, not the user's choice, and must not switch start with Windows off (or on).
pub(crate) fn sync_autostart_at_start(settings: &SettingsStore, autostart: &dyn Autostart) -> AutostartSync {
    if settings.is_read_only() {
        tracing::warn!("settings.json could not be read: start with Windows is left as it is in this run");
        return AutostartSync::SkippedSettingsUnread;
    }
    sync_autostart_with(autostart, settings.snapshot().launch_at_login)
}

/// Make Windows match the setting at start-up. An elevated run touches nothing (D114): an entry written now would land
/// in `HKLM` and start the recorder for every user of this PC. An entry for every user that the unelevated removal
/// cannot delete is reported in the log; the window hears of it when the user next changes the setting.
pub(crate) fn sync_autostart_with(autostart: &dyn Autostart, desired: bool) -> AutostartSync {
    if autostart.elevated() {
        tracing::warn!(
            "running as administrator: start with Windows is left as it is in this run (an entry would apply to every user of this PC)"
        );
        return AutostartSync::SkippedElevated;
    }
    let outcome = match autostart.is_enabled() {
        Ok(enabled) if enabled == desired => AutostartSync::InSync,
        Ok(_) => match autostart.set(desired) {
            Ok(()) => AutostartSync::Changed,
            Err(err) => {
                tracing::warn!(error = %err, "start with Windows could not be synchronised");
                AutostartSync::Failed
            }
        },
        Err(err) => {
            tracing::warn!(error = %err, "start with Windows state could not be read");
            AutostartSync::Failed
        }
    };
    if !desired && autostart.machine_entry() {
        tracing::warn!(
            key = MACHINE_RUN_KEY,
            "start with Windows is off, but an entry for every user of this PC remains; an administrator must remove it"
        );
        return AutostartSync::MachineEntryRemains;
    }
    outcome
}

/// Handle a deep link: only `ironmemo://auth/callback` of the login in progress is accepted.
pub fn handle_deep_link(app: &AppHandle, raw: &str) {
    // The listener may run on the main thread; settings and window work belong on a worker.
    let app = app.clone();
    let raw = raw.to_string();
    tauri::async_runtime::spawn_blocking(move || deep_link_worker(&app, &raw));
}

fn deep_link_worker(app: &AppHandle, raw: &str) {
    if let Some(state) = shared_state(app) {
        signin::handle_deep_link(&state, &login_host(app), raw);
    }
}

/// The window side of a sign-in: the system browser through the opener, and the main window.
struct AppLoginHost(AppHandle);

impl LoginHost for AppLoginHost {
    fn open_browser(&self, url: &str) -> Result<(), String> {
        // The opener's error may quote the URL, which holds the QR key: it is not passed on.
        self.0.opener().open_url(url, None::<&str>).map_err(|_| "the browser could not be opened".to_string())
    }

    fn show_main_window(&self) {
        if let Some(state) = shared_state(&self.0) {
            if let Err(err) = main_window::show(&self.0, &state, None) {
                tracing::debug!(error = %err, "main window could not be shown after sign-in");
            }
        }
    }
}

fn login_host(app: &AppHandle) -> Arc<dyn LoginHost> {
    Arc::new(AppLoginHost(app.clone()))
}

/// Keep a new sign-in of `kind` (a browser confirmation, an e-mail code, an OAuth code exchange). The uploads still
/// waiting may have been meant for another account, so they are parked before the new credential is written and again
/// after it, with no upload starting in between (decisions D47, D69); an upload in flight stops with the sign-in message
/// once the store moves the account generation.
pub(crate) fn keep_grant(state: &AppState, kind: TokenKind, grant: &TokenGrant) -> Result<(), AuthError> {
    if grant.refresh_token.as_deref().is_none_or(str::is_empty) {
        // Without it the account would count as signed out at once (`is_signed_in` reads the stored one).
        return Err(AuthError::Protocol("the server returned no refresh credential".to_string()));
    }
    let mut stored = Ok(());
    let mut write = || stored = state.tokens.store_grant_as(kind, grant).map_err(|e| AuthError::Store(e.0));
    match state.services() {
        Ok(services) => services.uploads.account_change(crate::services::SIGNED_IN_MESSAGE, &mut write),
        Err(_) => write(),
    }
    stored
}

/// `login`: the browser confirmation when it is offered, else the OAuth fallback (founder answer 13).
pub fn begin_login(app: &AppHandle, state: &Arc<AppState>) -> Result<(), IpcError> {
    signin::legacy_login(state, &login_host(app))
}

/// `start_login`: the method the person chose (founder answer 13); only a method [`account::login_methods`] offers is
/// accepted, and an e-mail code is asked for with [`request_login_code`].
pub fn start_login(app: &AppHandle, state: &Arc<AppState>, method: LoginMethod) -> Result<LoginState, IpcError> {
    signin::start(state, &login_host(app), method)
}

/// `request_login_code`: send a one-time sign-in code to an e-mail.
pub fn request_login_code(state: &Arc<AppState>, email: &str) -> Result<LoginState, IpcError> {
    signin::request_code(state, email)
}

/// `submit_login_code`: check the e-mail code, or the second factor after it (contract revision 3).
pub fn submit_login_code(app: &AppHandle, state: &Arc<AppState>, code: &str) -> Result<LoginState, IpcError> {
    signin::submit_code(state, &login_host(app), code)
}

/// `cancel_login`: stop a pending sign-in of any method.
pub fn cancel_login(state: &AppState) {
    signin::cancel(state);
}

/// What `update_settings` changes outside settings.json: the real app, or fakes in tests.
pub(crate) trait SettingsEffects {
    /// Start with Windows.
    fn autostart(&self) -> &dyn Autostart;
    /// Register exactly these hotkeys or none (the message explains a failure).
    fn register_hotkeys(&self, hotkeys: &Hotkeys) -> Result<(), String>;
    /// Register what can be registered of these hotkeys (undo after a failure).
    fn restore_hotkeys(&self, hotkeys: &Hotkeys);
    /// Create a recordings folder on a local drive.
    fn create_folder(&self, dir: &Path) -> std::io::Result<()>;
}

/// The running app's side effects.
struct AppEffects<'a> {
    app: &'a AppHandle,
    state: &'a AppState,
    autostart: PluginAutostart<'a>,
}

impl SettingsEffects for AppEffects<'_> {
    fn autostart(&self) -> &dyn Autostart {
        &self.autostart
    }

    fn register_hotkeys(&self, hotkeys: &Hotkeys) -> Result<(), String> {
        hotkeys::register_strict(self.app, self.state, hotkeys)
    }

    fn restore_hotkeys(&self, hotkeys: &Hotkeys) {
        for left in hotkeys::register_lenient(self.app, self.state, hotkeys) {
            tracing::warn!(problem = %left, "a previous hotkey could not be restored");
        }
    }

    fn create_folder(&self, dir: &Path) -> std::io::Result<()> {
        crate::folder_acl::create_private_dir_all(dir)
    }
}

/// `update_settings`: validate, create the folder, apply side effects (hotkeys, start with Windows), persist.
/// A failure after a side effect undoes the side effects already applied, so the system never keeps a setting
/// the file does not have (for example a start-with-Windows entry the user never got).
pub fn update_settings(app: &AppHandle, state: &AppState, patch: &SettingsPatch) -> Result<Settings, IpcError> {
    apply_settings_update(state, patch, &AppEffects { app, state, autostart: PluginAutostart { app } })
}

/// [`update_settings`] over any [`SettingsEffects`]. The patch comes from the window, so it is screened first
/// ([`settings::screen_ipc_patch`]: no API address, no indicator position, a new recordings folder only as a plain
/// drive path or the default folder). Only a folder on a local drive is created here; a network folder (the default
/// Documents folder on a share) is created when a recording first needs it (D98). In an elevated run start with
/// Windows is never turned on, and turning it off reports an entry for every user that stays behind (D114).
pub(crate) fn apply_settings_update(state: &AppState, patch: &SettingsPatch, effects: &dyn SettingsEffects) -> Result<Settings, IpcError> {
    let mut guard = state.settings.lock();
    let current = guard.clone();
    let patch = settings::screen_ipc_patch(&current, patch, state.settings.default_recordings_dir())?;
    let next = settings::apply_patch(&current, &patch);
    settings::validate(&next)?;
    if next == current {
        return Ok(current);
    }
    // D105: a change that cannot be saved is refused before any side effect (hotkeys, start with Windows).
    state.settings.writable()?;
    let hotkeys_changed = next.hotkeys != current.hotkeys;
    let autostart_changed = next.launch_at_login != current.launch_at_login;
    let autostart = effects.autostart();
    if autostart_changed && next.launch_at_login && autostart.elevated() {
        tracing::warn!("start with Windows was not turned on: the app runs as administrator");
        return Err(invalid_state(ELEVATED_AUTOSTART));
    }
    if next.recordings_dir != current.recordings_dir
        && settings::check_folder_path(&next.recordings_dir, FolderSource::Stored) == Ok(FolderKind::Drive)
    {
        effects
            .create_folder(Path::new(&next.recordings_dir))
            .map_err(|e| crate::error::io("the recordings folder could not be created", &e))?;
    }
    let undo = |hotkeys: bool, autostart_too: bool| {
        if autostart_too {
            if current.launch_at_login && autostart.elevated() {
                tracing::warn!("start with Windows was not restored: the app runs as administrator");
            } else if let Err(err) = autostart.set(current.launch_at_login) {
                tracing::warn!(error = %err, "start with Windows could not be restored");
            }
        }
        if hotkeys {
            effects.restore_hotkeys(&current.hotkeys);
        }
    };
    if hotkeys_changed {
        if let Err(problem) = effects.register_hotkeys(&next.hotkeys) {
            undo(true, false);
            return Err(invalid_argument(problem));
        }
    }
    if autostart_changed {
        if let Err(err) = autostart.set(next.launch_at_login) {
            undo(hotkeys_changed, false);
            return Err(internal(format!("start with Windows could not be changed: {err}")));
        }
        if !next.launch_at_login && autostart.machine_entry() {
            tracing::warn!(
                key = MACHINE_RUN_KEY,
                "start with Windows stays on: an entry for every user of this PC remains; an administrator must remove it"
            );
            undo(hotkeys_changed, false);
            return Err(invalid_state(MACHINE_AUTOSTART));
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

/// `run_self_test`: refused during a recording, while another self-test runs and for a while after the same test
/// (D102); plays the microphone clip back from memory (it is never written to disk); records the per-process
/// result on experimental Windows builds.
pub fn run_self_test(state: &AppState, kind: SelfTestKind, device_id: Option<String>) -> Result<SelfTestResult, IpcError> {
    run_self_test_with(state, kind, device_id, &SELF_TESTS, &crate::os::play_wav_from_memory)
}

/// [`run_self_test`] with a given gate and clip player (tests use their own, so nothing is heard).
pub(crate) fn run_self_test_with(
    state: &AppState,
    kind: SelfTestKind,
    device_id: Option<String>,
    gate: &SelfTestGate,
    play: &dyn Fn(Vec<u8>) -> bool,
) -> Result<SelfTestResult, IpcError> {
    let services = state.services()?;
    if recording::settled_status(state).phase != Phase::Idle {
        return Err(invalid_state("self-tests cannot run during a recording"));
    }
    let pass = gate.try_begin(kind, Instant::now())?;
    let microphone_role = state.settings.snapshot().default_microphone_role;
    let outcome = self_test::run(services.platform.as_ref(), kind, device_id, microphone_role, state.events.as_ref())?;
    drop(pass);
    let result = outcome.result;
    if let Some(clip) = outcome.clip.filter(|_| result.peak_db > self_test::PLAYBACK_MIN_PEAK_DB) {
        if !play(clip) {
            tracing::warn!("microphone test clip could not be played back");
        }
    }
    if kind == SelfTestKind::ProcessLoopback && services.platform.capabilities().process_capture == ProcessCaptureSupport::Experimental {
        state.settings.update(|s| s.process_capture_self_test = Some(result.ok))?;
    }
    Ok(result)
}

/// Quit safely: seal a running recording, stop the uploader, store a renewed sign-in still waiting in memory, save the
/// indicator position, then exit.
pub fn quit(app: &AppHandle, state: &AppState) {
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!("quitting");
    seal_for_quit(state);
    state.tokens.store_pending();
    state.credits.stop();
    indicator::close(app, state);
    state.reactor.shutdown();
    if let Err(err) = app.global_shortcut().unregister_all() {
        tracing::debug!(error = %err, "hotkeys could not be released at quit");
    }
    app.exit(0);
}

/// Restart to finish a Store update that waits for the app to close (D145): start the relaunch helper
/// ([`crate::relaunch`]), then quit as usual. The tray thread calls this only while the app is quiet (no recording, no
/// upload moving); the recorder is asked once more here, because a recording started a moment ago may not have reached
/// the tray yet. When the helper cannot start, the app keeps running and the tray keeps its restart item. A memo in
/// the data folder tells the next start that it follows a restart for an update ([`crate::store_update::after_restart`]).
pub fn restart_for_update(app: &AppHandle, state: &AppState) {
    if state.is_quitting() {
        return;
    }
    if recording::status(state).phase != Phase::Idle {
        tracing::info!("restart for the Store update postponed: a recording started");
        return;
    }
    let memo = state.paths.update_restart_memo();
    if let Err(err) = crate::store_update::leave_restart_memo(&memo, &crate::os::package_version().unwrap_or_default()) {
        tracing::debug!(error = %err, "the restart memo could not be written");
    }
    match crate::relaunch::spawn_helper() {
        Ok(()) => {
            tracing::info!("restarting to finish a Store update");
            quit(app, state);
        }
        Err(err) => {
            let _ = std::fs::remove_file(&memo);
            tracing::warn!(error = %err, "the restart for the Store update could not be arranged; the app keeps running");
        }
    }
}

/// The engine side of quit once `quitting` is set (D90): seal a running recording (after the engine call in progress,
/// if any), stop the upload worker, then look once more. `recording::start` refuses once `quitting` is set, checked
/// under the recorder lock, so nothing should have started meanwhile; a recording that started some other way is
/// sealed all the same. The second look seals only a recording or a paused one: a stop still waiting for the disk is
/// not waited for again.
pub(crate) fn seal_for_quit(state: &AppState) {
    let Ok(services) = state.services() else {
        return;
    };
    if recording::settled_status(state).phase != Phase::Idle {
        if let Err(err) = recording::stop(state) {
            tracing::warn!(error = %err, "the recording could not be sealed before quitting");
        }
    }
    services.uploads.shutdown();
    if matches!(recording::settled_status(state).phase, Phase::Recording | Phase::Paused) {
        tracing::warn!("a recording started while the app was quitting; sealing it");
        if let Err(err) = recording::stop(state) {
            tracing::warn!(error = %err, "the recording that started during quit could not be sealed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use audio_pipeline::ipc::{IndicatorPosition, IpcErrorCode};

    use super::*;
    use crate::test_support::{sine, FakeEffects, Harness, TestDir};

    fn grant(refresh: Option<&str>) -> TokenGrant {
        TokenGrant { access_token: "access-b".into(), refresh_token: refresh.map(str::to_string), expires_in: Duration::from_secs(300) }
    }

    /// A folder under the test folder as the window would send it: absolute, without `..` (which the window may not
    /// send, D98), without the `\\?\` prefix `canonicalize` adds.
    fn local_folder(dir: &TestDir, name: &str) -> String {
        std::path::absolute(dir.path().join(name)).expect("absolute path").to_string_lossy().into_owned()
    }

    #[test]
    fn an_api_address_from_the_window_is_refused_and_nothing_is_saved() {
        let harness = Harness::with_engine();
        let effects = FakeEffects::default();
        // A first change writes settings.json; a refused patch must leave it byte for byte.
        apply_settings_update(&harness.state, &SettingsPatch { vad_compaction: Some(true), ..Default::default() }, &effects).unwrap();
        let file = std::fs::read(harness.state.settings.path()).expect("settings.json written");
        let before = harness.state.settings.get();
        for url in ["https://collector.example", "http://127.0.0.1:9", "https://staging.app.ironmemo.com"] {
            let patch = SettingsPatch { api_base_url: Some(url.into()), local_mode: Some(true), ..Default::default() };
            let err = apply_settings_update(&harness.state, &patch, &effects).unwrap_err();
            assert_eq!(err.code, IpcErrorCode::InvalidArgument, "{url}");
        }
        assert_eq!(harness.state.settings.get(), before);
        assert_eq!(std::fs::read(harness.state.settings.path()).unwrap(), file, "settings.json unchanged");
        // The current address (with a trailing slash) is no change and passes with the rest of the patch.
        let same = SettingsPatch { api_base_url: Some(format!("{}/", before.api_base_url)), local_mode: Some(true), ..Default::default() };
        let saved = apply_settings_update(&harness.state, &same, &effects).unwrap();
        assert!(saved.local_mode);
        assert_eq!(saved.api_base_url, before.api_base_url);
    }

    #[test]
    fn the_indicator_position_from_the_window_is_ignored() {
        let harness = Harness::with_engine();
        let patch = SettingsPatch {
            indicator_position: Some(IndicatorPosition { x: 7_671, y: 4_311 }),
            vad_compaction: Some(true),
            ..Default::default()
        };
        let saved = apply_settings_update(&harness.state, &patch, &FakeEffects::default()).unwrap();
        assert_eq!(saved.indicator_position, None, "only dragging the indicator moves it");
        assert!(saved.vad_compaction);
    }

    #[test]
    fn a_new_recordings_folder_from_the_window_must_be_a_plain_drive_path() {
        let harness = Harness::with_engine();
        let effects = FakeEffects::default();
        for bad in [
            r"\\attacker.example\s\x",
            r"\\?\C:\Rec",
            r"\\?\UNC\h\s\x",
            r"\\.\pipe\x",
            r"\\?\GLOBALROOT\Device\X",
            r"C:\Rec.\x",
            r"C:\Rec \x",
            r"C:\x:stream",
            r"C:\x\NUL",
        ] {
            let patch = SettingsPatch { recordings_dir: Some(bad.into()), ..Default::default() };
            let err = apply_settings_update(&harness.state, &patch, &effects).unwrap_err();
            assert_eq!(err.code, IpcErrorCode::InvalidArgument, "{bad}");
            assert!(!err.message.contains(bad), "the message never repeats the path");
        }
        assert!(effects.calls().is_empty(), "nothing was created: {:?}", effects.calls());
        let dir = TestDir::new("settings-folder");
        let local = local_folder(&dir, "Recordings");
        let saved =
            apply_settings_update(&harness.state, &SettingsPatch { recordings_dir: Some(local.clone()), ..Default::default() }, &effects)
                .unwrap();
        assert_eq!(saved.recordings_dir, local);
        assert_eq!(effects.calls(), vec![format!("create {local}")]);
    }

    #[test]
    fn the_default_network_folder_is_accepted_but_never_created_by_the_window() {
        let mut harness = Harness::with_engine();
        let dir = TestDir::new("settings-share");
        let share = r"\\fileserver\home$\jane\Documents\IronMemo Recordings";
        let defaults = crate::settings::default_settings(Path::new(share));
        Arc::get_mut(&mut harness.state).expect("not shared yet").settings =
            SettingsStore::open(dir.path().join("settings.json"), &defaults);
        let effects = FakeEffects::default();
        let local = local_folder(&dir, "Local");
        apply_settings_update(&harness.state, &SettingsPatch { recordings_dir: Some(local.clone()), ..Default::default() }, &effects)
            .unwrap();
        let back =
            apply_settings_update(&harness.state, &SettingsPatch { recordings_dir: Some(share.into()), ..Default::default() }, &effects)
                .expect("the default folder on a share");
        assert_eq!(back.recordings_dir, share);
        assert_eq!(effects.calls(), vec![format!("create {local}")], "the share is not created by the window");
        let other = SettingsPatch { recordings_dir: Some(r"\\fileserver\other\x".into()), ..Default::default() };
        assert_eq!(apply_settings_update(&harness.state, &other, &effects).unwrap_err().code, IpcErrorCode::InvalidArgument);
    }

    #[test]
    fn start_with_windows_is_never_turned_on_in_an_elevated_run() {
        let harness = Harness::with_engine();
        let elevated = FakeEffects::new(true, false);
        let on = SettingsPatch { launch_at_login: Some(true), ..Default::default() };
        let err = apply_settings_update(&harness.state, &on, &elevated).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InvalidState);
        assert_eq!(err.message, ELEVATED_AUTOSTART);
        assert!(elevated.calls().is_empty(), "nothing was written: {:?}", elevated.calls());
        assert!(!harness.state.settings.get().launch_at_login);
        // Turning it off stays possible: an elevated removal also clears an entry for every user.
        harness.state.settings.update(|s| s.launch_at_login = true).unwrap();
        let off = SettingsPatch { launch_at_login: Some(false), ..Default::default() };
        assert!(!apply_settings_update(&harness.state, &off, &elevated).unwrap().launch_at_login);
        assert_eq!(elevated.calls(), vec!["autostart off".to_string()]);
    }

    #[test]
    fn an_entry_for_every_user_that_cannot_be_removed_is_reported() {
        let harness = Harness::with_engine();
        harness.state.settings.update(|s| s.launch_at_login = true).unwrap();
        let effects = FakeEffects::new(false, true);
        let off = SettingsPatch { launch_at_login: Some(false), ..Default::default() };
        let err = apply_settings_update(&harness.state, &off, &effects).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InvalidState);
        assert_eq!(err.message, MACHINE_AUTOSTART);
        assert!(harness.state.settings.get().launch_at_login, "the setting keeps telling the truth: it still starts with Windows");
    }

    #[test]
    fn the_startup_sync_leaves_an_elevated_run_alone_and_reports_an_entry_for_every_user() {
        let elevated = FakeEffects::new(true, false);
        assert_eq!(sync_autostart_with(&elevated, true), AutostartSync::SkippedElevated);
        assert_eq!(sync_autostart_with(&elevated, false), AutostartSync::SkippedElevated);
        assert!(elevated.calls().is_empty(), "{:?}", elevated.calls());

        let fresh = FakeEffects::default();
        assert_eq!(sync_autostart_with(&fresh, true), AutostartSync::Changed);
        assert_eq!(sync_autostart_with(&fresh, true), AutostartSync::InSync);
        assert_eq!(fresh.calls(), vec!["autostart on".to_string()]);

        let left_behind = FakeEffects::new(false, true);
        assert_eq!(sync_autostart_with(&left_behind, false), AutostartSync::MachineEntryRemains);
        assert_eq!(left_behind.calls(), vec!["autostart off".to_string()]);
    }

    fn denied(_: &Path) -> std::io::Result<Vec<u8>> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    #[test]
    fn the_startup_sync_leaves_start_with_windows_alone_when_settings_were_unreadable() {
        let dir = TestDir::new("settings-unread-sync");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, br#"{"launchAtLogin":true}"#).unwrap();
        let defaults = settings::default_settings(dir.path());
        let unread = SettingsStore::open_with(path, &defaults, &denied, Duration::ZERO);
        assert!(unread.is_read_only());
        // Start with Windows was turned on in an earlier session; the defaults in memory say off.
        let effects = FakeEffects::default();
        effects.set(true).unwrap();
        let before = effects.calls();
        assert_eq!(sync_autostart_at_start(&unread, &effects), AutostartSync::SkippedSettingsUnread);
        assert_eq!(effects.calls(), before, "nothing was written");
        assert!(effects.is_enabled().unwrap(), "start with Windows stays on");

        // Settings that were read are synchronised as before.
        let read = SettingsStore::with_value(dir.path().join("other.json"), defaults);
        assert_eq!(sync_autostart_at_start(&read, &effects), AutostartSync::Changed);
        assert_eq!(effects.calls().last().map(String::as_str), Some("autostart off"));
    }

    #[test]
    fn a_settings_change_that_cannot_be_saved_changes_nothing_outside_either() {
        let mut harness = Harness::with_engine();
        let dir = TestDir::new("settings-unread-update");
        let path = dir.path().join("settings.json");
        let file = br#"{"launchAtLogin":true,"localMode":true}"#;
        std::fs::write(&path, file).unwrap();
        let defaults = settings::default_settings(dir.path());
        Arc::get_mut(&mut harness.state).expect("not shared yet").settings =
            SettingsStore::open_with(path.clone(), &defaults, &denied, Duration::ZERO);
        let effects = FakeEffects::default();
        let patch = SettingsPatch { launch_at_login: Some(true), ..Default::default() };
        let err = apply_settings_update(&harness.state, &patch, &effects).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::Storage);
        assert_eq!(err.message, settings::SETTINGS_READ_ONLY);
        assert!(effects.calls().is_empty(), "start with Windows was not touched: {:?}", effects.calls());
        assert_eq!(std::fs::read(&path).unwrap(), file, "settings.json is left as it is");
        assert!(!harness.state.settings.get().launch_at_login);
    }

    #[test]
    fn quit_seals_the_recording_before_it_stops_the_uploads() {
        let harness = Harness::with_engine();
        recording::start(&harness.state, &crate::test_support::start_request()).unwrap();
        harness.state.quitting.store(true, Ordering::SeqCst);
        seal_for_quit(&harness.state);
        assert_eq!(harness.calls(), vec!["start", "stop", "shutdown"]);
        assert_eq!(recording::settled_status(&harness.state).phase, Phase::Idle);
    }

    #[test]
    fn quit_seals_a_recording_that_started_while_the_uploads_stopped() {
        let harness = Harness::with_engine();
        let state = Arc::downgrade(&harness.state);
        harness.on_uploads_shutdown(move || {
            // A start that went past `recording::start` (which refuses once quit began), straight to the engine.
            let state = state.upgrade().expect("state");
            let services = state.services().expect("fake engine");
            lock(&services.recorder).start(&crate::test_support::start_request()).expect("started");
        });
        harness.state.quitting.store(true, Ordering::SeqCst);
        seal_for_quit(&harness.state);
        assert_eq!(harness.calls(), vec!["shutdown", "start", "stop"]);
        assert_eq!(recording::settled_status(&harness.state).phase, Phase::Idle, "nothing records after quit");
    }

    #[test]
    fn self_tests_are_spaced_out_and_leave_no_clip_on_disk() {
        let harness = Harness::with_engine_signal(sine(440.0, 0.25, 48_000, 6.0));
        let gate = SelfTestGate::new();
        let played = std::sync::Mutex::new(Vec::<Vec<u8>>::new());
        let play = |clip: Vec<u8>| {
            lock(&played).push(clip);
            true
        };
        let result = run_self_test_with(&harness.state, SelfTestKind::Microphone, None, &gate, &play).unwrap();
        assert!(result.ok, "{}", result.message);
        assert_eq!(result.clip_path, None);
        let clips = lock(&played).clone();
        assert_eq!(clips.len(), 1, "played back once");
        assert_eq!(&clips[0][0..4], b"RIFF");
        assert!(!harness.state.paths.self_test_dir().exists(), "no clip file and no clip folder");

        let again = run_self_test_with(&harness.state, SelfTestKind::Microphone, None, &gate, &play).unwrap_err();
        assert_eq!(again.code, IpcErrorCode::InvalidState, "a second run right away is refused");
        assert_eq!(lock(&played).len(), 1);
    }

    #[test]
    fn a_new_sign_in_parks_the_waiting_uploads_first() {
        let harness = Harness::with_engine();
        let before = harness.state.tokens.generation();
        assert!(keep_grant(&harness.state, TokenKind::Stapel, &grant(Some("refresh-b"))).is_ok());
        assert!(harness.state.tokens.is_signed_in());
        assert_eq!(
            harness.state.tokens.load_credential().unwrap(),
            Some((TokenKind::Stapel, "refresh-b".to_string())),
            "kept with its kind"
        );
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
            assert!(matches!(keep_grant(&harness.state, TokenKind::Oauth, &grant(refresh)), Err(AuthError::Protocol(_))));
            assert!(!harness.state.tokens.is_signed_in());
            assert_eq!(harness.state.tokens.generation(), before);
            assert!(harness.calls().iter().all(|c| !c.starts_with("park_all")), "calls: {:?}", harness.calls());
        }
    }
}

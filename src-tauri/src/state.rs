//! Shared state of the running app (managed by Tauri as `Arc<AppState>`). It holds no Tauri handle, so the
//! command logic built on it is tested without a window.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use audio_pipeline::ipc::{AppInfo, IndicatorPosition, IpcError, Phase, RecorderStatus, IPC_VERSION};
use audio_pipeline::EventSink;

use crate::account::AccountCache;
use crate::auth::token_store::TokenStore;
use crate::auth::{AuthManager, OAuthConfig};
use crate::credits::CreditsWatch;
use crate::events::EventMemory;
use crate::paths::Paths;
use crate::services::Services;
use crate::settings::SettingsStore;
use crate::tray_state::ReactorHandle;

/// What a global hotkey does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    /// Stop a running recording; while idle open the record tab (consent is confirmed there).
    StartStop,
    /// Bookmark during a recording.
    Bookmark,
    /// Pause or resume.
    PauseResume,
}

/// Floating indicator bookkeeping.
#[derive(Debug, Default)]
pub struct IndicatorState {
    /// Last position of the full-size indicator (physical pixels), saved to settings when it closes.
    pub position: Mutex<Option<IndicatorPosition>>,
    /// Minimised to the dot.
    pub dot: AtomicBool,
}

/// Everything the commands, tray and hotkeys share.
pub struct AppState {
    /// App data folder.
    pub paths: Paths,
    /// Persisted settings.
    pub settings: SettingsStore,
    /// Audio engine services, or why they are unavailable ("audio engine not linked in this build").
    pub services: Result<Services, IpcError>,
    /// Credentials: the refresh credential with its kind, the access credential, the session-expired flag.
    pub tokens: Arc<TokenStore>,
    /// OAuth client of the fallback sign-in (None = OAuth is not offered; founder answer 13).
    pub oauth: Option<OAuthConfig>,
    /// The sign-in in progress, the sign-in services of this build and what the window may choose from.
    pub auth: AuthManager,
    /// Events to the UI and the tray.
    pub events: Arc<dyn EventSink>,
    /// What `events` delivered last: the status (answered while an engine call holds the recorder, D118) and the active
    /// upload warnings (part of the status a window reads, D91).
    pub memory: Arc<EventMemory>,
    /// Tray and indicator thread.
    pub reactor: ReactorHandle,
    /// Last account numbers fetched from the API.
    pub account: Mutex<AccountCache>,
    /// Credits check during a recording.
    pub credits: CreditsWatch,
    /// Floating indicator.
    pub indicator: IndicatorState,
    /// Registered hotkeys by shortcut id.
    pub hotkeys: Mutex<HashMap<u32, HotkeyAction>>,
    /// Quit is in progress.
    pub quitting: AtomicBool,
    /// The recording started last and the account generation it started under (D75); the lock also serialises the
    /// "upload automatically after Stop" decision (Stop and the end-of-recording watcher).
    pub auto_upload: Mutex<Option<(String, u64)>>,
}

impl AppState {
    /// The engine services, or the error explaining why there are none.
    pub fn services(&self) -> Result<&Services, IpcError> {
        self.services.as_ref().map_err(Clone::clone)
    }

    /// Quit has started.
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }
}

/// Status while nothing records (also the honest answer of a build without the engine).
pub fn idle_status(max_duration_minutes: u32) -> RecorderStatus {
    RecorderStatus {
        phase: Phase::Idle,
        recording_id: None,
        title: None,
        source_label: None,
        source_kind: None,
        microphone_name: None,
        started_at_ms: None,
        elapsed_ms: 0,
        max_duration_ms: u64::from(max_duration_minutes) * 60_000,
        mic_muted: false,
        bookmark_count: 0,
        warnings: Vec::new(),
    }
}

/// Build and contract information.
pub fn app_info() -> AppInfo {
    AppInfo {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        ipc_version: IPC_VERSION,
        os_build: crate::os::os_build(),
        distribution: crate::os::distribution(),
    }
}

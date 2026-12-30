//! IPC contract between the Rust shell (`src-tauri`) and the web UI (`ui/`).
//!
//! FROZEN CONTRACT (stage 6.5, see `docs/06.5-contract-freeze.md`; revision 2 of 2026-12-26 records the
//! founder's answers to open questions 10, 13, 15, 16, 17, 20, 21, 23, 30, 32 and 33; revision 3 of the same day
//! carries sign-in errors in [`LoginState`] after reading the server's sign-in code). Mirrors that must stay in sync:
//! `ui/src/contract/ipc.ts` (TypeScript types + `CommandMap`), `src-tauri/build.rs` (command list for the
//! permission manifest) and `src-tauri/capabilities/*.json` (which window may call what).
//! `scripts/gates/check-ipc-sync.mjs` verifies all of them.
//!
//! Wire format: JSON; struct fields camelCase; plain enums are camelCase strings; tagged unions are noted
//! per type. `Option<T>` is `T | null` in TypeScript (`field?: T` is allowed only in [`SettingsPatch`]).
//! Layout rule for the sync checker: exactly one field or variant per line.

use serde::{Deserialize, Serialize};

use crate::PipelineError;

/// Bumped on any incompatible change of this file (2 = revisions 2 and 3, 2026-12-26; revision 3 kept 2 because no
/// build with revision 2 was released).
pub const IPC_VERSION: u32 = 2;

/// The single event channel; payload = [`AppEvent`].
pub const EVENT_APP: &str = "app-event";

/// All events the shell emits.
pub const EVENTS: &[&str] = &[EVENT_APP];

/// Every command the UI may invoke (Tauri `invoke` names). Result types are listed in [`COMMAND_ARGS`] docs
/// and in `CommandMap` of `ui/src/contract/ipc.ts`.
pub const COMMANDS: &[&str] = &[
    "get_app_info",
    "get_capabilities",
    "get_status",
    "list_sources",
    "list_microphones",
    "start_recording",
    "pause_recording",
    "resume_recording",
    "stop_recording",
    "switch_source",
    "add_bookmark",
    "set_mic_muted",
    "list_recordings",
    "rename_recording",
    "upload_recording",
    "cancel_upload",
    "export_recording",
    "delete_local_recording",
    "open_recordings_folder",
    "get_settings",
    "update_settings",
    "get_account",
    "login",
    "start_login",
    "request_login_code",
    "submit_login_code",
    "cancel_login",
    "logout",
    "copy_consent_notice",
    "run_self_test",
    "show_main_window",
    "hide_main_window",
    "open_link",
    "export_diagnostics",
    "quit_app",
];

/// Rust argument names (snake_case) of every command; the UI passes them camelCase (Tauri converts).
///
/// | command | args -> result |
/// |---|---|
/// | get_app_info | () -> [`AppInfo`] |
/// | get_capabilities | () -> [`PlatformCapabilities`] |
/// | get_status | () -> [`RecorderStatus`] |
/// | list_sources | () -> `Vec<`[`AppSource`]`>` |
/// | list_microphones | () -> `Vec<`[`MicrophoneInfo`]`>` |
/// | start_recording | (request: [`StartRequest`]) -> [`RecordingInfo`] |
/// | pause_recording / resume_recording | () -> [`RecorderStatus`] |
/// | stop_recording | () -> [`RecordingInfo`] |
/// | switch_source | (source: [`SourceSpec`]) -> [`RecorderStatus`] |
/// | add_bookmark | (label: `Option<String>`) -> [`Bookmark`] |
/// | set_mic_muted | (muted: bool) -> [`RecorderStatus`] |
/// | list_recordings | () -> `Vec<`[`RecordingInfo`]`>` |
/// | rename_recording | (id, title) -> [`RecordingInfo`] |
/// | upload_recording / cancel_upload | (id) -> [`RecordingInfo`] |
/// | export_recording | (request: [`ExportRequest`]) -> [`ExportResult`] |
/// | delete_local_recording | (id) -> () |
/// | open_recordings_folder | (id: `Option<String>`) -> () |
/// | get_settings | () -> [`Settings`] |
/// | update_settings | (patch: [`SettingsPatch`]) -> [`Settings`] |
/// | get_account | (refresh: bool) -> [`Account`] |
/// | login | () -> () — the first available browser method ([`LoginMethod::Browser`], else [`LoginMethod::Oauth`]); progress as [`AppEvent::Login`], the result as [`AppEvent::Account`] |
/// | start_login | (method: [`LoginMethod`]) -> [`LoginState`] — `browser` or `oauth`: opens the system browser and waits; `emailCode` is refused (use `request_login_code`) |
/// | request_login_code | (email: String) -> [`LoginState`] — sends a one-time code to the e-mail (phase `codeSent`) |
/// | submit_login_code | (code: String) -> [`LoginState`] — checks the e-mail code, or the second-factor code in phase `twoFactorRequired`; after `succeeded` an [`AppEvent::Account`] follows |
/// | cancel_login | () -> () — stops a pending sign-in of any method |
/// | logout | () -> [`Account`] |
/// | copy_consent_notice | (text) -> () — writes the clipboard and records `noticeCopied` |
/// | run_self_test | (kind: [`SelfTestKind`], device_id: `Option<String>`) -> [`SelfTestResult`] |
/// | show_main_window | (view: `Option<`[`View`]`>`) -> () |
/// | hide_main_window | () -> () |
/// | open_link | (target: [`LinkTarget`]) -> () — fixed URL allowlist in the shell |
/// | export_diagnostics | () -> [`DiagnosticsResult`] — redacted logs, no tokens |
/// | quit_app | () -> () — stops and seals an active recording first |
pub const COMMAND_ARGS: &[(&str, &[&str])] = &[
    ("get_app_info", &[]),
    ("get_capabilities", &[]),
    ("get_status", &[]),
    ("list_sources", &[]),
    ("list_microphones", &[]),
    ("start_recording", &["request"]),
    ("pause_recording", &[]),
    ("resume_recording", &[]),
    ("stop_recording", &[]),
    ("switch_source", &["source"]),
    ("add_bookmark", &["label"]),
    ("set_mic_muted", &["muted"]),
    ("list_recordings", &[]),
    ("rename_recording", &["id", "title"]),
    ("upload_recording", &["id"]),
    ("cancel_upload", &["id"]),
    ("export_recording", &["request"]),
    ("delete_local_recording", &["id"]),
    ("open_recordings_folder", &["id"]),
    ("get_settings", &[]),
    ("update_settings", &["patch"]),
    ("get_account", &["refresh"]),
    ("login", &[]),
    ("start_login", &["method"]),
    ("request_login_code", &["email"]),
    ("submit_login_code", &["code"]),
    ("cancel_login", &[]),
    ("logout", &[]),
    ("copy_consent_notice", &["text"]),
    ("run_self_test", &["kind", "device_id"]),
    ("show_main_window", &["view"]),
    ("hide_main_window", &[]),
    ("open_link", &["target"]),
    ("export_diagnostics", &[]),
    ("quit_app", &[]),
];

// ---------------------------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------------------------

/// Kind of a capture source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceKind {
    /// One application with its child processes.
    ProcessTree,
    /// Everything the output device plays.
    SystemOutput,
    /// A microphone.
    Microphone,
}

/// What to capture. JSON: internally tagged by `kind`, e.g. `{"kind":"processTree","rootPid":1234,...}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum SourceSpec {
    /// One application and all its child processes (per-process loopback, include tree).
    ProcessTree {
        /// Root process id (Chromium/Electron: the process without `--type=`).
        root_pid: u32,
        /// Root process start time (Unix ms) to reject a reused PID; `None` = not checked.
        root_started_at_ms: Option<u64>,
        /// Executable file name, e.g. `Zoom.exe`.
        exe_name: String,
        /// Display label, e.g. `Zoom`.
        label: String,
    },
    /// Everything an output device plays (device loopback). UI label: "Весь звук ПК".
    SystemOutput {
        /// Render endpoint id; `None` = the default device (followed on change).
        device_id: Option<String>,
        /// Display label.
        label: String,
    },
    /// A capture endpoint.
    Microphone {
        /// Capture endpoint id; `None` = the default device of `default_role` (followed on change).
        device_id: Option<String>,
        /// Display label (device friendly name).
        label: String,
        /// Which Windows default microphone `device_id: None` follows (revision 2; absent = communications).
        #[serde(default)]
        default_role: MicrophoneRole,
    },
}

/// Windows keeps two default microphones: the "Default Device" (console role) and the "Default
/// Communication Device" (communications role). Call apps usually take the communications one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MicrophoneRole {
    /// Windows "Default Device" (console / multimedia role).
    Console,
    /// Windows "Default Communication Device" (the founder's default of 2026-12-26, question 20).
    #[default]
    Communications,
}

impl SourceSpec {
    /// Display label.
    pub fn label(&self) -> &str {
        match self {
            SourceSpec::ProcessTree { label, .. } => label,
            SourceSpec::SystemOutput { label, .. } => label,
            SourceSpec::Microphone { label, .. } => label,
        }
    }

    /// Kind of this source.
    pub fn kind(&self) -> SourceKind {
        match self {
            SourceSpec::ProcessTree { .. } => SourceKind::ProcessTree,
            SourceSpec::SystemOutput { .. } => SourceKind::SystemOutput,
            SourceSpec::Microphone { .. } => SourceKind::Microphone,
        }
    }
}

/// Meeting apps the picker recognises (lowercase ids).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KnownApp {
    /// Zoom.exe
    Zoom,
    /// ms-teams.exe (+ msedgewebview2.exe children)
    Teams,
    /// chrome.exe (Google Meet and other web calls; all tabs are captured)
    Chrome,
    /// msedge.exe (all tabs are captured)
    Edge,
    /// Telegram.exe
    Telegram,
    /// WhatsApp desktop
    Whatsapp,
    /// Discord.exe
    Discord,
    /// slack.exe
    Slack,
}

/// Machine-readable remarks the UI turns into hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceNote {
    /// A browser: every tab of this browser is captured, not one tab.
    AllBrowserTabs,
    /// The app has no audio session yet (it may still start playing later).
    NoAudioSession,
    /// The app's call audio does not reach per-process capture (Teams desktop): record system output instead.
    CallAudioNeedsSystemOutput,
    /// Process details are restricted (elevated or protected process).
    AccessLimited,
}

/// One entry of the source picker: an application grouped by its root process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSource {
    /// Root process id.
    pub root_pid: u32,
    /// Root process start time (Unix ms).
    pub root_started_at_ms: Option<u64>,
    /// Executable file name.
    pub exe_name: String,
    /// Display label.
    pub label: String,
    /// Recognised meeting app.
    pub known_app: Option<KnownApp>,
    /// Processes in the tree.
    pub process_count: u32,
    /// At least one process of the tree has an audio session.
    pub has_audio_session: bool,
    /// A session of the tree is active (playing) right now.
    pub playing: bool,
    /// Hints for the UI.
    pub notes: Vec<SourceNote>,
}

/// A capture endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicrophoneInfo {
    /// Endpoint id.
    pub device_id: String,
    /// Friendly name.
    pub name: String,
    /// Windows "Default Device" for capture (console role).
    pub is_default: bool,
    /// Windows "Default Communication Device" for capture (communications role; revision 2).
    pub is_communications_default: bool,
    /// Built into the computer (not USB/Bluetooth).
    pub is_builtin: bool,
    /// Bluetooth device (enumerator BTHENUM / BTHHFENUM), detected from device properties.
    pub is_bluetooth: bool,
    /// Bluetooth Hands-Free endpoint: opening it switches the headset to HFP (narrowband).
    pub is_hands_free: bool,
    /// Shared-mode mix rate.
    pub sample_rate: u32,
    /// Shared-mode channel count.
    pub channels: u16,
}

/// Per-process capture availability on this OS build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessCaptureSupport {
    /// Build >= 20348 (documented minimum).
    Official,
    /// Build 19041..20347: allowed only after a passing self-test.
    Experimental,
    /// Not available: only system output can be captured.
    Unavailable,
}

/// What this machine can capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCapabilities {
    /// OS build number (Windows: from RtlGetVersion).
    pub os_build: u32,
    /// Per-process capture availability.
    pub process_capture: ProcessCaptureSupport,
    /// Device (system output) loopback works.
    pub system_output_capture: bool,
    /// The app runs in a remote desktop session (RDP, Citrix, AVD): microphone redirection may be off
    /// (revision 2, question 17).
    pub remote_session: bool,
}

// ---------------------------------------------------------------------------------------------
// Recording
// ---------------------------------------------------------------------------------------------

/// Start a recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRequest {
    /// Remote side ("them"): an app tree or system output.
    pub source: SourceSpec,
    /// Microphone endpoint id; `None` = default device of `microphone_role`.
    pub microphone_id: Option<String>,
    /// Which Windows default microphone `microphone_id: None` follows (revision 2, question 20; the shell
    /// replaces it with the saved setting).
    #[serde(default)]
    pub microphone_role: MicrophoneRole,
    /// Record the microphone channel at all.
    pub record_microphone: bool,
    /// The user ticked "I have informed all participants and have their consent". Must be true.
    pub consent_confirmed: bool,
    /// The user copied the notice text before starting.
    pub notice_copied: bool,
    /// Optional title; default = source label + local date-time.
    pub title: Option<String>,
}

/// Recorder phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// Not recording.
    Idle,
    /// Opening sources.
    Starting,
    /// Capturing.
    Recording,
    /// Paused; the timeline does not advance.
    Paused,
    /// Sealing segments.
    Stopping,
}

/// Warning codes (the UI localises by code; `message` is an English fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WarningCode {
    /// Remote channel is digital silence while the mic has speech (watchdog).
    SilenceFromSource,
    /// The app's session meter shows sound but capture is silent (DRM or app routing, e.g. Teams).
    SourceSilentWhilePlaying,
    /// The captured app exited; the mic keeps recording.
    SourceExited,
    /// An audio device changed; capture was reopened.
    DeviceChanged,
    /// The microphone disappeared.
    MicrophoneLost,
    /// The microphone delivers silence for a long time (muted at the device or OS).
    MicrophoneSilent,
    /// Free disk space is low.
    LowDisk,
    /// Credits may not cover processing of this recording.
    LowCredits,
    /// Another app holds the device exclusively.
    ExclusiveMode,
    /// A Bluetooth headset microphone is in use (HFP: narrowband audio for everyone).
    BluetoothMic,
    /// The duration cap is near.
    DurationLimitSoon,
    /// The duration cap was reached; recording stopped.
    DurationLimitReached,
    /// Speakers (not headphones) are in use: the remote voice may leak into the mic channel.
    SpeakerEcho,
    /// No network: upload waits.
    Offline,
    /// Upload failed and needs attention.
    UploadFailed,
    /// Per-process capture is not available on this build; system output is used.
    ProcessCaptureUnavailable,
    /// The output recorded as "Весь звук ПК" is muted in Windows: the other side is recorded as silence
    /// (revision 2, question 15).
    OutputMuted,
    /// The Windows volume of the recorded output is low: the other side is recorded quieter; the app
    /// compensates within a limit (revision 2, question 16).
    LowOutputVolume,
    /// The microphone overloads before the app (clipping): lower the microphone level (revision 2, question 21).
    MicrophoneClipping,
    /// The recordings disk stopped answering; audio may be lost until it answers again (revision 2, question 32).
    DiskNotResponding,
}

/// A warning raised (or cleared) during recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Warning {
    /// Code.
    pub code: WarningCode,
    /// English fallback text (never contains tokens or personal data).
    pub message: String,
    /// Recording position (ms, pauses excluded) when raised.
    pub at_ms: u64,
    /// `false` = the condition cleared.
    pub active: bool,
}

/// Live state of the recorder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatus {
    /// Phase.
    pub phase: Phase,
    /// Current recording id.
    pub recording_id: Option<String>,
    /// Current title.
    pub title: Option<String>,
    /// Remote source label.
    pub source_label: Option<String>,
    /// Remote source kind.
    pub source_kind: Option<SourceKind>,
    /// Microphone name (None = mic not recorded).
    pub microphone_name: Option<String>,
    /// Start time (Unix ms).
    pub started_at_ms: Option<i64>,
    /// Recorded duration, pauses excluded.
    pub elapsed_ms: u64,
    /// Auto-stop limit.
    pub max_duration_ms: u64,
    /// Microphone channel muted.
    pub mic_muted: bool,
    /// Bookmarks so far.
    pub bookmark_count: u32,
    /// Active warnings.
    pub warnings: Vec<Warning>,
}

/// A bookmark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bookmark {
    /// Position in recorded audio (ms, pauses excluded).
    pub at_ms: u64,
    /// Optional label.
    pub label: Option<String>,
    /// Wall-clock creation time (Unix ms).
    pub created_at_ms: i64,
}

/// Lifecycle of a stored recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordingState {
    /// Being recorded.
    Recording,
    /// Paused.
    Paused,
    /// Left open by a crash and repaired at startup.
    Interrupted,
    /// Finished; stored locally only.
    SavedLocal,
    /// Waiting in the upload queue.
    Queued,
    /// Upload in progress.
    Uploading,
    /// Uploaded and verified.
    Uploaded,
    /// Upload refused or failed permanently; needs a user action.
    Failed,
}

/// A stored recording as shown in history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingInfo {
    /// UUID.
    pub id: String,
    /// Title.
    pub title: String,
    /// Creation time (Unix ms).
    pub created_at_ms: i64,
    /// Recorded duration (ms).
    pub duration_ms: u64,
    /// Bytes on disk.
    pub bytes: u64,
    /// Speech duration from the VAD map (ms).
    pub speech_ms: Option<u64>,
    /// Remote source label.
    pub source_label: String,
    /// Remote source kind.
    pub source_kind: SourceKind,
    /// Lifecycle state.
    pub state: RecordingState,
    /// Server recording id after upload.
    pub remote_id: Option<String>,
    /// Last error text.
    pub last_error: Option<String>,
    /// Consent was confirmed before start.
    pub consent_confirmed: bool,
    /// The notice was copied.
    pub notice_copied: bool,
    /// Number of segment files.
    pub segment_count: u32,
    /// Bookmarks.
    pub bookmarks: Vec<Bookmark>,
}

/// Live audio levels (dBFS, floor -100), about 15 per second.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Levels {
    /// Microphone RMS.
    pub me_rms_db: f32,
    /// Microphone peak.
    pub me_peak_db: f32,
    /// Remote RMS.
    pub them_rms_db: f32,
    /// Remote peak.
    pub them_peak_db: f32,
}

/// Upload progress of one recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadProgress {
    /// Recording id.
    pub recording_id: String,
    /// Bytes accepted so far.
    pub sent_bytes: u64,
    /// Total bytes.
    pub total_bytes: u64,
    /// Current state.
    pub state: RecordingState,
    /// Human-readable detail (retry reason, server message).
    pub message: Option<String>,
}

/// Local export format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportFormat {
    /// Single Ogg Opus file (segments joined, no re-encode).
    Opus,
    /// 48 kHz 16-bit stereo WAV (decoded).
    Wav,
    /// 48 kHz stereo MP3, 128 kbps CBR (decoded, re-encoded via LAME 3.100, D149 Rev 5).
    Mp3,
}

/// Export a recording into `<recordings dir>/exports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    /// Recording id.
    pub recording_id: String,
    /// Format.
    pub format: ExportFormat,
}

/// Exported file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    /// Recording id.
    pub recording_id: String,
    /// Absolute path of the file.
    pub path: String,
    /// File size.
    pub bytes: u64,
    /// Format.
    pub format: ExportFormat,
}

// ---------------------------------------------------------------------------------------------
// Settings, account, self-test, misc
// ---------------------------------------------------------------------------------------------

/// UI language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Language {
    /// Follow the OS.
    Auto,
    /// English.
    En,
    /// Russian.
    Ru,
}

/// Global hotkeys (accelerator strings like `Ctrl+Alt+Shift+R`; empty = disabled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hotkeys {
    /// Start / stop recording.
    pub start_stop: String,
    /// Add bookmark.
    pub bookmark: String,
    /// Pause / resume.
    pub pause_resume: String,
}

/// Floating indicator position (physical pixels, virtual-screen coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndicatorPosition {
    /// Left.
    pub x: i32,
    /// Top.
    pub y: i32,
}

/// Persisted settings. Privacy defaults: auto-upload OFF, launch at login OFF; the indicator cannot be hidden.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// UI language.
    pub language: Language,
    /// Folder for new recordings.
    pub recordings_dir: String,
    /// Auto-stop limit (60..=480).
    pub max_duration_minutes: u32,
    /// Segment length (10..=60).
    pub segment_seconds: u32,
    /// Compact long silences in the upload copy (local file untouched).
    pub vad_compaction: bool,
    /// Upload automatically after Stop (default false).
    pub auto_upload_after_stop: bool,
    /// Start with Windows (default false).
    pub launch_at_login: bool,
    /// Last indicator position.
    pub indicator_position: Option<IndicatorPosition>,
    /// Global hotkeys.
    pub hotkeys: Hotkeys,
    /// Preferred microphone id; empty = system default (see `default_microphone_role`).
    pub microphone_id: String,
    /// Which Windows default microphone "system default" follows (revision 2, question 20).
    pub default_microphone_role: MicrophoneRole,
    /// Prefer the built-in microphone over a Bluetooth headset mic.
    pub prefer_builtin_microphone: bool,
    /// Work without an account (record + export only).
    pub local_mode: bool,
    /// IronMemo API origin.
    pub api_base_url: String,
    /// Onboarding finished.
    pub onboarding_completed: bool,
    /// Result of the per-process capture self-test on experimental builds (None = not run).
    pub process_capture_self_test: Option<bool>,
    /// Computed on every read, never taken from a patch: the recordings folder lets every user of this PC
    /// read or change files (Users, Everyone or Authenticated Users in its ACL; revision 2, question 33).
    pub recordings_dir_shared: bool,
}

/// Partial settings update: absent fields stay unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    /// UI language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<Language>,
    /// Folder for new recordings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recordings_dir: Option<String>,
    /// Auto-stop limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_minutes: Option<u32>,
    /// Segment length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_seconds: Option<u32>,
    /// Upload-copy silence compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_compaction: Option<bool>,
    /// Auto-upload after Stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_upload_after_stop: Option<bool>,
    /// Start with Windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_at_login: Option<bool>,
    /// Indicator position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indicator_position: Option<IndicatorPosition>,
    /// Global hotkeys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotkeys: Option<Hotkeys>,
    /// Preferred microphone id ("" = default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microphone_id: Option<String>,
    /// Which Windows default microphone "system default" follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_microphone_role: Option<MicrophoneRole>,
    /// Prefer built-in microphone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_builtin_microphone: Option<bool>,
    /// Local mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_mode: Option<bool>,
    /// API origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base_url: Option<String>,
    /// Onboarding finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_completed: Option<bool>,
    /// Self-test result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_capture_self_test: Option<bool>,
}

/// Account snapshot (never contains tokens).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// A refresh token is stored and valid.
    pub signed_in: bool,
    /// Local mode is on.
    pub local_mode: bool,
    /// At least one sign-in method works (`login_methods` is not empty).
    pub login_available: bool,
    /// Sign-in methods the person may choose from, in display order (revision 2, question 13).
    pub login_methods: Vec<LoginMethod>,
    /// The stored sign-in expired (the refresh token was refused): sign in again (revision 2, question 30).
    pub session_expired: bool,
    /// E-mail.
    pub email: Option<String>,
    /// Plan name.
    pub plan: Option<String>,
    /// Remaining credits.
    pub credits_balance: Option<f64>,
    /// Free-plan cap per recording (seconds).
    pub free_cap_seconds: Option<u32>,
    /// Credits per minute of audio.
    pub credits_per_minute: Option<f64>,
    /// When the numbers were fetched (Unix ms).
    pub checked_at_ms: Option<i64>,
}

/// How the person signs in (revision 2, question 13: browser confirmation and the e-mail code are offered
/// side by side; OAuth with a loopback redirect is the fallback while the server's OAuth endpoint is absent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginMethod {
    /// Confirm in the browser where the person is signed in to IronMemo (server QR `login_request`).
    Browser,
    /// A one-time code sent to the e-mail, typed into the app.
    EmailCode,
    /// OAuth 2.0 with PKCE and a loopback redirect (fallback).
    Oauth,
}

/// Phase of a pending sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginPhase {
    /// The browser was opened; waiting for the person to confirm there.
    WaitingForBrowser,
    /// The code was sent; waiting for `submit_login_code`.
    CodeSent,
    /// The e-mail code was accepted and the account asks for its second factor: an authenticator or backup code,
    /// typed into `submit_login_code` (revision 3).
    TwoFactorRequired,
    /// Signed in; an [`AppEvent::Account`] follows.
    Succeeded,
    /// Refused or failed; `error` says why.
    Failed,
    /// The confirmation link or the code expired before it was used.
    Expired,
    /// Stopped by `cancel_login`, a new sign-in or sign-out.
    Cancelled,
}

/// Why a sign-in step did not go through (revision 3). The UI shows its own text for each; `message` in
/// [`LoginState`] is only an English fallback, and the server's own text is never passed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LoginError {
    /// The e-mail address is empty or not an address.
    InvalidEmail,
    /// The code is wrong; `attempts_remaining` says how many tries are left.
    InvalidCode,
    /// The code expired; a new one may be requested.
    CodeExpired,
    /// Too many wrong codes; `retry_after_ms` says when to try again.
    TooManyAttempts,
    /// Too many codes requested; `retry_after_ms` says when to try again.
    RateLimited,
    /// The person declined the sign-in in the browser.
    Declined,
    /// The browser confirmation expired before it was used.
    LinkExpired,
    /// The browser confirmation did not reach this app (the server tied it to another device).
    DeviceMismatch,
    /// The browser was signed in as a guest, not to an IronMemo account.
    GuestAccount,
    /// The account is disabled.
    AccountDisabled,
    /// The server does not create new accounts right now.
    RegistrationClosed,
    /// The account must first finish a step on the website (a password change or two-factor setup).
    FinishOnWeb,
    /// The server does not offer this sign-in method right now.
    Unavailable,
    /// No connection to the server.
    Network,
    /// Any other answer.
    Unexpected,
}

/// Progress of a sign-in (never contains tokens, codes or cookies).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginState {
    /// Method.
    pub method: LoginMethod,
    /// Phase.
    pub phase: LoginPhase,
    /// When the pending link or code stops working (Unix ms).
    pub expires_at_ms: Option<i64>,
    /// E-mail the code went to (`emailCode` only; the server may mask part of it).
    pub email: Option<String>,
    /// A new code may be requested, or a locked step tried again, after this time (Unix ms).
    pub retry_after_ms: Option<i64>,
    /// English fallback text for `error`.
    pub message: Option<String>,
    /// Why the last step did not go through; in `codeSent` and `twoFactorRequired` the person may try again
    /// (revision 3).
    pub error: Option<LoginError>,
    /// Tries left for the current code (revision 3).
    pub attempts_remaining: Option<u32>,
    /// Digits in the expected code: the e-mail code, or the authenticator code in `twoFactorRequired` (revision 3).
    pub code_length: Option<u8>,
}

impl LoginState {
    /// A state with only the method and the phase set (revision 3).
    pub fn new(method: LoginMethod, phase: LoginPhase) -> Self {
        Self {
            method,
            phase,
            expires_at_ms: None,
            email: None,
            retry_after_ms: None,
            message: None,
            error: None,
            attempts_remaining: None,
            code_length: None,
        }
    }
}

/// Self-test kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SelfTestKind {
    /// 5 s microphone test; writes a local WAV clip.
    Microphone,
    /// The app plays its own tone and captures its own process (per-process loopback check).
    ProcessLoopback,
    /// Device loopback check while the app plays its own tone.
    SystemLoopback,
}

/// Self-test outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfTestResult {
    /// Kind.
    pub kind: SelfTestKind,
    /// Passed.
    pub ok: bool,
    /// Measured RMS (dBFS).
    pub rms_db: f32,
    /// Measured peak (dBFS).
    pub peak_db: f32,
    /// Dominant frequency for tone tests.
    pub peak_hz: Option<f32>,
    /// Test duration.
    pub duration_ms: u64,
    /// Local WAV clip (microphone test).
    pub clip_path: Option<String>,
    /// English fallback text.
    pub message: String,
}

/// Screens of the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum View {
    /// Source picker / recording.
    Home,
    /// Recordings.
    History,
    /// Settings.
    Settings,
    /// First-run onboarding.
    Onboarding,
}

/// Links the shell may open in the system browser (fixed allowlist, no free-form URLs).
/// JSON: internally tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum LinkTarget {
    /// IronMemo web app home.
    WebApp,
    /// One uploaded recording in the web app.
    Recording {
        /// Server recording id.
        remote_id: String,
    },
    /// Pricing / credits.
    Pricing,
    /// Privacy policy.
    Privacy,
    /// Terms of service.
    Terms,
    /// Help center.
    Help,
    /// Windows Settings > Privacy > Microphone (`ms-settings:privacy-microphone`; revision 2, question 10).
    MicrophonePrivacySettings,
}

/// Tray icon state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayState {
    /// Ready.
    Idle,
    /// Recording (red).
    Recording,
    /// Paused.
    Paused,
    /// Uploading.
    Uploading,
    /// Offline with queued uploads.
    Offline,
    /// Needs attention.
    Error,
}

/// Build and contract information.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    /// App version (Cargo package version).
    pub app_version: String,
    /// [`IPC_VERSION`].
    pub ipc_version: u32,
    /// OS build number.
    pub os_build: u32,
    /// `nsis` | `msi` | `msix` | `dev`.
    pub distribution: String,
}

/// Diagnostics bundle written for support (redacted: no tokens, no OAuth codes, no audio).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsResult {
    /// Absolute path of the zip.
    pub path: String,
    /// Size.
    pub bytes: u64,
}

/// Events on [`EVENT_APP`]. JSON: adjacently tagged, `{"type":"levels","data":{...}}`; unit variants have
/// no `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "camelCase")]
pub enum AppEvent {
    /// Audio levels (~15 Hz while recording or testing).
    Levels(Levels),
    /// Recorder status changed (phase, timer each second, warnings).
    Status(RecorderStatus),
    /// A warning was raised or cleared.
    Warning(Warning),
    /// Upload progress.
    UploadProgress(UploadProgress),
    /// Re-read the history list.
    RecordingsChanged,
    /// Re-read the source list.
    SourcesChanged,
    /// Re-read the microphone list.
    MicrophonesChanged,
    /// Tray state changed.
    Tray(TrayState),
    /// Account changed (login finished, logout, credits refreshed).
    Account(Account),
    /// Show a screen (tray menu "History", "Settings").
    Navigate(View),
    /// Sign-in progress (revision 2).
    Login(LoginState),
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// Error codes returned by commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IpcErrorCode {
    /// Not allowed in the current phase.
    InvalidState,
    /// Consent checkbox not confirmed.
    ConsentRequired,
    /// Source cannot be opened.
    SourceUnavailable,
    /// Captured app exited.
    TargetExited,
    /// Device unplugged or default device changed.
    DeviceInvalidated,
    /// Exclusive mode held by another app.
    ExclusiveMode,
    /// Protected audio suspected.
    ProtectedAudio,
    /// Not supported on this build/hardware.
    Unsupported,
    /// Audio format error.
    Format,
    /// Codec error.
    Codec,
    /// Storage error.
    Storage,
    /// Network error.
    Network,
    /// Server refused the upload.
    UploadRejected,
    /// Sign-in required.
    AuthRequired,
    /// Unknown id.
    NotFound,
    /// Bad argument.
    InvalidArgument,
    /// I/O error.
    Io,
    /// Anything else.
    Internal,
}

/// Error payload of a rejected `invoke` (never contains tokens or personal data).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpcError {
    /// Code.
    pub code: IpcErrorCode,
    /// English fallback text.
    pub message: String,
}

impl IpcError {
    /// Build an error.
    pub fn new(code: IpcErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for IpcError {}

impl From<PipelineError> for IpcError {
    fn from(e: PipelineError) -> Self {
        let code = match &e {
            PipelineError::SourceUnavailable(_) => IpcErrorCode::SourceUnavailable,
            PipelineError::TargetExited => IpcErrorCode::TargetExited,
            PipelineError::DeviceInvalidated => IpcErrorCode::DeviceInvalidated,
            PipelineError::ExclusiveMode => IpcErrorCode::ExclusiveMode,
            PipelineError::ProtectedAudioSuspected => IpcErrorCode::ProtectedAudio,
            PipelineError::Unsupported(_) => IpcErrorCode::Unsupported,
            PipelineError::Format(_) => IpcErrorCode::Format,
            PipelineError::Codec(_) => IpcErrorCode::Codec,
            PipelineError::Storage(_) => IpcErrorCode::Storage,
            PipelineError::Network(_) => IpcErrorCode::Network,
            PipelineError::ConsentRequired => IpcErrorCode::ConsentRequired,
            PipelineError::NotFound(_) => IpcErrorCode::NotFound,
            PipelineError::InvalidArgument(_) => IpcErrorCode::InvalidArgument,
            PipelineError::UploadRejected { .. } => IpcErrorCode::UploadRejected,
            PipelineError::AuthRequired => IpcErrorCode::AuthRequired,
            PipelineError::InvalidState(_) => IpcErrorCode::InvalidState,
            PipelineError::Io(_) => IpcErrorCode::Io,
        };
        IpcError::new(code, e.to_string())
    }
}

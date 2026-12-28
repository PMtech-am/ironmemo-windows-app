//! Persisted settings (`settings.json` in the data folder).
//!
//! Defaults are private (docs/03, docs/05 section 3.5): auto-upload OFF, launch at login OFF, compaction OFF,
//! 240-minute cap, the Windows default communications microphone (question 20), built-in microphone preferred over
//! a Bluetooth headset. Loading
//! is tolerant (unknown keys ignored, each bad field falls back to its default, a corrupt file is set aside as
//! `settings.json.corrupt`); writes are atomic (temporary file + rename). A file that exists but cannot be read (held
//! open by another program, access denied) is retried a few times; if it still fails, the defaults are used in memory
//! and nothing is written in that session, so the user's file is never replaced by them (D105).
//!
//! The window may change less than the file may hold ([`screen_ipc_patch`], decisions D97-D99): never the API
//! address, never the indicator position (only dragging the indicator moves it), and a new recordings folder only as
//! a plain drive-letter path (a network path only when it is the default Documents folder).
//!
//! `recordingsDirShared` (revision 2, question 33) is computed, not stored: every read for the window
//! ([`SettingsStore::get`]) and every change looks at the recordings folder's permissions
//! ([`crate::folder_acl::is_shared`]); a patch has no such field and settings.json never holds it (a value found there
//! is ignored and dropped at the next save).

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use audio_pipeline::ipc::{Hotkeys, IpcError, Language, MicrophoneRole, Settings, SettingsPatch};
use audio_pipeline::{MAX_DURATION_MINUTES_DEFAULT, SEGMENT_SECONDS_DEFAULT, SEGMENT_SECONDS_MAX};
use tauri_plugin_global_shortcut::{Code, Modifiers, Shortcut};

use crate::error::invalid_argument;
use crate::util::lock;

/// Default IronMemo API origin (PROTOCOL.md section 1).
pub const DEFAULT_API_BASE_URL: &str = "https://app.ironmemo.com";
/// The only domain an `https` API address may name: this one or a subdomain of it (decision D97).
pub const API_DOMAIN: &str = "ironmemo.com";
/// Allowed auto-stop limits in minutes.
pub const MAX_DURATION_RANGE: RangeInclusive<u32> = 60..=480;
/// Allowed segment lengths in seconds.
pub const SEGMENT_RANGE: RangeInclusive<u32> = 10..=SEGMENT_SECONDS_MAX;
/// Default start/stop hotkey (docs/05 section 8).
pub const DEFAULT_HOTKEY_START_STOP: &str = "Ctrl+Alt+Shift+R";
/// Default bookmark hotkey.
pub const DEFAULT_HOTKEY_BOOKMARK: &str = "Ctrl+Alt+Shift+B";
/// Default pause/resume hotkey.
pub const DEFAULT_HOTKEY_PAUSE_RESUME: &str = "Ctrl+Alt+Shift+P";
/// Longest accepted path or URL string.
const MAX_TEXT_LEN: usize = 1024;
/// Reads of an existing settings.json at start-up before the store gives up for the session (D105).
pub const READ_ATTEMPTS: u32 = 5;
/// Pause between those reads.
pub const READ_RETRY_PAUSE: Duration = Duration::from_millis(200);
/// Why a settings change is refused when settings.json could not be read at start-up (D105).
pub const SETTINGS_READ_ONLY: &str = "settings cannot be saved in this session: settings.json could not be read when IronMemo \
     Recorder started (another program may be using it); restart IronMemo Recorder to try again";

/// Default hotkeys.
pub fn default_hotkeys() -> Hotkeys {
    Hotkeys {
        start_stop: DEFAULT_HOTKEY_START_STOP.to_string(),
        bookmark: DEFAULT_HOTKEY_BOOKMARK.to_string(),
        pause_resume: DEFAULT_HOTKEY_PAUSE_RESUME.to_string(),
    }
}

/// Private defaults; `recordings_dir` is `Documents\IronMemo Recordings` resolved by the caller.
pub fn default_settings(recordings_dir: &Path) -> Settings {
    Settings {
        language: Language::Auto,
        recordings_dir: recordings_dir.to_string_lossy().into_owned(),
        max_duration_minutes: MAX_DURATION_MINUTES_DEFAULT,
        segment_seconds: SEGMENT_SECONDS_DEFAULT,
        vad_compaction: false,
        auto_upload_after_stop: false,
        launch_at_login: false,
        indicator_position: None,
        hotkeys: default_hotkeys(),
        microphone_id: String::new(),
        default_microphone_role: MicrophoneRole::Communications,
        prefer_builtin_microphone: true,
        local_mode: false,
        api_base_url: DEFAULT_API_BASE_URL.to_string(),
        onboarding_completed: false,
        process_capture_self_test: None,
        recordings_dir_shared: false,
    }
}

/// Apply only the fields present in `patch`.
pub fn apply_patch(current: &Settings, patch: &SettingsPatch) -> Settings {
    let mut next = current.clone();
    if let Some(v) = patch.language {
        next.language = v;
    }
    if let Some(v) = &patch.recordings_dir {
        next.recordings_dir = v.trim().to_string();
    }
    if let Some(v) = patch.max_duration_minutes {
        next.max_duration_minutes = v;
    }
    if let Some(v) = patch.segment_seconds {
        next.segment_seconds = v;
    }
    if let Some(v) = patch.vad_compaction {
        next.vad_compaction = v;
    }
    if let Some(v) = patch.auto_upload_after_stop {
        next.auto_upload_after_stop = v;
    }
    if let Some(v) = patch.launch_at_login {
        next.launch_at_login = v;
    }
    if let Some(v) = patch.indicator_position {
        next.indicator_position = Some(v);
    }
    if let Some(v) = &patch.hotkeys {
        next.hotkeys = Hotkeys {
            start_stop: v.start_stop.trim().to_string(),
            bookmark: v.bookmark.trim().to_string(),
            pause_resume: v.pause_resume.trim().to_string(),
        };
    }
    if let Some(v) = &patch.microphone_id {
        next.microphone_id = v.clone();
    }
    if let Some(v) = patch.default_microphone_role {
        next.default_microphone_role = v;
    }
    if let Some(v) = patch.prefer_builtin_microphone {
        next.prefer_builtin_microphone = v;
    }
    if let Some(v) = patch.local_mode {
        next.local_mode = v;
    }
    if let Some(v) = &patch.api_base_url {
        next.api_base_url = normalized_api_base_url(v);
    }
    if let Some(v) = patch.onboarding_completed {
        next.onboarding_completed = v;
    }
    if let Some(v) = patch.process_capture_self_test {
        next.process_capture_self_test = Some(v);
    }
    next
}

/// Windows' own shortcuts, which a global hotkey must never take: switching and closing windows, the window menu,
/// the Start menu, Task Manager and the secure attention sequence.
fn is_system_shortcut(mods: Modifiers, key: Code) -> bool {
    let (ctrl, alt, shift) = (Modifiers::CONTROL, Modifiers::ALT, Modifiers::SHIFT);
    (mods == alt && matches!(key, Code::F4 | Code::Tab | Code::Escape | Code::Space))
        || (mods == (alt | shift) && key == Code::Tab)
        || ((mods == ctrl || mods == (ctrl | shift)) && key == Code::Escape)
        || (mods == (ctrl | alt) && key == Code::Delete)
}

/// Keys that type text on some keyboard layout: the letters, the digit row, punctuation and Space.
fn types_text(key: Code) -> bool {
    use Code::*;
    matches!(
        key,
        KeyA | KeyB
            | KeyC
            | KeyD
            | KeyE
            | KeyF
            | KeyG
            | KeyH
            | KeyI
            | KeyJ
            | KeyK
            | KeyL
            | KeyM
            | KeyN
            | KeyO
            | KeyP
            | KeyQ
            | KeyR
            | KeyS
            | KeyT
            | KeyU
            | KeyV
            | KeyW
            | KeyX
            | KeyY
            | KeyZ
            | Digit0
            | Digit1
            | Digit2
            | Digit3
            | Digit4
            | Digit5
            | Digit6
            | Digit7
            | Digit8
            | Digit9
            | Minus
            | Equal
            | BracketLeft
            | BracketRight
            | Backslash
            | Semicolon
            | Quote
            | Backquote
            | Comma
            | Period
            | Slash
            | IntlBackslash
            | Space
    )
}

/// Parse one accelerator (`Ctrl+Alt+Shift+R`); empty = disabled. A global hotkey takes its key combination away from
/// every other program, so (decision D119):
/// * it needs Ctrl, Alt or the Windows key (`Super`); Shift alone is not enough;
/// * Windows' own shortcuts are refused: Alt+F4, Alt+Tab, Alt+Shift+Tab, Alt+Esc, Alt+Space, Ctrl+Esc,
///   Ctrl+Shift+Esc, Ctrl+Alt+Del;
/// * Ctrl alone or Alt alone with a letter, a digit, punctuation or Space is refused: these are the editing and menu
///   shortcuts of nearly every program (Ctrl+C/V/X/Z/Y/A/S/P/F/N/O/W/T, Alt+F, ...);
/// * Ctrl+Alt with a letter, a digit or punctuation also needs Shift or the Windows key: AltGr is Ctrl+Alt, so on many
///   keyboard layouts these combinations type characters (`@`, `€`, `{`, `ą`, `ł` ...) that the hotkey would swallow.
///
/// The defaults (Ctrl+Alt+Shift+R/B/P, docs/05 section 8) pass.
pub fn parse_hotkey(accelerator: &str) -> Result<Option<Shortcut>, String> {
    let accelerator = accelerator.trim();
    if accelerator.is_empty() {
        return Ok(None);
    }
    let shortcut = Shortcut::from_str(accelerator).map_err(|e| format!("hotkey {accelerator:?} is not valid: {e}"))?;
    let mods = shortcut.mods & (Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT | Modifiers::SUPER);
    if !mods.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER) {
        return Err(format!("hotkey {accelerator:?} needs Ctrl, Alt or the Windows key (Super)"));
    }
    if is_system_shortcut(mods, shortcut.key) {
        return Err(format!("hotkey {accelerator:?} is a Windows shortcut"));
    }
    if types_text(shortcut.key) && (mods == Modifiers::CONTROL || mods == Modifiers::ALT) {
        return Err(format!("hotkey {accelerator:?} is an editing or menu shortcut of other programs"));
    }
    if types_text(shortcut.key) && shortcut.key != Code::Space && mods == (Modifiers::CONTROL | Modifiers::ALT) {
        return Err(format!("hotkey {accelerator:?} types a character with AltGr on many keyboards; add Shift or the Windows key"));
    }
    Ok(Some(shortcut))
}

/// Every non-empty hotkey passes [`parse_hotkey`] and differs from the others.
pub fn validate_hotkeys(hotkeys: &Hotkeys) -> Result<(), String> {
    let mut seen: Vec<u32> = Vec::new();
    for accelerator in [&hotkeys.start_stop, &hotkeys.bookmark, &hotkeys.pause_resume] {
        if let Some(shortcut) = parse_hotkey(accelerator)? {
            if seen.contains(&shortcut.id()) {
                return Err(format!("hotkey {accelerator:?} is used twice"));
            }
            seen.push(shortcut.id());
        }
    }
    Ok(())
}

/// The API address as stored: trimmed, without trailing slashes.
fn normalized_api_base_url(value: &str) -> String {
    value.trim().trim_end_matches('/').to_string()
}

/// `host` is [`API_DOMAIN`] or a subdomain of it. Whole labels only: `app.ironmemo.com` matches,
/// `evilironmemo.com` and `app.ironmemo.com.evil.example` do not (the URL parser has lower-cased the host and turned
/// non-ASCII names into punycode already, so look-alike letters cannot match either).
fn is_api_host(host: &str) -> bool {
    host == API_DOMAIN || host.strip_suffix(API_DOMAIN).is_some_and(|label| label.len() > 1 && label.ends_with('.'))
}

/// Plain `http` is accepted only for this computer: `localhost`, `127.0.0.1` and `[::1]`.
fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(name) => *name == "localhost",
        url::Host::Ipv4(ip) => *ip == std::net::Ipv4Addr::LOCALHOST,
        url::Host::Ipv6(ip) => *ip == std::net::Ipv6Addr::LOCALHOST,
    }
}

/// Whether this process may talk plain `http://` to a loopback API address (W-R4):
/// always in debug or test builds, and in release builds only under the explicit test mode
/// (`IRONMEMO_TEST_MODE=1` + `.ironmemo-test-data` in `IRONMEMO_DATA_DIR`).
pub fn allow_loopback_api_for_run() -> bool {
    cfg!(any(debug_assertions, test)) || crate::paths::test_mode_of_this_run().is_ok()
}

/// The API address (decision D97, hardened by W-R4): `https` to [`API_DOMAIN`] or a subdomain of it;
/// plain `http` to this computer (`localhost`, `127.0.0.1`, `[::1]`) only when `allow_loopback` is
/// `true` (debug/test builds or explicit release test mode). No credentials, query or fragment.
pub fn validate_api_base_url_with(value: &str, allow_loopback: bool) -> Result<url::Url, String> {
    if value.len() > MAX_TEXT_LEN {
        return Err("API address is too long".to_string());
    }
    let parsed = url::Url::parse(value).map_err(|_| "API address is not a valid URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("API address must not contain credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("API address must not contain a query or fragment".to_string());
    }
    let allowed = match (parsed.scheme(), parsed.host()) {
        ("https", Some(url::Host::Domain(name))) => is_api_host(name),
        ("http", Some(host)) => allow_loopback && is_loopback_host(&host),
        _ => false,
    };
    if !allowed {
        return Err(if allow_loopback {
            format!("API address must be https on {API_DOMAIN} (plain http only to this computer)")
        } else {
            format!("API address must be https on {API_DOMAIN}")
        });
    }
    Ok(parsed)
}

/// The API address for this run (see [`validate_api_base_url_with`] and [`allow_loopback_api_for_run`]).
/// Checked for settings.json at load (a failing value falls back to the default) and for every value before it is
/// saved; the window cannot change the address at all ([`screen_ipc_patch`]).
pub fn validate_api_base_url(value: &str) -> Result<url::Url, String> {
    validate_api_base_url_with(value, allow_loopback_api_for_run())
}

/// Kind of an accepted absolute folder path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    /// `C:\...`: a drive letter.
    Drive,
    /// `\\server\share\...`: a network share.
    Network,
}

/// Who supplies a folder path.
#[derive(Debug, Clone, Copy)]
pub enum FolderSource<'a> {
    /// The window (IPC): a drive-letter path, or a network path only when it equals `default`, the default recordings
    /// folder of this run (Documents redirected to a share by folder redirection).
    Window {
        /// The default recordings folder.
        default: &'a str,
    },
    /// settings.json or the app itself: a drive-letter path or a plain network path (a value the app wrote earlier).
    Stored,
}

/// `name` (one path component) is a reserved device name such as `NUL`, `COM1` or `CONOUT$`, also with an
/// extension or trailing spaces (`nul.txt`, `COM¹ `): Windows maps such names to devices.
fn is_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end_matches(' ').to_uppercase();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let rest: Vec<char> = chars.collect();
    (prefix == "COM" || prefix == "LPT") && matches!(rest.as_slice(), ['0'..='9' | '¹' | '²' | '³'])
}

/// Case-insensitive comparison of two folder paths, ignoring the slash style and trailing separators.
fn same_folder(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}

/// Check a folder path (decision D98). From any source: absolute (`C:\...` or `\\server\share\...`), at most 1024
/// bytes, no control characters; never a `\\?\`, `\\.\` or `\??\` form (they skip the Win32 path rules and reach
/// devices, `\\?\GLOBALROOT` included); no character Windows forbids in names (`< > : " | ? *`, so no alternate
/// data streams); no reserved device name (`NUL`, `COM1`, `CONOUT$` ...). From the window also: no component that
/// ends in a dot or a space (Windows trims some and keeps others, which leaves folders Explorer cannot handle), and
/// a network path only when it is the default folder. The message names the rule, never the path.
pub fn check_folder_path(value: &str, source: FolderSource<'_>) -> Result<FolderKind, String> {
    if value.is_empty() || value.len() > MAX_TEXT_LEN || value.chars().any(char::is_control) {
        return Err("the folder must be an absolute path".to_string());
    }
    let path = value.replace('/', "\\");
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") || path.starts_with(r"\??\") {
        return Err(r"device paths and \\?\ paths are not accepted".to_string());
    }
    let bytes = path.as_bytes();
    let (kind, rest) = if let Some(unc) = path.strip_prefix(r"\\") {
        let mut parts = unc.split('\\');
        if parts.next().unwrap_or_default().is_empty() || parts.next().unwrap_or_default().is_empty() {
            return Err(r"a network folder needs a server and a share (\\server\share)".to_string());
        }
        (FolderKind::Network, unc)
    } else if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        (FolderKind::Drive, &path[3..])
    } else {
        return Err(r"the folder must be an absolute path (C:\... or \\server\share\...)".to_string());
    };
    for name in rest.split('\\').filter(|name| !name.is_empty()) {
        if name.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')) {
            return Err(r#"a folder name must not contain < > : " | ? or *"#.to_string());
        }
        if is_reserved_name(name) {
            return Err("a folder name must not be a reserved device name (CON, NUL, COM1 ...)".to_string());
        }
        if matches!(source, FolderSource::Window { .. }) && (name.ends_with('.') || name.ends_with(' ')) {
            return Err("a folder name must not end with a dot or a space".to_string());
        }
    }
    if let (FolderKind::Network, FolderSource::Window { default }) = (kind, source) {
        if !same_folder(&path, default) {
            return Err("a network folder is accepted only as the default Documents folder".to_string());
        }
    }
    Ok(kind)
}

/// Narrow a patch from the window (IPC) to what the window may change:
/// * `apiBaseUrl` (D97): refused when it differs from the current address. The settings screen has no such field,
///   so only a script would send it, and the address decides where the sign-in and the recordings go.
/// * `indicatorPosition` (D99): dropped. Only dragging the indicator moves it (`indicator.rs` saves the position),
///   and the indicator is kept fully on screen whatever the stored value.
/// * `recordingsDir` (D98): a changed folder must pass [`check_folder_path`] for [`FolderSource::Window`].
pub fn screen_ipc_patch(current: &Settings, patch: &SettingsPatch, default_recordings_dir: &str) -> Result<SettingsPatch, IpcError> {
    let mut patch = patch.clone();
    if patch.api_base_url.as_deref().is_some_and(|url| normalized_api_base_url(url) != current.api_base_url) {
        return Err(invalid_argument("the API address cannot be changed from the window"));
    }
    if patch.indicator_position.take().is_some() {
        tracing::debug!("indicator position from the window ignored: only dragging the indicator moves it");
    }
    if let Some(dir) = patch.recordings_dir.as_deref().map(str::trim).filter(|dir| *dir != current.recordings_dir) {
        check_folder_path(dir, FolderSource::Window { default: default_recordings_dir })
            .map_err(|problem| invalid_argument(format!("recordingsDir is not accepted: {problem}")))?;
    }
    Ok(patch)
}

/// Range and format checks for a complete settings value (used by `update_settings`).
pub fn validate(settings: &Settings) -> Result<(), IpcError> {
    if !MAX_DURATION_RANGE.contains(&settings.max_duration_minutes) {
        return Err(invalid_argument(format!(
            "maxDurationMinutes must be within {}..={}",
            MAX_DURATION_RANGE.start(),
            MAX_DURATION_RANGE.end()
        )));
    }
    if !SEGMENT_RANGE.contains(&settings.segment_seconds) {
        return Err(invalid_argument(format!("segmentSeconds must be within {}..={}", SEGMENT_RANGE.start(), SEGMENT_RANGE.end())));
    }
    if let Err(problem) = check_folder_path(&settings.recordings_dir, FolderSource::Stored) {
        return Err(invalid_argument(format!("recordingsDir is not accepted: {problem}")));
    }
    if settings.microphone_id.len() > MAX_TEXT_LEN || settings.microphone_id.chars().any(char::is_control) {
        return Err(invalid_argument("microphoneId is not valid"));
    }
    validate_api_base_url(&settings.api_base_url).map_err(invalid_argument)?;
    validate_hotkeys(&settings.hotkeys).map_err(invalid_argument)?;
    Ok(())
}

/// Replace out-of-range or malformed values of a loaded file with defaults (never fails).
fn sanitize(mut settings: Settings, defaults: &Settings) -> Settings {
    if !MAX_DURATION_RANGE.contains(&settings.max_duration_minutes) {
        settings.max_duration_minutes = defaults.max_duration_minutes;
    }
    if !SEGMENT_RANGE.contains(&settings.segment_seconds) {
        settings.segment_seconds = defaults.segment_seconds;
    }
    if check_folder_path(&settings.recordings_dir, FolderSource::Stored).is_err() {
        settings.recordings_dir = defaults.recordings_dir.clone();
    }
    if settings.microphone_id.len() > MAX_TEXT_LEN || settings.microphone_id.chars().any(char::is_control) {
        settings.microphone_id = String::new();
    }
    if validate_api_base_url(&settings.api_base_url).is_err() {
        settings.api_base_url = defaults.api_base_url.clone();
    }
    if validate_hotkeys(&settings.hotkeys).is_err() {
        settings.hotkeys = defaults.hotkeys.clone();
    }
    settings
}

/// Settings from JSON text: each known key that has a valid value is applied over `defaults`.
pub fn from_json_lenient(text: &str, defaults: &Settings) -> Option<Settings> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let serde_json::Value::Object(map) = value else {
        return None;
    };
    let mut settings = defaults.clone();
    for (key, field) in map {
        let mut single = serde_json::Map::new();
        single.insert(key, field);
        if let Ok(patch) = serde_json::from_value::<SettingsPatch>(serde_json::Value::Object(single)) {
            settings = apply_patch(&settings, &patch);
        }
    }
    Some(sanitize(settings, defaults))
}

/// Reads a whole file: `std::fs::read`, or a fake in tests.
pub type FileReader<'a> = &'a dyn Fn(&Path) -> std::io::Result<Vec<u8>>;

fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// Load `path`; a missing file gives the defaults, a corrupt one is renamed to `*.corrupt` first, and one that cannot be
/// read gives the defaults too (logged; [`SettingsStore::open`] then also keeps the store read-only).
pub fn load(path: &Path, defaults: &Settings) -> Settings {
    load_with(path, defaults, &read_file, READ_RETRY_PAUSE).unwrap_or_else(|err| {
        tracing::warn!(error = %err, "settings file could not be read; defaults used");
        defaults.clone()
    })
}

/// [`load`] reading through `read`: an error other than NotFound is retried [`READ_ATTEMPTS`] times `pause` apart and
/// returned if it persists (D105).
fn load_with(path: &Path, defaults: &Settings, read: FileReader<'_>, pause: Duration) -> std::io::Result<Settings> {
    let mut attempt = 1;
    let bytes = loop {
        match read(path) {
            Ok(bytes) => break bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(defaults.clone()),
            Err(err) if attempt >= READ_ATTEMPTS => return Err(err),
            Err(err) => {
                tracing::info!(error = %err, attempt, "settings file could not be read; trying again");
                attempt += 1;
                std::thread::sleep(pause);
            }
        }
    };
    Ok(parse_or_set_aside(path, bytes, defaults))
}

/// Settings from the bytes of `path`; unparsable bytes set the file aside as `*.corrupt` and give the defaults.
fn parse_or_set_aside(path: &Path, bytes: Vec<u8>, defaults: &Settings) -> Settings {
    let parsed = String::from_utf8(bytes).ok().and_then(|text| from_json_lenient(&text, defaults));
    if let Some(settings) = parsed {
        return settings;
    }
    let aside = path.with_extension("json.corrupt");
    if std::fs::rename(path, &aside).is_err() {
        tracing::warn!("unreadable settings file could not be set aside");
    } else {
        tracing::warn!("unreadable settings file set aside; defaults restored");
    }
    defaults.clone()
}

/// JSON key of [`Settings::recordings_dir_shared`], which is computed on every read and never written to the file.
pub const COMPUTED_SHARED_KEY: &str = "recordingsDirShared";

/// Whether the recordings folder `dir` is open to the other users of this PC, read now from its permissions.
fn recordings_dir_shared(dir: &str) -> bool {
    crate::folder_acl::is_shared(Path::new(dir))
}

/// The bytes settings.json gets: every setting except the computed [`COMPUTED_SHARED_KEY`].
fn stored_json(settings: &Settings) -> std::io::Result<Vec<u8>> {
    let mut value = serde_json::to_value(settings).map_err(std::io::Error::other)?;
    if let Some(map) = value.as_object_mut() {
        map.remove(COMPUTED_SHARED_KEY);
    }
    serde_json::to_vec_pretty(&value).map_err(std::io::Error::other)
}

/// Atomic write: `settings.json.tmp` then rename over `settings.json`. A missing data folder is created owner-only
/// ([`crate::folder_acl::create_private_dir_all`]).
pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        crate::folder_acl::create_private_dir_all(parent)?;
    }
    let json = stored_json(settings)?;
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// In-memory settings plus their file; every change is persisted before it becomes visible.
pub struct SettingsStore {
    path: PathBuf,
    /// The default recordings folder of this run: the only network folder the window may choose (D98).
    default_recordings_dir: String,
    current: Mutex<Settings>,
    /// settings.json exists but could not be read at start-up (D105): the values are defaults and every change is
    /// refused, so the user's file is never replaced by them. No write bypasses this; one added later must first copy
    /// the unreadable file aside.
    read_only: bool,
}

impl SettingsStore {
    /// Load (or create in memory) the settings at `path`; read-only for the session when the file exists but cannot be
    /// read after [`READ_ATTEMPTS`] tries (D105).
    pub fn open(path: PathBuf, defaults: &Settings) -> Self {
        Self::open_with(path, defaults, &read_file, READ_RETRY_PAUSE)
    }

    /// [`SettingsStore::open`] reading through `read`, `pause` between the tries (tests).
    pub fn open_with(path: PathBuf, defaults: &Settings, read: FileReader<'_>, pause: Duration) -> Self {
        let (current, read_only) = match load_with(&path, defaults, read, pause) {
            Ok(settings) => (settings, false),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    attempts = READ_ATTEMPTS,
                    "settings file could not be read; defaults are used and no change is saved in this session"
                );
                (defaults.clone(), true)
            }
        };
        Self { path, default_recordings_dir: defaults.recordings_dir.clone(), current: Mutex::new(current), read_only }
    }

    /// Wrap an already loaded value (tests); its recordings folder counts as the default one.
    pub fn with_value(path: PathBuf, value: Settings) -> Self {
        Self { path, default_recordings_dir: value.recordings_dir.clone(), current: Mutex::new(value), read_only: false }
    }

    /// settings.json could not be read at start-up: the values are defaults and nothing is saved in this session.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// `Ok` when changes are saved in this session; the error tells why not (D105).
    pub fn writable(&self) -> Result<(), IpcError> {
        if self.read_only {
            tracing::warn!("a settings change was refused: settings.json could not be read at start-up");
            return Err(crate::error::storage(SETTINGS_READ_ONLY));
        }
        Ok(())
    }

    /// The current settings as the window gets them: `recordings_dir_shared` is read now from the recordings folder's
    /// permissions (revision 2, question 33), outside the lock.
    pub fn get(&self) -> Settings {
        let mut settings = self.snapshot();
        settings.recordings_dir_shared = recordings_dir_shared(&settings.recordings_dir);
        settings
    }

    /// The current settings without looking at any folder, for the shell's own frequent reads (the recorder status,
    /// the engine configuration at a start): `recordings_dir_shared` is as last computed, so the window is given
    /// [`SettingsStore::get`].
    pub fn snapshot(&self) -> Settings {
        lock(&self.current).clone()
    }

    /// File location.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The default recordings folder of this run.
    pub fn default_recordings_dir(&self) -> &str {
        &self.default_recordings_dir
    }

    /// Lock for a read-modify-write sequence; finish it with [`SettingsStore::commit`]. The locked value's
    /// `recordings_dir_shared` is read now, so a change that turns out to change nothing still answers with it.
    pub fn lock(&self) -> MutexGuard<'_, Settings> {
        let mut guard = lock(&self.current);
        guard.recordings_dir_shared = recordings_dir_shared(&guard.recordings_dir);
        guard
    }

    /// Persist `next` and make it current (the caller holds the guard from [`SettingsStore::lock`]); refused while the
    /// store is read-only (D105). `recordings_dir_shared` is not saved and not taken from `next`: it is read from the
    /// (possibly new, just created) recordings folder after the save.
    pub fn commit(&self, guard: &mut MutexGuard<'_, Settings>, mut next: Settings) -> Result<Settings, IpcError> {
        self.writable()?;
        save(&self.path, &next).map_err(|e| crate::error::io("settings could not be saved", &e))?;
        next.recordings_dir_shared = recordings_dir_shared(&next.recordings_dir);
        **guard = next.clone();
        Ok(next)
    }

    /// Persist a change computed from the current value.
    pub fn update(&self, change: impl FnOnce(&mut Settings)) -> Result<Settings, IpcError> {
        let mut guard = self.lock();
        let mut next = guard.clone();
        change(&mut next);
        self.commit(&mut guard, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;
    use audio_pipeline::ipc::IndicatorPosition;

    fn defaults() -> Settings {
        default_settings(Path::new(r"D:\Users\Test\Documents\IronMemo Recordings"))
    }

    #[test]
    fn default_settings_are_private() {
        let s = defaults();
        assert!(!s.launch_at_login, "autostart must be off by default");
        assert!(!s.auto_upload_after_stop, "auto-upload must be off by default");
        assert!(!s.vad_compaction);
        assert_eq!(s.max_duration_minutes, 240);
        assert_eq!(s.segment_seconds, 30);
        assert_eq!(s.microphone_id, "");
        assert!(s.prefer_builtin_microphone);
        assert_eq!(s.default_microphone_role, MicrophoneRole::Communications, "question 20: the communications default");
        assert!(!s.recordings_dir_shared);
        assert!(!s.local_mode);
        assert!(!s.onboarding_completed);
        assert_eq!(s.indicator_position, None);
        assert_eq!(s.process_capture_self_test, None);
        assert_eq!(s.language, Language::Auto);
        assert_eq!(s.api_base_url, DEFAULT_API_BASE_URL);
        assert_eq!(s.hotkeys, default_hotkeys());
        assert!(s.recordings_dir.ends_with("IronMemo Recordings"));
        validate(&s).expect("defaults are valid");
    }

    #[test]
    fn settings_patch_applies_only_present_fields() {
        let base = defaults();
        assert_eq!(apply_patch(&base, &SettingsPatch::default()), base);

        let patch = SettingsPatch { max_duration_minutes: Some(120), language: Some(Language::En), ..Default::default() };
        let next = apply_patch(&base, &patch);
        assert_eq!(next.max_duration_minutes, 120);
        assert_eq!(next.language, Language::En);
        let mut expected = base.clone();
        expected.max_duration_minutes = 120;
        expected.language = Language::En;
        assert_eq!(next, expected, "fields absent from the patch stay unchanged");

        let from_ui: SettingsPatch = serde_json::from_str(r#"{"autoUploadAfterStop":true}"#).unwrap();
        let next = apply_patch(&base, &from_ui);
        let mut expected = base.clone();
        expected.auto_upload_after_stop = true;
        assert_eq!(next, expected);

        let pos: SettingsPatch = serde_json::from_str(r#"{"indicatorPosition":{"x":-1200,"y":40}}"#).unwrap();
        assert_eq!(apply_patch(&base, &pos).indicator_position, Some(IndicatorPosition { x: -1200, y: 40 }));

        let role: SettingsPatch = serde_json::from_str(r#"{"defaultMicrophoneRole":"console"}"#).unwrap();
        assert_eq!(apply_patch(&base, &role).default_microphone_role, MicrophoneRole::Console);
    }

    #[test]
    fn validation_rejects_out_of_range_values() {
        let base = defaults();
        let bad = |patch: SettingsPatch| validate(&apply_patch(&base, &patch)).is_err();
        assert!(bad(SettingsPatch { max_duration_minutes: Some(59), ..Default::default() }));
        assert!(bad(SettingsPatch { max_duration_minutes: Some(481), ..Default::default() }));
        assert!(bad(SettingsPatch { segment_seconds: Some(9), ..Default::default() }));
        assert!(bad(SettingsPatch { segment_seconds: Some(61), ..Default::default() }));
        assert!(bad(SettingsPatch { recordings_dir: Some("relative\\dir".into()), ..Default::default() }));
        assert!(bad(SettingsPatch { recordings_dir: Some(r"\\?\C:\Rec".into()), ..Default::default() }));
        assert!(bad(SettingsPatch { api_base_url: Some("http://app.ironmemo.com".into()), ..Default::default() }));
        assert!(bad(SettingsPatch { api_base_url: Some("https://u:p@app.ironmemo.com".into()), ..Default::default() }));
        assert!(bad(SettingsPatch { api_base_url: Some("https://collector.example".into()), ..Default::default() }));
        let dup = Hotkeys { start_stop: "Ctrl+Alt+Shift+R".into(), bookmark: "ctrl+alt+shift+r".into(), pause_resume: String::new() };
        assert!(bad(SettingsPatch { hotkeys: Some(dup), ..Default::default() }));
        let plain = Hotkeys { start_stop: "R".into(), bookmark: String::new(), pause_resume: String::new() };
        assert!(bad(SettingsPatch { hotkeys: Some(plain), ..Default::default() }));
        // A value settings.json may hold (the window cannot send the address: `screen_ipc_patch`).
        let stored = SettingsPatch {
            api_base_url: Some("http://127.0.0.1:8080/".into()),
            hotkeys: Some(Hotkeys { start_stop: String::new(), bookmark: "Ctrl+Shift+F9".into(), pause_resume: String::new() }),
            ..Default::default()
        };
        let next = apply_patch(&base, &stored);
        assert_eq!(next.api_base_url, "http://127.0.0.1:8080");
        validate(&next).expect("loopback http and a single hotkey are allowed in the file");
    }

    #[test]
    fn the_api_address_is_ironmemo_or_this_computer() {
        for ok in [
            "https://app.ironmemo.com",
            "https://ironmemo.com",
            "https://staging.app.ironmemo.com:8443/api",
            "https://APP.IRONMEMO.COM",
            "http://127.0.0.1:8080",
            "http://localhost:3000",
            "http://[::1]:9000",
        ] {
            assert!(validate_api_base_url(ok).is_ok(), "{ok} must be accepted");
        }
        for bad in [
            "https://collector.example",
            "https://app.ironmemo.com.evil.example",
            "https://evilironmemo.com",
            "https://app.ironmemo.com@evil.example",
            "https://u:p@app.ironmemo.com",
            "https://app.ironmemo.com/?x=1",
            "https://app.ironmemo.com/#f",
            "https://app.ironmemo.com.",
            "https://.ironmemo.com",
            "https://app.іronmemo.com",
            "http://app.ironmemo.com",
            "http://127.0.0.2:8080",
            "http://192.168.1.10",
            "https://127.0.0.1:8443",
            "ftp://app.ironmemo.com",
            "not a url",
        ] {
            assert!(validate_api_base_url(bad).is_err(), "{bad} must be refused");
        }
        // W-R4: release builds outside explicit test mode refuse plain http even to loopback.
        for loopback in ["http://127.0.0.1:8080", "http://localhost:3000", "http://[::1]:9000"] {
            assert!(validate_api_base_url_with(loopback, false).is_err(), "{loopback} must be refused in release");
            assert!(validate_api_base_url_with(loopback, true).is_ok(), "{loopback} must be accepted in test/debug mode");
        }
        assert!(validate_api_base_url_with("https://app.ironmemo.com", false).is_ok());
    }

    #[test]
    fn the_window_cannot_change_the_api_address_or_the_indicator_position() {
        let base = defaults();
        let default_dir = base.recordings_dir.clone();
        for url in ["https://collector.example", "http://127.0.0.1:9", "https://staging.ironmemo.com"] {
            let patch = SettingsPatch { api_base_url: Some(url.into()), ..Default::default() };
            let err = screen_ipc_patch(&base, &patch, &default_dir).unwrap_err();
            assert_eq!(err.code, audio_pipeline::ipc::IpcErrorCode::InvalidArgument, "{url}");
        }
        // Sending the current address (any trailing slash) changes nothing and is not refused.
        let same = SettingsPatch { api_base_url: Some(format!("{DEFAULT_API_BASE_URL}/")), ..Default::default() };
        assert_eq!(screen_ipc_patch(&base, &same, &default_dir).unwrap(), same);
        // The indicator position is dropped: only a drag moves the indicator.
        let pos = SettingsPatch {
            indicator_position: Some(IndicatorPosition { x: 99_999, y: -99_999 }),
            local_mode: Some(true),
            ..Default::default()
        };
        let screened = screen_ipc_patch(&base, &pos, &default_dir).unwrap();
        assert_eq!(screened.indicator_position, None);
        assert_eq!(screened.local_mode, Some(true), "the other fields stay");
        assert_eq!(apply_patch(&base, &screened).indicator_position, None);
    }

    #[test]
    fn folders_from_the_window_must_be_plain_drive_paths() {
        let default = r"\\fileserver\home$\jane\Documents\IronMemo Recordings";
        let window = FolderSource::Window { default };
        for ok in [r"C:\Users\u\Documents\IronMemo Recordings", r"D:\Recordings", "d:/recordings/2026", r"E:\", r"D:\Записи\.hidden"]
        {
            assert_eq!(check_folder_path(ok, window), Ok(FolderKind::Drive), "{ok}");
        }
        assert_eq!(check_folder_path(default, window), Ok(FolderKind::Network), "the default folder on a share");
        assert_eq!(check_folder_path(&default.to_uppercase().replace('\\', "/"), window), Ok(FolderKind::Network));
        for bad in [
            r"\\attacker.example\s\x",
            r"\\attacker.example@SSL\DavWWWRoot\x",
            r"//attacker.example/s/x",
            r"\\?\C:\Rec",
            r"\\?\UNC\h\s\x",
            r"\\.\pipe\x",
            r"\\?\GLOBALROOT\Device\X",
            r"//?/C:/Rec",
            r"//./pipe/x",
            r"\??\C:\Rec",
            r"C:\Rec.\x",
            r"C:\Rec \x",
            r"C:\Rec.",
            r"C:\Rec ",
            r"C:\x:stream",
            r"C:\x\NUL",
            r"C:\x\com1.txt",
            r"C:\x\LPT¹",
            r"C:\x\CONOUT$",
            r"C:\x\a*b",
            r"C:relative",
            r"\rooted",
            "relative\\dir",
            "C:\\line\nbreak",
            "",
        ] {
            assert!(check_folder_path(bad, window).is_err(), "{bad:?} must be refused from the window");
        }
        assert!(check_folder_path(&format!(r"C:\{}", "x".repeat(MAX_TEXT_LEN)), window).is_err());
    }

    #[test]
    fn stored_folders_may_be_network_shares_but_never_device_paths() {
        assert_eq!(check_folder_path(r"\\fileserver\share\IronMemo Recordings", FolderSource::Stored), Ok(FolderKind::Network));
        assert_eq!(check_folder_path(r"D:\Recordings", FolderSource::Stored), Ok(FolderKind::Drive));
        for bad in [r"\\?\C:\Rec", r"\\?\UNC\h\s\x", r"\\.\pipe\x", r"\\?\GLOBALROOT\Device\X", r"C:\x\NUL", r"C:\x:stream", "relative"] {
            assert!(check_folder_path(bad, FolderSource::Stored).is_err(), "{bad:?} must be refused from the file");
        }

        let base = defaults();
        let text = r#"{"recordingsDir":"\\\\?\\C:\\Rec. ","apiBaseUrl":"https://collector.example",
                      "hotkeys":{"startStop":"Ctrl+C","bookmark":"","pauseResume":""}}"#;
        let loaded = from_json_lenient(text, &base).unwrap();
        assert_eq!(loaded.recordings_dir, base.recordings_dir, "a device path in the file falls back to the default");
        assert_eq!(loaded.api_base_url, DEFAULT_API_BASE_URL, "an address outside ironmemo.com falls back to the default");
        assert_eq!(loaded.hotkeys, default_hotkeys(), "a now-refused hotkey falls back to the defaults");

        let share = r#"{"recordingsDir":"\\\\fileserver\\share\\Rec"}"#;
        assert_eq!(from_json_lenient(share, &base).unwrap().recordings_dir, r"\\fileserver\share\Rec", "a share the app wrote stays");
    }

    #[test]
    fn hotkeys_leave_editing_system_and_altgr_combinations_alone() {
        assert!(validate_hotkeys(&default_hotkeys()).is_ok(), "the defaults of docs/05 section 8 stay valid");
        for ok in [
            "Ctrl+Alt+Shift+R",
            "Ctrl+F9",
            "Ctrl+Shift+F9",
            "Alt+Shift+R",
            "Ctrl+Alt+F9",
            "Super+Shift+R",
            "Ctrl+Alt+Super+E",
            "Ctrl+Alt+Space",
        ] {
            assert!(parse_hotkey(ok).unwrap().is_some(), "{ok} must be accepted");
        }
        for bad in [
            "R",
            "Shift+A",
            "Shift+F9",
            "Ctrl+C",
            "ctrl+v",
            "Ctrl+X",
            "Ctrl+Z",
            "Ctrl+Y",
            "Ctrl+A",
            "Ctrl+S",
            "Ctrl+P",
            "Ctrl+F",
            "Ctrl+N",
            "Ctrl+O",
            "Ctrl+W",
            "Ctrl+T",
            "Ctrl+1",
            "Ctrl+Space",
            "Alt+F",
            "Alt+F4",
            "Alt+Tab",
            "Alt+Shift+Tab",
            "Alt+Esc",
            "Alt+Space",
            "Ctrl+Esc",
            "Ctrl+Shift+Esc",
            "Ctrl+Alt+Delete",
            "Ctrl+Alt+E",
            "Ctrl+Alt+Q",
            "Ctrl+Alt+7",
            "Ctrl+Alt+Minus",
        ] {
            assert!(parse_hotkey(bad).is_err(), "{bad} must be refused");
        }
        assert_eq!(parse_hotkey("  ").unwrap(), None, "empty = disabled");
    }

    #[test]
    fn loading_is_tolerant_per_field() {
        let base = defaults();
        let text = r#"{"maxDurationMinutes":"lots","segmentSeconds":45,"autoUploadAfterStop":true,
                      "apiBaseUrl":"ftp://nope","unknownKey":1,"hotkeys":{"startStop":"Ctrl+Alt+Shift+R"}}"#;
        let loaded = from_json_lenient(text, &base).unwrap();
        assert_eq!(loaded.max_duration_minutes, 240, "a field with a wrong type keeps its default");
        assert_eq!(loaded.segment_seconds, 45);
        assert!(loaded.auto_upload_after_stop);
        assert_eq!(loaded.api_base_url, DEFAULT_API_BASE_URL);
        assert_eq!(loaded.hotkeys, default_hotkeys(), "an incomplete hotkeys object is ignored");
        assert!(from_json_lenient("[1,2]", &base).is_none());
        assert!(from_json_lenient("{not json", &base).is_none());
    }

    #[test]
    fn save_then_load_round_trips_and_corrupt_files_are_set_aside() {
        let dir = TestDir::new("settings-roundtrip");
        let path = dir.path().join("settings.json");
        let base = defaults();
        let store = SettingsStore::open(path.clone(), &base);
        assert_eq!(store.get(), base, "missing file gives defaults");
        let saved = store.update(|s| s.local_mode = true).unwrap();
        assert!(saved.local_mode);
        assert_eq!(load(&path, &base), saved);
        assert!(!path.with_extension("json.tmp").exists());

        std::fs::write(&path, b"\xff\xfe garbage").unwrap();
        assert_eq!(load(&path, &base), base);
        assert!(path.with_extension("json.corrupt").exists());
        assert!(!path.exists());
    }

    /// settings.json of an earlier session: start with Windows and local mode on.
    fn saved_file(dir: &TestDir) -> (PathBuf, Settings, Vec<u8>) {
        let path = dir.path().join("settings.json");
        let mut saved = defaults();
        saved.launch_at_login = true;
        saved.local_mode = true;
        save(&path, &saved).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        (path, saved, bytes)
    }

    #[test]
    fn an_unreadable_settings_file_is_retried_then_never_overwritten() {
        let dir = TestDir::new("settings-unreadable");
        let (path, _saved, bytes) = saved_file(&dir);
        let reads = std::sync::atomic::AtomicU32::new(0);
        let denied = |_: &Path| -> std::io::Result<Vec<u8>> {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        };
        let store = SettingsStore::open_with(path.clone(), &defaults(), &denied, Duration::ZERO);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), READ_ATTEMPTS);
        assert!(store.is_read_only());
        assert_eq!(store.get(), defaults(), "the defaults are used in memory");
        let err = store.update(|s| s.onboarding_completed = true).unwrap_err();
        assert_eq!(err.code, audio_pipeline::ipc::IpcErrorCode::Storage);
        assert_eq!(err.message, SETTINGS_READ_ONLY);
        assert_eq!(store.get(), defaults(), "a refused change is not visible either");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "settings.json keeps the user's values");
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn a_settings_file_readable_on_a_later_try_is_loaded() {
        let dir = TestDir::new("settings-busy");
        let (path, saved, _bytes) = saved_file(&dir);
        let reads = std::sync::atomic::AtomicU32::new(0);
        let busy_twice = |p: &Path| -> std::io::Result<Vec<u8>> {
            if reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            std::fs::read(p)
        };
        let store = SettingsStore::open_with(path, &defaults(), &busy_twice, Duration::ZERO);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert!(!store.is_read_only());
        assert_eq!(store.get(), saved);
        assert!(store.update(|s| s.local_mode = false).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_settings_file_held_open_without_sharing_is_left_alone() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TestDir::new("settings-locked");
        let (path, saved, bytes) = saved_file(&dir);
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).expect("exclusive handle");
        let store = SettingsStore::open_with(path.clone(), &defaults(), &read_file, Duration::from_millis(10));
        assert!(store.is_read_only(), "the sharing violation lasted through every try");
        assert!(store.update(|s| s.local_mode = false).is_err());
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(SettingsStore::open(path, &defaults()).get(), saved, "the next start reads the user's values");
    }

    #[cfg(windows)]
    #[test]
    fn recordings_dir_shared_is_computed_not_stored() {
        use crate::folder_acl::{create_dir_with_sddl, create_private_dir_all, current_user_sid};
        let dir = TestDir::new("settings-shared");
        let base = std::path::absolute(dir.path()).expect("absolute path");
        let me = current_user_sid().expect("the account SID");
        // A folder every user of the PC may read in (as one made under D:\ is), made by this test.
        let open = base.join("Open");
        create_dir_with_sddl(&open, &format!("D:PAI(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)")).unwrap();
        let recordings = open.join("IronMemo Recordings");
        let path = base.join("data").join("settings.json");
        let store = SettingsStore::open(path.clone(), &default_settings(&recordings));
        assert!(!store.get().recordings_dir_shared, "no folder yet");

        // Made the plain way, the folder inherits the open permissions: every read reports it at once.
        std::fs::create_dir(&recordings).unwrap();
        assert!(store.get().recordings_dir_shared);
        assert!(store.lock().recordings_dir_shared, "the read-modify-write view too");
        assert_eq!(serde_json::to_value(store.get()).unwrap()[COMPUTED_SHARED_KEY], serde_json::Value::Bool(true), "the window's key");

        // Neither the window nor a change sets it, and settings.json never holds it.
        let patch: SettingsPatch = serde_json::from_str(r#"{"recordingsDirShared":false,"localMode":true}"#).unwrap();
        assert_eq!(patch, SettingsPatch { local_mode: Some(true), ..Default::default() });
        assert!(apply_patch(&store.get(), &patch).recordings_dir_shared);
        let saved = store
            .update(|s| {
                s.recordings_dir_shared = false;
                s.local_mode = true;
            })
            .unwrap();
        assert!(saved.recordings_dir_shared && saved.local_mode);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(COMPUTED_SHARED_KEY), "{text}");
        assert!(text.contains(r#""localMode": true"#), "{text}");

        // The app makes the folder anew: owner-only, so not shared; a file claiming otherwise changes nothing.
        std::fs::remove_dir(&recordings).unwrap();
        create_private_dir_all(&recordings).unwrap();
        assert!(!store.get().recordings_dir_shared);
        std::fs::write(&path, text.replacen('{', r#"{"recordingsDirShared": true,"#, 1)).unwrap();
        let reopened = SettingsStore::open(path.clone(), &default_settings(&recordings));
        assert!(reopened.get().local_mode, "the file was read");
        assert!(!reopened.get().recordings_dir_shared, "its claim was not");
        assert!(!reopened.update(|s| s.recordings_dir_shared = true).unwrap().recordings_dir_shared);
        assert!(!std::fs::read_to_string(&path).unwrap().contains(COMPUTED_SHARED_KEY), "the next save drops the claim");

        // It follows the folder: moved to the open one, it is reported at once by the change itself.
        let moved = reopened.update(|s| s.recordings_dir = open.to_string_lossy().into_owned()).unwrap();
        assert!(moved.recordings_dir_shared);
        assert!(reopened.get().recordings_dir_shared);
        assert_eq!(reopened.snapshot(), moved, "the shell's own reads see the value the change computed");
    }
}

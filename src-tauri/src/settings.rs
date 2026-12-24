//! Persisted settings (`settings.json` in the data folder).
//!
//! Defaults are private (docs/03, docs/05 section 3.5): auto-upload OFF, launch at login OFF, compaction ON,
//! 240-minute cap, system default microphone, built-in microphone preferred over a Bluetooth headset. Loading
//! is tolerant (unknown keys ignored, each bad field falls back to its default, a corrupt file is set aside as
//! `settings.json.corrupt`); writes are atomic (temporary file + rename).

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard};

use audio_pipeline::ipc::{Hotkeys, IpcError, Language, Settings, SettingsPatch};
use audio_pipeline::{MAX_DURATION_MINUTES_DEFAULT, SEGMENT_SECONDS_DEFAULT, SEGMENT_SECONDS_MAX};
use tauri_plugin_global_shortcut::{Modifiers, Shortcut};

use crate::error::invalid_argument;
use crate::util::lock;

/// Default IronMemo API origin (PROTOCOL.md section 1).
pub const DEFAULT_API_BASE_URL: &str = "https://app.ironmemo.com";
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
        vad_compaction: true,
        auto_upload_after_stop: false,
        launch_at_login: false,
        indicator_position: None,
        hotkeys: default_hotkeys(),
        microphone_id: String::new(),
        prefer_builtin_microphone: true,
        local_mode: false,
        api_base_url: DEFAULT_API_BASE_URL.to_string(),
        onboarding_completed: false,
        process_capture_self_test: None,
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
    if let Some(v) = patch.prefer_builtin_microphone {
        next.prefer_builtin_microphone = v;
    }
    if let Some(v) = patch.local_mode {
        next.local_mode = v;
    }
    if let Some(v) = &patch.api_base_url {
        next.api_base_url = v.trim().trim_end_matches('/').to_string();
    }
    if let Some(v) = patch.onboarding_completed {
        next.onboarding_completed = v;
    }
    if let Some(v) = patch.process_capture_self_test {
        next.process_capture_self_test = Some(v);
    }
    next
}

/// Parse one accelerator (`Ctrl+Alt+Shift+R`); empty = disabled. A global hotkey must use a modifier, so a
/// plain key is never taken from other applications.
pub fn parse_hotkey(accelerator: &str) -> Result<Option<Shortcut>, String> {
    let accelerator = accelerator.trim();
    if accelerator.is_empty() {
        return Ok(None);
    }
    let shortcut = Shortcut::from_str(accelerator).map_err(|e| format!("hotkey \"{accelerator}\" is not valid: {e}"))?;
    let modifiers = Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT | Modifiers::SUPER;
    if !shortcut.mods.intersects(modifiers) {
        return Err(format!("hotkey \"{accelerator}\" needs Ctrl, Alt, Shift or Win"));
    }
    Ok(Some(shortcut))
}

/// Every non-empty hotkey parses, uses a modifier and differs from the others.
pub fn validate_hotkeys(hotkeys: &Hotkeys) -> Result<(), String> {
    let mut seen: Vec<u32> = Vec::new();
    for accelerator in [&hotkeys.start_stop, &hotkeys.bookmark, &hotkeys.pause_resume] {
        if let Some(shortcut) = parse_hotkey(accelerator)? {
            if seen.contains(&shortcut.id()) {
                return Err(format!("hotkey \"{accelerator}\" is used twice"));
            }
            seen.push(shortcut.id());
        }
    }
    Ok(())
}

/// `https://host[:port]` (plain `http` only for loopback test servers), no credentials, query or fragment.
pub fn validate_api_base_url(value: &str) -> Result<url::Url, String> {
    if value.len() > MAX_TEXT_LEN {
        return Err("API address is too long".to_string());
    }
    let parsed = url::Url::parse(value).map_err(|_| "API address is not a valid URL".to_string())?;
    let loopback = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    match parsed.scheme() {
        "https" => {}
        "http" if loopback => {}
        _ => return Err("API address must use https".to_string()),
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("API address has no host".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("API address must not contain credentials".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("API address must not contain a query or fragment".to_string());
    }
    Ok(parsed)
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
        return Err(invalid_argument(format!(
            "segmentSeconds must be within {}..={}",
            SEGMENT_RANGE.start(),
            SEGMENT_RANGE.end()
        )));
    }
    if settings.recordings_dir.is_empty()
        || settings.recordings_dir.len() > MAX_TEXT_LEN
        || !Path::new(&settings.recordings_dir).is_absolute()
    {
        return Err(invalid_argument("recordingsDir must be an absolute folder path"));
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
    if settings.recordings_dir.is_empty() || !Path::new(&settings.recordings_dir).is_absolute() {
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

/// Load `path`; a missing file gives the defaults, a corrupt one is renamed to `*.corrupt` first.
pub fn load(path: &Path, defaults: &Settings) -> Settings {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return defaults.clone(),
        Err(err) => {
            tracing::warn!(error = %err, "settings file could not be read; defaults used");
            return defaults.clone();
        }
    };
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

/// Atomic write: `settings.json.tmp` then rename over `settings.json`.
pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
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
    current: Mutex<Settings>,
}

impl SettingsStore {
    /// Load (or create in memory) the settings at `path`.
    pub fn open(path: PathBuf, defaults: &Settings) -> Self {
        let current = load(&path, defaults);
        Self { path, current: Mutex::new(current) }
    }

    /// Wrap an already loaded value (tests).
    pub fn with_value(path: PathBuf, value: Settings) -> Self {
        Self { path, current: Mutex::new(value) }
    }

    /// Snapshot of the current settings.
    pub fn get(&self) -> Settings {
        lock(&self.current).clone()
    }

    /// File location.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lock for a read-modify-write sequence; finish it with [`SettingsStore::commit`].
    pub fn lock(&self) -> MutexGuard<'_, Settings> {
        lock(&self.current)
    }

    /// Persist `next` and make it current (the caller holds the guard from [`SettingsStore::lock`]).
    pub fn commit(&self, guard: &mut MutexGuard<'_, Settings>, next: Settings) -> Result<Settings, IpcError> {
        save(&self.path, &next).map_err(|e| crate::error::io("settings could not be saved", &e))?;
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
        assert!(s.vad_compaction);
        assert_eq!(s.max_duration_minutes, 240);
        assert_eq!(s.segment_seconds, 30);
        assert_eq!(s.microphone_id, "");
        assert!(s.prefer_builtin_microphone);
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
        assert!(bad(SettingsPatch { api_base_url: Some("http://app.ironmemo.com".into()), ..Default::default() }));
        assert!(bad(SettingsPatch { api_base_url: Some("https://u:p@app.ironmemo.com".into()), ..Default::default() }));
        let dup = Hotkeys { start_stop: "Ctrl+Alt+R".into(), bookmark: "ctrl+alt+r".into(), pause_resume: String::new() };
        assert!(bad(SettingsPatch { hotkeys: Some(dup), ..Default::default() }));
        let plain = Hotkeys { start_stop: "R".into(), bookmark: String::new(), pause_resume: String::new() };
        assert!(bad(SettingsPatch { hotkeys: Some(plain), ..Default::default() }));
        let ok = SettingsPatch {
            api_base_url: Some("http://127.0.0.1:8080/".into()),
            hotkeys: Some(Hotkeys { start_stop: String::new(), bookmark: "Ctrl+Shift+F9".into(), pause_resume: String::new() }),
            ..Default::default()
        };
        let next = apply_patch(&base, &ok);
        assert_eq!(next.api_base_url, "http://127.0.0.1:8080");
        validate(&next).expect("loopback http and a single hotkey are allowed");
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
}

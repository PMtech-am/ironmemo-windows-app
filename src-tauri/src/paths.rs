//! Where the app keeps its own files (PROTOCOL.md section 4, as corrected by the driver on 2026-12-23).
//!
//! Data folder (settings.json, outbox.sqlite3, logs): `IRONMEMO_DATA_DIR` when set (tests and portable
//! runs), otherwise Tauri's `app_local_data_dir()` = `%LOCALAPPDATA%\com.ironmemo.recorder\` (identifier
//! based; WebView2 data lives there too). Not `%LOCALAPPDATA%\IronMemo Recorder\`: the per-user NSIS
//! installer puts the program files there, and data must not live inside the install folder. Recordings go
//! to `Settings.recordings_dir` (default `Documents\IronMemo Recordings`). Only our own folders are created
//! or written; nothing else under the profile is read.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Environment override of the data folder.
pub const DATA_DIR_ENV: &str = "IRONMEMO_DATA_DIR";
/// Default recordings folder name under the user's Documents.
pub const RECORDINGS_DIR_NAME: &str = "IronMemo Recordings";

/// The app's data folder and the files in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// Root of the app's own data.
    pub data_dir: PathBuf,
}

impl Paths {
    /// Wrap a resolved data folder.
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir }
    }

    /// `settings.json`.
    pub fn settings_file(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    /// Daily rolling logs.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Crash-safe SQLite journal of recordings and uploads.
    pub fn outbox_file(&self) -> PathBuf {
        self.data_dir.join("outbox.sqlite3")
    }

    /// Clips written by the onboarding microphone test.
    pub fn self_test_dir(&self) -> PathBuf {
        self.data_dir.join("self-test")
    }
}

/// Resolve the data folder: a non-empty `IRONMEMO_DATA_DIR` wins, else the app's local data folder
/// (`app_local_data_dir()`, `%LOCALAPPDATA%\com.ironmemo.recorder`).
pub fn resolve_data_dir(env_override: Option<OsString>, app_local_data: Option<PathBuf>) -> Option<PathBuf> {
    match env_override {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => app_local_data,
    }
}

/// Default recordings folder: `Documents\IronMemo Recordings`, or `<data>\recordings` without a Documents folder.
pub fn default_recordings_dir(documents: Option<PathBuf>, data_dir: &Path) -> PathBuf {
    documents
        .map(|docs| docs.join(RECORDINGS_DIR_NAME))
        .unwrap_or_else(|| data_dir.join("recordings"))
}

/// Exports and diagnostics bundles go to `<recordings dir>\exports`.
pub fn exports_dir(recordings_dir: &Path) -> PathBuf {
    recordings_dir.join("exports")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins_and_empty_is_ignored() {
        let app_local = Some(PathBuf::from(r"C:\Users\U\AppData\Local\com.ironmemo.recorder"));
        assert_eq!(
            resolve_data_dir(Some(OsString::from(r"D:\Data")), app_local.clone()),
            Some(PathBuf::from(r"D:\Data"))
        );
        assert_eq!(resolve_data_dir(Some(OsString::new()), app_local.clone()), app_local);
        assert_eq!(resolve_data_dir(None, app_local.clone()), app_local);
        assert_eq!(resolve_data_dir(None, None), None);
    }

    #[test]
    fn data_files_live_under_the_data_dir() {
        let paths = Paths::new(PathBuf::from(r"D:\Data"));
        assert!(paths.settings_file().ends_with("settings.json"));
        assert!(paths.outbox_file().starts_with(r"D:\Data"));
        assert_eq!(
            default_recordings_dir(None, &paths.data_dir),
            PathBuf::from(r"D:\Data").join("recordings")
        );
        assert_eq!(
            default_recordings_dir(Some(PathBuf::from(r"D:\Docs")), &paths.data_dir),
            PathBuf::from(r"D:\Docs").join(RECORDINGS_DIR_NAME)
        );
        assert_eq!(exports_dir(Path::new(r"D:\Rec")), PathBuf::from(r"D:\Rec").join("exports"));
    }
}

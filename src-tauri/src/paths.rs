//! Where the app keeps its own files (PROTOCOL.md section 4, as corrected by the driver on 2026-12-23).
//!
//! Data folder (settings.json, outbox.sqlite3, logs): `IRONMEMO_DATA_DIR` when set and taken (tests; see the test
//! mode below), otherwise Tauri's `app_local_data_dir()` = `%LOCALAPPDATA%\com.ironmemo.recorder\` (identifier
//! based; WebView2 data lives there too). Not `%LOCALAPPDATA%\IronMemo Recorder\`: the per-user NSIS
//! installer puts the program files there, and data must not live inside the install folder. Recordings go
//! to `Settings.recordings_dir` (default `Documents\IronMemo Recordings`; with `IRONMEMO_DATA_DIR` taken the
//! default is `<data>\recordings`, so a test run writes nothing to the user's Documents). Only our
//! own folders are created or written; nothing else under the profile is read.
//!
//! Release builds take `IRONMEMO_DATA_DIR` (and `IRONMEMO_LOG`, `logging.rs`) only in the explicit test mode
//! (founder answer 35 A of 2026-12-26): `IRONMEMO_TEST_MODE=1` and a file `.ironmemo-test-data` already in the folder
//! `IRONMEMO_DATA_DIR` names, both set up by the test launchers. Otherwise the variable is ignored, the app uses its
//! usual folders, and one warning is logged as soon as logging runs ([`take_ignored_data_dir`]). Debug builds take
//! the variable as before. The rule is the pure [`data_dir_override`] (and [`test_mode`]), which takes "release or
//! not" as a parameter so that the debug test build checks the release rule too.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::util::lock;

/// Environment override of the data folder.
pub const DATA_DIR_ENV: &str = "IRONMEMO_DATA_DIR";
/// Default recordings folder name under the user's Documents.
pub const RECORDINGS_DIR_NAME: &str = "IronMemo Recordings";
/// Environment variable that asks a release build for the explicit test mode.
pub const TEST_MODE_ENV: &str = "IRONMEMO_TEST_MODE";
/// The only value of [`TEST_MODE_ENV`] that asks for it.
pub const TEST_MODE_ON: &str = "1";
/// File that must already be in the folder `IRONMEMO_DATA_DIR` names before a release build uses it.
pub const TEST_DATA_MARKER: &str = ".ironmemo-test-data";
/// This is a release build (compiled without debug assertions): the overrides meant for tests need the test mode.
pub const RELEASE_BUILD: bool = !cfg!(debug_assertions);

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

    /// Left before a restart for a Store update (D145): the version that restarted and when; the next start reads
    /// and removes it.
    pub fn update_restart_memo(&self) -> PathBuf {
        self.data_dir.join("store-update-restart.txt")
    }
}

/// Why a release build is not in the test mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestModeRefusal {
    /// `IRONMEMO_TEST_MODE` is not `1`.
    NotRequested,
    /// `IRONMEMO_DATA_DIR` is not set (or empty).
    NoDataDir,
    /// The folder `IRONMEMO_DATA_DIR` names holds no `.ironmemo-test-data` file.
    NoMarker,
}

impl TestModeRefusal {
    /// The rule that failed, for the log (never the folder: the log says why, not where).
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotRequested => "IRONMEMO_TEST_MODE is not 1",
            Self::NoDataDir => "IRONMEMO_DATA_DIR is not set",
            Self::NoMarker => "the folder IRONMEMO_DATA_DIR names holds no .ironmemo-test-data file",
        }
    }
}

/// The explicit test mode (pure): `test_mode_value` (the value of `IRONMEMO_TEST_MODE`) is exactly `1` and the folder
/// `data_dir` (the value of `IRONMEMO_DATA_DIR`) already holds the marker file, which `has_marker` looks for
/// ([`marker_present`] in the app).
pub fn test_mode(
    test_mode_value: Option<&OsStr>,
    data_dir: Option<&OsStr>,
    has_marker: &dyn Fn(&Path) -> bool,
) -> Result<(), TestModeRefusal> {
    if test_mode_value != Some(OsStr::new(TEST_MODE_ON)) {
        return Err(TestModeRefusal::NotRequested);
    }
    let dir = data_dir.filter(|dir| !dir.is_empty()).ok_or(TestModeRefusal::NoDataDir)?;
    if !has_marker(Path::new(dir)) {
        return Err(TestModeRefusal::NoMarker);
    }
    Ok(())
}

/// The environment overrides meant for tests (`IRONMEMO_DATA_DIR`, `IRONMEMO_LOG`) apply (pure): always in a debug
/// build (`release` false), in a release build only in the [`test_mode`].
pub fn overrides_allowed(
    release: bool,
    test_mode_value: Option<&OsStr>,
    data_dir: Option<&OsStr>,
    has_marker: &dyn Fn(&Path) -> bool,
) -> Result<(), TestModeRefusal> {
    if release {
        test_mode(test_mode_value, data_dir, has_marker)
    } else {
        Ok(())
    }
}

/// What a run does with `IRONMEMO_DATA_DIR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataDirOverride {
    /// Not set, or empty: the app's local data folder.
    Unset,
    /// Taken: this is the data folder.
    Use(PathBuf),
    /// Set, but a release build outside the test mode ignores it.
    Ignored(TestModeRefusal),
}

/// Decide `IRONMEMO_DATA_DIR` (pure): `release` says whether this is a release build, `data_dir` and `test_mode_value`
/// are the values of `IRONMEMO_DATA_DIR` and `IRONMEMO_TEST_MODE`, `has_marker` looks for the marker file.
pub fn data_dir_override(
    release: bool,
    data_dir: Option<&OsStr>,
    test_mode_value: Option<&OsStr>,
    has_marker: &dyn Fn(&Path) -> bool,
) -> DataDirOverride {
    let Some(dir) = data_dir.filter(|dir| !dir.is_empty()) else {
        return DataDirOverride::Unset;
    };
    match overrides_allowed(release, test_mode_value, Some(dir), has_marker) {
        Ok(()) => DataDirOverride::Use(PathBuf::from(dir)),
        Err(refusal) => DataDirOverride::Ignored(refusal),
    }
}

/// `dir` holds the marker file [`TEST_DATA_MARKER`] (a folder of that name does not count).
pub fn marker_present(dir: &Path) -> bool {
    dir.join(TEST_DATA_MARKER).is_file()
}

/// [`test_mode`] of this process: its `IRONMEMO_TEST_MODE` and `IRONMEMO_DATA_DIR`, the marker on disk.
pub fn test_mode_of_this_run() -> Result<(), TestModeRefusal> {
    test_mode(std::env::var_os(TEST_MODE_ENV).as_deref(), std::env::var_os(DATA_DIR_ENV).as_deref(), &marker_present)
}

/// [`data_dir_override`] of this run for the value `env_override`: this build's profile, this process's
/// `IRONMEMO_TEST_MODE`, the marker on disk.
fn data_dir_override_of_this_run(env_override: Option<&OsStr>) -> DataDirOverride {
    data_dir_override(RELEASE_BUILD, env_override, std::env::var_os(TEST_MODE_ENV).as_deref(), &marker_present)
}

/// Why [`resolve_data_dir`] ignored `IRONMEMO_DATA_DIR`, kept until logging runs: the data folder, and with it the log
/// folder, is decided before there is a log to write to.
static IGNORED_DATA_DIR: Mutex<Option<TestModeRefusal>> = Mutex::new(None);

/// Resolve the data folder: a non-empty `IRONMEMO_DATA_DIR` wins (in a release build only in the test mode), else the
/// app's local data folder (`app_local_data_dir()`, `%LOCALAPPDATA%\com.ironmemo.recorder`). An ignored override is
/// remembered for [`take_ignored_data_dir`].
pub fn resolve_data_dir(env_override: Option<OsString>, app_local_data: Option<PathBuf>) -> Option<PathBuf> {
    match data_dir_override_of_this_run(env_override.as_deref()) {
        DataDirOverride::Use(dir) => Some(dir),
        DataDirOverride::Unset => app_local_data,
        DataDirOverride::Ignored(refusal) => {
            *lock(&IGNORED_DATA_DIR) = Some(refusal);
            app_local_data
        }
    }
}

/// Why `IRONMEMO_DATA_DIR` was ignored at start-up, handed out once (`logging::init` logs it as its one warning).
pub fn take_ignored_data_dir() -> Option<TestModeRefusal> {
    lock(&IGNORED_DATA_DIR).take()
}

/// Default recordings folder: `Documents\IronMemo Recordings`, or `<data>\recordings` without a Documents folder.
pub fn default_recordings_dir(documents: Option<PathBuf>, data_dir: &Path) -> PathBuf {
    documents.map(|docs| docs.join(RECORDINGS_DIR_NAME)).unwrap_or_else(|| data_dir.join("recordings"))
}

/// Default recordings folder after the data-folder decision: inside a data folder taken from `IRONMEMO_DATA_DIR`
/// (`<data>\recordings`); otherwise, an ignored override included, `Documents\IronMemo Recordings`.
pub fn default_recordings_dir_after(decision: &DataDirOverride, documents: Option<PathBuf>, data_dir: &Path) -> PathBuf {
    let overridden = matches!(decision, DataDirOverride::Use(_));
    default_recordings_dir(if overridden { None } else { documents }, data_dir)
}

/// Default recordings folder for this run: with a data-folder override this run takes (tests, portable runs; a release
/// build only in the test mode) it stays inside that folder (`<data>\recordings`); otherwise
/// `Documents\IronMemo Recordings`.
pub fn default_recordings_dir_for_run(env_override: Option<&OsStr>, documents: Option<PathBuf>, data_dir: &Path) -> PathBuf {
    default_recordings_dir_after(&data_dir_override_of_this_run(env_override), documents, data_dir)
}

/// Exports and diagnostics bundles go to `<recordings dir>\exports`.
pub fn exports_dir(recordings_dir: &Path) -> PathBuf {
    recordings_dir.join("exports")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn env_override_wins_and_empty_is_ignored() {
        let app_local = Some(PathBuf::from(r"C:\Users\U\AppData\Local\com.ironmemo.recorder"));
        assert_eq!(resolve_data_dir(Some(OsString::from(r"D:\Data")), app_local.clone()), Some(PathBuf::from(r"D:\Data")));
        assert_eq!(resolve_data_dir(Some(OsString::new()), app_local.clone()), app_local);
        assert_eq!(resolve_data_dir(None, app_local.clone()), app_local);
        assert_eq!(resolve_data_dir(None, None), None);
    }

    #[test]
    fn data_files_live_under_the_data_dir() {
        let paths = Paths::new(PathBuf::from(r"D:\Data"));
        assert!(paths.settings_file().ends_with("settings.json"));
        assert!(paths.outbox_file().starts_with(r"D:\Data"));
        assert_eq!(default_recordings_dir(None, &paths.data_dir), PathBuf::from(r"D:\Data").join("recordings"));
        assert_eq!(
            default_recordings_dir(Some(PathBuf::from(r"D:\Docs")), &paths.data_dir),
            PathBuf::from(r"D:\Docs").join(RECORDINGS_DIR_NAME)
        );
        assert_eq!(exports_dir(Path::new(r"D:\Rec")), PathBuf::from(r"D:\Rec").join("exports"));
    }

    #[test]
    fn a_data_override_keeps_recordings_out_of_documents() {
        let data = Path::new(r"D:\Data");
        let docs = Some(PathBuf::from(r"C:\Users\U\Documents"));
        assert_eq!(default_recordings_dir_for_run(Some(OsStr::new(r"D:\Data")), docs.clone(), data), data.join("recordings"));
        assert_eq!(
            default_recordings_dir_for_run(Some(OsStr::new("")), docs.clone(), data),
            PathBuf::from(r"C:\Users\U\Documents").join(RECORDINGS_DIR_NAME)
        );
        assert_eq!(default_recordings_dir_for_run(None, docs, data), PathBuf::from(r"C:\Users\U\Documents").join(RECORDINGS_DIR_NAME));
        assert_eq!(default_recordings_dir_for_run(None, None, data), data.join("recordings"));
    }

    #[test]
    fn release_ignores_the_data_dir_override_without_the_test_mode() {
        let data = Some(OsStr::new(r"D:\Data"));
        let on = Some(OsStr::new(TEST_MODE_ON));
        let marked = |_: &Path| true;
        let unmarked = |_: &Path| false;
        let taken = DataDirOverride::Use(PathBuf::from(r"D:\Data"));
        // Debug builds: as before, whatever the test mode says.
        assert_eq!(data_dir_override(false, data, None, &unmarked), taken);
        assert_eq!(overrides_allowed(false, None, None, &unmarked), Ok(()));
        // Release builds: only IRONMEMO_TEST_MODE=1 together with the marker in that folder.
        assert_eq!(data_dir_override(true, data, None, &marked), DataDirOverride::Ignored(TestModeRefusal::NotRequested));
        for other in ["0", "true", "yes", "on", " 1", "1 ", "01", ""] {
            let value = Some(OsStr::new(other));
            assert_eq!(data_dir_override(true, data, value, &marked), DataDirOverride::Ignored(TestModeRefusal::NotRequested), "{other:?}");
        }
        assert_eq!(data_dir_override(true, data, on, &unmarked), DataDirOverride::Ignored(TestModeRefusal::NoMarker));
        assert_eq!(data_dir_override(true, data, on, &marked), taken);
        // The marker is looked for in the folder IRONMEMO_DATA_DIR names, not anywhere else.
        let looked_in = RefCell::new(Vec::new());
        let looking = |dir: &Path| {
            looked_in.borrow_mut().push(dir.to_path_buf());
            true
        };
        assert_eq!(data_dir_override(true, data, on, &looking), taken);
        assert_eq!(*looked_in.borrow(), vec![PathBuf::from(r"D:\Data")]);
        // Not set or empty: nothing to ignore, the app's local data folder.
        for unset in [None, Some(OsStr::new(""))] {
            assert_eq!(data_dir_override(true, unset, on, &marked), DataDirOverride::Unset);
            assert_eq!(data_dir_override(false, unset, None, &unmarked), DataDirOverride::Unset);
        }
        // An ignored override leaves the recordings in Documents too; a taken one keeps them in the data folder.
        let docs = Some(PathBuf::from(r"C:\Users\U\Documents"));
        let app_data = Path::new(r"C:\Users\U\AppData\Local\com.ironmemo.recorder");
        let ignored = data_dir_override(true, data, None, &marked);
        assert_eq!(
            default_recordings_dir_after(&ignored, docs.clone(), app_data),
            PathBuf::from(r"C:\Users\U\Documents").join(RECORDINGS_DIR_NAME)
        );
        assert_eq!(default_recordings_dir_after(&taken, docs, Path::new(r"D:\Data")), PathBuf::from(r"D:\Data").join("recordings"));
        // The log names the rule that failed.
        assert_eq!(TestModeRefusal::NotRequested.reason(), "IRONMEMO_TEST_MODE is not 1");
        assert!(TestModeRefusal::NoMarker.reason().contains(TEST_DATA_MARKER));
    }

    #[test]
    fn test_mode_needs_the_marker_file() {
        let dir = crate::test_support::TestDir::new("test-mode-marker");
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let on = Some(OsStr::new(TEST_MODE_ON));
        let decide = |folder: &Path| data_dir_override(true, Some(folder.as_os_str()), on, &marker_present);
        let ignored = DataDirOverride::Ignored(TestModeRefusal::NoMarker);
        // A data folder without the marker is not taken by a release build...
        assert!(!marker_present(&data));
        assert_eq!(decide(&data), ignored);
        assert_eq!(test_mode(on, Some(data.as_os_str()), &marker_present), Err(TestModeRefusal::NoMarker));
        // ...nor with a folder of that name, nor with the marker next to the data folder instead of in it.
        std::fs::create_dir(data.join(TEST_DATA_MARKER)).unwrap();
        assert!(!marker_present(&data));
        assert_eq!(decide(&data), ignored);
        std::fs::remove_dir(data.join(TEST_DATA_MARKER)).unwrap();
        std::fs::write(dir.path().join(TEST_DATA_MARKER), b"").unwrap();
        assert_eq!(decide(&data), ignored, "the marker belongs in the data folder itself");
        assert_eq!(decide(&dir.path().join("missing")), ignored, "a folder that does not exist holds no marker");
        // With the file in it (empty is enough), it is.
        std::fs::write(data.join(TEST_DATA_MARKER), b"").unwrap();
        assert!(marker_present(&data));
        assert_eq!(decide(&data), DataDirOverride::Use(data.clone()));
        assert_eq!(test_mode(on, Some(data.as_os_str()), &marker_present), Ok(()));
        // The marker alone is not the test mode, and the test mode needs the data folder it vouches for.
        assert_eq!(
            data_dir_override(true, Some(data.as_os_str()), None, &marker_present),
            DataDirOverride::Ignored(TestModeRefusal::NotRequested)
        );
        assert_eq!(test_mode(None, Some(data.as_os_str()), &marker_present), Err(TestModeRefusal::NotRequested));
        assert_eq!(test_mode(on, None, &marker_present), Err(TestModeRefusal::NoDataDir));
        assert_eq!(test_mode(on, Some(OsStr::new("")), &marker_present), Err(TestModeRefusal::NoDataDir));
    }
}

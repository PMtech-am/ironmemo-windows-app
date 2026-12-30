//! Small operating-system queries for the shell.
//!
//! This package has no `windows` crate dependency (the lock file is frozen, and a new direct dependency would change
//! it), so the Win32 calls it needs are declared directly: `SystemParametersInfoW` (user32),
//! `GetUserDefaultUILanguage`, `GetCurrentProcess` and `CloseHandle` (kernel32), `OpenProcessToken`,
//! `GetTokenInformation` and `RegGetValueW` (advapi32), and `PlaySoundW` (winmm, for the onboarding microphone clip).
//! Calls that need WinRT or larger Win32 structures go through `capture_win`, which has the `windows` crate: the
//! Windows build, the Store update watch and the restart question (D145).

use std::path::Path;

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        pub fn SystemParametersInfoW(ui_action: u32, ui_param: u32, pv_param: *mut c_void, f_win_ini: u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetUserDefaultUILanguage() -> u16;
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        pub fn OpenProcessToken(process: *mut c_void, desired_access: u32, token: *mut *mut c_void) -> i32;
        pub fn GetTokenInformation(token: *mut c_void, class: i32, information: *mut c_void, length: u32, return_length: *mut u32) -> i32;
        pub fn RegGetValueW(
            key: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            value_type: *mut u32,
            data: *mut c_void,
            data_size: *mut u32,
        ) -> i32;
    }

    #[link(name = "winmm")]
    extern "system" {
        pub fn PlaySoundW(psz_sound: *const u16, hmod: *mut c_void, fdw_sound: u32) -> i32;
    }

    pub const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    pub const LANG_RUSSIAN: u16 = 0x19;
    pub const SND_SYNC: u32 = 0x0000;
    pub const SND_NODEFAULT: u32 = 0x0002;
    pub const SND_MEMORY: u32 = 0x0004;
    pub const TOKEN_QUERY: u32 = 0x0008;
    /// `TOKEN_INFORMATION_CLASS::TokenElevation`.
    pub const TOKEN_ELEVATION: i32 = 20;
    /// `HKEY_LOCAL_MACHINE`: `(HKEY)(ULONG_PTR)(LONG)0x80000002`, sign-extended as in the Windows headers.
    pub const HKEY_LOCAL_MACHINE: isize = -2_147_483_646;
    pub const RRF_RT_ANY: u32 = 0x0000_ffff;
    pub const RRF_NOEXPAND: u32 = 0x1000_0000;
    pub const ERROR_SUCCESS: i32 = 0;
    pub const ERROR_FILE_NOT_FOUND: i32 = 2;
}

/// The per-machine Run key (`HKEY_LOCAL_MACHINE`) that a start-with-Windows entry made in an elevated run lands in.
pub const MACHINE_RUN_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";

/// "Show animations in Windows" (Settings > Accessibility > Visual effects); `true` when it cannot be read.
/// The tray pulse follows it (docs/05 section 2).
#[cfg(windows)]
pub fn animations_enabled() -> bool {
    let mut enabled: i32 = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL through `pv_param`, which points to `enabled`
    // owned by this frame; `ui_param` and `f_win_ini` must be 0.
    let ok = unsafe { ffi::SystemParametersInfoW(ffi::SPI_GETCLIENTAREAANIMATION, 0, (&mut enabled as *mut i32).cast(), 0) };
    ok == 0 || enabled != 0
}

/// Animations are assumed on outside Windows.
#[cfg(not(windows))]
pub fn animations_enabled() -> bool {
    true
}

/// The Windows display language is Russian (primary language id 0x19); used for `Language::Auto`.
#[cfg(windows)]
pub fn os_prefers_russian() -> bool {
    // SAFETY: no arguments; returns the user's UI language id.
    let lang = unsafe { ffi::GetUserDefaultUILanguage() };
    lang & 0x03ff == ffi::LANG_RUSSIAN
}

/// English outside Windows.
#[cfg(not(windows))]
pub fn os_prefers_russian() -> bool {
    false
}

/// Play a WAV image from memory on the default output device (the onboarding microphone clip, which is never written
/// to disk, decision D102). Playback runs synchronously on its own thread, which owns the bytes until Windows is done
/// with them (`SND_MEMORY` with `SND_ASYNC` would need the buffer to outlive the call by an unknown time); a later
/// clip stops an earlier one. Returns `false` when the thread could not start; a refused playback is logged.
#[cfg(windows)]
pub fn play_wav_from_memory(clip: Vec<u8>) -> bool {
    let spawned = std::thread::Builder::new().name("self-test-playback".to_string()).spawn(move || {
        // SAFETY: with SND_MEMORY `psz_sound` points to a complete WAV image; `clip` lives on this thread until
        // PlaySoundW returns, and SND_SYNC returns only after playback ended or was stopped; `hmod` must be null.
        let ok =
            unsafe { ffi::PlaySoundW(clip.as_ptr().cast(), std::ptr::null_mut(), ffi::SND_MEMORY | ffi::SND_SYNC | ffi::SND_NODEFAULT) };
        if ok == 0 {
            tracing::warn!("microphone test clip could not be played back");
        }
    });
    spawned.is_ok()
}

/// No playback outside Windows.
#[cfg(not(windows))]
pub fn play_wav_from_memory(_clip: Vec<u8>) -> bool {
    false
}

/// This process runs with an elevated (administrator) token (`TokenElevation`); `false` when that cannot be read.
/// Read once per process: elevation does not change while a process runs.
pub fn process_elevated() -> bool {
    static ELEVATED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ELEVATED.get_or_init(|| read_elevation().unwrap_or(false))
}

#[cfg(windows)]
fn read_elevation() -> Option<bool> {
    let mut token: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing; on success OpenProcessToken writes
    // a token handle owned by this function into `token`, closed below.
    if unsafe { ffi::OpenProcessToken(ffi::GetCurrentProcess(), ffi::TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut elevated: u32 = 0;
    let mut written: u32 = 0;
    // SAFETY: TokenElevation fills a TOKEN_ELEVATION, one DWORD, into `elevated` (4 bytes owned by this frame).
    let ok = unsafe { ffi::GetTokenInformation(token, ffi::TOKEN_ELEVATION, (&mut elevated as *mut u32).cast(), 4, &mut written) };
    // SAFETY: `token` is the handle OpenProcessToken returned above and is closed exactly once.
    unsafe { ffi::CloseHandle(token) };
    (ok != 0).then_some(elevated != 0)
}

#[cfg(not(windows))]
fn read_elevation() -> Option<bool> {
    None
}

/// A value named `name` exists under [`MACHINE_RUN_KEY`] (read only, never written). `false` when it does not or
/// when the key cannot be read.
#[cfg(windows)]
pub fn machine_run_value_exists(name: &str) -> bool {
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let key = wide(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run");
    let value = wide(name);
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call; with null `value_type`, `data` and
    // `data_size` RegGetValueW only reports whether the value exists (no data is copied).
    let status = unsafe {
        ffi::RegGetValueW(
            ffi::HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            ffi::RRF_RT_ANY | ffi::RRF_NOEXPAND,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != ffi::ERROR_SUCCESS && status != ffi::ERROR_FILE_NOT_FOUND {
        tracing::debug!(status, "the per-machine Run key could not be read");
    }
    status == ffi::ERROR_SUCCESS
}

/// No registry outside Windows.
#[cfg(not(windows))]
pub fn machine_run_value_exists(_name: &str) -> bool {
    false
}

/// Windows build number (0 when unknown).
#[cfg(windows)]
pub fn os_build() -> u32 {
    capture_win::os::build()
}

/// 0 outside Windows.
#[cfg(not(windows))]
pub fn os_build() -> u32 {
    0
}

/// Ask the restart question for a waiting Store update (D145); blocks until answered, so it runs on its own thread.
/// `Some(true)`: restart; `Some(false)`: later (also closing the box); `None`: no box could be shown.
#[cfg(windows)]
pub fn ask_restart(texts: &crate::i18n::UpdatePromptTexts) -> Option<bool> {
    use capture_win::dialog::{ask, Choice, Question};
    let question = Question {
        title: texts.title,
        instruction: texts.instruction,
        content: texts.content,
        primary: texts.restart,
        secondary: texts.later,
        fallback: texts.fallback,
    };
    ask(&question).map(|choice| choice == Choice::Primary)
}

/// No question outside Windows.
#[cfg(not(windows))]
pub fn ask_restart(_texts: &crate::i18n::UpdatePromptTexts) -> Option<bool> {
    None
}

/// Call `on_newer(version)` when Windows stages a newer version of the Store package while the app runs (D145). An
/// error (no package identity, not signed by the Store, no catalog) means nothing is watched.
#[cfg(windows)]
pub fn watch_store_staging(on_newer: impl Fn(String) + Send + Sync + 'static) -> Result<(), String> {
    capture_win::store::watch_staging(on_newer)
}

/// Nothing to watch outside Windows.
#[cfg(not(windows))]
pub fn watch_store_staging(_on_newer: impl Fn(String) + Send + Sync + 'static) -> Result<(), String> {
    Err("no Microsoft Store outside Windows".to_string())
}

/// The version of the running package (`1.2.3.0`), read from the package id (D145); `None` without package identity.
#[cfg(windows)]
pub fn package_version() -> Option<String> {
    capture_win::store::current_version()
}

/// No packages outside Windows.
#[cfg(not(windows))]
pub fn package_version() -> Option<String> {
    None
}

/// `nsis` | `msi` | `msix` | `dev`: a value baked in by CI (`IRONMEMO_DISTRIBUTION`) wins; debug builds are
/// `dev`; otherwise it is inferred from where the executable lives.
pub fn distribution() -> String {
    if let Some(baked) = option_env!("IRONMEMO_DISTRIBUTION").filter(|v| !v.is_empty()) {
        return baked.to_string();
    }
    if cfg!(debug_assertions) {
        return "dev".to_string();
    }
    let exe = std::env::current_exe().ok();
    detect_distribution(exe.as_deref()).to_string()
}

/// Packaged (MSIX) apps run from `...\WindowsApps\...`; the NSIS installer leaves `uninstall.exe` next to
/// the executable; everything else is the MSI.
pub fn detect_distribution(exe: Option<&Path>) -> &'static str {
    let Some(exe) = exe else {
        return "msi";
    };
    if exe.to_string_lossy().to_ascii_lowercase().contains("\\windowsapps\\") {
        "msix"
    } else if exe.parent().is_some_and(|dir| dir.join("uninstall.exe").is_file()) {
        "nsis"
    } else {
        "msi"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distribution_is_inferred_from_the_install_location() {
        assert_eq!(detect_distribution(None), "msi");
        assert_eq!(detect_distribution(Some(Path::new(r"C:\Program Files\WindowsApps\IronMemo_1.0_x64\app.exe"))), "msix");
        assert_eq!(detect_distribution(Some(Path::new(r"Z:\no-such-dir\ironmemo-recorder.exe"))), "msi");
        if option_env!("IRONMEMO_DISTRIBUTION").is_none() {
            assert_eq!(distribution(), "dev", "test builds are debug builds");
        }
    }

    #[test]
    fn os_queries_do_not_fail() {
        let _ = animations_enabled();
        let _ = os_prefers_russian();
        #[cfg(windows)]
        assert!(os_build() >= 10_240);
    }

    #[test]
    fn elevation_and_the_machine_run_key_can_be_read() {
        // The token query works on this PC (the value depends on how the test runs) and is cached.
        #[cfg(windows)]
        assert!(read_elevation().is_some(), "TokenElevation could not be read");
        assert_eq!(process_elevated(), process_elevated());
        // Read only: a value name nobody uses is absent (nothing is written to the registry).
        let name = format!("IronMemo Recorder test {}", uuid::Uuid::new_v4().simple());
        assert!(!machine_run_value_exists(&name));
        // A value `reg query` lists there is found, so the key handle and the call are right.
        #[cfg(windows)]
        {
            let listed = std::process::Command::new("reg").args(["query", MACHINE_RUN_KEY]).output().expect("reg.exe runs");
            let text = String::from_utf8_lossy(&listed.stdout).into_owned();
            let first = text
                .lines()
                .filter(|line| line.starts_with("    "))
                .filter_map(|line| line.trim_start().split("    ").next())
                .find(|name| !name.is_empty() && name.is_ascii());
            if let Some(existing) = first {
                assert!(machine_run_value_exists(existing), "a value reg.exe lists under {MACHINE_RUN_KEY} was not found");
            }
        }
    }
}

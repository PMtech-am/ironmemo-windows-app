//! Small operating-system queries for the shell.
//!
//! This package has no `windows` crate dependency (the lock file is frozen), so the three Win32 calls it
//! needs are declared directly: `SystemParametersInfoW` (user32), `GetUserDefaultUILanguage` (kernel32) and
//! `PlaySoundW` (winmm, for the onboarding microphone clip).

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
    }

    #[link(name = "winmm")]
    extern "system" {
        pub fn PlaySoundW(psz_sound: *const u16, hmod: *mut c_void, fdw_sound: u32) -> i32;
    }

    pub const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    pub const LANG_RUSSIAN: u16 = 0x19;
    pub const SND_ASYNC: u32 = 0x0001;
    pub const SND_NODEFAULT: u32 = 0x0002;
    pub const SND_FILENAME: u32 = 0x0002_0000;
}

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

/// Play a WAV file asynchronously on the default output device (onboarding clip playback). Returns `false`
/// when Windows refused to start playback.
#[cfg(windows)]
pub fn play_wav_async(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call (SND_ASYNC copies the name
    // before returning); `hmod` must be null with SND_FILENAME.
    let ok = unsafe {
        ffi::PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), ffi::SND_FILENAME | ffi::SND_ASYNC | ffi::SND_NODEFAULT)
    };
    ok != 0
}

/// No playback outside Windows.
#[cfg(not(windows))]
pub fn play_wav_async(_path: &Path) -> bool {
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
        assert_eq!(
            detect_distribution(Some(Path::new(r"C:\Program Files\WindowsApps\IronMemo_1.0_x64\app.exe"))),
            "msix"
        );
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
}

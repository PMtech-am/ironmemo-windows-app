//! capture-win — Windows (WASAPI) implementation of `audio_pipeline::AudioPlatform` / `CaptureSource`.
//!
//! - [`WindowsAudioPlatform`]: per-process loopback by root PID tree (build-gated, PID-reuse checked),
//!   device loopback of an output device ("system output") that reports the output's mute and volume and
//!   compensates the volume, microphones with both Windows default marks and Bluetooth / built-in flags read
//!   from device properties, session meters for the "plays but capture is silent" detectors and the
//!   audibility of each output, explicit exclusive-mode and device-lost errors, keep-awake, free disk space,
//!   the default output's id and a test tone.
//! - Pure, OS-independent logic (unit-tested without audio hardware): [`apps`] (root-process grouping),
//!   [`classify`] (microphone classes), [`compensation`] (volume compensation of device loopback),
//!   [`convert`] (sample formats, surround-to-stereo fold), [`detect`] (silent-capture and silent-output
//!   detectors), [`hresult`] (HRESULT to error mapping), [`output`] (which output endpoint "Весь звук ПК"
//!   records).

pub mod apps;
pub mod classify;
pub mod compensation;
pub mod convert;
pub mod detect;
pub mod hresult;
pub mod output;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{process_start_time_ms, render, WindowsAudioPlatform};

use audio_pipeline::ipc::ProcessCaptureSupport;
use audio_pipeline::{PROCESS_CAPTURE_MIN_BUILD_EXPERIMENTAL, PROCESS_CAPTURE_MIN_BUILD_OFFICIAL};

/// Map a Windows build number to per-process capture availability.
/// Official from 20348 (documented minimum); 19041..20347 only after a passing self-test; never advertised
/// for Windows 10 22H2 (19045).
pub fn process_capture_support(build: u32) -> ProcessCaptureSupport {
    if build >= PROCESS_CAPTURE_MIN_BUILD_OFFICIAL {
        ProcessCaptureSupport::Official
    } else if build >= PROCESS_CAPTURE_MIN_BUILD_EXPERIMENTAL {
        ProcessCaptureSupport::Experimental
    } else {
        ProcessCaptureSupport::Unavailable
    }
}

/// Decision behind `os::remote_session` (question 17): remote when `GetSystemMetrics(SM_REMOTESESSION)` says
/// so, or when both the local console session id (`GlassSessionId`) and this process's session id are known
/// and differ (a remote session that uses RemoteFX vGPU, which the metric reports as local). An unknown id
/// leaves the metric's answer.
pub fn remote_session_decision(metric_remote: bool, glass_session: Option<u32>, current_session: Option<u32>) -> bool {
    metric_remote || matches!((glass_session, current_session), (Some(glass), Some(current)) if glass != current)
}

/// OS probes: version, local time, Remote Desktop session.
#[cfg(windows)]
pub mod os {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    /// Real `(major, minor, build)` via `RtlGetVersion`. Unlike `GetVersionEx` it is not shimmed by the
    /// application manifest (Tauri's default manifest has no `supportedOS`, so GetVersionEx reports 6.2).
    /// Returns `None` if the call fails.
    pub fn version() -> Option<(u32, u32, u32)> {
        let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
        // SAFETY: `info` is a properly sized OSVERSIONINFOW owned by this frame.
        let status = unsafe { RtlGetVersion(&mut info) };
        if status.is_ok() {
            Some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
        } else {
            None
        }
    }

    /// Build number (0 if unknown).
    pub fn build() -> u32 {
        version().map(|v| v.2).unwrap_or(0)
    }

    /// Local wall-clock time of this PC as `(year, month, day, hour, minute)` (`GetLocalTime`: the time
    /// zone and daylight saving the user set in Windows).
    pub fn local_now() -> (u16, u16, u16, u16, u16) {
        // SAFETY: no arguments; the SYSTEMTIME is returned by value.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
    }

    /// The app runs in a Remote Desktop session (question 17), checked as Microsoft documents in "Detecting the
    /// Remote Desktop Services environment": `GetSystemMetrics(SM_REMOTESESSION)`, and, because that metric
    /// reports a RemoteFX vGPU session as local on Windows 8 and later, the id of this process's session
    /// against the local console session named by
    /// `HKLM\SYSTEM\CurrentControlSet\Control\Terminal Server\GlassSessionId`.
    pub fn remote_session() -> bool {
        use windows::core::w;
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_REMOTESESSION};

        // SAFETY: no pointers; SM_REMOTESESSION is a documented index.
        if unsafe { GetSystemMetrics(SM_REMOTESESSION) } != 0 {
            return true;
        }
        let mut glass: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `glass` and `size` live in this frame; RRF_RT_REG_DWORD limits the value to 4 bytes.
        let read = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!("SYSTEM\\CurrentControlSet\\Control\\Terminal Server"),
                w!("GlassSessionId"),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut glass as *mut u32).cast()),
                Some(&mut size),
            )
        };
        let glass = read.is_ok().then_some(glass);
        let mut current: u32 = 0;
        // SAFETY: `current` lives in this frame.
        let current = unsafe { ProcessIdToSessionId(std::process::id(), &mut current) }.is_ok().then_some(current);
        crate::remote_session_decision(false, glass, current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_follow_the_documented_minimum() {
        assert_eq!(process_capture_support(26_300), ProcessCaptureSupport::Official);
        assert_eq!(process_capture_support(20_348), ProcessCaptureSupport::Official);
        assert_eq!(process_capture_support(20_347), ProcessCaptureSupport::Experimental);
        assert_eq!(process_capture_support(19_045), ProcessCaptureSupport::Experimental);
        assert_eq!(process_capture_support(19_041), ProcessCaptureSupport::Experimental);
        assert_eq!(process_capture_support(19_040), ProcessCaptureSupport::Unavailable);
    }

    #[test]
    fn remote_session_follows_the_documented_checks() {
        assert!(remote_session_decision(true, None, None), "the metric alone is enough");
        assert!(remote_session_decision(true, Some(1), Some(1)), "the metric wins over equal ids");
        assert!(remote_session_decision(false, Some(1), Some(2)), "RemoteFX vGPU: a session other than the console one");
        assert!(!remote_session_decision(false, Some(1), Some(1)), "the console session is local");
        assert!(!remote_session_decision(false, None, Some(2)), "no GlassSessionId: the metric decides");
        assert!(!remote_session_decision(false, Some(1), None), "unknown own session: the metric decides");
    }

    #[cfg(windows)]
    #[test]
    fn remote_session_probe_is_stable() {
        // The value depends on how the tests run (console, RDP, a CI service session); the probe must not
        // panic and must give the same answer twice in a row.
        assert_eq!(os::remote_session(), os::remote_session());
    }

    #[cfg(windows)]
    #[test]
    fn local_time_is_a_plausible_calendar_time() {
        let (year, month, day, hour, minute) = os::local_now();
        assert!((2024..=2100).contains(&year), "year {year}");
        assert!((1..=12).contains(&month) && (1..=31).contains(&day) && hour < 24 && minute < 60);
    }

    #[cfg(windows)]
    #[test]
    fn reads_a_plausible_windows_build() {
        let (major, _minor, build) = os::version().expect("RtlGetVersion");
        assert_eq!(major, 10, "Windows 10/11 report major version 10");
        assert!(build >= 10_240, "implausible build {build}");
    }
}

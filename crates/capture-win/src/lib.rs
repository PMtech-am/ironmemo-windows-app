//! capture-win — Windows (WASAPI) implementation of `audio_pipeline::AudioPlatform` / `CaptureSource`.
//!
//! - [`WindowsAudioPlatform`]: per-process loopback by root PID tree (build-gated, PID-reuse checked),
//!   device loopback of an output device ("system output"), microphones with Bluetooth / built-in flags
//!   read from device properties, session meters for the "plays but capture is silent" detector, explicit
//!   exclusive-mode and device-lost errors, keep-awake, free disk space and a test tone.
//! - Pure, OS-independent logic (unit-tested without audio hardware): [`apps`] (root-process grouping),
//!   [`classify`] (microphone classes), [`convert`] (sample formats, surround-to-stereo fold), [`detect`]
//!   (silent-capture detector), [`hresult`] (HRESULT to error mapping), [`output`] (which output
//!   endpoint "Весь звук ПК" records).

pub mod apps;
pub mod classify;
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

/// OS version probe.
#[cfg(windows)]
pub mod os {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;

    /// Real `(major, minor, build)` via `RtlGetVersion`. Unlike `GetVersionEx` it is not shimmed by the
    /// application manifest (Tauri's default manifest has no `supportedOS`, so GetVersionEx reports 6.2).
    /// Returns `None` if the call fails.
    pub fn version() -> Option<(u32, u32, u32)> {
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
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

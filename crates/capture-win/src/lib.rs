//! capture-win — Windows (WASAPI) implementation of `audio_pipeline::AudioPlatform` / `CaptureSource`.
//!
//! At the contract freeze this crate holds the OS build probe used for capability detection. The capture
//! implementation (per-process loopback by root PID tree, device-loopback fallback, microphones, Bluetooth
//! detection, session meters for the silent-capture detector, explicit exclusive-mode/DRM errors) is added
//! by the capture leaf against the frozen traits.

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
    fn reads_a_plausible_windows_build() {
        let (major, _minor, build) = os::version().expect("RtlGetVersion");
        assert_eq!(major, 10, "Windows 10/11 report major version 10");
        assert!(build >= 10_240, "implausible build {build}");
    }
}

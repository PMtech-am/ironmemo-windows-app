//! Mapping of WASAPI HRESULTs (and session disconnect reasons) to pipeline errors and source health.
//!
//! Pure and platform independent so that every branch is unit-tested. The numeric values come from
//! `audioclient.h` / `winerror.h`; a Windows-only test checks them against the `windows` crate.

use audio_pipeline::{PipelineError, SourceHealth};

/// `AUDCLNT_E_NOT_INITIALIZED`.
pub const AUDCLNT_E_NOT_INITIALIZED: i32 = 0x8889_0001_u32 as i32;
/// `AUDCLNT_E_DEVICE_INVALIDATED`: endpoint unplugged, disabled, or its format changed.
pub const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32 as i32;
/// `AUDCLNT_E_UNSUPPORTED_FORMAT`.
pub const AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32 as i32;
/// `AUDCLNT_E_DEVICE_IN_USE`: another client holds the endpoint in exclusive mode.
pub const AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32 as i32;
/// `AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED`.
pub const AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: i32 = 0x8889_000E_u32 as i32;
/// `AUDCLNT_E_ENDPOINT_CREATE_FAILED`.
pub const AUDCLNT_E_ENDPOINT_CREATE_FAILED: i32 = 0x8889_000F_u32 as i32;
/// `AUDCLNT_E_SERVICE_NOT_RUNNING`: the Windows Audio service is stopped or restarting.
pub const AUDCLNT_E_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32 as i32;
/// `AUDCLNT_E_RESOURCES_INVALIDATED`: buffer resources were invalidated; the stream must be reopened.
pub const AUDCLNT_E_RESOURCES_INVALIDATED: i32 = 0x8889_0026_u32 as i32;
/// `E_NOTFOUND` = `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`: no such endpoint (or no default endpoint).
pub const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;
/// `E_ACCESSDENIED`.
pub const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;

/// Why a WASAPI call failed, reduced to what the engine can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFailure {
    /// The endpoint went away, its format changed or the audio service restarted: reopen the same spec.
    DeviceLost,
    /// Another application holds the endpoint in exclusive mode.
    ExclusiveMode,
    /// The endpoint does not exist (or there is no default endpoint of that kind).
    NotFound,
    /// Windows refused access (privacy settings or policy).
    AccessDenied,
    /// The endpoint refused the stream format.
    UnsupportedFormat,
    /// Any other HRESULT, kept for the message.
    Other(i32),
}

/// Reason passed to `IAudioSessionEvents::OnSessionDisconnected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectCause {
    /// The endpoint was removed.
    DeviceRemoval,
    /// The Windows Audio service stopped.
    ServerShutdown,
    /// The shared-mode format of the endpoint changed.
    FormatChanged,
    /// The Terminal Services session logged off.
    SessionLogoff,
    /// The Terminal Services session was disconnected.
    SessionDisconnected,
    /// The shared session was disconnected to make the endpoint available to an exclusive-mode client.
    ExclusiveModeOverride,
    /// A value this crate does not know.
    Unknown,
}

impl DisconnectCause {
    /// Compact code for storing the cause in an atomic (0 is reserved for "no disconnect").
    pub fn code(self) -> u8 {
        match self {
            DisconnectCause::DeviceRemoval => 1,
            DisconnectCause::ServerShutdown => 2,
            DisconnectCause::FormatChanged => 3,
            DisconnectCause::SessionLogoff => 4,
            DisconnectCause::SessionDisconnected => 5,
            DisconnectCause::ExclusiveModeOverride => 6,
            DisconnectCause::Unknown => 7,
        }
    }

    /// Inverse of [`DisconnectCause::code`]; `None` for 0 ("no disconnect").
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => None,
            1 => Some(DisconnectCause::DeviceRemoval),
            2 => Some(DisconnectCause::ServerShutdown),
            3 => Some(DisconnectCause::FormatChanged),
            4 => Some(DisconnectCause::SessionLogoff),
            5 => Some(DisconnectCause::SessionDisconnected),
            6 => Some(DisconnectCause::ExclusiveModeOverride),
            _ => Some(DisconnectCause::Unknown),
        }
    }

    /// What the disconnect means for the stream, if the cause alone decides it.
    pub fn failure(self) -> Option<AudioFailure> {
        match self {
            DisconnectCause::ExclusiveModeOverride => Some(AudioFailure::ExclusiveMode),
            DisconnectCause::DeviceRemoval
            | DisconnectCause::ServerShutdown
            | DisconnectCause::FormatChanged
            | DisconnectCause::SessionLogoff
            | DisconnectCause::SessionDisconnected => Some(AudioFailure::DeviceLost),
            DisconnectCause::Unknown => None,
        }
    }
}

/// Format an HRESULT the way Windows tools print it, e.g. `0x88890004`.
pub fn hresult_hex(hr: i32) -> String {
    format!("0x{:08X}", hr as u32)
}

/// Classify one HRESULT.
pub fn classify_hresult(hr: i32) -> AudioFailure {
    match hr {
        AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_RESOURCES_INVALIDATED | AUDCLNT_E_SERVICE_NOT_RUNNING => {
            AudioFailure::DeviceLost
        }
        AUDCLNT_E_DEVICE_IN_USE | AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => AudioFailure::ExclusiveMode,
        E_NOTFOUND => AudioFailure::NotFound,
        E_ACCESSDENIED => AudioFailure::AccessDenied,
        AUDCLNT_E_UNSUPPORTED_FORMAT => AudioFailure::UnsupportedFormat,
        other => AudioFailure::Other(other),
    }
}

/// Classify an HRESULT seen together with an optional session disconnect reason. The reason is more
/// specific: a shared stream disconnected for an exclusive-mode client fails with
/// `AUDCLNT_E_DEVICE_INVALIDATED`, which alone would read as "device lost".
pub fn classify_with_disconnect(hr: i32, cause: Option<DisconnectCause>) -> AudioFailure {
    classify_hresult(hr).refined_by(cause)
}

impl AudioFailure {
    /// A "device lost" failure made specific by the session's disconnect reason (exclusive-mode override
    /// becomes [`AudioFailure::ExclusiveMode`]); any other failure, or no known reason, stays as it is.
    pub fn refined_by(self, cause: Option<DisconnectCause>) -> AudioFailure {
        match (self, cause.and_then(DisconnectCause::failure)) {
            (AudioFailure::DeviceLost, Some(from_cause)) => from_cause,
            (unchanged, _) => unchanged,
        }
    }

    /// Human-readable description with the HRESULT in hex; `context` names the operation.
    pub fn describe(self, context: &str) -> String {
        match self {
            AudioFailure::DeviceLost => format!("{context}: the audio device was invalidated (unplugged, disabled or reconfigured)"),
            AudioFailure::ExclusiveMode => format!("{context}: the audio device is in exclusive use by another application"),
            AudioFailure::NotFound => format!("{context}: audio endpoint not found (HRESULT {})", hresult_hex(E_NOTFOUND)),
            AudioFailure::AccessDenied => format!(
                "{context}: Windows denied access to the audio device (HRESULT {}); check the privacy settings",
                hresult_hex(E_ACCESSDENIED)
            ),
            AudioFailure::UnsupportedFormat => format!(
                "{context}: the endpoint refused the stream format (HRESULT {})",
                hresult_hex(AUDCLNT_E_UNSUPPORTED_FORMAT)
            ),
            AudioFailure::Other(hr) => format!("{context}: WASAPI call failed with HRESULT {}", hresult_hex(hr)),
        }
    }

    /// Error to return from `open` / `start` / `read`.
    pub fn into_pipeline_error(self, context: &str) -> PipelineError {
        match self {
            AudioFailure::DeviceLost => PipelineError::DeviceInvalidated,
            AudioFailure::ExclusiveMode => PipelineError::ExclusiveMode,
            AudioFailure::UnsupportedFormat => PipelineError::Format(self.describe(context)),
            AudioFailure::NotFound | AudioFailure::AccessDenied | AudioFailure::Other(_) => {
                PipelineError::SourceUnavailable(self.describe(context))
            }
        }
    }

    /// Health to report while running.
    pub fn to_health(self, context: &str) -> SourceHealth {
        match self {
            AudioFailure::DeviceLost => SourceHealth::DeviceLost,
            AudioFailure::ExclusiveMode => SourceHealth::ExclusiveMode,
            other => SourceHealth::Failed(other.describe(context)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_errors_map_to_reopen_or_exclusive() {
        assert_eq!(classify_hresult(AUDCLNT_E_DEVICE_INVALIDATED), AudioFailure::DeviceLost);
        assert_eq!(classify_hresult(AUDCLNT_E_RESOURCES_INVALIDATED), AudioFailure::DeviceLost);
        assert_eq!(classify_hresult(AUDCLNT_E_SERVICE_NOT_RUNNING), AudioFailure::DeviceLost);
        assert_eq!(classify_hresult(AUDCLNT_E_DEVICE_IN_USE), AudioFailure::ExclusiveMode);
        assert_eq!(classify_hresult(AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED), AudioFailure::ExclusiveMode);
        assert_eq!(classify_hresult(E_NOTFOUND), AudioFailure::NotFound);
        assert_eq!(classify_hresult(E_ACCESSDENIED), AudioFailure::AccessDenied);
        assert_eq!(classify_hresult(AUDCLNT_E_UNSUPPORTED_FORMAT), AudioFailure::UnsupportedFormat);
        let e_fail = 0x8000_4005_u32 as i32;
        assert_eq!(classify_hresult(e_fail), AudioFailure::Other(e_fail));
    }

    #[test]
    fn pipeline_errors_and_health_carry_the_right_variant_and_hex() {
        assert!(matches!(
            classify_hresult(AUDCLNT_E_DEVICE_INVALIDATED).into_pipeline_error("open"),
            PipelineError::DeviceInvalidated
        ));
        assert!(matches!(
            classify_hresult(AUDCLNT_E_DEVICE_IN_USE).into_pipeline_error("open"),
            PipelineError::ExclusiveMode
        ));
        assert!(matches!(
            classify_hresult(AUDCLNT_E_UNSUPPORTED_FORMAT).into_pipeline_error("open"),
            PipelineError::Format(m) if m.contains("0x88890008")
        ));
        match classify_hresult(0x8000_4005_u32 as i32).into_pipeline_error("start loopback") {
            PipelineError::SourceUnavailable(m) => {
                assert!(m.contains("0x80004005"), "{m}");
                assert!(m.starts_with("start loopback"), "{m}");
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(classify_hresult(AUDCLNT_E_DEVICE_INVALIDATED).to_health("read"), SourceHealth::DeviceLost);
        assert_eq!(classify_hresult(AUDCLNT_E_DEVICE_IN_USE).to_health("read"), SourceHealth::ExclusiveMode);
        match classify_hresult(0x8889_0017_u32 as i32).to_health("read") {
            SourceHealth::Failed(m) => assert!(m.contains("0x88890017"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn exclusive_override_disconnect_wins_over_device_invalidated() {
        assert_eq!(
            classify_with_disconnect(AUDCLNT_E_DEVICE_INVALIDATED, Some(DisconnectCause::ExclusiveModeOverride)),
            AudioFailure::ExclusiveMode
        );
        assert_eq!(
            classify_with_disconnect(AUDCLNT_E_DEVICE_INVALIDATED, Some(DisconnectCause::DeviceRemoval)),
            AudioFailure::DeviceLost
        );
        assert_eq!(classify_with_disconnect(AUDCLNT_E_DEVICE_INVALIDATED, None), AudioFailure::DeviceLost);
        assert_eq!(
            classify_with_disconnect(AUDCLNT_E_DEVICE_INVALIDATED, Some(DisconnectCause::Unknown)),
            AudioFailure::DeviceLost
        );
        // A non-device error keeps its own meaning whatever the session reported.
        let e_fail = 0x8000_4005_u32 as i32;
        assert_eq!(
            classify_with_disconnect(e_fail, Some(DisconnectCause::ExclusiveModeOverride)),
            AudioFailure::Other(e_fail)
        );
    }

    #[test]
    fn disconnect_codes_round_trip() {
        for cause in [
            DisconnectCause::DeviceRemoval,
            DisconnectCause::ServerShutdown,
            DisconnectCause::FormatChanged,
            DisconnectCause::SessionLogoff,
            DisconnectCause::SessionDisconnected,
            DisconnectCause::ExclusiveModeOverride,
            DisconnectCause::Unknown,
        ] {
            assert_ne!(cause.code(), 0);
            assert_eq!(DisconnectCause::from_code(cause.code()), Some(cause));
        }
        assert_eq!(DisconnectCause::from_code(0), None);
        assert_eq!(hresult_hex(AUDCLNT_E_DEVICE_IN_USE), "0x8889000A");
    }

    #[cfg(windows)]
    #[test]
    fn constants_match_the_windows_crate() {
        use windows::Win32::Media::Audio as a;
        assert_eq!(AUDCLNT_E_NOT_INITIALIZED, a::AUDCLNT_E_NOT_INITIALIZED.0);
        assert_eq!(AUDCLNT_E_DEVICE_INVALIDATED, a::AUDCLNT_E_DEVICE_INVALIDATED.0);
        assert_eq!(AUDCLNT_E_UNSUPPORTED_FORMAT, a::AUDCLNT_E_UNSUPPORTED_FORMAT.0);
        assert_eq!(AUDCLNT_E_DEVICE_IN_USE, a::AUDCLNT_E_DEVICE_IN_USE.0);
        assert_eq!(AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, a::AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED.0);
        assert_eq!(AUDCLNT_E_ENDPOINT_CREATE_FAILED, a::AUDCLNT_E_ENDPOINT_CREATE_FAILED.0);
        assert_eq!(AUDCLNT_E_SERVICE_NOT_RUNNING, a::AUDCLNT_E_SERVICE_NOT_RUNNING.0);
        assert_eq!(AUDCLNT_E_RESOURCES_INVALIDATED, a::AUDCLNT_E_RESOURCES_INVALIDATED.0);
        assert_eq!(E_ACCESSDENIED, windows::Win32::Foundation::E_ACCESSDENIED.0);
    }
}

//! Microphone classification from device properties (never from names), per AUDIO-POLICY.md
//! "Пороги и эвристики". Pure function over plain values (unit-tested).

/// `EndpointFormFactor::Microphone`.
pub const FORM_FACTOR_MICROPHONE: u32 = 4;
/// `EndpointFormFactor::Headset`.
pub const FORM_FACTOR_HEADSET: u32 = 5;
/// `EndpointFormFactor::UnknownFormFactor`.
pub const FORM_FACTOR_UNKNOWN: u32 = 10;

/// Enumerators of on-board audio: HD Audio codecs, Intel Smart Sound, AMD Audio Co-Processor.
const BUILTIN_ENUMERATORS: [&str; 3] = ["HDAUDIO", "INTELAUDIO", "ACP"];
/// Bluetooth Hands-Free profile enumerator.
const HANDS_FREE_ENUMERATOR: &str = "BTHHFENUM";
/// HFP narrowband / mSBC wideband rates; LE Audio TMAP (32 kHz) and A2DP-class rates are above this.
const HANDS_FREE_MAX_RATE: u32 = 16_000;

/// Plain properties of a capture endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointTraits<'a> {
    /// `PKEY_Device_EnumeratorName` of the endpoint ("HDAUDIO", "USB", "BTHENUM", ...); empty if unknown.
    pub enumerator: &'a str,
    /// `PKEY_AudioEndpoint_FormFactor`; `None` if the property is missing.
    pub form_factor: Option<u32>,
    /// Shared-mode mix rate (0 if unknown).
    pub sample_rate: u32,
}

/// Flags of `MicrophoneInfo` derived from the endpoint properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MicrophoneClass {
    /// Built into the computer.
    pub is_builtin: bool,
    /// Bluetooth device.
    pub is_bluetooth: bool,
    /// Bluetooth Hands-Free endpoint (opening it switches the headset to HFP).
    pub is_hands_free: bool,
}

/// Classify a capture endpoint.
///
/// - built-in: enumerator `HDAUDIO`, `INTELAUDIO` or `ACP` and form factor `Microphone` (4) or
///   `UnknownFormFactor` (10, also assumed when the property is missing). USB, Bluetooth and virtual
///   (`ROOT`, `SWD`) enumerators are never built-in, and a headset plugged into the on-board jack
///   (form factor `Headset`) is not built-in either.
/// - Bluetooth: enumerator starts with `BTH` (`BTHENUM`, `BTHHFENUM`, `BTHLEDEVICE`), as Chromium does.
/// - hands-free: Bluetooth and (enumerator `BTHHFENUM` or a mix rate of at most 16 kHz).
pub fn classify_microphone(traits: &EndpointTraits<'_>) -> MicrophoneClass {
    let enumerator = traits.enumerator.trim().to_ascii_uppercase();
    let form_factor = traits.form_factor.unwrap_or(FORM_FACTOR_UNKNOWN);
    let is_bluetooth = enumerator.starts_with("BTH");
    let is_builtin =
        BUILTIN_ENUMERATORS.contains(&enumerator.as_str()) && (form_factor == FORM_FACTOR_MICROPHONE || form_factor == FORM_FACTOR_UNKNOWN);
    let narrowband = traits.sample_rate > 0 && traits.sample_rate <= HANDS_FREE_MAX_RATE;
    let is_hands_free = is_bluetooth && (enumerator == HANDS_FREE_ENUMERATOR || narrowband);
    MicrophoneClass { is_builtin, is_bluetooth, is_hands_free }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(enumerator: &str, form_factor: Option<u32>, sample_rate: u32) -> MicrophoneClass {
        classify_microphone(&EndpointTraits { enumerator, form_factor, sample_rate })
    }

    #[test]
    fn onboard_microphones_are_builtin() {
        let builtin = MicrophoneClass { is_builtin: true, is_bluetooth: false, is_hands_free: false };
        assert_eq!(class("HDAUDIO", Some(FORM_FACTOR_MICROPHONE), 48_000), builtin);
        assert_eq!(class("hdaudio", Some(FORM_FACTOR_MICROPHONE), 44_100), builtin, "case-insensitive");
        assert_eq!(class("INTELAUDIO", Some(FORM_FACTOR_UNKNOWN), 48_000), builtin);
        assert_eq!(class("ACP", None, 48_000), builtin, "missing form factor counts as unknown");
    }

    #[test]
    fn jack_headsets_usb_and_virtual_devices_are_not_builtin() {
        let none = MicrophoneClass::default();
        assert_eq!(class("HDAUDIO", Some(FORM_FACTOR_HEADSET), 48_000), none, "headset in the on-board jack");
        assert_eq!(class("HDAUDIO", Some(2), 48_000), none, "line in");
        assert_eq!(class("USB", Some(FORM_FACTOR_MICROPHONE), 48_000), none);
        assert_eq!(class("SWD", Some(FORM_FACTOR_MICROPHONE), 48_000), none);
        assert_eq!(class("ROOT", Some(FORM_FACTOR_UNKNOWN), 48_000), none);
        assert_eq!(class("", None, 0), none, "unknown enumerator");
    }

    #[test]
    fn bluetooth_and_hands_free_follow_the_enumerator_and_rate() {
        assert_eq!(
            class("BTHHFENUM", Some(FORM_FACTOR_HEADSET), 48_000),
            MicrophoneClass { is_builtin: false, is_bluetooth: true, is_hands_free: true }
        );
        assert_eq!(
            class("BTHENUM", Some(FORM_FACTOR_HEADSET), 16_000),
            MicrophoneClass { is_builtin: false, is_bluetooth: true, is_hands_free: true },
            "mSBC wideband rate"
        );
        assert_eq!(
            class("BTHENUM", Some(FORM_FACTOR_HEADSET), 8_000),
            MicrophoneClass { is_builtin: false, is_bluetooth: true, is_hands_free: true },
            "CVSD narrowband rate"
        );
        assert_eq!(
            class("BTHLEDEVICE", Some(FORM_FACTOR_HEADSET), 32_000),
            MicrophoneClass { is_builtin: false, is_bluetooth: true, is_hands_free: false },
            "LE Audio at 32 kHz"
        );
        assert_eq!(
            class("BTHENUM", Some(FORM_FACTOR_HEADSET), 0),
            MicrophoneClass { is_builtin: false, is_bluetooth: true, is_hands_free: false },
            "unknown rate is not taken as narrowband"
        );
    }
}

//! Audio endpoints: lookup by id or default role, property reads, the microphone list.

use audio_pipeline::ipc::MicrophoneInfo;
use audio_pipeline::{PipelineError, Result};
use wasapi::{Device, DeviceEnumerator, DeviceState, Direction, Role, WasapiError};
use windows::Win32::Devices::FunctionDiscovery::{PKEY_Device_EnumeratorName, PKEY_Device_FriendlyName};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::PKEY_AudioEndpoint_FormFactor;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc, PropVariantToUInt32};
use windows::Win32::System::Com::{CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Variant::VT_EMPTY;

use crate::classify::{classify_microphone, EndpointTraits};
use crate::hresult::{classify_hresult, AudioFailure};

/// Map a wasapi error to a pipeline error; `context` names the operation.
pub(crate) fn wasapi_error(context: &str, error: &WasapiError) -> PipelineError {
    match error {
        WasapiError::Windows(e) => classify_hresult(e.code().0).into_pipeline_error(context),
        WasapiError::UnsupportedFormat | WasapiError::UnsupportedSubformat(_) => PipelineError::Format(format!("{context}: {error}")),
        other => PipelineError::SourceUnavailable(format!("{context}: {other}")),
    }
}

/// Classification of a wasapi error for running streams.
pub(crate) fn wasapi_failure(error: &WasapiError) -> AudioFailure {
    match error {
        WasapiError::Windows(e) => classify_hresult(e.code().0),
        WasapiError::UnsupportedFormat | WasapiError::UnsupportedSubformat(_) => AudioFailure::UnsupportedFormat,
        // Errors raised by the wrapper itself (timeouts, length checks) carry no HRESULT; E_FAIL keeps
        // them in the "other" bucket with a recognisable code.
        _ => AudioFailure::Other(0x8000_4005_u32 as i32),
    }
}

/// Which endpoint a spec names; without an id, the default endpoint of `flow` for `role` (the microphone
/// default the person chose, revision 2 question 20; outputs pass [`Role::Console`]).
pub(crate) fn resolve_endpoint(enumerator: &DeviceEnumerator, flow: Direction, device_id: Option<&str>, role: Role) -> Result<Device> {
    let kind = match flow {
        Direction::Render => "output",
        Direction::Capture => "capture",
    };
    let device = match device_id {
        None => enumerator.get_default_device_for_role(flow, role).map_err(|e| wasapi_error(&format!("default {kind} device"), &e))?,
        Some(id) => {
            let device = enumerator.get_device(id).map_err(|e| wasapi_error(&format!("{kind} device by id"), &e))?;
            if device.get_direction() != flow {
                return Err(PipelineError::InvalidArgument(format!(
                    "device id names a {} endpoint, a {kind} endpoint is required",
                    match device.get_direction() {
                        Direction::Render => "output",
                        Direction::Capture => "capture",
                    }
                )));
            }
            device
        }
    };
    match device.get_state() {
        Ok(DeviceState::Active) => Ok(device),
        Ok(state) => Err(PipelineError::SourceUnavailable(format!("the {kind} device is not active ({state})"))),
        Err(e) => Err(wasapi_error(&format!("{kind} device state"), &e)),
    }
}

/// Read a string property of an endpoint (`None` if missing or unreadable).
pub(crate) fn string_property(device: &Device, key: &PROPERTYKEY) -> Option<String> {
    let immdevice = device.as_immdevice();
    // SAFETY: COM calls on an endpoint owned by this thread's apartment; the PROPVARIANT is cleared below
    // and the string returned by PropVariantToStringAlloc is freed with CoTaskMemFree.
    unsafe {
        let store = immdevice.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(key).ok()?;
        let text = if value.vt() == VT_EMPTY {
            None
        } else {
            match PropVariantToStringAlloc(&value) {
                Ok(pwstr) => {
                    let s = pwstr.to_string().ok();
                    CoTaskMemFree(Some(pwstr.0.cast()));
                    s
                }
                Err(_) => None,
            }
        };
        let _ = PropVariantClear(&mut value);
        text
    }
}

/// Read a `u32` property of an endpoint (`None` if missing or unreadable).
pub(crate) fn u32_property(device: &Device, key: &PROPERTYKEY) -> Option<u32> {
    let immdevice = device.as_immdevice();
    // SAFETY: as in `string_property`; the PROPVARIANT is cleared before returning.
    unsafe {
        let store = immdevice.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(key).ok()?;
        let number = if value.vt() == VT_EMPTY { None } else { PropVariantToUInt32(&value).ok() };
        let _ = PropVariantClear(&mut value);
        number
    }
}

/// Master mute of an endpoint (`None` if it cannot be read). On a muted output device the loopback
/// stream is digital silence (measured on this PC's Realtek speakers).
pub(crate) fn endpoint_muted(device: &Device) -> Option<bool> {
    // SAFETY: activation and a property read on an endpoint owned by this thread's apartment; the
    // interface is released when `volume` drops.
    unsafe {
        let volume: IAudioEndpointVolume = device.as_immdevice().Activate(CLSCTX_ALL, None).ok()?;
        volume.GetMute().ok().map(|muted| muted.as_bool())
    }
}

/// Active capture endpoints, classified from their properties (never from names), with both Windows default
/// marks: the "Default Device" (console role) and the "Default Communication Device". Must run in an MTA.
pub(crate) fn list_microphones() -> Result<Vec<MicrophoneInfo>> {
    let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error("device enumerator", &e))?;
    let default_id = enumerator.get_default_device(Direction::Capture).ok().and_then(|d| d.get_id().ok());
    let communications_id =
        enumerator.get_default_device_for_role(Direction::Capture, Role::Communications).ok().and_then(|d| d.get_id().ok());
    let collection = enumerator.get_device_collection(Direction::Capture).map_err(|e| wasapi_error("capture device list", &e))?;
    let mut out = Vec::new();
    for device in &collection {
        let device = match device {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("capture endpoint left out of the list: {e}");
                continue;
            }
        };
        let Ok(device_id) = device.get_id() else { continue };
        let name = string_property(&device, &PKEY_Device_FriendlyName).unwrap_or_default();
        let enumerator_name = string_property(&device, &PKEY_Device_EnumeratorName).unwrap_or_default();
        let form_factor = u32_property(&device, &PKEY_AudioEndpoint_FormFactor);
        // Activating an IAudioClient does not open a stream, so a Bluetooth headset is not switched to HFP.
        let (sample_rate, channels) = device
            .get_iaudioclient()
            .and_then(|client| client.get_mixformat())
            .map(|f| (f.get_samplespersec(), f.get_nchannels()))
            .unwrap_or((0, 0));
        let class = classify_microphone(&EndpointTraits { enumerator: &enumerator_name, form_factor, sample_rate });
        out.push(MicrophoneInfo {
            is_default: default_id.as_deref() == Some(device_id.as_str()),
            is_communications_default: communications_id.as_deref() == Some(device_id.as_str()),
            device_id,
            name,
            is_builtin: class.is_builtin,
            is_bluetooth: class.is_bluetooth,
            is_hands_free: class.is_hands_free,
            sample_rate,
            channels,
        });
    }
    Ok(out)
}

/// The default render endpoint exists and reports a shared-mode mix format. Must run in an MTA.
pub(crate) fn system_output_available() -> bool {
    let Ok(enumerator) = DeviceEnumerator::new() else { return false };
    let Ok(device) = enumerator.get_default_device(Direction::Render) else { return false };
    device.get_iaudioclient().and_then(|c| c.get_mixformat()).is_ok()
}

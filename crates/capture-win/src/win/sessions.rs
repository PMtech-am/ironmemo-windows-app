//! Audio sessions of all active render endpoints (`IAudioSessionManager2` → `IAudioSessionEnumerator`
//! → `IAudioSessionControl2`), with their peak meters (`IAudioMeterInformation` obtained by
//! QueryInterface on the session control). Objects returned here must stay on the creating MTA thread.

use wasapi::{DeviceEnumerator, Direction};
use windows::core::Interface;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2, IAudioSessionManager2};
use windows::Win32::System::Com::CLSCTX_ALL;

/// One non-system audio session.
pub(crate) struct Session {
    /// Render endpoint the session plays on (`None` if its id could not be read).
    pub(crate) endpoint_id: Option<String>,
    /// Process that owns the session (for a multi-process session: the creator).
    pub(crate) pid: u32,
    /// A stream of the session is running.
    pub(crate) active: bool,
    /// Peak meter of the session, when it could be obtained.
    pub(crate) meter: Option<IAudioMeterInformation>,
}

impl Session {
    /// Current peak (0..1) of the session, `None` if the meter cannot be read.
    pub(crate) fn peak(&self) -> Option<f32> {
        let meter = self.meter.as_ref()?;
        // SAFETY: COM call on a meter created on this thread's apartment.
        unsafe { meter.GetPeakValue() }.ok()
    }
}

/// Every non-expired, non-system session of every active render endpoint. A fresh session manager is
/// activated per call: the enumerator of an old manager may miss sessions created after it.
pub(crate) fn render_sessions(enumerator: &DeviceEnumerator, with_meters: bool) -> Vec<Session> {
    let mut out = Vec::new();
    let collection = match enumerator.get_device_collection(Direction::Render) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("render endpoint list failed: {e}");
            return out;
        }
    };
    for device in (&collection).into_iter().flatten() {
        let endpoint_id = device.get_id().ok();
        let immdevice = device.as_immdevice();
        // SAFETY: COM calls on objects created on this thread's apartment; nothing outlives the loop body
        // except the session data pushed to `out`, which stays on this thread.
        unsafe {
            let Ok(manager) = immdevice.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
            let Ok(count) = sessions.GetCount() else { continue };
            for index in 0..count {
                let Ok(control) = sessions.GetSession(index) else { continue };
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
                if control2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                let Ok(state) = control.GetState() else { continue };
                if state == AudioSessionStateExpired {
                    continue;
                }
                let Ok(pid) = control2.GetProcessId() else { continue };
                let meter = if with_meters { control.cast::<IAudioMeterInformation>().ok() } else { None };
                out.push(Session { endpoint_id: endpoint_id.clone(), pid, active: state == AudioSessionStateActive, meter });
            }
        }
    }
    out
}

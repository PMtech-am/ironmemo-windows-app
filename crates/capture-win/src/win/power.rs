//! Keep-awake power request, high quality of service while recording, and free disk space.

use std::io;
use std::iter::once;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use audio_pipeline::{PipelineError, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Power::{PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessInformation, ProcessPowerThrottling, SetProcessInformation, POWER_REQUEST_CONTEXT_SIMPLE_STRING,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE, REASON_CONTEXT,
    REASON_CONTEXT_0,
};

/// `POWER_REQUEST_CONTEXT_VERSION` (winnt.h; the `windows` crate files it under SystemServices).
const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
/// Reason shown by `powercfg /requests`.
const KEEP_AWAKE_REASON: &str = "Recording audio";

/// An active `PowerRequestSystemRequired` request (`PowerCreateRequest` + `PowerSetRequest`). Unlike
/// `SetThreadExecutionState` it does not belong to a thread. Dropping it clears the request and closes
/// the handle.
#[derive(Debug)]
pub(crate) struct PowerRequest {
    handle: OwnedHandle,
}

impl PowerRequest {
    /// Keep the system from idle sleep until dropped (the display may still turn off).
    pub(crate) fn system_required() -> Result<Self> {
        let mut reason: Vec<u16> = KEEP_AWAKE_REASON.encode_utf16().chain(once(0)).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
        };
        // SAFETY: `context` and the NUL-terminated `reason` it points to outlive the call; the kernel copies
        // the string into the power request object.
        let raw = unsafe { PowerCreateRequest(&context) }
            .map_err(|e| PipelineError::Io(io::Error::other(format!("PowerCreateRequest failed: {e}"))))?;
        // SAFETY: `raw` is a fresh, valid handle owned by nobody else; `OwnedHandle` closes it exactly once.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw.0) };
        // SAFETY: `handle` is a live power request handle.
        unsafe { PowerSetRequest(HANDLE(handle.as_raw_handle()), PowerRequestSystemRequired) }
            .map_err(|e| PipelineError::Io(io::Error::other(format!("PowerSetRequest failed: {e}"))))?;
        Ok(Self { handle })
    }
}

impl Drop for PowerRequest {
    fn drop(&mut self) {
        // SAFETY: the handle is a live power request set in `system_required`; closing it afterwards (by
        // `OwnedHandle`) would clear the request too, this makes it explicit and immediate.
        let cleared = unsafe { PowerClearRequest(HANDLE(self.handle.as_raw_handle()), PowerRequestSystemRequired) };
        if let Err(e) = cleared {
            tracing::warn!("PowerClearRequest failed: {e}");
        }
    }
}

/// The process tagged high quality of service while a recording runs (D62): `ProcessPowerThrottling` with
/// `PROCESS_POWER_THROTTLING_EXECUTION_SPEED` controlled and off ("HighQoS" in Microsoft's `SetProcessInformation`
/// documentation). Without it a tray process whose windows are hidden counts as "not visible or audible" (Low QoS: on
/// battery the most efficient CPU frequency and the efficient cores, Microsoft Learn "Quality of Service"); MMCSS lifts
/// only the capture threads, while the mixer, resampler, encoder and analysis threads follow the process, and a capture
/// queue of about 2.5 s is all that absorbs them falling behind. Dropping it restores the state found before (normally
/// "managed by the system"; an efficiency mode the person chose comes back after the recording).
#[derive(Debug)]
pub(crate) struct HighQos {
    previous: PROCESS_POWER_THROTTLING_STATE,
}

impl HighQos {
    pub(crate) fn enter() -> Result<Self> {
        // Where the state cannot be read (a Windows without GetProcessInformation for this class), nobody in the
        // process has set it: this module is its only SetProcessInformation(ProcessPowerThrottling) caller, so the
        // state found is "managed by the system" (D81).
        let previous = power_throttling().unwrap_or(PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        });
        // Only the execution-speed bit changes; a timer-resolution setting found here stays as it was.
        let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        set_power_throttling(previous.ControlMask | speed, previous.StateMask & !speed)?;
        Ok(Self { previous })
    }
}

impl Drop for HighQos {
    fn drop(&mut self) {
        if let Err(e) = set_power_throttling(self.previous.ControlMask, self.previous.StateMask) {
            tracing::warn!("restoring the process power throttling failed: {e}");
        }
    }
}

fn set_power_throttling(control: u32, state: u32) -> Result<()> {
    let value =
        PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: control, StateMask: state };
    // SAFETY: `value` is a live PROCESS_POWER_THROTTLING_STATE of exactly the size passed; the pseudo handle of the
    // current process needs no closing.
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_ref(&value).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
    .map_err(|e| PipelineError::Io(io::Error::other(format!("SetProcessInformation(ProcessPowerThrottling) failed: {e}"))))
}

/// The power-throttling state of the current process.
pub(crate) fn power_throttling() -> Result<PROCESS_POWER_THROTTLING_STATE> {
    read_power_throttling()
        .map_err(|e| PipelineError::Io(io::Error::other(format!("GetProcessInformation(ProcessPowerThrottling) failed: {e}"))))
}

fn read_power_throttling() -> windows::core::Result<PROCESS_POWER_THROTTLING_STATE> {
    let mut value = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: 0, StateMask: 0 };
    // SAFETY: the out pointer refers to a local PROCESS_POWER_THROTTLING_STATE of exactly the size passed; the pseudo
    // handle of the current process needs no closing.
    unsafe {
        GetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            std::ptr::from_mut(&mut value).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }?;
    Ok(value)
}

/// Tests that change the process's power throttling run one at a time (the test threads share the process).
#[cfg(test)]
pub(crate) static QOS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The path itself or its nearest existing ancestor directory (the recordings folder may not exist yet).
fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    absolute.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf)
}

/// Bytes available to the current user (quota-aware) on the volume holding `path`.
pub(crate) fn free_disk_bytes(path: &Path) -> Result<u64> {
    let dir = nearest_existing_dir(path)
        .ok_or_else(|| PipelineError::Io(io::Error::new(io::ErrorKind::NotFound, "no existing directory on the given path")))?;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(once(0)).collect();
    let mut free_to_caller = 0_u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the out pointer refers to a local u64.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_to_caller), None, None) }
        .map_err(|e| PipelineError::Io(io::Error::other(format!("GetDiskFreeSpaceExW failed: {e}"))))?;
    Ok(free_to_caller)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_is_reported_for_existing_and_future_folders() {
        let here = std::env::current_dir().expect("cwd");
        let free = free_disk_bytes(&here).expect("free space of the current directory");
        assert!(free > 0);
        let future = here.join("not-created-yet").join("recordings");
        let free_future = free_disk_bytes(&future).expect("nearest existing ancestor is used");
        assert!(free_future > 0);
    }

    #[test]
    fn keep_awake_request_can_be_set_and_cleared() {
        let request = PowerRequest::system_required().expect("power request");
        drop(request);
    }

    /// The state, or `None` where this Windows cannot read it: GetProcessInformation answers an information class it
    /// does not know with ERROR_INVALID_PARAMETER, and then there is nothing to compare (D81). Any other failure fails
    /// the test.
    fn readable_state() -> Option<PROCESS_POWER_THROTTLING_STATE> {
        match read_power_throttling() {
            Ok(state) => Some(state),
            Err(e) if e.code() == windows::Win32::Foundation::ERROR_INVALID_PARAMETER.to_hresult() => {
                eprintln!("skipped: this Windows cannot read the process power throttling ({e})");
                None
            }
            Err(e) => panic!("reading the process power throttling failed: {e}"),
        }
    }

    #[test]
    fn recording_marks_the_process_high_qos_and_restores_the_previous_state() {
        let _serial = QOS_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(before) = readable_state() else { return };
        {
            let _qos = HighQos::enter().expect("high QoS");
            let during = power_throttling().expect("read the state");
            let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
            assert_eq!(during.ControlMask & speed, speed, "execution speed is under the process's control: {during:?}");
            assert_eq!(during.StateMask & speed, 0, "and not throttled: {during:?}");
        }
        let after = power_throttling().expect("read the state");
        assert_eq!((after.ControlMask, after.StateMask), (before.ControlMask, before.StateMask), "the previous state is back");
    }

    #[test]
    fn high_qos_changes_only_the_execution_speed() {
        use windows::Win32::System::Threading::PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION as TIMER;
        let _serial = QOS_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(original) = readable_state() else { return };
        let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
        // An efficiency mode chosen before the recording: both kinds of throttling on.
        set_power_throttling(TIMER | speed, TIMER | speed).expect("efficiency mode");
        let during = {
            let _qos = HighQos::enter().expect("high QoS");
            power_throttling().expect("read the state")
        };
        let after = power_throttling().expect("read the state");
        set_power_throttling(original.ControlMask, original.StateMask).expect("restore the test process");
        assert_eq!((during.ControlMask, during.StateMask), (TIMER | speed, TIMER), "only the speed bit changed: {during:?}");
        assert_eq!((after.ControlMask, after.StateMask), (TIMER | speed, TIMER | speed), "the efficiency mode is back: {after:?}");
    }
}

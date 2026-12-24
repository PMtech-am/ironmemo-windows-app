//! Keep-awake power request and free disk space.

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
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};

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

/// The path itself or its nearest existing ancestor directory (the recordings folder may not exist yet).
fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    absolute.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf)
}

/// Bytes available to the current user (quota-aware) on the volume holding `path`.
pub(crate) fn free_disk_bytes(path: &Path) -> Result<u64> {
    let dir = nearest_existing_dir(path).ok_or_else(|| {
        PipelineError::Io(io::Error::new(io::ErrorKind::NotFound, "no existing directory on the given path"))
    })?;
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
}

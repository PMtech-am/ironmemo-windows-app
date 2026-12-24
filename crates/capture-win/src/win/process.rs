//! Process helpers: handles, creation times, image names, package family names, version labels and the
//! Toolhelp32 process snapshot used for root grouping.

use std::ffi::c_void;
use std::iter::once;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    APPMODEL_ERROR_NO_PACKAGE, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, FILETIME, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

use crate::apps::{filetime_to_unix_ms, ProcEntry};

/// An open process handle and the rights it was opened with.
#[derive(Debug)]
pub(crate) struct ProcessHandle {
    handle: OwnedHandle,
    can_wait: bool,
    can_query: bool,
}

/// Why a process could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OpenProcessError {
    /// No process with this id exists (`ERROR_INVALID_PARAMETER`).
    NotRunning,
    /// The process exists but refused every access right we ask for.
    AccessDenied(String),
}

fn open_with(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<OwnedHandle> {
    // SAFETY: plain handle request; on success the returned handle is owned by nobody else.
    let raw = unsafe { OpenProcess(access, false, pid) }?;
    // SAFETY: `raw` is a valid handle we own; `OwnedHandle` closes it exactly once.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw.0) })
}

/// `ERROR_INVALID_PARAMETER` as an HRESULT: what `OpenProcess` reports for a PID that does not exist.
const HRESULT_INVALID_PARAMETER: i32 = 0x8007_0057_u32 as i32;

impl ProcessHandle {
    /// Open a process for liveness checks: `SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION` when allowed,
    /// otherwise whichever of the two is granted.
    pub(crate) fn open(pid: u32) -> Result<Self, OpenProcessError> {
        match open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) {
            Ok(handle) => return Ok(Self { handle, can_wait: true, can_query: true }),
            Err(e) if e.code().0 == HRESULT_INVALID_PARAMETER => return Err(OpenProcessError::NotRunning),
            Err(_) => {}
        }
        match open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(handle) => return Ok(Self { handle, can_wait: false, can_query: true }),
            Err(e) if e.code().0 == HRESULT_INVALID_PARAMETER => return Err(OpenProcessError::NotRunning),
            Err(_) => {}
        }
        match open_with(pid, PROCESS_SYNCHRONIZE) {
            Ok(handle) => Ok(Self { handle, can_wait: true, can_query: false }),
            Err(e) if e.code().0 == HRESULT_INVALID_PARAMETER => Err(OpenProcessError::NotRunning),
            Err(e) => Err(OpenProcessError::AccessDenied(e.message())),
        }
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    /// The process has terminated. Uses the wait when `SYNCHRONIZE` was granted (exact), otherwise the exit
    /// code (a process that exits with code 259 would read as running; nothing better is available).
    pub(crate) fn has_exited(&self) -> bool {
        if self.can_wait {
            // SAFETY: zero-timeout wait on a live process handle owned by `self`.
            let state = unsafe { WaitForSingleObject(self.raw(), 0) };
            if state == WAIT_OBJECT_0 {
                return true;
            }
            if state == WAIT_TIMEOUT {
                return false;
            }
        }
        if self.can_query {
            let mut code = 0_u32;
            // SAFETY: writes one u32 owned by this frame; the handle has PROCESS_QUERY_LIMITED_INFORMATION.
            if unsafe { GetExitCodeProcess(self.raw(), &mut code) }.is_ok() {
                return code != STILL_ACTIVE.0 as u32;
            }
        }
        false
    }

    /// Creation time in FILETIME units, when the handle allows querying it.
    pub(crate) fn creation_time(&self) -> Option<u64> {
        if !self.can_query {
            return None;
        }
        creation_time_of(self.raw())
    }

    /// Full Win32 path of the executable, when the handle allows querying it.
    pub(crate) fn image_path(&self) -> Option<String> {
        if !self.can_query {
            return None;
        }
        image_path_of(self.raw())
    }
}

fn creation_time_of(handle: HANDLE) -> Option<u64> {
    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all four out pointers refer to locals; the handle has PROCESS_QUERY_LIMITED_INFORMATION.
    unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let value = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    (value != 0).then_some(value)
}

fn image_path_of(handle: HANDLE) -> Option<String> {
    for capacity in [512_usize, 32_768] {
        let mut buffer = vec![0_u16; capacity];
        let mut len = u32::try_from(capacity).unwrap_or(u32::MAX);
        // SAFETY: `buffer` holds `len` u16 and outlives the call; `len` receives the written length.
        let ok = unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len) };
        if ok.is_ok() {
            buffer.truncate(len as usize);
            return Some(String::from_utf16_lossy(&buffer));
        }
    }
    None
}

fn package_family_of(handle: HANDLE) -> Option<String> {
    let mut len = 0_u32;
    // SAFETY: a size query with a null buffer; `len` receives the needed length in u16 including the NUL.
    let first = unsafe { GetPackageFamilyName(handle, &mut len, None) };
    if first == APPMODEL_ERROR_NO_PACKAGE || (first != ERROR_INSUFFICIENT_BUFFER && first != ERROR_SUCCESS) || len == 0 {
        return None;
    }
    let mut buffer = vec![0_u16; len as usize];
    // SAFETY: `buffer` holds `len` u16 as announced by the size query and outlives the call.
    let second = unsafe { GetPackageFamilyName(handle, &mut len, Some(PWSTR(buffer.as_mut_ptr()))) };
    if second != ERROR_SUCCESS {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    let family = String::from_utf16_lossy(&buffer[..end]);
    (!family.is_empty()).then_some(family)
}

/// Executable file name (no directories) of a path.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Start time of a running process in Unix milliseconds — the value `AppSource::root_started_at_ms`
/// carries and `SourceSpec::ProcessTree::root_started_at_ms` is checked against. `None` if the process
/// does not exist or cannot be queried.
pub fn process_start_time_ms(pid: u32) -> Option<u64> {
    let handle = ProcessHandle::open(pid).ok()?;
    handle.creation_time().and_then(filetime_to_unix_ms)
}

/// `FileDescription` from the version resource of an executable (e.g. "Spotify"), if it has one.
pub(crate) fn file_description(path: &str) -> Option<String> {
    let wide: Vec<u16> = path.encode_utf16().chain(once(0)).collect();
    let name = PCWSTR(wide.as_ptr());
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(name, None) };
    if size == 0 {
        return None;
    }
    // u32 storage keeps the block DWORD-aligned, as the version structures expect.
    let mut block = vec![0_u32; (size as usize).div_ceil(4)];
    // SAFETY: `block` provides at least `size` writable bytes and outlives every use of pointers into it.
    unsafe { GetFileVersionInfoW(name, None, size, block.as_mut_ptr().cast::<c_void>()) }.ok()?;
    let base = block.as_ptr().cast::<c_void>();

    let mut candidates: Vec<(u16, u16)> = Vec::new();
    if let Some(raw) = query_value(base, "\\VarFileInfo\\Translation") {
        candidates.extend(raw.as_chunks::<4>().0.iter().map(|c| (u16::from_le_bytes([c[0], c[1]]), u16::from_le_bytes([c[2], c[3]]))));
    }
    candidates.extend([(0x0409, 0x04B0), (0x0409, 0x04E4), (0x0000, 0x04B0)]);
    for (language, codepage) in candidates {
        let key = format!("\\StringFileInfo\\{language:04x}{codepage:04x}\\FileDescription");
        if let Some(raw) = query_value(base, &key) {
            let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
            let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
            let text = String::from_utf16_lossy(&units[..end]).trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Copy of the bytes `VerQueryValueW` points at for `key` (strings: length is in characters, so the byte
/// count is derived from the key kind).
fn query_value(block: *const c_void, key: &str) -> Option<Vec<u8>> {
    let wide: Vec<u16> = key.encode_utf16().chain(once(0)).collect();
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len = 0_u32;
    // SAFETY: `block` is a version block filled by GetFileVersionInfoW and alive for the caller's scope;
    // `wide` is NUL-terminated; the out pointers refer to locals.
    let found = unsafe { VerQueryValueW(block, PCWSTR(wide.as_ptr()), &mut ptr, &mut len) };
    if !found.as_bool() || ptr.is_null() || len == 0 {
        return None;
    }
    let bytes = if key.starts_with("\\StringFileInfo") { len as usize * 2 } else { len as usize };
    let mut out = vec![0_u8; bytes];
    // SAFETY: VerQueryValueW returned a pointer to `len` units inside `block`; the copy is byte-wise, so no
    // alignment is assumed.
    unsafe { std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), bytes) };
    Some(out)
}

/// Toolhelp32 snapshot of all processes with creation times and, when `with_package_family`, package
/// family names (both only when the process can be opened with `PROCESS_QUERY_LIMITED_INFORMATION`).
pub(crate) fn process_snapshot(with_package_family: bool) -> windows::core::Result<Vec<ProcEntry>> {
    // SAFETY: plain snapshot request; the handle is owned below.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
    // SAFETY: `raw` is a valid handle we own.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let snap = HANDLE(snapshot.as_raw_handle());
    let mut entries = Vec::with_capacity(512);
    let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    // SAFETY: `entry` is a properly sized PROCESSENTRY32W owned by this frame.
    let mut more = unsafe { Process32FirstW(snap, &mut entry) }.is_ok();
    while more {
        let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        let pid = entry.th32ProcessID;
        let (created, package_family) = if pid == 0 {
            (None, None)
        } else {
            match open_with(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
                Ok(handle) => {
                    let h = HANDLE(handle.as_raw_handle());
                    (creation_time_of(h), if with_package_family { package_family_of(h) } else { None })
                }
                Err(_) => (None, None),
            }
        };
        entries.push(ProcEntry { pid, parent_pid: entry.th32ParentProcessID, exe_name, created, package_family });
        // SAFETY: same entry buffer, still properly sized.
        more = unsafe { Process32NextW(snap, &mut entry) }.is_ok();
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_alive_and_has_a_start_time() {
        let pid = std::process::id();
        let handle = ProcessHandle::open(pid).expect("open own process");
        assert!(!handle.has_exited());
        let path = handle.image_path().expect("own image path");
        assert!(file_name(&path).to_ascii_lowercase().ends_with(".exe"), "{path}");
        let started = process_start_time_ms(pid).expect("own start time");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_millis() as u64;
        assert!(started <= now && now - started < 24 * 3_600_000, "started={started} now={now}");
    }

    #[test]
    fn a_nonexistent_pid_is_reported_as_not_running() {
        // PIDs are multiples of 4 handed out from a small range; this one is never allocated in practice.
        assert_eq!(ProcessHandle::open(0x7FFF_FFF0).err(), Some(OpenProcessError::NotRunning));
        assert_eq!(process_start_time_ms(0x7FFF_FFF0), None);
    }

    #[test]
    fn snapshot_contains_this_process_with_its_parent() {
        let entries = process_snapshot(true).expect("snapshot");
        let me = entries.iter().find(|e| e.pid == std::process::id()).expect("own entry");
        assert!(me.created.is_some());
        assert!(me.exe_name.to_ascii_lowercase().ends_with(".exe"));
        assert!(entries.len() > 10);
    }

    #[test]
    fn file_name_strips_directories() {
        assert_eq!(file_name("C:\\Program Files\\Zoom\\bin\\Zoom.exe"), "Zoom.exe");
        assert_eq!(file_name("Zoom.exe"), "Zoom.exe");
    }
}

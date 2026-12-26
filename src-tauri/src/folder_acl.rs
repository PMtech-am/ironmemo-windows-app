//! Owner-only folders and the "open to every user" check (founder answer 33 of 2026-12-26, read as "A and B
//! together"; security review S9 in docs/12).
//!
//! * [`create_private_dir_all`] creates each missing folder of a path atomically: `CreateDirectoryW` with a security
//!   descriptor built from SDDL ([`private_dacl_sddl`]), a protected DACL (nothing inherited from the parent) that
//!   grants full control, inherited by files and subfolders, to the current user, `SYSTEM` and
//!   `BUILTIN\Administrators` only: the principals of the user's profile folder. The folder never exists with its
//!   parent's ACL, so a recordings folder under `D:\` (whose ACL lets every signed-in user change files) is not open
//!   even for a moment. A folder that already exists is never changed: it is the person's choice. Should a file system
//!   refuse the descriptor (some network redirectors and NAS devices do), the folder is created with its parent's
//!   permissions and a warning is logged; [`is_shared`] then reports what it got.
//! * [`is_shared`] reads a folder's DACL and tells whether Everyone (`S-1-1-0`), Users (`S-1-5-32-545`),
//!   Authenticated Users (`S-1-5-11`) or a group that holds every account of one kind (INTERACTIVE, LOCAL, CONSOLE
//!   LOGON, Local account, Domain Users: [`is_wide_group`]) may read or change the files in it
//!   ([`others_reach_files`]). A single named account is not "every user" and is not reported. The settings report
//!   it as `recordingsDirShared`, computed on every read. Folders on network shares (UNC paths and mapped network
//!   drives) are not checked and count as not shared: the share's own permissions, which also decide who reaches the
//!   files, cannot be read from the client, and the check would wait for the network at every settings read.
//!
//! The shell has no `windows` crate dependency (a new one would change Cargo.lock), so, as in `os.rs`, the Win32 calls
//! are declared here: `CreateDirectoryW`, `GetDriveTypeW`, `GetCurrentProcess`, `CloseHandle` and `LocalFree`
//! (kernel32), `OpenProcessToken`, `GetTokenInformation`, `ConvertSidToStringSidW`,
//! `ConvertStringSecurityDescriptorToSecurityDescriptorW`, `GetNamedSecurityInfoW` and `GetSecurityDescriptorControl`
//! (advapi32). Every buffer the API allocates is released with `LocalFree`. Outside Windows folders are created with
//! the platform's defaults and never count as shared.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

/// Everyone (`WD` in SDDL).
pub const EVERYONE: &str = "S-1-1-0";
/// `BUILTIN\Users` (`BU`).
pub const USERS: &str = "S-1-5-32-545";
/// Authenticated Users (`AU`).
pub const AUTHENTICATED_USERS: &str = "S-1-5-11";
/// LocalSystem (`SY`).
pub const LOCAL_SYSTEM: &str = "S-1-5-18";
/// `BUILTIN\Administrators` (`BA`).
pub const ADMINISTRATORS: &str = "S-1-5-32-544";
/// INTERACTIVE (`IU`): every account signed in at the console or over Remote Desktop.
pub const INTERACTIVE: &str = "S-1-5-4";
/// LOCAL (no SDDL alias): every account signed in on this PC itself.
pub const LOCAL: &str = "S-1-2-0";
/// CONSOLE LOGON (no SDDL alias): every account signed in at the physical console.
pub const CONSOLE_LOGON: &str = "S-1-2-1";
/// Local account (no SDDL alias): every local account of this PC.
pub const LOCAL_ACCOUNT: &str = "S-1-5-113";
/// The groups every other account signed in to this PC belongs to: what they are allowed and what they are denied
/// both count.
pub const OTHER_USERS: [&str; 3] = [EVERYONE, USERS, AUTHENTICATED_USERS];
/// Groups that hold every account of one kind (interactive, local, at the console, local accounts): what they are
/// allowed is open to every user of that kind, so it counts; a deny for them does not close the folder, because other
/// accounts (a domain account for Local account, a Remote Desktop user for CONSOLE LOGON) do not hold them. Domain
/// Users counts the same way ([`is_wide_group`]).
pub const WIDE_GROUPS: [&str; 4] = [INTERACTIVE, LOCAL, CONSOLE_LOGON, LOCAL_ACCOUNT];

/// One of [`WIDE_GROUPS`], or Domain Users: RID 513 of an account domain (`S-1-5-21-<a>-<b>-<c>-513`), on a PC without
/// a domain the PC's own "None" group, which every local account belongs to.
pub fn is_wide_group(sid: &str) -> bool {
    if WIDE_GROUPS.contains(&sid) {
        return true;
    }
    let parts: Vec<&str> = sid.split('-').collect();
    let number = |part: &&str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    parts.len() == 8 && parts[..4] == ["S", "1", "5", "21"] && parts[4..7].iter().all(number) && parts[7] == "513"
}

/// `ACCESS_ALLOWED_ACE_TYPE`.
pub const ACCESS_ALLOWED: u8 = 0;
/// `ACCESS_DENIED_ACE_TYPE`.
pub const ACCESS_DENIED: u8 = 1;
/// `ACCESS_ALLOWED_CALLBACK_ACE_TYPE`: an allow entry with a condition.
pub const ACCESS_ALLOWED_CALLBACK: u8 = 9;
/// `ACCESS_DENIED_CALLBACK_ACE_TYPE`: a deny entry with a condition.
pub const ACCESS_DENIED_CALLBACK: u8 = 10;

/// `OBJECT_INHERIT_ACE`: files in the folder inherit the entry.
pub const OBJECT_INHERIT: u8 = 0x01;
/// `CONTAINER_INHERIT_ACE`: subfolders inherit the entry.
pub const CONTAINER_INHERIT: u8 = 0x02;
/// `INHERIT_ONLY_ACE`: the entry applies to children only, not to the folder itself.
pub const INHERIT_ONLY: u8 = 0x08;
/// `INHERITED_ACE`: the entry came from the parent.
pub const INHERITED: u8 = 0x10;

/// `FILE_READ_DATA` (`FILE_LIST_DIRECTORY` on a folder).
pub const FILE_READ_DATA: u32 = 0x0001;
/// `FILE_WRITE_DATA` (`FILE_ADD_FILE` on a folder).
pub const FILE_WRITE_DATA: u32 = 0x0002;
/// `FILE_APPEND_DATA` (`FILE_ADD_SUBDIRECTORY` on a folder).
pub const FILE_APPEND_DATA: u32 = 0x0004;
/// `FILE_DELETE_CHILD`: delete anything in the folder, whatever the child's own permissions say.
pub const FILE_DELETE_CHILD: u32 = 0x0040;
/// `DELETE`.
pub const DELETE: u32 = 0x0001_0000;
/// `WRITE_DAC`: rewrite the permissions.
pub const WRITE_DAC: u32 = 0x0004_0000;
/// `WRITE_OWNER`: take ownership.
pub const WRITE_OWNER: u32 = 0x0008_0000;
/// `FILE_ALL_ACCESS` (`FA` in SDDL).
pub const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
/// `FILE_GENERIC_READ` (`FR`).
pub const FILE_GENERIC_READ: u32 = 0x0012_0089;
/// `FILE_GENERIC_WRITE` (`FW`).
pub const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
/// `FILE_GENERIC_EXECUTE` (`FX`).
pub const FILE_GENERIC_EXECUTE: u32 = 0x0012_00A0;
/// `GENERIC_ALL` (`GA`).
pub const GENERIC_ALL: u32 = 0x1000_0000;
/// `GENERIC_EXECUTE` (`GX`).
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
/// `GENERIC_WRITE` (`GW`).
pub const GENERIC_WRITE: u32 = 0x4000_0000;
/// `GENERIC_READ` (`GR`).
pub const GENERIC_READ: u32 = 0x8000_0000;
/// `SE_DACL_PROTECTED`: the DACL takes no entries from the parent.
pub const SE_DACL_PROTECTED: u16 = 0x1000;

/// Rights on a file that let their holder read it or change it: read the data, write or append, delete it, rewrite
/// its permissions or take it over.
const FILE_REACH: u32 = FILE_READ_DATA | FILE_WRITE_DATA | FILE_APPEND_DATA | DELETE | WRITE_DAC | WRITE_OWNER;
/// Rights on a folder that let their holder change the files in it whatever the files' own permissions say: delete
/// any child, rewrite the folder's permissions or take the folder over.
const FOLDER_REACH: u32 = FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER;

/// SDDL of the protected owner-only DACL of a folder the app creates: full control (`FA`), inherited by files and
/// subfolders (`OICI`), for `user_sid`, `SYSTEM` (`SY`) and `BUILTIN\Administrators` (`BA`), nothing else. `P`
/// protects it from the parent's entries and `AI` lets files and subfolders inherit it as inherited entries, the
/// form of a profile folder's DACL.
pub fn private_dacl_sddl(user_sid: &str) -> String {
    format!("D:PAI(A;OICI;FA;;;{user_sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
}

/// One entry of a DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    /// `AceType` ([`ACCESS_ALLOWED`], [`ACCESS_DENIED`], ...).
    pub kind: u8,
    /// `AceFlags` ([`OBJECT_INHERIT`], [`CONTAINER_INHERIT`], [`INHERIT_ONLY`], [`INHERITED`]).
    pub flags: u8,
    /// Access mask.
    pub mask: u32,
    /// The trustee as `S-1-...`; `None` for the object entry kinds, whose layout puts more than a SID after the mask
    /// (they serve directory objects, not files).
    pub sid: Option<String>,
}

/// Entry kinds laid out as header, mask, SID (and optional application data): the allow, deny, audit and alarm
/// kinds with and without a condition, the mandatory label, resource attribute and scoped policy entries.
fn sid_follows_mask(kind: u8) -> bool {
    matches!(kind, 0..=3 | 9 | 10 | 13 | 17..=19)
}

/// `S-R-A-S1-S2...` text of a binary SID: revision, sub-authority count, the 48-bit big-endian identifier authority,
/// then the 32-bit little-endian sub-authorities. `None` when `bytes` is too short; bytes after the SID are ignored.
/// (SDDL writes an authority of 2^32 or more in hex; no SID this module meets has one.)
pub fn sid_string(bytes: &[u8]) -> Option<String> {
    let (&revision, rest) = bytes.split_first()?;
    let (&count, rest) = rest.split_first()?;
    let authority = rest.get(..6)?.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    let (subs, _) = rest.get(6..6 + 4 * usize::from(count))?.as_chunks::<4>();
    let mut text = format!("S-{revision}-{authority}");
    for sub in subs {
        let _ = write!(text, "-{}", u32::from_le_bytes(*sub));
    }
    Some(text)
}

/// The entries of a raw `ACL` (an 8-byte header: revision, padding, `AclSize`, `AceCount`, padding; then the entries,
/// each starting with type, flags and its own size). `None` when the bytes do not hold a well-formed ACL.
pub fn parse_acl(bytes: &[u8]) -> Option<Vec<Ace>> {
    let header = bytes.get(..8)?;
    let size = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let count = usize::from(u16::from_le_bytes([header[4], header[5]]));
    let acl = bytes.get(..size).filter(|_| size >= 8)?;
    let mut aces = Vec::with_capacity(count);
    let mut at = 8;
    for _ in 0..count {
        let head = acl.get(at..at + 4)?;
        let ace_size = usize::from(u16::from_le_bytes([head[2], head[3]]));
        let entry = acl.get(at..at + ace_size).filter(|_| ace_size >= 8)?;
        let (kind, flags) = (entry[0], entry[1]);
        let mask = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
        let sid = if sid_follows_mask(kind) { Some(sid_string(&entry[8..])?) } else { None };
        aces.push(Ace { kind, flags, mask, sid });
        at += ace_size;
    }
    Some(aces)
}

/// The file-specific rights a mask grants: the generic rights mapped as for files.
fn file_rights(mask: u32) -> u32 {
    let mut rights = mask & !(GENERIC_READ | GENERIC_WRITE | GENERIC_EXECUTE | GENERIC_ALL);
    for (generic, specific) in [
        (GENERIC_READ, FILE_GENERIC_READ),
        (GENERIC_WRITE, FILE_GENERIC_WRITE),
        (GENERIC_EXECUTE, FILE_GENERIC_EXECUTE),
        (GENERIC_ALL, FILE_ALL_ACCESS),
    ] {
        if mask & generic != 0 {
            rights |= specific;
        }
    }
    rights
}

/// Allowed and denied rights for one kind of object, entry by entry in DACL order, as Windows checks access: a right
/// denied before any entry allowed it stays denied, and one allowed before any entry denied it stays allowed.
#[derive(Default)]
struct Grant {
    allowed: u32,
    denied: u32,
}

impl Grant {
    fn apply(&mut self, allow: bool, rights: u32) {
        if allow {
            self.allowed |= rights & !self.denied;
        } else {
            self.denied |= rights & !self.allowed;
        }
    }
}

/// A folder's DACL lets other users of this PC (an account holding Everyone, Users and Authenticated Users) read or
/// change the files in it: files created there get a read, write, append, delete, permission or ownership right
/// (entries with [`OBJECT_INHERIT`]), or the folder or its subfolders let them delete any child or rewrite the
/// permissions. Entries are weighed in order, deny against allow, as Windows does. A conditional allow counts (its
/// condition may hold) and a conditional deny does not (it may not). An allow for one of the wide groups
/// ([`is_wide_group`]: INTERACTIVE, LOCAL, CONSOLE LOGON, Local account, Domain Users) counts as well, a deny for them
/// does not (other accounts do not hold them); entries for any other trustee, a single named account included, are
/// ignored. `None` stands for a NULL DACL, which lets everyone do everything.
pub fn others_reach_files(dacl: Option<&[Ace]>) -> bool {
    let Some(aces) = dacl else {
        return true;
    };
    let (mut folder, mut subfolders, mut files) = (Grant::default(), Grant::default(), Grant::default());
    for ace in aces {
        let allow = match ace.kind {
            ACCESS_ALLOWED | ACCESS_ALLOWED_CALLBACK => true,
            ACCESS_DENIED => false,
            _ => continue,
        };
        let Some(sid) = ace.sid.as_deref() else {
            continue;
        };
        if !(OTHER_USERS.contains(&sid) || (allow && is_wide_group(sid))) {
            continue;
        }
        let rights = file_rights(ace.mask);
        if ace.flags & INHERIT_ONLY == 0 {
            folder.apply(allow, rights);
        }
        if ace.flags & CONTAINER_INHERIT != 0 {
            subfolders.apply(allow, rights);
        }
        if ace.flags & OBJECT_INHERIT != 0 {
            files.apply(allow, rights);
        }
    }
    files.allowed & FILE_REACH != 0 || (folder.allowed | subfolders.allowed) & FOLDER_REACH != 0
}

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;

    /// `SECURITY_ATTRIBUTES`.
    #[repr(C)]
    pub struct SecurityAttributes {
        pub length: u32,
        pub security_descriptor: *mut c_void,
        pub inherit_handle: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateDirectoryW(path: *const u16, attributes: *const SecurityAttributes) -> i32;
        pub fn GetDriveTypeW(root: *const u16) -> u32;
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        pub fn OpenProcessToken(process: *mut c_void, desired_access: u32, token: *mut *mut c_void) -> i32;
        pub fn GetTokenInformation(token: *mut c_void, class: i32, information: *mut c_void, length: u32, return_length: *mut u32) -> i32;
        pub fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
        pub fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        pub fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: i32,
            info: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        pub fn GetSecurityDescriptorControl(descriptor: *mut c_void, control: *mut u16, revision: *mut u32) -> i32;
    }

    pub const TOKEN_QUERY: u32 = 0x0008;
    /// `TOKEN_INFORMATION_CLASS::TokenUser`.
    pub const TOKEN_USER: i32 = 1;
    pub const SDDL_REVISION_1: u32 = 1;
    /// `SE_OBJECT_TYPE::SE_FILE_OBJECT`.
    pub const SE_FILE_OBJECT: i32 = 1;
    pub const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    pub const DRIVE_REMOTE: u32 = 4;
    pub const ERROR_SUCCESS: u32 = 0;
    pub const ERROR_PATH_NOT_FOUND: i32 = 3;
    pub const ERROR_ALREADY_EXISTS: i32 = 183;
}

/// Paths this long and longer (in UTF-16 units) go to `CreateDirectoryW` and `GetNamedSecurityInfoW` in the `\\?\`
/// form: the plain form of a folder stops at `MAX_PATH` minus room for an 8.3 file name.
#[cfg(windows)]
const PLAIN_PATH_LIMIT: usize = 248;

/// Memory the API allocated with `LocalAlloc`, released once.
#[cfg(windows)]
struct LocalMemory(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API that allocates with LocalAlloc, and it is released only here.
            unsafe { ffi::LocalFree(self.0) };
        }
    }
}

/// `text` as NUL-terminated UTF-16; a NUL inside would cut the path short, so it is refused.
#[cfg(windows)]
fn wide_nul(text: &std::ffi::OsStr) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a path must not contain a NUL character"));
    }
    wide.push(0);
    Ok(wide)
}

/// `path` (absolute and normalized) as `CreateDirectoryW` and `GetNamedSecurityInfoW` take it: as it is below
/// [`PLAIN_PATH_LIMIT`], otherwise in the `\\?\` form that reaches past `MAX_PATH` (`\\?\C:\...`,
/// `\\?\UNC\server\share\...`). NUL-terminated.
#[cfg(windows)]
fn win32_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::path::{Component, Prefix};
    let wide = wide_nul(path.as_os_str())?;
    if wide.len() <= PLAIN_PATH_LIMIT {
        return Ok(wide);
    }
    let (prefix, skip) = match path.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            // `\\server\share` becomes `\\?\UNC\server\share`: one of the two leading backslashes is replaced.
            Prefix::UNC(..) => (r"\\?\UNC", 1),
            _ => ("", 0),
        },
        _ => ("", 0),
    };
    Ok(prefix.encode_utf16().chain(wide[skip..].iter().copied()).collect())
}

/// A security descriptor from SDDL (released by the guard).
#[cfg(windows)]
fn descriptor_from_sddl(sddl: &str) -> io::Result<LocalMemory> {
    let text: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `text` is NUL-terminated UTF-16; on success the function stores a LocalAlloc'd self-relative descriptor in
    // `descriptor`, which the returned guard owns; the size output is optional and not requested.
    let ok = unsafe {
        ffi::ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            ffi::SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

/// The current account's SID (`S-1-5-21-...`), read once from this process's `TokenUser` information; `None` when it
/// cannot be read.
#[cfg(windows)]
pub fn current_user_sid() -> Option<&'static str> {
    static SID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SID.get_or_init(read_user_sid).as_deref()
}

/// No account SID outside Windows.
#[cfg(not(windows))]
pub fn current_user_sid() -> Option<&'static str> {
    None
}

#[cfg(windows)]
fn read_user_sid() -> Option<String> {
    let mut handle: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing; on success OpenProcessToken writes a
    // handle owned by this function into `handle`, closed below.
    if unsafe { ffi::OpenProcessToken(ffi::GetCurrentProcess(), ffi::TOKEN_QUERY, &mut handle) } == 0 {
        return None;
    }
    let sid = user_sid_of(handle);
    // SAFETY: `handle` is the one OpenProcessToken returned above, closed exactly once.
    unsafe { ffi::CloseHandle(handle) };
    sid
}

#[cfg(windows)]
fn user_sid_of(handle: *mut std::ffi::c_void) -> Option<String> {
    let mut needed: u32 = 0;
    // SAFETY: with a null buffer of length 0 the call only reports the size it needs in `needed`.
    unsafe { ffi::GetTokenInformation(handle, ffi::TOKEN_USER, std::ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    // `u64` elements: the TOKEN_USER structure starts with a pointer, which needs 8-byte alignment.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buffer` holds at least `needed` bytes, the length passed.
    if unsafe { ffi::GetTokenInformation(handle, ffi::TOKEN_USER, buffer.as_mut_ptr().cast(), needed, &mut needed) } == 0 {
        return None;
    }
    // SAFETY: TOKEN_USER.User.Sid is the first field: a pointer to the SID inside `buffer`, valid while `buffer` lives.
    let sid = unsafe { *buffer.as_ptr().cast::<*mut std::ffi::c_void>() };
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` points to a valid SID; on success the function stores a LocalAlloc'd NUL-terminated string in
    // `text`, released below by the guard.
    if unsafe { ffi::ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return None;
    }
    let guard = LocalMemory(text.cast());
    // SAFETY: `text` is the NUL-terminated string the call returned; it stays valid until `guard` is dropped below.
    let value = unsafe {
        let mut len = 0;
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    };
    drop(guard);
    Some(value)
}

/// `CreateDirectoryW` with `descriptor`; the error as Windows reports it.
#[cfg(windows)]
fn create_with(path: &Path, descriptor: &LocalMemory) -> io::Result<()> {
    let wide = win32_path(path)?;
    let attributes = ffi::SecurityAttributes {
        length: std::mem::size_of::<ffi::SecurityAttributes>() as u32,
        security_descriptor: descriptor.0,
        inherit_handle: 0,
    };
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; `attributes` and the descriptor it points to (owned by the caller)
    // outlive the call, which only reads them.
    if unsafe { ffi::CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Create one folder whose parent exists, with `descriptor` when there is one.
#[cfg(windows)]
fn create_one(path: &Path, descriptor: Option<&LocalMemory>) -> io::Result<()> {
    let Some(descriptor) = descriptor else {
        return std::fs::create_dir(path);
    };
    let refused = match create_with(path, descriptor) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    if matches!(refused.raw_os_error(), Some(ffi::ERROR_ALREADY_EXISTS | ffi::ERROR_PATH_NOT_FOUND)) || path.is_dir() {
        return Err(refused);
    }
    // A file system that takes no security descriptor (some network redirectors and NAS devices): the folder is still
    // needed for the recording; it gets its parent's permissions and the settings report them.
    std::fs::create_dir(path)?;
    tracing::warn!(error = %refused, "a folder was created with its parent's permissions: the file system refused the owner-only ones");
    Ok(())
}

/// Create `path` and its missing parents (the order of `std::fs::create_dir_all`); existing folders are left alone.
#[cfg(windows)]
fn create_all(path: &Path, descriptor: Option<&LocalMemory>) -> io::Result<()> {
    match create_one(path, descriptor) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) if path.is_dir() => return Ok(()),
        Err(err) => return Err(err),
    }
    match path.parent() {
        Some(parent) => create_all(parent, descriptor)?,
        None => return Err(io::Error::new(io::ErrorKind::NotFound, "the drive or share of the folder does not exist")),
    }
    match create_one(path, descriptor) {
        Ok(()) => Ok(()),
        Err(_) if path.is_dir() => Ok(()),
        Err(err) => Err(err),
    }
}

/// The descriptor of [`private_dacl_sddl`] for the current account; `None` (logged) when it cannot be built, and the
/// folders then get their parent's permissions.
#[cfg(windows)]
fn private_descriptor() -> Option<LocalMemory> {
    let Some(user) = current_user_sid() else {
        tracing::warn!("the account SID could not be read; new folders get their parent's permissions");
        return None;
    };
    match descriptor_from_sddl(&private_dacl_sddl(user)) {
        Ok(descriptor) => Some(descriptor),
        Err(err) => {
            tracing::warn!(error = %err, "the owner-only permissions could not be built; new folders get their parent's permissions");
            None
        }
    }
}

/// Create `dir` and every missing parent; each folder created here gets the protected owner-only DACL of
/// [`private_dacl_sddl`] from the moment it exists. Folders that exist already, `dir` included, are never changed. A
/// file in the way is an error; an empty path, as for `std::fs::create_dir_all`, is nothing to create.
#[cfg(windows)]
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let dir: std::path::PathBuf = std::path::absolute(dir)?.components().collect();
    if dir.is_dir() {
        return Ok(());
    }
    let descriptor = private_descriptor();
    create_all(&dir, descriptor.as_ref())
}

/// Outside Windows: `std::fs::create_dir_all` with the platform's default permissions.
#[cfg(not(windows))]
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// The control bits of `path`'s security descriptor and its DACL as raw `ACL` bytes (`None` for a NULL DACL).
/// `path` is absolute (the callers make it so), which the `\\?\` form of a long path needs.
#[cfg(windows)]
fn read_security(path: &Path) -> io::Result<(u16, Option<Vec<u8>>)> {
    let wide = win32_path(path)?;
    let mut dacl: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the owner, group and SACL outputs are not requested (null); on success the call
    // stores a LocalAlloc'd descriptor in `raw` (owned by the guard below) and a DACL pointer into it (null for a NULL
    // DACL).
    let status = unsafe {
        ffi::GetNamedSecurityInfoW(
            wide.as_ptr(),
            ffi::SE_FILE_OBJECT,
            ffi::DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut raw,
        )
    };
    if status != ffi::ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let descriptor = LocalMemory(raw);
    let (mut control, mut revision) = (0u16, 0u32);
    // SAFETY: `descriptor` holds the valid descriptor returned above; the call writes two integers owned by this frame.
    if unsafe { ffi::GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = (!dacl.is_null()).then(|| {
        let acl = dacl.cast_const().cast::<u8>();
        // SAFETY: a non-null DACL pointer from GetNamedSecurityInfoW points at a complete ACL inside the descriptor,
        // which `descriptor` keeps alive until the end of this function; bytes 2..4 of its 8-byte header give its size.
        unsafe {
            let size = usize::from(u16::from_le_bytes([*acl.add(2), *acl.add(3)])).max(8);
            std::slice::from_raw_parts(acl, size).to_vec()
        }
    });
    drop(descriptor);
    Ok((control, bytes))
}

/// The drive letter of a local drive path (`C:\...`, `\\?\C:\...`); `None` for network and device paths.
#[cfg(windows)]
fn drive_letter(path: &Path) -> Option<u8> {
    use std::path::{Component, Prefix};
    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter),
            _ => None,
        },
        _ => None,
    }
}

/// The drive is a mapped network drive.
#[cfg(windows)]
fn is_remote_drive(letter: u8) -> bool {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a NUL-terminated root path such as `C:\`; the call only reads it.
    unsafe { ffi::GetDriveTypeW(root.as_ptr()) == ffi::DRIVE_REMOTE }
}

/// The folder lets Everyone, Users or Authenticated Users read or change the files in it ([`others_reach_files`]),
/// read now. `false` for a folder that does not exist (yet), one whose permissions cannot be read, and folders on
/// network shares, which are not checked (module docs).
#[cfg(windows)]
pub fn is_shared(dir: &Path) -> bool {
    let Ok(dir) = std::path::absolute(dir) else {
        return false;
    };
    if drive_letter(&dir).is_none_or(is_remote_drive) {
        return false;
    }
    match read_security(&dir) {
        Ok((_, None)) => true,
        Ok((_, Some(bytes))) => parse_acl(&bytes).is_none_or(|aces| others_reach_files(Some(&aces))),
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::debug!(error = %err, "the permissions of the recordings folder could not be read");
            }
            false
        }
    }
}

/// Outside Windows no folder counts as shared.
#[cfg(not(windows))]
pub fn is_shared(_dir: &Path) -> bool {
    false
}

/// Test helper: create one folder with any SDDL (no fallback), for folders that are open to other users on purpose.
#[cfg(all(test, windows))]
pub(crate) fn create_dir_with_sddl(path: &Path, sddl: &str) -> io::Result<()> {
    create_with(path, &descriptor_from_sddl(sddl)?)
}

/// Test helper: the control bits and the parsed DACL of a file or folder (`None` = NULL DACL).
#[cfg(all(test, windows))]
pub(crate) fn security_of(path: &Path) -> io::Result<(u16, Option<Vec<Ace>>)> {
    let (control, bytes) = read_security(path)?;
    let aces = match bytes {
        Some(bytes) => Some(parse_acl(&bytes).ok_or_else(|| io::Error::other("malformed DACL"))?),
        None => None,
    };
    Ok((control, aces))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made-up account SIDs of one machine (the real ones of this PC are read where a test needs them).
    const ME: &str = "S-1-5-21-1111111111-2222222222-333333333-1001";
    const OTHER_ACCOUNT: &str = "S-1-5-21-1111111111-2222222222-333333333-1002";
    /// Domain Users of the made-up domain above (on a PC without a domain: its "None" group).
    const DOMAIN_USERS: &str = "S-1-5-21-1111111111-2222222222-333333333-513";
    const OICI: u8 = OBJECT_INHERIT | CONTAINER_INHERIT;

    /// Binary form of a SID written as `S-R-A-S1-...`.
    fn sid_bytes(text: &str) -> Vec<u8> {
        let parts: Vec<u64> = text.trim_start_matches("S-").split('-').map(|p| p.parse().expect("number")).collect();
        let subs = &parts[2..];
        let mut bytes = vec![u8::try_from(parts[0]).unwrap(), u8::try_from(subs.len()).unwrap()];
        bytes.extend_from_slice(&parts[1].to_be_bytes()[2..]);
        for sub in subs {
            bytes.extend_from_slice(&u32::try_from(*sub).unwrap().to_le_bytes());
        }
        bytes
    }

    /// A raw ACL from `(kind, flags, mask, SID)` entries.
    fn acl(entries: &[(u8, u8, u32, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (kind, flags, mask, sid) in entries {
            let sid = sid_bytes(sid);
            body.extend_from_slice(&[*kind, *flags]);
            body.extend_from_slice(&u16::try_from(8 + sid.len()).unwrap().to_le_bytes());
            body.extend_from_slice(&mask.to_le_bytes());
            body.extend_from_slice(&sid);
        }
        let mut bytes = vec![2u8, 0];
        bytes.extend_from_slice(&u16::try_from(8 + body.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&body);
        bytes
    }

    fn reach(entries: &[(u8, u8, u32, &str)]) -> bool {
        others_reach_files(Some(&parse_acl(&acl(entries)).expect("a well-formed ACL")))
    }

    #[test]
    fn sids_and_acls_are_read_from_their_binary_form() {
        for sid in [EVERYONE, USERS, AUTHENTICATED_USERS, LOCAL_SYSTEM, ADMINISTRATORS, ME] {
            assert_eq!(sid_string(&sid_bytes(sid)).as_deref(), Some(sid));
        }
        assert_eq!(sid_string(&[1]), None);
        assert_eq!(sid_string(&sid_bytes(ME)[..20]), None, "a SID cut short");

        let entries = [(ACCESS_DENIED, OICI, FILE_ALL_ACCESS, EVERYONE), (ACCESS_ALLOWED, INHERITED, GENERIC_READ, ME)];
        let bytes = acl(&entries);
        let parsed = parse_acl(&bytes).expect("parsed");
        assert_eq!(
            parsed,
            vec![
                Ace { kind: ACCESS_DENIED, flags: OICI, mask: FILE_ALL_ACCESS, sid: Some(EVERYONE.into()) },
                Ace { kind: ACCESS_ALLOWED, flags: INHERITED, mask: GENERIC_READ, sid: Some(ME.into()) },
            ]
        );
        assert_eq!(parse_acl(&acl(&[])), Some(Vec::new()), "an empty DACL");
        // An object entry (kind 5) keeps its kind and mask; its trustee is not read.
        let object = parse_acl(&acl(&[(5, 0, FILE_READ_DATA, EVERYONE)])).expect("parsed");
        assert_eq!(object, vec![Ace { kind: 5, flags: 0, mask: FILE_READ_DATA, sid: None }]);

        // Malformed bytes are refused, never read past their end.
        assert_eq!(parse_acl(&bytes[..7]), None, "a header cut short");
        assert_eq!(parse_acl(&bytes[..bytes.len() - 1]), None, "AclSize larger than the bytes");
        let mut more = bytes.clone();
        more[4] = 3;
        assert_eq!(parse_acl(&more), None, "AceCount larger than the entries");
        let mut tiny = bytes.clone();
        tiny[10] = 4;
        tiny[11] = 0;
        assert_eq!(parse_acl(&tiny), None, "an entry smaller than its header and mask");
        let mut long = bytes.clone();
        long[10] = 0xff;
        assert_eq!(parse_acl(&long), None, "an entry running past the ACL");
        let mut short_sid = acl(&[(ACCESS_ALLOWED, 0, FILE_READ_DATA, ME)]);
        short_sid[9 + 8] = 9;
        assert_eq!(parse_acl(&short_sid), None, "a SID longer than its entry");
    }

    #[test]
    fn others_reach_files_follows_inheritance_and_deny_order() {
        let allow = |flags: u8, mask: u32, sid: &'static str| (ACCESS_ALLOWED, flags, mask, sid);
        let deny = |flags: u8, mask: u32, sid: &'static str| (ACCESS_DENIED, flags, mask, sid);
        // The DACL the app gives its folders, and a profile folder's (another account named explicitly is not one of
        // the three groups).
        assert!(!reach(&[
            allow(OICI, FILE_ALL_ACCESS, ME),
            allow(OICI, FILE_ALL_ACCESS, LOCAL_SYSTEM),
            allow(OICI, FILE_ALL_ACCESS, ADMINISTRATORS)
        ]));
        assert!(!reach(&[allow(OICI, 0x0013_01bf, OTHER_ACCOUNT), allow(OICI | INHERITED, FILE_ALL_ACCESS, ME)]));
        // A folder made under D:\ (measured on this PC): Authenticated Users may modify files, Users may read them.
        let under_drive_root = [
            allow(0, FILE_ALL_ACCESS, ADMINISTRATORS),
            allow(OICI | INHERIT_ONLY | INHERITED, GENERIC_ALL, ADMINISTRATORS),
            allow(0, FILE_ALL_ACCESS, LOCAL_SYSTEM),
            allow(0, 0x0013_01bf, AUTHENTICATED_USERS),
            allow(OICI | INHERIT_ONLY | INHERITED, DELETE | GENERIC_EXECUTE | GENERIC_WRITE | GENERIC_READ, AUTHENTICATED_USERS),
            allow(0, 0x0012_00a9, USERS),
            allow(OICI | INHERIT_ONLY | INHERITED, GENERIC_EXECUTE | GENERIC_READ, USERS),
        ];
        assert!(reach(&under_drive_root));
        assert!(reach(&under_drive_root[5..]), "Users reading the files is enough");
        assert!(reach(&[allow(OICI, GENERIC_ALL, AUTHENTICATED_USERS)]), "generic rights are mapped");
        assert!(reach(&[allow(OBJECT_INHERIT | INHERIT_ONLY, FILE_GENERIC_READ, EVERYONE)]), "files only");
        // Listing the folder alone reaches no file; deleting children of the folder or its subfolders does.
        assert!(!reach(&[allow(0, FILE_GENERIC_READ, EVERYONE)]));
        assert!(!reach(&[allow(0, FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_APPEND_DATA, USERS)]));
        assert!(reach(&[allow(0, FILE_DELETE_CHILD, USERS)]));
        assert!(reach(&[allow(CONTAINER_INHERIT | INHERIT_ONLY, FILE_DELETE_CHILD, AUTHENTICATED_USERS)]));
        assert!(reach(&[allow(0, WRITE_DAC, EVERYONE)]), "whoever may rewrite the permissions may take the files");
        // Deny against allow, in order.
        assert!(!reach(&[deny(OICI, FILE_ALL_ACCESS, EVERYONE), allow(OICI, FILE_ALL_ACCESS, EVERYONE)]));
        assert!(reach(&[allow(OICI, FILE_ALL_ACCESS, EVERYONE), deny(OICI, FILE_ALL_ACCESS, EVERYONE)]));
        assert!(!reach(&[deny(OICI, FILE_READ_DATA, USERS), allow(OICI, FILE_GENERIC_READ, USERS)]), "only the read right was denied");
        assert!(
            reach(&[deny(0, FILE_ALL_ACCESS, EVERYONE), allow(OBJECT_INHERIT | INHERIT_ONLY, GENERIC_READ, EVERYONE)]),
            "a deny on the folder alone leaves the files open"
        );
        assert!(
            !reach(&[deny(OICI, FILE_ALL_ACCESS, AUTHENTICATED_USERS), allow(OICI, FILE_ALL_ACCESS, USERS)]),
            "one account holds all three groups"
        );
        // Conditional entries: an allow may hold, a deny may not.
        assert!(reach(&[(ACCESS_ALLOWED_CALLBACK, OICI, FILE_GENERIC_READ, EVERYONE)]));
        assert!(reach(&[(ACCESS_DENIED_CALLBACK, OICI, FILE_ALL_ACCESS, EVERYONE), allow(OICI, FILE_GENERIC_READ, EVERYONE)]));
        // NULL DACL: no access control at all. Empty DACL: no access for anybody.
        assert!(others_reach_files(None));
        assert!(!reach(&[]));
        // The groups that hold every account of one kind: what they are allowed is open, listing the folder alone is
        // not, and a deny for one of them leaves the accounts outside it (a grant to Users) open.
        for group in [INTERACTIVE, LOCAL, CONSOLE_LOGON, LOCAL_ACCOUNT, DOMAIN_USERS] {
            assert!(is_wide_group(group), "{group}");
            assert!(reach(&[allow(OICI, FILE_GENERIC_READ, group)]), "{group}");
            assert!(reach(&[allow(OBJECT_INHERIT | INHERIT_ONLY, FILE_GENERIC_WRITE, group)]), "{group}: files only");
            assert!(!reach(&[allow(0, FILE_GENERIC_READ, group)]), "{group}: listing the folder alone");
            assert!(reach(&[deny(OICI, FILE_ALL_ACCESS, group), allow(OICI, FILE_GENERIC_READ, USERS)]), "{group}: deny");
        }
        // A single account, an account whose RID only ends in 513, RID 513 outside an account domain and a cut-short
        // domain SID are no such group.
        for sid in [ME, OTHER_ACCOUNT, "S-1-5-21-1111111111-2222222222-333333333-1513", "S-1-5-32-513", "S-1-5-21-1-2-513"] {
            assert!(!is_wide_group(sid), "{sid}");
            assert!(!reach(&[allow(OICI, FILE_ALL_ACCESS, sid)]), "{sid}");
        }
    }

    #[test]
    fn the_private_dacl_names_the_user_system_and_administrators_only() {
        assert_eq!(private_dacl_sddl(ME), format!("D:PAI(A;OICI;FA;;;{ME})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
        #[cfg(windows)]
        {
            let me = current_user_sid().expect("the account SID");
            assert!(me.starts_with("S-1-5-"), "{me}");
            assert_eq!(current_user_sid(), Some(me), "read once");
        }
    }

    /// The SIDs of a DACL, sorted.
    #[cfg(windows)]
    fn trustees(dacl: &[Ace]) -> Vec<String> {
        let mut sids: Vec<String> = dacl.iter().map(|ace| ace.sid.clone().expect("a trustee")).collect();
        sids.sort();
        sids
    }

    #[cfg(windows)]
    fn owner_only(me: &str) -> Vec<String> {
        let mut sids = vec![me.to_string(), LOCAL_SYSTEM.to_string(), ADMINISTRATORS.to_string()];
        sids.sort();
        sids
    }

    #[cfg(windows)]
    fn absolute(dir: &crate::test_support::TestDir) -> std::path::PathBuf {
        std::path::absolute(dir.path()).expect("absolute path")
    }

    #[cfg(windows)]
    #[test]
    fn created_folder_gets_a_protected_owner_only_dacl() {
        let dir = crate::test_support::TestDir::new("acl-created");
        let base = absolute(&dir);
        let me = current_user_sid().expect("the account SID");
        let base_before = security_of(&base).unwrap();
        let recordings = base.join("IronMemo Recordings");
        let inner = recordings.join("2026");
        create_private_dir_all(&inner).unwrap();
        for folder in [&recordings, &inner] {
            let (control, dacl) = security_of(folder).unwrap();
            assert_ne!(control & SE_DACL_PROTECTED, 0, "{}: nothing is inherited from the parent", folder.display());
            let dacl = dacl.expect("a DACL, not a NULL one");
            assert_eq!(trustees(&dacl), owner_only(me), "{}: the user, SYSTEM and Administrators only", folder.display());
            for ace in &dacl {
                assert_eq!((ace.kind, ace.flags, ace.mask), (ACCESS_ALLOWED, OICI, FILE_ALL_ACCESS), "{ace:?}");
            }
            assert!(!is_shared(folder));
        }
        // Files and subfolders made later (by the engine) inherit exactly these entries.
        let file = inner.join("segment-00001.opus");
        std::fs::write(&file, b"OggS").unwrap();
        let sub = inner.join("rec-1");
        std::fs::create_dir(&sub).unwrap();
        for child in [&file, &sub] {
            let dacl = security_of(child).unwrap().1.expect("a DACL");
            assert_eq!(trustees(&dacl), owner_only(me), "{}", child.display());
            assert!(
                dacl.iter().all(|ace| ace.flags & INHERITED != 0 && ace.kind == ACCESS_ALLOWED && ace.mask == FILE_ALL_ACCESS),
                "{dacl:?}"
            );
            assert!(dacl.iter().all(|ace| !OTHER_USERS.contains(&ace.sid.as_deref().unwrap_or_default())));
        }
        // The parent that existed before is untouched, and a second call changes nothing.
        assert_eq!(security_of(&base).unwrap(), base_before);
        let inner_before = security_of(&inner).unwrap();
        create_private_dir_all(&inner).unwrap();
        assert_eq!(security_of(&inner).unwrap(), inner_before);
    }

    #[cfg(windows)]
    #[test]
    fn an_existing_folder_is_never_changed() {
        let dir = crate::test_support::TestDir::new("acl-existing");
        let base = absolute(&dir);
        let me = current_user_sid().expect("the account SID");
        // A folder open to every user of the PC (Users may read, as under D:\), made by this test, with a file in it.
        let open = base.join("Open");
        create_dir_with_sddl(&open, &format!("D:PAI(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)")).unwrap();
        let existing = open.join("Recordings");
        std::fs::create_dir(&existing).unwrap();
        let file = existing.join("segment-00001.opus");
        std::fs::write(&file, b"OggS").unwrap();
        let (before, file_before) = (security_of(&existing).unwrap(), security_of(&file).unwrap());
        assert_eq!(before.0 & SE_DACL_PROTECTED, 0, "it inherits from its parent");
        assert!(is_shared(&existing));

        create_private_dir_all(&existing).unwrap();
        assert_eq!(security_of(&existing).unwrap(), before, "an existing folder keeps its permissions");
        assert!(is_shared(&existing), "and is still reported as it is");
        // A new folder inside it is private; neither the folder nor its file changes.
        let new = existing.join("New").join("Deeper");
        create_private_dir_all(&new).unwrap();
        assert!(!is_shared(&new) && !is_shared(new.parent().unwrap()));
        assert_eq!(security_of(&existing).unwrap(), before);
        assert_eq!(security_of(&file).unwrap(), file_before);
        assert_eq!(std::fs::read(&file).unwrap(), b"OggS");
        // A file in the way stays a file.
        let in_the_way = base.join("in-the-way");
        std::fs::write(&in_the_way, b"not a folder").unwrap();
        let file_acl = security_of(&in_the_way).unwrap();
        assert!(create_private_dir_all(&in_the_way).is_err());
        assert!(create_private_dir_all(&in_the_way.join("below")).is_err());
        assert_eq!(std::fs::read(&in_the_way).unwrap(), b"not a folder");
        assert_eq!(security_of(&in_the_way).unwrap(), file_acl);
        // An empty path (the parent of a bare file name) is nothing to create, as for std::fs::create_dir_all.
        assert!(create_private_dir_all(Path::new("")).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_open_to_everyone_is_reported_shared() {
        let dir = crate::test_support::TestDir::new("acl-shared");
        let base = absolute(&dir);
        let me = current_user_sid().expect("the account SID");
        // The "None" group of this PC (RID 513 of the account's domain; Domain Users on a domain).
        let none = format!("{}-513", me.rsplit_once('-').expect("a domain account SID").0);
        // Every folder here is made by this test with the user holding full control (so the test can remove it).
        let cases = [
            ("interactive-reads", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;IU)"), true),
            ("local-accounts-read", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;{LOCAL_ACCOUNT})"), true),
            ("console-logon-reads", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;{CONSOLE_LOGON})"), true),
            ("none-group-reads", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;{none})"), true),
            ("everyone-reads", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;WD)"), true),
            ("users-read-and-run", format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)"), true),
            ("authenticated-modify-as-on-c", format!("D:P(A;OICI;FA;;;{me})(A;;LC;;;AU)(A;OICIIO;SDGXGWGR;;;AU)"), true),
            ("no-access-control", "D:NO_ACCESS_CONTROL".to_string(), true),
            ("everyone-lists-only", format!("D:P(A;OICI;FA;;;{me})(A;;FR;;;WD)"), false),
            ("another-account", format!("D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;{OTHER_ACCOUNT})"), false),
            ("owner-only", private_dacl_sddl(me), false),
        ];
        for (name, sddl, shared) in &cases {
            let folder = base.join(name);
            create_dir_with_sddl(&folder, sddl).unwrap();
            assert_eq!(is_shared(&folder), *shared, "{name}: {sddl}");
        }
        // Inherited, as a folder made under D:\ is: open; made by the app in the same place: private.
        let open = base.join("users-read-and-run");
        std::fs::create_dir(open.join("Plain")).unwrap();
        assert!(is_shared(&open.join("Plain")));
        create_private_dir_all(&open.join("Private")).unwrap();
        assert!(!is_shared(&open.join("Private")));
        // Not reported: a folder that does not exist yet, and folders on a network share (not even looked up).
        assert!(!is_shared(&base.join("missing")));
        let asked = std::time::Instant::now();
        assert!(!is_shared(Path::new(r"\\ironmemo-no-such-host.invalid\share\IronMemo Recordings")));
        assert!(asked.elapsed() < std::time::Duration::from_secs(1), "no network wait: {:?}", asked.elapsed());
    }
}

//! Microsoft Store update probes for the Store package (decision D145).
//!
//! With `uap17:UpdateWhileInUse` = `defer` (D143), Windows 11 24H2 and later stage a Store update while the app runs
//! and finish it at the next start after the app's processes have ended ("Windows completes registration when the
//! package can be updated, such as during a later activation", MSIX troubleshooting guide). The shell offers a restart
//! only on positive evidence that an update waits for exactly that:
//! - an item of the Store's download and install queue for this package, kind `Update`, extended state
//!   `PausedPackagesInUse` or `PausedReadyToInstall` ([`waits_for_restart`]);
//! - Windows finishing the staging of, or the update to, a newer version of this package while it runs
//!   (`PackageCatalog` events, [`watch_staging`]).
//!
//! `GetAppAndOptionalStorePackageUpdatesAsync` lists updates "available for download from the Microsoft Store": it
//! cannot tell a downloaded update from one not fetched yet, so its answer is only logged ([`StoreAnswer::Answer`]).
//!
//! A `StoreContext` needs a retail Store licence ("A developer license is not a retail license and is not supported;
//! using one may result in errors or crashes"), so none is created unless the running package is signed by the Store
//! (`Package.SignatureKind` = `Store`). No call here shows UI, so no owner window (`IInitializeWithWindow`) is needed.
//! Every asynchronous Store call is bounded by the caller's timeout and cancelled when it runs over.

/// `StoreQueueItemKind::Update`.
pub const KIND_UPDATE: i32 = 1;
/// `StoreQueueItemExtendedState::PausedPackagesInUse`: "The installation of the package was paused because the app is
/// already using the related packages."
pub const PAUSED_PACKAGES_IN_USE: i32 = 10;
/// `StoreQueueItemExtendedState::PausedReadyToInstall`: "The package is paused but ready to install."
pub const PAUSED_READY_TO_INSTALL: i32 = 14;

/// One item of the Store's download and install queue for this app, as read (raw enum values, -1 when unreadable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueEntry {
    /// The item belongs to this package family (not to an optional package of the app).
    pub ours: bool,
    /// `StoreQueueItemKind`: 0 install, 1 update, 2 repair.
    pub kind: i32,
    /// `StoreQueueItemState`: 0 active, 1 completed, 2 canceled, 3 error, 4 paused.
    pub state: i32,
    /// `StoreQueueItemExtendedState` (0..=14).
    pub extended: i32,
}

/// An update of this package sits in the Store queue and waits only for the app to close.
pub fn waits_for_restart(queue: &[QueueEntry]) -> bool {
    queue.iter().any(|e| e.ours && e.kind == KIND_UPDATE && matches!(e.extended, PAUSED_PACKAGES_IN_USE | PAUSED_READY_TO_INSTALL))
}

/// A package version `[major, minor, build, revision]`.
pub type Version = [u16; 4];

/// `candidate` is a later version than `current`, compared part by part as Windows orders package versions.
pub fn is_newer(candidate: Version, current: Version) -> bool {
    candidate > current
}

/// `1.2.3.0`.
pub fn version_text(version: Version) -> String {
    format!("{}.{}.{}.{}", version[0], version[1], version[2], version[3])
}

/// The queue for the log: `kind/state/extended` per item, `*` in front of this package's items, `none` when empty.
pub fn queue_text(queue: &[QueueEntry]) -> String {
    if queue.is_empty() {
        return "none".to_string();
    }
    queue.iter().map(|e| format!("{}{}/{}/{}", if e.ours { "*" } else { "" }, e.kind, e.state, e.extended)).collect::<Vec<_>>().join(" ")
}

/// What one Store check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreAnswer {
    /// The Store was not asked: no package identity, or a package the Store did not sign (developer, sideloaded).
    Ineligible(String),
    /// The Store was asked but gave no usable answer (no network, Store service error, no answer in time).
    NoAnswer(String),
    /// The Store answered.
    Answer {
        /// The app's items in the Store queue.
        queue: Vec<QueueEntry>,
        /// The newest version of this package the Store offers, for the log only.
        offered: Option<String>,
    },
}

#[cfg(windows)]
pub use imp::{current_aumid, current_version, eligibility, probe, store_context_calls, watch_staging};

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use windows::core::{Error, PWSTR};
    use windows::ApplicationModel::{Package, PackageCatalog, PackageSignatureKind, PackageStagingEventArgs, PackageUpdatingEventArgs};
    use windows::Foundation::TypedEventHandler;
    use windows::Services::Store::{StoreContext, StorePackageUpdate, StoreQueueItem};
    use windows::Win32::Foundation::{ERROR_SUCCESS, ERROR_TIMEOUT};
    use windows::Win32::Storage::Packaging::Appx::GetCurrentApplicationUserModelId;

    use super::{is_newer, version_text, QueueEntry, StoreAnswer, Version};

    /// `AsyncStatus::Started`.
    const ASYNC_STARTED: i32 = 0;
    /// How often a bounded wait looks at the call.
    const POLL: Duration = Duration::from_millis(50);

    /// Wait for an asynchronous WinRT call (`IAsyncOperation`) at most `$timeout`, looking at its status every
    /// [`POLL`]; one that runs over is cancelled and counts as an error. A macro, not a function: `windows` 0.62 keeps
    /// `IAsyncOperation` in `windows-future`, which this crate cannot name without a new dependency (Cargo.lock is
    /// frozen), and the methods are called on the inferred type.
    macro_rules! bounded {
        ($op:expr, $timeout:expr) => {{
            let op = $op;
            let deadline = Instant::now() + $timeout;
            loop {
                match op.Status().map(|status| status.0) {
                    Ok(ASYNC_STARTED) if Instant::now() < deadline => std::thread::sleep(POLL),
                    Ok(ASYNC_STARTED) => {
                        let _ = op.Cancel();
                        break Err(Error::new(ERROR_TIMEOUT.to_hresult(), "no answer in time"));
                    }
                    // Completed gives the results; Canceled and Error give their error.
                    Ok(_) => break op.GetResults(),
                    Err(e) => break Err(e),
                }
            }
        }};
    }

    /// `StoreContext` objects this process created; tests check it stays 0 outside a Store package.
    static STORE_CONTEXT_CALLS: AtomicUsize = AtomicUsize::new(0);

    /// How many times this process created a `StoreContext`.
    pub fn store_context_calls() -> usize {
        STORE_CONTEXT_CALLS.load(Ordering::SeqCst)
    }

    /// The running package when the Store signed it, else why the Store must not be asked.
    fn store_package() -> Result<Package, String> {
        let package = Package::Current().map_err(|e| format!("no package identity ({:?})", e.code()))?;
        let kind = package.SignatureKind().map_err(|e| format!("signature kind unreadable ({:?})", e.code()))?;
        if kind == PackageSignatureKind::Store {
            Ok(package)
        } else {
            Err(format!("package not signed by the Store (signature kind {})", kind.0))
        }
    }

    /// `Ok` when the Store may be asked (a Store-signed package), else the reason.
    pub fn eligibility() -> Result<(), String> {
        store_package().map(drop)
    }

    /// Family name and version of a package.
    fn family_and_version(package: &Package) -> Option<(String, Version)> {
        let id = package.Id().ok()?;
        let family = id.FamilyName().ok()?.to_string_lossy();
        let v = id.Version().ok()?;
        Some((family, [v.Major, v.Minor, v.Build, v.Revision]))
    }

    /// The version of `package` when it is this family's and newer than `current`.
    fn newer_version(package: &Package, family: &str, current: Version) -> Option<String> {
        let (other_family, version) = family_and_version(package)?;
        (other_family.eq_ignore_ascii_case(family) && is_newer(version, current)).then(|| version_text(version))
    }

    /// Ask the Store about this package: its queue items and the newest version offered. Each call waits at most
    /// `timeout`.
    pub fn probe(timeout: Duration) -> StoreAnswer {
        let package = match store_package() {
            Ok(package) => package,
            Err(why) => return StoreAnswer::Ineligible(why),
        };
        let Some((family, _)) = family_and_version(&package) else {
            return StoreAnswer::NoAnswer("package id unreadable".to_string());
        };
        STORE_CONTEXT_CALLS.fetch_add(1, Ordering::SeqCst);
        let context = match StoreContext::GetDefault() {
            Ok(context) => context,
            Err(e) => return StoreAnswer::NoAnswer(format!("StoreContext ({:?})", e.code())),
        };
        let items = match context.GetAssociatedStoreQueueItemsAsync().and_then(|op| bounded!(op, timeout)) {
            Ok(items) => items,
            Err(e) => return StoreAnswer::NoAnswer(format!("Store queue ({:?})", e.code())),
        };
        let queue = (0..items.Size().unwrap_or(0)).filter_map(|i| items.GetAt(i).ok()).map(|item| queue_entry(&item, &family)).collect();
        let offered = context.GetAppAndOptionalStorePackageUpdatesAsync().and_then(|op| bounded!(op, timeout)).ok().and_then(|updates| {
            (0..updates.Size().unwrap_or(0))
                .filter_map(|i| updates.GetAt(i).ok())
                .filter_map(|update| offered_version(&update, &family))
                .max()
                .map(version_text)
        });
        StoreAnswer::Answer { queue, offered }
    }

    fn queue_entry(item: &StoreQueueItem, family: &str) -> QueueEntry {
        let ours = item.PackageFamilyName().map(|f| f.to_string_lossy().eq_ignore_ascii_case(family)).unwrap_or(false);
        let kind = item.InstallKind().map(|k| k.0).unwrap_or(-1);
        let (state, extended) = item
            .GetCurrentStatus()
            .map(|s| (s.PackageInstallState().map(|x| x.0).unwrap_or(-1), s.PackageInstallExtendedState().map(|x| x.0).unwrap_or(-1)))
            .unwrap_or((-1, -1));
        QueueEntry { ours, kind, state, extended }
    }

    fn offered_version(update: &StorePackageUpdate, family: &str) -> Option<Version> {
        let (other, version) = family_and_version(&update.Package().ok()?)?;
        other.eq_ignore_ascii_case(family).then_some(version)
    }

    /// Call `on_newer(version)` when Windows finishes staging, or updating to, a newer version of this package while
    /// the app runs (`PackageCatalog.OpenForCurrentPackage` events, delivered on a system thread). The catalog is kept
    /// for the rest of the process on purpose (`mem::forget`): the subscription lasts as long as the app.
    pub fn watch_staging(on_newer: impl Fn(String) + Send + Sync + 'static) -> Result<(), String> {
        let package = store_package()?;
        let (family, current) = family_and_version(&package).ok_or("package id unreadable")?;
        let catalog = PackageCatalog::OpenForCurrentPackage().map_err(|e| format!("package catalog ({:?})", e.code()))?;
        let on_newer = Arc::new(on_newer);

        let (staged, staged_family) = (on_newer.clone(), family.clone());
        catalog
            .PackageStaging(&TypedEventHandler::<PackageCatalog, PackageStagingEventArgs>::new(move |_, args| {
                let args = args.ok()?;
                if args.IsComplete()? && args.ErrorCode()?.is_ok() {
                    if let Some(version) = newer_version(&args.Package()?, &staged_family, current) {
                        staged(version);
                    }
                }
                Ok(())
            }))
            .map_err(|e| format!("staging events ({:?})", e.code()))?;

        let (updated, updated_family) = (on_newer, family);
        catalog
            .PackageUpdating(&TypedEventHandler::<PackageCatalog, PackageUpdatingEventArgs>::new(move |_, args| {
                let args = args.ok()?;
                if args.IsComplete()? && args.ErrorCode()?.is_ok() {
                    if let Some(version) = newer_version(&args.TargetPackage()?, &updated_family, current) {
                        updated(version);
                    }
                }
                Ok(())
            }))
            .map_err(|e| format!("updating events ({:?})", e.code()))?;

        std::mem::forget(catalog);
        Ok(())
    }

    /// The version of the running package (`1.2.3.0`); `None` without package identity. It reads the package id
    /// only, so it never reaches the Store.
    pub fn current_version() -> Option<String> {
        let package = Package::Current().ok()?;
        family_and_version(&package).map(|(_, version)| version_text(version))
    }

    /// The application user model id (`PackageFamilyName!AppId`) of this process; `None` without package identity.
    pub fn current_aumid() -> Option<String> {
        let mut length: u32 = 0;
        // SAFETY: with no buffer the call only reports the length needed (in UTF-16 units, terminator included).
        let _ = unsafe { GetCurrentApplicationUserModelId(&mut length, None) };
        if length == 0 || length > 1024 {
            return None;
        }
        let mut buffer = vec![0u16; length as usize];
        // SAFETY: `buffer` holds `length` UTF-16 units and lives in this frame for the call.
        let status = unsafe { GetCurrentApplicationUserModelId(&mut length, Some(PWSTR(buffer.as_mut_ptr()))) };
        if status != ERROR_SUCCESS {
            return None;
        }
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16(&buffer[..end]).ok().filter(|id| !id.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ours: bool, kind: i32, state: i32, extended: i32) -> QueueEntry {
        QueueEntry { ours, kind, state, extended }
    }

    #[test]
    fn only_an_update_of_this_package_paused_for_the_app_waits_for_a_restart() {
        assert!(!waits_for_restart(&[]), "an empty queue");
        assert!(waits_for_restart(&[entry(true, KIND_UPDATE, 4, PAUSED_PACKAGES_IN_USE)]));
        assert!(waits_for_restart(&[entry(true, KIND_UPDATE, 4, PAUSED_READY_TO_INSTALL)]));
        for extended in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13] {
            assert!(!waits_for_restart(&[entry(true, KIND_UPDATE, 0, extended)]), "extended state {extended}");
        }
        assert!(!waits_for_restart(&[entry(false, KIND_UPDATE, 4, PAUSED_PACKAGES_IN_USE)]), "another package of the app");
        assert!(!waits_for_restart(&[entry(true, 0, 4, PAUSED_PACKAGES_IN_USE)]), "an install, not an update");
        assert!(!waits_for_restart(&[entry(true, 2, 4, PAUSED_PACKAGES_IN_USE)]), "a repair");
        assert!(waits_for_restart(&[entry(false, KIND_UPDATE, 0, 3), entry(true, KIND_UPDATE, 4, PAUSED_PACKAGES_IN_USE)]));
    }

    #[test]
    fn versions_compare_part_by_part() {
        assert!(is_newer([1, 0, 1, 0], [1, 0, 0, 0]));
        assert!(is_newer([1, 10, 0, 0], [1, 9, 65_535, 0]), "numbers, not text: 10 > 9");
        assert!(is_newer([2, 0, 0, 0], [1, 65_535, 65_535, 65_535]));
        assert!(!is_newer([1, 0, 0, 0], [1, 0, 0, 0]), "the same version");
        assert!(!is_newer([0, 9, 0, 0], [1, 0, 0, 0]), "an older one");
        assert_eq!(version_text([1, 2, 30, 0]), "1.2.30.0");
    }

    #[test]
    fn the_queue_text_marks_this_packages_items() {
        assert_eq!(queue_text(&[]), "none");
        assert_eq!(queue_text(&[entry(true, 1, 4, 10), entry(false, 0, 0, 3)]), "*1/4/10 0/0/3");
    }

    /// The test process has no package identity: nothing reaches the Store, and every probe says so.
    #[cfg(windows)]
    #[test]
    fn outside_a_store_package_the_store_is_never_asked() {
        let answer = probe(std::time::Duration::from_secs(5));
        assert!(matches!(answer, StoreAnswer::Ineligible(_)), "{answer:?}");
        assert!(eligibility().is_err());
        assert!(watch_staging(|_| {}).is_err());
        assert_eq!(current_aumid(), None);
        assert_eq!(current_version(), None);
        assert_eq!(store_context_calls(), 0, "a StoreContext was created outside a Store package");
    }
}

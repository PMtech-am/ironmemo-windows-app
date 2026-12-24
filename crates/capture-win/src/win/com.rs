//! COM apartment handling: every WASAPI object lives on the thread that created it, in an MTA.

use std::marker::PhantomData;

use audio_pipeline::{PipelineError, Result};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use crate::hresult::hresult_hex;

/// COM initialised in the multithreaded apartment on the current thread, balanced on drop. Not `Send`:
/// `CoUninitialize` must run on the thread that initialised COM.
pub(crate) struct MtaGuard {
    _not_send: PhantomData<*const ()>,
}

impl MtaGuard {
    /// Enter the MTA on the calling thread.
    pub(crate) fn enter() -> Result<Self> {
        // SAFETY: plain per-thread COM initialisation; a success (S_OK or S_FALSE) is balanced by the
        // `CoUninitialize` in `Drop`, which runs on this same thread because the guard is not `Send`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return Err(PipelineError::SourceUnavailable(format!(
                "COM initialisation failed with HRESULT {}",
                hresult_hex(hr.0)
            )));
        }
        Ok(Self { _not_send: PhantomData })
    }
}

impl Drop for MtaGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful `CoInitializeEx` of `enter` on the same thread; every COM object
        // created under this guard is a local of an inner scope and has been released already.
        unsafe { CoUninitialize() };
    }
}

/// Run `f` on a short-lived helper thread with its own MTA, so that no COM object and no apartment
/// state leaks into or out of the caller's thread (the caller may be a UI thread in an STA).
pub(crate) fn run_in_mta<T: Send>(name: &str, f: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn_scoped(scope, || {
                let _com = MtaGuard::enter()?;
                f()
            })
            .map_err(PipelineError::Io)?;
        handle
            .join()
            .unwrap_or_else(|_| Err(PipelineError::SourceUnavailable(format!("{name}: helper thread panicked"))))
    })
}

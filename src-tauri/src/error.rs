//! Construction helpers for the frozen [`IpcError`] payload returned by every command.
//!
//! Messages are English fallbacks (the UI localises by code) and never carry tokens, OAuth values, URLs with
//! query strings or file paths with the user's name.

use audio_pipeline::ipc::{IpcError, IpcErrorCode};

/// Message of the error every engine-backed command returns when the build has no audio engine.
pub const ENGINE_NOT_LINKED: &str = "audio engine not linked in this build";

/// The engine-backed commands in a build without the `integrated` feature.
pub fn engine_not_linked() -> IpcError {
    IpcError::new(IpcErrorCode::Unsupported, ENGINE_NOT_LINKED)
}

/// A caller-supplied value is malformed or out of range.
pub fn invalid_argument(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidArgument, message)
}

/// Not allowed in the current recorder phase.
pub fn invalid_state(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::InvalidState, message)
}

/// Not available in this build or on this machine.
pub fn unsupported(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Unsupported, message)
}

/// The user must sign in first.
pub fn auth_required(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::AuthRequired, message)
}

/// Unknown recording or folder.
pub fn not_found(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::NotFound, message)
}

/// Anything else that went wrong inside the shell.
pub fn internal(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Internal, message)
}

/// Local storage (settings file, credential store) failed.
pub fn storage(message: impl Into<String>) -> IpcError {
    IpcError::new(IpcErrorCode::Storage, message)
}

/// An I/O error with a short context; the OS error text carries no path.
pub fn io(context: &str, err: &std::io::Error) -> IpcError {
    IpcError::new(IpcErrorCode::Io, format!("{context}: {err}"))
}

/// A Tauri runtime error (window, tray, plugin).
pub fn runtime(context: &str, err: &tauri::Error) -> IpcError {
    IpcError::new(IpcErrorCode::Internal, format!("{context}: {err}"))
}

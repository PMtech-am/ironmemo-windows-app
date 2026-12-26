//! IronMemo Recorder app shell (Tauri v2): the 31 IPC commands of `audio_pipeline::ipc::COMMANDS`, the tray
//! with its six states, the floating indicator, global hotkeys, OAuth sign-in through the `ironmemo://`
//! deep link with the refresh token in Windows Credential Manager, settings, the credits check, the consent
//! rule, diagnostics and safe quit. Folders the app creates get an owner-only DACL ([`folder_acl`]).
//!
//! The audio engine is reached through the traits in [`services`]; the real implementations are wired in
//! `wiring.rs` behind the `integrated` cargo feature. Without it every engine-backed command answers
//! "audio engine not linked in this build" and the UI says so.

pub mod account;
pub mod auth;
pub mod commands;
pub mod credits;
pub mod diagnostics;
pub mod error;
pub mod events;
pub mod folder_acl;
pub mod hotkeys;
pub mod i18n;
pub mod indicator;
pub mod links;
pub mod logging;
pub mod main_window;
pub mod os;
pub mod paths;
pub mod recording;
pub mod self_test;
pub mod services;
pub mod settings;
pub mod shell;
pub mod state;
pub mod tray;
pub mod tray_icons;
pub mod tray_state;
pub mod util;

#[cfg(feature = "integrated")]
pub mod wiring;

#[cfg(test)]
mod test_support;

pub use auth::token_store::TokenStore;
pub use events::TauriEventSink;

/// Start the application.
pub fn run() {
    shell::run();
}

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
pub mod relaunch;
pub mod self_test;
pub mod services;
pub mod settings;
pub mod shell;
pub mod state;
pub mod store_update;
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

/// D139: the app ships no self-updater (docs/12 H28). An update installed while the app runs would close it, and a
/// recording in progress with it (review item of 2026-12-28); channel B (Microsoft Store, founder decision B8)
/// updates through the Store. These tests fail as soon as an updater appears, so the change that adds one also adds a
/// guard that refuses to install during Recording or Paused.
#[cfg(test)]
mod no_self_updater {
    use std::path::Path;

    /// What in a manifest and a Tauri config would give the app a self-updater.
    fn updater_signs(manifest: &str, conf: &serde_json::Value) -> Vec<&'static str> {
        let mut found = Vec::new();
        if manifest.contains("tauri-plugin-updater") {
            found.push("tauri-plugin-updater dependency");
        }
        if conf.pointer("/plugins/updater").is_some() {
            found.push("plugins.updater");
        }
        found
    }

    #[test]
    fn the_updater_check_catches_a_plugin() {
        let with = serde_json::json!({ "plugins": { "updater": { "endpoints": [] } } });
        assert_eq!(updater_signs("tauri-plugin-updater = \"2\"", &with), vec!["tauri-plugin-updater dependency", "plugins.updater"]);
        assert!(updater_signs("tauri = \"2\"", &serde_json::json!({ "plugins": {} })).is_empty());
    }

    #[test]
    fn the_app_has_no_self_updater() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let read = |path: &Path| std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let manifests = [read(&dir.join("Cargo.toml")), read(&dir.join("..").join("Cargo.toml"))].join("\n");
        for name in ["tauri.conf.json", "tauri.windows.conf.json"] {
            let conf: serde_json::Value = serde_json::from_str(&read(&dir.join(name))).expect(name);
            assert_eq!(updater_signs(&manifests, &conf), Vec::<&str>::new(), "{name}: an updater needs a recording guard first (D139)");
        }
        for entry in std::fs::read_dir(dir.join("capabilities")).expect("capabilities") {
            let path = entry.expect("capability").path();
            assert!(!read(&path).contains("updater:"), "{} grants the updater (D139)", path.display());
        }
        let ui = read(&dir.join("..").join("ui").join("package.json"));
        assert!(!ui.contains("plugin-updater"), "the window asks for updates (D139)");
    }
}

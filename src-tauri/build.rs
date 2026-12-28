// Permission manifest for app commands. FROZEN LIST (stage 6.5): must equal
// audio_pipeline::ipc::COMMANDS; verified by scripts/gates/check-ipc-sync.mjs.
const COMMANDS: &[&str] = &[
    "get_app_info",
    "get_capabilities",
    "get_status",
    "list_sources",
    "list_microphones",
    "start_recording",
    "pause_recording",
    "resume_recording",
    "stop_recording",
    "switch_source",
    "add_bookmark",
    "set_mic_muted",
    "list_recordings",
    "rename_recording",
    "upload_recording",
    "cancel_upload",
    "export_recording",
    "delete_local_recording",
    "open_recordings_folder",
    "get_settings",
    "update_settings",
    "get_account",
    "login",
    "start_login",
    "request_login_code",
    "submit_login_code",
    "cancel_login",
    "logout",
    "copy_consent_notice",
    "run_self_test",
    "show_main_window",
    "hide_main_window",
    "open_link",
    "export_diagnostics",
    "quit_app",
];

fn main() {
    // Hardening (W-R3): restrict Windows static-import DLL resolution to %SystemRoot%\System32
    // (LOAD_LIBRARY_SEARCH_SYSTEM32 = 0x800, Windows 10 RS1+). Applies to this binary before main()
    // runs, neutralizing DLL planting in the per-user NSIS install directory.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");
    }
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)))
        .expect("tauri-build failed");
}

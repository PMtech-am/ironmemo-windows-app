//! IronMemo Recorder app shell (Tauri v2).
//!
//! At the contract freeze this is a compiling skeleton that opens the main window. Commands
//! (`audio_pipeline::ipc::COMMANDS`), tray, floating indicator, deep link, hotkeys, Credential Manager
//! token storage and engine wiring are implemented by the ui-and-tray leaf, which owns `src-tauri/src/**`.

/// Start the application.
pub fn run() {
    tauri::Builder::default()
        .run(tauri::generate_context!())
        .expect("IronMemo Recorder failed to start");
}

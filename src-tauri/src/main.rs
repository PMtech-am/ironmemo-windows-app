// Release builds run without a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// S8 / D111: an optimised build of the `tauri` crate without its `custom-protocol` feature (a plain
// `cargo build --release`) would load the UI from the dev server address (`build.devUrl`, a local port any program can
// serve) with full IPC. tauri-build sets the `dev` cfg exactly then; `tauri build` enables `tauri/custom-protocol`.
#[cfg(all(dev, not(debug_assertions)))]
compile_error!("release builds must come from npm run tauri build");

fn main() {
    ironmemo_recorder_lib::run();
}

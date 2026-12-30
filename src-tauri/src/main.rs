// Release builds run without a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// S8 / D111: an optimised build of the `tauri` crate without its `custom-protocol` feature (a plain
// `cargo build --release`) would load the UI from the dev server address (`build.devUrl`, a local port any program can
// serve) with full IPC. tauri-build sets the `dev` cfg exactly then; `tauri build` enables `tauri/custom-protocol`.
#[cfg(all(dev, not(debug_assertions)))]
compile_error!("release builds must come from npm run tauri build");

#[cfg(windows)]
fn lock_dll_search_order() {
    // W-R3: restrict dynamic LoadLibrary/LoadLibraryEx calls without explicit flags to System32
    // (LOAD_LIBRARY_SEARCH_SYSTEM32 = 0x0000_0800), complementing /DEPENDENTLOADFLAG:0x800 for
    // statically linked imports.
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    }
    let ok = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    debug_assert!(ok != 0, "SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) failed");
}

fn main() {
    #[cfg(windows)]
    lock_dll_search_order();
    // D145: the same executable is the helper that restarts the app for a waiting Store update; it runs before Tauri.
    if let Some(code) = ironmemo_recorder_lib::relaunch::helper_main() {
        std::process::exit(code);
    }
    ironmemo_recorder_lib::run();
}

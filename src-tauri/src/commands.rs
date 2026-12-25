//! The 31 IPC commands of `audio_pipeline::ipc::COMMANDS`, parameter names equal to `COMMAND_ARGS`.
//!
//! Every command is `async` and moves its work to a blocking worker: synchronous Tauri commands run on the
//! main thread, where engine calls would freeze the window and window creation deadlocks on Windows.
//! Engine-backed commands answer `Unsupported: audio engine not linked in this build` when the build has no
//! engine (feature `integrated` off).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use audio_pipeline::ipc::{
    Account, AppEvent, AppInfo, AppSource, Bookmark, DiagnosticsResult, ExportRequest, ExportResult, IpcError, LinkTarget, MicrophoneInfo,
    Phase, PlatformCapabilities, RecorderStatus, RecordingInfo, RecordingState, SelfTestKind, SelfTestResult, Settings, SettingsPatch,
    SourceSpec, StartRequest, View,
};
use tauri::{AppHandle, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;

use crate::error::{auth_required, internal, invalid_argument, invalid_state, not_found, storage};
use crate::recording::{self, validate_id};
use crate::state::AppState;
use crate::{account, diagnostics, links, main_window, shell};

/// Managed state type.
pub type Shared = Arc<AppState>;

/// Longest consent notice accepted for the clipboard.
const MAX_NOTICE_CHARS: usize = 2000;

async fn blocking<T, F>(work: F) -> Result<T, IpcError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, IpcError> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work).await.map_err(|err| {
        // The join error's text carries the panic message (paths, names): the UI gets a fixed sentence.
        let panicked = matches!(&err, tauri::Error::JoinError(join) if join.is_panic());
        tracing::error!(panicked, "a command's background task did not finish");
        internal("background task failed")
    })?
}

#[tauri::command]
pub async fn get_app_info() -> Result<AppInfo, IpcError> {
    blocking(|| Ok(crate::state::app_info())).await
}

#[tauri::command]
pub async fn get_capabilities(state: State<'_, Shared>) -> Result<PlatformCapabilities, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(state.services()?.platform.capabilities())).await
}

#[tauri::command]
pub async fn get_status(state: State<'_, Shared>) -> Result<RecorderStatus, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(recording::status(&state))).await
}

#[tauri::command]
pub async fn list_sources(state: State<'_, Shared>) -> Result<Vec<AppSource>, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(state.services()?.platform.list_app_sources()?)).await
}

#[tauri::command]
pub async fn list_microphones(state: State<'_, Shared>) -> Result<Vec<MicrophoneInfo>, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(state.services()?.platform.list_microphones()?)).await
}

#[tauri::command]
pub async fn start_recording(state: State<'_, Shared>, request: StartRequest) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        // Credits pre-check on the last known numbers: it never delays or blocks the recording.
        let low = crate::credits::precheck(&state);
        let info = recording::start(&state, &request)?;
        state.credits.start(state.clone(), low);
        Ok(info)
    })
    .await
}

#[tauri::command]
pub async fn pause_recording(state: State<'_, Shared>) -> Result<RecorderStatus, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::pause(&state)).await
}

#[tauri::command]
pub async fn resume_recording(state: State<'_, Shared>) -> Result<RecorderStatus, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::resume(&state)).await
}

#[tauri::command]
pub async fn stop_recording(state: State<'_, Shared>) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::stop(&state)).await
}

#[tauri::command]
pub async fn switch_source(state: State<'_, Shared>, source: SourceSpec) -> Result<RecorderStatus, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::switch_source(&state, &source)).await
}

#[tauri::command]
pub async fn add_bookmark(state: State<'_, Shared>, label: Option<String>) -> Result<Bookmark, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::bookmark(&state, label)).await
}

#[tauri::command]
pub async fn set_mic_muted(state: State<'_, Shared>, muted: bool) -> Result<RecorderStatus, IpcError> {
    let state = state.inner().clone();
    blocking(move || recording::set_mic_muted(&state, muted)).await
}

#[tauri::command]
pub async fn list_recordings(state: State<'_, Shared>) -> Result<Vec<RecordingInfo>, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(state.services()?.history.list()?)).await
}

fn recording_or_not_found(state: &AppState, id: &str) -> Result<RecordingInfo, IpcError> {
    state.services()?.history.get(id)?.ok_or_else(|| not_found("recording not found"))
}

#[tauri::command]
pub async fn rename_recording(state: State<'_, Shared>, id: String, title: String) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&id)?;
        let title = recording::clean_title(&title)?;
        state.services()?.history.rename(&id, &title)?;
        state.events.emit(AppEvent::RecordingsChanged);
        recording_or_not_found(&state, &id)
    })
    .await
}

#[tauri::command]
pub async fn upload_recording(state: State<'_, Shared>, id: String) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&id)?;
        let services = state.services()?;
        if !state.tokens.is_signed_in() {
            return Err(auth_required("sign in to upload recordings"));
        }
        let info = recording_or_not_found(&state, &id)?;
        match info.state {
            RecordingState::Recording | RecordingState::Paused => return Err(invalid_state("the recording is still running")),
            RecordingState::Uploaded => return Ok(info),
            RecordingState::Queued | RecordingState::Uploading => {
                // Already queued: "Повторить сейчас" retries due jobs at once.
                services.uploads.kick();
                return Ok(info);
            }
            _ => {}
        }
        services.uploads.enqueue(&id)?;
        recording_or_not_found(&state, &id)
    })
    .await
}

#[tauri::command]
pub async fn cancel_upload(state: State<'_, Shared>, id: String) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&id)?;
        state.services()?.uploads.cancel(&id)?;
        recording_or_not_found(&state, &id)
    })
    .await
}

#[tauri::command]
pub async fn export_recording(state: State<'_, Shared>, request: ExportRequest) -> Result<ExportResult, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&request.recording_id)?;
        let services = state.services()?;
        let dir = crate::paths::exports_dir(Path::new(&state.settings.get().recordings_dir));
        Ok(services.exporter.export(&request.recording_id, request.format, &dir)?)
    })
    .await
}

#[tauri::command]
pub async fn delete_local_recording(state: State<'_, Shared>, id: String) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&id)?;
        let services = state.services()?;
        let status = recording::status(&state);
        if status.phase != Phase::Idle && status.recording_id.as_deref() == Some(id.as_str()) {
            return Err(invalid_state("the recording is still running"));
        }
        if let Err(err) = services.uploads.cancel(&id) {
            tracing::debug!(error = %err, "no upload to cancel before deleting");
        }
        services.history.delete(&id)?;
        state.reactor.forget(&id);
        state.events.emit(AppEvent::RecordingsChanged);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn open_recordings_folder(app: AppHandle, state: State<'_, Shared>, id: Option<String>) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        let dir: PathBuf = match id {
            Some(id) => {
                validate_id(&id)?;
                state.services()?.history.recording_dir(&id)?.ok_or_else(|| not_found("recording folder not found"))?
            }
            None => {
                let dir = PathBuf::from(state.settings.get().recordings_dir);
                std::fs::create_dir_all(&dir).map_err(|e| crate::error::io("the recordings folder could not be created", &e))?;
                dir
            }
        };
        app.opener().open_path(dir.to_string_lossy().into_owned(), None::<&str>).map_err(|_| internal("the folder could not be opened"))
    })
    .await
}

#[tauri::command]
pub async fn get_settings(state: State<'_, Shared>) -> Result<Settings, IpcError> {
    Ok(state.settings.get())
}

#[tauri::command]
pub async fn update_settings(app: AppHandle, state: State<'_, Shared>, patch: SettingsPatch) -> Result<Settings, IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::update_settings(&app, &state, &patch)).await
}

#[tauri::command]
pub async fn get_account(state: State<'_, Shared>, refresh: bool) -> Result<Account, IpcError> {
    let state = state.inner().clone();
    blocking(move || Ok(if refresh { account::refresh(&state) } else { account::snapshot(&state) })).await
}

#[tauri::command]
pub async fn login(app: AppHandle, state: State<'_, Shared>) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::begin_login(&app, &state)).await
}

#[tauri::command]
pub async fn logout(state: State<'_, Shared>) -> Result<Account, IpcError> {
    let state = state.inner().clone();
    blocking(move || sign_out(&state)).await
}

/// Sign out: every upload still waiting is parked (nothing more is sent for it, decision D47) before the stored
/// sign-in is removed and again after it, with no upload starting in between (D69); an upload in flight stops with
/// the sign-out message once the removal moves the account generation.
pub fn sign_out(state: &AppState) -> Result<Account, IpcError> {
    state.auth.cancel();
    let mut cleared = Ok(());
    let mut remove = || cleared = state.tokens.clear();
    match state.services() {
        Ok(services) => services.uploads.account_change(crate::services::SIGNED_OUT_MESSAGE, &mut remove),
        Err(_) => remove(),
    }
    cleared.map_err(|e| storage(e.to_string()))?;
    account::clear(state);
    let snapshot = account::snapshot(state);
    state.events.emit(AppEvent::Account(snapshot.clone()));
    tracing::info!("signed out");
    Ok(snapshot)
}

#[tauri::command]
pub async fn copy_consent_notice(app: AppHandle, state: State<'_, Shared>, text: String) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > MAX_NOTICE_CHARS {
            return Err(invalid_argument("the notice text must have 1 to 2000 characters"));
        }
        app.clipboard().write_text(text.to_string()).map_err(|_| internal("the clipboard could not be written"))?;
        if let Ok(services) = state.services() {
            let status = recording::status(&state);
            if let (Some(id), true) = (status.recording_id, status.phase != Phase::Idle) {
                if let Err(err) = services.history.mark_notice_copied(&id) {
                    tracing::warn!(error = %err, "notice copy could not be recorded on the recording");
                }
            }
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn run_self_test(state: State<'_, Shared>, kind: SelfTestKind, device_id: Option<String>) -> Result<SelfTestResult, IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::run_self_test(&state, kind, device_id)).await
}

#[tauri::command]
pub async fn show_main_window(app: AppHandle, state: State<'_, Shared>, view: Option<View>) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || main_window::show(&app, &state, view)).await
}

#[tauri::command]
pub async fn hide_main_window(app: AppHandle) -> Result<(), IpcError> {
    blocking(move || main_window::hide(&app)).await
}

#[tauri::command]
pub async fn open_link(app: AppHandle, target: LinkTarget) -> Result<(), IpcError> {
    let url = links::url_for(&target)?;
    blocking(move || app.opener().open_url(url, None::<&str>).map_err(|_| internal("the browser could not be opened"))).await
}

#[tauri::command]
pub async fn export_diagnostics(state: State<'_, Shared>) -> Result<DiagnosticsResult, IpcError> {
    let state = state.inner().clone();
    blocking(move || diagnostics::export(&state)).await
}

#[tauri::command]
pub async fn quit_app(app: AppHandle, state: State<'_, Shared>) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        shell::quit(&app, &state);
        Ok(())
    })
    .await
}

/// The invoke handler with every command.
pub fn handler() -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        get_app_info,
        get_capabilities,
        get_status,
        list_sources,
        list_microphones,
        start_recording,
        pause_recording,
        resume_recording,
        stop_recording,
        switch_source,
        add_bookmark,
        set_mic_muted,
        list_recordings,
        rename_recording,
        upload_recording,
        cancel_upload,
        export_recording,
        delete_local_recording,
        open_recordings_folder,
        get_settings,
        update_settings,
        get_account,
        login,
        logout,
        copy_consent_notice,
        run_self_test,
        show_main_window,
        hide_main_window,
        open_link,
        export_diagnostics,
        quit_app
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Harness;

    #[test]
    fn sign_out_parks_the_waiting_uploads_and_removes_the_sign_in() {
        let harness = Harness::with_engine();
        harness.state.tokens.save_refresh_token("refresh-value").expect("signed in");
        let before = harness.state.tokens.generation();
        assert!(sign_out(&harness.state).is_ok());
        assert!(!harness.state.tokens.is_signed_in());
        assert_ne!(harness.state.tokens.generation(), before, "the uploader sees the account change");
        // Parked before the removal and again after it (the fake runs the removal in between, D69).
        let calls = harness.calls();
        let first = calls.iter().position(|c| *c == format!("park_all {}", crate::services::SIGNED_OUT_MESSAGE));
        let again = calls.iter().position(|c| *c == format!("park_all again {}", crate::services::SIGNED_OUT_MESSAGE));
        assert!(first.is_some() && again > first, "calls: {calls:?}");
    }

    #[test]
    fn sign_out_works_without_the_engine() {
        let harness = Harness::without_engine();
        harness.state.tokens.save_refresh_token("refresh-value").expect("signed in");
        assert!(sign_out(&harness.state).is_ok());
        assert!(!harness.state.tokens.is_signed_in());
        assert!(harness.calls().iter().all(|c| !c.starts_with("park_all")), "calls: {:?}", harness.calls());
    }
}

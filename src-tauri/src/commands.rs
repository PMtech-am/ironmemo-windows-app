//! The 31 IPC commands of `audio_pipeline::ipc::COMMANDS`, parameter names equal to `COMMAND_ARGS`.
//!
//! Every command is `async` and moves its work to a blocking worker: synchronous Tauri commands run on the
//! main thread, where engine calls would freeze the window and window creation deadlocks on Windows.
//! Engine-backed commands answer `Unsupported: audio engine not linked in this build` when the build has no
//! engine (feature `integrated` off).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use audio_pipeline::ipc::{
    Account, AppEvent, AppInfo, AppSource, Bookmark, DiagnosticsResult, ExportRequest, ExportResult, IpcError, LinkTarget, LoginMethod,
    LoginState, MicrophoneInfo, Phase, PlatformCapabilities, RecorderStatus, RecordingInfo, RecordingState, SelfTestKind, SelfTestResult,
    Settings, SettingsPatch, SourceSpec, StartRequest, View,
};
use tauri::{AppHandle, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;

use crate::auth::signin;
use crate::error::{auth_required, internal, invalid_argument, invalid_state, not_found, storage};
use crate::recording::{self, validate_id};
use crate::settings::FolderSource;
use crate::state::AppState;
use crate::{account, diagnostics, links, main_window, settings, shell};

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
        state.credits.start(state.clone(), &info.id, low);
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
    blocking(move || upload(&state, &id)).await
}

/// `upload_recording` ("Upload", "Retry", "Retry now"): queue the recording for the IronMemo backend. A recording that
/// is already `queued` waits for its backoff (up to 5 minutes) or the server's Retry-After (up to an hour), so it is
/// queued again, which makes it due now and keeps its resume state (D104); one `uploading` only wakes the worker.
pub(crate) fn upload(state: &AppState, id: &str) -> Result<RecordingInfo, IpcError> {
    validate_id(id)?;
    let services = state.services()?;
    if !state.tokens.is_signed_in() {
        return Err(auth_required("sign in to upload recordings"));
    }
    let info = recording_or_not_found(state, id)?;
    match info.state {
        RecordingState::Recording | RecordingState::Paused => Err(invalid_state("the recording is still running")),
        RecordingState::Uploaded => Ok(info),
        RecordingState::Uploading => {
            services.uploads.kick();
            Ok(info)
        }
        RecordingState::Queued | RecordingState::SavedLocal | RecordingState::Failed | RecordingState::Interrupted => {
            services.uploads.enqueue(id)?;
            recording_or_not_found(state, id)
        }
    }
}

/// The tray's "Retry" (Offline): every `queued` recording is queued again, so it is due now (D104); the worker is woken
/// either way. Signed out, nothing can go out and the worker is only woken. Returns how many were queued again.
pub(crate) fn retry_queued_uploads(state: &AppState) -> Result<usize, IpcError> {
    let services = state.services()?;
    let mut queued = 0;
    if state.tokens.is_signed_in() {
        for info in services.history.list()?.into_iter().filter(|r| r.state == RecordingState::Queued) {
            match services.uploads.enqueue(&info.id) {
                Ok(()) => queued += 1,
                Err(err) => tracing::warn!(error = %err, "a waiting upload could not be retried"),
            }
        }
    }
    if queued == 0 {
        services.uploads.kick();
    }
    Ok(queued)
}

#[tauri::command]
pub async fn cancel_upload(state: State<'_, Shared>, id: String) -> Result<RecordingInfo, IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        validate_id(&id)?;
        // Explicit user Cancel only. delete_local_recording still calls cancel and does not abort on the server.
        state.services()?.uploads.cancel_explicit(&id)?;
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
        let dir = crate::paths::exports_dir(Path::new(&state.settings.snapshot().recordings_dir));
        Ok(services.exporter.export(&request.recording_id, request.format, &dir)?)
    })
    .await
}

#[tauri::command]
pub async fn delete_local_recording(state: State<'_, Shared>, id: String) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || delete_recording(&state, &id)).await
}

/// `delete_local_recording`: refused for the recording being written (judged after the engine call in progress). An
/// upload of it is cancelled first: an attempt in flight stops (D90), and the uploader's "Upload cancelled." event
/// ends the "Uploading" of the window and the tray even though the row is gone by then.
pub(crate) fn delete_recording(state: &AppState, id: &str) -> Result<(), IpcError> {
    validate_id(id)?;
    let services = state.services()?;
    let status = recording::settled_status(state);
    if status.phase != Phase::Idle && status.recording_id.as_deref() == Some(id) {
        return Err(invalid_state("the recording is still running"));
    }
    if let Err(err) = services.uploads.cancel(id) {
        tracing::debug!(error = %err, "no upload to cancel before deleting");
    }
    services.history.delete(id)?;
    state.reactor.forget(id);
    state.events.emit(AppEvent::RecordingsChanged);
    Ok(())
}

/// What `open_recordings_folder` hands to the shell (H9): an existing plain folder only. Never a file (the shell
/// would run it), a symbolic link or junction (it could lead anywhere), or a `\\?\` or device path; and always with
/// a trailing separator, so a file swapped in for the folder after this check names nothing the shell could run.
/// Residual race: whoever controls the parent folder (the file server, for a share) can still replace the folder by
/// another folder or a junction between this check and Explorer opening it; Explorer then shows that folder, and
/// nothing is executed.
fn openable_folder(dir: &Path) -> Result<String, IpcError> {
    let text = dir.to_string_lossy();
    settings::check_folder_path(&text, FolderSource::Stored).map_err(|_| invalid_argument("the folder path is not accepted"))?;
    let meta = std::fs::symlink_metadata(dir).map_err(|_| not_found("the folder does not exist"))?;
    if !meta.file_type().is_dir() {
        return Err(invalid_argument("only a plain folder can be opened"));
    }
    let mut target = text.into_owned();
    if !target.ends_with(['\\', '/']) {
        target.push('\\');
    }
    Ok(target)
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
                let dir = PathBuf::from(state.settings.snapshot().recordings_dir);
                crate::folder_acl::create_private_dir_all(&dir)
                    .map_err(|e| crate::error::io("the recordings folder could not be created", &e))?;
                dir
            }
        };
        let target = openable_folder(&dir)?;
        app.opener().open_path(target, None::<&str>).map_err(|_| internal("the folder could not be opened"))
    })
    .await
}

#[tauri::command]
pub async fn get_settings(state: State<'_, Shared>) -> Result<Settings, IpcError> {
    // Reading the settings reads the recordings folder's permissions (recordingsDirShared): file system work, so it
    // runs off the async runtime like the other commands that touch the disk.
    let state = state.inner().clone();
    blocking(move || Ok(state.settings.get())).await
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
pub async fn start_login(app: AppHandle, state: State<'_, Shared>, method: LoginMethod) -> Result<LoginState, IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::start_login(&app, &state, method)).await
}

#[tauri::command]
pub async fn request_login_code(state: State<'_, Shared>, email: String) -> Result<LoginState, IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::request_login_code(&state, &email)).await
}

#[tauri::command]
pub async fn submit_login_code(app: AppHandle, state: State<'_, Shared>, code: String) -> Result<LoginState, IpcError> {
    let state = state.inner().clone();
    blocking(move || shell::submit_login_code(&app, &state, &code)).await
}

#[tauri::command]
pub async fn cancel_login(state: State<'_, Shared>) -> Result<(), IpcError> {
    let state = state.inner().clone();
    blocking(move || {
        shell::cancel_login(&state);
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn logout(state: State<'_, Shared>) -> Result<Account, IpcError> {
    let state = state.inner().clone();
    blocking(move || sign_out(&state)).await
}

/// Sign out: a sign-in in progress is cancelled; every upload still waiting is parked (nothing more is sent for it,
/// decision D47) before the stored sign-in is removed and again after it, with no upload starting in between (D69); an
/// upload in flight stops with the sign-out message once the removal moves the account generation. A stapel sign-in is
/// also ended at the server, in the background and best effort, even when the local removal failed (docs/14-sign-in.md).
pub fn sign_out(state: &AppState) -> Result<Account, IpcError> {
    signin::cancel(state);
    let credential = state.tokens.current_credential();
    let mut cleared = Ok(());
    let mut remove = || cleared = state.tokens.clear();
    match state.services() {
        Ok(services) => services.uploads.account_change(crate::services::SIGNED_OUT_MESSAGE, &mut remove),
        Err(_) => remove(),
    }
    signin::server_logout(state, credential);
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
    let failure = if links::is_settings_page(url) { "Windows Settings could not be opened" } else { "the browser could not be opened" };
    blocking(move || app.opener().open_url(url, None::<&str>).map_err(|_| internal(failure))).await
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
        start_login,
        request_login_code,
        submit_login_code,
        cancel_login,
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
    use crate::test_support::{recording, Harness, TestDir};

    fn stored(harness: &Harness, id: &str, state: RecordingState) {
        let mut info = recording(id);
        info.state = state;
        harness.insert_recording(info);
    }

    #[test]
    fn upload_queues_a_waiting_recording_again_and_only_wakes_a_running_one() {
        let harness = Harness::with_engine();
        harness.state.tokens.save_refresh_token("refresh-value").unwrap();
        stored(&harness, "queued", RecordingState::Queued);
        stored(&harness, "uploading", RecordingState::Uploading);
        stored(&harness, "uploaded", RecordingState::Uploaded);
        assert_eq!(upload(&harness.state, "queued").unwrap().state, RecordingState::Queued);
        assert_eq!(upload(&harness.state, "uploading").unwrap().state, RecordingState::Uploading);
        assert_eq!(upload(&harness.state, "uploaded").unwrap().state, RecordingState::Uploaded);
        assert_eq!(harness.calls(), vec!["enqueue queued", "kick"], "a queued recording becomes due now (D104)");
    }

    #[test]
    fn the_tray_retry_makes_every_waiting_upload_due_now() {
        let harness = Harness::with_engine();
        stored(&harness, "queued-a", RecordingState::Queued);
        stored(&harness, "failed-b", RecordingState::Failed);
        stored(&harness, "queued-c", RecordingState::Queued);
        stored(&harness, "saved-d", RecordingState::SavedLocal);
        assert_eq!(retry_queued_uploads(&harness.state).unwrap(), 0, "signed out nothing can go out");
        assert_eq!(harness.calls(), vec!["kick"]);
        harness.state.tokens.save_refresh_token("refresh-value").unwrap();
        assert_eq!(retry_queued_uploads(&harness.state).unwrap(), 2);
        assert_eq!(harness.calls()[1..], ["enqueue queued-a", "enqueue queued-c"], "only the waiting ones, each made due now");
    }

    #[test]
    fn only_an_existing_plain_folder_is_opened() {
        let dir = TestDir::new("open-folder");
        let folder = std::path::absolute(dir.path().join("Recordings")).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let target = openable_folder(&folder).expect("a plain folder opens");
        assert_eq!(target, format!("{}\\", folder.display()), "with a trailing separator");
        assert!(std::fs::metadata(&target).unwrap().is_dir());

        let file = folder.join("payload.exe");
        std::fs::write(&file, b"MZ").unwrap();
        assert_eq!(openable_folder(&file).unwrap_err().code, audio_pipeline::ipc::IpcErrorCode::InvalidArgument, "never a file");
        // The trailing separator is what keeps a swapped-in file from being opened: Windows refuses `file\`.
        assert!(std::fs::metadata(format!("{}\\", file.display())).is_err());
        assert_eq!(openable_folder(&folder.join("missing")).unwrap_err().code, audio_pipeline::ipc::IpcErrorCode::NotFound);
        assert!(openable_folder(Path::new(r"\\?\C:\Windows")).is_err(), "no verbatim paths");
        assert!(openable_folder(Path::new(r"\\.\pipe\x")).is_err(), "no device paths");

        #[cfg(windows)]
        {
            // A junction (no privilege needed, unlike a symbolic link) is not a plain folder.
            let junction = folder.join("junction");
            let made =
                std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junction).arg(&folder).output().expect("cmd runs");
            assert!(made.status.success(), "mklink /J failed: {}", String::from_utf8_lossy(&made.stderr));
            assert!(junction.is_dir(), "the junction leads to a folder");
            assert_eq!(openable_folder(&junction).unwrap_err().code, audio_pipeline::ipc::IpcErrorCode::InvalidArgument);
            std::fs::remove_dir(&junction).unwrap();
        }
    }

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
    fn sign_out_sends_the_server_logout_in_the_background() {
        use crate::auth::login::SignInServices;
        use crate::auth::stapel::QrPoll;
        use crate::auth::testing::FakeApi;
        use crate::auth::TokenKind;
        use crate::test_support::wait_until;
        use audio_pipeline::ipc::LoginPhase;
        use std::time::{Duration, Instant};

        let api = Arc::new(FakeApi::new());
        let harness = Harness::with_engine();
        harness.state.auth.configure(SignInServices { stapel: Some(api.clone()), oauth: None });
        let gate = api.hold("logout");

        // A stapel sign-in: removed here at once, ended at the server in the background.
        harness.state.tokens.save_credential(TokenKind::Stapel, "stapel-refresh").unwrap();
        let started = Instant::now();
        let account = sign_out(&harness.state).expect("signed out");
        assert!(started.elapsed() < Duration::from_secs(2), "the sign-out does not wait for the server");
        assert!(!account.signed_in && !harness.state.tokens.is_signed_in());
        assert!(gate.wait_entered(Duration::from_secs(5)), "the server logout was sent");
        assert_eq!(api.calls_of("logout"), vec!["logout stapel-refresh"], "with the refresh credential, as refresh_token");
        gate.open();
        let calls = harness.calls();
        assert!(calls.iter().any(|c| c.starts_with("park_all again")), "the uploads were parked as before: {calls:?}");

        // An OAuth sign-in has no server logout.
        harness.state.tokens.save_refresh_token("oauth-refresh").unwrap();
        sign_out(&harness.state).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(api.calls_of("logout").len(), 1);

        // A sign-in in progress is cancelled first, its browser confirmation withdrawn.
        api.on_generate(vec![Ok(("Qk7wXz2mNpR4sT6vY8aB1cD".into(), "device-cookie".into(), Duration::from_secs(300)))]);
        api.on_status(vec![Ok(QrPoll::Pending)]);
        let host: Arc<dyn signin::LoginHost> = Arc::new(crate::auth::testing::FakeHost::default());
        signin::start(&harness.state, &host, LoginMethod::Browser).unwrap();
        harness.state.tokens.save_credential(TokenKind::Stapel, "second-refresh").unwrap();
        sign_out(&harness.state).unwrap();
        let cancelled = harness.events().into_iter().any(|e| matches!(e, AppEvent::Login(s) if s.phase == LoginPhase::Cancelled));
        assert!(cancelled, "the window hears the sign-in in progress ended");
        assert!(wait_until(Duration::from_secs(5), || api.calls_of("qr_reject").len() == 1 && api.calls_of("logout").len() == 2));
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

//! Recorder operations shared by commands, tray menu and hotkeys.
//!
//! Consent is enforced here too, before anything else (California Penal Code 632 / 632.7 UX): a
//! `StartRequest` without `consent_confirmed` is refused with `ConsentRequired` even in a build without the
//! engine. Changed engine settings (folder, segment length, duration cap) apply at the next start by
//! rebuilding the idle recorder.

use std::path::Path;
use std::sync::TryLockError;

use audio_pipeline::ipc::{
    AppEvent, Bookmark, IpcError, IpcErrorCode, Phase, RecorderStatus, RecordingInfo, RecordingState, SourceKind, SourceSpec, StartRequest,
};

use crate::error::{invalid_argument, invalid_state};
use crate::services::engine_config;
use crate::state::{idle_status, AppState};
use crate::util::lock;

/// Longest title in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// Longest bookmark label in characters.
pub const MAX_LABEL_CHARS: usize = 200;
/// Longest recording id.
const MAX_ID_LEN: usize = 128;

/// `ConsentRequired` unless the user confirmed that every participant was informed and agreed.
pub fn check_consent(request: &StartRequest) -> Result<(), IpcError> {
    if request.consent_confirmed {
        Ok(())
    } else {
        Err(IpcError::new(IpcErrorCode::ConsentRequired, "confirm that all participants were informed and agreed to the recording"))
    }
}

/// Recording ids are UUIDs; accept letters, digits, `-` and `_` only.
pub fn validate_id(id: &str) -> Result<(), IpcError> {
    if !id.is_empty() && id.len() <= MAX_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        Ok(())
    } else {
        Err(invalid_argument("recording id is not valid"))
    }
}

/// Trimmed title of 1..=200 characters without control characters.
pub fn clean_title(title: &str) -> Result<String, IpcError> {
    let title = title.trim();
    let count = title.chars().count();
    if count == 0 || count > MAX_TITLE_CHARS || title.chars().any(char::is_control) {
        return Err(invalid_argument("title must have 1 to 200 characters"));
    }
    Ok(title.to_string())
}

/// Default title of a recording: the source label and the local date and time of the start
/// ("Zoom 2026-12-24 15:40"), as the start contract describes (the engine alone only knows UTC). The label
/// is shortened so the title stays within [`MAX_TITLE_CHARS`].
pub fn default_title(label: &str, (year, month, day, hour, minute): (u16, u16, u16, u16, u16)) -> String {
    let stamp = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}");
    let room = MAX_TITLE_CHARS - stamp.chars().count() - 1;
    let label: String = label.trim().chars().take(room).collect();
    format!("{} {stamp}", label.trim_end())
}

#[cfg(windows)]
fn local_default_title(source: &SourceSpec) -> Option<String> {
    Some(default_title(source.label(), capture_win::os::local_now()))
}

#[cfg(not(windows))]
fn local_default_title(_source: &SourceSpec) -> Option<String> {
    None
}

/// Trimmed bookmark label; empty becomes `None`.
pub fn clean_label(label: Option<String>) -> Result<Option<String>, IpcError> {
    let Some(label) = label else {
        return Ok(None);
    };
    let label = label.trim();
    if label.is_empty() {
        return Ok(None);
    }
    if label.chars().count() > MAX_LABEL_CHARS || label.chars().any(char::is_control) {
        return Err(invalid_argument("bookmark label must have at most 200 characters"));
    }
    Ok(Some(label.to_string()))
}

/// The bidirectional formatting characters (Unicode `Bidi_Control`): ALM, LRM, RLM, the embeddings and overrides
/// U+202A-U+202E and the isolates U+2066-U+2069. They reorder the text around them, so a label carrying them could
/// disguise itself in the default title, the history and the logs.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A character no source label may carry (S10 / D95): control characters (CR, LF, tab, ...), the Unicode line and
/// paragraph separators, and the bidi controls. The label of an application comes from its executable's version
/// resource, which any installed program chooses itself.
fn breaks_a_label(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || is_bidi_control(c)
}

fn validate_remote_source(source: &SourceSpec) -> Result<(), IpcError> {
    if source.kind() == SourceKind::Microphone {
        return Err(invalid_argument("the remote side must be an application or the system output"));
    }
    // The engine keeps the label as sent, so the characters are checked before trimming: `trim` would hide a
    // trailing CR, LF, NEL or line separator.
    let label = source.label();
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_TITLE_CHARS || label.chars().any(breaks_a_label) {
        return Err(invalid_argument("source label is not valid"));
    }
    Ok(())
}

/// Why a start is refused once quit has begun (D90).
pub const QUITTING: &str = "IronMemo Recorder is quitting; a new recording cannot start";

/// Current status, without waiting (D118). The window polls it, and the tray, the hotkeys and the credits check read
/// it, while a stop may hold the recorder for up to 20 s when the disk does not answer: a busy recorder is answered
/// with the status pushed last (the engine emits every change). The upload warnings the shell keeps are added, so a
/// window that opens after the uploader raised them still shows them (D91). Idle when the engine is not linked.
pub fn status(state: &AppState) -> RecorderStatus {
    let idle = || idle_status(state.settings.snapshot().max_duration_minutes);
    let status = match state.services() {
        Ok(services) => match services.recorder.try_lock() {
            Ok(recorder) => recorder.status(),
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().status(),
            Err(TryLockError::WouldBlock) => state.memory.last_status().unwrap_or_else(idle),
        },
        Err(_) => idle(),
    };
    state.memory.with_upload_warnings(status)
}

/// The status once the recorder is free: waits for the engine call in progress (a start, a stop waiting for the disk).
/// For decisions that must not act on a status from before that call: quit and the end of the Windows session seal a
/// running recording, a self-test needs the devices to itself, the recording being written is not deleted.
pub fn settled_status(state: &AppState) -> RecorderStatus {
    match state.services() {
        Ok(services) => lock(&services.recorder).status(),
        Err(_) => idle_status(state.settings.snapshot().max_duration_minutes),
    }
}

/// Start a recording. The microphone role is the saved one, whatever the request says (revision 2, question 20), and
/// a missing recordings folder is created owner-only ([`crate::folder_acl::create_private_dir_all`], question 33)
/// before the engine writes into it.
pub fn start(state: &AppState, request: &StartRequest) -> Result<RecordingInfo, IpcError> {
    check_consent(request)?;
    let services = state.services()?;
    validate_remote_source(&request.source)?;
    let mut request = request.clone();
    request.title = match request.title.as_deref().map(str::trim) {
        None | Some("") => local_default_title(&request.source),
        Some(title) => Some(clean_title(title)?),
    };
    let settings = state.settings.snapshot();
    // Revision 2, question 20: without a microphone id the engine opens the Windows default the person chose.
    request.microphone_role = settings.default_microphone_role;
    let mut recorder = lock(&services.recorder);
    // D90: quit sets the flag before it reads the phase under this lock, so a start either sees the flag here or has
    // started before quit looks, and quit seals it.
    if state.is_quitting() {
        return Err(invalid_state(QUITTING));
    }
    if recorder.status().phase != Phase::Idle {
        return Err(invalid_state("a recording is already in progress"));
    }
    let desired = engine_config(&state.paths, &settings);
    {
        let mut built_with = lock(&services.recorder_config);
        if *built_with != desired {
            *recorder = services.factory.build(desired.clone())?;
            *built_with = desired;
        }
    }
    crate::folder_acl::create_private_dir_all(Path::new(&settings.recordings_dir))
        .map_err(|e| crate::error::io("the recordings folder could not be created", &e))?;
    let generation = state.tokens.generation();
    let info = recorder.start(&request)?;
    let status = recorder.status();
    drop(recorder);
    *lock(&state.auto_upload) = Some((info.id.clone(), generation));
    // The engine reports its own status too; this snapshot reaches the windows and the tray at once.
    state.events.emit(AppEvent::Status(status));
    Ok(info)
}

fn with_recorder<T>(
    state: &AppState,
    op: impl FnOnce(&mut dyn audio_pipeline::Recorder) -> audio_pipeline::Result<T>,
) -> Result<(T, RecorderStatus), IpcError> {
    let services = state.services()?;
    let mut recorder = lock(&services.recorder);
    let value = op(&mut **recorder)?;
    let status = recorder.status();
    drop(recorder);
    state.events.emit(AppEvent::Status(status.clone()));
    Ok((value, status))
}

/// Pause.
pub fn pause(state: &AppState) -> Result<RecorderStatus, IpcError> {
    with_recorder(state, |r| r.pause()).map(|(_, s)| s)
}

/// Resume.
pub fn resume(state: &AppState) -> Result<RecorderStatus, IpcError> {
    with_recorder(state, |r| r.resume()).map(|(_, s)| s)
}

/// Pause or resume, whichever applies (tray and hotkey). Decided under the recorder lock from the recorder's own phase:
/// [`status`] may answer with the status pushed last (D118).
pub fn toggle_pause(state: &AppState) -> Result<RecorderStatus, IpcError> {
    let services = state.services()?;
    let mut recorder = lock(&services.recorder);
    match recorder.status().phase {
        Phase::Recording => recorder.pause()?,
        Phase::Paused => recorder.resume()?,
        _ => return Err(invalid_state("nothing is being recorded")),
    }
    let status = recorder.status();
    drop(recorder);
    state.events.emit(AppEvent::Status(status.clone()));
    Ok(status)
}

/// Mute or unmute the microphone channel.
pub fn set_mic_muted(state: &AppState, muted: bool) -> Result<RecorderStatus, IpcError> {
    with_recorder(state, |r| r.set_mic_muted(muted)).map(|(_, s)| s)
}

/// Replace the remote source while recording.
pub fn switch_source(state: &AppState, source: &SourceSpec) -> Result<RecorderStatus, IpcError> {
    validate_remote_source(source)?;
    with_recorder(state, |r| r.switch_source(source)).map(|(s, _)| s)
}

/// Bookmark at the current position.
pub fn bookmark(state: &AppState, label: Option<String>) -> Result<Bookmark, IpcError> {
    let label = clean_label(label)?;
    with_recorder(state, |r| r.add_bookmark(label)).map(|(b, _)| b)
}

/// Stop and seal; queues the upload when "upload automatically after Stop" is on and the user is signed in.
pub fn stop(state: &AppState) -> Result<RecordingInfo, IpcError> {
    let (info, _) = with_recorder(state, |r| r.stop())?;
    state.credits.stop();
    Ok(queue_auto_upload(state, &info.id).unwrap_or(info))
}

/// "Upload automatically after Stop": queue a recording that just ended, whoever ended it (Stop in the UI, tray,
/// hotkey or indicator, quit, or the engine itself at the duration cap or on low disk). Only a recording still
/// `savedLocal` is queued, under a lock, so `stop` and the end-of-recording watcher of the tray thread can both
/// ask without queueing twice. A recording during which someone signed in or out is not queued (D75): it stays
/// `savedLocal` until the person presses Upload, like the uploads a sign-in parks (D47). Returns the queued recording.
pub fn queue_auto_upload(state: &AppState, id: &str) -> Option<RecordingInfo> {
    let settings = state.settings.snapshot();
    if !settings.auto_upload_after_stop || settings.local_mode || !state.tokens.is_signed_in() {
        return None;
    }
    let services = state.services().ok()?;
    // Held to the end of the call: `stop` and the end-of-recording watcher must not both queue the recording.
    let started = lock(&state.auto_upload);
    if started.as_ref().is_some_and(|(started_id, generation)| started_id == id && *generation != state.tokens.generation()) {
        tracing::info!(recording = %id, "the sign-in changed during the recording; it is not uploaded automatically");
        return None;
    }
    match services.history.get(id) {
        Ok(Some(info)) if info.state == RecordingState::SavedLocal => {}
        Ok(_) => return None,
        Err(err) => {
            tracing::warn!(error = %err, "the finished recording could not be read for the automatic upload");
            return None;
        }
    }
    match services.uploads.enqueue(id) {
        Ok(()) => services.history.get(id).ok().flatten(),
        Err(err) => {
            tracing::warn!(error = %err, "automatic upload could not be queued");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::http::TokenGrant;
    use crate::test_support::{start_request, Harness};
    use audio_pipeline::ipc::{MicrophoneRole, Warning, WarningCode};
    use std::time::{Duration, Instant};

    #[test]
    fn start_uses_the_saved_microphone_role() {
        // Revision 2, question 20: the window may send either role; the engine gets the saved one.
        let harness = Harness::with_engine();
        for saved in [MicrophoneRole::Console, MicrophoneRole::Communications] {
            harness.state.settings.update(|s| s.default_microphone_role = saved).unwrap();
            for sent in [MicrophoneRole::Console, MicrophoneRole::Communications] {
                let mut request = start_request();
                request.microphone_role = sent;
                start(&harness.state, &request).unwrap();
                let seen = harness.last_start_request().expect("the engine was asked to start");
                assert_eq!(seen.microphone_role, saved, "saved {saved:?}, sent {sent:?}");
                // The rest reaches the engine as sent (only the empty title gets its default).
                assert_eq!(
                    (seen.source, seen.microphone_id, seen.record_microphone, seen.consent_confirmed, seen.notice_copied),
                    (request.source, request.microphone_id, request.record_microphone, request.consent_confirmed, request.notice_copied)
                );
                stop(&harness.state).unwrap();
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_start_creates_the_missing_recordings_folder_owner_only() {
        let harness = Harness::with_engine();
        let folder = std::path::PathBuf::from(harness.state.settings.snapshot().recordings_dir);
        assert!(!folder.exists());
        start(&harness.state, &start_request()).unwrap();
        let (control, dacl) = crate::folder_acl::security_of(&folder).unwrap();
        assert_ne!(control & crate::folder_acl::SE_DACL_PROTECTED, 0, "nothing is inherited from the parent");
        assert_eq!(dacl.map(|entries| entries.len()), Some(3), "the user, SYSTEM and Administrators");
        assert!(!harness.state.settings.get().recordings_dir_shared);
    }

    #[test]
    fn a_start_after_quit_began_is_refused() {
        let harness = Harness::with_engine();
        harness.state.quitting.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = start(&harness.state, &start_request()).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::InvalidState);
        assert_eq!(err.message, QUITTING);
        assert!(harness.calls().iter().all(|c| !c.starts_with("start")), "the engine was not asked to start");
        assert_eq!(status(&harness.state).phase, Phase::Idle);
    }

    #[test]
    fn the_status_answers_while_a_stop_waits_for_the_engine() {
        let harness = Harness::with_engine();
        let info = start(&harness.state, &start_request()).unwrap();
        let gate = harness.hold_stop();
        std::thread::scope(|scope| {
            let stopping = scope.spawn(|| stop(&harness.state));
            assert!(gate.wait_entered(Duration::from_secs(5)), "the stop reached the engine");
            let asked = Instant::now();
            let seen = status(&harness.state);
            let waited = asked.elapsed();
            gate.open();
            let stopped = stopping.join().expect("stop thread").expect("stopped");
            assert!(waited < Duration::from_secs(1), "the status waited {waited:?} for the stop");
            assert_eq!(seen.phase, Phase::Recording, "the status pushed last answers");
            assert_eq!(seen.recording_id.as_deref(), Some(info.id.as_str()));
            assert_eq!(stopped.id, info.id);
        });
        assert_eq!(status(&harness.state).phase, Phase::Idle, "the recorder answers itself once the stop is done");
        assert_eq!(settled_status(&harness.state).phase, Phase::Idle);
    }

    #[test]
    fn pause_toggles_by_the_recorders_own_phase_not_a_status_pushed_earlier() {
        // D118: the tray's and the hotkey's Pause decide under the recorder lock. While an engine call holds the
        // recorder, the status pushed last can be out of date (here the recording was paused without a status event).
        let harness = Harness::with_engine();
        start(&harness.state, &start_request()).unwrap();
        let services = harness.state.services().unwrap();
        std::thread::scope(|scope| {
            let mut recorder = lock(&services.recorder);
            recorder.pause().expect("paused by another caller");
            let toggled = scope.spawn(|| toggle_pause(&harness.state));
            // Long enough for the toggle to reach the recorder (a status read before the lock would see "recording").
            std::thread::sleep(Duration::from_millis(200));
            drop(recorder);
            let phase = toggled.join().expect("toggle thread").expect("toggled").phase;
            assert_eq!(phase, Phase::Recording, "a paused recorder resumes");
        });
    }

    #[test]
    fn upload_warnings_raised_earlier_reach_a_window_that_reads_the_status_later() {
        let harness = Harness::with_engine();
        let warning = |code: WarningCode, active: bool| AppEvent::Warning(Warning { code, message: format!("{code:?}"), at_ms: 0, active });
        let active = |s: &RecorderStatus| s.warnings.iter().filter(|w| w.active).map(|w| w.code).collect::<Vec<_>>();
        // The uploader raises its warnings once, here before any window listens (a parked upload found at start-up).
        harness.state.events.emit(warning(WarningCode::UploadFailed, true));
        harness.state.events.emit(warning(WarningCode::Offline, true));
        assert_eq!(active(&status(&harness.state)), vec![WarningCode::UploadFailed, WarningCode::Offline]);

        start(&harness.state, &start_request()).unwrap();
        assert!(active(&status(&harness.state)).contains(&WarningCode::UploadFailed), "also next to a recording");
        harness.state.events.emit(warning(WarningCode::Offline, false));
        assert_eq!(active(&status(&harness.state)), vec![WarningCode::UploadFailed], "a cleared warning is gone");
    }

    #[test]
    fn start_requires_consent() {
        let mut request = start_request();
        request.consent_confirmed = false;

        let without_engine = Harness::without_engine();
        let err = start(&without_engine.state, &request).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::ConsentRequired, "consent is checked before anything else");

        let harness = Harness::with_engine();
        let err = start(&harness.state, &request).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::ConsentRequired);
        assert!(harness.calls().iter().all(|c| !c.starts_with("start")), "the engine was not asked to start");
        assert_eq!(status(&harness.state).phase, Phase::Idle);

        request.consent_confirmed = true;
        let err = start(&without_engine.state, &request).unwrap_err();
        assert_eq!(err.code, IpcErrorCode::Unsupported);
        assert_eq!(err.message, crate::error::ENGINE_NOT_LINKED);

        let info = start(&harness.state, &request).unwrap();
        assert!(info.consent_confirmed);
        assert_eq!(status(&harness.state).phase, Phase::Recording);
        assert!(harness.calls().contains(&"start".to_string()));
    }

    #[test]
    fn start_validates_the_request_and_the_phase() {
        let harness = Harness::with_engine();
        let mut mic_as_remote = start_request();
        mic_as_remote.source = SourceSpec::Microphone {
            device_id: None,
            label: "Mic".into(),
            default_role: audio_pipeline::ipc::MicrophoneRole::Communications,
        };
        assert_eq!(start(&harness.state, &mic_as_remote).unwrap_err().code, IpcErrorCode::InvalidArgument);

        let mut long_title = start_request();
        long_title.title = Some("t".repeat(201));
        assert_eq!(start(&harness.state, &long_title).unwrap_err().code, IpcErrorCode::InvalidArgument);

        start(&harness.state, &start_request()).unwrap();
        assert_eq!(start(&harness.state, &start_request()).unwrap_err().code, IpcErrorCode::InvalidState);
        assert_eq!(toggle_pause(&harness.state).unwrap().phase, Phase::Paused);
        assert_eq!(toggle_pause(&harness.state).unwrap().phase, Phase::Recording);
        assert_eq!(bookmark(&harness.state, Some("  budget ".into())).unwrap().label.as_deref(), Some("budget"));
        assert!(bookmark(&harness.state, Some("x".repeat(201))).is_err());
        let stopped = stop(&harness.state).unwrap();
        assert_eq!(stopped.state, RecordingState::SavedLocal);
        assert_eq!(status(&harness.state).phase, Phase::Idle);
        assert!(toggle_pause(&harness.state).is_err());
    }

    #[test]
    fn changed_engine_settings_rebuild_the_idle_recorder() {
        let harness = Harness::with_engine();
        start(&harness.state, &start_request()).unwrap();
        stop(&harness.state).unwrap();
        assert_eq!(harness.builds(), 0, "same settings: the recorder is reused");
        harness.state.settings.update(|s| s.segment_seconds = 45).unwrap();
        start(&harness.state, &start_request()).unwrap();
        assert_eq!(harness.builds(), 1);
        assert_eq!(lock(&harness.state.services().unwrap().recorder_config).segment_seconds, 45);
    }

    #[test]
    fn automatic_upload_needs_the_setting_and_a_sign_in() {
        let harness = Harness::with_engine();
        harness.state.settings.update(|s| s.auto_upload_after_stop = true).unwrap();
        start(&harness.state, &start_request()).unwrap();
        stop(&harness.state).unwrap();
        assert!(harness.calls().iter().all(|c| !c.starts_with("enqueue")), "signed out: nothing is uploaded");

        harness.state.tokens.save_refresh_token("refresh-value").unwrap();
        start(&harness.state, &start_request()).unwrap();
        let info = stop(&harness.state).unwrap();
        assert!(harness.calls().contains(&format!("enqueue {}", info.id)));
        assert_eq!(info.state, RecordingState::Queued);
        assert_eq!(queue_auto_upload(&harness.state, &info.id), None, "the watcher does not queue it again");
        assert_eq!(harness.calls().iter().filter(|c| c.starts_with("enqueue")).count(), 1);
    }

    #[test]
    fn a_recording_the_engine_ended_is_uploaded_automatically_once() {
        let harness = Harness::with_engine();
        harness.state.settings.update(|s| s.auto_upload_after_stop = true).unwrap();
        harness.state.tokens.save_refresh_token("refresh-value").unwrap();
        start(&harness.state, &start_request()).unwrap();
        // The engine stops by itself (duration cap, low disk): the shell's `stop` is not involved.
        let ended = lock(&harness.state.services().unwrap().recorder).stop().unwrap();
        let queued = queue_auto_upload(&harness.state, &ended.id).expect("queued");
        assert_eq!(queued.state, RecordingState::Queued);
        assert_eq!(queue_auto_upload(&harness.state, &ended.id), None);
        assert_eq!(harness.calls().iter().filter(|c| c.starts_with("enqueue")).count(), 1);

        harness.state.settings.update(|s| s.local_mode = true).unwrap();
        start(&harness.state, &start_request()).unwrap();
        let local = lock(&harness.state.services().unwrap().recorder).stop().unwrap();
        assert_eq!(queue_auto_upload(&harness.state, &local.id), None, "local mode never uploads");
    }

    #[test]
    fn a_recording_during_which_the_account_changed_is_not_uploaded_automatically() {
        let harness = Harness::with_engine();
        harness.state.settings.update(|s| s.auto_upload_after_stop = true).unwrap();
        harness.state.tokens.save_refresh_token("refresh-a").unwrap();
        start(&harness.state, &start_request()).unwrap();
        // Another account signs in while the recording runs (D75).
        let b =
            TokenGrant { access_token: "access-b".into(), refresh_token: Some("refresh-b".into()), expires_in: Duration::from_secs(300) };
        harness.state.tokens.store_grant(&b).unwrap();
        let info = stop(&harness.state).unwrap();
        assert_eq!(info.state, RecordingState::SavedLocal, "it waits for the person's Upload");
        assert!(harness.calls().iter().all(|c| !c.starts_with("enqueue")), "calls: {:?}", harness.calls());

        // The next recording, started under the new sign-in, goes out as before.
        start(&harness.state, &start_request()).unwrap();
        let next = stop(&harness.state).unwrap();
        assert_eq!(next.state, RecordingState::Queued);
        assert!(harness.calls().contains(&format!("enqueue {}", next.id)));
    }

    #[test]
    fn ids_titles_and_labels_are_validated() {
        assert!(validate_id("3f2b9c1e-0d4a-4c5e-9f00-1234567890ab").is_ok());
        for bad in ["", "../x", "a b", "a/b", &"x".repeat(129)] {
            assert!(validate_id(bad).is_err(), "{bad:?}");
        }
        assert_eq!(clean_title("  Weekly sync ").unwrap(), "Weekly sync");
        assert_eq!(default_title(" Zoom ", (2026, 12, 4, 9, 5)), "Zoom 2026-12-04 09:05");
        let long = default_title(&"x".repeat(MAX_TITLE_CHARS), (2026, 12, 24, 15, 40));
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
        assert!(clean_title(&long).is_ok() && long.ends_with(" 2026-12-24 15:40"));
        assert!(clean_title("   ").is_err());
        assert!(clean_title("line\nbreak").is_err());
        assert_eq!(clean_label(Some("   ".into())).unwrap(), None);
        assert_eq!(clean_label(None).unwrap(), None);
    }

    #[test]
    fn source_labels_carry_no_control_or_bidi_characters() {
        let output = |label: &str| SourceSpec::SystemOutput { device_id: None, label: label.into() };
        for good in ["Zoom", "Speakers (Realtek(R) Audio)", "  Microsoft Teams  ", "تطبيق الاجتماعات", "Встреча"] {
            assert!(validate_remote_source(&output(good)).is_ok(), "{good:?}");
        }
        for bad in [
            "Zoom\nInjected log line",
            "Zoom\r",
            "Zoom\tTab",
            "Zoom\u{7F}",
            "Zoom\u{85}",
            "Zoom\u{2028}",
            "Zoom\u{2029}",
            "Invoice\u{202E}exe.pdf",
            "\u{202A}Zoom",
            "\u{202D}Zoom",
            "Zoom\u{200E}",
            "Zoom\u{200F}",
            "Zoom\u{061C}",
            "\u{2066}Zoom\u{2069}",
            "\u{2068}Zoom",
        ] {
            assert_eq!(validate_remote_source(&output(bad)).unwrap_err().code, IpcErrorCode::InvalidArgument, "{bad:?}");
        }

        // The start command applies it before the engine is asked anything.
        let harness = Harness::with_engine();
        let mut spoofed = start_request();
        spoofed.source = SourceSpec::ProcessTree {
            root_pid: 1234,
            root_started_at_ms: None,
            exe_name: "Zoom.exe".into(),
            label: "Zoom\u{202E}gpj.exe".into(),
        };
        assert_eq!(start(&harness.state, &spoofed).unwrap_err().code, IpcErrorCode::InvalidArgument);
        assert!(harness.calls().iter().all(|c| !c.starts_with("start")), "the engine was not asked to start");
    }
}

//! Diagnostics bundle for support (PROTOCOL.md section 6): a zip in `<recordings dir>\exports` with the
//! redacted logs, settings without secrets, `AppInfo`, platform capabilities, devices with masked names and
//! the metadata of the 20 newest recordings without titles. No audio, no credentials, no OAuth values; the
//! user profile path is replaced by `%USERPROFILE%`.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use audio_pipeline::ipc::{
    AppInfo, DiagnosticsResult, IpcError, MicrophoneInfo, PlatformCapabilities, RecordingInfo, RecordingState, Settings,
    SourceKind,
};
use serde::Serialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::logging::redact;
use crate::state::AppState;
use crate::util::{file_stamp, now_ms};

/// Recordings listed in the bundle.
pub const MAX_RECORDINGS: usize = 20;
/// Log files included (newest first).
pub const MAX_LOG_FILES: usize = 5;
/// Tail of each log file included.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Everything that goes into a bundle.
pub struct BundleInput {
    /// Build information.
    pub app_info: AppInfo,
    /// Current settings.
    pub settings: Settings,
    /// Platform capabilities (None without the engine).
    pub capabilities: Option<PlatformCapabilities>,
    /// Microphones (None without the engine or on error).
    pub microphones: Option<Vec<MicrophoneInfo>>,
    /// Recordings newest first (None without the engine).
    pub recordings: Option<Vec<RecordingInfo>>,
    /// Why the engine is unavailable, if it is.
    pub engine_problem: Option<String>,
    /// Log files to include.
    pub log_files: Vec<PathBuf>,
    /// User profile folder to mask.
    pub profile_dir: Option<PathBuf>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MaskedMicrophone {
    name: String,
    is_default: bool,
    is_builtin: bool,
    is_bluetooth: bool,
    is_hands_free: bool,
    sample_rate: u32,
    channels: u16,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordingSummary {
    id: String,
    created_at_ms: i64,
    duration_ms: u64,
    bytes: u64,
    speech_ms: Option<u64>,
    source_kind: SourceKind,
    state: RecordingState,
    uploaded: bool,
    last_error: Option<String>,
    consent_confirmed: bool,
    notice_copied: bool,
    segment_count: u32,
    bookmark_count: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest<'a> {
    created_at_ms: i64,
    engine_problem: Option<&'a str>,
    files: Vec<String>,
    excluded: &'static str,
}

/// Replace the user profile path (any slash style, any case of the drive letter) with `%USERPROFILE%`.
pub fn mask_profile(text: &str, profile: Option<&Path>) -> String {
    let Some(profile) = profile.map(|p| p.to_string_lossy().trim_end_matches(['\\', '/']).to_string()) else {
        return text.to_string();
    };
    if profile.len() < 3 {
        return text.to_string();
    }
    let mut out = text.to_string();
    for variant in [profile.clone(), profile.replace('\\', "/"), profile.replace('\\', "\\\\")] {
        out = replace_case_insensitive(&out, &variant, "%USERPROFILE%");
    }
    out
}

/// Simple case folding of one character; a character whose lower case is several characters (such as `İ`)
/// is compared as it is.
fn fold(c: char) -> char {
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// Byte length of the prefix of `text` that equals `pattern` (already folded) character by character.
fn folded_prefix_len(text: &str, pattern: &[char]) -> Option<usize> {
    let mut chars = text.chars();
    let mut len = 0;
    for &expected in pattern {
        let c = chars.next()?;
        if fold(c) != expected {
            return None;
        }
        len += c.len_utf8();
    }
    Some(len)
}

/// Case-insensitive replacement that compares character by character, so every cut lands on a character
/// boundary of `text` whatever the case mapping does to byte lengths.
fn replace_case_insensitive(text: &str, needle: &str, replacement: &str) -> String {
    let pattern: Vec<char> = needle.chars().map(fold).collect();
    if pattern.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        match folded_prefix_len(&text[at..], &pattern) {
            Some(len) => {
                out.push_str(&text[copied..at]);
                out.push_str(replacement);
                at += len;
                copied = at;
            }
            None => at += c.len_utf8(),
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn masked_settings(settings: &Settings, profile: Option<&Path>) -> Settings {
    let mut s = settings.clone();
    s.recordings_dir = mask_profile(&s.recordings_dir, profile);
    if !s.microphone_id.is_empty() {
        s.microphone_id = "<selected device>".to_string();
    }
    s
}

fn masked_microphones(mics: &[MicrophoneInfo]) -> Vec<MaskedMicrophone> {
    mics.iter()
        .enumerate()
        .map(|(i, m)| MaskedMicrophone {
            name: format!("microphone-{}", i + 1),
            is_default: m.is_default,
            is_builtin: m.is_builtin,
            is_bluetooth: m.is_bluetooth,
            is_hands_free: m.is_hands_free,
            sample_rate: m.sample_rate,
            channels: m.channels,
        })
        .collect()
}

fn summaries(recordings: &[RecordingInfo], profile: Option<&Path>) -> Vec<RecordingSummary> {
    recordings
        .iter()
        .take(MAX_RECORDINGS)
        .map(|r| RecordingSummary {
            id: r.id.clone(),
            created_at_ms: r.created_at_ms,
            duration_ms: r.duration_ms,
            bytes: r.bytes,
            speech_ms: r.speech_ms,
            source_kind: r.source_kind,
            state: r.state,
            uploaded: r.remote_id.is_some(),
            last_error: r.last_error.as_deref().map(|e| mask_profile(&redact(e), profile)),
            consent_confirmed: r.consent_confirmed,
            notice_copied: r.notice_copied,
            segment_count: r.segment_count,
            bookmark_count: r.bookmarks.len(),
        })
        .collect()
}

fn read_tail(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > MAX_LOG_BYTES {
        file.seek(SeekFrom::Start(len - MAX_LOG_BYTES))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<String, IpcError> {
    serde_json::to_string_pretty(value).map_err(|e| crate::error::internal(format!("diagnostics serialisation failed: {e}")))
}

fn zip_error(e: zip::result::ZipError) -> IpcError {
    crate::error::internal(format!("the diagnostics archive could not be written: {e}"))
}

/// Write the bundle into `dir`.
pub fn write_bundle(dir: &Path, input: &BundleInput, created_at_ms: i64) -> Result<DiagnosticsResult, IpcError> {
    std::fs::create_dir_all(dir).map_err(|e| crate::error::io("the exports folder could not be created", &e))?;
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
    let path = dir.join(format!("ironmemo-diagnostics-{}-{suffix}.zip", file_stamp(created_at_ms)));
    let file = std::fs::File::create(&path).map_err(|e| crate::error::io("the diagnostics file could not be created", &e))?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let profile = input.profile_dir.as_deref();
    let mut files = Vec::new();

    let mut add = |zip: &mut ZipWriter<std::fs::File>, name: String, content: String| -> Result<(), IpcError> {
        zip.start_file(name.as_str(), options).map_err(zip_error)?;
        zip.write_all(content.as_bytes()).map_err(|e| crate::error::io("diagnostics entry", &e))?;
        files.push(name);
        Ok(())
    };
    add(&mut zip, "app-info.json".into(), json(&input.app_info)?)?;
    add(&mut zip, "settings.json".into(), json(&masked_settings(&input.settings, profile))?)?;
    if let Some(caps) = &input.capabilities {
        add(&mut zip, "capabilities.json".into(), json(caps)?)?;
    }
    if let Some(mics) = &input.microphones {
        add(&mut zip, "devices.json".into(), json(&masked_microphones(mics))?)?;
    }
    if let Some(recordings) = &input.recordings {
        add(&mut zip, "recordings.json".into(), json(&summaries(recordings, profile))?)?;
    }
    for log in input.log_files.iter().take(MAX_LOG_FILES) {
        let Some(name) = log.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        match read_tail(log) {
            Ok(text) => add(&mut zip, format!("logs/{name}"), mask_profile(&redact(&text), profile))?,
            Err(err) => tracing::warn!(error = %err, "a log file could not be added to diagnostics"),
        }
    }
    let manifest = Manifest {
        created_at_ms,
        engine_problem: input.engine_problem.as_deref(),
        files: files.clone(),
        excluded: "audio, recording titles, credentials, OAuth values, device names, URL queries",
    };
    let manifest = json(&manifest)?;
    zip.start_file("manifest.json", options).map_err(zip_error)?;
    zip.write_all(manifest.as_bytes()).map_err(|e| crate::error::io("diagnostics entry", &e))?;
    let file = zip.finish().map_err(zip_error)?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(DiagnosticsResult { path: path.to_string_lossy().into_owned(), bytes })
}

/// Collect the app's data and write the bundle (`export_diagnostics`).
pub fn export(state: &AppState) -> Result<DiagnosticsResult, IpcError> {
    let settings = state.settings.get();
    let (capabilities, microphones, recordings, engine_problem) = match state.services() {
        Ok(services) => (
            Some(services.platform.capabilities()),
            services.platform.list_microphones().ok(),
            services.history.list().ok(),
            None,
        ),
        Err(err) => (None, None, None, Some(err.message)),
    };
    let input = BundleInput {
        app_info: crate::state::app_info(),
        settings: settings.clone(),
        capabilities,
        microphones,
        recordings,
        engine_problem,
        log_files: crate::logging::recent_log_files(&state.paths.logs_dir(), MAX_LOG_FILES),
        profile_dir: std::env::var_os("USERPROFILE").map(PathBuf::from),
    };
    write_bundle(&crate::paths::exports_dir(Path::new(&settings.recordings_dir)), &input, now_ms())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::default_settings;
    use crate::test_support::{recording, TestDir};

    #[test]
    fn bundle_has_no_titles_credentials_or_profile_paths() {
        let dir = TestDir::new("diagnostics");
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("ironmemo-recorder.2026-12-23.log");
        std::fs::write(
            &log,
            "INFO exchange refresh_token=abc123secret for C:\\Users\\Jane\\Documents and https://x.test/cb?code=zzz\n",
        )
        .unwrap();
        let mut rec = recording("rec-1");
        rec.title = "Secret board meeting".into();
        rec.last_error = Some("upload failed at c:\\users\\jane\\AppData\\x".into());
        let mut settings = default_settings(Path::new(r"C:\Users\Jane\Documents\IronMemo Recordings"));
        settings.microphone_id = "{0.0.1.00000000}.{abc}".into();
        let mic = MicrophoneInfo {
            device_id: "{0.0.1.00000000}.{abc}".into(),
            name: "Jane's AirPods".into(),
            is_default: true,
            is_builtin: false,
            is_bluetooth: true,
            is_hands_free: true,
            sample_rate: 16_000,
            channels: 1,
        };
        let input = BundleInput {
            app_info: crate::state::app_info(),
            settings,
            capabilities: None,
            microphones: Some(vec![mic]),
            recordings: Some(vec![rec]),
            engine_problem: Some(crate::error::ENGINE_NOT_LINKED.into()),
            log_files: vec![log],
            profile_dir: Some(PathBuf::from(r"C:\Users\Jane")),
        };
        let out = write_bundle(&dir.path().join("exports"), &input, 1_798_056_930_000).unwrap();
        assert!(out.path.contains("ironmemo-diagnostics-20261223-201530-"));
        assert!(out.bytes > 0);

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out.path).unwrap()).unwrap();
        let mut names = Vec::new();
        let mut all = String::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            names.push(entry.name().to_string());
            entry.read_to_string(&mut all).unwrap();
        }
        for expected in ["app-info.json", "settings.json", "devices.json", "recordings.json", "manifest.json"] {
            assert!(names.iter().any(|n| n == expected), "{expected} missing in {names:?}");
        }
        assert!(names.iter().any(|n| n.starts_with("logs/")));
        for secret in ["abc123secret", "Secret board meeting", "Jane", "jane", "AirPods", "zzz", "{abc}"] {
            assert!(!all.contains(secret), "bundle leaks {secret:?}");
        }
        assert!(all.contains("%USERPROFILE%"));
        assert!(all.contains(crate::error::ENGINE_NOT_LINKED));
    }

    #[test]
    fn profile_masking_handles_case_and_slashes() {
        let p = Some(Path::new(r"C:\Users\Jane"));
        assert_eq!(mask_profile(r"c:\users\jane\x", p), r"%USERPROFILE%\x");
        assert_eq!(mask_profile("C:/Users/Jane/y", p), "%USERPROFILE%/y");
        assert_eq!(mask_profile(r"C:\\Users\\Jane\\z", p), r"%USERPROFILE%\\z");
        assert_eq!(mask_profile("nothing here", p), "nothing here");
        let cyrillic = Some(Path::new(r"C:\Users\Иван"));
        assert_eq!(
            mask_profile("İ c:\\users\\иван\\x Ω", cyrillic),
            "İ %USERPROFILE%\\x Ω",
            "case mappings that change byte lengths neither shift the mask nor split a character"
        );
        assert_eq!(mask_profile("C:\\a", None), "C:\\a");
    }
}

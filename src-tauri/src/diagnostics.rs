//! Diagnostics bundle for support (PROTOCOL.md section 6): a zip in `<recordings dir>\exports` with the
//! redacted logs, settings without secrets, `AppInfo`, platform capabilities, devices with masked names and
//! the metadata of the 20 newest recordings without titles. No audio, no credentials, no OAuth values; the
//! user profile path is replaced by `%USERPROFILE%`. The microphone and application names the app knows are replaced
//! by the placeholders of devices.json (`microphone-N`) and `source-N` in every entry, the log tails included, so log
//! lines written before the bundle existed are covered too (S12 / D101).

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use audio_pipeline::ipc::{
    AppInfo, DiagnosticsResult, IpcError, MicrophoneInfo, PlatformCapabilities, RecordingInfo, RecordingState, Settings, SourceKind,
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
    /// Microphone names known besides `microphones`, such as the device of a running recording that has gone away.
    pub microphone_names: Vec<String>,
    /// Labels of application sources: the running applications and the source of a running recording (the
    /// recordings' own labels come from `recordings`).
    pub source_labels: Vec<String>,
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

/// Placeholders for the microphone and application names in a bundle (S12 / D101). Every written form of a name that
/// an entry can hold is replaced: as it is (Display fields of the log), Debug-quoted (`?` fields) and JSON-escaped (the
/// JSON files). Names match case-sensitively and as whole words where they begin or end with a letter or digit, so
/// "Zoom" leaves "ZoomIt" alone.
struct LabelMask {
    /// (written form, placeholder), longest form first, so "Jane's AirPods Pro" wins over "Jane's AirPods".
    forms: Vec<(String, String)>,
    /// Bytes some form starts with: every other position of the text is passed over at once.
    starts: [bool; 256],
}

impl LabelMask {
    fn new(names: Vec<(String, String)>) -> Self {
        let mut forms: Vec<(String, String)> = Vec::new();
        for (name, placeholder) in names {
            let debug = format!("{name:?}");
            let json = serde_json::to_string(&name).unwrap_or_default();
            for form in [name.clone(), unquoted(&debug).to_string(), unquoted(&json).to_string()] {
                if !form.is_empty() && !forms.iter().any(|(known, _)| *known == form) {
                    forms.push((form, placeholder.clone()));
                }
            }
        }
        forms.sort_by_key(|(form, _)| std::cmp::Reverse(form.len()));
        let mut starts = [false; 256];
        for (form, _) in &forms {
            starts[usize::from(form.as_bytes()[0])] = true;
        }
        Self { forms, starts }
    }

    /// `text` with every name replaced by its placeholder, in one pass.
    fn apply(&self, text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut at = 0;
        while at < bytes.len() {
            if self.starts[usize::from(bytes[at])] {
                if let Some((len, placeholder)) = self.match_at(text, at) {
                    out.push_str(&text[copied..at]);
                    out.push_str(placeholder);
                    at += len;
                    copied = at;
                    continue;
                }
            }
            at += 1;
        }
        out.push_str(&text[copied..]);
        out
    }

    /// The longest form that occurs at byte `at` as a whole word. A form is valid UTF-8, so a match starts and ends
    /// on character boundaries and the slices around it are sound.
    fn match_at(&self, text: &str, at: usize) -> Option<(usize, &str)> {
        let rest = &text.as_bytes()[at..];
        self.forms.iter().find_map(|(form, placeholder)| {
            let end = at + form.len();
            let whole = rest.starts_with(form.as_bytes())
                && !(form.starts_with(char::is_alphanumeric) && text[..at].ends_with(char::is_alphanumeric))
                && !(form.ends_with(char::is_alphanumeric) && text[end..].starts_with(char::is_alphanumeric));
            whole.then_some((form.len(), placeholder.as_str()))
        })
    }
}

/// `text` without the double quotes around it (Debug and JSON forms of a string).
fn unquoted(text: &str) -> &str {
    text.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(text)
}

/// Adds the trimmed `name` with `placeholder` unless it is known already or too short to mask: a name needs two
/// characters and a letter, or it would also replace ordinary words and numbers of the log. Whether it was added.
fn push_name(names: &mut Vec<(String, String)>, name: &str, placeholder: String) -> bool {
    let name = name.trim();
    if name.chars().count() < 2 || !name.chars().any(char::is_alphabetic) || names.iter().any(|(known, _)| known == name) {
        return false;
    }
    names.push((name.to_string(), placeholder));
    true
}

/// The mask of a bundle: listed microphones keep their devices.json number, other microphone names continue the
/// count, and application labels are numbered in order of appearance.
fn label_mask(input: &BundleInput) -> LabelMask {
    let mut names = Vec::new();
    let listed = input.microphones.as_deref().unwrap_or_default();
    for (i, mic) in listed.iter().enumerate() {
        push_name(&mut names, &mic.name, format!("microphone-{}", i + 1));
    }
    let mut next = listed.len() + 1;
    for name in &input.microphone_names {
        if push_name(&mut names, name, format!("microphone-{next}")) {
            next += 1;
        }
    }
    let recorded = input.recordings.as_deref().unwrap_or_default().iter().map(|r| r.source_label.as_str());
    let mut next = 1;
    for label in input.source_labels.iter().map(String::as_str).chain(recorded) {
        if push_name(&mut names, label, format!("source-{next}")) {
            next += 1;
        }
    }
    LabelMask::new(names)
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

/// Write the bundle into `dir` (missing folders are created owner-only, as the app's other folders: founder answer 33).
pub fn write_bundle(dir: &Path, input: &BundleInput, created_at_ms: i64) -> Result<DiagnosticsResult, IpcError> {
    crate::folder_acl::create_private_dir_all(dir).map_err(|e| crate::error::io("the exports folder could not be created", &e))?;
    let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
    let path = dir.join(format!("ironmemo-diagnostics-{}-{suffix}.zip", file_stamp(created_at_ms)));
    let file = std::fs::File::create(&path).map_err(|e| crate::error::io("the diagnostics file could not be created", &e))?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let profile = input.profile_dir.as_deref();
    let mask = label_mask(input);
    let mut files = Vec::new();

    let mut add = |zip: &mut ZipWriter<std::fs::File>, name: String, content: String| -> Result<(), IpcError> {
        zip.start_file(name.as_str(), options).map_err(zip_error)?;
        zip.write_all(mask.apply(&content).as_bytes()).map_err(|e| crate::error::io("diagnostics entry", &e))?;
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
        excluded: "audio, recording titles, credentials, OAuth values, device and application names, URL queries",
    };
    let manifest = mask.apply(&json(&manifest)?);
    zip.start_file("manifest.json", options).map_err(zip_error)?;
    zip.write_all(manifest.as_bytes()).map_err(|e| crate::error::io("diagnostics entry", &e))?;
    let file = zip.finish().map_err(zip_error)?;
    let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    Ok(DiagnosticsResult { path: path.to_string_lossy().into_owned(), bytes })
}

/// Collect the app's data and write the bundle (`export_diagnostics`).
pub fn export(state: &AppState) -> Result<DiagnosticsResult, IpcError> {
    let settings = state.settings.get();
    let status = crate::recording::status(state);
    let (capabilities, microphones, mut source_labels, recordings, engine_problem) = match state.services() {
        Ok(services) => (
            Some(services.platform.capabilities()),
            services.platform.list_microphones().ok(),
            services
                .platform
                .list_app_sources()
                .map(|apps| apps.into_iter().map(|app| app.label).collect::<Vec<String>>())
                .unwrap_or_default(),
            services.history.list().ok(),
            None,
        ),
        Err(err) => (None, None, Vec::new(), None, Some(err.message)),
    };
    source_labels.extend(status.source_label);
    let input = BundleInput {
        app_info: crate::state::app_info(),
        settings: settings.clone(),
        capabilities,
        microphones,
        microphone_names: status.microphone_name.into_iter().collect(),
        source_labels,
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
        std::fs::write(&log, "INFO exchange refresh_token=abc123secret for C:\\Users\\Jane\\Documents and https://x.test/cb?code=zzz\n")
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
            is_communications_default: true,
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
            microphone_names: Vec::new(),
            source_labels: Vec::new(),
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

    fn microphone(id: &str, name: &str) -> MicrophoneInfo {
        MicrophoneInfo {
            device_id: id.into(),
            name: name.into(),
            is_default: false,
            is_communications_default: false,
            is_builtin: false,
            is_bluetooth: true,
            is_hands_free: false,
            sample_rate: 48_000,
            channels: 1,
        }
    }

    #[test]
    fn device_and_application_names_are_absent_from_every_entry() {
        let dir = TestDir::new("diagnostics-names");
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("ironmemo-recorder.2026-12-24.log");
        std::fs::write(
            &log,
            concat!(
                "2026-12-24T10:00:00Z  INFO audio_pipeline::impls::engine::mixer: switching the remote source source=Acme Dialer\n",
                "2026-12-24T10:00:01Z  WARN audio_pipeline::impls::engine::mixer: capture source stalled role=Mic source=Jane's AirPods\n",
                "2026-12-24T10:00:02Z  WARN audio_pipeline::impls::engine::mixer: capture source stalled role=Mic source=\"Bob's \\\"Jabra\\\" Evolve2\"\n",
                "2026-12-24T10:00:03Z  INFO audio_pipeline::impls::engine::mixer: capture source delivers again role=Remote source=Zoom Workplace\n",
                "2026-12-24T10:00:04Z  INFO ironmemo_recorder_lib::shell: ZoomIt and zoom stay\n",
            ),
        )
        .unwrap();
        let mut rec = recording("rec-names");
        rec.source_label = "Acme Dialer".into();
        rec.last_error = Some("the microphone Jane's AirPods was lost".into());
        let input = BundleInput {
            app_info: crate::state::app_info(),
            settings: default_settings(Path::new(r"D:\Recordings")),
            capabilities: None,
            microphones: Some(vec![
                microphone("{0.0.1.00000000}.{a1}", "Microphone (Realtek(R) Audio)"),
                microphone("{0.0.1.00000000}.{b2}", "Jane's AirPods"),
            ]),
            microphone_names: vec!["Jane's AirPods".into(), "Bob's \"Jabra\" Evolve2".into()],
            source_labels: vec!["Zoom Workplace".into()],
            recordings: Some(vec![rec]),
            engine_problem: Some("the microphone Microphone (Realtek(R) Audio) could not be opened".into()),
            log_files: vec![log],
            profile_dir: None,
        };
        let out = write_bundle(&dir.path().join("exports"), &input, 1_798_056_930_000).unwrap();

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&out.path).unwrap()).unwrap();
        let mut entries = std::collections::BTreeMap::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            entries.insert(entry.name().to_string(), text);
        }
        assert!(entries.len() >= 5, "entries: {:?}", entries.keys());
        for (name, text) in &entries {
            for leak in ["Jane", "AirPods", "Jabra", "Realtek", "Zoom Workplace", "Acme"] {
                assert!(!text.contains(leak), "{name} leaks {leak:?}:\n{text}");
            }
        }
        let log = &entries["logs/ironmemo-recorder.2026-12-24.log"];
        for masked in
            ["source=source-2\n", "source=microphone-2\n", "source=\"microphone-3\"\n", "source=source-1\n", "ZoomIt and zoom stay"]
        {
            assert!(log.contains(masked), "{masked:?} missing in:\n{log}");
        }
        assert!(entries["devices.json"].contains("microphone-1") && entries["devices.json"].contains("microphone-2"));
        assert!(entries["recordings.json"].contains("the microphone microphone-2 was lost"), "{}", entries["recordings.json"]);
        assert!(entries["manifest.json"].contains("the microphone microphone-1 could not be opened"), "{}", entries["manifest.json"]);
    }

    #[cfg(windows)]
    #[test]
    fn the_exports_folder_is_created_owner_only() {
        let dir = TestDir::new("diagnostics-private");
        let me = crate::folder_acl::current_user_sid().expect("the account SID");
        // A parent open to every user of the PC (Users may read, as under D:\), made by this test.
        let open = std::path::absolute(dir.path()).expect("absolute path").join("open");
        crate::folder_acl::create_dir_with_sddl(&open, &format!("D:PAI(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;BU)")).unwrap();
        assert!(crate::folder_acl::is_shared(&open));
        let input = BundleInput {
            app_info: crate::state::app_info(),
            settings: default_settings(Path::new(r"C:\Users\Jane\Documents\IronMemo Recordings")),
            capabilities: None,
            microphones: None,
            microphone_names: Vec::new(),
            source_labels: Vec::new(),
            recordings: None,
            engine_problem: None,
            log_files: Vec::new(),
            profile_dir: None,
        };
        let exports = open.join("exports");
        let out = write_bundle(&exports, &input, 1_798_056_930_000).unwrap();
        assert!(Path::new(&out.path).starts_with(&exports));
        assert!(!crate::folder_acl::is_shared(&exports), "the exports folder the bundle created is owner-only");
    }

    #[test]
    fn names_are_replaced_as_whole_words_longest_first() {
        let mut names = Vec::new();
        assert!(push_name(&mut names, "Jane's AirPods", "microphone-1".into()));
        assert!(push_name(&mut names, " Jane's AirPods Pro ", "microphone-2".into()));
        assert!(push_name(&mut names, "Zoom", "source-1".into()));
        assert!(push_name(&mut names, "Студия \"Ромашка\"", "source-2".into()));
        assert!(!push_name(&mut names, "Zoom", "source-3".into()), "known already");
        assert!(!push_name(&mut names, "A", "source-3".into()), "one letter would hit ordinary words");
        assert!(!push_name(&mut names, "2024", "source-3".into()), "numbers stay");
        assert_eq!(names.len(), 4);
        let mask = LabelMask::new(names);
        assert_eq!(mask.apply("source=Jane's AirPods Pro"), "source=microphone-2");
        assert_eq!(mask.apply("source=\"Jane's AirPods\" ok"), "source=\"microphone-1\" ok");
        assert_eq!(mask.apply("Zoom, ZoomIt, zoom, Zoom2, (Zoom)"), "source-1, ZoomIt, zoom, Zoom2, (source-1)");
        assert_eq!(mask.apply(r#"label="Студия \"Ромашка\"" и Студия "Ромашка""#), r#"label="source-2" и source-2"#);
        assert_eq!(mask.apply("nothing to hide, ünïcödé"), "nothing to hide, ünïcödé");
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

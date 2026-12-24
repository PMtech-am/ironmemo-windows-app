//! End-to-end helpers for IronMemo Recorder on this PC's real audio stack.
//!
//! The `e2e-recorder` binary records one application's process tree through the real engine
//! (`audio_pipeline::impls::engine::Engine`) and the real WASAPI platform (`capture_win::WindowsAudioPlatform`);
//! `e2e-tone` plays a sine through the default output as that application. `tests/real_capture.rs` drives both
//! and kills the recorder only through its own `Child` handle.

use std::path::{Path, PathBuf};

pub mod speech;

use audio_pipeline::{AppEvent, EngineConfig, EventSink};

/// Recording bitrate the shell uses (decision D19: 64 kbit/s keeps the two channels apart).
pub const E2E_OPUS_BITRATE: u32 = 64_000;

/// Short segments, so a 12-second recording spans two segment files.
pub const E2E_SEGMENT_SECONDS: u32 = 10;

/// Executable name of the tone helper as the capture layer sees it.
pub const E2E_TONE_EXE: &str = "e2e-tone.exe";

/// The outbox file inside a test data directory.
pub fn outbox_path(data_dir: &Path) -> PathBuf {
    data_dir.join("outbox.sqlite3")
}

/// Engine configuration used by the helper recorder and by the recovery side of the tests.
pub fn engine_config(data_dir: &Path) -> EngineConfig {
    EngineConfig {
        recordings_dir: data_dir.join("recordings"),
        database_path: outbox_path(data_dir),
        segment_seconds: E2E_SEGMENT_SECONDS,
        opus_bitrate: E2E_OPUS_BITRATE,
        ..EngineConfig::default()
    }
}

/// Prints warnings and phase changes to stderr (these events carry no tokens or personal data).
pub struct StderrSink;

impl EventSink for StderrSink {
    fn emit(&self, event: AppEvent) {
        match event {
            AppEvent::Warning(w) => eprintln!("warning: {:?} active={} at_ms={} {}", w.code, w.active, w.at_ms, w.message),
            AppEvent::Status(s) => eprintln!("status: {:?}", s.phase),
            _ => {}
        }
    }
}

/// Parse `--name value` pairs; unknown names are an error.
pub fn parse_flags(args: &[String], allowed: &[&str]) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(name) = it.next() {
        let key = name.strip_prefix("--").ok_or_else(|| format!("unexpected argument {name}"))?;
        if !allowed.contains(&key) {
            return Err(format!("unknown flag --{key}"));
        }
        let value = it.next().ok_or_else(|| format!("--{key} needs a value"))?;
        out.push((key.to_string(), value.clone()));
    }
    Ok(out)
}

/// Value of a parsed flag.
pub fn flag<'a>(flags: &'a [(String, String)], key: &str) -> Option<&'a str> {
    flags.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_are_parsed_and_unknown_ones_rejected() {
        let args: Vec<String> = ["--pid", "42", "--seconds", "3"].iter().map(|s| s.to_string()).collect();
        let flags = parse_flags(&args, &["pid", "seconds", "data-dir"]).expect("valid flags");
        assert_eq!(flag(&flags, "pid"), Some("42"));
        assert_eq!(flag(&flags, "seconds"), Some("3"));
        assert_eq!(flag(&flags, "data-dir"), None);
        let bad: Vec<String> = ["--nope", "1"].iter().map(|s| s.to_string()).collect();
        assert!(parse_flags(&bad, &["pid"]).is_err());
        let missing: Vec<String> = ["--pid"].iter().map(|s| s.to_string()).collect();
        assert!(parse_flags(&missing, &["pid"]).is_err());
    }

    #[test]
    fn engine_config_uses_the_shell_bitrate_and_short_segments() {
        let cfg = engine_config(Path::new("x"));
        assert_eq!(cfg.opus_bitrate, 64_000);
        assert_eq!(cfg.segment_seconds, 10);
        assert_eq!(cfg.database_path, Path::new("x").join("outbox.sqlite3"));
    }
}

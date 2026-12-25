//! Small helpers shared by the implementations: timeline arithmetic, wall-clock time, hashing, file names.
//!
//! The recording timeline is counted in samples at [`PIPELINE_SAMPLE_RATE`] (48 kHz). All conversions go
//! through integer arithmetic so that unpaced tests and the real pipeline agree to the sample.

use std::fmt::Display;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::{PipelineError, Result, PIPELINE_SAMPLE_RATE};

const RATE: u64 = PIPELINE_SAMPLE_RATE as u64;
const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Samples at 48 kHz in `ns` nanoseconds (rounded down).
pub fn ns_to_samples(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(RATE) / NANOS_PER_SEC) as u64
}

/// Nanoseconds covered by `samples` at 48 kHz (rounded down).
pub fn samples_to_ns(samples: u64) -> u64 {
    (u128::from(samples) * NANOS_PER_SEC / u128::from(RATE)) as u64
}

/// Milliseconds covered by `samples` at 48 kHz (rounded down).
pub fn samples_to_ms(samples: u64) -> u64 {
    samples.saturating_mul(1_000) / RATE
}

/// Samples at 48 kHz in `ms` milliseconds.
pub fn ms_to_samples(ms: u64) -> u64 {
    ms.saturating_mul(RATE / 1_000)
}

/// Signed position (48 kHz samples) of the monotonic time `ts_ns` relative to `origin_ns`.
pub fn position_of(ts_ns: u64, origin_ns: u64) -> i64 {
    if ts_ns >= origin_ns {
        i64::try_from(ns_to_samples(ts_ns - origin_ns)).unwrap_or(i64::MAX)
    } else {
        -i64::try_from(ns_to_samples(origin_ns - ts_ns)).unwrap_or(i64::MAX)
    }
}

/// Current wall-clock time as Unix epoch milliseconds (0 if the clock is before 1970).
pub fn unix_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)).unwrap_or(0)
}

/// Lowercase hex SHA-256 of a byte slice.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Lowercase hex SHA-256 of a file, streamed in 64 KiB blocks.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// A UTC calendar date and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilTime {
    /// Year (proleptic Gregorian).
    pub year: i64,
    /// Month 1..=12.
    pub month: u32,
    /// Day 1..=31.
    pub day: u32,
    /// Hour 0..=23.
    pub hour: u32,
    /// Minute 0..=59.
    pub minute: u32,
    /// Second 0..=59.
    pub second: u32,
}

/// Convert Unix epoch milliseconds to a UTC calendar time (H. Hinnant's civil-from-days algorithm).
pub fn civil_utc(unix_ms: i64) -> CivilTime {
    let secs = unix_ms.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    CivilTime {
        year,
        month: month as u32,
        day: day as u32,
        hour: (sod / 3_600) as u32,
        minute: (sod % 3_600 / 60) as u32,
        second: (sod % 60) as u32,
    }
}

/// Turn a recording title into a portable file stem: no path separators, no characters Windows rejects,
/// no reserved device names, at most 100 characters. Falls back to `fallback` when nothing is left.
pub fn sanitize_file_stem(name: &str, fallback: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    out = out.trim().trim_end_matches(['.', ' ']).to_string();
    if out.chars().count() > 100 {
        out = out.chars().take(100).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    }
    if out.is_empty() {
        out = fallback.to_string();
    }
    if is_reserved_device_name(&out) {
        out.insert(0, '_');
    }
    out
}

/// Windows device names (D96): CON, PRN, AUX, NUL, CONIN$, CONOUT$, and COM / LPT followed by one digit or by one of
/// the superscripts ¹ ² ³. Case-insensitive, also with an extension or spaces before it ("con .txt").
fn is_reserved_device_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or("").trim_end_matches(' ').to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let Some(rest) = base.strip_prefix("COM").or_else(|| base.strip_prefix("LPT")) else {
        return false;
    };
    let mut chars = rest.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_digit() || matches!(c, '¹' | '²' | '³'))
}

/// `dir/stem.ext`, or `dir/stem (2).ext`, `dir/stem (3).ext`, … — the first name that does not exist yet.
pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut n = 2u32;
    loop {
        let candidate = dir.join(format!("{stem} ({n}).{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Folder under the recordings directory that holds upload copies while they wait for the uploader.
pub const STAGING_DIR: &str = ".staging";

/// File name of the upload copy of `recording_id` inside [`STAGING_DIR`].
pub fn staging_file_name(recording_id: &str) -> String {
    format!("{recording_id}-upload.opus")
}

/// Map any displayable storage failure into [`PipelineError::Storage`].
pub(crate) fn storage_err(e: impl Display) -> PipelineError {
    PipelineError::Storage(e.to_string())
}

/// Lock a mutex, recovering the data if another thread panicked while holding it.
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_conversions_are_exact_for_whole_milliseconds() {
        assert_eq!(ns_to_samples(1_000_000_000), 48_000);
        assert_eq!(samples_to_ns(48_000), 1_000_000_000);
        assert_eq!(samples_to_ms(48_000 * 3 + 47), 3_000);
        assert_eq!(ms_to_samples(7_330), 351_840);
        assert_eq!(position_of(2_000_000_000, 1_000_000_000), 48_000);
        assert_eq!(position_of(1_000_000_000, 2_000_000_000), -48_000);
    }

    #[test]
    fn civil_time_matches_known_dates() {
        assert_eq!(civil_utc(0), CivilTime { year: 1970, month: 1, day: 1, hour: 0, minute: 0, second: 0 });
        // 2026-12-23 14:05:09 UTC
        let t = civil_utc(1_798_034_709_000);
        assert_eq!((t.year, t.month, t.day, t.hour, t.minute, t.second), (2026, 12, 23, 14, 5, 9));
        // 2000-02-29 (leap day)
        let leap = civil_utc(951_782_400_000);
        assert_eq!((leap.year, leap.month, leap.day), (2000, 2, 29));
    }

    #[test]
    fn file_stems_are_portable() {
        assert_eq!(sanitize_file_stem("Zoom: call / plan?", "x"), "Zoom_ call _ plan_");
        assert_eq!(sanitize_file_stem("  ...  ", "fallback"), "fallback");
        assert_eq!(sanitize_file_stem("CON", "x"), "_CON");
        assert_eq!(sanitize_file_stem("com1.txt", "x"), "_com1.txt");
        assert_eq!(sanitize_file_stem("Встреча 23.12", "x"), "Встреча 23.12");
        assert_eq!(sanitize_file_stem(&"a".repeat(300), "x").chars().count(), 100);
    }

    #[test]
    fn console_and_superscript_device_names_are_reserved() {
        // D96: CONIN$ / CONOUT$ and COM¹-COM³ / LPT¹-LPT³, any case, also before an extension.
        assert_eq!(sanitize_file_stem("CONOUT$", "x"), "_CONOUT$");
        assert_eq!(sanitize_file_stem("conin$.txt", "x"), "_conin$.txt");
        assert_eq!(sanitize_file_stem("COM¹", "x"), "_COM¹");
        assert_eq!(sanitize_file_stem("lpt³", "x"), "_lpt³");
        assert_eq!(sanitize_file_stem("Lpt².opus", "x"), "_Lpt².opus");
        assert_eq!(sanitize_file_stem("con .txt", "x"), "_con .txt");
        assert_eq!(sanitize_file_stem("COM0", "x"), "_COM0");
        for free in ["COM¹0", "CONOUT", "CONIN$x", "COM", "LPT10", "COMA", "Console"] {
            assert_eq!(sanitize_file_stem(free, "x"), free, "{free} is not a device name");
        }
    }
}

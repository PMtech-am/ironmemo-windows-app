//! Daily rolling log files in `<data dir>\logs`, redacted before they reach the disk.
//!
//! PROTOCOL.md section 1: the `Authorization` header, access and refresh values, the OAuth `code` and `state`,
//! the PKCE verifier and URLs with a query string never reach a file. The shell does not log such values in
//! the first place; [`RedactingWriter`] is the second line of defence for anything a dependency might print.
//! Filter: env `IRONMEMO_LOG` (tracing `EnvFilter` syntax); default: `info` for our crates, `warn` for the rest.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

/// Log file name prefix (`ironmemo-recorder.YYYY-MM-DD.log`).
pub const LOG_FILE_PREFIX: &str = "ironmemo-recorder";
/// Log file name suffix.
pub const LOG_FILE_SUFFIX: &str = "log";
/// Days of logs kept by the rolling appender.
pub const MAX_LOG_FILES: usize = 14;
/// Environment variable with the log filter.
pub const LOG_FILTER_ENV: &str = "IRONMEMO_LOG";
/// Default filter: our crates at info, dependencies (HTTP, webview, tray) at warn only.
pub const DEFAULT_LOG_FILTER: &str = "warn,ironmemo_recorder_lib=info,ironmemo_recorder=info,audio_pipeline=info,capture_win=info";
/// Replacement text for removed values.
pub const REDACTED: &str = "<redacted>";

/// Keys whose values are removed from every log line (`key=value`, `key: value`, `"key":"value"`).
const SENSITIVE_KEYS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "code_verifier",
    "code_challenge",
    "client_secret",
    "password",
    "authorization",
    "code",
    "state",
    "token",
];

/// Install the global subscriber writing to a daily file in `logs_dir`. Returns the guard that flushes the
/// background writer on drop, or `None` when the folder or the subscriber cannot be set up (the app then runs
/// without a log file rather than failing to start).
pub fn init(logs_dir: &Path) -> Option<WorkerGuard> {
    std::fs::create_dir_all(logs_dir).ok()?;
    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .filename_suffix(LOG_FILE_SUFFIX)
        .max_log_files(MAX_LOG_FILES)
        .build(logs_dir)
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(RedactingWriter::new(appender));
    let filter = EnvFilter::try_from_env(LOG_FILTER_ENV).unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .finish();
    tracing::subscriber::set_global_default(subscriber).ok()?;
    Some(guard)
}

/// Log panics (location only: the payload may carry arbitrary text) before the default hook runs.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        tracing::error!(location = %location, "panic in the app shell");
        previous(info);
    }));
}

/// The newest `max` log files in `logs_dir`, newest first (for the diagnostics bundle).
pub fn recent_log_files(logs_dir: &Path, max: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter(|e| e.file_name().to_string_lossy().starts_with(LOG_FILE_PREFIX))
        .map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
            (modified, e.path())
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    files.into_iter().take(max).map(|(_, p)| p).collect()
}

/// `io::Write` adapter that redacts every buffer before passing it on. The fmt layer writes one whole event
/// per call, so values never straddle two buffers.
pub struct RedactingWriter<W: Write> {
    inner: W,
}

impl<W: Write> RedactingWriter<W> {
    /// Wrap a writer.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        self.inner.write_all(redact(&text).as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Remove URL queries and fragments, `Bearer` values and the values of [`SENSITIVE_KEYS`] from `input`.
pub fn redact(input: &str) -> String {
    redact_keys(&redact_bearer(&redact_urls(input)))
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
}

fn is_url_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'`' | b')' | b']' | b'}')
}

fn is_value_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'&' | b',' | b';' | b'}' | b')' | b']' | b'<' | b'>')
}

/// `scheme://host/path?query#fragment` -> `scheme://host/path?<redacted>`.
fn redact_urls(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(rel) = s[search..].find("://") {
        let sep = search + rel;
        let mut start = sep;
        while start > 0 && is_scheme_byte(bytes[start - 1]) {
            start -= 1;
        }
        let mut end = sep + 3;
        while end < bytes.len() && !is_url_end(bytes[end]) {
            end += 1;
        }
        if start < sep {
            if let Some(q) = s[sep + 3..end].find(['?', '#']) {
                let cut = sep + 3 + q;
                out.push_str(&s[copied..=cut]);
                out.push_str(REDACTED);
                copied = end;
            }
        }
        search = end;
    }
    out.push_str(&s[copied..]);
    out
}

/// `Bearer abc` -> `Bearer <redacted>` (any case).
fn redact_bearer(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(rel) = lower[search..].find("bearer") {
        let k = search + rel;
        let after = k + "bearer".len();
        let boundary = k == 0 || !is_word_byte(bytes[k - 1]);
        let mut v = after;
        while v < bytes.len() && matches!(bytes[v], b' ' | b'\t') {
            v += 1;
        }
        if !boundary || v == after || v >= bytes.len() {
            search = after;
            continue;
        }
        let mut end = v;
        while end < bytes.len() && !is_value_end(bytes[end]) {
            end += 1;
        }
        if end > v && s.get(v..end) != Some(REDACTED) {
            out.push_str(&s[copied..v]);
            out.push_str(REDACTED);
            copied = end;
        }
        search = end.max(after);
    }
    out.push_str(&s[copied..]);
    out
}

/// The earliest sensitive key at or after `from` (the longest one when several start at the same byte).
fn next_key(lower: &str, from: usize) -> Option<(usize, &'static str)> {
    let mut best: Option<(usize, &'static str)> = None;
    for key in SENSITIVE_KEYS {
        if let Some(rel) = lower[from..].find(key) {
            let at = from + rel;
            best = match best {
                Some((b, bk)) if b < at || (b == at && bk.len() >= key.len()) => Some((b, bk)),
                _ => Some((at, key)),
            };
        }
    }
    best
}

/// `token=abc`, `"access_token": "abc"`, `state: abc` -> the value becomes `<redacted>`.
fn redact_keys(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let lb = lower.as_bytes();
    let sb = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    let mut pos = 0;
    while pos < lb.len() {
        let Some((k, key)) = next_key(&lower, pos) else {
            break;
        };
        let after = k + key.len();
        let boundary_before = k == 0 || !is_word_byte(lb[k - 1]);
        let boundary_after = after >= lb.len() || !is_word_byte(lb[after]);
        if !(boundary_before && boundary_after) {
            pos = k + 1;
            continue;
        }
        let mut j = after;
        if j < sb.len() && matches!(sb[j], b'"' | b'\'') {
            j += 1;
        }
        while j < sb.len() && sb[j] == b' ' {
            j += 1;
        }
        if j >= sb.len() || !matches!(sb[j], b'=' | b':') {
            pos = after;
            continue;
        }
        j += 1;
        while j < sb.len() && sb[j] == b' ' {
            j += 1;
        }
        let (start, end) = if j < sb.len() && matches!(sb[j], b'"' | b'\'') {
            let quote = sb[j];
            let start = j + 1;
            let mut end = start;
            while end < sb.len() && sb[end] != quote {
                if sb[end] == b'\\' {
                    end += 1;
                }
                end += 1;
            }
            (start, end.min(sb.len()))
        } else if key == "authorization" {
            let mut end = j;
            while end < sb.len() && !matches!(sb[end], b'\n' | b',' | b';' | b'"' | b'\'') {
                end += 1;
            }
            (j, end)
        } else {
            let mut end = j;
            while end < sb.len() && !is_value_end(sb[end]) {
                end += 1;
            }
            (j, end)
        };
        if end > start && s.get(start..end) != Some(REDACTED) {
            out.push_str(&s[copied..start]);
            out.push_str(REDACTED);
            copied = end;
        }
        pos = end.max(after);
    }
    out.push_str(&s[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_queries_and_fragments_are_removed() {
        assert_eq!(
            redact("callback ironmemo://auth/callback?code=abc&state=def received"),
            "callback ironmemo://auth/callback?<redacted> received"
        );
        assert_eq!(redact("PUT https://s3.example/b/k?X-Amz-Signature=1"), "PUT https://s3.example/b/k?<redacted>");
        assert_eq!(redact("see https://x.test/a#frag-value."), "see https://x.test/a#<redacted>");
        assert_eq!(redact("plain https://app.ironmemo.com/recordings"), "plain https://app.ironmemo.com/recordings");
    }

    #[test]
    fn bearer_values_are_removed() {
        assert_eq!(redact("header Authorization: Bearer abc.def.ghi"), "header Authorization: <redacted>");
        assert_eq!(redact("bearer xyz, next"), "bearer <redacted>, next");
    }

    #[test]
    fn sensitive_keys_are_removed() {
        assert_eq!(
            redact(r#"{"access_token":"abc","expires_in":3600,"refresh_token": "def"}"#),
            r#"{"access_token":"<redacted>","expires_in":3600,"refresh_token": "<redacted>"}"#
        );
        assert_eq!(redact("grant code_verifier=v1&code=c2 done"), "grant code_verifier=<redacted>&code=<redacted> done");
        assert_eq!(redact("token: t123;"), "token: <redacted>;");
        assert_eq!(redact("Password = hunter2"), "Password = <redacted>");
    }

    #[test]
    fn ordinary_text_is_kept() {
        let line = "tray changed to recording; error code path IpcErrorCode stays; tokens counted 3";
        assert_eq!(redact(line), line);
        assert_eq!(redact("Ünïcödé state of mind"), "Ünïcödé state of mind");
        assert_eq!(redact(""), "");
    }

    #[test]
    fn writer_redacts_each_buffer() {
        let mut writer = RedactingWriter::new(Vec::new());
        writer.write_all(b"exchange failed for https://login.test/token?client_secret=s\n").unwrap();
        writer.flush().unwrap();
        assert_eq!(String::from_utf8(writer.inner).unwrap(), "exchange failed for https://login.test/token?<redacted>\n");
    }
}

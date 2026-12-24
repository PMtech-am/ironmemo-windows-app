//! E2E helper: plays a sine through the default output (shared mode) as its own process.
//!
//! ```text
//! e2e-tone --secs N [--freq 1000] [--amp 0.1]
//! ```
//! Prints `PLAYING pid=<pid>` right before the tone starts and `DONE` after it; exit 1 on failure, 2 on bad usage.

#[cfg(windows)]
fn main() {
    use std::io::Write;
    use std::time::Duration;

    use audio_pipeline::AudioPlatform;
    use ironmemo_e2e::{flag, parse_flags};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = match parse_flags(&args, &["secs", "freq", "amp"]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("usage: e2e-tone --secs N [--freq HZ] [--amp 0..1]: {e}");
            std::process::exit(2);
        }
    };
    let secs: u64 = match flag(&flags, "secs").and_then(|v| v.parse().ok()) {
        Some(s) if s > 0 => s,
        _ => {
            eprintln!("usage: e2e-tone --secs N (N > 0)");
            std::process::exit(2);
        }
    };
    let freq: f32 = flag(&flags, "freq").and_then(|v| v.parse().ok()).unwrap_or(1000.0);
    let amp: f32 = flag(&flags, "amp").and_then(|v| v.parse().ok()).unwrap_or(0.1);
    let platform = match capture_win::WindowsAudioPlatform::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("e2e-tone: platform: {e}");
            std::process::exit(1);
        }
    };
    println!("PLAYING pid={}", std::process::id());
    let _ = std::io::stdout().flush();
    match platform.play_test_tone(freq, Duration::from_secs(secs), amp) {
        Ok(()) => {
            println!("DONE");
            let _ = std::io::stdout().flush();
        }
        Err(e) => {
            eprintln!("e2e-tone: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("e2e-tone needs Windows (WASAPI)");
    std::process::exit(2);
}

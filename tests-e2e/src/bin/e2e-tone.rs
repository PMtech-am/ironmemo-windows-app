//! E2E helper: plays a sine, or a looped mono WAV clip, through the default output (shared mode) as its own process.
//!
//! ```text
//! e2e-tone --secs N [--freq 1000] [--amp 0.1]
//! e2e-tone --secs N --wav <mono 16-bit PCM, 16 or 48 kHz> [--amp 0.3]
//! ```
//! Prints `PLAYING pid=<pid>` when the sound starts and `DONE` after it; exit 1 on failure, 2 on bad usage.

#[cfg(windows)]
fn main() {
    use std::io::Write;
    use std::path::Path;
    use std::time::Duration;

    use audio_pipeline::AudioPlatform;
    use ironmemo_e2e::speech::{load_wav_mono, play_loop, to_render_rate};
    use ironmemo_e2e::{flag, parse_flags};

    fn usage(e: &str) -> ! {
        eprintln!("usage: e2e-tone --secs N [--freq HZ | --wav PATH] [--amp 0..1]: {e}");
        std::process::exit(2);
    }

    fn playing() {
        println!("PLAYING pid={}", std::process::id());
        let _ = std::io::stdout().flush();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = parse_flags(&args, &["secs", "freq", "amp", "wav"]).unwrap_or_else(|e| usage(&e));
    let secs: u64 = match flag(&flags, "secs").and_then(|v| v.parse().ok()) {
        Some(s) if s > 0 => s,
        _ => usage("--secs N (N > 0) is required"),
    };
    let duration = Duration::from_secs(secs);
    let outcome = match flag(&flags, "wav") {
        Some(path) => {
            if flag(&flags, "freq").is_some() {
                usage("--freq and --wav exclude each other");
            }
            let gain: f32 = flag(&flags, "amp").and_then(|v| v.parse().ok()).unwrap_or(0.3);
            load_wav_mono(Path::new(path))
                .and_then(|(samples, rate)| to_render_rate(&samples, rate))
                .and_then(|clip| play_loop(&clip, gain, duration, &mut playing))
        }
        None => {
            let freq: f32 = flag(&flags, "freq").and_then(|v| v.parse().ok()).unwrap_or(1000.0);
            let amp: f32 = flag(&flags, "amp").and_then(|v| v.parse().ok()).unwrap_or(0.1);
            capture_win::WindowsAudioPlatform::new().map_err(|e| format!("platform: {e}")).and_then(|platform| {
                playing();
                platform.play_test_tone(freq, duration, amp).map_err(|e| e.to_string())
            })
        }
    };
    match outcome {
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

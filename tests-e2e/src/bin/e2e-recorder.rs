//! E2E helper: records one application's process tree through the real engine and real WASAPI capture.
//!
//! ```text
//! e2e-recorder --data-dir <dir> --pid <root pid> [--seconds N]
//! ```
//! Prints `RECORDING <id>` once the engine runs. With `--seconds` it stops cleanly after N seconds and prints
//! `STOPPED <id> <duration_ms>`; without it, it records until the test kills it (crash-recovery test).
//! Microphone is not recorded (`record_microphone = false`), so the left channel must stay silent.

#[cfg(windows)]
fn main() {
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("e2e-recorder: {e}");
            1
        }
    });
}

#[cfg(windows)]
fn run() -> Result<(), String> {
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use audio_pipeline::impls::engine::Engine;
    use audio_pipeline::impls::outbox::SqliteOutbox;
    use audio_pipeline::{AudioPlatform, EventSink, Recorder, SourceSpec, StartRequest};
    use ironmemo_e2e::{engine_config, flag, outbox_path, parse_flags, StderrSink, E2E_TONE_EXE};

    let args: Vec<String> = std::env::args().skip(1).collect();
    let flags = parse_flags(&args, &["data-dir", "pid", "seconds"])?;
    let data_dir = PathBuf::from(flag(&flags, "data-dir").ok_or("--data-dir is required")?);
    let pid: u32 = flag(&flags, "pid").ok_or("--pid is required")?.parse().map_err(|e| format!("--pid: {e}"))?;
    let seconds: Option<u64> = match flag(&flags, "seconds") {
        Some(v) => Some(v.parse().map_err(|e| format!("--seconds: {e}"))?),
        None => None,
    };
    std::fs::create_dir_all(&data_dir).map_err(|e| format!("data dir: {e}"))?;

    let platform: Arc<dyn AudioPlatform> = Arc::new(capture_win::WindowsAudioPlatform::new().map_err(|e| format!("platform: {e}"))?);
    let outbox = SqliteOutbox::open(&outbox_path(&data_dir)).map_err(|e| format!("outbox: {e}"))?;
    let events: Arc<dyn EventSink> = Arc::new(StderrSink);
    let mut engine = Engine::new(platform, Box::new(outbox), events, engine_config(&data_dir)).map_err(|e| format!("engine: {e}"))?;

    let request = StartRequest {
        source: SourceSpec::ProcessTree {
            root_pid: pid,
            root_started_at_ms: capture_win::process_start_time_ms(pid),
            exe_name: E2E_TONE_EXE.to_string(),
            label: "e2e tone".to_string(),
        },
        microphone_id: None,
        microphone_role: audio_pipeline::MicrophoneRole::Communications,
        record_microphone: false,
        consent_confirmed: true,
        notice_copied: false,
        title: Some("e2e".to_string()),
    };
    let info = engine.start(&request).map_err(|e| format!("start: {e}"))?;
    println!("RECORDING {}", info.id);
    let _ = std::io::stdout().flush();

    match seconds {
        Some(n) => {
            std::thread::sleep(Duration::from_secs(n));
            let done = engine.stop().map_err(|e| format!("stop: {e}"))?;
            println!("STOPPED {} {}", done.id, done.duration_ms);
            let _ = std::io::stdout().flush();
            Ok(())
        }
        None => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("e2e-recorder needs Windows (WASAPI)");
    std::process::exit(2);
}

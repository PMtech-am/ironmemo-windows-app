//! Crash-test harness (TEST.md §4): records from a real-time synthetic platform (microphone 440 Hz at 16 kHz
//! mono, application 1 kHz at 48 kHz stereo) into a data folder until the process is killed.
//!
//! Usage: `im-harness [DATA_DIR] [--seconds N]`. Without `DATA_DIR` the folder comes from `IRONMEMO_DATA_DIR`.
//! The journal is `DATA_DIR/outbox.sqlite3`, the segments go to `DATA_DIR/recordings`. Crashed recordings of an
//! earlier run are recovered first (like the app at start-up). Prints `RECORDING <id>` once the recording runs;
//! with `--seconds N` it stops after N seconds and prints `STOPPED <duration_ms>`, otherwise it records until
//! it is killed.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use audio_pipeline::impls::engine::Engine;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::synthetic::{Signal, SourceScript, SyntheticPlatform};
use audio_pipeline::{AppEvent, EngineConfig, EventSink, Recorder, StartRequest};

/// Events are not needed here.
struct Discard;

impl EventSink for Discard {
    fn emit(&self, _event: AppEvent) {}
}

struct Args {
    data_dir: PathBuf,
    seconds: Option<u64>,
}

fn parse_args() -> Result<Args, String> {
    let mut data_dir = None;
    let mut seconds = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--seconds" {
            let value = args.next().ok_or("--seconds needs a value")?;
            let n = value.to_string_lossy().parse::<u64>().map_err(|e| format!("--seconds: {e}"))?;
            seconds = Some(n);
        } else if data_dir.is_none() {
            data_dir = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument {}", arg.to_string_lossy()));
        }
    }
    let data_dir = match data_dir {
        Some(dir) => dir,
        None => std::env::var_os("IRONMEMO_DATA_DIR").map(PathBuf::from).ok_or("pass a data folder or set IRONMEMO_DATA_DIR")?,
    };
    Ok(Args { data_dir, seconds })
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    std::fs::create_dir_all(&args.data_dir).map_err(|e| format!("data folder: {e}"))?;
    let platform = SyntheticPlatform::builder()
        .real_time()
        .microphone(SourceScript::new(Signal::Sine { freq_hz: 440.0, amplitude: 0.5 }, 16_000, 1))
        .app(SourceScript::new(Signal::Sine { freq_hz: 1_000.0, amplitude: 0.5 }, 48_000, 2))
        .build();
    let config = EngineConfig {
        recordings_dir: args.data_dir.join("recordings"),
        database_path: args.data_dir.join("outbox.sqlite3"),
        ..EngineConfig::default()
    };
    let outbox = SqliteOutbox::open(&config.database_path).map_err(|e| format!("journal: {e}"))?;
    let mut engine = Engine::new(Arc::new(platform), Box::new(outbox), Arc::new(Discard), config).map_err(|e| format!("engine: {e}"))?;
    engine.recover().map_err(|e| format!("recover: {e}"))?;
    let info = engine
        .start(&StartRequest {
            source: SyntheticPlatform::app_spec(),
            microphone_id: None,
            microphone_role: audio_pipeline::MicrophoneRole::Communications,
            record_microphone: true,
            consent_confirmed: true,
            notice_copied: false,
            title: Some("Harness".to_string()),
        })
        .map_err(|e| format!("start: {e}"))?;
    let mut stdout = std::io::stdout();
    writeln!(stdout, "RECORDING {}", info.id).and_then(|()| stdout.flush()).map_err(|e| format!("stdout: {e}"))?;
    match args.seconds {
        Some(n) => {
            std::thread::sleep(Duration::from_secs(n));
            let done = engine.stop().map_err(|e| format!("stop: {e}"))?;
            writeln!(stdout, "STOPPED {}", done.duration_ms).and_then(|()| stdout.flush()).map_err(|e| format!("stdout: {e}"))?;
            Ok(())
        }
        None => loop {
            std::thread::sleep(Duration::from_secs(1));
        },
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("im-harness: {message}");
            ExitCode::FAILURE
        }
    }
}

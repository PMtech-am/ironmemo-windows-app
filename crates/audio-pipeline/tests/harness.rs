//! Crash safety (TEST.md §4): a recording process killed without warning (TerminateProcess through the
//! `Child` handle) loses at most `MAX_CRASH_LOSS_MS` of audio; the next start repairs and keeps the rest.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::Engine;
use audio_pipeline::impls::export::decode_recording;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::synthetic::{SourceScript, SyntheticPlatform};
use audio_pipeline::{Outbox, Recorder, RecordingState, MAX_CRASH_LOSS_MS};
use common::*;

/// Kills the child on every exit path of the test (only this saved handle, never by name).
struct KillOnDrop(Option<Child>);

impl KillOnDrop {
    fn kill_now(&mut self) {
        if let Some(mut child) = self.0.take() {
            child.kill().expect("kill the harness");
            child.wait().expect("reap the harness");
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_harness(data_dir: &std::path::Path) -> Child {
    let start = || {
        Command::new(env!("CARGO_BIN_EXE_im-harness"))
            .arg(data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
    };
    match start() {
        Ok(child) => child,
        // A freshly linked executable can be held briefly by an antivirus scan: one retry.
        Err(_) => {
            thread::sleep(Duration::from_secs(2));
            start().expect("start im-harness")
        }
    }
}

#[test]
fn harness_crash_recovery_loses_at_most_5s() {
    let dir = temp_dir("harness");
    let mut child = spawn_harness(dir.path());
    let stdout = child.stdout.take().expect("harness stdout");
    let mut guard = KillOnDrop(Some(child));

    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let _ = tx.send(lines.next());
        // Keep draining so the harness never blocks on a full pipe.
        for _ in lines {}
    });
    let first = rx.recv_timeout(Duration::from_secs(60)).expect("the harness reports within 60 s");
    let started = Instant::now();
    let line = first.expect("a line").expect("readable output");
    let id = line.strip_prefix("RECORDING ").expect("RECORDING <id>").trim().to_string();
    assert!(!id.is_empty());

    thread::sleep(Duration::from_secs(8));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    guard.kill_now();
    reader.join().expect("stdout reader");

    // Next start on the same data folder: recover() repairs the torn segment and marks the recording.
    let platform = Arc::new(
        SyntheticPlatform::builder()
            .unpaced()
            .microphone(SourceScript::new(sine(440.0), 16_000, 1))
            .app(SourceScript::new(sine(1_000.0), 48_000, 2))
            .build(),
    );
    let mut cfg = config(dir.path());
    cfg.segment_seconds = 30;
    let outbox = SqliteOutbox::open(&cfg.database_path).expect("journal");
    let events = Arc::new(Collector::default());
    let mut engine = Engine::new(platform, Box::new(outbox), events, cfg.clone()).expect("engine");
    let recovered = engine.recover().expect("recover");
    let rec = recovered.iter().find(|r| r.id == id).expect("the killed recording is recovered");
    assert_eq!(rec.state, RecordingState::Interrupted);
    assert!(rec.last_error.is_some(), "the user is told what happened");
    assert!(
        rec.duration_ms + MAX_CRASH_LOSS_MS >= elapsed_ms,
        "recovered {} ms of {elapsed_ms} ms recorded before the kill (allowed loss {MAX_CRASH_LOSS_MS} ms)",
        rec.duration_ms
    );
    assert!(rec.duration_ms <= elapsed_ms + 2_000, "no invented audio: {} ms vs {elapsed_ms} ms", rec.duration_ms);

    // Everything kept is sealed, hashed and decodes with the right channels.
    let check = SqliteOutbox::open(&cfg.database_path).expect("journal");
    let segments = check.segments(&id).expect("segments");
    assert!(!segments.is_empty() && segments.iter().all(|s| s.sealed && s.sha256_hex.is_some()));
    let pcm = decode_recording(&check, &id).expect("the repaired recording decodes");
    assert_eq!(pcm.len() as u64 / 2 / 48, rec.duration_ms, "decodes to the recovered duration");
    let (l, r) = (channel(&pcm, 0), channel(&pcm, 1));
    let end = rec.duration_ms as f32 / 1_000.0;
    assert!(tone(window(&l, 0.5, end - 0.5), 440.0, 48_000.0) > 0.3, "microphone kept");
    assert!(tone(window(&r, 0.5, end - 0.5), 1_000.0, 48_000.0) > 0.3, "application kept");
    // A second recover finds nothing left to repair.
    assert!(engine.recover().expect("recover again").iter().all(|r| r.id != id));
}

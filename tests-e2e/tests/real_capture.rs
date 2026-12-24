#![cfg(windows)]
//! Real-audio end-to-end tests: a child process (`e2e-tone`) plays 1 kHz through this PC's default output, the
//! `e2e-recorder` child records that process tree through the real engine and real WASAPI process loopback, and
//! the test decodes the Ogg Opus result from the outbox. Every test is `#[ignore]` because it plays sound through
//! the speakers; run them with `cargo test -p ironmemo-e2e -- --ignored --test-threads=1`.
//! Children are stopped only through their own `Child` handles (TerminateProcess), never by image name.

use std::f64::consts::PI;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::Engine;
use audio_pipeline::impls::export::decode_recording;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::{
    AudioPlatform, EventSink, Outbox, Recorder, RecordingState, CHANNEL_MIC, CHANNEL_REMOTE, PIPELINE_SAMPLE_RATE,
};
use ironmemo_e2e::speech::{best_cyclic_correlation, load_wav_mono, rms_envelope, speech_fixture};
use ironmemo_e2e::{engine_config, outbox_path, StderrSink};
use realfft::RealFftPlanner;

/// Tests write only below the project's temp folder (TEST.md §1).
const TEMP_ROOT: &str = r"D:\CLAUDE PROJECT\Temp\ironmemo-win\e2e";

/// Kills and reaps a child through its own handle when dropped.
struct Reaped(Option<Child>);

impl Reaped {
    fn id(&self) -> u32 {
        self.0.as_ref().map(Child::id).unwrap_or(0)
    }

    /// Terminate through the saved handle and wait; returns once the process is gone.
    fn kill_now(&mut self) {
        if let Some(mut child) = self.0.take() {
            child.kill().expect("terminate the recorder through its handle");
            child.wait().expect("reap the recorder");
        }
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn data_dir(prefix: &str) -> tempfile::TempDir {
    std::fs::create_dir_all(TEMP_ROOT).expect("create the e2e temp root");
    tempfile::Builder::new().prefix(prefix).tempdir_in(TEMP_ROOT).expect("create a test data dir")
}

fn lines_of(stdout: ChildStdout) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn wait_for(rx: &Receiver<String>, prefix: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line.starts_with(prefix) => return line,
            Ok(_) => continue,
            Err(e) => panic!("no line starting with {prefix:?} within {timeout:?}: {e}"),
        }
    }
}

/// Child stderr goes to a log file in the test data dir, so it never interleaves with libtest's result lines.
fn log_file(dir: &Path, name: &str) -> Stdio {
    Stdio::from(std::fs::File::create(dir.join(name)).expect("create a child log file"))
}

/// Start the player helper with `args` and wait until it reports that it plays.
fn spawn_player(args: &[&str], dir: &Path) -> (Reaped, Receiver<String>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_e2e-tone"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(log_file(dir, "player-stderr.log"))
        .spawn()
        .expect("spawn e2e-tone");
    let rx = lines_of(child.stdout.take().expect("player stdout"));
    let player = Reaped(Some(child));
    wait_for(&rx, "PLAYING", Duration::from_secs(15));
    std::thread::sleep(Duration::from_millis(500));
    (player, rx)
}

/// Start the tone helper: 1 kHz at amplitude 0.1 (TEST.md).
fn spawn_tone(secs: u32, dir: &Path) -> (Reaped, Receiver<String>) {
    spawn_player(&["--secs", &secs.to_string(), "--freq", "1000", "--amp", "0.1"], dir)
}

/// Record `pid` for `seconds` through the helper recorder (clean stop); returns the recording id and its duration.
fn record_for(dir: &Path, pid: u32, seconds: u32) -> (String, u64) {
    let out = Command::new(env!("CARGO_BIN_EXE_e2e-recorder"))
        .arg("--data-dir")
        .arg(dir)
        .args(["--pid", &pid.to_string(), "--seconds", &seconds.to_string()])
        .output()
        .expect("run e2e-recorder");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "e2e-recorder failed: {stdout}");
    let stopped = stdout.lines().find(|l| l.starts_with("STOPPED ")).expect("STOPPED line");
    let parts: Vec<&str> = stopped.split_whitespace().collect();
    let id = parts.get(1).expect("recording id").to_string();
    let duration_ms: u64 = parts.get(2).expect("duration").parse().expect("duration is a number");
    (id, duration_ms)
}

struct ChannelStats {
    rms: f64,
    peak_hz: f64,
}

/// RMS and spectral peak of one channel of interleaved stereo, skipping the first `skip_s` seconds and the last 0.5 s.
fn analyze(interleaved: &[f32], channel: usize, skip_s: f64) -> ChannelStats {
    let rate = f64::from(PIPELINE_SAMPLE_RATE);
    let samples: Vec<f32> = interleaved.iter().skip(channel).step_by(2).copied().collect();
    let skip = (skip_s * rate) as usize;
    let tail = (0.5 * rate) as usize;
    assert!(samples.len() > skip + tail + rate as usize, "recording too short: {} frames", samples.len());
    let body = &samples[skip..samples.len() - tail];
    let n = body.len();
    let rms = (body.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / n as f64).sqrt();
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut input: Vec<f64> = body
        .iter()
        .enumerate()
        .map(|(i, &s)| f64::from(s) * (0.5 - 0.5 * (2.0 * PI * i as f64 / (n - 1) as f64).cos()))
        .collect();
    let mut spectrum = fft.make_output_vec();
    fft.process(&mut input, &mut spectrum).expect("fft");
    let mut best = (0usize, 0.0f64);
    for (i, c) in spectrum.iter().enumerate().skip(1) {
        let power = c.norm_sqr();
        if power > best.1 {
            best = (i, power);
        }
    }
    ChannelStats { rms, peak_hz: best.0 as f64 * rate / n as f64 }
}

fn decoded_ms(interleaved: &[f32]) -> u64 {
    (interleaved.len() as u64 / 2) * 1000 / u64::from(PIPELINE_SAMPLE_RATE)
}

fn open_outbox(dir: &Path) -> SqliteOutbox {
    SqliteOutbox::open(&outbox_path(dir)).expect("open the outbox")
}

#[test]
#[ignore = "plays a 1 kHz tone through this PC's speakers and records it through real WASAPI process loopback"]
fn e2e_real_capture_records_child_tone_in_right_channel() {
    let dir = data_dir("graceful-");
    let (tone, _tone_lines) = spawn_tone(30, dir.path());
    let (id, duration_ms) = record_for(dir.path(), tone.id(), 12);
    drop(tone);
    assert!((11_000..=13_500).contains(&duration_ms), "duration {duration_ms} ms for a 12 s recording");

    let outbox = open_outbox(dir.path());
    let info = outbox.get_recording(&id).expect("query the recording").expect("recording row exists");
    assert!(matches!(info.state, RecordingState::SavedLocal | RecordingState::Queued), "state {:?}", info.state);
    let segments = outbox.segments(&id).expect("segments");
    assert!(segments.len() >= 2, "expected at least 2 segments of 10 s, got {}", segments.len());
    assert!(segments.iter().all(|s| s.sealed), "every segment is sealed after Stop");

    let pcm = decode_recording(&outbox, &id).expect("decode the recording");
    let remote = analyze(&pcm, CHANNEL_REMOTE, 1.0);
    let mic = analyze(&pcm, CHANNEL_MIC, 1.0);
    eprintln!(
        "decoded {} ms; remote rms {:.5} peak {:.2} Hz; mic rms {:.6}; VAD speech {:?} ms (a pure tone)",
        decoded_ms(&pcm),
        remote.rms,
        remote.peak_hz,
        mic.rms,
        info.speech_ms
    );
    assert!(remote.rms > 0.01, "remote channel rms {:.6} is not above 0.01", remote.rms);
    assert!((remote.peak_hz - 1000.0).abs() <= 2.0, "remote peak {:.2} Hz is not 1000 +- 2 Hz", remote.peak_hz);
    assert!(mic.rms < 1e-3, "microphone was not recorded, yet the left channel has rms {:.6}", mic.rms);
}

#[test]
#[ignore = "plays a 1 kHz tone through this PC's speakers, kills the recorder mid-recording and recovers it"]
fn e2e_real_capture_crash_recovery_loses_at_most_5s() {
    let dir = data_dir("crash-");
    let (tone, _tone_lines) = spawn_tone(40, dir.path());
    let mut child = Command::new(env!("CARGO_BIN_EXE_e2e-recorder"))
        .arg("--data-dir")
        .arg(dir.path())
        .args(["--pid", &tone.id().to_string()])
        .stdout(Stdio::piped())
        .stderr(log_file(dir.path(), "recorder-stderr.log"))
        .spawn()
        .expect("spawn e2e-recorder");
    let rx = lines_of(child.stdout.take().expect("recorder stdout"));
    let mut recorder = Reaped(Some(child));
    let line = wait_for(&rx, "RECORDING ", Duration::from_secs(20));
    let started = Instant::now();
    let id = line["RECORDING ".len()..].trim().to_string();
    std::thread::sleep(Duration::from_secs(8));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    recorder.kill_now();
    drop(tone);

    let platform: Arc<dyn AudioPlatform> =
        Arc::new(capture_win::WindowsAudioPlatform::new().expect("open the WASAPI platform"));
    let events: Arc<dyn EventSink> = Arc::new(StderrSink);
    let mut engine =
        Engine::new(platform, Box::new(open_outbox(dir.path())), events, engine_config(dir.path())).expect("engine");
    let recovered = engine.recover().expect("recover");
    let rec = recovered.iter().find(|r| r.id == id).expect("the killed recording is recovered").clone();
    drop(engine);
    assert_eq!(rec.state, RecordingState::Interrupted);

    let outbox = open_outbox(dir.path());
    let pcm = decode_recording(&outbox, &id).expect("decode the recovered recording");
    let audio_ms = decoded_ms(&pcm).min(rec.duration_ms);
    let loss_ms = elapsed_ms.saturating_sub(audio_ms);
    eprintln!(
        "recorded for {elapsed_ms} ms before the kill; recovered duration {} ms, decoded {} ms; loss {loss_ms} ms",
        rec.duration_ms,
        decoded_ms(&pcm)
    );
    assert!(loss_ms <= 5_000, "lost {loss_ms} ms, the limit is 5000 ms");
    let remote = analyze(&pcm, CHANNEL_REMOTE, 1.0);
    eprintln!("recovered remote rms {:.5} peak {:.2} Hz", remote.rms, remote.peak_hz);
    assert!(remote.rms > 0.01, "recovered remote channel rms {:.6} is not above 0.01", remote.rms);
    assert!((remote.peak_hz - 1000.0).abs() <= 2.0, "recovered remote peak {:.2} Hz", remote.peak_hz);
}

#[test]
#[ignore = "plays a synthetic speech clip through this PC's speakers and records it through real WASAPI process loopback"]
fn e2e_real_capture_records_child_speech_and_detects_it() {
    let dir = data_dir("speech-");
    let fixture = speech_fixture();
    let fixture_arg = fixture.to_str().expect("the fixture path is UTF-8").to_string();
    let (player, _player_lines) = spawn_player(&["--secs", "30", "--wav", &fixture_arg, "--amp", "0.3"], dir.path());
    let (id, duration_ms) = record_for(dir.path(), player.id(), 12);
    drop(player);
    assert!((11_000..=13_500).contains(&duration_ms), "duration {duration_ms} ms for a 12 s recording");

    let outbox = open_outbox(dir.path());
    let info = outbox.get_recording(&id).expect("query the recording").expect("recording row exists");
    let speech_ms = info.speech_ms.expect("VAD is on, so the recording carries a speech map");
    let pcm = decode_recording(&outbox, &id).expect("decode the recording");
    let rate = PIPELINE_SAMPLE_RATE as usize;
    let remote: Vec<f32> = pcm.iter().skip(CHANNEL_REMOTE).step_by(2).copied().collect();
    assert!(remote.len() > 3 * rate, "recording too short: {} frames", remote.len());
    let body = &remote[rate..remote.len() - rate / 2];
    let remote_rms = (body.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / body.len() as f64).sqrt();
    // The clip loops without gaps, so the captured 20 ms RMS envelope must match the clip's envelope at one lag.
    let (clip, clip_rate) = load_wav_mono(&fixture).expect("load the clip");
    let reference = rms_envelope(&clip, (clip_rate / 50) as usize);
    let (correlation, lag) = best_cyclic_correlation(&rms_envelope(body, rate / 50), &reference);
    let mic = analyze(&pcm, CHANNEL_MIC, 1.0);
    eprintln!(
        "decoded {} ms; VAD speech {speech_ms} ms; remote rms {remote_rms:.5}; envelope correlation {correlation:.3} at lag {} ms; mic rms {:.6}",
        decoded_ms(&pcm),
        lag * 20,
        mic.rms
    );
    assert!(remote_rms > 0.005, "remote channel rms {remote_rms:.6} is not above 0.005");
    assert!(correlation >= 0.7, "the remote channel does not follow the played clip (envelope correlation {correlation:.3})");
    assert!(speech_ms >= 6_000, "the engine VAD found only {speech_ms} ms of speech in 12 s of looped speech");
    assert!(mic.rms < 1e-3, "microphone was not recorded, yet the left channel has rms {:.6}", mic.rms);
}

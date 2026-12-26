//! Hardware tests on this PC's real audio stack (WASAPI). They play a 1 kHz tone at amplitude 0.1 through
//! the default output, so every test is `#[ignore]`d; run them serially:
//!
//! `cargo test -p capture-win --locked -- --ignored --test-threads=1`
//!
//! Helper processes are `tone-player` children: each one is killed and reaped through its own `Child`
//! handle when its guard drops, and sits in a Job Object with KILL_ON_JOB_CLOSE so that it also dies if the
//! test process itself is torn down.
//!
//! Set `CAPTURE_WIN_EVIDENCE_DIR` to also write the captured loopback audio as 32-bit float WAV files
//! (never microphone audio).
#![cfg(windows)]

use std::ffi::c_void;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio_pipeline::{AudioPlatform, CaptureSource, PipelineError, SourceHealth, SourceSpec};
use capture_win::{process_start_time_ms, WindowsAudioPlatform};
use realfft::RealFftPlanner;
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

const TONE_HZ: f64 = 1_000.0;
const TONE_AMPLITUDE: &str = "0.1";
/// RMS of that tone as the player renders it (amplitude 0.1).
const TONE_RMS: f64 = 0.1 * std::f64::consts::FRAC_1_SQRT_2;
const HELPER_EXE: &str = "tone-player.exe";
const READY_TIMEOUT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------------
// Helper processes
// ---------------------------------------------------------------------------------------------------

/// A Job Object that kills its processes when the last handle closes.
fn kill_on_close_job(child: &Child) -> Option<OwnedHandle> {
    // SAFETY: plain object creation; the handle is owned right away.
    let raw = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.ok()?;
    // SAFETY: `raw` is a fresh handle owned by nobody else.
    let job = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` is a properly sized structure that outlives the call.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast::<c_void>(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .ok()?;
    // SAFETY: both handles are alive for the duration of the call.
    unsafe { AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(child.as_raw_handle())) }.ok()?;
    Some(job)
}

/// A running `tone-player` child with its stdout lines and stderr text.
struct Helper {
    child: Child,
    _job: Option<OwnedHandle>,
    lines: Receiver<String>,
    stderr: Option<JoinHandle<String>>,
    what: String,
}

impl Helper {
    fn spawn(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tone-player"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tone-player");
        let job = kill_on_close_job(&child);
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut stderr_pipe = child.stderr.take().expect("piped stderr");
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr_pipe.read_to_string(&mut text);
            text
        });
        Self { child, _job: job, lines, stderr: Some(stderr), what: args.join(" ") }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Kill (if still running) and reap the child through its own handle.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn stderr_text(&mut self) -> String {
        self.kill();
        self.stderr.take().and_then(|h| h.join().ok()).unwrap_or_default()
    }

    /// Wait for the first stdout line starting with one of `prefixes`.
    fn wait_line(&mut self, prefixes: &[&str], timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if prefixes.iter().any(|p| line.starts_with(p)) => return line,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    let err = self.stderr_text();
                    panic!("tone-player {}: no {prefixes:?} line within {timeout:?}; stderr: {err}", self.what);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let err = self.stderr_text();
                    panic!("tone-player {}: output ended before {prefixes:?}; stderr: {err}", self.what);
                }
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A child playing the 1 kHz tone for `secs` seconds, already audible when this returns.
fn start_player(secs: u32) -> Helper {
    let secs = secs.to_string();
    let mut player = Helper::spawn(&["play", "--freq", "1000", "--amp", TONE_AMPLITUDE, "--secs", &secs]);
    let line = player.wait_line(&["PLAYING"], READY_TIMEOUT);
    assert_eq!(line, format!("PLAYING pid={}", player.pid()));
    player
}

/// A child rendering digital silence (active audio session, no sound) for `secs` seconds.
fn start_idle(secs: u32) -> Helper {
    let secs = secs.to_string();
    let mut idle = Helper::spawn(&["idle", "--secs", &secs]);
    let line = idle.wait_line(&["IDLE"], READY_TIMEOUT);
    assert_eq!(line, format!("IDLE pid={}", idle.pid()));
    idle
}

// ---------------------------------------------------------------------------------------------------
// Capture and analysis
// ---------------------------------------------------------------------------------------------------

fn platform() -> WindowsAudioPlatform {
    WindowsAudioPlatform::new().expect("WindowsAudioPlatform::new")
}

fn process_spec(pid: u32) -> SourceSpec {
    SourceSpec::ProcessTree {
        root_pid: pid,
        root_started_at_ms: process_start_time_ms(pid),
        exe_name: HELPER_EXE.into(),
        label: "tone-player".into(),
    }
}

fn system_output_spec() -> SourceSpec {
    SourceSpec::SystemOutput { device_id: None, label: "System output".into() }
}

#[derive(Debug, Default)]
struct Captured {
    channels: u16,
    sample_rate: u32,
    samples: Vec<f32>,
    blocks: usize,
    silent_blocks: usize,
    timestamp_errors: usize,
    discontinuities: usize,
    /// `now_ns()` at receipt minus the block's end time, in ms (min, max).
    delivery_ms: Option<(f64, f64)>,
}

impl Captured {
    fn seconds(&self) -> f64 {
        if self.channels == 0 || self.sample_rate == 0 {
            return 0.0;
        }
        (self.samples.len() / usize::from(self.channels)) as f64 / f64::from(self.sample_rate)
    }

    fn mono(&self) -> Vec<f32> {
        let channels = usize::from(self.channels.max(1));
        self.samples.chunks_exact(channels).map(|frame| frame.iter().sum::<f32>() / channels as f32).collect()
    }

    fn summary(&self) -> String {
        format!(
            "{} Hz x{} ch, {} blocks ({} silent, {} timestamp errors, {} discontinuities), {:.2} s, delivery {:?} ms",
            self.sample_rate,
            self.channels,
            self.blocks,
            self.silent_blocks,
            self.timestamp_errors,
            self.discontinuities,
            self.seconds(),
            self.delivery_ms.map(|(a, b)| (a.round(), b.round()))
        )
    }
}

/// Read blocks for `duration`; every block must match the source format and move the clock forward.
fn capture_for(platform: &WindowsAudioPlatform, source: &mut dyn CaptureSource, duration: Duration) -> Captured {
    let format = source.format();
    let mut captured = Captured { channels: format.channels, sample_rate: format.sample_rate, ..Captured::default() };
    let mut last_start: Option<u64> = None;
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        match source.read(Duration::from_millis(100)) {
            Ok(Some(block)) => {
                let received = platform.now_ns();
                assert_eq!(block.channels, format.channels, "block channels");
                assert_eq!(block.sample_rate, format.sample_rate, "block rate");
                assert_eq!(block.samples.len() % usize::from(block.channels), 0, "whole frames only");
                assert!(block.samples.iter().all(|s| (-1.0..=1.0).contains(s)), "samples in [-1, 1]");
                if let Some(previous) = last_start {
                    assert!(block.timestamp_ns > previous, "timestamps increase: {previous} then {}", block.timestamp_ns);
                }
                last_start = Some(block.timestamp_ns);
                let end_ns = block.timestamp_ns + block.duration().as_nanos() as u64;
                let delivery = (received as f64 - end_ns as f64) / 1e6;
                captured.delivery_ms = Some(match captured.delivery_ms {
                    None => (delivery, delivery),
                    Some((lo, hi)) => (lo.min(delivery), hi.max(delivery)),
                });
                captured.blocks += 1;
                captured.silent_blocks += usize::from(block.flags.silent);
                captured.timestamp_errors += usize::from(block.flags.timestamp_error);
                captured.discontinuities += usize::from(block.flags.discontinuity);
                captured.samples.extend_from_slice(&block.samples);
            }
            Ok(None) => {}
            Err(error) => panic!("read failed: {error} ({error:?})"),
        }
    }
    captured
}

fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / samples.len() as f64).sqrt()
}

/// Frequency of the strongest spectral peak (Hann window, largest power-of-two window up to 65536 points
/// from the middle of the signal, parabolic interpolation on the log magnitude) and the share of the
/// spectrum's energy within 20 Hz of it.
fn spectral_peak(samples: &[f32], sample_rate: u32) -> (f64, f64) {
    let mut n = 1_usize << 16;
    while n > samples.len() {
        n >>= 1;
    }
    assert!(n >= 8_192, "only {} samples to analyse", samples.len());
    let start = (samples.len() - n) / 2;
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n);
    let mut input = fft.make_input_vec();
    for (i, (slot, &sample)) in input.iter_mut().zip(&samples[start..start + n]).enumerate() {
        let hann = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos();
        *slot = f64::from(sample) * hann;
    }
    let mut spectrum = fft.make_output_vec();
    fft.process(&mut input, &mut spectrum).expect("fft");
    let magnitude: Vec<f64> = spectrum.iter().map(|c| c.norm()).collect();
    // Bin 0 (DC) is left out of the search.
    let (k, _) = magnitude[1..].iter().enumerate().fold((1, 0.0_f64), |best, (i, &m)| if m > best.1 { (i + 1, m) } else { best });
    let offset = if k + 1 < magnitude.len() {
        let (a, b, c) = (magnitude[k - 1].max(1e-30).ln(), magnitude[k].max(1e-30).ln(), magnitude[k + 1].max(1e-30).ln());
        let denominator = a - 2.0 * b + c;
        if denominator.abs() > f64::EPSILON {
            0.5 * (a - c) / denominator
        } else {
            0.0
        }
    } else {
        0.0
    };
    let bin_hz = f64::from(sample_rate) / n as f64;
    let peak_hz = (k as f64 + offset) * bin_hz;
    let total: f64 = magnitude[1..].iter().map(|m| m * m).sum();
    let band = (20.0 / bin_hz).ceil() as usize;
    let near: f64 = magnitude[k.saturating_sub(band).max(1)..(k + band + 1).min(magnitude.len())].iter().map(|m| m * m).sum();
    (peak_hz, if total > 0.0 { near / total } else { 0.0 })
}

/// Optional evidence: the captured loopback audio as a float WAV in `CAPTURE_WIN_EVIDENCE_DIR`.
fn save_evidence(name: &str, captured: &Captured) {
    let Some(dir) = std::env::var_os("CAPTURE_WIN_EVIDENCE_DIR").map(PathBuf::from) else { return };
    std::fs::create_dir_all(&dir).expect("evidence dir");
    let spec = hound::WavSpec {
        channels: captured.channels,
        sample_rate: captured.sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let path = dir.join(format!("{name}.wav"));
    let mut writer = hound::WavWriter::create(&path, spec).expect("create evidence wav");
    for &sample in &captured.samples {
        writer.write_sample(sample).expect("write evidence sample");
    }
    writer.finalize().expect("finish evidence wav");
    println!("evidence: {}", path.display());
}

/// Assert that the capture carries the 1 kHz tone.
fn assert_tone(what: &str, captured: &Captured) -> (f64, f64, f64) {
    assert_tone_above(what, captured, 0.01)
}

/// Assert that the capture carries the 1 kHz tone with an RMS above `floor`.
fn assert_tone_above(what: &str, captured: &Captured, floor: f64) -> (f64, f64, f64) {
    let mono = captured.mono();
    let level = rms(&mono);
    let (peak_hz, purity) = spectral_peak(&mono, captured.sample_rate);
    println!("{what}: {}; rms={level:.5} peak={peak_hz:.2} Hz purity={purity:.4}", captured.summary());
    assert!(captured.seconds() > 2.5, "{what}: only {:.2} s of audio in 3 s", captured.seconds());
    assert!(level > floor, "{what}: rms {level} is not above {floor}");
    assert!((peak_hz - TONE_HZ).abs() <= 2.0, "{what}: spectral peak at {peak_hz:.2} Hz, not 1000 +- 2 Hz");
    (level, peak_hz, purity)
}

// ---------------------------------------------------------------------------------------------------
// Tests required by gate G2
// ---------------------------------------------------------------------------------------------------

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn process_loopback_captures_child_tone() {
    let platform = platform();
    let player = start_player(15);
    let spec = process_spec(player.pid());
    let mut source = platform.open(&spec).expect("open process loopback");
    assert_eq!(source.spec(), &spec);
    source.start().expect("start");
    source.start().expect("a second start is a no-op");
    let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(3));
    let health = source.health();
    source.stop().expect("stop");
    source.stop().expect("a second stop is fine");
    assert!(matches!(source.read(Duration::from_millis(10)), Err(PipelineError::InvalidState(_))));
    save_evidence("process_loopback_captures_child_tone", &captured);
    let (_, _, purity) = assert_tone("process loopback", &captured);
    assert!(purity > 0.9, "process loopback holds other sounds: purity {purity:.4}");
    assert_eq!(health, SourceHealth::Ok);
    let (lo, hi) = captured.delivery_ms.expect("blocks were received");
    assert!(lo > -50.0 && hi < 1_000.0, "block times are not on the now_ns clock: delivery {lo:.1}..{hi:.1} ms");
}

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn process_loopback_isolates_silent_child() {
    let platform = platform();
    let idle = start_idle(15);
    let player = start_player(15);
    let mut silent_source = platform.open(&process_spec(idle.pid())).expect("open idle child");
    let mut tone_source = platform.open(&process_spec(player.pid())).expect("open playing child");
    silent_source.start().expect("start idle capture");
    tone_source.start().expect("start tone capture");
    let window = Duration::from_secs(3);
    let (silent, tone) = std::thread::scope(|scope| {
        let silent = scope.spawn(|| capture_for(&platform, silent_source.as_mut(), window));
        let tone = scope.spawn(|| capture_for(&platform, tone_source.as_mut(), window));
        (silent.join().expect("idle capture thread"), tone.join().expect("tone capture thread"))
    });
    let silent_health = silent_source.health();
    silent_source.stop().expect("stop idle capture");
    tone_source.stop().expect("stop tone capture");
    // The positive control proves the tone was playing during the very same window.
    assert_tone("control capture of the playing child", &tone);
    let level = rms(&silent.mono());
    println!("idle child: {}; rms={level:.8}", silent.summary());
    assert!(silent.seconds() > 2.5, "the idle child's capture must keep delivering (zero) blocks: {:.2} s", silent.seconds());
    assert!(level < 1e-4, "idle child capture rms {level} is not below 1e-4: the playing child leaked in");
    assert_eq!(silent_health, SourceHealth::Ok, "a quiet session must not look like protected audio");
}

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn dead_pid_is_rejected() {
    let platform = platform();
    let mut player = start_player(10);
    let pid = player.pid();
    let started = process_start_time_ms(pid).expect("start time of the live child");
    player.kill();
    // The `Child` still holds a handle, so the PID cannot be reused yet: the process object is exited.
    for root_started_at_ms in [Some(started), None] {
        let spec = SourceSpec::ProcessTree { root_pid: pid, root_started_at_ms, exe_name: HELPER_EXE.into(), label: "tone-player".into() };
        match platform.open(&spec) {
            Err(PipelineError::SourceUnavailable(message)) => println!("exited child {pid}: {message}"),
            Err(other) => panic!("exited child {pid}: wrong error {other:?}"),
            Ok(_) => panic!("exited child {pid} was opened: it would stream zeros"),
        }
    }
    drop(player);
    // Handle closed: the PID is gone (or reused, which the start time catches).
    let spec = SourceSpec::ProcessTree {
        root_pid: pid,
        root_started_at_ms: Some(started),
        exe_name: HELPER_EXE.into(),
        label: "tone-player".into(),
    };
    match platform.open(&spec) {
        Err(PipelineError::SourceUnavailable(message)) => println!("finished child {pid}: {message}"),
        Err(other) => panic!("finished child {pid}: wrong error {other:?}"),
        Ok(_) => panic!("finished child {pid} was opened: it would stream zeros"),
    }
    // A PID that is never handed out, and a live PID whose start time does not match (reuse).
    let never = SourceSpec::ProcessTree { root_pid: 0x7FFF_FFF0, root_started_at_ms: None, exe_name: String::new(), label: "none".into() };
    assert!(matches!(platform.open(&never), Err(PipelineError::SourceUnavailable(_))));
    let own = std::process::id();
    let reused = SourceSpec::ProcessTree {
        root_pid: own,
        root_started_at_ms: process_start_time_ms(own).map(|t| t - 60_000),
        exe_name: String::new(),
        label: "reused".into(),
    };
    assert!(matches!(platform.open(&reused), Err(PipelineError::SourceUnavailable(_))));
}

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn exited_target_reports_health() {
    let platform = platform();
    let mut player = start_player(20);
    let mut source = platform.open(&process_spec(player.pid())).expect("open process loopback");
    source.start().expect("start");
    let before = capture_for(&platform, source.as_mut(), Duration::from_millis(500));
    assert!(before.blocks > 0, "no blocks before the target exits");
    assert_eq!(source.health(), SourceHealth::Ok);
    player.kill();
    let killed = Instant::now();
    let mut reported = None;
    while killed.elapsed() < Duration::from_secs(2) {
        if source.health() == SourceHealth::TargetExited {
            reported = Some(killed.elapsed());
            break;
        }
        // Keep draining: the stream itself goes on (with zeros) after the target is gone.
        source.read(Duration::from_millis(50)).expect("reading after the target exits is not an error");
    }
    let elapsed = reported.unwrap_or_else(|| panic!("health is {:?} 2 s after the target was killed", source.health()));
    println!("TargetExited reported {} ms after the kill", elapsed.as_millis());
    assert!(matches!(source.start(), Ok(())), "start on a started source stays a no-op");
    source.stop().expect("stop");
}

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn device_loopback_captures_tone() {
    let platform = platform();
    let player = start_player(15);
    let spec = system_output_spec();
    let mut source = platform.open(&spec).expect("open system output loopback");
    source.start().expect("start");
    let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(3));
    let health = source.health();
    source.stop().expect("stop");
    drop(player);
    save_evidence("device_loopback_captures_tone", &captured);
    assert_eq!(health, SourceHealth::Ok);
    assert!(captured.seconds() > 2.5, "device loopback delivered only {:.2} s in 3 s", captured.seconds());
    // The endpoint mute is applied before the loopback tap: a muted output loops back digital silence.
    // Only that exact combination is reported as not verifiable instead of failing the tone check.
    if rms(&captured.mono()) <= 0.01 && default_output_muted() == Some(true) {
        println!("device loopback while muted: {}", captured.summary());
        report_not_verifiable(
            "device_loopback_captures_tone",
            "the default output device is muted, so its loopback stream is digital silence; unmute it and run again",
        );
        return;
    }
    // The Windows volume can sit before the tap too (A09, D125): on this PC's Realtek speakers the tone came in
    // 28.8 dB below the process loopback at 14 % volume (-29.7 dB). So the floor follows the volume read here.
    let volume_db = default_output_volume_db();
    let Some(floor) = device_loopback_floor(volume_db) else {
        println!("device loopback at output volume {volume_db:?} dB: {}", captured.summary());
        report_not_verifiable(
            "device_loopback_captures_tone",
            "the default output volume is too low to tell the tone from silence; raise it and run again",
        );
        return;
    };
    let (level, _, purity) = assert_tone_above("device loopback", &captured, floor);
    assert!(purity >= 0.9, "device loopback: only {purity:.4} of the energy is near 1 kHz");
    println!("{}", volume_note(volume_db, level));
}

/// The RMS a working device loopback must exceed at the given output volume (dB, 0 = full): half the tone's level
/// after that volume, as the tap may sit after it, and never above the 0.01 of the other loopback tests. `None`
/// below 2.5e-4 (-72 dBFS, volume under about -43 dB): too faint for a verdict. No volume reading: 0.01.
fn device_loopback_floor(volume_db: Option<f32>) -> Option<f64> {
    let gain = volume_db.map_or(1.0, |db| 10f64.powf(f64::from(db.min(0.0)) / 20.0));
    let floor = (TONE_RMS * gain / 2.0).min(0.01);
    (floor >= 2.5e-4).then_some(floor)
}

/// Where the Windows volume sits for this output's loopback tap, judged from the measured tone level.
fn volume_note(volume_db: Option<f32>, level: f64) -> String {
    let Some(db) = volume_db else { return "device loopback: the output volume could not be read".to_owned() };
    let tone_db = 20.0 * (level / TONE_RMS).log10();
    let place = match ((tone_db - f64::from(db)).abs() <= 6.0, tone_db.abs() <= 6.0) {
        (true, false) => "the tap is after the Windows volume",
        (false, true) => "the tap is before the Windows volume",
        (true, true) => "the volume is too close to full to tell where the tap is",
        (false, false) => "the level matches neither side of the Windows volume",
    };
    format!("device loopback: output volume {db:.2} dB, tone {tone_db:.2} dB against the player: {place}")
}

#[test]
#[ignore = "opens the default output loopback for three seconds (nothing is played or kept); run with --ignored --test-threads=1"]
fn system_output_loopback_keeps_time_without_sound() {
    let platform = platform();
    let mut source = platform.open(&system_output_spec()).expect("open system output loopback");
    source.start().expect("start");
    let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(3));
    let health = source.health();
    source.stop().expect("stop");
    println!("system output loopback without a player: {}; rms={:.6}", captured.summary(), rms(&captured.mono()));
    assert_eq!(health, SourceHealth::Ok);
    // A silent endpoint delivers no packets at all; the stream hands out silence instead, so a recording's
    // timeline never stands still (this holds whether or not something else plays right now).
    assert!(captured.seconds() > 2.5, "only {:.2} s in 3 s", captured.seconds());
    let (lo, hi) = captured.delivery_ms.expect("blocks were received");
    assert!(lo > -50.0 && hi < 1_000.0, "block times are not on the now_ns clock: delivery {lo:.1}..{hi:.1} ms");
}

/// Mute state of the default output endpoint (read only), `None` if it cannot be read.
fn default_output_muted() -> Option<bool> {
    // SAFETY: a property read on an endpoint interface owned by the reading thread's apartment.
    read_default_output(|volume| unsafe { volume.GetMute() }.ok().map(|muted| muted.as_bool()))
}

/// Master volume of the default output endpoint in dB (0 = full; read only), `None` if it cannot be read.
fn default_output_volume_db() -> Option<f32> {
    // SAFETY: a property read on an endpoint interface owned by the reading thread's apartment.
    read_default_output(|volume| unsafe { volume.GetMasterVolumeLevel() }.ok())
}

/// Runs one read on the default output endpoint's volume interface on a short-lived MTA thread. Only `Get*`
/// calls are made: these tests never change an audio setting (D18).
fn read_default_output<T: Send + 'static>(read: fn(&IAudioEndpointVolume) -> Option<T>) -> Option<T> {
    std::thread::spawn(move || {
        // SAFETY: COM is initialised on this short-lived thread and balanced below; every COM object is
        // dropped inside the inner closure, before `CoUninitialize`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return None;
        }
        let value = (|| {
            let enumerator = wasapi::DeviceEnumerator::new().ok()?;
            let device = enumerator.get_default_device(wasapi::Direction::Render).ok()?;
            // SAFETY: activation on an endpoint owned by this thread's apartment.
            let volume: IAudioEndpointVolume = unsafe { device.as_immdevice().Activate(CLSCTX_ALL, None) }.ok()?;
            read(&volume)
        })();
        // SAFETY: balances the successful CoInitializeEx above on the same thread.
        unsafe { CoUninitialize() };
        value
    })
    .join()
    .ok()
    .flatten()
}

/// A check that this machine's state does not allow: the reason goes to the real stdout (past the test
/// harness capture) as a `SKIPPED` line, so that the G2 oracle, which runs with `--no-skip`, fails honestly
/// instead of counting a pass.
fn report_not_verifiable(test: &str, reason: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "SKIPPED: {test}: {reason}");
    let _ = out.flush();
}

fn report_unavailable_exclusive_mode(line: &str) {
    report_not_verifiable("exclusive_mode_is_reported", &format!("the default output refused exclusive mode ({line})"));
}

#[test]
#[ignore = "takes the default output in exclusive mode; run with --ignored --test-threads=1"]
fn exclusive_mode_is_reported() {
    let platform = platform();

    // 1. The device is already held exclusively: opening (or starting) loopback must say so.
    let mut holder = Helper::spawn(&["exclusive", "--secs", "8"]);
    let line = holder.wait_line(&["EXCLUSIVE-OK", "EXCLUSIVE-REFUSED", "EXCLUSIVE-ERROR"], READY_TIMEOUT);
    if line.starts_with("EXCLUSIVE-REFUSED") {
        report_unavailable_exclusive_mode(&line);
        return;
    }
    assert!(line.starts_with("EXCLUSIVE-OK"), "exclusive helper failed: {line}; stderr: {}", holder.stderr_text());
    println!("helper: {line}");
    let at_open = match platform.open(&system_output_spec()) {
        Err(PipelineError::ExclusiveMode) => "open".to_string(),
        Err(other) => panic!("opening loopback of an exclusively held device: wrong error {other:?}"),
        Ok(mut source) => match source.start() {
            Err(PipelineError::ExclusiveMode) => "start".to_string(),
            Err(other) => panic!("starting loopback of an exclusively held device: wrong error {other:?}"),
            Ok(()) => wait_for_exclusive(source.as_mut())
                .unwrap_or_else(|| panic!("loopback of an exclusively held device reports nothing: health {:?}", source.health())),
        },
    };
    println!("device already exclusive: reported at {at_open}");
    drop(holder);

    // 2. Loopback is running when another application takes the device exclusively.
    let mut source = platform.open(&system_output_spec()).expect("open loopback after the exclusive holder left");
    source.start().expect("start loopback");
    let warmup = Instant::now();
    while warmup.elapsed() < Duration::from_millis(300) {
        source.read(Duration::from_millis(50)).expect("loopback read before the takeover");
    }
    let mut taker = Helper::spawn(&["exclusive", "--secs", "8"]);
    let line = taker.wait_line(&["EXCLUSIVE-OK", "EXCLUSIVE-REFUSED", "EXCLUSIVE-ERROR"], READY_TIMEOUT);
    if line.starts_with("EXCLUSIVE-REFUSED") {
        report_unavailable_exclusive_mode(&line);
        return;
    }
    assert!(line.starts_with("EXCLUSIVE-OK"), "exclusive helper failed: {line}; stderr: {}", taker.stderr_text());
    let taken = Instant::now();
    let while_running = wait_for_exclusive(source.as_mut())
        .unwrap_or_else(|| panic!("running loopback did not report the takeover: health {:?}", source.health()));
    println!("takeover while running: reported by {while_running} after {} ms", taken.elapsed().as_millis());
    assert_eq!(source.health(), SourceHealth::ExclusiveMode);
    // Blocks captured before the takeover are still delivered; then `read` fails, and keeps failing.
    let mut queued = 0;
    loop {
        match source.read(Duration::from_millis(100)) {
            Ok(Some(_)) if queued < 1_000 => queued += 1,
            Err(PipelineError::ExclusiveMode) => break,
            other => panic!("after {queued} queued block(s): expected the exclusive-mode error, got {other:?}"),
        }
    }
    println!("{queued} block(s) captured before the takeover were delivered first");
    assert!(matches!(source.read(Duration::from_millis(10)), Err(PipelineError::ExclusiveMode)), "the error is sticky");
    source.stop().expect("stop");
}

/// Up to 3 s of reads and health probes; which of them reported exclusive mode first.
fn wait_for_exclusive(source: &mut dyn CaptureSource) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        match source.read(Duration::from_millis(100)) {
            Err(PipelineError::ExclusiveMode) => return Some("read".into()),
            Err(other) => panic!("expected an exclusive-mode report, got {other:?}"),
            Ok(_) => {
                if source.health() == SourceHealth::ExclusiveMode {
                    return Some("health".into());
                }
            }
        }
    }
    None
}

#[test]
#[ignore = "plays a 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn app_sources_list_playing_child() {
    let platform = platform();
    let player = start_player(15);
    let pid = player.pid();
    let sources = platform.list_app_sources().expect("list_app_sources");
    for source in &sources {
        println!(
            "pid={} exe={} label={:?} known={:?} processes={} session={} playing={} notes={:?}",
            source.root_pid,
            source.exe_name,
            source.label,
            source.known_app,
            source.process_count,
            source.has_audio_session,
            source.playing,
            source.notes
        );
    }
    let entry = sources.iter().find(|s| s.root_pid == pid).unwrap_or_else(|| panic!("the playing child {pid} is not a listed root"));
    assert!(entry.exe_name.eq_ignore_ascii_case(HELPER_EXE), "exe {}", entry.exe_name);
    assert_eq!(entry.label, "tone-player");
    assert!(entry.has_audio_session && entry.playing, "{entry:?}");
    assert_eq!(entry.root_started_at_ms, process_start_time_ms(pid));
    assert!(entry.process_count >= 1);
    assert!(entry.known_app.is_none());
    assert!(sources.iter().all(|s| s.root_pid != std::process::id()), "the recorder itself is never listed");
    // The picker entry opens as it is.
    let spec = SourceSpec::ProcessTree {
        root_pid: entry.root_pid,
        root_started_at_ms: entry.root_started_at_ms,
        exe_name: entry.exe_name.clone(),
        label: entry.label.clone(),
    };
    let mut source = platform.open(&spec).expect("a listed source opens");
    source.stop().expect("stop");
}

#[test]
#[ignore = "uses the real audio endpoints; run with --ignored --test-threads=1"]
fn microphones_enumerate_without_error() {
    let platform = platform();
    let microphones = platform.list_microphones().expect("list_microphones");
    println!("{} active microphone(s)", microphones.len());
    for m in &microphones {
        println!(
            "{:?}: default={} builtin={} bluetooth={} hands_free={} {} Hz x{}",
            m.name, m.is_default, m.is_builtin, m.is_bluetooth, m.is_hands_free, m.sample_rate, m.channels
        );
        assert!(!m.device_id.is_empty());
        assert!(m.sample_rate > 0 && m.channels > 0, "no mix format for {:?}", m.name);
        assert!(!m.is_hands_free || m.is_bluetooth, "hands-free implies Bluetooth: {:?}", m.name);
        assert!(!(m.is_builtin && m.is_bluetooth), "built-in and Bluetooth exclude each other: {:?}", m.name);
    }
    assert!(microphones.iter().filter(|m| m.is_default).count() <= 1, "at most one default microphone");
    let capabilities = platform.capabilities();
    println!("capabilities: {capabilities:?}");
    assert!(capabilities.os_build >= 10_240);
}

// ---------------------------------------------------------------------------------------------------
// Further checks of the same paths
// ---------------------------------------------------------------------------------------------------

#[test]
#[ignore = "plays a 1 kHz tone from the test process; run with --ignored --test-threads=1"]
fn own_process_tone_is_captured() {
    // The onboarding self-test: capture our own PID while `play_test_tone` plays from this process.
    let platform = platform();
    let own = std::process::id();
    let spec = SourceSpec::ProcessTree {
        root_pid: own,
        root_started_at_ms: process_start_time_ms(own),
        exe_name: String::new(),
        label: "self-test".into(),
    };
    let mut source = platform.open(&spec).expect("open own process");
    source.start().expect("start");
    let captured = std::thread::scope(|scope| {
        let tone = scope.spawn(|| platform.play_test_tone(1_000.0, Duration::from_millis(3_800), 0.1));
        // Leave the tone time to start before the window opens.
        std::thread::sleep(Duration::from_millis(300));
        let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(3));
        tone.join().expect("tone thread").expect("play_test_tone");
        captured
    });
    source.stop().expect("stop");
    save_evidence("own_process_tone_is_captured", &captured);
    assert_tone("own process", &captured);
    assert!(matches!(platform.play_test_tone(1_000.0, Duration::ZERO, 0.1), Err(PipelineError::InvalidArgument(_))));
}

#[test]
#[ignore = "opens the default microphone for one second (audio is not kept); run with --ignored --test-threads=1"]
fn microphone_delivers_timestamped_blocks() {
    let platform = platform();
    let spec = SourceSpec::Microphone {
        device_id: None,
        label: "default microphone".into(),
        default_role: audio_pipeline::MicrophoneRole::Communications,
    };
    let mut source = platform.open(&spec).expect("open default microphone");
    let format = source.format();
    assert!(format.sample_rate >= 8_000 && format.channels >= 1, "{format:?}");
    source.start().expect("start");
    let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(1));
    let health = source.health();
    source.stop().expect("stop");
    println!("microphone: {}", captured.summary());
    assert!(captured.seconds() > 0.7, "only {:.2} s from the microphone in 1 s", captured.seconds());
    assert_eq!(health, SourceHealth::Ok);
    let (lo, hi) = captured.delivery_ms.expect("blocks were received");
    assert!(lo > -50.0 && hi < 1_000.0, "block times are not on the now_ns clock: delivery {lo:.1}..{hi:.1} ms");
}

//! Hardware tests on this PC's real audio stack (WASAPI). They play a 1 kHz tone at amplitude 0.1 through
//! the default output, so every test is `#[ignore]`d; run them serially:
//!
//! `cargo test -p capture-win --locked -- --ignored --test-threads=1`
//!
//! The tests of the output conditions, the volume compensation, Windows ducking and the output ranking (founder
//! answers 15, 16, 18, 19, 20, 23) only read audio settings, never change one (D18). Two of them need hardware
//! this PC may lack: a communications microphone (ducking) and a second active output (ranking); they fail with
//! a plain message instead of passing without a measurement.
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio_pipeline::{AudioPlatform, CaptureSource, MicrophoneRole, PipelineError, SourceHealth, SourceSpec};
use capture_win::convert::{append_f32, PcmLayout};
use capture_win::output::{choose_output, OutputActivity, OutputCandidate};
use capture_win::{process_start_time_ms, WindowsAudioPlatform};
use realfft::RealFftPlanner;
use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, HANDLE};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eRender, EDataFlow, ERole, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE, ENDPOINT_HARDWARE_SUPPORT_VOLUME,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

const TONE_HZ: f64 = 1_000.0;
const TONE_AMPLITUDE: &str = "0.1";
/// Peak amplitude of that tone as the player renders it: its level at full volume, -20 dBFS.
const TONE_PEAK: f64 = 0.1;
/// RMS of that tone as the player renders it (amplitude 0.1).
const TONE_RMS: f64 = TONE_PEAK * std::f64::consts::FRAC_1_SQRT_2;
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
    // The source raises a tap that sits after the Windows volume by that volume (founder answer 16 B); the note below
    // takes this gain back out before it judges where the tap sits.
    let conditions = source.conditions();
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
    println!("{}", volume_note(volume_db, level, conditions.compensation_gain_db));
}

/// The RMS a working device loopback must exceed at the given output volume (dB, 0 = full): half the tone's level
/// after that volume, as the tap may sit after it, and never above the 0.01 of the other loopback tests. `None`
/// below 2.5e-4 (-72 dBFS, volume under about -43 dB): too faint for a verdict. No volume reading: 0.01.
fn device_loopback_floor(volume_db: Option<f32>) -> Option<f64> {
    let gain = volume_db.map_or(1.0, |db| 10f64.powf(f64::from(db.min(0.0)) / 20.0));
    let floor = (TONE_RMS * gain / 2.0).min(0.01);
    (floor >= 2.5e-4).then_some(floor)
}

/// Where the Windows volume sits for this output's loopback tap, judged from the measured tone level with the
/// source's own volume compensation (`gain_db`, founder answer 16 B) taken back out: the level before that gain is
/// what the tap delivered. Without it, a compensated tap after the volume would read as a tap before it.
fn volume_note(volume_db: Option<f32>, level: f64, gain_db: f32) -> String {
    let Some(db) = volume_db else { return "device loopback: the output volume could not be read".to_owned() };
    let tone_db = 20.0 * (level / TONE_RMS).log10();
    let tap_db = tone_db - f64::from(gain_db);
    let place = match ((tap_db - f64::from(db)).abs() <= 6.0, tap_db.abs() <= 6.0) {
        (true, false) => "the tap is after the Windows volume",
        (false, true) => "the tap is before the Windows volume",
        (true, true) => "the volume is too close to full to tell where the tap is",
        (false, false) => "the level matches neither side of the Windows volume",
    };
    format!(
        "device loopback: output volume {db:.2} dB, compensation {gain_db:+.2} dB, tone {tone_db:.2} dB against the player, \
         {tap_db:.2} dB before the compensation: {place}"
    )
}

#[test]
fn the_volume_note_takes_the_compensation_out() {
    // The F1 run of 2026-12-26 08:47: volume -17.26 dB, the compensated tone 0.45 dB above the player's level.
    let level = TONE_RMS * 10f64.powf(0.45 / 20.0);
    assert!(volume_note(Some(-17.26), level, 17.26).ends_with("the tap is after the Windows volume"));
    // Without the gain taken out the same level reads as a tap before the volume (what the note printed then).
    assert!(volume_note(Some(-17.26), level, 0.0).ends_with("the tap is before the Windows volume"));
    // An uncompensated tap after the volume (the 2026-12-25 run at 14 %: 28.81 dB below the player).
    assert!(volume_note(Some(-29.72), TONE_RMS * 10f64.powf(-28.81 / 20.0), 0.0).ends_with("the tap is after the Windows volume"));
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

// ---------------------------------------------------------------------------------------------------
// Output conditions, compensation, ducking and output ranking (founder answers 15, 16, 18, 19, 20, 23)
// ---------------------------------------------------------------------------------------------------

/// How long a tone level is measured.
const MEASURE_WINDOW: Duration = Duration::from_secs(2);
/// How long Windows gets to duck (or restore) the other streams after a capture stream opens (or closes).
const DUCKING_SETTLE: Duration = Duration::from_millis(1_500);
/// A drop of the tone by this much or more while the capture stream is open counts as ducking.
const DUCKING_SEEN_DB: f64 = 3.0;

/// Runs `f` on a short-lived thread with its own MTA, so the COM objects it creates never meet the harness's
/// threads.
fn in_mta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(move || {
        // SAFETY: COM is initialised on this short-lived thread and balanced below; `f` drops every COM object
        // it creates before it returns.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        assert!(hr.is_ok(), "CoInitializeEx failed: {hr:?}");
        let value = f();
        // SAFETY: balances the successful CoInitializeEx above on the same thread.
        unsafe { CoUninitialize() };
        value
    })
    .join()
    .expect("MTA helper thread")
}

/// `IMMDeviceEnumerator` straight from COM: the independent reads below use neither the wasapi crate nor
/// capture-win code.
fn device_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // SAFETY: activation of the documented MMDeviceEnumerator class on an MTA thread.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// The text of a COM-allocated string, which is freed here.
fn take_pwstr(text: PWSTR) -> Option<String> {
    // SAFETY: `text` is a NUL-terminated string COM allocated for the caller; it is read once, then freed.
    unsafe {
        let value = text.to_string().ok();
        CoTaskMemFree(Some(text.0.cast()));
        value
    }
}

/// Independent read of a Windows default endpoint: `IMMDeviceEnumerator::GetDefaultAudioEndpoint(flow, role)`.
/// `None` when Windows has no such default.
fn independent_default_id(flow: EDataFlow, role: ERole) -> Option<String> {
    in_mta(move || {
        let enumerator = device_enumerator().ok()?;
        // SAFETY: COM calls on objects created on this MTA thread.
        let id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, role).and_then(|device| device.GetId()) }.ok()?;
        take_pwstr(id)
    })
}

/// Ids of the active render endpoints (independent read).
fn active_output_ids() -> Vec<String> {
    in_mta(|| {
        let Ok(enumerator) = device_enumerator() else { return Vec::new() };
        // SAFETY: COM calls on objects created on this MTA thread.
        unsafe {
            let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return Vec::new() };
            let count = collection.GetCount().unwrap_or(0);
            (0..count).filter_map(|index| collection.Item(index).and_then(|device| device.GetId()).ok().and_then(take_pwstr)).collect()
        }
    })
}

/// Mute, master volume and hardware support of an output endpoint as Windows reports them.
#[derive(Debug, Clone, Copy)]
struct OutputState {
    muted: bool,
    volume_db: f32,
    hardware_mask: u32,
}

/// Independent read of an output's [`OutputState`]: only `Get*` calls and `QueryHardwareSupport`, nothing is
/// changed (D18).
fn independent_output_state(id: &str) -> Option<OutputState> {
    let id = id.to_owned();
    in_mta(move || {
        let enumerator = device_enumerator().ok()?;
        // SAFETY: COM calls on objects created on this MTA thread; the endpoint volume is only read.
        unsafe {
            let device = enumerator.GetDevice(&HSTRING::from(id.as_str())).ok()?;
            let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
            Some(OutputState {
                muted: volume.GetMute().ok()?.as_bool(),
                volume_db: volume.GetMasterVolumeLevel().ok()?,
                hardware_mask: volume.QueryHardwareSupport().ok()?,
            })
        }
    })
}

/// The Windows "Communications" option (Sound control panel), read-only:
/// `HKCU\Software\Microsoft\Multimedia\Audio\UserDuckingPreference` (absent = the Windows default, reduce the
/// other sounds by 80 %).
fn ducking_setting() -> String {
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: `value` and `size` live in this frame; RRF_RT_REG_DWORD limits the read to 4 bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Multimedia\\Audio"),
            w!("UserDuckingPreference"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if read == ERROR_FILE_NOT_FOUND {
        return "absent:reduce-by-80%".to_owned();
    }
    if read.is_err() {
        return format!("unreadable:{}", read.0);
    }
    let meaning = match value {
        0 => "mute-other-sounds",
        1 => "reduce-by-80%",
        2 => "reduce-by-50%",
        3 => "do-nothing",
        _ => "unknown",
    };
    format!("{value}:{meaning}")
}

/// Amplitude of the `frequency` component of `samples`: Goertzel at that exact frequency over a Hann window,
/// scaled so that a sine of amplitude A reads A. A narrow-band measure, so other sounds barely count.
fn tone_amplitude(samples: &[f32], sample_rate: u32, frequency: f64) -> f64 {
    let n = samples.len();
    if n < 2 || sample_rate == 0 {
        return 0.0;
    }
    let omega = std::f64::consts::TAU * frequency / f64::from(sample_rate);
    let coefficient = 2.0 * omega.cos();
    let (mut s1, mut s2, mut window_sum) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (i, &sample) in samples.iter().enumerate() {
        let hann = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (n - 1) as f64).cos();
        window_sum += hann;
        let s0 = f64::from(sample) * hann + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = (s1 * s1 + s2 * s2 - coefficient * s1 * s2).max(0.0);
    2.0 * power.sqrt() / window_sum
}

/// dBFS of a sine's amplitude (AES17: a full-scale sine reads 0 dBFS); -200 for no signal at all.
fn amplitude_dbfs(amplitude: f64) -> f64 {
    if amplitude > 0.0 {
        20.0 * amplitude.log10()
    } else {
        -200.0
    }
}

#[test]
fn goertzel_reads_the_tone_amplitude_and_ignores_other_frequencies() {
    let rate = 48_000;
    let sine = |frequency: f64, amplitude: f64| -> Vec<f32> {
        (0..rate as usize * 2)
            .map(|i| (amplitude * (std::f64::consts::TAU * frequency * i as f64 / f64::from(rate) + 0.3).sin()) as f32)
            .collect()
    };
    let tone = sine(TONE_HZ, TONE_PEAK);
    let measured = tone_amplitude(&tone, rate, TONE_HZ);
    assert!((amplitude_dbfs(measured) - amplitude_dbfs(TONE_PEAK)).abs() < 0.01, "tone read as {measured}");
    // A much louder sound 200 Hz away, and silence, read as nothing at the tone's frequency.
    let other = sine(TONE_HZ + 200.0, 0.5);
    assert!(amplitude_dbfs(tone_amplitude(&other, rate, TONE_HZ)) < -100.0, "a 1.2 kHz sound leaks into 1 kHz");
    assert_eq!(tone_amplitude(&vec![0.0; rate as usize], rate, TONE_HZ), 0.0);
    let mixed: Vec<f32> = tone.iter().zip(&other).map(|(a, b)| a + b).collect();
    assert!((amplitude_dbfs(tone_amplitude(&mixed, rate, TONE_HZ)) - amplitude_dbfs(TONE_PEAK)).abs() < 0.01);
}

/// Device loopback of an output endpoint read straight from WASAPI, before any compensation: the level as the
/// output carries it. A background thread appends the channel average of every packet until dropped.
struct RawLoopback {
    stop: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<f32>>>,
    failure: Arc<Mutex<Option<String>>>,
    sample_rate: u32,
    thread: Option<JoinHandle<()>>,
}

impl RawLoopback {
    fn start(device_id: &str) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let failure = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let id = device_id.to_owned();
        let (thread_stop, thread_samples, thread_failure) = (Arc::clone(&stop), Arc::clone(&samples), Arc::clone(&failure));
        let thread = std::thread::spawn(move || {
            // SAFETY: COM for this thread only, balanced below once every COM object of the loop is gone.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() {
                let _ = ready_tx.send(Err(format!("CoInitializeEx failed: {hr:?}")));
                return;
            }
            if let Err(message) = raw_loopback_loop(&id, &ready_tx, &thread_stop, &thread_samples) {
                *thread_failure.lock().expect("loopback failure slot") = Some(message);
            }
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        });
        let sample_rate = match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(rate)) => rate,
            Ok(Err(message)) => panic!("raw loopback of {device_id}: {message}"),
            Err(_) => panic!("raw loopback of {device_id} did not start within {READY_TIMEOUT:?}"),
        };
        Self { stop, samples, failure, sample_rate, thread: Some(thread) }
    }

    /// Tone level (dBFS) over the next `window` of loopback.
    fn tone_dbfs(&self, window: Duration) -> f64 {
        self.samples.lock().expect("loopback samples").clear();
        std::thread::sleep(window);
        if let Some(message) = self.failure.lock().expect("loopback failure slot").take() {
            panic!("raw loopback failed: {message}");
        }
        let samples = std::mem::take(&mut *self.samples.lock().expect("loopback samples"));
        amplitude_dbfs(tone_amplitude(&samples, self.sample_rate, TONE_HZ))
    }
}

impl Drop for RawLoopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The body of [`RawLoopback`]'s thread: shared-mode loopback in the endpoint's mix format, polled every 5 ms.
fn raw_loopback_loop(id: &str, ready: &mpsc::Sender<Result<u32, String>>, stop: &AtomicBool, out: &Mutex<Vec<f32>>) -> Result<(), String> {
    let opened = (|| -> Result<_, String> {
        let enumerator = wasapi::DeviceEnumerator::new().map_err(|e| format!("device enumerator: {e}"))?;
        let device = enumerator.get_device(id).map_err(|e| format!("output by id: {e}"))?;
        let mut client = device.get_iaudioclient().map_err(|e| format!("audio client: {e}"))?;
        let mix = client.get_mixformat().map_err(|e| format!("mix format: {e}"))?;
        let layout = PcmLayout::from_wave_fields(
            matches!(mix.get_subformat(), Ok(wasapi::SampleType::Float)),
            mix.get_bitspersample(),
            mix.get_validbitspersample(),
            mix.get_nchannels(),
            mix.get_samplespersec(),
            mix.get_blockalign(),
        )?;
        let mode = wasapi::StreamMode::PollingShared { autoconvert: false, buffer_duration_hns: 2_000_000 };
        client.initialize_client(&mix, wasapi::Direction::Capture, mode, None).map_err(|e| format!("loopback initialise: {e}"))?;
        let capture = client.get_audiocaptureclient().map_err(|e| format!("capture client: {e}"))?;
        client.start_stream().map_err(|e| format!("start: {e}"))?;
        Ok((client, capture, layout))
    })();
    let (client, capture, layout) = match opened {
        Ok(parts) => parts,
        Err(message) => {
            let _ = ready.send(Err(message.clone()));
            return Err(message);
        }
    };
    let _ = ready.send(Ok(layout.sample_rate));
    let channels = usize::from(layout.channels);
    let mut raw = Vec::new();
    let mut interleaved = Vec::new();
    let result = (|| {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
            loop {
                let frames = capture.get_next_packet_size().map_err(|e| format!("packet size: {e}"))?.unwrap_or(0) as usize;
                if frames == 0 {
                    break;
                }
                if raw.len() < frames * layout.block_align {
                    raw.resize(frames * layout.block_align, 0);
                }
                let (got, info) = capture.read_from_device(&mut raw).map_err(|e| format!("read: {e}"))?;
                let got = got as usize;
                interleaved.clear();
                if info.flags.silent {
                    interleaved.resize(got * channels, 0.0);
                } else {
                    append_f32(&layout, &raw[..got * layout.block_align], &mut interleaved);
                }
                let mut samples = out.lock().map_err(|_| "loopback samples poisoned".to_owned())?;
                samples.extend(interleaved.chunks_exact(channels).map(|frame| frame.iter().sum::<f32>() / channels as f32));
            }
        }
        Ok(())
    })();
    let _ = client.stop_stream();
    result
}

/// The production microphone spec of a recording on the Windows communications default (or on `device_id`).
fn communications_microphone_spec(device_id: Option<String>) -> SourceSpec {
    SourceSpec::Microphone { device_id, label: "communications microphone".into(), default_role: MicrophoneRole::Communications }
}

/// The loopback's tone level while `capture` runs: [`DUCKING_SETTLE`] for Windows to duck the other streams,
/// then a [`MEASURE_WINDOW`]. The capture's blocks are read and dropped meanwhile (microphone audio is never
/// kept); a capture that delivered nothing did not run, which fails the measurement.
fn tone_while_capturing(capture: &mut dyn CaptureSource, loopback: &RawLoopback) -> f64 {
    let done = AtomicBool::new(false);
    let (level, blocks) = std::thread::scope(|scope| {
        let drain = scope.spawn(|| {
            let mut blocks = 0_usize;
            while !done.load(Ordering::Relaxed) {
                blocks += usize::from(capture.read(Duration::from_millis(50)).expect("microphone read").is_some());
            }
            blocks
        });
        std::thread::sleep(DUCKING_SETTLE);
        let level = loopback.tone_dbfs(MEASURE_WINDOW);
        done.store(true, Ordering::Relaxed);
        (level, drain.join().expect("microphone drain thread"))
    });
    assert!(blocks > 0, "the microphone delivered no block in 3.5 s: the capture stream did not run");
    println!("microphone: {blocks} block(s) read and dropped while the tone was measured");
    level
}

/// Set the ducking preference (`IAudioSessionControl2::SetDuckingPreference(TRUE)`) of every session process
/// `pid` holds on endpoint `endpoint_id`; how many sessions took it.
fn opt_sessions_out_of_ducking(endpoint_id: &str, pid: u32) -> Result<usize, String> {
    let id = endpoint_id.to_owned();
    in_mta(move || {
        let enumerator = device_enumerator().map_err(|e| format!("device enumerator: {e}"))?;
        // SAFETY: COM calls on objects created on this MTA thread.
        unsafe {
            let device = enumerator.GetDevice(&HSTRING::from(id.as_str())).map_err(|e| format!("endpoint: {e}"))?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None).map_err(|e| format!("session manager: {e}"))?;
            let sessions = manager.GetSessionEnumerator().map_err(|e| format!("session list: {e}"))?;
            let mut changed = 0;
            for index in 0..sessions.GetCount().map_err(|e| format!("session count: {e}"))? {
                let Ok(control) = sessions.GetSession(index) else { continue };
                let Ok(control) = control.cast::<IAudioSessionControl2>() else { continue };
                if control.GetProcessId().ok() == Some(pid) {
                    control.SetDuckingPreference(true).map_err(|e| format!("SetDuckingPreference: {e}"))?;
                    changed += 1;
                }
            }
            Ok(changed)
        }
    })
}

/// A ducking opt-out the app could apply, measured when ducking was seen.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DuckingOptOut {
    /// The production source opens the communications microphone by its endpoint id instead of through the
    /// communications role.
    MicrophoneById,
    /// The recorder's own capture session takes the ducking preference before the stream starts.
    OwnSessionPreference,
    /// The ducked session (the tone-player, standing in for the meeting app) takes the ducking preference: where
    /// Microsoft documents it to act. Not something the recorder may do to another app's session; measured to
    /// know.
    DuckedSessionPreference,
}

impl DuckingOptOut {
    fn name(self) -> &'static str {
        match self {
            Self::MicrophoneById => "microphone-by-id",
            Self::OwnSessionPreference => "own-session-preference",
            Self::DuckedSessionPreference => "ducked-session-preference",
        }
    }

    /// The production microphone source could apply it itself.
    fn applicable_in_production(self) -> bool {
        !matches!(self, Self::DuckedSessionPreference)
    }
}

/// Wait (up to 10 s) until the tone is back within 1 dB of `baseline` after a capture stream closed.
fn wait_for_unducking(loopback: &RawLoopback, baseline: f64) -> f64 {
    let started = Instant::now();
    loop {
        let level = loopback.tone_dbfs(Duration::from_secs(1));
        if (level - baseline).abs() < 1.0 || started.elapsed() > Duration::from_secs(10) {
            return level;
        }
    }
}

/// Tone level with the capture stream open under `opt_out`, against a fresh baseline: `(baseline, with)`.
fn measure_opt_out(
    platform: &WindowsAudioPlatform,
    loopback: &RawLoopback,
    opt_out: DuckingOptOut,
    microphone_id: &str,
    player_pid: u32,
    output_id: &str,
) -> (f64, f64) {
    let baseline = loopback.tone_dbfs(MEASURE_WINDOW);
    let device_id = (opt_out == DuckingOptOut::MicrophoneById).then(|| microphone_id.to_owned());
    if opt_out == DuckingOptOut::DuckedSessionPreference {
        let changed = opt_sessions_out_of_ducking(output_id, player_pid).expect("ducking preference of the tone-player's session");
        assert!(changed > 0, "the tone-player holds no session on the output");
    }
    let mut capture = platform.open(&communications_microphone_spec(device_id)).expect("open the communications microphone");
    if opt_out == DuckingOptOut::OwnSessionPreference {
        // The stream exists from `open` on (its worker initialised it), so its session can take the preference
        // before `start`.
        let changed = opt_sessions_out_of_ducking(microphone_id, std::process::id()).expect("ducking preference of the own session");
        assert!(changed > 0, "the recorder holds no session on the microphone");
    }
    capture.start().expect("start the microphone");
    let with = tone_while_capturing(capture.as_mut(), loopback);
    capture.stop().expect("stop the microphone");
    (baseline, with)
}

#[test]
#[ignore = "opens the default output loopback for about a second (nothing is played or kept); run with --ignored --test-threads=1"]
fn system_output_conditions_report_mute_and_volume() {
    let platform = platform();
    let id = platform.default_output_id().expect("default_output_id").expect("this PC has a default output");
    let spec = SourceSpec::SystemOutput { device_id: Some(id.clone()), label: "System output".into() };
    let mut source = platform.open(&spec).expect("open system output loopback");
    source.start().expect("start");
    // The worker publishes the conditions when the stream opens and then every 100 ms; the compensation's 20 ms
    // ramp has long settled after 600 ms.
    let captured = capture_for(&platform, source.as_mut(), Duration::from_millis(600));
    let conditions = source.conditions();
    let health = source.health();
    source.stop().expect("stop");
    let independent = independent_output_state(&id).expect("independent read of the default output's mute and volume");
    let max_abs = captured.samples.iter().fold(0.0_f32, |m, &s| m.max(s.abs()));
    println!("conditions {conditions:?}; independent read {independent:?}; {}; max_abs={max_abs:.4}", captured.summary());
    assert_eq!(health, SourceHealth::Ok);
    assert_eq!(conditions.output_muted, Some(independent.muted), "the source reports the endpoint's mute");
    let volume_db = conditions.output_volume_db.expect("the source reports the endpoint's volume");
    assert!((-100.0..=0.0).contains(&volume_db), "volume {volume_db} dB is outside -100..=0 dB");
    assert!(
        (volume_db - independent.volume_db).abs() < 0.01,
        "the source reports {volume_db} dB, IAudioEndpointVolume {} dB",
        independent.volume_db
    );
    assert_ne!(conditions.tap_after_volume, Some(true), "nothing can prove that the tap sits after the volume");
    let target = if independent.muted || conditions.tap_after_volume == Some(false) { 0.0 } else { (-volume_db).min(30.0) };
    // A loud block may hold the gain under its target for that block (never above full scale); without one the
    // gain applied is the target.
    assert!(conditions.compensation_gain_db <= target + 0.05, "gain {} dB above its target {target} dB", conditions.compensation_gain_db);
    if max_abs < 0.99 {
        assert!(
            (conditions.compensation_gain_db - target).abs() < 0.05,
            "gain {} dB, target {target} dB (no block needed a lower gain)",
            conditions.compensation_gain_db
        );
    }
}

#[test]
#[ignore = "reads the Windows default output and opens its loopback without starting it; run with --ignored --test-threads=1"]
fn default_output_id_names_the_console_default_render_endpoint() {
    let platform = platform();
    let reported = platform.default_output_id().expect("default_output_id");
    let independent = independent_default_id(eRender, eConsole);
    let outputs = active_output_ids();
    println!(
        "default_output_id {reported:?}; GetDefaultAudioEndpoint(eRender, eConsole) {independent:?}; communications default {:?}; \
         {} active output(s)",
        independent_default_id(eRender, eCommunications),
        outputs.len()
    );
    assert_eq!(reported, independent, "default_output_id names the console default render endpoint");
    let id = reported.expect("this PC has a default output");
    assert!(outputs.contains(&id), "the default output {id} is not among the active render endpoints {outputs:?}");
    assert_ne!(Some(id.as_str()), independent_default_id(eCapture, eConsole).as_deref(), "an output, not the default microphone");
    // The self-test opens the system output by this id (answer 23).
    let spec = SourceSpec::SystemOutput { device_id: Some(id), label: "System output".into() };
    let mut source = platform.open(&spec).expect("the default output opens by its id");
    source.stop().expect("stop");
}

#[test]
#[ignore = "reads the Windows microphone list (no microphone is opened); run with --ignored --test-threads=1"]
fn microphones_mark_both_windows_defaults() {
    let platform = platform();
    let microphones = platform.list_microphones().expect("list_microphones");
    let console = independent_default_id(eCapture, eConsole);
    let communications = independent_default_id(eCapture, eCommunications);
    for m in &microphones {
        println!("{:?}: default={} communications_default={} id={}", m.name, m.is_default, m.is_communications_default, m.device_id);
    }
    println!("GetDefaultAudioEndpoint(eCapture, eConsole) {console:?}; (eCapture, eCommunications) {communications:?}");
    if microphones.is_empty() {
        assert!(console.is_none() && communications.is_none(), "Windows names a default microphone the list lacks");
        report_not_verifiable("microphones_mark_both_windows_defaults", "this PC has no active microphone, so neither mark can be checked");
        return;
    }
    let marked = |mark: fn(&audio_pipeline::MicrophoneInfo) -> bool| -> Vec<&str> {
        microphones.iter().filter(|m| mark(m)).map(|m| m.device_id.as_str()).collect()
    };
    let defaults = marked(|m| m.is_default);
    let communication_defaults = marked(|m| m.is_communications_default);
    assert_eq!(defaults.len(), 1, "exactly one microphone carries the Default Device mark: {defaults:?}");
    assert_eq!(communication_defaults.len(), 1, "exactly one carries the Default Communication Device mark: {communication_defaults:?}");
    assert_eq!(Some(defaults[0]), console.as_deref(), "the Default Device mark sits on the console default");
    assert_eq!(Some(communication_defaults[0]), communications.as_deref(), "the communications mark sits on the communications default");
}

#[test]
#[ignore = "plays a quiet 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn compensated_device_loopback_restores_the_tone_level() {
    let platform = platform();
    let id = platform.default_output_id().expect("default_output_id").expect("this PC has a default output");
    let state = independent_output_state(&id).expect("read the default output's mute and volume");
    assert!(
        !state.muted,
        "the default output is muted: its loopback is digital silence, so the compensation cannot be measured; unmute it and \
         run again (this test never changes an audio setting)"
    );
    assert!(
        state.volume_db >= -30.0,
        "the default output volume is {:.2} dB, below the reach of the +30 dB compensation cap: raise it above -30 dB and run \
         again (this test never changes an audio setting)",
        state.volume_db
    );
    let player = start_player(12);
    let spec = SourceSpec::SystemOutput { device_id: Some(id), label: "System output".into() };
    let mut source = platform.open(&spec).expect("open system output loopback");
    source.start().expect("start");
    // The tone's fade-in and the compensation's ramp settle first; then three seconds are measured.
    let settle = capture_for(&platform, source.as_mut(), Duration::from_millis(700));
    let captured = capture_for(&platform, source.as_mut(), Duration::from_secs(3));
    let conditions = source.conditions();
    let health = source.health();
    source.stop().expect("stop");
    drop(player);
    save_evidence("compensated_device_loopback_restores_the_tone_level", &captured);
    let max_abs = settle.samples.iter().chain(&captured.samples).fold(0.0_f32, |m, &s| m.max(s.abs()));
    let level_dbfs = amplitude_dbfs(tone_amplitude(&captured.mono(), captured.sample_rate, TONE_HZ));
    let full_volume_dbfs = amplitude_dbfs(TONE_PEAK);
    let tone_error_db = level_dbfs - full_volume_dbfs;
    let volume_db = conditions.output_volume_db.unwrap_or(state.volume_db);
    println!(
        "compensated loopback: {}; conditions {conditions:?}; independent read {state:?}; tone {level_dbfs:.2} dBFS, \
         {full_volume_dbfs:.2} dBFS at full volume",
        captured.summary()
    );
    println!(
        "COMPENSATION volume_db={volume_db:.2} gain_db={:.2} tone_error_db={tone_error_db:.2} max_abs={max_abs:.4} hardware_volume={}",
        conditions.compensation_gain_db,
        state.hardware_mask & ENDPOINT_HARDWARE_SUPPORT_VOLUME != 0
    );
    assert_eq!(health, SourceHealth::Ok);
    assert!(captured.seconds() > 2.5, "only {:.2} s of loopback in 3 s", captured.seconds());
    assert_ne!(
        conditions.tap_after_volume,
        Some(false),
        "the source took a peak for proof that the tap sits before the volume and stopped compensating: {conditions:?}"
    );
    assert!(tone_error_db.abs() < 2.0, "the compensated tone is {tone_error_db:.2} dB off its level at full volume");
    assert!(max_abs < 1.0, "a compensated sample reached {max_abs}");
}

#[test]
#[ignore = "plays a quiet 1 kHz tone and opens the communications microphone (its audio is not kept); run with --ignored --test-threads=1"]
fn ducking_is_measured_while_a_communications_capture_stream_is_open() {
    let platform = platform();
    let setting = ducking_setting();
    let output = platform.default_output_id().expect("default_output_id").expect("this PC has a default output");
    let state = independent_output_state(&output).expect("read the default output's mute and volume");
    assert!(!state.muted, "the default output is muted, so its loopback is digital silence and ducking cannot be measured; unmute it");
    let microphone = independent_default_id(eCapture, eCommunications).expect("this PC has a communications default microphone");
    let player = start_player(90);
    let loopback = RawLoopback::start(&output);
    // The tone's fade-in is over before the first window.
    std::thread::sleep(Duration::from_millis(500));
    let baseline = loopback.tone_dbfs(MEASURE_WINDOW);
    assert!(
        baseline > -110.0,
        "the tone is not measurable in the output's loopback ({baseline:.2} dBFS at volume {:.2} dB)",
        state.volume_db
    );
    // The way a recording opens the communications default microphone (shared mode, through the role).
    let mut capture = platform.open(&communications_microphone_spec(None)).expect("open the communications microphone");
    capture.start().expect("start the microphone");
    let with_capture = tone_while_capturing(capture.as_mut(), &loopback);
    capture.stop().expect("stop the microphone");
    drop(capture);
    let delta = with_capture - baseline;
    let mut opt_out_delta: Option<f64> = None;
    if delta <= -DUCKING_SEEN_DB {
        for opt_out in [DuckingOptOut::MicrophoneById, DuckingOptOut::OwnSessionPreference, DuckingOptOut::DuckedSessionPreference] {
            let restored = wait_for_unducking(&loopback, baseline);
            let (fresh, with) = measure_opt_out(&platform, &loopback, opt_out, &microphone, player.pid(), &output);
            let candidate = with - fresh;
            println!(
                "DUCKING-OPT-OUT candidate={} restored_dbfs={restored:.2} baseline_dbfs={fresh:.2} with_capture_dbfs={with:.2} delta_db={candidate:.2} \
                 production={}",
                opt_out.name(),
                opt_out.applicable_in_production()
            );
            if opt_out.applicable_in_production() && opt_out_delta.is_none_or(|best| candidate.abs() < best.abs()) {
                opt_out_delta = Some(candidate);
            }
        }
        wait_for_unducking(&loopback, baseline);
    }
    // Positive control of the method: digital silence rendered through the communications role, the stream a
    // meeting app opens, is the communications activity Microsoft documents as the ducking trigger.
    let control_baseline = loopback.tone_dbfs(MEASURE_WINDOW);
    let mut meeting = Helper::spawn(&["idle", "--secs", "8", "--role", "communications"]);
    let line = meeting.wait_line(&["IDLE"], READY_TIMEOUT);
    assert_eq!(line, format!("IDLE pid={}", meeting.pid()));
    std::thread::sleep(DUCKING_SETTLE);
    let control_level = loopback.tone_dbfs(MEASURE_WINDOW);
    drop(meeting);
    println!(
        "DUCKING-CONTROL communications_render_baseline_dbfs={control_baseline:.2} with_render_dbfs={control_level:.2} delta_db={:.2}",
        control_level - control_baseline
    );
    drop(loopback);
    drop(player);
    let opt_out_text = opt_out_delta.map_or_else(|| "not-needed".to_owned(), |d| format!("{d:.2}"));
    println!("ducking: output volume {:.2} dB, communications microphone {microphone}", state.volume_db);
    println!(
        "DUCKING baseline_dbfs={baseline:.2} with_capture_dbfs={with_capture:.2} delta_db={delta:.2} opt_out_delta_db={opt_out_text} \
         setting={setting}"
    );
}

#[test]
#[ignore = "plays a quiet 1 kHz tone through the default output; run with --ignored --test-threads=1"]
fn output_candidates_hear_a_tone_on_the_default_output() {
    // The metering behind the ranking and the silent-output flag, on any PC with one output: the production
    // candidate builder hears the tone-player's session on the default output.
    let platform = platform();
    let default_id = platform.default_output_id().expect("default_output_id").expect("this PC has a default output");
    let state = independent_output_state(&default_id).expect("read the default output's mute and volume");
    let player = start_player(10);
    std::thread::sleep(Duration::from_millis(300));
    let candidates = platform.output_candidates(Duration::from_millis(1_000)).expect("output candidates");
    drop(player);
    for c in &candidates {
        println!(
            "candidate activity={:?} audible={} console_default={} communications_default={} id={}",
            c.activity, c.audible, c.is_console_default, c.is_communications_default, c.id
        );
    }
    assert_eq!(candidates.len(), active_output_ids().len(), "one candidate per active output");
    let default = candidates.iter().find(|c| c.id == default_id).expect("the default output is a candidate");
    assert!(default.is_console_default, "{default:?}");
    assert!(default.activity >= OutputActivity::Other, "the playing tone-player holds an active session there: {default:?}");
    if state.muted {
        assert!(!default.audible, "a muted output is never audible: {default:?}");
    } else if default.activity == OutputActivity::Other {
        assert!(default.audible, "the tone-player's session meter was not heard: {default:?}");
    } else {
        // Audibility counts within the most call-like class on the endpoint, which another app holds now.
        println!("the default output's top class is {:?} (another app), so the tone does not decide its audibility", default.activity);
    }
}

#[test]
#[ignore = "plays a quiet 1 kHz tone on a second output; needs two active outputs; run with --ignored --test-threads=1"]
fn two_outputs_ranking_picks_the_audible_one() {
    let platform = platform();
    let outputs = active_output_ids();
    let default_id = independent_default_id(eRender, eConsole);
    let Some(default_id) = default_id.filter(|_| outputs.len() >= 2) else {
        println!("TWO-OUTPUTS outputs={} chosen=not-run flagged_silent=not-run", outputs.len());
        panic!(
            "this PC has {} active output(s): the test needs two (for example speakers and headphones, or a monitor with \
             sound) and never fakes the second",
            outputs.len()
        );
    };
    let audible_id = outputs.iter().find(|id| **id != default_id).expect("a second output").clone();
    println!("tone output {audible_id} {:?}; silent default output {default_id}", independent_output_state(&audible_id));
    let mut player = Helper::spawn(&["play", "--freq", "1000", "--amp", TONE_AMPLITUDE, "--secs", "30", "--device", &audible_id]);
    let line = player.wait_line(&["PLAYING"], READY_TIMEOUT);
    assert_eq!(line, format!("PLAYING pid={}", player.pid()));
    std::thread::sleep(Duration::from_millis(300));

    // The production candidate builder and ranking, restricted to the two endpoints this test controls.
    let candidates = platform.output_candidates(Duration::from_millis(1_500)).expect("output candidates");
    for c in &candidates {
        let role = if c.id == audible_id {
            "tone"
        } else if c.id == default_id {
            "silent default"
        } else {
            "not controlled by the test"
        };
        println!(
            "candidate ({role}) activity={:?} audible={} console_default={} communications_default={} id={}",
            c.activity, c.audible, c.is_console_default, c.is_communications_default, c.id
        );
    }
    let controlled: Vec<OutputCandidate> = candidates.into_iter().filter(|c| c.id == audible_id || c.id == default_id).collect();
    let chosen = choose_output(&controlled).map(|i| controlled[i].id.clone());
    let chosen_label = if chosen.as_deref() == Some(audible_id.as_str()) { "audible" } else { "other" };

    // The silent default output, pinned by id, while the tone plays on the other one.
    let spec = SourceSpec::SystemOutput { device_id: Some(default_id.clone()), label: "System output".into() };
    let mut source = platform.open(&spec).expect("open the default output's loopback by id");
    source.start().expect("start");
    let started = Instant::now();
    let mut recorded = Vec::new();
    let mut flagged_after = None;
    while started.elapsed() < Duration::from_secs(9) {
        if let Some(block) = source.read(Duration::from_millis(100)).expect("loopback read") {
            recorded.extend_from_slice(&block.samples);
        }
        if source.health() == SourceHealth::ProtectedAudioSuspected {
            flagged_after = Some(started.elapsed());
            break;
        }
    }
    // The flag clears once the other output falls silent.
    player.kill();
    let mut cleared_after = None;
    if flagged_after.is_some() {
        let stopped = Instant::now();
        while stopped.elapsed() < Duration::from_secs(5) {
            source.read(Duration::from_millis(100)).expect("loopback read");
            if source.health() == SourceHealth::Ok {
                cleared_after = Some(stopped.elapsed());
                break;
            }
        }
    }
    source.stop().expect("stop");
    println!(
        "recorded default output rms {:.6}; flagged after {flagged_after:?}; cleared {cleared_after:?} after the tone stopped",
        rms(&recorded)
    );
    println!("TWO-OUTPUTS outputs={} chosen={chosen_label} flagged_silent={}", outputs.len(), flagged_after.is_some());
    assert_eq!(chosen_label, "audible", "the ranking chose {chosen:?}, not the output that plays the tone");
    assert!(flagged_after.is_some(), "recording the silent default output while the tone plays elsewhere raised no flag in 9 s");
    assert!(cleared_after.is_some(), "the flag stayed up 5 s after the other output fell silent");
}

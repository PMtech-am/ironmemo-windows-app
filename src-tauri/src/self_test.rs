//! Onboarding self-tests over the frozen `AudioPlatform` (docs/05 section 5, step 2).
//!
//! * Microphone: 5 s of capture with live `Levels` events; the clip becomes a 16-bit mono WAV image in memory that
//!   the caller plays back once and drops (decision D102: no voice clip on disk; `clipPath` stays empty). Passes
//!   when the peak exceeds -40 dBFS and the RMS -70 dBFS (somebody spoke).
//! * Process / system loopback: the app plays its own 1 kHz tone (`play_test_tone`) while capturing its own
//!   process tree or the whole system output for 2.5 s; passes when the capture is louder than -40 dBFS RMS
//!   and its dominant frequency (Goertzel scan) is within 20 Hz of the tone. The system-output test («Весь звук ПК»)
//!   listens to the device the tone plays on, `AudioPlatform::default_output_id()` (revision 2, question 23 A), not
//!   to the output a recording would pick by its call-carrying ranking, so it hears its own tone; when the platform
//!   cannot name that device it falls back to the recording's choice (`device_id: None`).
//!
//! [`SelfTestGate`] runs one self-test at a time and the same test again only after [`SELF_TEST_COOLDOWN`] (D102): a
//! script in the window cannot keep the microphone open by calling `run_self_test` in a loop.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::fold::MicFold;
use audio_pipeline::ipc::{AppEvent, IpcError, Levels, MicrophoneRole, SelfTestKind, SelfTestResult};
use audio_pipeline::{AudioBlock, AudioPlatform, CaptureSource, EventSink, SourceSpec, LEVELS_EVENT_HZ};

use crate::error::invalid_state;
use crate::util::lock;

/// Microphone test length.
pub const MIC_TEST_AUDIO: Duration = Duration::from_secs(5);
/// Give up waiting for microphone audio after this long.
const MIC_TEST_DEADLINE: Duration = Duration::from_secs(8);
/// Peak a spoken word reaches.
pub const MIC_PASS_PEAK_DB: f32 = -40.0;
/// RMS above the noise floor of a muted device.
pub const MIC_PASS_RMS_DB: f32 = -70.0;
/// Clips quieter than this are not played back (nothing to hear).
pub const PLAYBACK_MIN_PEAK_DB: f32 = -60.0;
/// Test tone frequency.
pub const TONE_HZ: f32 = 1000.0;
/// Test tone length.
pub const TONE_DURATION: Duration = Duration::from_secs(2);
/// Test tone level (linear, 0..1).
pub const TONE_LEVEL: f32 = 0.3;
/// Audio captured during the tone test.
const TONE_CAPTURE_AUDIO: Duration = Duration::from_millis(2500);
/// Give up waiting for loopback audio after this long.
const TONE_DEADLINE: Duration = Duration::from_secs(4);
/// The tone counts as captured above this RMS.
pub const TONE_PASS_RMS_DB: f32 = -40.0;
/// Allowed deviation of the detected frequency.
pub const TONE_TOLERANCE_HZ: f32 = 20.0;
/// File name of the microphone clip that versions before D102 kept in `<data>\self-test`.
pub const MIC_CLIP_NAME: &str = "microphone-test.wav";
/// Silence floor of all level values.
pub const FLOOR_DB: f32 = -100.0;
/// The same self-test starts again only this long after its previous run ended (D102).
pub const SELF_TEST_COOLDOWN: Duration = Duration::from_secs(10);

/// One self-test at a time, and the same test again only after [`SELF_TEST_COOLDOWN`] (D102). Per test rather than
/// for all of them, so the onboarding sound check can follow the microphone check at once.
pub struct SelfTestGate {
    state: Mutex<GateState>,
}

struct GateState {
    running: bool,
    ended: [Option<Instant>; 3],
}

fn slot(kind: SelfTestKind) -> usize {
    match kind {
        SelfTestKind::Microphone => 0,
        SelfTestKind::ProcessLoopback => 1,
        SelfTestKind::SystemLoopback => 2,
    }
}

impl SelfTestGate {
    /// No test has run yet.
    pub const fn new() -> Self {
        Self { state: Mutex::new(GateState { running: false, ended: [None; 3] }) }
    }

    /// Admit a `kind` test at `now`, or refuse it (`InvalidState`) while any test runs or until the cooldown after the
    /// last run of `kind` has passed. The cooldown starts when the returned pass is dropped.
    pub fn try_begin(&self, kind: SelfTestKind, now: Instant) -> Result<GatePass<'_>, IpcError> {
        let mut state = lock(&self.state);
        if state.running {
            return Err(invalid_state("a self-test is already running"));
        }
        if state.ended[slot(kind)].is_some_and(|ended| now.saturating_duration_since(ended) < SELF_TEST_COOLDOWN) {
            return Err(invalid_state("this self-test ran a moment ago; try again in a few seconds"));
        }
        state.running = true;
        Ok(GatePass { gate: self, kind })
    }
}

impl Default for SelfTestGate {
    fn default() -> Self {
        Self::new()
    }
}

/// An admitted self-test; dropping it ends the run and starts the cooldown.
pub struct GatePass<'a> {
    gate: &'a SelfTestGate,
    kind: SelfTestKind,
}

impl Drop for GatePass<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.gate.state);
        state.running = false;
        state.ended[slot(self.kind)] = Some(Instant::now());
    }
}

/// A finished self-test and, for the microphone, the clip to play back: a WAV image in memory, never on disk.
pub struct Outcome {
    /// What the window gets.
    pub result: SelfTestResult,
    /// The microphone clip (16-bit mono WAV), if anything was captured.
    pub clip: Option<Vec<u8>>,
}

/// Remove the microphone clip that versions before D102 left in `dir` (`<data>\self-test`), then the folder if it is
/// empty. Only that one file name is ever deleted; anything else in the folder stays.
pub fn remove_legacy_clip(dir: &Path) {
    let clip = dir.join(MIC_CLIP_NAME);
    match std::fs::remove_file(&clip) {
        Ok(()) => tracing::info!("the microphone test clip of an earlier version was deleted"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(error = %err, "the microphone test clip of an earlier version could not be deleted"),
    }
    // Fails while the folder holds anything else, which is what we want.
    let _ = std::fs::remove_dir(dir);
}

/// Which VU meter the levels feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Me,
    Them,
}

/// Mono samples at the rate of the first block.
struct Captured {
    samples: Vec<f32>,
    sample_rate: u32,
}

impl Captured {
    fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            0
        } else {
            self.samples.len() as u64 * 1000 / u64::from(self.sample_rate)
        }
    }
}

/// dBFS of a linear value, floored at -100.
pub fn to_db(value: f32) -> f32 {
    if value <= 1e-5 || !value.is_finite() {
        FLOOR_DB
    } else {
        (20.0 * value.log10()).max(FLOOR_DB)
    }
}

/// `(rms_db, peak_db)` of mono samples.
pub fn levels(samples: &[f32]) -> (f32, f32) {
    if samples.is_empty() {
        return (FLOOR_DB, FLOOR_DB);
    }
    let sum: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    let rms = (sum / samples.len() as f64).sqrt() as f32;
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    (to_db(rms), to_db(peak))
}

/// Power of one frequency (Goertzel).
fn goertzel_power(samples: &[f32], sample_rate: u32, hz: f32) -> f64 {
    let w = 2.0 * std::f64::consts::PI * f64::from(hz) / f64::from(sample_rate);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for x in samples {
        let s0 = f64::from(*x) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    s1 * s1 + s2 * s2 - coeff * s1 * s2
}

/// Dominant frequency between 100 Hz and 4 kHz of the middle half second (10 Hz scan, then 1 Hz refine).
pub fn dominant_frequency(samples: &[f32], sample_rate: u32) -> Option<f32> {
    if sample_rate < 8_000 || samples.len() < sample_rate as usize / 10 {
        return None;
    }
    let window_len = (sample_rate as usize / 2).min(samples.len());
    let start = (samples.len() - window_len) / 2;
    let window = &samples[start..start + window_len];
    let mut best = (0.0f32, 0.0f64);
    let scan = |from: u32, to: u32, step: u32, best: &mut (f32, f64)| {
        let mut hz = from;
        while hz <= to {
            let power = goertzel_power(window, sample_rate, hz as f32);
            if power > best.1 {
                *best = (hz as f32, power);
            }
            hz += step;
        }
    };
    scan(100, 4_000, 10, &mut best);
    let coarse = best.0 as u32;
    scan(coarse.saturating_sub(10).max(100), coarse + 10, 1, &mut best);
    (best.1 > 0.0).then_some(best.0)
}

/// 16-bit PCM mono WAV file contents.
pub fn wav_bytes(sample_rate: u32, samples: &[f32]) -> Vec<u8> {
    let data_len = u32::try_from(samples.len() * 2).unwrap_or(u32::MAX - 36);
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn emit_levels(events: &dyn EventSink, side: Side, window: &[f32]) {
    let (rms, peak) = levels(window);
    let levels = match side {
        Side::Me => Levels { me_rms_db: rms, me_peak_db: peak, them_rms_db: FLOOR_DB, them_peak_db: FLOOR_DB },
        Side::Them => Levels { me_rms_db: FLOOR_DB, me_peak_db: FLOOR_DB, them_rms_db: rms, them_peak_db: peak },
    };
    events.emit(AppEvent::Levels(levels));
}

/// Read until `audio` worth of samples arrived or `deadline` passed; mono-mix (a microphone with several
/// channels through the same fold as the recording, D55; other sources by averaging); one `Levels` event
/// per 1/15 s of audio (real devices deliver in real time, so that is about 15 events per second).
fn capture_loop(
    source: &mut dyn CaptureSource,
    audio: Duration,
    deadline: Duration,
    side: Side,
    events: &dyn EventSink,
) -> Result<Captured, IpcError> {
    let started = Instant::now();
    let mut captured = Captured { samples: Vec::new(), sample_rate: 0 };
    let mut window: Vec<f32> = Vec::new();
    let mut fold = MicFold::default();
    let mut mono: Vec<f32> = Vec::new();
    while started.elapsed() < deadline {
        if let Some(block) = source.read(Duration::from_millis(50))? {
            if block.channels > 0 && block.sample_rate > 0 {
                if captured.sample_rate == 0 {
                    captured.sample_rate = block.sample_rate;
                }
                fold_block(&block, side, &mut fold, &mut mono);
                captured.samples.extend_from_slice(&mono);
                window.extend_from_slice(&mono);
            }
        }
        let per_event = (captured.sample_rate / LEVELS_EVENT_HZ).max(1) as usize;
        while captured.sample_rate > 0 && window.len() >= per_event {
            emit_levels(events, side, &window[..per_event]);
            window.drain(..per_event);
        }
        if captured.sample_rate > 0 && captured.duration_ms() >= audio.as_millis() as u64 {
            break;
        }
    }
    emit_levels(events, side, &[]);
    Ok(captured)
}

/// Mono samples of one block into `mono` (cleared first): one channel as it is, a microphone with several
/// channels through [`MicFold`] (an array with a channel in opposite phase or an empty channel keeps its
/// level, as in the recording), anything else averaged.
fn fold_block(block: &AudioBlock, side: Side, fold: &mut MicFold, mono: &mut Vec<f32>) {
    mono.clear();
    let channels = usize::from(block.channels);
    let frames = block.samples.len() / channels.max(1);
    let samples = &block.samples[..frames * channels];
    if channels == 1 {
        mono.extend_from_slice(samples);
    } else if side == Side::Me {
        fold.fold(samples, channels, block.sample_rate, mono);
    } else {
        mono.extend(samples.chunks_exact(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
    }
}

fn stop_quietly(source: &mut dyn CaptureSource) {
    if let Err(err) = source.stop() {
        tracing::warn!(error = %err, "self-test capture did not stop cleanly");
    }
}

fn microphone_test(
    platform: &dyn AudioPlatform,
    device_id: Option<String>,
    role: MicrophoneRole,
    events: &dyn EventSink,
) -> Result<Outcome, IpcError> {
    let spec =
        SourceSpec::Microphone { device_id: device_id.filter(|d| !d.is_empty()), label: "Microphone test".to_string(), default_role: role };
    let mut source = platform.open(&spec)?;
    source.start()?;
    let captured = capture_loop(source.as_mut(), MIC_TEST_AUDIO, MIC_TEST_DEADLINE, Side::Me, events);
    stop_quietly(source.as_mut());
    let captured = captured?;
    let (rms_db, peak_db) = levels(&captured.samples);
    let clip = (captured.sample_rate > 0 && !captured.samples.is_empty()).then(|| wav_bytes(captured.sample_rate, &captured.samples));
    let ok = peak_db > MIC_PASS_PEAK_DB && rms_db > MIC_PASS_RMS_DB;
    let message = if captured.samples.is_empty() {
        "The microphone delivered no audio"
    } else if ok {
        "Microphone works"
    } else {
        "The microphone is silent: check that it is not muted"
    };
    let result = SelfTestResult {
        kind: SelfTestKind::Microphone,
        ok,
        rms_db,
        peak_db,
        peak_hz: None,
        duration_ms: captured.duration_ms(),
        clip_path: None,
        message: message.to_string(),
    };
    Ok(Outcome { result, clip })
}

fn own_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "ironmemo-recorder.exe".to_string())
}

/// The output device the test tone plays on (question 23 A); `None` when the platform cannot name it (an error is
/// logged), and the system-output test then captures the output a recording would pick.
fn tone_output(platform: &dyn AudioPlatform) -> Option<String> {
    match platform.default_output_id() {
        Ok(id) => id.filter(|id| !id.is_empty()),
        Err(err) => {
            tracing::warn!(error = %err, "the default output could not be named; the system output test listens to the output a recording would use");
            None
        }
    }
}

/// What the tone test captures: this process tree, or the whole output of the device the tone plays on.
fn tone_spec(platform: &dyn AudioPlatform, kind: SelfTestKind) -> SourceSpec {
    match kind {
        SelfTestKind::ProcessLoopback => SourceSpec::ProcessTree {
            root_pid: std::process::id(),
            root_started_at_ms: None,
            exe_name: own_exe_name(),
            label: "IronMemo self-test".to_string(),
        },
        _ => SourceSpec::SystemOutput { device_id: tone_output(platform), label: "System output test".to_string() },
    }
}

fn tone_test(platform: &dyn AudioPlatform, kind: SelfTestKind, events: &dyn EventSink) -> Result<SelfTestResult, IpcError> {
    let spec = tone_spec(platform, kind);
    let mut source = platform.open(&spec)?;
    source.start()?;
    let (captured, tone) = std::thread::scope(|scope| {
        let player = scope.spawn(|| platform.play_test_tone(TONE_HZ, TONE_DURATION, TONE_LEVEL));
        let captured = capture_loop(source.as_mut(), TONE_CAPTURE_AUDIO, TONE_DEADLINE, Side::Them, events);
        (captured, player.join())
    });
    stop_quietly(source.as_mut());
    let captured = captured?;
    match tone {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err.into()),
        Err(_) => return Err(crate::error::internal("the test tone could not be played")),
    }
    let (rms_db, peak_db) = levels(&captured.samples);
    let peak_hz = dominant_frequency(&captured.samples, captured.sample_rate);
    let ok = rms_db > TONE_PASS_RMS_DB && peak_hz.is_some_and(|hz| (hz - TONE_HZ).abs() <= TONE_TOLERANCE_HZ);
    let message = if ok {
        "The app's own sound was captured"
    } else if rms_db <= TONE_PASS_RMS_DB {
        "The test tone was not captured"
    } else {
        "Sound was captured but it was not the test tone (other audio is playing?)"
    };
    Ok(SelfTestResult {
        kind,
        ok,
        rms_db,
        peak_db,
        peak_hz,
        duration_ms: captured.duration_ms(),
        clip_path: None,
        message: message.to_string(),
    })
}

/// Run one self-test (the caller admits it through a [`SelfTestGate`] first). Without `device_id` the microphone
/// test opens the Windows default for `microphone_role` (the saved setting, question 20).
pub fn run(
    platform: &dyn AudioPlatform,
    kind: SelfTestKind,
    device_id: Option<String>,
    microphone_role: MicrophoneRole,
    events: &dyn EventSink,
) -> Result<Outcome, IpcError> {
    match kind {
        SelfTestKind::Microphone => microphone_test(platform, device_id, microphone_role, events),
        SelfTestKind::ProcessLoopback | SelfTestKind::SystemLoopback => {
            tone_test(platform, kind, events).map(|result| Outcome { result, clip: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sine, CollectingSink, FakePlatform, TestDir};

    #[test]
    fn microphone_test_keeps_the_clip_in_memory_and_reports_levels() {
        let platform = FakePlatform::with_signal(sine(440.0, 0.25, 48_000, 6.0));
        let events = CollectingSink::default();
        let Outcome { result, clip } = run(&platform, SelfTestKind::Microphone, None, MicrophoneRole::Communications, &events).unwrap();
        assert!(result.ok, "{}", result.message);
        assert!(result.peak_db > -13.0 && result.peak_db < -11.0, "peak {}", result.peak_db);
        assert!(result.duration_ms >= 5_000);
        assert_eq!(result.clip_path, None, "no clip file (D102)");
        let clip = clip.expect("the clip to play back");
        assert_eq!(&clip[0..4], b"RIFF");
        assert_eq!(&clip[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(clip[24..28].try_into().unwrap()), 48_000);
        assert_eq!(clip.len(), 44 + result.duration_ms as usize * 48 * 2);
        let level_events = events.events().iter().filter(|e| matches!(e, AppEvent::Levels(_))).count();
        assert!(level_events >= 2, "live levels feed the VU meter");
    }

    #[test]
    fn a_microphone_array_with_an_inverted_or_empty_channel_passes_at_full_level() {
        // D55: the self-test folds channels like the recording (D52); a plain average called the inverted pair
        // silent and the pair with an empty channel 6 dB too quiet.
        for gains in [[1.0, -1.0], [0.0, 1.0]] {
            let platform = FakePlatform::with_signal(sine(440.0, 0.25, 48_000, 6.0)).with_channel_gains(gains);
            let result =
                run(&platform, SelfTestKind::Microphone, None, MicrophoneRole::Communications, &CollectingSink::default()).unwrap().result;
            assert!(result.ok, "{gains:?}: {}", result.message);
            assert!(result.peak_db > -13.0 && result.peak_db < -11.0, "{gains:?}: peak {}", result.peak_db);
        }
    }

    #[test]
    fn a_silent_microphone_fails() {
        let platform = FakePlatform::with_signal(vec![0.0; 48_000 * 6]);
        let result =
            run(&platform, SelfTestKind::Microphone, Some(String::new()), MicrophoneRole::Communications, &CollectingSink::default())
                .unwrap()
                .result;
        assert!(!result.ok);
        assert_eq!(result.peak_db, FLOOR_DB);
    }

    #[test]
    fn tone_tests_detect_the_frequency() {
        let platform = FakePlatform::with_signal(sine(1000.0, 0.3, 48_000, 3.0));
        let outcome =
            run(&platform, SelfTestKind::ProcessLoopback, None, MicrophoneRole::Communications, &CollectingSink::default()).unwrap();
        let result = outcome.result;
        assert!(outcome.clip.is_none());
        assert!(result.ok, "{}", result.message);
        let hz = result.peak_hz.unwrap();
        assert!((hz - 1000.0).abs() <= 2.0, "detected {hz}");
        assert_eq!(platform.tones_played(), 1);

        let wrong = FakePlatform::with_signal(sine(440.0, 0.3, 48_000, 3.0));
        let result =
            run(&wrong, SelfTestKind::SystemLoopback, None, MicrophoneRole::Communications, &CollectingSink::default()).unwrap().result;
        assert!(!result.ok);
        assert!((result.peak_hz.unwrap() - 440.0).abs() <= 2.0);
    }

    #[test]
    fn system_loopback_test_records_the_default_output() {
        let tone = || sine(1000.0, 0.3, 48_000, 3.0);
        let run_kind = |platform: &FakePlatform, kind: SelfTestKind| {
            run(platform, kind, None, MicrophoneRole::Communications, &CollectingSink::default()).unwrap().result
        };
        let output = |device_id: Option<&str>| SourceSpec::SystemOutput {
            device_id: device_id.map(str::to_string),
            label: "System output test".to_string(),
        };
        // Question 23 A: the device the tone plays on, named by the platform, is the one the test listens to.
        let speakers = "{0.0.0.00000000}.{5b7e9d3a-0c41-4f6e-9a2b-7d1c3e5f8a90}";
        let platform = FakePlatform::with_signal(tone()).with_default_output(Ok(Some(speakers.to_string())));
        let result = run_kind(&platform, SelfTestKind::SystemLoopback);
        assert!(result.ok, "{}", result.message);
        assert_eq!(platform.opened(), vec![output(Some(speakers))]);
        assert_eq!(platform.tones_played(), 1);
        // Unknown, empty or failing: the output a recording would pick, as before.
        for answer in [Ok(None), Ok(Some(String::new())), Err("no default render endpoint".to_string())] {
            let platform = FakePlatform::with_signal(tone()).with_default_output(answer.clone());
            assert!(run_kind(&platform, SelfTestKind::SystemLoopback).ok, "{answer:?}");
            assert_eq!(platform.opened(), vec![output(None)], "{answer:?}");
        }
        // The process test captures this process tree whatever the default output is.
        let platform = FakePlatform::with_signal(tone()).with_default_output(Ok(Some(speakers.to_string())));
        assert!(run_kind(&platform, SelfTestKind::ProcessLoopback).ok);
        let opened = platform.opened();
        assert!(matches!(opened.as_slice(), [SourceSpec::ProcessTree { root_pid, .. }] if *root_pid == std::process::id()), "{opened:?}");
    }

    #[test]
    fn the_gate_runs_one_test_at_a_time_and_spaces_out_repeats() {
        let gate = SelfTestGate::new();
        let start = Instant::now();
        let first = gate.try_begin(SelfTestKind::Microphone, start).expect("the first test runs");
        assert!(gate.try_begin(SelfTestKind::ProcessLoopback, start).is_err(), "not two at once");
        drop(first);
        let err = gate.try_begin(SelfTestKind::Microphone, Instant::now()).err().expect("too soon");
        assert_eq!(err.code, audio_pipeline::ipc::IpcErrorCode::InvalidState);
        drop(gate.try_begin(SelfTestKind::ProcessLoopback, Instant::now()).expect("another test may follow at once"));
        let later = Instant::now() + SELF_TEST_COOLDOWN + Duration::from_millis(10);
        assert!(gate.try_begin(SelfTestKind::Microphone, later).is_ok(), "the same test after the cooldown");
    }

    #[test]
    fn the_clip_of_an_earlier_version_is_removed_and_nothing_else() {
        let dir = TestDir::new("self-test-legacy");
        let folder = dir.path().join("self-test");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(MIC_CLIP_NAME), b"RIFF").unwrap();
        std::fs::write(folder.join("keep.txt"), b"not ours to delete").unwrap();
        remove_legacy_clip(&folder);
        assert!(!folder.join(MIC_CLIP_NAME).exists());
        assert!(folder.join("keep.txt").exists(), "other files stay, and so does their folder");

        std::fs::remove_file(folder.join("keep.txt")).unwrap();
        std::fs::write(folder.join(MIC_CLIP_NAME), b"RIFF").unwrap();
        remove_legacy_clip(&folder);
        assert!(!folder.exists(), "the emptied folder goes too");
        remove_legacy_clip(&folder);
    }

    #[test]
    fn level_math() {
        assert_eq!(to_db(1.0), 0.0);
        assert!((to_db(0.5) + 6.02).abs() < 0.01);
        assert_eq!(to_db(0.0), FLOOR_DB);
        assert_eq!(levels(&[]), (FLOOR_DB, FLOOR_DB));
        let wav = wav_bytes(16_000, &[1.0, -1.0, 0.0]);
        assert_eq!(wav.len(), 50);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), 32767);
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), -32767);
        assert_eq!(dominant_frequency(&[0.0; 10], 48_000), None);
    }
}

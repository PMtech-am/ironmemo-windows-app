//! Onboarding self-tests over the frozen `AudioPlatform` (docs/05 section 5, step 2).
//!
//! * Microphone: 5 s of capture with live `Levels` events; the clip is written as a 16-bit mono WAV into
//!   `<data>\self-test\microphone-test.wav` (never uploaded) and played back locally by the caller. Passes
//!   when the peak exceeds -40 dBFS and the RMS -70 dBFS (somebody spoke).
//! * Process / system loopback: the app plays its own 1 kHz tone (`play_test_tone`) while capturing its own
//!   process tree or the whole system output for 2.5 s; passes when the capture is louder than -40 dBFS RMS
//!   and its dominant frequency (Goertzel scan) is within 20 Hz of the tone.

use std::path::Path;
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::fold::MicFold;
use audio_pipeline::ipc::{AppEvent, IpcError, Levels, SelfTestKind, SelfTestResult};
use audio_pipeline::{AudioBlock, AudioPlatform, CaptureSource, EventSink, SourceSpec, LEVELS_EVENT_HZ};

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
/// File name of the microphone clip.
pub const MIC_CLIP_NAME: &str = "microphone-test.wav";
/// Silence floor of all level values.
pub const FLOOR_DB: f32 = -100.0;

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
    clip_dir: &Path,
    events: &dyn EventSink,
) -> Result<SelfTestResult, IpcError> {
    let spec = SourceSpec::Microphone { device_id: device_id.filter(|d| !d.is_empty()), label: "Microphone test".to_string() };
    let mut source = platform.open(&spec)?;
    source.start()?;
    let captured = capture_loop(source.as_mut(), MIC_TEST_AUDIO, MIC_TEST_DEADLINE, Side::Me, events);
    stop_quietly(source.as_mut());
    let captured = captured?;
    let (rms_db, peak_db) = levels(&captured.samples);
    let clip_path = if captured.sample_rate > 0 && !captured.samples.is_empty() {
        std::fs::create_dir_all(clip_dir).map_err(|e| crate::error::io("self-test folder could not be created", &e))?;
        let path = clip_dir.join(MIC_CLIP_NAME);
        std::fs::write(&path, wav_bytes(captured.sample_rate, &captured.samples))
            .map_err(|e| crate::error::io("self-test clip could not be written", &e))?;
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    };
    let ok = peak_db > MIC_PASS_PEAK_DB && rms_db > MIC_PASS_RMS_DB;
    let message = if captured.samples.is_empty() {
        "The microphone delivered no audio"
    } else if ok {
        "Microphone works"
    } else {
        "The microphone is silent: check that it is not muted"
    };
    Ok(SelfTestResult {
        kind: SelfTestKind::Microphone,
        ok,
        rms_db,
        peak_db,
        peak_hz: None,
        duration_ms: captured.duration_ms(),
        clip_path,
        message: message.to_string(),
    })
}

fn own_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "ironmemo-recorder.exe".to_string())
}

fn tone_test(platform: &dyn AudioPlatform, kind: SelfTestKind, events: &dyn EventSink) -> Result<SelfTestResult, IpcError> {
    let spec = match kind {
        SelfTestKind::ProcessLoopback => SourceSpec::ProcessTree {
            root_pid: std::process::id(),
            root_started_at_ms: None,
            exe_name: own_exe_name(),
            label: "IronMemo self-test".to_string(),
        },
        _ => SourceSpec::SystemOutput { device_id: None, label: "System output test".to_string() },
    };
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

/// Run one self-test.
pub fn run(
    platform: &dyn AudioPlatform,
    kind: SelfTestKind,
    device_id: Option<String>,
    clip_dir: &Path,
    events: &dyn EventSink,
) -> Result<SelfTestResult, IpcError> {
    match kind {
        SelfTestKind::Microphone => microphone_test(platform, device_id, clip_dir, events),
        SelfTestKind::ProcessLoopback | SelfTestKind::SystemLoopback => tone_test(platform, kind, events),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{sine, CollectingSink, FakePlatform, TestDir};

    #[test]
    fn microphone_test_writes_a_clip_and_reports_levels() {
        let dir = TestDir::new("self-test-mic");
        let platform = FakePlatform::with_signal(sine(440.0, 0.25, 48_000, 6.0));
        let events = CollectingSink::default();
        let result = run(&platform, SelfTestKind::Microphone, None, dir.path(), &events).unwrap();
        assert!(result.ok, "{}", result.message);
        assert!(result.peak_db > -13.0 && result.peak_db < -11.0, "peak {}", result.peak_db);
        assert!(result.duration_ms >= 5_000);
        let clip = std::fs::read(result.clip_path.as_ref().unwrap()).unwrap();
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
            let dir = TestDir::new("self-test-array");
            let platform = FakePlatform::with_signal(sine(440.0, 0.25, 48_000, 6.0)).with_channel_gains(gains);
            let result = run(&platform, SelfTestKind::Microphone, None, dir.path(), &CollectingSink::default()).unwrap();
            assert!(result.ok, "{gains:?}: {}", result.message);
            assert!(result.peak_db > -13.0 && result.peak_db < -11.0, "{gains:?}: peak {}", result.peak_db);
        }
    }

    #[test]
    fn a_silent_microphone_fails() {
        let dir = TestDir::new("self-test-silent");
        let platform = FakePlatform::with_signal(vec![0.0; 48_000 * 6]);
        let result = run(&platform, SelfTestKind::Microphone, Some(String::new()), dir.path(), &CollectingSink::default()).unwrap();
        assert!(!result.ok);
        assert_eq!(result.peak_db, FLOOR_DB);
    }

    #[test]
    fn tone_tests_detect_the_frequency() {
        let platform = FakePlatform::with_signal(sine(1000.0, 0.3, 48_000, 3.0));
        let result = run(&platform, SelfTestKind::ProcessLoopback, None, Path::new("unused"), &CollectingSink::default()).unwrap();
        assert!(result.ok, "{}", result.message);
        let hz = result.peak_hz.unwrap();
        assert!((hz - 1000.0).abs() <= 2.0, "detected {hz}");
        assert_eq!(platform.tones_played(), 1);

        let wrong = FakePlatform::with_signal(sine(440.0, 0.3, 48_000, 3.0));
        let result = run(&wrong, SelfTestKind::SystemLoopback, None, Path::new("unused"), &CollectingSink::default()).unwrap();
        assert!(!result.ok);
        assert!((result.peak_hz.unwrap() - 440.0).abs() <= 2.0);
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

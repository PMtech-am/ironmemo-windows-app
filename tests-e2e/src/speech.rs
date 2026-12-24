//! Speech playback for the real-capture E2E test: a mono WAV clip (16 or 48 kHz) looped seamlessly through this PC's
//! default output in shared mode, plus the envelope comparison the test uses to recognise that clip in a recording.

use std::path::Path;

/// Rate the clip is rendered at (the audio engine converts to the device rate).
pub const RENDER_RATE: u32 = 48_000;

/// The synthetic TTS speech clip of the audio-pipeline tests (6.000 s, mono, 16 kHz, no personal data).
pub fn speech_fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("crates")
        .join("audio-pipeline")
        .join("tests")
        .join("fixtures")
        .join("speech-16k-mono-6s.wav")
}

/// Read a mono 16-bit PCM WAV; returns the samples in -1..1 and the sample rate.
pub fn load_wav_mono(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let spec = reader.spec();
    if spec.channels != 1 || spec.bits_per_sample != 16 || spec.sample_format != hound::SampleFormat::Int {
        return Err(format!("{}: expected mono 16-bit PCM, got {spec:?}", path.display()));
    }
    let samples = reader
        .samples::<i16>()
        .map(|s| s.map(|v| f32::from(v) / 32_768.0))
        .collect::<Result<Vec<f32>, _>>()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if samples.is_empty() {
        return Err(format!("{}: no samples", path.display()));
    }
    Ok((samples, spec.sample_rate))
}

/// Upsample a looping clip to [`RENDER_RATE`] by an integer factor with linear interpolation (16 kHz x3; 48 kHz as is).
/// The last sample interpolates towards the first one, so the looped result has no seam.
pub fn to_render_rate(samples: &[f32], rate: u32) -> Result<Vec<f32>, String> {
    if samples.is_empty() {
        return Err("empty clip".to_string());
    }
    if rate == RENDER_RATE {
        return Ok(samples.to_vec());
    }
    if rate == 0 || rate > RENDER_RATE || !RENDER_RATE.is_multiple_of(rate) {
        return Err(format!("unsupported clip rate {rate} Hz (needs an integer divisor of {RENDER_RATE})"));
    }
    let factor = (RENDER_RATE / rate) as usize;
    let mut out = Vec::with_capacity(samples.len() * factor);
    for (i, &s) in samples.iter().enumerate() {
        let next = samples[(i + 1) % samples.len()];
        for k in 0..factor {
            let t = k as f32 / factor as f32;
            out.push(s + (next - s) * t);
        }
    }
    Ok(out)
}

/// RMS envelope in consecutive frames of `frame` samples (a trailing partial frame is dropped).
pub fn rms_envelope(samples: &[f32], frame: usize) -> Vec<f64> {
    assert!(frame > 0, "frame length must be positive");
    samples
        .chunks_exact(frame)
        .map(|c| (c.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / frame as f64).sqrt())
        .collect()
}

/// Pearson correlation of two equally long series; 0 when either is constant.
pub fn pearson(a: &[f64], b: &[f64]) -> f64 {
    assert_eq!(a.len(), b.len(), "series lengths differ");
    let n = a.len() as f64;
    if a.is_empty() {
        return 0.0;
    }
    let mean_a = a.iter().sum::<f64>() / n;
    let mean_b = b.iter().sum::<f64>() / n;
    let (mut cov, mut var_a, mut var_b) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        let (dx, dy) = (x - mean_a, y - mean_b);
        cov += dx * dy;
        var_a += dx * dx;
        var_b += dy * dy;
    }
    if var_a <= f64::EPSILON || var_b <= f64::EPSILON {
        return 0.0;
    }
    cov / (var_a.sqrt() * var_b.sqrt())
}

/// Highest Pearson correlation between `captured` and the periodic `reference` envelope over every cyclic lag, with
/// that lag in frames. `captured` may span several periods of `reference`.
pub fn best_cyclic_correlation(captured: &[f64], reference: &[f64]) -> (f64, usize) {
    assert!(!reference.is_empty(), "empty reference envelope");
    let period = reference.len();
    let mut shifted = vec![0.0; captured.len()];
    let mut best = (f64::MIN, 0usize);
    for lag in 0..period {
        for (i, v) in shifted.iter_mut().enumerate() {
            *v = reference[(i + lag) % period];
        }
        let c = pearson(captured, &shifted);
        if c > best.0 {
            best = (c, lag);
        }
    }
    best
}

/// Play `clip` (mono, [`RENDER_RATE`]) looped for `duration` at `gain` through the default output (console role) in
/// shared mode and block until the tail has played. `on_started` runs once, right after the stream started.
/// COM is initialised (MTA) on the calling thread; call it from a thread that owns no other COM state.
#[cfg(windows)]
pub fn play_loop(clip: &[f32], gain: f32, duration: std::time::Duration, on_started: &mut dyn FnMut()) -> Result<(), String> {
    use std::time::{Duration, Instant};
    use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

    const CHANNELS: usize = 2;
    const BUFFER_HNS: i64 = 1_000_000;
    const FADE_FRAMES: u64 = 480;

    if clip.is_empty() {
        return Err("empty clip".to_string());
    }
    if !(gain.is_finite() && (0.0..=1.0).contains(&gain)) {
        return Err(format!("gain {gain} is outside 0..=1"));
    }
    let hr = wasapi::initialize_mta();
    if hr.is_err() {
        return Err(format!("COM initialisation failed: {hr:?}"));
    }
    let e = |what: &str, err: &dyn std::fmt::Display| format!("speech playback: {what}: {err}");
    let enumerator = DeviceEnumerator::new().map_err(|x| e("device enumerator", &x))?;
    let device = enumerator.get_default_device(Direction::Render).map_err(|x| e("default output", &x))?;
    let mut client = device.get_iaudioclient().map_err(|x| e("audio client", &x))?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RENDER_RATE as usize, CHANNELS, None);
    client
        .initialize_client(
            &format,
            Direction::Render,
            StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: BUFFER_HNS },
            None,
        )
        .map_err(|x| e("initialize", &x))?;
    let event = client.set_get_eventhandle().map_err(|x| e("event handle", &x))?;
    let render = client.get_audiorenderclient().map_err(|x| e("render client", &x))?;
    let buffer_frames = client.get_buffer_size().map_err(|x| e("buffer size", &x))?;

    let total = (duration.as_secs_f64() * f64::from(RENDER_RATE)).round() as u64;
    let mut done = 0u64;
    let mut bytes: Vec<u8> = Vec::new();
    let fill = |frames: usize, done: &mut u64, bytes: &mut Vec<u8>| {
        bytes.clear();
        bytes.reserve(frames * CHANNELS * 4);
        for _ in 0..frames {
            let sample = if *done < total {
                let envelope = ((*done).min(total - *done - 1) as f64 / FADE_FRAMES as f64).min(1.0) as f32;
                clip[(*done % clip.len() as u64) as usize] * gain * envelope
            } else {
                0.0
            };
            if *done < total {
                *done += 1;
            }
            for _ in 0..CHANNELS {
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
    };

    let space = client.get_available_space_in_frames().map_err(|x| e("available space", &x))?;
    let first = u64::from(space).min(total - done) as usize;
    fill(first, &mut done, &mut bytes);
    render.write_to_device(&bytes, None).map_err(|x| e("write", &x))?;
    client.start_stream().map_err(|x| e("start", &x))?;
    on_started();

    let result = (|| -> Result<(), String> {
        while done < total {
            if event.wait_for_event(2_000).is_err() {
                return Err("speech playback: the output device stopped requesting audio (event timeout)".to_string());
            }
            let space = client.get_available_space_in_frames().map_err(|x| e("available space", &x))?;
            let frames = u64::from(space).min(total - done) as usize;
            if frames > 0 {
                fill(frames, &mut done, &mut bytes);
                render.write_to_device(&bytes, None).map_err(|x| e("write", &x))?;
            }
        }
        let buffer = Duration::from_secs_f64(f64::from(buffer_frames) / f64::from(RENDER_RATE));
        let deadline = Instant::now() + buffer + Duration::from_millis(200);
        while Instant::now() < deadline {
            match client.get_current_padding() {
                Ok(0) => break,
                Ok(_) => std::thread::sleep(Duration::from_millis(5)),
                Err(x) => return Err(e("padding", &x)),
            }
        }
        Ok(())
    })();
    let stopped = client.stop_stream();
    result?;
    stopped.map_err(|x| e("stop", &x))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_is_six_seconds_of_16k_mono() {
        let (samples, rate) = load_wav_mono(&speech_fixture()).expect("fixture loads");
        assert_eq!(rate, 16_000);
        assert_eq!(samples.len(), 96_000);
        let rms = (samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / samples.len() as f64).sqrt();
        assert!(rms > 0.01, "the fixture is audible (rms {rms})");
    }

    #[test]
    fn upsampling_is_seamless_and_exact_in_length() {
        let clip = [0.0f32, 0.3, -0.3];
        let up = to_render_rate(&clip, 16_000).expect("x3");
        assert_eq!(up.len(), 9);
        assert_eq!(up[0], 0.0);
        assert!((up[1] - 0.1).abs() < 1e-6 && (up[3] - 0.3).abs() < 1e-6);
        // The last sample leads back into the first one.
        assert!((up[8] - (-0.1)).abs() < 1e-6, "seam value {}", up[8]);
        assert_eq!(to_render_rate(&clip, 48_000).expect("as is"), clip.to_vec());
        assert!(to_render_rate(&clip, 44_100).is_err());
        assert!(to_render_rate(&[], 16_000).is_err());
    }

    #[test]
    fn a_shifted_copy_is_found_and_noise_is_rejected() {
        let (samples, rate) = load_wav_mono(&speech_fixture()).expect("fixture loads");
        let frame = (rate / 50) as usize;
        let reference = rms_envelope(&samples, frame);
        assert_eq!(reference.len(), 300);
        let looped_from = |start: usize| -> Vec<f32> {
            (0..10 * rate as usize).map(|i| samples[(start + i) % samples.len()] * 0.4).collect()
        };
        // 10 s of the looped clip starting exactly 68 frames (1.36 s) in, scaled: a perfect match at that lag.
        let (corr, lag) = best_cyclic_correlation(&rms_envelope(&looped_from(68 * frame), frame), &reference);
        assert!(corr > 0.999, "aligned correlation {corr}");
        assert_eq!(lag, 68);
        // Half a frame off (1.37 s, as a real capture would be): still a clear match at the neighbouring lag.
        let (corr, lag) = best_cyclic_correlation(&rms_envelope(&looped_from(137 * frame / 2), frame), &reference);
        assert!(corr > 0.9, "half-frame correlation {corr}");
        assert!(lag == 68 || lag == 69, "half-frame lag {lag}");
        // Control: white-ish noise does not look like the clip.
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let noise: Vec<f32> = (0..10 * rate as usize)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                ((x >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.2
            })
            .collect();
        let (noise_corr, _) = best_cyclic_correlation(&rms_envelope(&noise, frame), &reference);
        assert!(noise_corr < 0.4, "noise correlation {noise_corr}");
    }

    #[test]
    fn pearson_handles_constant_series() {
        assert_eq!(pearson(&[1.0, 1.0, 1.0], &[0.0, 1.0, 2.0]), 0.0);
        assert!((pearson(&[0.0, 1.0, 2.0], &[0.0, 2.0, 4.0]) - 1.0).abs() < 1e-12);
    }
}

//! Shared-mode rendering of a test tone (or digital silence) on the default output device or an output named by
//! its endpoint id. Used by `AudioPlatform::play_test_tone` (onboarding self-test) and by the `tone-player` test
//! helper.

use std::f64::consts::TAU;
use std::time::{Duration, Instant};

use audio_pipeline::{PipelineError, Result};
use wasapi::{DeviceEnumerator, Direction, Role, SampleType, StreamMode, WaveFormat};

use super::devices::{resolve_endpoint, wasapi_error};

/// Render rate; the audio engine converts to the device rate (autoconvert).
const RATE: u32 = 48_000;
/// Rendered channels (the same sample on both).
const CHANNELS: usize = 2;
/// Requested device buffer: 100 ms, robust against scheduling hiccups of the feeding thread.
const BUFFER_HNS: i64 = 1_000_000;
/// Fade-in / fade-out length, avoids clicks at the start and the end of the tone.
const FADE_FRAMES: u64 = 480;
/// Longest tone accepted.
pub const MAX_TONE: Duration = Duration::from_secs(600);

/// What to play.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneSpec {
    /// Sine frequency in Hz (ignored when `amplitude` is 0).
    pub frequency_hz: f32,
    /// Peak amplitude 0..=1; 0 renders digital silence (an active session without sound).
    pub amplitude: f32,
    /// How long to play.
    pub duration: Duration,
}

impl ToneSpec {
    /// Check the parameters.
    pub fn validate(&self) -> Result<()> {
        let nyquist = RATE as f32 / 2.0;
        if !(self.amplitude.is_finite() && (0.0..=1.0).contains(&self.amplitude)) {
            return Err(PipelineError::InvalidArgument(format!("tone amplitude {} is outside 0..=1", self.amplitude)));
        }
        if self.amplitude > 0.0 && !(self.frequency_hz.is_finite() && self.frequency_hz > 0.0 && self.frequency_hz < nyquist) {
            return Err(PipelineError::InvalidArgument(format!("tone frequency {} Hz is outside (0, {nyquist})", self.frequency_hz)));
        }
        if self.duration.is_zero() || self.duration > MAX_TONE {
            return Err(PipelineError::InvalidArgument(format!("tone duration {:?} is outside (0, {:?}]", self.duration, MAX_TONE)));
        }
        Ok(())
    }
}

/// Sine generator with a linear fade at both ends.
struct SineSource {
    amplitude: f64,
    step: f64,
    phase: f64,
    total: u64,
    done: u64,
}

impl SineSource {
    fn new(spec: &ToneSpec) -> Self {
        let total = (spec.duration.as_secs_f64() * f64::from(RATE)).round() as u64;
        Self {
            amplitude: f64::from(spec.amplitude),
            step: TAU * f64::from(spec.frequency_hz) / f64::from(RATE),
            phase: 0.0,
            total,
            done: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.total - self.done
    }

    /// Append `frames` frames of little-endian f32 stereo to `out`; past the end it writes silence.
    fn fill(&mut self, frames: usize, out: &mut Vec<u8>) {
        out.clear();
        out.reserve(frames * CHANNELS * 4);
        for _ in 0..frames {
            let sample = if self.done < self.total && self.amplitude > 0.0 {
                let from_start = self.done;
                let to_end = self.total - self.done - 1;
                let envelope = (from_start.min(to_end) as f64 / FADE_FRAMES as f64).min(1.0);
                let value = self.amplitude * envelope * self.phase.sin();
                self.phase = (self.phase + self.step) % TAU;
                value as f32
            } else {
                0.0
            };
            if self.done < self.total {
                self.done += 1;
            }
            for _ in 0..CHANNELS {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
    }
}

/// Play `spec` through the default output (console role) in shared mode and block until it has been
/// heard. `on_started` runs once, right after the stream started. COM (MTA) must be initialised on the
/// calling thread, and every object created here stays on it.
pub fn render_tone(spec: &ToneSpec, on_started: &mut dyn FnMut()) -> Result<()> {
    render_tone_on(None, Role::Console, spec, on_started)
}

/// [`render_tone`] on the active output endpoint `device_id` names, or without an id on the Windows default
/// output for `role` (`Role::Console`: the endpoint `AudioPlatform::default_output_id` names;
/// `Role::Communications`: the stream a meeting app opens).
pub fn render_tone_on(device_id: Option<&str>, role: Role, spec: &ToneSpec, on_started: &mut dyn FnMut()) -> Result<()> {
    spec.validate()?;
    let context = "test tone";
    let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error(context, &e))?;
    let device = resolve_endpoint(&enumerator, Direction::Render, device_id, role)?;
    let mut client = device.get_iaudioclient().map_err(|e| wasapi_error(context, &e))?;
    let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, CHANNELS, None);
    client
        .initialize_client(
            &format,
            Direction::Render,
            StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: BUFFER_HNS },
            None,
        )
        .map_err(|e| wasapi_error(context, &e))?;
    let event = client.set_get_eventhandle().map_err(|e| wasapi_error(context, &e))?;
    let render = client.get_audiorenderclient().map_err(|e| wasapi_error(context, &e))?;
    let buffer_frames = client.get_buffer_size().map_err(|e| wasapi_error(context, &e))?;

    let mut source = SineSource::new(spec);
    let mut bytes = Vec::new();
    let space = client.get_available_space_in_frames().map_err(|e| wasapi_error(context, &e))?;
    let first = (space as u64).min(source.remaining()) as usize;
    source.fill(first, &mut bytes);
    render.write_to_device(&bytes, None).map_err(|e| wasapi_error(context, &e))?;
    client.start_stream().map_err(|e| wasapi_error(context, &e))?;
    on_started();

    let result = (|| -> Result<()> {
        while source.remaining() > 0 {
            if event.wait_for_event(2_000).is_err() {
                return Err(PipelineError::SourceUnavailable(format!(
                    "{context}: the output device stopped requesting audio (event timeout)"
                )));
            }
            let space = client.get_available_space_in_frames().map_err(|e| wasapi_error(context, &e))?;
            let frames = (space as u64).min(source.remaining()) as usize;
            if frames > 0 {
                source.fill(frames, &mut bytes);
                render.write_to_device(&bytes, None).map_err(|e| wasapi_error(context, &e))?;
            }
        }
        // Let the queued tail play out before stopping (at most one buffer plus a margin).
        let buffer = Duration::from_secs_f64(f64::from(buffer_frames) / f64::from(RATE));
        let deadline = Instant::now() + buffer + Duration::from_millis(200);
        while Instant::now() < deadline {
            match client.get_current_padding() {
                Ok(0) => break,
                Ok(_) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(wasapi_error(context, &e)),
            }
        }
        Ok(())
    })();
    let stopped = client.stop_stream();
    result?;
    stopped.map_err(|e| wasapi_error(context, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_parameters_are_validated() {
        let ok = ToneSpec { frequency_hz: 1_000.0, amplitude: 0.1, duration: Duration::from_secs(1) };
        assert!(ok.validate().is_ok());
        assert!(ToneSpec { amplitude: 1.5, ..ok }.validate().is_err());
        assert!(ToneSpec { amplitude: f32::NAN, ..ok }.validate().is_err());
        assert!(ToneSpec { frequency_hz: 30_000.0, ..ok }.validate().is_err());
        assert!(ToneSpec { frequency_hz: 0.0, ..ok }.validate().is_err());
        assert!(ToneSpec { frequency_hz: 0.0, amplitude: 0.0, ..ok }.validate().is_ok(), "silence ignores frequency");
        assert!(ToneSpec { duration: Duration::ZERO, ..ok }.validate().is_err());
        assert!(ToneSpec { duration: MAX_TONE + Duration::from_secs(1), ..ok }.validate().is_err());
    }

    #[test]
    fn generator_produces_a_faded_sine_of_the_right_length() {
        let spec = ToneSpec { frequency_hz: 1_000.0, amplitude: 0.1, duration: Duration::from_millis(100) };
        let mut source = SineSource::new(&spec);
        assert_eq!(source.remaining(), 4_800);
        let mut bytes = Vec::new();
        source.fill(4_800, &mut bytes);
        assert_eq!(source.remaining(), 0);
        let left: Vec<f32> =
            bytes.as_chunks::<8>().0.iter().map(|frame| f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]])).collect();
        assert_eq!(left.len(), 4_800);
        assert_eq!(left[0], 0.0, "fade starts at zero");
        let peak = left.iter().fold(0.0_f32, |m, &v| m.max(v.abs()));
        assert!((peak - 0.1).abs() < 1e-3, "peak {peak}");
        assert!(left[4_799].abs() < 1e-3, "fade ends near zero");
        // Past the end only silence is produced.
        source.fill(16, &mut bytes);
        assert!(bytes.iter().all(|&b| b == 0));
    }
}

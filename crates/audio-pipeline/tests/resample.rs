//! Conversion of device rates to the 48 kHz pipeline rate.

mod common;

use audio_pipeline::impls::resample::RubatoResampler;
use audio_pipeline::Resampler;
use common::{channel, rms, tone};

/// Phase of the angular frequency `w` (radians per sample) in `x`, whose first sample has index `start`.
fn phase(x: &[f32], start: usize, w: f64) -> f64 {
    let (mut re, mut im) = (0.0f64, 0.0f64);
    for (k, &v) in x.iter().enumerate() {
        let n = (start + k) as f64;
        re += f64::from(v) * (w * n).cos();
        im -= f64::from(v) * (w * n).sin();
    }
    im.atan2(re)
}

fn sine(freq: f64, index: usize, rate: f64) -> f32 {
    (0.5 * (2.0 * std::f64::consts::PI * freq * index as f64 / rate).sin()) as f32
}

#[test]
fn resampler_converts_44100_tone_to_48000() {
    // A 44.1 kHz stereo device (1 kHz left, 3 kHz right) delivered in 10 ms blocks for 2 s.
    let mut r = RubatoResampler::new(44_100, 48_000, 2).expect("resampler");
    assert_eq!((r.input_rate(), r.output_rate(), r.channels()), (44_100, 48_000, 2));
    let input: Vec<f32> = (0..88_200).flat_map(|i| [sine(1_000.0, i, 44_100.0), sine(3_000.0, i, 44_100.0)]).collect();
    let mut out = Vec::new();
    for block in input.chunks(441 * 2) {
        r.process(block, &mut out).expect("process");
    }
    r.flush(&mut out).expect("flush");
    assert_eq!(out.len(), 96_000 * 2, "exactly 2 s at 48 kHz after the flush (filter delay compensated)");

    let (left, right) = (channel(&out, 0), channel(&out, 1));
    let mid = 4_800..91_200;
    let (l, rr) = (&left[mid.clone()], &right[mid.clone()]);
    assert!((tone(l, 1_000.0, 48_000.0) - 0.5).abs() < 0.01, "left tone {}", tone(l, 1_000.0, 48_000.0));
    assert!((tone(rr, 3_000.0, 48_000.0) - 0.5).abs() < 0.01, "right tone {}", tone(rr, 3_000.0, 48_000.0));
    assert!(tone(l, 3_000.0, 48_000.0) < 0.005, "the channels stay apart");
    assert!(tone(rr, 1_000.0, 48_000.0) < 0.005, "the channels stay apart");

    // No time shift: the filter delay is compensated to within one output sample (20.8 µs).
    let ideal: Vec<f32> = mid.clone().map(|n| sine(1_000.0, n, 48_000.0)).collect();
    let w = 2.0 * std::f64::consts::PI * 1_000.0 / 48_000.0;
    let mut shift = (phase(&ideal, mid.start, w) - phase(l, mid.start, w)) / w;
    let period = 48.0;
    shift = (shift + period / 2.0).rem_euclid(period) - period / 2.0;
    assert!(shift.abs() < 1.0, "output shifted by {shift:.3} samples against the input timeline");
    let error: Vec<f32> = l.iter().zip(&ideal).map(|(a, b)| a - b).collect();
    assert!(rms(&error) < 0.05, "difference to the ideal 48 kHz tone: RMS {}", rms(&error));

    // The converter is reusable after a flush (next recording or a reopened device).
    let mut again = Vec::new();
    r.process(&input[..4_410 * 2], &mut again).expect("process");
    r.flush(&mut again).expect("flush");
    assert_eq!(again.len(), 4_800 * 2);
}

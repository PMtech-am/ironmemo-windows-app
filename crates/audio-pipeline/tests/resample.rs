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

/// D63 (docs/11 row A94): a hands-free microphone delivers 8 kHz (CVSD) or 16 kHz (mSBC), some devices 96 or 192 kHz.
/// Upsampling leaves images of a tone at f at rate - f and rate + f; downsampling folds a tone above 24 kHz back to
/// |f - k * 48 kHz|. With the septic polynomial for every rate the images of 3 kHz at 8 kHz were 19 dB below the tone
/// and the aliases were at full level; the sinc filter must keep both 60 dB down, the tone flat and the timeline in
/// place.
#[test]
fn low_and_high_device_rates_convert_without_images_or_aliases() {
    let cases: [(u32, &[f64]); 4] = [
        (8_000, &[300.0, 1_000.0, 2_000.0, 3_000.0, 3_400.0]),
        (16_000, &[500.0, 2_000.0, 4_000.0, 6_000.0, 7_000.0]),
        (96_000, &[1_000.0, 30_000.0, 40_000.0]),
        (192_000, &[1_000.0, 30_000.0, 60_000.0, 90_000.0]),
    ];
    let db = |x: f32| 20.0 * (x.max(1e-9) / 0.5).log10();
    for (rate, tones) in cases {
        for &f in tones {
            let mut r = RubatoResampler::new(rate, 48_000, 1).expect("resampler");
            let input: Vec<f32> = (0..rate as usize * 2).map(|i| sine(f, i, f64::from(rate))).collect();
            let mut out = Vec::new();
            for block in input.chunks(rate as usize / 100) {
                r.process(block, &mut out).expect("process");
            }
            r.flush(&mut out).expect("flush");
            assert_eq!(out.len(), 96_000, "{rate} Hz: exactly 2 s at 48 kHz");
            let mid = &out[4_800..91_200];
            if f < 24_000.0 {
                let level = db(tone(mid, f as f32, 48_000.0));
                println!("D63 {rate} Hz -> 48 kHz, tone {f} Hz: level {level:.2} dB");
                assert!(level.abs() < 0.5, "{rate} Hz, tone {f} Hz: level {level:.2} dB");
                for image in [f64::from(rate) - f, f64::from(rate) + f] {
                    if image.abs() < 24_000.0 && f64::from(rate) < 48_000.0 {
                        let level = db(tone(mid, image.abs() as f32, 48_000.0));
                        println!("D63 {rate} Hz -> 48 kHz, tone {f} Hz: image at {image} Hz {level:.1} dB");
                        assert!(level < -60.0, "{rate} Hz, tone {f} Hz: image at {image} Hz only {level:.1} dB down");
                    }
                }
                // No time shift: the filter delay is compensated to within one output sample.
                let ideal: Vec<f32> = (4_800..91_200).map(|n| sine(f, n, 48_000.0)).collect();
                let w = 2.0 * std::f64::consts::PI * f / 48_000.0;
                let period = 48_000.0 / f;
                let mut shift = (phase(&ideal, 4_800, w) - phase(mid, 4_800, w)) / w;
                shift = (shift + period / 2.0).rem_euclid(period) - period / 2.0;
                println!("D63 {rate} Hz -> 48 kHz, tone {f} Hz: shift {shift:.3} samples");
                assert!(shift.abs() < 0.1, "{rate} Hz, tone {f} Hz: output shifted by {shift:.3} samples");
            } else {
                let m = f.rem_euclid(48_000.0);
                let folded = if m > 24_000.0 { 48_000.0 - m } else { m };
                let level = db(tone(mid, folded as f32, 48_000.0));
                println!("D63 {rate} Hz -> 48 kHz, tone {f} Hz: alias at {folded} Hz {level:.1} dB");
                assert!(level < -60.0, "{rate} Hz, tone {f} Hz: alias at {folded} Hz only {level:.1} dB down");
            }
        }
    }
}

/// D63: the start-up trim is the interpolator's exact delay rounded to the nearest output frame, so every device rate
/// lines up with the timeline within half an output frame, fractional ratios included (rubato's own `output_delay()`
/// left the output a whole frame early at 8, 16 and 32 kHz and 0.65 of a frame early at 44.1 kHz).
#[test]
fn every_device_rate_lines_up_within_half_an_output_frame() {
    let f = 1_000.0;
    for rate in [8_000u32, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 88_200, 96_000, 176_400, 192_000] {
        let mut r = RubatoResampler::new(rate, 48_000, 1).expect("resampler");
        let input: Vec<f32> = (0..rate as usize * 2).map(|i| sine(f, i, f64::from(rate))).collect();
        let mut out = Vec::new();
        for block in input.chunks(rate as usize / 100) {
            r.process(block, &mut out).expect("process");
        }
        r.flush(&mut out).expect("flush");
        assert_eq!(out.len(), 96_000, "{rate} Hz: exactly 2 s at 48 kHz");
        let mid = &out[4_800..91_200];
        let ideal: Vec<f32> = (4_800..91_200).map(|n| sine(f, n, 48_000.0)).collect();
        let w = 2.0 * std::f64::consts::PI * f / 48_000.0;
        let period = 48_000.0 / f;
        let mut shift = (phase(&ideal, 4_800, w) - phase(mid, 4_800, w)) / w;
        shift = (shift + period / 2.0).rem_euclid(period) - period / 2.0;
        println!("D63 {rate} Hz -> 48 kHz: shift {shift:.3} output frames");
        assert!(shift.abs() <= 0.5, "{rate} Hz: output shifted by {shift:.3} output frames");
    }
}

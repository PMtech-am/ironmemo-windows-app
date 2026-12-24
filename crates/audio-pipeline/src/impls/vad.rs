//! Voice activity detection on `earshot` 2.0.0 (tiny neural model, 19 KiB weights, no ONNX, no C).
//! earshot needs 16 kHz mono frames of 256 samples (16 ms); 48 kHz input is low-pass filtered and
//! decimated by 3 here. The VAD only builds a speech map — it never removes captured audio.

use crate::{PipelineError, Result, Vad, VadFrame};

/// earshot input rate.
pub const VAD_RATE: u32 = earshot::SAMPLE_RATE as u32;
/// earshot frame length at [`VAD_RATE`].
pub const VAD_FRAME: usize = earshot::FRAME_SIZE;

/// Windowed-sinc low-pass (Hamming, 63 taps, cut-off 7 kHz at 48 kHz) followed by keep-every-3rd.
struct Decimator3 {
    taps: Vec<f32>,
    history: Vec<f32>,
    pos: usize,
    phase: usize,
}

impl Decimator3 {
    fn new() -> Self {
        let n = 63usize;
        let fc = 7_000.0f32 / 48_000.0;
        let m = (n - 1) as f32 / 2.0;
        let mut taps: Vec<f32> = (0..n)
            .map(|k| {
                let t = k as f32 - m;
                let sinc = if t == 0.0 {
                    2.0 * fc
                } else {
                    (2.0 * std::f32::consts::PI * fc * t).sin() / (std::f32::consts::PI * t)
                };
                let w = 0.54 - 0.46 * (2.0 * std::f32::consts::PI * k as f32 / (n - 1) as f32).cos();
                sinc * w
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Self { history: vec![0.0; n], taps, pos: 0, phase: 0 }
    }

    fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = self.taps.len();
        for &x in input {
            self.history[self.pos] = x;
            self.pos = (self.pos + 1) % n;
            if self.phase == 0 {
                let mut acc = 0.0f32;
                for (k, &h) in self.taps.iter().enumerate() {
                    // history[pos - 1 - k] is the k-th most recent sample
                    let idx = (self.pos + n - 1 - k) % n;
                    acc += h * self.history[idx];
                }
                out.push(acc);
            }
            self.phase = (self.phase + 1) % 3;
        }
    }

    fn reset(&mut self) {
        self.history.iter_mut().for_each(|v| *v = 0.0);
        self.pos = 0;
        self.phase = 0;
    }
}

/// [`Vad`] implementation for 16 kHz or 48 kHz mono input.
pub struct EarshotVad {
    detector: Box<earshot::Detector>,
    input_rate: u32,
    decimator: Option<Decimator3>,
    pending: Vec<f32>,
    scratch: Vec<f32>,
    frames_done: u64,
}

impl EarshotVad {
    /// Create a detector for `input_rate` (16 000 or 48 000).
    pub fn new(input_rate: u32) -> Result<Self> {
        let decimator = match input_rate {
            16_000 => None,
            48_000 => Some(Decimator3::new()),
            other => return Err(PipelineError::InvalidArgument(format!("VAD input rate {other} unsupported (16000 or 48000)"))),
        };
        Ok(Self {
            detector: earshot::Detector::default_boxed(),
            input_rate,
            decimator,
            pending: Vec::with_capacity(VAD_FRAME * 4),
            scratch: Vec::with_capacity(VAD_FRAME * 4),
            frames_done: 0,
        })
    }

    fn ratio(&self) -> u64 {
        u64::from(self.input_rate / VAD_RATE)
    }
}

impl Vad for EarshotVad {
    fn input_rate(&self) -> u32 {
        self.input_rate
    }

    fn push(&mut self, mono: &[f32], out: &mut Vec<VadFrame>) -> Result<()> {
        self.scratch.clear();
        match self.decimator.as_mut() {
            Some(d) => d.push(mono, &mut self.scratch),
            None => self.scratch.extend_from_slice(mono),
        }
        self.pending.extend_from_slice(&self.scratch);
        let ratio = self.ratio();
        let mut consumed = 0usize;
        while self.pending.len() - consumed >= VAD_FRAME {
            let frame = &self.pending[consumed..consumed + VAD_FRAME];
            let score = self.detector.predict(frame);
            out.push(VadFrame {
                start_sample: self.frames_done * VAD_FRAME as u64 * ratio,
                len: (VAD_FRAME as u64 * ratio) as u32,
                probability: score.as_f32(),
                speech: score.is_voice(),
            });
            self.frames_done += 1;
            consumed += VAD_FRAME;
        }
        self.pending.drain(..consumed);
        Ok(())
    }

    fn reset(&mut self) {
        self.detector.reset();
        if let Some(d) = self.decimator.as_mut() {
            d.reset();
        }
        self.pending.clear();
        self.frames_done = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic white noise in [-amp, amp].
    fn noise(len: usize, amp: f32, seed: u64) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ((s >> 33) as f32 / (1u64 << 31) as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    #[test]
    fn frames_are_counted_in_input_samples() {
        let mut vad = EarshotVad::new(48_000).expect("vad");
        let mut out = Vec::new();
        // 1 s in uneven chunks: 48000 / 768 = 62 whole frames
        let x = vec![0.0f32; 48_000];
        for chunk in x.chunks(1_000) {
            vad.push(chunk, &mut out).expect("push");
        }
        assert_eq!(out.len(), 62);
        for (i, f) in out.iter().enumerate() {
            assert_eq!(f.start_sample, i as u64 * 768);
            assert_eq!(f.len, 768);
        }
    }

    #[test]
    fn silence_and_quiet_noise_are_not_speech() {
        let mut vad = EarshotVad::new(48_000).expect("vad");
        let mut out = Vec::new();
        vad.push(&vec![0.0f32; 48_000 * 2], &mut out).expect("push");
        vad.push(&noise(48_000 * 2, 0.01, 7), &mut out).expect("push"); // about -40 dBFS
        let speech = out.iter().filter(|f| f.speech).count();
        assert!(speech * 20 <= out.len(), "{speech} of {} frames flagged as speech", out.len());
        vad.reset();
        let mut after = Vec::new();
        vad.push(&vec![0.0f32; 768], &mut after).expect("push");
        assert_eq!(after.first().map(|f| f.start_sample), Some(0));
    }

    #[test]
    fn rejects_unsupported_rate() {
        assert!(EarshotVad::new(44_100).is_err());
    }
}

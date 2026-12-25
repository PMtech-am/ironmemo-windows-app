//! Opus encoder and decoder on `unsafe-libopus` 0.2.0 — a pure-Rust (c2rust) port of libopus 1.3.1,
//! BSD-3-Clause. No C compiler or CMake is needed, so the same code builds on this PC and on CI runners
//! (decision D10 in QUESTIONS.md). We decode only files we wrote ourselves (export, tests).

use unsafe_libopus as unsafe_ffi;

use crate::{OpusEncoder, PipelineError, Result, OPUS_FRAME_SAMPLES, PIPELINE_SAMPLE_RATE};

/// Upper bound for one encoded packet (RFC 6716 allows at most 1275 bytes per frame).
const MAX_PACKET_BYTES: usize = 4_000;
/// Longest Opus frame: 120 ms at 48 kHz.
const MAX_FRAME_SAMPLES: usize = 5_760;
/// Encoder complexity 0..=10; 9 keeps quality and trims CPU on low-end laptops.
const COMPLEXITY: i32 = 9;

fn check_channels(channels: u16) -> Result<()> {
    if channels == 1 || channels == 2 {
        Ok(())
    } else {
        Err(PipelineError::InvalidArgument(format!("opus supports 1 or 2 channels, got {channels}")))
    }
}

/// Stereo (or mono) speech encoder: 48 kHz, 20 ms frames, VOIP application, voice signal hint.
pub struct LibopusEncoder {
    st: *mut unsafe_ffi::OpusEncoder,
    channels: u16,
    bitrate: u32,
    pre_skip: u16,
    scratch: Vec<u8>,
}

// SAFETY: `st` is a heap allocation owned exclusively by this value; libopus encoder state has no thread
// affinity and every access goes through `&mut self`.
unsafe impl Send for LibopusEncoder {}

impl LibopusEncoder {
    /// Create an encoder at [`PIPELINE_SAMPLE_RATE`] with the given channel count and bitrate (bits/s).
    pub fn new(channels: u16, bitrate: u32) -> Result<Self> {
        check_channels(channels)?;
        if !(6_000..=256_000).contains(&bitrate) {
            return Err(PipelineError::InvalidArgument(format!("opus bitrate out of range: {bitrate}")));
        }
        let mut err: i32 = 0;
        // SAFETY: valid rate/channels/application constants; `err` outlives the call.
        let st = unsafe {
            unsafe_ffi::opus_encoder_create(PIPELINE_SAMPLE_RATE as i32, i32::from(channels), unsafe_ffi::OPUS_APPLICATION_VOIP, &mut err)
        };
        if err != unsafe_ffi::OPUS_OK || st.is_null() {
            return Err(PipelineError::Codec(format!("opus_encoder_create failed ({err})")));
        }
        let mut enc = Self { st, channels, bitrate, pre_skip: 0, scratch: vec![0u8; MAX_PACKET_BYTES] };
        enc.set(unsafe_ffi::OPUS_SET_BITRATE_REQUEST, bitrate as i32)?;
        enc.set(unsafe_ffi::OPUS_SET_SIGNAL_REQUEST, unsafe_ffi::OPUS_SIGNAL_VOICE)?;
        enc.set(unsafe_ffi::OPUS_SET_COMPLEXITY_REQUEST, COMPLEXITY)?;
        // The server mixes both channels down to mono for speech recognition. In intensity-stereo bands (at 64 kbit/s
        // CELT codes everything above 5.6 kHz that way) the encoder may flip the phase of one channel, and a mono
        // downmix then cancels that band (RFC 8251; libopus: disabling it improves "the quality of mono downmixes").
        // Measured with the microphone picking up the remote side from speakers: 4 % of frames lost 6-10 dB at
        // 5.8-7.8 kHz in the downmix with inversion, none without it (decision D51).
        enc.set(unsafe_ffi::OPUS_SET_PHASE_INVERSION_DISABLED_REQUEST, 1)?;
        let mut lookahead: i32 = 0;
        // SAFETY: `enc.st` is a live encoder; GET_LOOKAHEAD writes one i32 through the reference.
        let rc = unsafe { unsafe_ffi::opus_encoder_ctl!(enc.st, unsafe_ffi::OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead) };
        if rc != unsafe_ffi::OPUS_OK {
            return Err(PipelineError::Codec(format!("OPUS_GET_LOOKAHEAD failed ({rc})")));
        }
        enc.pre_skip = u16::try_from(lookahead).map_err(|_| PipelineError::Codec(format!("unexpected opus lookahead {lookahead}")))?;
        Ok(enc)
    }

    fn set(&mut self, request: i32, value: i32) -> Result<()> {
        // SAFETY: `self.st` is a live encoder; SET requests take one i32 argument.
        let rc = unsafe { unsafe_ffi::opus_encoder_ctl!(self.st, request, value) };
        if rc == unsafe_ffi::OPUS_OK {
            Ok(())
        } else {
            Err(PipelineError::Codec(format!("opus ctl {request} failed ({rc})")))
        }
    }
}

impl Drop for LibopusEncoder {
    fn drop(&mut self) {
        if !self.st.is_null() {
            // SAFETY: created by opus_encoder_create and destroyed exactly once.
            unsafe { unsafe_ffi::opus_encoder_destroy(self.st) };
            self.st = std::ptr::null_mut();
        }
    }
}

impl OpusEncoder for LibopusEncoder {
    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        PIPELINE_SAMPLE_RATE
    }

    fn frame_samples(&self) -> usize {
        OPUS_FRAME_SAMPLES
    }

    fn pre_skip(&self) -> u16 {
        self.pre_skip
    }

    fn bitrate(&self) -> u32 {
        self.bitrate
    }

    fn encode_frame(&mut self, interleaved: &[f32], out: &mut Vec<u8>) -> Result<()> {
        let expected = OPUS_FRAME_SAMPLES * usize::from(self.channels);
        if interleaved.len() != expected {
            return Err(PipelineError::InvalidArgument(format!(
                "opus frame needs {expected} interleaved samples, got {}",
                interleaved.len()
            )));
        }
        // SAFETY: `interleaved` holds frame_size * channels floats; `scratch` has MAX_PACKET_BYTES bytes.
        let n = unsafe {
            unsafe_ffi::opus_encode_float(
                self.st,
                interleaved.as_ptr(),
                OPUS_FRAME_SAMPLES as i32,
                self.scratch.as_mut_ptr(),
                MAX_PACKET_BYTES as i32,
            )
        };
        if n < 0 {
            return Err(PipelineError::Codec(format!("opus_encode_float failed ({n})")));
        }
        out.clear();
        out.extend_from_slice(&self.scratch[..n as usize]);
        Ok(())
    }
}

/// Decoder for our own Opus packets (WAV export, tests).
pub struct LibopusDecoder {
    st: *mut unsafe_ffi::OpusDecoder,
    channels: u16,
}

// SAFETY: same ownership argument as for the encoder.
unsafe impl Send for LibopusDecoder {}

impl LibopusDecoder {
    /// Create a 48 kHz decoder.
    pub fn new(channels: u16) -> Result<Self> {
        check_channels(channels)?;
        let mut err: i32 = 0;
        // SAFETY: valid rate/channels; `err` outlives the call.
        let st = unsafe { unsafe_ffi::opus_decoder_create(PIPELINE_SAMPLE_RATE as i32, i32::from(channels), &mut err) };
        if err != unsafe_ffi::OPUS_OK || st.is_null() {
            return Err(PipelineError::Codec(format!("opus_decoder_create failed ({err})")));
        }
        Ok(Self { st, channels })
    }

    /// Channel count.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Decode one packet, appending interleaved samples to `out`; returns samples per channel.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize> {
        let ch = usize::from(self.channels);
        let start = out.len();
        out.resize(start + MAX_FRAME_SAMPLES * ch, 0.0);
        // SAFETY: `packet` is a valid slice; `out[start..]` has room for MAX_FRAME_SAMPLES * ch floats.
        let n = unsafe {
            unsafe_ffi::opus_decode_float(
                self.st,
                packet.as_ptr(),
                packet.len() as i32,
                out[start..].as_mut_ptr(),
                MAX_FRAME_SAMPLES as i32,
                0,
            )
        };
        if n < 0 {
            out.truncate(start);
            return Err(PipelineError::Codec(format!("opus_decode_float failed ({n})")));
        }
        out.truncate(start + n as usize * ch);
        Ok(n as usize)
    }
}

impl Drop for LibopusDecoder {
    fn drop(&mut self) {
        if !self.st.is_null() {
            // SAFETY: created by opus_decoder_create and destroyed exactly once.
            unsafe { unsafe_ffi::opus_decoder_destroy(self.st) };
            self.st = std::ptr::null_mut();
        }
    }
}

/// Version string of the bundled codec (for diagnostics).
pub fn codec_version() -> &'static str {
    unsafe_ffi::opus_get_version_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::PI;

    /// Goertzel power of `freq` in a mono signal at 48 kHz.
    fn tone_power(x: &[f32], freq: f32) -> f32 {
        let w = 2.0 * PI * freq / PIPELINE_SAMPLE_RATE as f32;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &v in x {
            let s0 = v + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        s1 * s1 + s2 * s2 - coeff * s1 * s2
    }

    fn channel(interleaved: &[f32], ch: usize) -> Vec<f32> {
        interleaved.as_chunks::<2>().0.iter().map(|f| f[ch]).collect()
    }

    #[test]
    fn stereo_round_trip_keeps_left_mic_and_right_remote_apart() {
        let mut enc = LibopusEncoder::new(2, crate::OPUS_BITRATE_DEFAULT).expect("encoder");
        let mut dec = LibopusDecoder::new(2).expect("decoder");
        let frames = 50; // 1 s
        let mut decoded = Vec::new();
        let mut packet = Vec::new();
        let mut total_bytes = 0usize;
        for f in 0..frames {
            let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2);
            for i in 0..OPUS_FRAME_SAMPLES {
                let t = (f * OPUS_FRAME_SAMPLES + i) as f32 / PIPELINE_SAMPLE_RATE as f32;
                pcm.push(0.3 * (2.0 * PI * 440.0 * t).sin()); // L = mic
                pcm.push(0.3 * (2.0 * PI * 1000.0 * t).sin()); // R = remote
            }
            enc.encode_frame(&pcm, &mut packet).expect("encode");
            assert!(!packet.is_empty() && packet.len() <= MAX_PACKET_BYTES);
            total_bytes += packet.len();
            let n = dec.decode(&packet, &mut decoded).expect("decode");
            assert_eq!(n, OPUS_FRAME_SAMPLES);
        }
        let skip = usize::from(enc.pre_skip()) * 2;
        let body = &decoded[skip..];
        let (l, r) = (channel(body, 0), channel(body, 1));
        assert!(tone_power(&l, 440.0) > 50.0 * tone_power(&l, 1000.0), "left channel must carry 440 Hz");
        assert!(tone_power(&r, 1000.0) > 50.0 * tone_power(&r, 440.0), "right channel must carry 1000 Hz");
        let avg = total_bytes / frames;
        assert!((40..=400).contains(&avg), "average packet {avg} bytes is implausible for 48 kbps");
    }

    #[test]
    fn rejects_wrong_frame_length_and_bad_config() {
        let mut enc = LibopusEncoder::new(2, 48_000).expect("encoder");
        let mut out = Vec::new();
        assert!(matches!(enc.encode_frame(&[0.0; 100], &mut out), Err(PipelineError::InvalidArgument(_))));
        assert!(LibopusEncoder::new(3, 48_000).is_err());
        assert!(LibopusEncoder::new(2, 1_000).is_err());
        assert!(enc.pre_skip() > 0, "libopus reports a non-zero lookahead");
        assert!(codec_version().contains("1.3.1"));
    }

    /// Deterministic white noise in [-a, a] (xorshift64).
    fn noise(seed: u64, n: usize, a: f32) -> Vec<f32> {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((s >> 40) as f32 / (1u64 << 24) as f32 * 2.0 - 1.0) * a
            })
            .collect()
    }

    fn band_power(x: &[f32], freqs: &[f32]) -> f64 {
        freqs.iter().map(|&f| f64::from(tone_power(x, f))).sum()
    }

    /// Encode `l`/`r` with our encoder at 64 kbit/s (phase inversion allowed again when `inversion`), decode, mix
    /// down to mono as the server does and compare the 5.8-7.8 kHz energy of every 20 ms frame with the downmix of
    /// the input. Returns the share of frames that lost more than 6 dB and the lowest ratio in dB.
    fn downmix_holes(l: &[f32], r: &[f32], inversion: bool) -> (f64, f64) {
        let mut enc = LibopusEncoder::new(2, 64_000).expect("encoder");
        if inversion {
            enc.set(unsafe_ffi::OPUS_SET_PHASE_INVERSION_DISABLED_REQUEST, 0).expect("ctl");
        }
        let mut dec = LibopusDecoder::new(2).expect("decoder");
        let frames = l.len() / OPUS_FRAME_SAMPLES;
        let (mut decoded, mut packet) = (Vec::new(), Vec::new());
        for f in 0..frames {
            let mut pcm = Vec::with_capacity(OPUS_FRAME_SAMPLES * 2);
            for i in f * OPUS_FRAME_SAMPLES..(f + 1) * OPUS_FRAME_SAMPLES {
                pcm.push(l[i]);
                pcm.push(r[i]);
            }
            enc.encode_frame(&pcm, &mut packet).expect("encode");
            dec.decode(&packet, &mut decoded).expect("decode");
        }
        let skip = usize::from(enc.pre_skip());
        let (dl, dr) = (channel(&decoded, 0), channel(&decoded, 1));
        let band: Vec<f32> = (0..11).map(|k| 5_800.0 + 200.0 * k as f32).collect();
        let (mut holes, mut worst, mut n) = (0usize, f64::MAX, 0usize);
        for f in 10..frames - 1 {
            let (a, b) = (f * OPUS_FRAME_SAMPLES, (f + 1) * OPUS_FRAME_SAMPLES);
            let input: Vec<f32> = (a..b).map(|i| 0.5 * (l[i] + r[i])).collect();
            let output: Vec<f32> = (a..b).map(|i| 0.5 * (dl[i + skip] + dr[i + skip])).collect();
            let ratio = 10.0 * (band_power(&output, &band) / band_power(&input, &band)).log10();
            worst = worst.min(ratio);
            if ratio < -6.0 {
                holes += 1;
            }
            n += 1;
        }
        (holes as f64 / n as f64, worst)
    }

    #[test]
    fn mono_downmix_of_an_echoed_remote_side_keeps_the_high_band() {
        // The microphone hears the remote side from the speakers 7 ms late, plus its own noise: the channels are
        // correlated, which is where CELT intensity stereo flips the phase of one of them (D51).
        let n = OPUS_FRAME_SAMPLES * 300;
        let own = noise(1, n, 0.35);
        let remote = noise(2, n, 0.35);
        let mic: Vec<f32> = (0..n).map(|i| 0.5 * if i >= 336 { remote[i - 336] } else { 0.0 } + 0.15 * own[i]).collect();
        let (holes, worst) = downmix_holes(&mic, &remote, false);
        assert_eq!(holes, 0.0, "frames that lost more than 6 dB at 5.8-7.8 kHz in the mono downmix (worst {worst:.1} dB)");
        // Control: the libopus default (phase inversion allowed) cancels part of that band in some frames.
        let (holes_inv, worst_inv) = downmix_holes(&mic, &remote, true);
        assert!(holes_inv > 0.0 && worst_inv < -6.0, "control: {holes_inv} of the frames, worst {worst_inv:.1} dB");
        let enc = LibopusEncoder::new(2, 64_000).expect("encoder");
        let mut disabled: i32 = -1;
        // SAFETY: `enc.st` is a live encoder; the GET request writes one i32 through the reference.
        let rc = unsafe { unsafe_ffi::opus_encoder_ctl!(enc.st, unsafe_ffi::OPUS_GET_PHASE_INVERSION_DISABLED_REQUEST, &mut disabled) };
        assert_eq!((rc, disabled), (unsafe_ffi::OPUS_OK, 1), "our encoder disables phase inversion");
    }
}

//! Conversion of the PCM layouts WASAPI delivers into interleaved `f32` in [-1.0, 1.0].
//!
//! Shared-mode mix formats are nearly always 32-bit float, but drivers and the process-loopback fallback
//! can hand out integer PCM, so every layout a `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` can describe for
//! capture is handled: unsigned 8-bit, signed 16-bit, packed 24-bit, 24-in-32 and 32-bit integers, 32- and
//! 64-bit float. Pure and platform independent (unit-tested).

/// Encoding of one sample in the capture buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleEncoding {
    /// IEEE float, 32 bit.
    F32,
    /// IEEE float, 64 bit.
    F64,
    /// Unsigned 8-bit PCM (silence = 0x80).
    U8,
    /// Signed 16-bit PCM.
    I16,
    /// Signed 24-bit PCM packed in 3 bytes.
    I24Packed,
    /// Signed integer PCM in a 32-bit container. Covers 32 valid bits and 24 (or 20) valid bits, which
    /// `WAVEFORMATEXTENSIBLE` stores left-justified, so one scale factor fits all of them.
    I32,
}

impl SampleEncoding {
    /// Bytes per sample in the buffer.
    pub fn bytes(self) -> usize {
        match self {
            SampleEncoding::U8 => 1,
            SampleEncoding::I16 => 2,
            SampleEncoding::I24Packed => 3,
            SampleEncoding::F32 | SampleEncoding::I32 => 4,
            SampleEncoding::F64 => 8,
        }
    }
}

/// Interleaved PCM layout of a capture stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmLayout {
    /// Sample encoding.
    pub encoding: SampleEncoding,
    /// Interleaved channels.
    pub channels: u16,
    /// Frames per second.
    pub sample_rate: u32,
    /// Bytes per frame (`nBlockAlign`).
    pub block_align: usize,
}

impl PcmLayout {
    /// Build a layout from the fields of a wave format. `is_float` comes from the sub-format (or the
    /// `WAVE_FORMAT_IEEE_FLOAT` tag); `container_bits` is `wBitsPerSample`, `valid_bits` is
    /// `wValidBitsPerSample` (equal to `container_bits` for a plain `WAVEFORMATEX`).
    pub fn from_wave_fields(
        is_float: bool,
        container_bits: u16,
        valid_bits: u16,
        channels: u16,
        sample_rate: u32,
        block_align: u32,
    ) -> Result<Self, String> {
        if channels == 0 {
            return Err("wave format has zero channels".into());
        }
        if sample_rate == 0 {
            return Err("wave format has a zero sample rate".into());
        }
        let valid = if valid_bits == 0 { container_bits } else { valid_bits };
        if valid > container_bits {
            return Err(format!("wave format claims {valid} valid bits in a {container_bits}-bit container"));
        }
        let encoding = match (is_float, container_bits) {
            (true, 32) => SampleEncoding::F32,
            (true, 64) => SampleEncoding::F64,
            (false, 8) => SampleEncoding::U8,
            (false, 16) => SampleEncoding::I16,
            (false, 24) => SampleEncoding::I24Packed,
            (false, 32) => SampleEncoding::I32,
            (float, bits) => {
                let kind = if float { "float" } else { "integer" };
                return Err(format!("unsupported sample layout: {bits}-bit {kind}"));
            }
        };
        let expected = encoding.bytes() * usize::from(channels);
        let block_align = block_align as usize;
        if block_align != expected {
            return Err(format!("block align {block_align} does not match {channels} channel(s) of {} byte(s)", encoding.bytes()));
        }
        Ok(Self { encoding, channels, sample_rate, block_align })
    }

    /// Whole frames contained in `bytes` bytes.
    pub fn frames_in(&self, bytes: usize) -> usize {
        bytes / self.block_align
    }
}

/// Convert whole frames of `raw` to interleaved f32 and append them to `out`. Trailing bytes that do
/// not form a whole frame are ignored. Float input is clamped to [-1, 1] and NaN becomes 0, so the
/// output always honours the `AudioBlock` range.
pub fn append_f32(layout: &PcmLayout, raw: &[u8], out: &mut Vec<f32>) {
    let frames = layout.frames_in(raw.len());
    let used = &raw[..frames * layout.block_align];
    out.reserve(frames * usize::from(layout.channels));
    match layout.encoding {
        SampleEncoding::F32 => {
            out.extend(used.as_chunks::<4>().0.iter().map(|b| clamp_unit(f32::from_le_bytes(*b))));
        }
        SampleEncoding::F64 => {
            out.extend(used.as_chunks::<8>().0.iter().map(|b| clamp_unit(f64::from_le_bytes(*b) as f32)));
        }
        SampleEncoding::U8 => {
            out.extend(used.iter().map(|&b| (f32::from(b) - 128.0) / 128.0));
        }
        SampleEncoding::I16 => {
            out.extend(used.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0));
        }
        SampleEncoding::I24Packed => {
            out.extend(used.as_chunks::<3>().0.iter().map(|b| {
                // Place the 24 bits in the top of an i32, then shift back to sign-extend.
                let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                v as f32 / 8_388_608.0
            }));
        }
        SampleEncoding::I32 => {
            out.extend(used.as_chunks::<4>().0.iter().map(|b| (f64::from(i32::from_le_bytes(*b)) / 2_147_483_648.0) as f32));
        }
    }
}

fn clamp_unit(v: f32) -> f32 {
    if v.is_nan() {
        0.0
    } else {
        v.clamp(-1.0, 1.0)
    }
}

/// -3 dB.
const MINUS_3_DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
/// -6 dB.
const MINUS_6_DB: f32 = 0.5;

/// (left, right) gain of one speaker position bit of `WAVEFORMATEXTENSIBLE.dwChannelMask` (ksmedia.h):
/// front left/right at full level on their side, the other side-located speakers at -3 dB on their side,
/// the front centre at -3 dB on both sides, the other centre speakers at -6 dB on both sides, LFE dropped.
/// A bit this table does not know goes to both sides at -6 dB.
fn speaker_gains(bit: u32) -> (f32, f32) {
    match bit {
        // front left / front right
        0x1 => (1.0, 0.0),
        0x2 => (0.0, 1.0),
        // front centre
        0x4 => (MINUS_3_DB, MINUS_3_DB),
        // low frequency effects
        0x8 => (0.0, 0.0),
        // back, front-left-of-centre, side, top-front and top-back left
        0x10 | 0x40 | 0x200 | 0x1000 | 0x8000 => (MINUS_3_DB, 0.0),
        // the same on the right
        0x20 | 0x80 | 0x400 | 0x4000 | 0x20000 => (0.0, MINUS_3_DB),
        // back, top, top-front and top-back centre; unknown bits
        _ => (MINUS_6_DB, MINUS_6_DB),
    }
}

/// Per-channel (left, right) gains that fold a multichannel speaker layout into stereo (see
/// [`speaker_gains`]). Channels take the set bits of `mask` in ascending order, as Windows lays them out;
/// channels beyond the mask go to both sides at -6 dB. `mask == 0` (no positions given) means the
/// default order FL FR FC LFE BL BR FLC FRC BC SL SR ... . Stereo content on a 5.1 / 7.1 output therefore
/// keeps the level it has on a stereo output, where averaging all channels would lose 9.5-12 dB.
pub fn stereo_downmix_gains(channels: u16, mask: u32) -> Vec<(f32, f32)> {
    let mask = match (mask, channels) {
        (0, c) if c >= 32 => u32::MAX,
        (0, c) => (1u32 << c) - 1,
        (m, _) => m,
    };
    let mut gains = Vec::with_capacity(usize::from(channels));
    let mut remaining = mask;
    for _ in 0..channels {
        if remaining == 0 {
            gains.push((MINUS_6_DB, MINUS_6_DB));
            continue;
        }
        let bit = remaining & remaining.wrapping_neg();
        remaining &= !bit;
        gains.push(speaker_gains(bit));
    }
    gains
}

/// Folded samples up to this level pass unchanged; above it [`soft_limit`] bends them towards full scale.
const SOFT_KNEE: f32 = 0.9;

/// Keep a folded sample within [-1, 1] (D54): unchanged up to [`SOFT_KNEE`], above it a tanh curve with slope 1 at
/// the knee that approaches 1.0. A sound present in several channels (a voice in FL, FC and FR) adds up past full
/// scale, which `AudioBlock` does not allow and a decoder with integer output would clip hard. A value that is not
/// finite passes through, NaN as well as an infinity (D80): the engine turns both into silence, where bending an
/// infinity to full scale would make it a click.
fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= SOFT_KNEE || !a.is_finite() {
        return x;
    }
    let room = 1.0 - SOFT_KNEE;
    (SOFT_KNEE + room * ((a - SOFT_KNEE) / room).tanh()).copysign(x)
}

/// Fold interleaved frames of `gains.len()` channels into interleaved stereo with `gains` and append the
/// result to `out` (kept within [-1, 1] by [`soft_limit`]). Trailing samples that do not form a whole frame
/// are ignored.
pub fn downmix_to_stereo(samples: &[f32], gains: &[(f32, f32)], out: &mut Vec<f32>) {
    let channels = gains.len();
    if channels == 0 {
        return;
    }
    out.reserve(samples.len() / channels * 2);
    for frame in samples.chunks_exact(channels) {
        let (mut left, mut right) = (0.0f32, 0.0f32);
        for (&sample, &(gl, gr)) in frame.iter().zip(gains) {
            left += sample * gl;
            right += sample * gr;
        }
        out.push(soft_limit(left));
        out.push(soft_limit(right));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(is_float: bool, bits: u16, valid: u16, channels: u16) -> PcmLayout {
        let block = u32::from(bits / 8) * u32::from(channels);
        PcmLayout::from_wave_fields(is_float, bits, valid, channels, 48_000, block).expect("valid layout")
    }

    #[test]
    fn layouts_are_recognised_and_validated() {
        assert_eq!(layout(true, 32, 32, 2).encoding, SampleEncoding::F32);
        assert_eq!(layout(true, 64, 64, 1).encoding, SampleEncoding::F64);
        assert_eq!(layout(false, 8, 8, 1).encoding, SampleEncoding::U8);
        assert_eq!(layout(false, 16, 16, 2).encoding, SampleEncoding::I16);
        assert_eq!(layout(false, 24, 24, 2).encoding, SampleEncoding::I24Packed);
        assert_eq!(layout(false, 32, 24, 2).encoding, SampleEncoding::I32);
        assert_eq!(layout(false, 32, 32, 8).encoding, SampleEncoding::I32);
        // valid bits 0 (plain WAVEFORMATEX) means "same as the container".
        assert_eq!(layout(false, 16, 0, 2).encoding, SampleEncoding::I16);
        assert!(PcmLayout::from_wave_fields(true, 16, 16, 2, 48_000, 4).is_err(), "16-bit float");
        assert!(PcmLayout::from_wave_fields(false, 12, 12, 2, 48_000, 3).is_err(), "12-bit int");
        assert!(PcmLayout::from_wave_fields(false, 16, 16, 2, 48_000, 6).is_err(), "bad block align");
        assert!(PcmLayout::from_wave_fields(false, 16, 24, 2, 48_000, 4).is_err(), "valid > container");
        assert!(PcmLayout::from_wave_fields(false, 16, 16, 0, 48_000, 0).is_err(), "zero channels");
        assert!(PcmLayout::from_wave_fields(false, 16, 16, 2, 0, 4).is_err(), "zero rate");
    }

    #[test]
    fn integer_pcm_scales_to_unit_range() {
        let mut out = Vec::new();
        let raw16: Vec<u8> = [i16::MIN, -16_384, 0, 16_384, i16::MAX].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_f32(&layout(false, 16, 16, 1), &raw16, &mut out);
        assert_eq!(out[..4], [-1.0, -0.5, 0.0, 0.5]);
        assert!((out[4] - 0.999_969_5).abs() < 1e-6);

        out.clear();
        append_f32(&layout(false, 8, 8, 1), &[0, 64, 128, 255], &mut out);
        assert_eq!(out[..3], [-1.0, -0.5, 0.0]);
        assert!((out[3] - 0.992_187_5).abs() < 1e-7);

        out.clear();
        let raw32: Vec<u8> = [i32::MIN, i32::MIN / 2, 0, i32::MAX / 2].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_f32(&layout(false, 32, 32, 2), &raw32, &mut out);
        assert_eq!(out[..3], [-1.0, -0.5, 0.0]);
        assert!((out[3] - 0.5).abs() < 1e-7);
    }

    #[test]
    fn packed_and_padded_24_bit_are_sign_extended() {
        let mut out = Vec::new();
        // -8388608 (0x800000), -1 (0xFFFFFF), +4194304 (0x400000), +8388607 (0x7FFFFF), little endian.
        let raw = [0x00, 0x00, 0x80, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x40, 0xFF, 0xFF, 0x7F];
        append_f32(&layout(false, 24, 24, 2), &raw, &mut out);
        assert_eq!(out[0], -1.0);
        assert!((out[1] + 1.0 / 8_388_608.0).abs() < 1e-9);
        assert_eq!(out[2], 0.5);
        assert!((out[3] - 0.999_999_9).abs() < 1e-6);

        // 24 valid bits left-justified in a 32-bit container: 0x400000 << 8.
        out.clear();
        let padded: Vec<u8> = [(0x40_0000_i32) << 8, -(0x40_0000_i32 << 8)].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_f32(&layout(false, 32, 24, 2), &padded, &mut out);
        assert_eq!(out, [0.5, -0.5]);
    }

    #[test]
    fn float_is_clamped_and_nan_is_zeroed() {
        let mut out = Vec::new();
        let raw: Vec<u8> = [0.25_f32, -1.5, 2.0, f32::NAN].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_f32(&layout(true, 32, 32, 2), &raw, &mut out);
        assert_eq!(out, [0.25, -1.0, 1.0, 0.0]);

        out.clear();
        let raw64: Vec<u8> = [0.125_f64, -0.75].iter().flat_map(|s| s.to_le_bytes()).collect();
        append_f32(&layout(true, 64, 64, 1), &raw64, &mut out);
        assert_eq!(out, [0.125, -0.75]);
    }

    #[test]
    fn partial_frames_are_ignored() {
        let mut out = Vec::new();
        let l = layout(false, 16, 16, 2);
        // One whole stereo frame (4 bytes) plus 3 stray bytes.
        append_f32(&l, &[0, 0x40, 0, 0xC0, 1, 2, 3], &mut out);
        assert_eq!(out, [0.5, -0.5]);
        assert_eq!(l.frames_in(7), 1);
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn surround_layouts_fold_into_stereo_without_losing_the_front_pair() {
        // 5.1 (KSAUDIO_SPEAKER_5POINT1 = FL FR FC LFE BL BR), a frame with only FL and FR playing.
        let gains = stereo_downmix_gains(6, 0x3F);
        let mut out = Vec::new();
        downmix_to_stereo(&[0.5, -0.25, 0.0, 0.0, 0.0, 0.0], &gains, &mut out);
        assert_eq!(out, [0.5, -0.25], "front pair keeps its level");
        // Centre only: -3 dB on both sides; LFE only: dropped.
        out.clear();
        downmix_to_stereo(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0], &gains, &mut out);
        assert!(close(out[0], std::f32::consts::FRAC_1_SQRT_2) && close(out[1], std::f32::consts::FRAC_1_SQRT_2));
        assert_eq!(out[2..], [0.0, 0.0]);
        // Back left goes to the left only.
        out.clear();
        downmix_to_stereo(&[0.0, 0.0, 0.0, 0.0, 1.0, 0.0], &gains, &mut out);
        assert!(close(out[0], std::f32::consts::FRAC_1_SQRT_2) && out[1] == 0.0);
    }

    #[test]
    fn seven_one_sides_and_default_masks() {
        // 7.1 surround (0x63F = FL FR FC LFE BL BR SL SR): side right is the 8th channel.
        let gains = stereo_downmix_gains(8, 0x63F);
        assert_eq!(gains.len(), 8);
        assert_eq!(gains[7], (0.0, std::f32::consts::FRAC_1_SQRT_2));
        assert_eq!(gains[3], (0.0, 0.0), "LFE dropped");
        // No mask: the default order, so 6 channels read as 5.1.
        assert_eq!(stereo_downmix_gains(6, 0), stereo_downmix_gains(6, 0x3F));
        // More channels than mask bits: the extra ones go to both sides at -6 dB.
        let extra = stereo_downmix_gains(4, 0x3);
        assert_eq!(extra, [(1.0, 0.0), (0.0, 1.0), (0.5, 0.5), (0.5, 0.5)]);
        // Partial trailing frames are ignored.
        let mut out = Vec::new();
        downmix_to_stereo(&[0.25, 0.25, 0.25, 0.25, 9.0], &extra, &mut out);
        assert_eq!(out, [0.5, 0.5]);
    }

    #[test]
    fn a_fold_never_leaves_full_scale_and_keeps_normal_levels() {
        // D54: full scale in every channel of 5.1 and 7.1 (the worst case) stays within [-1, 1] ...
        for (channels, mask) in [(6u16, 0x3F), (8, 0x63F), (8, 0)] {
            let gains = stereo_downmix_gains(channels, mask);
            for v in [1.0f32, -1.0, 4.0] {
                let mut out = Vec::new();
                downmix_to_stereo(&vec![v; usize::from(channels)], &gains, &mut out);
                assert!(out.iter().all(|s| s.abs() <= 1.0), "{channels} ch, {v}: {out:?}");
                assert!(out.iter().all(|s| s.abs() > 0.95), "a loud fold stays loud: {out:?}");
            }
        }
        // ... a voice in FL, FC and FR at -6 dBFS (sum 0.85) passes unchanged, the curve is continuous at the
        // knee, keeps the sign and is monotonic.
        let gains = stereo_downmix_gains(6, 0x3F);
        let mut out = Vec::new();
        downmix_to_stereo(&[0.5, 0.5, 0.5, 0.0, 0.0, 0.0], &gains, &mut out);
        let expected = 0.5 + 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        assert!(close(out[0], expected) && close(out[1], expected), "{out:?}");
        assert!(close(soft_limit(SOFT_KNEE + 1e-4), SOFT_KNEE + 1e-4));
        assert!(soft_limit(-1.5) < -0.95 && soft_limit(-1.5) >= -1.0);
        let curve: Vec<f32> = (0..400).map(|i| soft_limit(i as f32 * 0.01)).collect();
        assert!(curve.windows(2).all(|w| w[1] >= w[0]));
        assert!(soft_limit(f32::NAN).is_nan());
    }

    #[test]
    fn a_sum_that_is_not_finite_passes_through_for_the_engine_to_silence() {
        // D80: an infinity is passed on like NaN instead of becoming a full-scale sample.
        assert_eq!(soft_limit(f32::INFINITY), f32::INFINITY);
        assert_eq!(soft_limit(f32::NEG_INFINITY), f32::NEG_INFINITY);
        let mut out = Vec::new();
        downmix_to_stereo(&[f32::NEG_INFINITY, f32::NEG_INFINITY], &[(1.0, 0.5), (1.0, 0.5)], &mut out);
        assert_eq!(out, [f32::NEG_INFINITY, f32::NEG_INFINITY]);
    }
}

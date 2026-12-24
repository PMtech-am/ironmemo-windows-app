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
            return Err(format!(
                "block align {block_align} does not match {channels} channel(s) of {} byte(s)",
                encoding.bytes()
            ));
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
}

//! Ogg pages (RFC 3533) and Ogg Opus headers (RFC 7845): the small core shared by the segment writer,
//! crash recovery and export.
//!
//! Every page written here carries complete packets only. An Opus packet is at most a few kilobytes, far
//! below the 255 x 255-byte page payload limit, so a packet never has to be continued on the next page.
//! The scanner nevertheless understands continued packets, because it must judge arbitrary torn files.

use std::io::{Seek, SeekFrom, Write};

use crate::{PipelineError, Result};

/// "OggS".
pub const CAPTURE_PATTERN: [u8; 4] = *b"OggS";
/// Header-type flag: the page continues a packet from the previous page.
pub const FLAG_CONTINUED: u8 = 0x01;
/// Header-type flag: first page of a logical stream.
pub const FLAG_BOS: u8 = 0x02;
/// Header-type flag: last page of a logical stream.
pub const FLAG_EOS: u8 = 0x04;
/// Fixed part of a page header.
pub const PAGE_HEADER_LEN: usize = 27;
/// Lacing values per page.
pub const MAX_SEGMENTS: usize = 255;
/// Pre-skip of a stream that starts in the middle of an encoder run (RFC 7845 §4.6: at least 3840 samples,
/// i.e. 80 ms of decoder convergence).
pub const PRE_SKIP_CONTINUED: u16 = 3_840;
/// Longest Opus packet duration (120 ms at 48 kHz).
pub const MAX_PACKET_SAMPLES: u32 = 5_760;

const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";
const OPUS_TAGS_MAGIC: &[u8; 8] = b"OpusTags";

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            r = if r & 0x8000_0000 != 0 { (r << 1) ^ 0x04c1_1db7 } else { r << 1 };
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc = (crc << 8) ^ CRC_TABLE[usize::from(((crc >> 24) as u8) ^ b)];
    }
    crc
}

/// Ogg CRC-32 (polynomial 0x04c11db7, no reflection, initial value 0, no final xor).
pub fn crc32(data: &[u8]) -> u32 {
    crc_update(0, data)
}

/// CRC of a serialised page, computed with its checksum field taken as zero.
fn page_crc(page: &[u8]) -> u32 {
    let crc = crc_update(0, &page[..22]);
    let crc = crc_update(crc, &[0u8; 4]);
    crc_update(crc, &page[26..])
}

/// Number of lacing values a packet of `len` bytes needs.
pub fn lacing_values(len: usize) -> usize {
    len / 255 + 1
}

/// Serialise one page holding the given complete packets.
pub fn build_page(serial: u32, sequence: u32, flags: u8, granule: u64, packets: &[&[u8]]) -> Result<Vec<u8>> {
    let segments: usize = packets.iter().map(|p| lacing_values(p.len())).sum();
    if segments > MAX_SEGMENTS {
        return Err(PipelineError::Codec(format!("ogg page would need {segments} lacing values (max 255)")));
    }
    let body: usize = packets.iter().map(|p| p.len()).sum();
    let mut page = Vec::with_capacity(PAGE_HEADER_LEN + segments + body);
    page.extend_from_slice(&CAPTURE_PATTERN);
    page.push(0); // stream structure version
    page.push(flags);
    page.extend_from_slice(&granule.to_le_bytes());
    page.extend_from_slice(&serial.to_le_bytes());
    page.extend_from_slice(&sequence.to_le_bytes());
    page.extend_from_slice(&[0u8; 4]); // checksum, filled below
    page.push(segments as u8); // <= 255, checked above
    for p in packets {
        let mut n = p.len();
        while n >= 255 {
            page.push(255);
            n -= 255;
        }
        page.push(n as u8);
    }
    for p in packets {
        page.extend_from_slice(p);
    }
    let crc = page_crc(&page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    Ok(page)
}

/// Rewrite the header-type flags and the granule position of a serialised page and recompute its CRC.
pub fn patch_page(page: &mut [u8], flags: u8, granule: u64) -> Result<()> {
    if page.len() < PAGE_HEADER_LEN || page[..4] != CAPTURE_PATTERN {
        return Err(PipelineError::Codec("not an ogg page".into()));
    }
    page[5] = flags;
    page[6..14].copy_from_slice(&granule.to_le_bytes());
    let crc = page_crc(page);
    page[22..26].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// Duration in 48 kHz samples of one Opus packet, from its TOC byte (RFC 6716 §3.1).
pub fn packet_samples(packet: &[u8]) -> Result<u32> {
    let toc = *packet.first().ok_or_else(|| PipelineError::Codec("empty opus packet".into()))?;
    let config = toc >> 3;
    let frame: u32 = match config {
        0..=11 => [480, 960, 1_920, 2_880][usize::from(config % 4)],
        12..=15 => [480, 960][usize::from(config % 2)],
        _ => [120, 240, 480, 960][usize::from(config % 4)],
    };
    let frames: u32 = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            let count = packet.get(1).ok_or_else(|| PipelineError::Codec("truncated opus code-3 packet".into()))?;
            u32::from(count & 0x3f)
        }
    };
    let total = frame * frames;
    if frames == 0 || total > MAX_PACKET_SAMPLES {
        return Err(PipelineError::Codec(format!("invalid opus packet duration ({frames} frames of {frame})")));
    }
    Ok(total)
}

/// The identification header (RFC 7845 §5.1), channel mapping family 0 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusHead {
    /// Output channels (1 or 2).
    pub channels: u8,
    /// Samples (48 kHz) to discard from the decoder output at the start.
    pub pre_skip: u16,
    /// Original input rate (informational).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB.
    pub output_gain: i16,
    /// Channel mapping family (0 = mono/stereo).
    pub mapping_family: u8,
}

impl OpusHead {
    /// Stereo or mono header for 48 kHz input.
    pub fn new(channels: u8, pre_skip: u16) -> Self {
        Self { channels, pre_skip, input_sample_rate: crate::PIPELINE_SAMPLE_RATE, output_gain: 0, mapping_family: 0 }
    }

    /// The 19-byte packet.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(19);
        v.extend_from_slice(OPUS_HEAD_MAGIC);
        v.push(1); // version
        v.push(self.channels);
        v.extend_from_slice(&self.pre_skip.to_le_bytes());
        v.extend_from_slice(&self.input_sample_rate.to_le_bytes());
        v.extend_from_slice(&self.output_gain.to_le_bytes());
        v.push(self.mapping_family);
        v
    }

    /// Parse an identification header.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 19 || &data[..8] != OPUS_HEAD_MAGIC {
            return Err(PipelineError::Codec("missing OpusHead".into()));
        }
        if data[8] & 0xf0 != 0 {
            return Err(PipelineError::Codec(format!("unsupported OpusHead version {}", data[8])));
        }
        let head = Self {
            channels: data[9],
            pre_skip: u16::from_le_bytes([data[10], data[11]]),
            input_sample_rate: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
            output_gain: i16::from_le_bytes([data[16], data[17]]),
            mapping_family: data[18],
        };
        if head.channels == 0 || (head.mapping_family == 0 && head.channels > 2) {
            return Err(PipelineError::Codec(format!("invalid OpusHead channel count {}", head.channels)));
        }
        Ok(head)
    }
}

/// The comment header (RFC 7845 §5.2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpusTags {
    /// Vendor string.
    pub vendor: String,
    /// `NAME=value` comments in order.
    pub comments: Vec<(String, String)>,
}

impl OpusTags {
    /// Empty comment list with a vendor string.
    pub fn new(vendor: impl Into<String>) -> Self {
        Self { vendor: vendor.into(), comments: Vec::new() }
    }

    /// Append a comment; line breaks in the value become spaces.
    pub fn push(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let value: String = value.into().chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
        self.comments.push((name.into(), value));
    }

    /// First value of a field (field names compare case-insensitively).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.comments.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// All values of a field in order.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.comments.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// Serialise; field names must be printable ASCII without `=`.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        v.extend_from_slice(OPUS_TAGS_MAGIC);
        push_len_str(&mut v, self.vendor.as_bytes())?;
        let count = u32::try_from(self.comments.len()).map_err(|_| PipelineError::Codec("too many comments".into()))?;
        v.extend_from_slice(&count.to_le_bytes());
        for (name, value) in &self.comments {
            if name.is_empty() || !name.bytes().all(|b| (0x20..=0x7d).contains(&b) && b != b'=') {
                return Err(PipelineError::Codec(format!("invalid comment field name {name:?}")));
            }
            let entry = format!("{name}={value}");
            push_len_str(&mut v, entry.as_bytes())?;
        }
        Ok(v)
    }

    /// Parse a comment header.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 16 || &data[..8] != OPUS_TAGS_MAGIC {
            return Err(PipelineError::Codec("missing OpusTags".into()));
        }
        let mut pos = 8;
        let vendor = read_len_str(data, &mut pos)?;
        let count = read_u32(data, &mut pos)?;
        let mut comments = Vec::new();
        for _ in 0..count {
            let entry = read_len_str(data, &mut pos)?;
            match entry.split_once('=') {
                Some((k, v)) => comments.push((k.to_string(), v.to_string())),
                None => return Err(PipelineError::Codec("comment without '='".into())),
            }
        }
        Ok(Self { vendor, comments })
    }
}

fn push_len_str(v: &mut Vec<u8>, s: &[u8]) -> Result<()> {
    let len = u32::try_from(s.len()).map_err(|_| PipelineError::Codec("comment too long".into()))?;
    v.extend_from_slice(&len.to_le_bytes());
    v.extend_from_slice(s);
    Ok(())
}

fn read_u32(data: &[u8], pos: &mut usize) -> Result<u32> {
    let bytes = data.get(*pos..*pos + 4).ok_or_else(|| PipelineError::Codec("truncated OpusTags".into()))?;
    *pos += 4;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_len_str(data: &[u8], pos: &mut usize) -> Result<String> {
    let len = read_u32(data, pos)? as usize;
    let bytes = data.get(*pos..*pos + len).ok_or_else(|| PipelineError::Codec("truncated OpusTags".into()))?;
    *pos += len;
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

struct WrittenPage {
    offset: u64,
    bytes: Vec<u8>,
    flags: u8,
    granule: u64,
}

/// Writes one logical Ogg Opus stream: the two header pages at creation, then audio pages of complete
/// packets with granule positions counting decoder output samples (pre-skip included).
pub struct OggOpusWriter<W: Write + Seek> {
    out: W,
    serial: u32,
    sequence: u32,
    pending: Vec<Vec<u8>>,
    pending_segments: usize,
    decoded: u64,
    written_decoded: u64,
    audio_pages: u64,
    last_page: Option<WrittenPage>,
    prev_granule: u64,
    bytes: u64,
}

impl<W: Write + Seek> OggOpusWriter<W> {
    /// Write the `OpusHead` page (BOS) and the `OpusTags` page; both have granule position 0.
    pub fn new(out: W, serial: u32, head: &OpusHead, tags: &OpusTags) -> Result<Self> {
        let mut w = Self {
            out,
            serial,
            sequence: 0,
            pending: Vec::new(),
            pending_segments: 0,
            decoded: 0,
            written_decoded: 0,
            audio_pages: 0,
            last_page: None,
            prev_granule: 0,
            bytes: 0,
        };
        let head_bytes = head.to_bytes();
        w.write_page(FLAG_BOS, 0, &[head_bytes.as_slice()])?;
        let tags_bytes = tags.to_bytes()?;
        w.write_page(0, 0, &[tags_bytes.as_slice()])?;
        w.out.flush()?;
        Ok(w)
    }

    fn write_page(&mut self, flags: u8, granule: u64, packets: &[&[u8]]) -> Result<()> {
        let page = build_page(self.serial, self.sequence, flags, granule, packets)?;
        let offset = self.bytes;
        self.out.write_all(&page)?;
        self.sequence = self.sequence.wrapping_add(1);
        self.bytes += page.len() as u64;
        if let Some(previous) = self.last_page.take() {
            self.prev_granule = previous.granule;
        }
        self.last_page = Some(WrittenPage { offset, bytes: page, flags, granule });
        Ok(())
    }

    /// Queue one packet; returns its duration in samples. A full page is written first if the packet
    /// would not fit into the pending page.
    pub fn push_packet(&mut self, packet: &[u8]) -> Result<u32> {
        let samples = packet_samples(packet)?;
        let need = lacing_values(packet.len());
        if need > MAX_SEGMENTS {
            return Err(PipelineError::InvalidArgument(format!("opus packet of {} bytes is too large", packet.len())));
        }
        if self.pending_segments + need > MAX_SEGMENTS {
            self.flush()?;
        }
        self.pending.push(packet.to_vec());
        self.pending_segments += need;
        self.decoded += u64::from(samples);
        Ok(samples)
    }

    /// Write all queued packets as one page (granule = decoder output through its last packet) and hand
    /// it to the operating system.
    pub fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        let refs: Vec<&[u8]> = pending.iter().map(Vec::as_slice).collect();
        self.write_page(0, self.decoded, &refs)?;
        self.pending_segments = 0;
        self.written_decoded = self.decoded;
        self.audio_pages += 1;
        self.out.flush()?;
        Ok(())
    }

    /// Close the stream. The last page gets the EOS flag and `final_granule` (end trimming per RFC 7845
    /// §4.4), clamped so that it never trims into an earlier page. When every packet is already on disk,
    /// the last page is rewritten in place.
    pub fn finish(mut self, final_granule: u64) -> Result<W> {
        if !self.pending.is_empty() {
            let floor = self.last_page.as_ref().map_or(0, |p| p.granule);
            let granule = final_granule.clamp(floor, self.decoded);
            let pending = std::mem::take(&mut self.pending);
            let refs: Vec<&[u8]> = pending.iter().map(Vec::as_slice).collect();
            self.write_page(FLAG_EOS, granule, &refs)?;
            self.written_decoded = self.decoded;
            self.audio_pages += 1;
        } else if let Some(last) = self.last_page.take() {
            let granule = if self.audio_pages == 0 { 0 } else { final_granule.clamp(self.prev_granule, last.granule) };
            let mut bytes = last.bytes;
            patch_page(&mut bytes, last.flags | FLAG_EOS, granule)?;
            self.out.seek(SeekFrom::Start(last.offset))?;
            self.out.write_all(&bytes)?;
            self.out.seek(SeekFrom::End(0))?;
        }
        self.out.flush()?;
        Ok(self.out)
    }

    /// Packets queued but not yet written.
    pub fn pending_packets(&self) -> usize {
        self.pending.len()
    }

    /// Decoder output samples of every packet pushed so far.
    pub fn decoded_samples(&self) -> u64 {
        self.decoded
    }

    /// Decoder output samples of the packets already on disk.
    pub fn written_samples(&self) -> u64 {
        self.written_decoded
    }

    /// Bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }

    /// Stream serial number.
    pub fn serial(&self) -> u32 {
        self.serial
    }

    /// The underlying writer.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.out
    }
}

/// One page found by [`scan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageInfo {
    /// Byte offset of the page.
    pub offset: usize,
    /// Page length in bytes.
    pub len: usize,
    /// Header-type flags.
    pub flags: u8,
    /// Granule position.
    pub granule: u64,
    /// Stream serial.
    pub serial: u32,
    /// Page sequence number.
    pub sequence: u32,
    /// Packets that finish on this page.
    pub packets_finished: usize,
    /// The page ends on a packet boundary.
    pub ends_on_packet: bool,
}

/// Result of scanning a (possibly torn) single-stream Ogg file.
#[derive(Debug, Clone, Default)]
pub struct OggScan {
    /// Valid pages in order.
    pub pages: Vec<PageInfo>,
    /// Complete packets in stream order (packets of `pages[..clean_pages]`).
    pub packets: Vec<Vec<u8>>,
    /// Bytes up to the end of the last valid page that ends on a packet boundary.
    pub clean_len: usize,
    /// Number of pages up to `clean_len`.
    pub clean_pages: usize,
    /// Why scanning stopped before the end of the data (`None` = the whole input is valid).
    pub stop_reason: Option<String>,
}

impl OggScan {
    /// The last clean page has the EOS flag.
    pub fn has_eos(&self) -> bool {
        self.clean_pages > 0 && self.pages[self.clean_pages - 1].flags & FLAG_EOS != 0
    }
}

/// Walk the pages of one logical stream, verifying capture pattern, version, CRC, serial and sequence
/// numbers. Stops at the first page that fails a check (a torn tail after a crash).
pub fn scan(data: &[u8]) -> OggScan {
    let mut out = OggScan::default();
    let mut pos = 0usize;
    let mut partial: Vec<u8> = Vec::new();
    let mut serial: Option<u32> = None;
    let mut expect_seq = 0u32;
    let mut clean_packets = 0usize;
    while pos < data.len() {
        let rest = &data[pos..];
        let reason = page_problem(rest);
        if let Some(reason) = reason {
            out.stop_reason = Some(reason);
            break;
        }
        let flags = rest[5];
        let granule = u64::from_le_bytes(rest[6..14].try_into().unwrap_or([0; 8]));
        let page_serial = u32::from_le_bytes(rest[14..18].try_into().unwrap_or([0; 4]));
        let sequence = u32::from_le_bytes(rest[18..22].try_into().unwrap_or([0; 4]));
        let segments = usize::from(rest[26]);
        let lacing = &rest[PAGE_HEADER_LEN..PAGE_HEADER_LEN + segments];
        let body_len: usize = lacing.iter().map(|&v| usize::from(v)).sum();
        let total = PAGE_HEADER_LEN + segments + body_len;
        match serial {
            Some(s) if s != page_serial => {
                out.stop_reason = Some("stream serial changed".into());
                break;
            }
            None if flags & FLAG_BOS == 0 => {
                out.stop_reason = Some("first page lacks the BOS flag".into());
                break;
            }
            _ => {}
        }
        if sequence != expect_seq {
            out.stop_reason = Some(format!("page sequence gap (expected {expect_seq}, found {sequence})"));
            break;
        }
        if (flags & FLAG_CONTINUED != 0) != !partial.is_empty() {
            out.stop_reason = Some("packet continuation flag mismatch".into());
            break;
        }
        serial = Some(page_serial);
        let mut body_pos = PAGE_HEADER_LEN + segments;
        let mut finished = 0usize;
        for &lv in lacing {
            let lv = usize::from(lv);
            partial.extend_from_slice(&rest[body_pos..body_pos + lv]);
            body_pos += lv;
            if lv < 255 {
                out.packets.push(std::mem::take(&mut partial));
                finished += 1;
            }
        }
        let ends_on_packet = partial.is_empty();
        out.pages.push(PageInfo {
            offset: pos,
            len: total,
            flags,
            granule,
            serial: page_serial,
            sequence,
            packets_finished: finished,
            ends_on_packet,
        });
        pos += total;
        expect_seq = sequence.wrapping_add(1);
        if ends_on_packet {
            out.clean_len = pos;
            out.clean_pages = out.pages.len();
            clean_packets = out.packets.len();
        }
        if flags & FLAG_EOS != 0 {
            if pos < data.len() {
                out.stop_reason = Some("data after the end-of-stream page".into());
            }
            break;
        }
    }
    out.packets.truncate(clean_packets);
    out
}

/// Structural problems of the page at the start of `rest`, if any.
fn page_problem(rest: &[u8]) -> Option<String> {
    if rest.len() < PAGE_HEADER_LEN {
        return Some("truncated page header".into());
    }
    if rest[..4] != CAPTURE_PATTERN {
        return Some("capture pattern missing".into());
    }
    if rest[4] != 0 {
        return Some(format!("unsupported stream structure version {}", rest[4]));
    }
    let segments = usize::from(rest[26]);
    if rest.len() < PAGE_HEADER_LEN + segments {
        return Some("truncated lacing table".into());
    }
    let body_len: usize = rest[PAGE_HEADER_LEN..PAGE_HEADER_LEN + segments].iter().map(|&v| usize::from(v)).sum();
    let total = PAGE_HEADER_LEN + segments + body_len;
    if rest.len() < total {
        return Some("truncated page body".into());
    }
    let stored = u32::from_le_bytes(rest[22..26].try_into().unwrap_or([0; 4]));
    if page_crc(&rest[..total]) != stored {
        return Some("page checksum mismatch".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn crc_matches_the_reference_check_value() {
        // CRC-32/POSIX (init 0, unreflected) has check value 0x765e7680 after its final xor with
        // 0xffffffff; Ogg skips that xor, so the check value is 0x89a1897f.
        assert_eq!(crc32(b"123456789"), 0x89a1_897f);
    }

    #[test]
    fn toc_durations_follow_rfc6716() {
        assert_eq!(packet_samples(&[0x08]).ok(), Some(960)); // SILK NB 20 ms, code 0
        assert_eq!(packet_samples(&[0xfc]).ok(), Some(960)); // CELT FB 20 ms, code 0
        assert_eq!(packet_samples(&[0xfd]).ok(), Some(1_920)); // two 20 ms frames
        assert_eq!(packet_samples(&[0xe3, 0x03]).ok(), Some(360)); // CELT 2.5 ms x 3
        assert!(packet_samples(&[0x0b, 0x00]).is_err()); // code 3 with zero frames
        assert!(packet_samples(&[]).is_err());
    }

    #[test]
    fn headers_round_trip() {
        let head = OpusHead::new(2, 312);
        assert_eq!(head.to_bytes().len(), 19);
        assert_eq!(OpusHead::parse(&head.to_bytes()).ok(), Some(head));
        let mut tags = OpusTags::new("vendor");
        tags.push("TITLE", "line1\nline2");
        tags.push("IRONMEMO_BOOKMARK", "1");
        tags.push("ironmemo_bookmark", "2");
        let parsed = OpusTags::parse(&tags.to_bytes().expect("tags")).expect("parse");
        assert_eq!(parsed.get("title"), Some("line1 line2"));
        assert_eq!(parsed.get_all("IRONMEMO_BOOKMARK").collect::<Vec<_>>(), vec!["1", "2"]);
        let mut bad = OpusTags::new("v");
        bad.push("A=B", "x");
        assert!(bad.to_bytes().is_err());
    }

    #[test]
    fn writer_output_scans_clean_and_torn_tails_are_detected() {
        let packet = [0xfcu8, 1, 2, 3, 4, 5];
        let mut w = OggOpusWriter::new(Cursor::new(Vec::new()), 7, &OpusHead::new(2, 312), &OpusTags::new("v"))
            .expect("writer");
        for _ in 0..120 {
            w.push_packet(&packet).expect("push");
        }
        w.flush().expect("flush");
        for _ in 0..10 {
            w.push_packet(&packet).expect("push");
        }
        let bytes = w.finish(130 * 960 - 500).expect("finish").into_inner();
        let s = scan(&bytes);
        assert!(s.stop_reason.is_none(), "{:?}", s.stop_reason);
        assert!(s.has_eos());
        assert_eq!(s.packets.len(), 132); // 2 headers + 130 audio
        assert_eq!(s.pages.last().map(|p| p.granule), Some(130 * 960 - 500));
        let torn = &bytes[..bytes.len() - 7];
        let t = scan(torn);
        assert!(t.stop_reason.is_some());
        assert!(!t.has_eos());
        assert_eq!(t.packets.len(), 122);
    }

    #[test]
    fn finish_rewrites_the_last_page_when_nothing_is_pending() {
        let packet = [0xfcu8, 9, 9];
        let mut w = OggOpusWriter::new(Cursor::new(Vec::new()), 9, &OpusHead::new(2, 312), &OpusTags::new("v"))
            .expect("writer");
        for _ in 0..3 {
            w.push_packet(&packet).expect("push");
        }
        w.flush().expect("flush");
        let bytes = w.finish(3 * 960 - 100).expect("finish").into_inner();
        let s = scan(&bytes);
        assert!(s.stop_reason.is_none() && s.has_eos());
        assert_eq!(s.pages.len(), 3);
        assert_eq!(s.pages[2].granule, 3 * 960 - 100);
        let empty = OggOpusWriter::new(Cursor::new(Vec::new()), 1, &OpusHead::new(2, 312), &OpusTags::new("v"))
            .expect("writer")
            .finish(0)
            .expect("finish")
            .into_inner();
        let e = scan(&empty);
        assert!(e.has_eos() && e.stop_reason.is_none());
        assert_eq!(e.pages[1].granule, 0);
    }
}

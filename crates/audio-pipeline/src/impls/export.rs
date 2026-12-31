//! Export and upload copies (PROTOCOL.md §1.3 step 1, docs/04 §7.4).
//!
//! All segments of a recording come from one continuous Opus encoder, so their audio packets, joined in
//! order, are one valid stream. [`assemble_upload_copy`] and the `.opus` export re-mux them into ONE logical
//! Ogg stream (one header, one serial, continuous granule positions, no re-encoding); the pre-skip is the
//! encoder lookahead from segment 0 and the end-of-stream granule trims the stream to the recorded duration.
//! The `.wav` export decodes that stream to 48 kHz 16-bit stereo of exactly the recorded duration.
//!
//! None of them holds the recording in memory (D144, founder answer 31). A plan pass reads the segments one at a
//! time, checks each against its stored SHA-256 and keeps only what the header needs (pre-skip, durations, the
//! compaction cuts) and each segment's digest; the write pass reads them again one at a time, each still the file
//! the plan pass read, and streams the kept packets into the file. The largest buffer is one segment (at most
//! [`crate::SEGMENT_SECONDS_MAX`] seconds), whatever the length of the recording.
//!
//! Silence compaction (upload copy only, the local files are never touched): every pause of at least
//! [`SILENCE_COMPACT_MIN_MS`] between speech spans keeps [`SILENCE_COMPACT_KEEP_MS`] (half before, half
//! after) and loses the whole Opus packets in between. Bookmarks are remapped onto the shorter timeline and
//! written, together with the cut list, into the `OpusTags` of the copy (`IRONMEMO_BOOKMARK`,
//! `IRONMEMO_CUT`).

use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::impls::mixdown::{normalizing_gain, Limiter, Loudness, MonoMix, SpeechLevel, VoiceBalance, MP3_CODING_LOSS_LU, TARGET_LUFS};
use crate::impls::oggopus::{packet_samples, OggOpusWriter, OpusHead, OpusTags};
use crate::impls::opus::LibopusDecoder;
use crate::impls::resample::RubatoResampler;
use crate::impls::segment::{tags, vendor_string, PACKETS_PER_PAGE};
use crate::impls::util::{
    ms_to_samples, samples_to_ms, sanitize_file_stem, sha256_file, sha256_hex, staging_file_name, unique_path, STAGING_DIR,
};
use crate::ipc::{ExportFormat, ExportResult};
use mp3lame_encoder::{Bitrate, Builder as Mp3Builder, Encoder as Mp3Encoder, FlushNoGap, MonoPcm, Quality as Mp3Quality};
use crate::{
    Outbox, PipelineError, RecordingInfo, Resampler as _, Result, SegmentMeta, SpeechSpan, UploadBackend, UploadOutcome, UploadReceipt,
    UploadRequest, UploadResume, OUTPUT_CHANNELS, PIPELINE_SAMPLE_RATE, SILENCE_COMPACT_KEEP_MS, SILENCE_COMPACT_MIN_MS,
};

/// Output sample rate of the MP3 listening mix (Mac contract revision 5 / D90: 16 kHz mono fits voice and keeps a
/// one-hour call under Gmail's 25 MB attachment limit at 48 kb/s).
const MP3_MIX_RATE: u32 = 16_000;

/// MIME type of every upload copy and `.opus` export.
pub const CONTENT_TYPE: &str = "audio/ogg";
/// Id of [`LocalExportBackend`].
pub const LOCAL_BACKEND_ID: &str = "local";
/// Tag: one bookmark of the copy, `<ms>` or `<ms> <label>` on the copy's timeline.
pub const TAG_BOOKMARK: &str = "IRONMEMO_BOOKMARK";
/// Tag: one removed range, `<original start ms>+<length ms>`.
pub const TAG_CUT: &str = "IRONMEMO_CUT";
/// Tag: `1` when silences were compacted.
pub const TAG_COMPACTED: &str = "IRONMEMO_COMPACTED";
/// Tag: duration of the copy in ms.
pub const TAG_DURATION_MS: &str = "IRONMEMO_DURATION_MS";

/// Audio packets of a whole recording, all in memory ([`read_recording`]; tests and tools only).
#[derive(Debug, Clone)]
pub struct RecordingPackets {
    /// The recording row.
    pub info: RecordingInfo,
    /// Audio packets of all segments in order.
    pub packets: Vec<Vec<u8>>,
    /// Decoder output samples of each packet.
    pub packet_samples: Vec<u32>,
    /// Encoder lookahead (pre-skip of the joined stream).
    pub pre_skip: u16,
    /// Recorded samples (sum of the sealed segment durations).
    pub duration_samples: u64,
    /// Device rates of the first segment.
    pub mic_rate: u32,
    /// Device rates of the first segment.
    pub remote_rate: u32,
}

fn ogg_err(e: impl std::fmt::Display) -> PipelineError {
    PipelineError::Codec(format!("ogg: {e}"))
}

/// Start of the storage error a segment gives when it no longer matches its stored SHA-256 (D94).
pub(crate) const INTEGRITY_ERROR_PREFIX: &str = "integrity check failed: ";

/// True for the error reading a segment returns when the segment fails its checksum (D94); retrying cannot help.
pub(crate) fn is_integrity_error(e: &PipelineError) -> bool {
    matches!(e, PipelineError::Storage(m) if m.starts_with(INTEGRITY_ERROR_PREFIX))
}

fn segment_file_name(seg: &SegmentMeta) -> String {
    seg.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Compare a sealed segment's SHA-256 with the one stored when it was sealed or repaired (D94). Both store the hash
/// of the final file (`SegmentWriter::seal` after `sync_all`, `repair_segment` after the repair), so any difference
/// means the file changed on disk afterwards, even when every Ogg page still has a valid CRC.
fn verify_segment(seg: &SegmentMeta, digest: &[u8; 32]) -> Result<()> {
    let Some(stored) = seg.sha256_hex.as_deref() else {
        return Ok(());
    };
    if hex::encode(digest).eq_ignore_ascii_case(stored) {
        return Ok(());
    }
    Err(PipelineError::Storage(format!(
        "{INTEGRITY_ERROR_PREFIX}segment {} ({}) does not match the checksum stored when it was recorded; the file was changed or damaged on disk",
        seg.index,
        segment_file_name(seg)
    )))
}

/// The recording row and its segment rows, refused when there is no audio or a segment is still open.
fn sealed_segments(outbox: &dyn Outbox, recording_id: &str) -> Result<(RecordingInfo, Vec<SegmentMeta>)> {
    let info = outbox.get_recording(recording_id)?.ok_or_else(|| PipelineError::NotFound(format!("recording {recording_id}")))?;
    let segments = outbox.segments(recording_id)?;
    if segments.is_empty() {
        return Err(PipelineError::InvalidState("the recording has no audio".into()));
    }
    if let Some(open) = segments.iter().find(|s| !s.sealed) {
        return Err(PipelineError::InvalidState(format!("segment {} is still open; repair the recording first", open.index)));
    }
    Ok((info, segments))
}

/// One item of a segment file, in file order.
enum SegmentItem {
    /// The segment's `OpusHead` (channel count already checked): its pre-skip.
    Head(u16),
    /// One audio packet and its decoder output samples.
    Audio { data: Vec<u8>, samples: u32 },
}

/// Read one sealed segment whole, check it against the SHA-256 stored when it was sealed or repaired (D94) and, when
/// `expected` is given, against the digest an earlier pass saw; then hand its items to `on_item` in file order, read
/// with an independent, CRC-checked Ogg reader. A segment holds at most [`crate::SEGMENT_SECONDS_MAX`] seconds of
/// audio, so this is the largest buffer an export holds. Returns the segment's SHA-256.
fn read_segment(seg: &SegmentMeta, expected: Option<&[u8; 32]>, mut on_item: impl FnMut(SegmentItem) -> Result<()>) -> Result<[u8; 32]> {
    let data = fs::read(&seg.path)?;
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&Sha256::digest(&data));
    verify_segment(seg, &digest)?;
    if expected.is_some_and(|seen| *seen != digest) {
        // Only possible for a segment row without a stored hash: with one, `verify_segment` refused the change above.
        return Err(PipelineError::Storage(format!(
            "segment {} ({}) changed on disk while this file was being assembled; try again",
            seg.index,
            segment_file_name(seg)
        )));
    }
    let mut reader = ogg::reading::PacketReader::new(Cursor::new(data));
    let mut n = 0usize;
    while let Some(packet) = reader.read_packet().map_err(ogg_err)? {
        match n {
            0 => {
                let head = OpusHead::parse(&packet.data)?;
                if u16::from(head.channels) != OUTPUT_CHANNELS {
                    return Err(PipelineError::Format(format!("segment {} has {} channels", seg.index, head.channels)));
                }
                on_item(SegmentItem::Head(head.pre_skip))?;
            }
            1 => {
                OpusTags::parse(&packet.data)?;
            }
            _ => {
                let samples = packet_samples(&packet.data)?;
                on_item(SegmentItem::Audio { data: packet.data, samples })?;
            }
        }
        n += 1;
    }
    if n < 2 && seg.duration_samples > 0 {
        return Err(PipelineError::Format(format!("segment {} lacks its headers", seg.index)));
    }
    Ok(digest)
}

/// Read the audio packets of every sealed segment into memory, each segment checked against its stored SHA-256
/// (D94) and read with an independent, CRC-checked Ogg reader. The whole recording ends up in memory, so the copy,
/// the exports and the decode never call this (they read one segment at a time); it stays for tests and tools that
/// want the packets themselves.
pub fn read_recording(outbox: &dyn Outbox, recording_id: &str) -> Result<RecordingPackets> {
    let (info, segments) = sealed_segments(outbox, recording_id)?;
    let mut out = RecordingPackets {
        info,
        packets: Vec::new(),
        packet_samples: Vec::new(),
        pre_skip: 0,
        duration_samples: segments.iter().map(|s| s.duration_samples).sum(),
        mic_rate: segments[0].mic_sample_rate,
        remote_rate: segments[0].remote_sample_rate,
    };
    for (i, seg) in segments.iter().enumerate() {
        read_segment(seg, None, |item| {
            match item {
                SegmentItem::Head(pre_skip) => {
                    if i == 0 {
                        out.pre_skip = pre_skip;
                    }
                }
                SegmentItem::Audio { data, samples } => {
                    out.packet_samples.push(samples);
                    out.packets.push(data);
                }
            }
            Ok(())
        })?;
    }
    Ok(out)
}

/// Removed ranges of a compacted copy, on the original timeline (48 kHz samples), sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionMap {
    cuts: Vec<(u64, u64)>,
}

impl CompactionMap {
    /// `(start, length)` of every removed range.
    pub fn cuts(&self) -> &[(u64, u64)] {
        &self.cuts
    }

    /// Samples removed in total.
    pub fn removed_samples(&self) -> u64 {
        self.cuts.iter().map(|c| c.1).sum()
    }

    /// Position on the compacted timeline of original position `t` (inside a cut: the cut's start).
    pub fn map_samples(&self, t: u64) -> u64 {
        let mut removed = 0;
        for &(start, len) in &self.cuts {
            if t <= start {
                break;
            }
            removed += (t - start).min(len);
        }
        t - removed
    }

    /// [`CompactionMap::map_samples`] in milliseconds.
    pub fn map_ms(&self, ms: u64) -> u64 {
        samples_to_ms(self.map_samples(ms_to_samples(ms)))
    }
}

/// Wanted removals: every gap between speech spans of at least [`SILENCE_COMPACT_MIN_MS`] keeps
/// [`SILENCE_COMPACT_KEEP_MS`] (half at each side). Empty speech map: nothing is removed.
fn silence_drops(spans: &[SpeechSpan], duration: u64) -> Vec<(u64, u64)> {
    if spans.is_empty() {
        return Vec::new();
    }
    let mut speech: Vec<(u64, u64)> = spans
        .iter()
        .map(|s| (ms_to_samples(s.start_ms).min(duration), ms_to_samples(s.end_ms).min(duration)))
        .filter(|(a, b)| b > a)
        .collect();
    speech.sort_unstable();
    let min_gap = ms_to_samples(SILENCE_COMPACT_MIN_MS);
    let half_keep = ms_to_samples(SILENCE_COMPACT_KEEP_MS) / 2;
    let mut drops = Vec::new();
    let mut cursor = 0u64;
    let push_gap = |a: u64, b: u64, drops: &mut Vec<(u64, u64)>| {
        if b > a && b - a >= min_gap {
            drops.push((a + half_keep, b - half_keep));
        }
    };
    for (a, b) in speech {
        push_gap(cursor, a, &mut drops);
        cursor = cursor.max(b);
    }
    push_gap(cursor, duration, &mut drops);
    drops
}

/// Packet-aligned compaction plan, one packet at a time in stream order: a packet is dropped when it lies wholly
/// inside a wanted removal, and dropped neighbours merge into one cut. The plan pass runs it to learn the cuts the
/// header needs; the write pass runs it again over the same packets and gets the same decisions without one stored
/// flag per packet.
struct Compactor<'a> {
    drops: &'a [(u64, u64)],
    next: usize,
    pos: i64,
    map: CompactionMap,
}

impl<'a> Compactor<'a> {
    fn new(drops: &'a [(u64, u64)], pre_skip: u16) -> Self {
        Self { drops, next: 0, pos: -i64::from(pre_skip), map: CompactionMap::default() }
    }

    /// Whether the next packet, `n` decoder samples long, stays in the copy.
    fn keep(&mut self, n: u32) -> bool {
        if self.next >= self.drops.len() {
            return true;
        }
        let start = self.pos;
        let end = start + i64::from(n);
        self.pos = end;
        while self.next < self.drops.len() && (self.drops[self.next].1 as i64) <= start {
            self.next += 1;
        }
        let Some(&(a, b)) = self.drops.get(self.next) else {
            return true;
        };
        if start >= a as i64 && end <= b as i64 {
            let s = start as u64;
            match self.map.cuts.last_mut() {
                Some(last) if last.0 + last.1 == s => last.1 += u64::from(n),
                _ => self.map.cuts.push((s, u64::from(n))),
            }
            return false;
        }
        true
    }
}

/// What the plan pass learned about a recording; the write pass needs nothing else.
struct CopyPlan {
    info: RecordingInfo,
    segments: Vec<SegmentMeta>,
    /// SHA-256 of each segment as the plan pass read it.
    digests: Vec<[u8; 32]>,
    /// Encoder lookahead (pre-skip of the joined stream).
    pre_skip: u16,
    /// Recorded samples (sum of the sealed segment durations).
    duration_samples: u64,
    mic_rate: u32,
    remote_rate: u32,
    /// Wanted removals; empty without compaction.
    drops: Vec<(u64, u64)>,
    map: CompactionMap,
}

/// Plan pass: check and parse every segment once, one at a time, keeping only the digests, the pre-skip and the
/// compaction cuts. Every check of the old whole-recording read happens here, before anything is written.
fn plan_copy(outbox: &dyn Outbox, recording_id: &str, compaction: bool) -> Result<CopyPlan> {
    let (info, segments) = sealed_segments(outbox, recording_id)?;
    let duration_samples: u64 = segments.iter().map(|s| s.duration_samples).sum();
    let drops = if compaction { silence_drops(&outbox.speech_spans(recording_id)?, duration_samples) } else { Vec::new() };
    let mut pre_skip = 0u16;
    let mut digests = Vec::with_capacity(segments.len());
    let map = {
        // Created at the first audio packet: by then the pre-skip of segment 0 is known.
        let mut compactor: Option<Compactor<'_>> = None;
        for (i, seg) in segments.iter().enumerate() {
            let digest = read_segment(seg, None, |item| {
                match item {
                    SegmentItem::Head(p) => {
                        if i == 0 {
                            pre_skip = p;
                        }
                    }
                    SegmentItem::Audio { samples, .. } => {
                        compactor.get_or_insert_with(|| Compactor::new(&drops, pre_skip)).keep(samples);
                    }
                }
                Ok(())
            })?;
            digests.push(digest);
        }
        compactor.map(|c| c.map).unwrap_or_default()
    };
    Ok(CopyPlan {
        mic_rate: segments[0].mic_sample_rate,
        remote_rate: segments[0].remote_sample_rate,
        info,
        segments,
        digests,
        pre_skip,
        duration_samples,
        drops,
        map,
    })
}

/// Deterministic stream serial of a recording's copies (same input, same bytes, same SHA-256).
fn copy_serial(recording_id: &str) -> u32 {
    let digest = sha256_hex(recording_id.as_bytes());
    u32::from_str_radix(&digest[..8], 16).unwrap_or(0x1A0D_0001)
}

struct WrittenCopy {
    bytes: u64,
    sha256_hex: String,
    duration_samples: u64,
}

/// Write pass: the single-stream copy of `plan` to `path` (through `<path>.part` and a rename), the segments read
/// again one at a time, each still the file the plan pass read.
fn write_copy(plan: &CopyPlan, path: &Path) -> Result<WrittenCopy> {
    let map = &plan.map;
    let duration = plan.duration_samples.saturating_sub(map.removed_samples());
    let mut tags_out = OpusTags::new(vendor_string());
    tags_out.push("TITLE", plan.info.title.clone());
    tags_out.push(tags::RECORDING_ID, plan.info.id.clone());
    tags_out.push(tags::CHANNELS, tags::CHANNEL_LAYOUT);
    tags_out.push(tags::MIC_RATE, plan.mic_rate.to_string());
    tags_out.push(tags::REMOTE_RATE, plan.remote_rate.to_string());
    tags_out.push(tags::ENCODER_DELAY, plan.pre_skip.to_string());
    tags_out.push(TAG_DURATION_MS, samples_to_ms(duration).to_string());
    if !map.cuts().is_empty() {
        tags_out.push(TAG_COMPACTED, "1");
        for &(start, len) in map.cuts() {
            tags_out.push(TAG_CUT, format!("{}+{}", samples_to_ms(start), samples_to_ms(len)));
        }
    }
    for b in &plan.info.bookmarks {
        let at = map.map_ms(b.at_ms);
        let value = match &b.label {
            Some(label) => format!("{at} {}", label.replace(['\r', '\n'], " ")),
            None => at.to_string(),
        };
        tags_out.push(TAG_BOOKMARK, value);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let part = part_path(path);
    let file = create_part(&part)?;
    let result = (|| -> Result<(u64, String)> {
        let head = OpusHead::new(OUTPUT_CHANNELS as u8, plan.pre_skip);
        let mut writer = OggOpusWriter::new(BufWriter::new(file), copy_serial(&plan.info.id), &head, &tags_out)?;
        let mut decoded = 0u64;
        let mut compactor = Compactor::new(&plan.drops, plan.pre_skip);
        for (seg, digest) in plan.segments.iter().zip(&plan.digests) {
            read_segment(seg, Some(digest), |item| {
                if let SegmentItem::Audio { data, samples } = item {
                    if compactor.keep(samples) {
                        decoded += u64::from(writer.push_packet(&data)?);
                        if writer.pending_packets() >= PACKETS_PER_PAGE {
                            writer.flush()?;
                        }
                    }
                }
                Ok(())
            })?;
        }
        debug_assert_eq!(&compactor.map, map, "the write pass makes the cuts of the plan pass");
        let granule = decoded.min(u64::from(plan.pre_skip) + duration);
        let out = writer.finish(granule)?;
        let mut file = out.into_inner().map_err(|e| PipelineError::Io(e.into_error()))?;
        file.sync_all()?;
        // Founder, question 33 В: hashed through the handle that wrote the copy and shares only reading, so the hash
        // is of the bytes written here; a change after this handle closes shows in the uploader's held re-hash.
        sha256_from_start(&mut file)
    })();
    // The handle is closed here: it shares no deleting, so the rename needs it closed.
    let (bytes, sha256_hex) = match result {
        Ok(written) => written,
        Err(e) => {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
    };
    fs::rename(&part, path)?;
    Ok(WrittenCopy { bytes, sha256_hex, duration_samples: duration })
}

/// Creates `<copy>.part` for writing and, for its hash, reading. On Windows the handle shares only reading
/// (`FILE_SHARE_READ`, founder answer 33 В): while the copy is written and hashed no other program can open it for
/// writing, rename it or delete it.
#[cfg(windows)]
fn create_part(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    /// `FILE_SHARE_READ` (winnt.h): other handles may read; opening for writing and deleting are refused.
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).share_mode(FILE_SHARE_READ).open(path)
}

/// Creates `<copy>.part` for writing and, for its hash, reading (std has no mandatory lock outside Windows).
#[cfg(not(windows))]
fn create_part(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)
}

/// Size and SHA-256 of everything in `file`, read from its start through this handle.
fn sha256_from_start(file: &mut File) -> Result<(u64, String)> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
    }
    Ok((bytes, hex::encode(hasher.finalize())))
}

fn part_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".part");
    path.with_file_name(name)
}

/// Folder holding the recording folders (parent of a segment's folder).
fn recordings_root(rec_dir_of_first_segment: &Path) -> Result<PathBuf> {
    rec_dir_of_first_segment
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| PipelineError::Storage("cannot locate the recordings folder".into()))
}

/// Compaction map the upload copy of `recording_id` would use.
pub fn compaction_map(outbox: &dyn Outbox, recording_id: &str) -> Result<CompactionMap> {
    Ok(plan_copy(outbox, recording_id, true)?.map)
}

/// Build the upload copy (one logical Ogg Opus stream, optionally silence-compacted) in
/// `<recordings dir>/.staging/<id>-upload.opus`, one segment in memory at a time.
pub fn assemble_upload_copy(outbox: &dyn Outbox, recording_id: &str, compaction: bool) -> Result<UploadRequest> {
    let plan = plan_copy(outbox, recording_id, compaction)?;
    let path = recordings_root(&plan.segments[0].path)?.join(STAGING_DIR).join(staging_file_name(recording_id));
    let written = write_copy(&plan, &path)?;
    Ok(UploadRequest {
        recording_id: recording_id.to_string(),
        file: path,
        file_size: written.bytes,
        sha256_hex: written.sha256_hex,
        content_type: CONTENT_TYPE.to_string(),
        filename: format!("{}.opus", sanitize_file_stem(&plan.info.title, "recording")),
        duration_ms: samples_to_ms(written.duration_samples),
        resume: UploadResume::default(),
    })
}

/// Decode a recording and hand interleaved stereo blocks of exactly the recorded duration to `sink`. Every segment
/// is checked before `sink` sees any audio; the decode then reads them again one at a time.
pub fn decode_recording_with(outbox: &dyn Outbox, recording_id: &str, mut sink: impl FnMut(&[f32]) -> Result<()>) -> Result<u64> {
    let plan = plan_copy(outbox, recording_id, false)?;
    let ch = usize::from(OUTPUT_CHANNELS);
    let mut decoder = LibopusDecoder::new(OUTPUT_CHANNELS)?;
    let mut skip = u64::from(plan.pre_skip);
    let mut left = plan.duration_samples;
    let mut pcm = Vec::with_capacity(5_760 * ch);
    for (seg, digest) in plan.segments.iter().zip(&plan.digests) {
        if left == 0 {
            break;
        }
        read_segment(seg, Some(digest), |item| {
            let SegmentItem::Audio { data, .. } = item else {
                return Ok(());
            };
            if left == 0 {
                return Ok(());
            }
            pcm.clear();
            let n = decoder.decode(&data, &mut pcm)? as u64;
            let drop = skip.min(n);
            skip -= drop;
            let take = (n - drop).min(left);
            if take > 0 {
                let a = drop as usize * ch;
                sink(&pcm[a..a + take as usize * ch])?;
                left -= take;
            }
            Ok(())
        })?;
    }
    // A repaired recording can end a few milliseconds early (the encoder lookahead was never flushed).
    let silence = vec![0.0f32; 4_800 * ch];
    while left > 0 {
        let n = left.min(4_800);
        sink(&silence[..n as usize * ch])?;
        left -= n;
    }
    Ok(plan.duration_samples)
}

/// Decode a whole recording into memory (tests and short clips).
pub fn decode_recording(outbox: &dyn Outbox, recording_id: &str) -> Result<Vec<f32>> {
    let mut all = Vec::new();
    decode_recording_with(outbox, recording_id, |block| {
        all.extend_from_slice(block);
        Ok(())
    })?;
    Ok(all)
}

/// Encode one chunk of 16 kHz mono i16 samples through `encoder` and write the LAME output into `writer`.
/// `mp3_buf` is a scratch vector the caller reuses between calls.
fn mp3_encode_pcm(encoder: &mut Mp3Encoder, pcm: &[i16], mp3_buf: &mut Vec<u8>, writer: &mut BufWriter<File>) -> Result<()> {
    if pcm.is_empty() {
        return Ok(());
    }
    let needed = mp3lame_encoder::max_required_buffer_size(pcm.len());
    if mp3_buf.capacity() < needed {
        mp3_buf.reserve(needed - mp3_buf.capacity());
    }
    mp3_buf.clear();
    let n = encoder
        .encode(MonoPcm(pcm), mp3_buf.spare_capacity_mut())
        .map_err(|e| PipelineError::Codec(format!("mp3: encode: {e:?}")))?;
    // SAFETY: `encode` just filled the first `n` bytes of the spare capacity.
    unsafe {
        mp3_buf.set_len(n);
    }
    writer.write_all(mp3_buf).map_err(|e| PipelineError::Storage(format!("mp3: {e}")))?;
    Ok(())
}

/// What `mp3_listening_mix_plan` found about a stereo recording (contract revision 7, QUESTIONS.md D156): the gain
/// [`MonoMix::balanced`] applies to the microphone, the integrated loudness of the mix with that gain, and each
/// side's speech level and the seconds it rests on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixPlan {
    /// The microphone's balance gain in dB ([`VoiceBalance::mic_gain_db`]); 0 for none.
    pub mic_gain_db: f64,
    /// The integrated loudness (LUFS, ITU-R BS.1770) of the mix with that gain, before the normalizing gain, or
    /// `None` for silence.
    pub loudness: Option<f64>,
    /// The speech level (LUFS) and seconds of speech of the microphone without its leak, `None` for mono or none.
    pub mic_speech: Option<SpeechLevel>,
    /// The same for the system audio.
    pub sys_speech: Option<SpeechLevel>,
}

/// Passes before the MP3 encode (contract revision 7, QUESTIONS.md D156, macOS D96 `listening_mix_plan`): the
/// stereo input is resampled to [`MP3_MIX_RATE`] first, pass 1 measures each side's speech ([`VoiceBalance`]) and
/// the loudness of the mix without a balance, and pass 1.5 (only when the balance gain is non-zero) re-measures the
/// loudness of the balanced mix. `decode` hands interleaved f32 blocks at `source_rate` to its argument and may be
/// called more than once.
pub fn mp3_listening_mix_plan(
    source_rate: u32,
    channels: u16,
    mut decode: impl FnMut(&mut dyn FnMut(&[f32]) -> Result<()>) -> Result<()>,
) -> Result<MixPlan> {
    let mut rs_buf: Vec<f32> = Vec::with_capacity(1_920 * usize::from(channels));
    let mut mono_buf: Vec<f32> = Vec::with_capacity(1_920);
    let (mic_gain_db, mic_speech, sys_speech, unbalanced_loudness) = {
        let mut resampler = RubatoResampler::new(source_rate, MP3_MIX_RATE, channels)?;
        let mut balance = VoiceBalance::new(MP3_MIX_RATE, channels);
        let mut mix = MonoMix::balanced(MP3_MIX_RATE, channels, 0.0);
        let mut loudness = Loudness::new(MP3_MIX_RATE);
        decode(&mut |block| {
            rs_buf.clear();
            resampler.process(block, &mut rs_buf)?;
            balance.push(&rs_buf);
            mono_buf.clear();
            mix.push(&rs_buf, &mut mono_buf);
            loudness.push(&mono_buf);
            Ok(())
        })?;
        rs_buf.clear();
        resampler.flush(&mut rs_buf)?;
        balance.push(&rs_buf);
        mono_buf.clear();
        mix.push(&rs_buf, &mut mono_buf);
        loudness.push(&mono_buf);
        mono_buf.clear();
        mix.finish(&mut mono_buf);
        loudness.push(&mono_buf);
        let (mic_s, sys_s) = balance.levels();
        (balance.mic_gain_db(), mic_s, sys_s, loudness.integrated())
    };
    let loudness = if mic_gain_db == 0.0 {
        unbalanced_loudness
    } else {
        let mut resampler = RubatoResampler::new(source_rate, MP3_MIX_RATE, channels)?;
        let mut mix = MonoMix::balanced(MP3_MIX_RATE, channels, mic_gain_db);
        let mut loudness = Loudness::new(MP3_MIX_RATE);
        decode(&mut |block| {
            rs_buf.clear();
            resampler.process(block, &mut rs_buf)?;
            mono_buf.clear();
            mix.push(&rs_buf, &mut mono_buf);
            loudness.push(&mono_buf);
            Ok(())
        })?;
        rs_buf.clear();
        resampler.flush(&mut rs_buf)?;
        mono_buf.clear();
        mix.push(&rs_buf, &mut mono_buf);
        loudness.push(&mono_buf);
        mono_buf.clear();
        mix.finish(&mut mono_buf);
        loudness.push(&mono_buf);
        loudness.integrated()
    };
    Ok(MixPlan { mic_gain_db, loudness, mic_speech, sys_speech })
}

/// Pass 2 of the MP3 export (contract revision 7, QUESTIONS.md D156, macOS D96 `listening_mix`): the stereo input
/// is resampled to [`MP3_MIX_RATE`], [`MonoMix::balanced`] applies `plan.mic_gain_db` and sums to mono, the mix is
/// brought to `target_lufs` and limited to [`mixdown::CEILING_DBFS`], and 16-bit mono PCM is handed to `sink` block
/// by block. Returns the PCM frames handed over.
pub fn mp3_listening_mix(
    plan: &MixPlan,
    source_rate: u32,
    channels: u16,
    target_lufs: f64,
    mut decode: impl FnMut(&mut dyn FnMut(&[f32]) -> Result<()>) -> Result<()>,
    mut sink: impl FnMut(&[i16]) -> Result<()>,
) -> Result<u64> {
    let gain = normalizing_gain(plan.loudness, target_lufs);
    let mut resampler = RubatoResampler::new(source_rate, MP3_MIX_RATE, channels)?;
    let mut mix = MonoMix::balanced(MP3_MIX_RATE, channels, plan.mic_gain_db);
    let mut limiter = Limiter::new(MP3_MIX_RATE);
    let mut rs_buf: Vec<f32> = Vec::with_capacity(1_920 * usize::from(channels));
    let mut mono_buf: Vec<f32> = Vec::with_capacity(1_920);
    let mut scaled: Vec<f32> = Vec::with_capacity(1_920);
    let mut limited: Vec<f32> = Vec::with_capacity(1_920);
    let mut pcm: Vec<i16> = Vec::with_capacity(1_920);
    let mut frames = 0u64;
    decode(&mut |block| {
        rs_buf.clear();
        resampler.process(block, &mut rs_buf)?;
        mono_buf.clear();
        mix.push(&rs_buf, &mut mono_buf);
        scaled.clear();
        scaled.extend(mono_buf.iter().map(|&s| s * gain));
        limited.clear();
        limiter.process(&scaled, &mut limited);
        if !limited.is_empty() {
            pcm.clear();
            pcm.extend(limited.drain(..).map(|s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16));
            frames += pcm.len() as u64;
            sink(&pcm)?;
        }
        Ok(())
    })?;
    rs_buf.clear();
    resampler.flush(&mut rs_buf)?;
    mono_buf.clear();
    mix.push(&rs_buf, &mut mono_buf);
    mix.finish(&mut mono_buf);
    scaled.clear();
    scaled.extend(mono_buf.iter().map(|&s| s * gain));
    limited.clear();
    limiter.process(&scaled, &mut limited);
    limiter.finish(&mut limited);
    if !limited.is_empty() {
        pcm.clear();
        pcm.extend(limited.drain(..).map(|s| (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16));
        frames += pcm.len() as u64;
        sink(&pcm)?;
    }
    Ok(frames)
}

/// The integrated loudness of the listening mix of `decode` as it will be written - balanced, before the normalizing
/// gain. Convenience wrapper over [`mp3_listening_mix_plan`].
pub fn mp3_listening_mix_loudness(
    source_rate: u32,
    channels: u16,
    decode: impl FnMut(&mut dyn FnMut(&[f32]) -> Result<()>) -> Result<()>,
) -> Result<Option<f64>> {
    Ok(mp3_listening_mix_plan(source_rate, channels, decode)?.loudness)
}

/// Bytes of the WAV header hound writes for 16-bit stereo (RIFF, `fmt ` with PCMWAVEFORMAT, `data` chunk header).
const WAV_HEADER_BYTES: u64 = 44;
/// Bytes of one 48 kHz frame in the WAV export (16-bit stereo).
const WAV_BYTES_PER_FRAME: u64 = OUTPUT_CHANNELS as u64 * 2;
/// Longest `.wav` export (D85): hound 3.5.1 keeps the RIFF and `data` sizes in u32 without a check, so header plus
/// audio must stay within u32::MAX bytes: 1_073_741_812 frames, about 6 h 12 min 49 s.
const WAV_MAX_FRAMES: u64 = (u32::MAX as u64 - WAV_HEADER_BYTES) / WAV_BYTES_PER_FRAME;

/// Refuse a `.wav` export whose size fields would overflow (D85), from the segment rows alone.
fn ensure_wav_fits(outbox: &dyn Outbox, recording_id: &str) -> Result<()> {
    let frames: u64 = outbox.segments(recording_id)?.iter().map(|s| s.duration_samples).sum();
    if frames <= WAV_MAX_FRAMES {
        return Ok(());
    }
    Err(PipelineError::InvalidArgument(
        "This recording is too long for a .wav file, which holds at most 6 h 12 min of audio. Export it as .opus instead.".into(),
    ))
}

/// Export into `dir` as `.opus` (single stream, no re-encode) or `.wav` (48 kHz 16-bit stereo).
pub fn export_recording(outbox: &dyn Outbox, recording_id: &str, format: ExportFormat, dir: &Path) -> Result<ExportResult> {
    if format == ExportFormat::Wav {
        // D85: before any folder or file exists and before any audio is read.
        ensure_wav_fits(outbox, recording_id)?;
    }
    fs::create_dir_all(dir)?;
    let info = outbox.get_recording(recording_id)?.ok_or_else(|| PipelineError::NotFound(format!("recording {recording_id}")))?;
    let stem = sanitize_file_stem(&info.title, "recording");
    let path = match format {
        ExportFormat::Opus => {
            let plan = plan_copy(outbox, recording_id, false)?;
            let path = unique_path(dir, &stem, "opus");
            write_copy(&plan, &path)?;
            path
        }
        ExportFormat::Wav => {
            let path = unique_path(dir, &stem, "wav");
            let part = part_path(&path);
            let spec = hound::WavSpec {
                channels: OUTPUT_CHANNELS,
                sample_rate: PIPELINE_SAMPLE_RATE,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let result = (|| -> Result<()> {
                let mut writer = hound::WavWriter::create(&part, spec).map_err(|e| PipelineError::Storage(format!("wav: {e}")))?;
                decode_recording_with(outbox, recording_id, |block| {
                    for &v in block {
                        let s = (v.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                        writer.write_sample(s).map_err(|e| PipelineError::Storage(format!("wav: {e}")))?;
                    }
                    Ok(())
                })?;
                writer.finalize().map_err(|e| PipelineError::Storage(format!("wav: {e}")))?;
                // Windows flushes file buffers only through a handle with write access.
                fs::OpenOptions::new().write(true).open(&part)?.sync_all()?;
                Ok(())
            })();
            if let Err(e) = result {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
            fs::rename(&part, &path)?;
            path
        }
        ExportFormat::Mp3 => {
            // D156 Rev 7 listening mix (QUESTIONS.md D156 / macOS D96). The whole chain lives in
            // [`mp3_listening_mix_plan`] and [`mp3_listening_mix`]; this branch only wires LAME to them and holds
            // the `.part` file. See those functions for the three passes and the macOS counterpart.
            let path = unique_path(dir, &stem, "mp3");
            let part = part_path(&path);
            let plan = mp3_listening_mix_plan(PIPELINE_SAMPLE_RATE, OUTPUT_CHANNELS, |handler| {
                decode_recording_with(outbox, recording_id, handler)?;
                Ok(())
            })?;
            let mut encoder = Mp3Builder::new()
                .ok_or_else(|| PipelineError::Codec("mp3: lame allocation failed".into()))?
                .with_num_channels(1)
                .map_err(|e| PipelineError::Codec(format!("mp3: channels: {e:?}")))?
                .with_sample_rate(MP3_MIX_RATE)
                .map_err(|e| PipelineError::Codec(format!("mp3: sample rate: {e:?}")))?
                .with_brate(Bitrate::Kbps48)
                .map_err(|e| PipelineError::Codec(format!("mp3: bitrate: {e:?}")))?
                .with_quality(Mp3Quality::NearBest)
                .map_err(|e| PipelineError::Codec(format!("mp3: quality: {e:?}")))?
                .build()
                .map_err(|e| PipelineError::Codec(format!("mp3: build: {e:?}")))?;
            let result = (|| -> Result<()> {
                let mut writer = BufWriter::new(File::create(&part)?);
                let mut mp3_buf: Vec<u8> = Vec::new();
                mp3_listening_mix(
                    &plan,
                    PIPELINE_SAMPLE_RATE,
                    OUTPUT_CHANNELS,
                    TARGET_LUFS + MP3_CODING_LOSS_LU,
                    |handler| {
                        decode_recording_with(outbox, recording_id, handler)?;
                        Ok(())
                    },
                    |pcm| mp3_encode_pcm(&mut encoder, pcm, &mut mp3_buf, &mut writer),
                )?;
                // LAME holds up to 1152 samples per channel in its internal buffer; flush them.
                let flush_needed = mp3lame_encoder::max_required_buffer_size(1152);
                let mut flush_buf: Vec<u8> = Vec::with_capacity(flush_needed);
                let n = encoder
                    .flush::<FlushNoGap>(flush_buf.spare_capacity_mut())
                    .map_err(|e| PipelineError::Codec(format!("mp3: flush: {e:?}")))?;
                // SAFETY: `flush` just filled the first `n` bytes of the spare capacity.
                unsafe {
                    flush_buf.set_len(n);
                }
                writer.write_all(&flush_buf).map_err(|e| PipelineError::Storage(format!("mp3: {e}")))?;
                writer.flush().map_err(|e| PipelineError::Storage(format!("mp3: {e}")))?;
                // Windows flushes file buffers only through a handle with write access.
                fs::OpenOptions::new().write(true).open(&part)?.sync_all()?;
                Ok(())
            })();
            if let Err(e) = result {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
            fs::rename(&part, &path)?;
            path
        }
    };
    Ok(ExportResult {
        recording_id: recording_id.to_string(),
        path: path.to_string_lossy().into_owned(),
        bytes: fs::metadata(&path)?.len(),
        format,
    })
}

/// [`UploadBackend`] that "uploads" by copying the upload copy into a local folder (local mode).
pub struct LocalExportBackend {
    dir: PathBuf,
}

impl LocalExportBackend {
    /// Copy finished recordings into `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Destination folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl UploadBackend for LocalExportBackend {
    fn id(&self) -> &'static str {
        LOCAL_BACKEND_ID
    }

    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome> {
        fs::create_dir_all(&self.dir)?;
        let stem = Path::new(&request.filename)
            .file_stem()
            .map(|s| sanitize_file_stem(&s.to_string_lossy(), "recording"))
            .unwrap_or_else(|| "recording".to_string());
        let preferred = self.dir.join(format!("{stem}.opus"));
        let receipt = |path: &Path| UploadReceipt {
            backend: LOCAL_BACKEND_ID.to_string(),
            remote_id: path.to_string_lossy().into_owned(),
            bytes: request.file_size,
            sha256_hex: request.sha256_hex.clone(),
        };
        if preferred.exists() && sha256_file(&preferred)? == request.sha256_hex {
            progress(request.file_size, request.file_size);
            return Ok(UploadOutcome::Uploaded(receipt(&preferred)));
        }
        let dest = if preferred.exists() { unique_path(&self.dir, &stem, "opus") } else { preferred };
        let part = part_path(&dest);
        let copied = (|| -> Result<u64> {
            let mut src = File::open(&request.file)?;
            let mut dst = File::create(&part)?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut sent = 0u64;
            progress(0, request.file_size);
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])?;
                sent += n as u64;
                progress(sent, request.file_size);
            }
            dst.sync_all()?;
            Ok(sent)
        })();
        let sent = match copied {
            Ok(n) => n,
            Err(e) => {
                let _ = fs::remove_file(&part);
                return Err(e);
            }
        };
        let sha = sha256_file(&part)?;
        if sent != request.file_size || sha != request.sha256_hex {
            let _ = fs::remove_file(&part);
            return Ok(UploadOutcome::RetryLater {
                after_ms: 0,
                reason: "the copied file does not match the upload copy".into(),
                resume: request.resume.clone(),
            });
        }
        fs::rename(&part, &dest)?;
        Ok(UploadOutcome::Uploaded(receipt(&dest)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_drops_keep_half_a_second_and_ignore_short_pauses() {
        let spans = [SpeechSpan { start_ms: 1_000, end_ms: 2_000 }, SpeechSpan { start_ms: 3_000, end_ms: 4_000 }];
        let drops = silence_drops(&spans, ms_to_samples(10_000));
        // leading pause of 1 s and the 1 s pause are kept, the 6 s tail loses 5.5 s
        assert_eq!(drops, vec![(ms_to_samples(4_250), ms_to_samples(9_750))]);
        assert!(silence_drops(&[], 480_000).is_empty());
    }

    #[test]
    fn compaction_map_remaps_positions() {
        let map = CompactionMap { cuts: vec![(48_000, 96_000), (240_000, 48_000)] };
        assert_eq!(map.removed_samples(), 144_000);
        assert_eq!(map.map_samples(24_000), 24_000);
        assert_eq!(map.map_samples(96_000), 48_000);
        assert_eq!(map.map_samples(200_000), 104_000);
        assert_eq!(map.map_ms(6_000), 3_000);
        // inside the second cut: mapped to where the cut starts on the compacted timeline
        assert_eq!(map.map_ms(5_500), 3_000);
    }

    /// The whole-recording plan the copy used before D144 (`plan_compaction` at 2f41d97), word for word but for its
    /// inputs: the oracle of the streaming [`Compactor`].
    fn reference_plan(packet_samples: &[u32], pre_skip: u16, drops: &[(u64, u64)]) -> (Vec<bool>, CompactionMap) {
        let mut keep = vec![true; packet_samples.len()];
        let mut map = CompactionMap::default();
        if drops.is_empty() {
            return (keep, map);
        }
        let lookahead = i64::from(pre_skip);
        let mut pos = -lookahead;
        let mut d = 0usize;
        for (i, &n) in packet_samples.iter().enumerate() {
            let start = pos;
            let end = pos + i64::from(n);
            pos = end;
            while d < drops.len() && (drops[d].1 as i64) <= start {
                d += 1;
            }
            let Some(&(a, b)) = drops.get(d) else {
                break;
            };
            if start >= a as i64 && end <= b as i64 {
                keep[i] = false;
                let s = start as u64;
                match map.cuts.last_mut() {
                    Some(last) if last.0 + last.1 == s => last.1 += u64::from(n),
                    _ => map.cuts.push((s, u64::from(n))),
                }
            }
        }
        (keep, map)
    }

    /// xorshift64*: a fixed sequence, so a failure names a case that reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn the_streaming_compactor_makes_the_whole_recording_plan() {
        // Every Opus frame size at 48 kHz (2.5 to 60 ms), pre-skips up to 80 ms, drops anywhere (also before the
        // first sample, past the end, touching each other) or derived from speech maps as the copy derives them.
        const FRAMES: [u32; 6] = [120, 240, 480, 960, 1_920, 2_880];
        let mut rng = Rng(0x1A0D_2026_1229_0031);
        let mut compacted = 0;
        for case in 0..3_000 {
            let len = rng.below(400) as usize;
            let packets: Vec<u32> = (0..len).map(|_| if rng.below(4) == 0 { FRAMES[rng.below(6) as usize] } else { 960 }).collect();
            let pre_skip = if rng.below(3) == 0 { rng.below(3_841) as u16 } else { 312 };
            let total: u64 = packets.iter().map(|&n| u64::from(n)).sum();
            let drops: Vec<(u64, u64)> = if case % 2 == 0 {
                let mut drops = Vec::new();
                let mut at = rng.below(48_000);
                for _ in 0..rng.below(8) {
                    let a = at + rng.below(96_000);
                    let b = a + rng.below(200_000);
                    drops.push((a, b));
                    at = b + if rng.below(5) == 0 { 0 } else { rng.below(96_000) };
                }
                drops
            } else {
                let mut spans = Vec::new();
                let mut ms = rng.below(5_000);
                for _ in 0..rng.below(10) {
                    let end = ms + 1 + rng.below(4_000);
                    spans.push(SpeechSpan { start_ms: ms, end_ms: end });
                    ms = end + rng.below(9_000);
                }
                silence_drops(&spans, total)
            };
            let (want_keep, want_map) = reference_plan(&packets, pre_skip, &drops);
            let mut compactor = Compactor::new(&drops, pre_skip);
            let got_keep: Vec<bool> = packets.iter().map(|&n| compactor.keep(n)).collect();
            assert_eq!(got_keep, want_keep, "case {case}: keep flags ({len} packets, pre-skip {pre_skip}, drops {drops:?})");
            assert_eq!(compactor.map, want_map, "case {case}: cuts");
            if !want_map.cuts().is_empty() {
                compacted += 1;
            }
        }
        assert!(compacted > 1_000, "most cases cut something: {compacted}");
    }

    #[test]
    fn a_segment_that_changes_between_the_passes_is_refused() {
        // A row without a stored hash cannot catch a change by itself: the digest of the plan pass does, with an
        // error that lets the uploader try again. A row with a stored hash gives the integrity error first (D94).
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        fs::create_dir_all(&target).expect("target tmp");
        let dir = tempfile::Builder::new().prefix("export-passes").tempdir_in(&target).expect("temp dir");
        let path = dir.path().join("seg-00003.opus");
        let mut seen = [0u8; 32];
        seen.copy_from_slice(&Sha256::digest(b"bytes of the plan pass"));
        fs::write(&path, b"bytes of the write pass").expect("write");
        let mut seg = SegmentMeta {
            recording_id: "rec".into(),
            index: 3,
            path,
            start_sample: 0,
            duration_samples: 48_000,
            mic_sample_rate: 48_000,
            remote_sample_rate: 48_000,
            output_sample_rate: 48_000,
            channels: 2,
            bytes: 23,
            sha256_hex: None,
            sealed: true,
        };
        let mut items = 0;
        let changed = read_segment(&seg, Some(&seen), |_| {
            items += 1;
            Ok(())
        })
        .expect_err("refused");
        assert_eq!(items, 0, "nothing of the changed file is used");
        assert!(matches!(&changed, PipelineError::Storage(m) if m.contains("segment 3 (seg-00003.opus) changed on disk")), "{changed:?}");
        assert!(!is_integrity_error(&changed), "trying again can help: {changed:?}");
        seg.sha256_hex = Some(sha256_hex(b"bytes of the plan pass"));
        let integrity = read_segment(&seg, Some(&seen), |_| Ok(())).expect_err("refused");
        assert!(is_integrity_error(&integrity), "{integrity:?}");
    }

    #[test]
    fn the_part_file_is_written_and_hashed_by_its_own_handle_alone() {
        // Founder, question 33 В: no other program writes the copy while it is written and hashed.
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        fs::create_dir_all(&target).expect("target tmp");
        let dir = tempfile::Builder::new().prefix("export-part").tempdir_in(&target).expect("temp dir");
        let part = dir.path().join("rec-upload.opus.part");
        let mut file = create_part(&part).expect("create");
        file.write_all(b"OggS written bytes").expect("write");
        // Others may still read it.
        assert_eq!(fs::read(&part).expect("read while open"), b"OggS written bytes");
        #[cfg(windows)]
        {
            // ERROR_SHARING_VIOLATION: no other writer and no rename while this handle is open.
            let writer = fs::OpenOptions::new().write(true).open(&part).expect_err("no other writer");
            assert_eq!(writer.raw_os_error(), Some(32), "{writer}");
            let moved = fs::rename(&part, dir.path().join("moved.opus")).expect_err("no rename while open");
            assert_eq!(moved.raw_os_error(), Some(32), "{moved}");
        }
        assert_eq!(sha256_from_start(&mut file).expect("hash"), (18, sha256_hex(b"OggS written bytes")));
        drop(file);
        fs::rename(&part, dir.path().join("rec-upload.opus")).expect("renamed once closed");
    }

    /// D156: a stereo recording (48 kHz source) whose user talks 9 dB under the other side (400 Hz from the
    /// microphone, 500 Hz from the system audio, in turns of 5 s, over a floor of quiet noise) leaves the listening
    /// mix with both voices equally loud and the whole at the target: the plan raises the microphone by the gap and
    /// measures the balanced mix. Ported from the macOS test of the same name (ironmemo-macos-app D96).
    #[test]
    fn the_listening_mix_balances_a_quiet_microphone() {
        use crate::impls::mixdown::{db_to_gain, Loudness};
        const SRC_RATE: u32 = PIPELINE_SAMPLE_RATE;
        const CHANNELS: u16 = OUTPUT_CHANNELS;
        const TURNS: usize = 4;
        let rate = SRC_RATE as usize;
        let (turn, burst, period) = (rate * 5, rate * 3 / 10, rate / 2);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut floor = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * db_to_gain(-70.0) * 3f64.sqrt()
        };
        let tone = |freq: f64, rms_dbfs: f64, i: usize| {
            db_to_gain(rms_dbfs) * 2f64.sqrt() * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin()
        };
        let mut pcm = Vec::with_capacity(TURNS * 2 * turn * 2);
        for i in 0..TURNS * 2 * turn {
            let (user_turn, talking) = ((i / turn) % 2 == 0, i % turn % period >= period - burst);
            let mic = if user_turn && talking { tone(400.0, -35.0, i) } else { 0.0 };
            let sys = if !user_turn && talking { tone(500.0, -26.0, i) } else { 0.0 };
            pcm.push((mic + floor()) as f32);
            pcm.push((sys + floor()) as f32);
        }

        let plan = mp3_listening_mix_plan(SRC_RATE, CHANNELS, |handler| handler(&pcm)).expect("plan");
        assert!((plan.mic_gain_db - 9.0).abs() < 0.5, "{plan:?}");
        for (side, speech) in [("microphone", plan.mic_speech), ("system audio", plan.sys_speech)] {
            assert!(speech.is_some_and(|(_, secs)| (secs - 12.0).abs() < 0.2), "{side}: {speech:?}");
        }
        let mut mix_i16: Vec<i16> = Vec::new();
        mp3_listening_mix(&plan, SRC_RATE, CHANNELS, TARGET_LUFS, |handler| handler(&pcm), |pcm_batch| {
            mix_i16.extend_from_slice(pcm_batch);
            Ok(())
        })
        .expect("mix");
        let mix: Vec<f32> = mix_i16.iter().map(|&s| f32::from(s) / 32_768.0).collect();

        // The mix is at MP3_MIX_RATE (16 kHz); the turn/burst/period above are at the 48 kHz source rate.
        let mix_rate = MP3_MIX_RATE as usize;
        let (m_turn, m_burst, m_period) = (mix_rate * 5, mix_rate * 3 / 10, mix_rate / 2);
        let voice_rms_dbfs = |side: usize| -> f32 {
            let middles = (0..TURNS).flat_map(|k| (0..10usize).map(move |j| (2 * k + side) * m_turn + j * m_period + m_period - m_burst));
            let mut picked: Vec<f32> = Vec::new();
            for b in middles {
                let (from, to) = (b + mix_rate * 6 / 100, b + mix_rate * 24 / 100);
                if to <= mix.len() {
                    picked.extend_from_slice(&mix[from..to]);
                }
            }
            if picked.is_empty() {
                return f32::NEG_INFINITY;
            }
            let ms = picked.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / picked.len() as f64;
            if ms > 0.0 { (10.0 * ms.log10()) as f32 } else { f32::NEG_INFINITY }
        };
        let (user, other) = (voice_rms_dbfs(0), voice_rms_dbfs(1));
        assert!((user - other).abs() < 1.0, "the user at {user:.2} dBFS, the other side at {other:.2} dBFS");

        let mut meter = Loudness::new(MP3_MIX_RATE);
        meter.push(&mix);
        let loudness = meter.integrated().expect("loud enough");
        assert!((loudness - TARGET_LUFS).abs() < 0.1, "the mix at {loudness:.2} LUFS");

        let loudness_again = mp3_listening_mix_loudness(SRC_RATE, CHANNELS, |handler| handler(&pcm)).expect("loudness");
        assert_eq!(loudness_again, plan.loudness, "the loudness of the balanced mix");
    }
}

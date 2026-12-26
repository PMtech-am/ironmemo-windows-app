//! Export and upload copies (PROTOCOL.md §1.3 step 1, docs/04 §7.4).
//!
//! All segments of a recording come from one continuous Opus encoder, so their audio packets, joined in
//! order, are one valid stream. [`assemble_upload_copy`] and the `.opus` export re-mux them into ONE logical
//! Ogg stream (one header, one serial, continuous granule positions, no re-encoding); the pre-skip is the
//! encoder lookahead from segment 0 and the end-of-stream granule trims the stream to the recorded duration.
//! The `.wav` export decodes that stream to 48 kHz 16-bit stereo of exactly the recorded duration.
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

use crate::impls::oggopus::{packet_samples, OggOpusWriter, OpusHead, OpusTags};
use crate::impls::opus::LibopusDecoder;
use crate::impls::segment::{tags, vendor_string, PACKETS_PER_PAGE};
use crate::impls::util::{
    ms_to_samples, samples_to_ms, sanitize_file_stem, sha256_file, sha256_hex, staging_file_name, unique_path, STAGING_DIR,
};
use crate::ipc::{ExportFormat, ExportResult};
use crate::{
    Outbox, PipelineError, RecordingInfo, Result, SegmentMeta, SpeechSpan, UploadBackend, UploadOutcome, UploadReceipt, UploadRequest,
    UploadResume, OUTPUT_CHANNELS, PIPELINE_SAMPLE_RATE, SILENCE_COMPACT_KEEP_MS, SILENCE_COMPACT_MIN_MS,
};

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

/// Audio packets of a whole recording.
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

/// True for the error [`read_recording`] returns when a segment fails its checksum (D94); retrying cannot help.
pub(crate) fn is_integrity_error(e: &PipelineError) -> bool {
    matches!(e, PipelineError::Storage(m) if m.starts_with(INTEGRITY_ERROR_PREFIX))
}

/// Compare a sealed segment's bytes with the SHA-256 stored when it was sealed or repaired (D94). Both store the hash
/// of the final file (`SegmentWriter::seal` after `sync_all`, `repair_segment` after the repair), so any difference
/// means the file changed on disk afterwards, even when every Ogg page still has a valid CRC.
fn verify_segment(seg: &SegmentMeta, data: &[u8]) -> Result<()> {
    let Some(stored) = seg.sha256_hex.as_deref() else {
        return Ok(());
    };
    if sha256_hex(data).eq_ignore_ascii_case(stored) {
        return Ok(());
    }
    let name = seg.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Err(PipelineError::Storage(format!(
        "{INTEGRITY_ERROR_PREFIX}segment {} ({name}) does not match the checksum stored when it was recorded; the file was changed or damaged on disk",
        seg.index
    )))
}

/// Read the audio packets of every sealed segment with an independent Ogg reader (CRC-checked) after checking each
/// file against its stored SHA-256 (D94).
pub fn read_recording(outbox: &dyn Outbox, recording_id: &str) -> Result<RecordingPackets> {
    let info = outbox.get_recording(recording_id)?.ok_or_else(|| PipelineError::NotFound(format!("recording {recording_id}")))?;
    let segments = outbox.segments(recording_id)?;
    if segments.is_empty() {
        return Err(PipelineError::InvalidState("the recording has no audio".into()));
    }
    if let Some(open) = segments.iter().find(|s| !s.sealed) {
        return Err(PipelineError::InvalidState(format!("segment {} is still open; repair the recording first", open.index)));
    }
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
        let data = fs::read(&seg.path)?;
        verify_segment(seg, &data)?;
        let mut reader = ogg::reading::PacketReader::new(Cursor::new(data));
        let mut n = 0usize;
        while let Some(packet) = reader.read_packet().map_err(ogg_err)? {
            match n {
                0 => {
                    let head = OpusHead::parse(&packet.data)?;
                    if u16::from(head.channels) != OUTPUT_CHANNELS {
                        return Err(PipelineError::Format(format!("segment {} has {} channels", seg.index, head.channels)));
                    }
                    if i == 0 {
                        out.pre_skip = head.pre_skip;
                    }
                }
                1 => {
                    OpusTags::parse(&packet.data)?;
                }
                _ => {
                    out.packet_samples.push(packet_samples(&packet.data)?);
                    out.packets.push(packet.data);
                }
            }
            n += 1;
        }
        if n < 2 && seg.duration_samples > 0 {
            return Err(PipelineError::Format(format!("segment {} lacks its headers", seg.index)));
        }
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

/// Packet-aligned plan: indices of the packets to drop and the resulting map.
fn plan_compaction(rec: &RecordingPackets, spans: &[SpeechSpan]) -> (Vec<bool>, CompactionMap) {
    let drops = silence_drops(spans, rec.duration_samples);
    let mut keep = vec![true; rec.packets.len()];
    let mut map = CompactionMap::default();
    if drops.is_empty() {
        return (keep, map);
    }
    let lookahead = i64::from(rec.pre_skip);
    let mut pos = -lookahead;
    let mut d = 0usize;
    for (i, &n) in rec.packet_samples.iter().enumerate() {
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

/// Write the single-stream copy of `rec` to `path` (through `<path>.part` and a rename).
fn write_copy(rec: &RecordingPackets, keep: &[bool], map: &CompactionMap, path: &Path) -> Result<WrittenCopy> {
    let duration = rec.duration_samples.saturating_sub(map.removed_samples());
    let mut tags_out = OpusTags::new(vendor_string());
    tags_out.push("TITLE", rec.info.title.clone());
    tags_out.push(tags::RECORDING_ID, rec.info.id.clone());
    tags_out.push(tags::CHANNELS, tags::CHANNEL_LAYOUT);
    tags_out.push(tags::MIC_RATE, rec.mic_rate.to_string());
    tags_out.push(tags::REMOTE_RATE, rec.remote_rate.to_string());
    tags_out.push(tags::ENCODER_DELAY, rec.pre_skip.to_string());
    tags_out.push(TAG_DURATION_MS, samples_to_ms(duration).to_string());
    if !map.cuts().is_empty() {
        tags_out.push(TAG_COMPACTED, "1");
        for &(start, len) in map.cuts() {
            tags_out.push(TAG_CUT, format!("{}+{}", samples_to_ms(start), samples_to_ms(len)));
        }
    }
    for b in &rec.info.bookmarks {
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
        let head = OpusHead::new(OUTPUT_CHANNELS as u8, rec.pre_skip);
        let mut writer = OggOpusWriter::new(BufWriter::new(file), copy_serial(&rec.info.id), &head, &tags_out)?;
        let mut decoded = 0u64;
        for (packet, _) in rec.packets.iter().zip(keep).filter(|(_, k)| **k) {
            decoded += u64::from(writer.push_packet(packet)?);
            if writer.pending_packets() >= PACKETS_PER_PAGE {
                writer.flush()?;
            }
        }
        let granule = decoded.min(u64::from(rec.pre_skip) + duration);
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
    let rec = read_recording(outbox, recording_id)?;
    let spans = outbox.speech_spans(recording_id)?;
    Ok(plan_compaction(&rec, &spans).1)
}

/// Build the upload copy (one logical Ogg Opus stream, optionally silence-compacted) in
/// `<recordings dir>/.staging/<id>-upload.opus`.
pub fn assemble_upload_copy(outbox: &dyn Outbox, recording_id: &str, compaction: bool) -> Result<UploadRequest> {
    let rec = read_recording(outbox, recording_id)?;
    let first = outbox
        .segments(recording_id)?
        .into_iter()
        .next()
        .ok_or_else(|| PipelineError::InvalidState("the recording has no audio".into()))?;
    let (keep, map) = if compaction {
        let spans = outbox.speech_spans(recording_id)?;
        plan_compaction(&rec, &spans)
    } else {
        (vec![true; rec.packets.len()], CompactionMap::default())
    };
    let path = recordings_root(&first.path)?.join(STAGING_DIR).join(staging_file_name(recording_id));
    let written = write_copy(&rec, &keep, &map, &path)?;
    Ok(UploadRequest {
        recording_id: recording_id.to_string(),
        file: path,
        file_size: written.bytes,
        sha256_hex: written.sha256_hex,
        content_type: CONTENT_TYPE.to_string(),
        filename: format!("{}.opus", sanitize_file_stem(&rec.info.title, "recording")),
        duration_ms: samples_to_ms(written.duration_samples),
        resume: UploadResume::default(),
    })
}

/// Decode a recording and hand interleaved stereo blocks of exactly the recorded duration to `sink`.
pub fn decode_recording_with(outbox: &dyn Outbox, recording_id: &str, mut sink: impl FnMut(&[f32]) -> Result<()>) -> Result<u64> {
    let rec = read_recording(outbox, recording_id)?;
    let ch = usize::from(OUTPUT_CHANNELS);
    let mut decoder = LibopusDecoder::new(OUTPUT_CHANNELS)?;
    let mut skip = u64::from(rec.pre_skip);
    let mut left = rec.duration_samples;
    let mut pcm = Vec::with_capacity(5_760 * ch);
    for packet in &rec.packets {
        if left == 0 {
            break;
        }
        pcm.clear();
        let n = decoder.decode(packet, &mut pcm)? as u64;
        let drop = skip.min(n);
        skip -= drop;
        let take = (n - drop).min(left);
        if take > 0 {
            let a = drop as usize * ch;
            sink(&pcm[a..a + take as usize * ch])?;
            left -= take;
        }
    }
    // A repaired recording can end a few milliseconds early (the encoder lookahead was never flushed).
    let silence = vec![0.0f32; 4_800 * ch];
    while left > 0 {
        let n = left.min(4_800);
        sink(&silence[..n as usize * ch])?;
        left -= n;
    }
    Ok(rec.duration_samples)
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
            let rec = read_recording(outbox, recording_id)?;
            let path = unique_path(dir, &stem, "opus");
            write_copy(&rec, &vec![true; rec.packets.len()], &CompactionMap::default(), &path)?;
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
}

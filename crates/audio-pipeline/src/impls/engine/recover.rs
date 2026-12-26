//! Crash recovery (AUDIO-POLICY.md §5, docs/04 §7.3): truncate the torn tail of an open segment at the
//! last CRC-valid page that ends on a packet boundary, mark that page end-of-stream, seal the segment row
//! and mark the recording `interrupted`.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use super::SharedOutbox;
use crate::impls::oggopus::{self, OpusTags, FLAG_EOS};
use crate::impls::segment::tags;
use crate::impls::util::{lock, samples_to_ms, sha256_file, sha256_hex};
use crate::{RecordingInfo, RecordingPatch, RecordingState, Result, SpeechSpan};

/// Text stored as `last_error` of a repaired recording.
pub(crate) const RECOVERED_MESSAGE: &str = "The app stopped unexpectedly; the recording was repaired up to the last saved second.";

/// Result of [`repair_segment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairedSegment {
    /// Recorded samples (48 kHz) in the repaired file.
    pub duration_samples: u64,
    /// File size after the repair.
    pub bytes: u64,
    /// SHA-256 of the repaired file, lowercase hex.
    pub sha256_hex: String,
    /// Bytes cut from the torn tail.
    pub truncated_bytes: u64,
}

/// Repair one segment file in place: keep every complete page, drop the torn tail, put the EOS flag on
/// the last page. A missing file yields an empty result (the row is still sealed).
pub fn repair_segment(path: &Path) -> Result<RepairedSegment> {
    let data = match fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RepairedSegment { duration_samples: 0, bytes: 0, sha256_hex: sha256_hex(b""), truncated_bytes: 0 });
        }
        Err(e) => return Err(e.into()),
    };
    let scan = oggopus::scan(&data);
    let keep = scan.clean_len;
    let mut duration = 0u64;
    let mut patch: Option<(usize, Vec<u8>)> = None;
    if scan.clean_pages >= 2 && scan.packets.len() >= 2 {
        let decoded: u64 = scan.packets[2..].iter().map(|p| u64::from(oggopus::packet_samples(p).unwrap_or(0))).sum();
        let last = &scan.pages[scan.clean_pages - 1];
        if scan.has_eos() {
            // Completely written: the EOS granule trims the encoder padding (granule = duration + lookahead).
            let lookahead = OpusTags::parse(&scan.packets[1])
                .ok()
                .and_then(|t| t.get(tags::ENCODER_DELAY).and_then(|v| v.parse::<u64>().ok()))
                .unwrap_or(0);
            duration = if last.granule < decoded { last.granule.saturating_sub(lookahead) } else { decoded };
        } else {
            duration = decoded;
            let mut page = data[last.offset..last.offset + last.len].to_vec();
            oggopus::patch_page(&mut page, last.flags | FLAG_EOS, last.granule)?;
            patch = Some((last.offset, page));
        }
    }
    let truncated = (data.len() - keep) as u64;
    if truncated > 0 || patch.is_some() {
        let mut file = OpenOptions::new().write(true).open(path)?;
        if truncated > 0 {
            file.set_len(keep as u64)?;
        }
        if let Some((offset, page)) = patch {
            file.seek(SeekFrom::Start(offset as u64))?;
            file.write_all(&page)?;
        }
        file.sync_all()?;
    }
    drop(data);
    let bytes = fs::metadata(path)?.len();
    Ok(RepairedSegment { duration_samples: duration, bytes, sha256_hex: sha256_file(path)?, truncated_bytes: truncated })
}

/// Seal every unsealed segment of a recording; returns the total recorded samples of all segments.
pub(crate) fn seal_open_segments(outbox: &SharedOutbox, recording_id: &str) -> Result<u64> {
    let segments = lock(outbox).segments(recording_id)?;
    let mut total = 0u64;
    for seg in segments {
        if seg.sealed {
            total += seg.duration_samples;
            continue;
        }
        let repaired = repair_segment(&seg.path)?;
        tracing::info!(segment = seg.index, samples = repaired.duration_samples, cut = repaired.truncated_bytes, "segment repaired");
        lock(outbox).seal_segment(recording_id, seg.index, repaired.duration_samples, repaired.bytes, &repaired.sha256_hex)?;
        total += repaired.duration_samples;
    }
    Ok(total)
}

/// Seal the segments of one recording and mark it `interrupted` with `message`. After a crash (`crashed`) the stored
/// map of sound to keep can end before the audio (the analysis stores an open span every 5 s and can lag behind its
/// queue): the unmapped rest is added as one span, so the pause compaction never cuts it (LA2). `speech_ms` counts
/// the stored spans only.
pub(crate) fn finalize_interrupted(
    outbox: &SharedOutbox,
    recording_id: &str,
    message: &str,
    crashed: bool,
) -> Result<Option<RecordingInfo>> {
    let total = seal_open_segments(outbox, recording_id)?;
    let duration_ms = samples_to_ms(total);
    let mut guard = lock(outbox);
    let spans = guard.speech_spans(recording_id)?;
    let speech_ms = (!spans.is_empty()).then(|| spans.iter().map(|s| s.end_ms.saturating_sub(s.start_ms)).sum());
    if crashed {
        if let Some(mapped) = spans.iter().map(|s| s.end_ms).max().filter(|&end| end < duration_ms) {
            guard.add_speech_spans(recording_id, &[SpeechSpan { start_ms: mapped, end_ms: duration_ms }])?;
        }
    }
    guard.update_recording(
        recording_id,
        &RecordingPatch {
            state: Some(RecordingState::Interrupted),
            duration_ms: Some(duration_ms),
            speech_ms,
            last_error: Some(message.to_string()),
            ..Default::default()
        },
    )?;
    guard.get_recording(recording_id)
}

/// Repair every recording a crash left in `recording` / `paused`. A recording whose writer threads still run in this
/// process (an engine closing it once the disk answers, question 32) is no crash: it is skipped, so a segment never has
/// two writers. Its writers stop counting only after they wrote the final state, so the state is read again after the
/// check: a recording closed meanwhile is left alone too.
pub(crate) fn recover_interrupted(outbox: &SharedOutbox) -> Result<Vec<RecordingInfo>> {
    let open = lock(outbox).interrupted_recordings()?;
    let mut repaired = Vec::with_capacity(open.len());
    for rec in open {
        if super::is_writing(&rec.id) {
            tracing::info!(recording = %rec.id, "recording still being written; not repaired");
            continue;
        }
        let still_open = lock(outbox)
            .get_recording(&rec.id)?
            .is_some_and(|info| matches!(info.state, RecordingState::Recording | RecordingState::Paused));
        if !still_open {
            continue;
        }
        match finalize_interrupted(outbox, &rec.id, RECOVERED_MESSAGE, true) {
            Ok(Some(info)) => repaired.push(info),
            Ok(None) => {}
            Err(e) => {
                tracing::error!(recording = %rec.id, error = %e, "could not repair a recording");
                let _ = lock(outbox).update_recording(
                    &rec.id,
                    &RecordingPatch {
                        state: Some(RecordingState::Interrupted),
                        last_error: Some(format!("repair failed: {e}")),
                        ..Default::default()
                    },
                );
            }
        }
    }
    Ok(repaired)
}

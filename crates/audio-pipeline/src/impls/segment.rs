//! One crash-safe Ogg Opus segment file (RFC 7845 / RFC 3533, PROTOCOL.md §4.1, docs/04 §7.2).
//!
//! A segment is a self-contained logical stream: page 1 is `OpusHead` (BOS), page 2 is `OpusTags` with the
//! IronMemo fields, audio starts on page 3. One encoder runs for the whole recording, so the packets continue
//! across segment boundaries; segment 0 carries the encoder lookahead as pre-skip, later segments 3840
//! samples (80 ms) so each one still plays on its own. Pages are handed to the operating system at least once
//! per [`PAGE_FLUSH_INTERVAL`] (every 50 packets of 20 ms, or earlier on a wall-clock timer while paused),
//! so a killed process loses at most about one second of the open segment.
//!
//! Granule positions count decoder output samples from the segment start (pre-skip included). The last page
//! carries the EOS flag; its granule trims the encoder padding of the final frame (RFC 7845 §4.4).

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::time::Instant;

use crate::impls::oggopus::{packet_samples, OggOpusWriter, OpusHead, OpusTags, PRE_SKIP_CONTINUED};
use crate::impls::opus::codec_version;
use crate::impls::util::sha256_file;
use crate::{PipelineError, Result, SegmentMeta, PAGE_FLUSH_INTERVAL, PIPELINE_SAMPLE_RATE};

/// Packets per page: one page per [`PAGE_FLUSH_INTERVAL`] of 20 ms packets.
pub const PACKETS_PER_PAGE: usize = (PAGE_FLUSH_INTERVAL.as_millis() / 20) as usize;
/// `fdatasync` after this many pages (about every 10 s of audio) against power loss; process crashes are
/// already covered by handing every page to the operating system.
const SYNC_EVERY_PAGES: u32 = 10;

/// Tag names written into every segment (PROTOCOL.md §4.1).
pub mod tags {
    /// Owning recording id.
    pub const RECORDING_ID: &str = "IRONMEMO_RECORDING_ID";
    /// 0-based segment index.
    pub const SEGMENT_INDEX: &str = "IRONMEMO_SEGMENT_INDEX";
    /// First sample of the segment in the 48 kHz recording timeline.
    pub const START_SAMPLE: &str = "IRONMEMO_START_SAMPLE";
    /// Microphone rate as delivered by the OS.
    pub const MIC_RATE: &str = "IRONMEMO_MIC_RATE";
    /// Remote-source rate as delivered by the OS.
    pub const REMOTE_RATE: &str = "IRONMEMO_REMOTE_RATE";
    /// Channel layout, always `L:mic,R:remote`.
    pub const CHANNELS: &str = "IRONMEMO_CHANNELS";
    /// Encoder lookahead (pre-skip of the whole recording), needed to join segments.
    pub const ENCODER_DELAY: &str = "IRONMEMO_ENCODER_DELAY";
    /// Value of [`CHANNELS`].
    pub const CHANNEL_LAYOUT: &str = "L:mic,R:remote";
}

/// Vendor string of the comment header: `IronMemo Recorder <version> / unsafe-libopus <codec version>`.
pub fn vendor_string() -> String {
    let codec = codec_version().rsplit(' ').next().unwrap_or("1.3.1");
    format!("IronMemo Recorder {} / unsafe-libopus {}", env!("CARGO_PKG_VERSION"), codec)
}

fn random_serial() -> Result<u32> {
    getrandom::u32().map_err(|e| PipelineError::Storage(format!("random serial unavailable: {e}")))
}

/// Writer of one segment file (see the module documentation).
pub struct SegmentWriter {
    meta: SegmentMeta,
    lookahead: u64,
    header_pre_skip: u16,
    writer: OggOpusWriter<File>,
    duration_samples: u64,
    oldest_pending: Option<Instant>,
    pages_flushed: u64,
    unsynced_pages: u32,
}

impl SegmentWriter {
    /// Create the file at `meta.path` (it must not exist yet) and write both header pages. `encoder_pre_skip`
    /// is the encoder lookahead ([`crate::OpusEncoder::pre_skip`]); `tags` are extra `NAME=value` comments.
    pub fn create(meta: &SegmentMeta, encoder_pre_skip: u16, tags: &[(String, String)]) -> Result<Self> {
        if meta.channels == 0 || meta.channels > 2 {
            return Err(PipelineError::InvalidArgument(format!("segment channel count {} unsupported", meta.channels)));
        }
        if meta.output_sample_rate != PIPELINE_SAMPLE_RATE {
            return Err(PipelineError::InvalidArgument(format!(
                "segment output rate must be {PIPELINE_SAMPLE_RATE}, got {}",
                meta.output_sample_rate
            )));
        }
        let header_pre_skip = if meta.index == 0 { encoder_pre_skip } else { encoder_pre_skip.max(PRE_SKIP_CONTINUED) };
        let head = OpusHead::new(meta.channels as u8, header_pre_skip);
        let mut opus_tags = OpusTags::new(vendor_string());
        opus_tags.push(self::tags::RECORDING_ID, meta.recording_id.clone());
        opus_tags.push(self::tags::SEGMENT_INDEX, meta.index.to_string());
        opus_tags.push(self::tags::START_SAMPLE, meta.start_sample.to_string());
        opus_tags.push(self::tags::MIC_RATE, meta.mic_sample_rate.to_string());
        opus_tags.push(self::tags::REMOTE_RATE, meta.remote_sample_rate.to_string());
        opus_tags.push(self::tags::CHANNELS, self::tags::CHANNEL_LAYOUT);
        opus_tags.push(self::tags::ENCODER_DELAY, encoder_pre_skip.to_string());
        for (name, value) in tags {
            opus_tags.push(name.clone(), value.clone());
        }
        if let Some(parent) = meta.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new().write(true).create_new(true).open(&meta.path)?;
        // D86: the file is ours from here on; a failure before the writer exists must not leave a stub behind
        // (the next attempt at this path would fail on `create_new`). The handle is closed when `new` returns.
        let writer = match random_serial().and_then(|serial| OggOpusWriter::new(file, serial, &head, &opus_tags)) {
            Ok(writer) => writer,
            Err(e) => {
                if let Err(remove) = fs::remove_file(&meta.path) {
                    tracing::warn!(recording = %meta.recording_id, segment = meta.index, error = %remove, "could not remove a half-written segment");
                }
                return Err(e);
            }
        };
        let mut meta = meta.clone();
        meta.duration_samples = 0;
        meta.bytes = 0;
        meta.sha256_hex = None;
        meta.sealed = false;
        Ok(Self {
            meta,
            lookahead: u64::from(encoder_pre_skip),
            header_pre_skip,
            writer,
            duration_samples: 0,
            oldest_pending: None,
            pages_flushed: 0,
            unsynced_pages: 0,
        })
    }

    /// Append one Opus packet that carries `timeline_samples` new recorded samples: 960 for a full 20 ms
    /// frame, fewer for the zero-padded last frame of a recording, 0 for the frames that drain the encoder
    /// lookahead at the end. Flushes a page every [`PACKETS_PER_PAGE`] packets.
    pub fn write_packet(&mut self, packet: &[u8], timeline_samples: u32) -> Result<()> {
        let samples = packet_samples(packet)?;
        if timeline_samples > samples {
            return Err(PipelineError::InvalidArgument(format!(
                "packet of {samples} samples cannot carry {timeline_samples} recorded samples"
            )));
        }
        self.writer.push_packet(packet)?;
        self.duration_samples += u64::from(timeline_samples);
        let now = Instant::now();
        if self.oldest_pending.is_none() {
            self.oldest_pending = Some(now);
        }
        if self.writer.pending_packets() >= PACKETS_PER_PAGE {
            self.flush_page()?;
        } else {
            self.flush_if_due(now)?;
        }
        Ok(())
    }

    /// Write every queued packet as a page and hand it to the operating system.
    pub fn flush_page(&mut self) -> Result<()> {
        if self.writer.pending_packets() == 0 {
            return Ok(());
        }
        self.writer.flush()?;
        self.oldest_pending = None;
        self.pages_flushed += 1;
        self.unsynced_pages += 1;
        if self.unsynced_pages >= SYNC_EVERY_PAGES {
            self.writer.get_mut().sync_data()?;
            self.unsynced_pages = 0;
        }
        Ok(())
    }

    /// Flush if the oldest queued packet has waited [`PAGE_FLUSH_INTERVAL`]; returns whether a page was
    /// written. The engine calls this while no packets arrive (pause, stalled sources).
    pub fn flush_if_due(&mut self, now: Instant) -> Result<bool> {
        match self.oldest_pending {
            Some(since) if now.saturating_duration_since(since) >= PAGE_FLUSH_INTERVAL => {
                self.flush_page()?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Close the stream (EOS page with end trimming), `fsync` the file and return
    /// `(duration_samples, bytes, sha256_hex)` for [`crate::Outbox::seal_segment`].
    pub fn seal(self) -> Result<(u64, u64, String)> {
        let decoded = self.writer.decoded_samples();
        let mut final_granule = decoded.min(self.duration_samples + self.lookahead);
        let pre_skip = u64::from(self.header_pre_skip);
        if decoded >= pre_skip {
            final_granule = final_granule.max(pre_skip);
        }
        let file = self.writer.finish(final_granule)?;
        file.sync_all()?;
        drop(file);
        let bytes = fs::metadata(&self.meta.path)?.len();
        let sha = sha256_file(&self.meta.path)?;
        Ok((self.duration_samples, bytes, sha))
    }

    /// Segment row as registered (duration and size are final only after [`SegmentWriter::seal`]).
    pub fn meta(&self) -> &SegmentMeta {
        &self.meta
    }

    /// File path.
    pub fn path(&self) -> &Path {
        &self.meta.path
    }

    /// Recorded samples written so far.
    pub fn duration_samples(&self) -> u64 {
        self.duration_samples
    }

    /// Decoder output samples of all packets so far.
    pub fn decoded_samples(&self) -> u64 {
        self.writer.decoded_samples()
    }

    /// Decoder output samples already on disk.
    pub fn flushed_samples(&self) -> u64 {
        self.writer.written_samples()
    }

    /// Packets queued for the next page.
    pub fn pending_packets(&self) -> usize {
        self.writer.pending_packets()
    }

    /// Audio pages written so far.
    pub fn pages_flushed(&self) -> u64 {
        self.pages_flushed
    }

    /// Bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.writer.bytes_written()
    }

    /// Pre-skip written into this segment's `OpusHead`.
    pub fn header_pre_skip(&self) -> u16 {
        self.header_pre_skip
    }
}

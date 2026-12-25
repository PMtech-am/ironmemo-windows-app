//! Segment files: valid Ogg Opus (RFC 7845 / RFC 3533) that survives a killed process with at most about one
//! second lost.

mod common;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::Path;
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::repair_segment;
use audio_pipeline::impls::oggopus::{self, OpusHead, OpusTags};
use audio_pipeline::impls::opus::{LibopusDecoder, LibopusEncoder};
use audio_pipeline::impls::segment::{tags, SegmentWriter, PACKETS_PER_PAGE};
use audio_pipeline::impls::util::sha256_file;
use audio_pipeline::{OpusEncoder, SegmentMeta, OPUS_FRAME_SAMPLES};
use common::*;

fn meta(dir: &Path, index: u32) -> SegmentMeta {
    SegmentMeta {
        recording_id: "rec-segment-test".into(),
        index,
        path: dir.join(format!("seg-{index:05}.opus")),
        start_sample: u64::from(index) * 480_000,
        duration_samples: 0,
        mic_sample_rate: 16_000,
        remote_sample_rate: 48_000,
        output_sample_rate: 48_000,
        channels: 2,
        bytes: 0,
        sha256_hex: None,
        sealed: false,
    }
}

/// Frame `f` (20 ms, interleaved stereo): 440 Hz on the left (microphone), 1 kHz on the right (remote).
fn frame(f: usize) -> Vec<f32> {
    (0..OPUS_FRAME_SAMPLES)
        .flat_map(|i| {
            let t = (f * OPUS_FRAME_SAMPLES + i) as f64 / 48_000.0;
            let l = 0.5 * (2.0 * std::f64::consts::PI * 440.0 * t).sin();
            let r = 0.5 * (2.0 * std::f64::consts::PI * 1_000.0 * t).sin();
            [l as f32, r as f32]
        })
        .collect()
}

fn write_frames(writer: &mut SegmentWriter, encoder: &mut LibopusEncoder, frames: std::ops::Range<usize>) {
    let mut packet = Vec::new();
    for f in frames {
        encoder.encode_frame(&frame(f), &mut packet).expect("encode");
        writer.write_packet(&packet, OPUS_FRAME_SAMPLES as u32).expect("write");
    }
}

#[test]
fn segment_writer_produces_decodable_ogg_opus() {
    let dir = temp_dir("segment");
    let m = meta(dir.path(), 0);
    let mut encoder = LibopusEncoder::new(2, 64_000).expect("encoder");
    let pre_skip = encoder.pre_skip();
    let extra = [("TITLE".to_string(), "Weekly sync".to_string())];
    let mut writer = SegmentWriter::create(&m, pre_skip, &extra).expect("create");
    assert_eq!(writer.header_pre_skip(), pre_skip, "the first segment carries the encoder lookahead");
    write_frames(&mut writer, &mut encoder, 0..150);
    // Drain the encoder lookahead with silent frames that add no recorded time (as the engine does at Stop).
    let mut packet = Vec::new();
    while writer.decoded_samples() < writer.duration_samples() + u64::from(pre_skip) {
        encoder.encode_frame(&vec![0.0; OPUS_FRAME_SAMPLES * 2], &mut packet).expect("encode");
        writer.write_packet(&packet, 0).expect("write");
    }
    let (duration, bytes, sha) = writer.seal().expect("seal");
    assert_eq!(duration, 144_000, "3 s of recorded samples");
    assert_eq!(bytes, fs::metadata(&m.path).expect("file").len());
    assert_eq!(sha, sha256_file(&m.path).expect("hash"));

    // An independent reader (the ogg crate, CRC-checked) sees one logical stream with BOS first and EOS last.
    let mut reader = ogg::reading::PacketReader::new(BufReader::new(File::open(&m.path).expect("open")));
    let mut packets = Vec::new();
    while let Some(p) = reader.read_packet().expect("valid pages") {
        packets.push(p);
    }
    let serials: HashSet<u32> = packets.iter().map(|p| p.stream_serial()).collect();
    assert_eq!(serials.len(), 1, "one logical stream");
    assert!(packets[0].first_in_stream(), "OpusHead opens the stream");
    assert!(packets.last().expect("packets").last_in_stream(), "the last page has EOS");

    let head = OpusHead::parse(&packets[0].data).expect("OpusHead");
    assert_eq!((head.channels, head.pre_skip, head.input_sample_rate, head.mapping_family), (2, pre_skip, 48_000, 0));
    let comments = OpusTags::parse(&packets[1].data).expect("OpusTags");
    assert!(comments.vendor.starts_with("IronMemo Recorder"), "vendor {}", comments.vendor);
    assert_eq!(comments.get(tags::RECORDING_ID), Some("rec-segment-test"));
    assert_eq!(comments.get(tags::SEGMENT_INDEX), Some("0"));
    assert_eq!(comments.get(tags::START_SAMPLE), Some("0"));
    assert_eq!(comments.get(tags::MIC_RATE), Some("16000"));
    assert_eq!(comments.get(tags::REMOTE_RATE), Some("48000"));
    assert_eq!(comments.get(tags::CHANNELS), Some(tags::CHANNEL_LAYOUT));
    assert_eq!(comments.get(tags::ENCODER_DELAY), Some(pre_skip.to_string().as_str()));
    assert_eq!(comments.get("TITLE"), Some("Weekly sync"));
    // Header pages have granule 0; the final granule is pre-skip + recorded samples (end trimming).
    assert_eq!((packets[0].absgp_page(), packets[1].absgp_page()), (0, 0));
    assert_eq!(packets.last().expect("packets").absgp_page(), u64::from(pre_skip) + 144_000);

    let mut decoder = LibopusDecoder::new(2).expect("decoder");
    let mut pcm = Vec::new();
    for p in &packets[2..] {
        decoder.decode(&p.data, &mut pcm).expect("decode");
    }
    let start = usize::from(pre_skip) * 2;
    let audio = &pcm[start..start + 144_000 * 2];
    let (l, r) = (channel(audio, 0), channel(audio, 1));
    assert!(tone(window(&l, 0.5, 2.5), 440.0, 48_000.0) > 0.4, "microphone on the left");
    assert!(tone(window(&r, 0.5, 2.5), 1_000.0, 48_000.0) > 0.4, "remote on the right");
    assert!(tone(window(&l, 0.5, 2.5), 1_000.0, 48_000.0) < 0.02, "no remote on the left");
    assert!(tone(window(&r, 0.5, 2.5), 440.0, 48_000.0) < 0.02, "no microphone on the right");
}

#[test]
fn segment_writer_flushes_pages_within_one_second() {
    let dir = temp_dir("segment-flush");
    let m = meta(dir.path(), 1);
    let mut encoder = LibopusEncoder::new(2, 48_000).expect("encoder");
    let mut writer = SegmentWriter::create(&m, encoder.pre_skip(), &[]).expect("create");
    assert_eq!(writer.header_pre_skip(), 3_840, "later segments pre-skip 80 ms so they play on their own");
    let header_bytes = fs::metadata(&m.path).expect("file").len();
    assert!(header_bytes > 0, "both header pages are on disk before any audio");

    // A few packets wait for the page timer: due one second after the oldest of them.
    write_frames(&mut writer, &mut encoder, 0..10);
    assert_eq!(writer.pending_packets(), 10);
    let now = Instant::now();
    assert!(!writer.flush_if_due(now).expect("flush check"), "not due yet");
    assert_eq!(fs::metadata(&m.path).expect("file").len(), header_bytes);
    assert!(writer.flush_if_due(now + Duration::from_millis(1_000)).expect("flush"), "due after one second");
    assert_eq!(writer.pending_packets(), 0);
    let on_disk = oggopus::scan(&fs::read(&m.path).expect("read"));
    assert_eq!(on_disk.packets.len(), 2 + 10, "the waiting packets are readable while the file is still open");
    assert_eq!(on_disk.stop_reason, None);

    // While audio flows, a page is written every PACKETS_PER_PAGE packets (one second) without the timer.
    write_frames(&mut writer, &mut encoder, 10..10 + PACKETS_PER_PAGE);
    assert_eq!(writer.pending_packets(), 0);
    assert_eq!(oggopus::scan(&fs::read(&m.path).expect("read")).packets.len(), 2 + 10 + PACKETS_PER_PAGE);

    // Killed with packets still in memory: only those (< 1 s) are lost; the file repairs and decodes.
    write_frames(&mut writer, &mut encoder, 60..90);
    assert_eq!(writer.pending_packets(), 30);
    drop(writer);
    let repaired = repair_segment(&m.path).expect("repair");
    assert_eq!(repaired.duration_samples, 60 * OPUS_FRAME_SAMPLES as u64, "everything flushed survives");
    let lost_ms = (90 - 60) * 20;
    assert!(lost_ms < 1_000, "lost {lost_ms} ms");
    let after = oggopus::scan(&fs::read(&m.path).expect("read"));
    assert!(after.has_eos(), "the repaired file is closed");
    assert_eq!(after.stop_reason, None);

    // Every audio page of the file covers at most one second of granule progress.
    let mut previous = 0u64;
    for page in after.pages.iter().skip(2) {
        assert!(page.granule - previous <= 48_000, "a page spans {} samples", page.granule - previous);
        previous = page.granule;
    }
    let mut decoder = LibopusDecoder::new(2).expect("decoder");
    let mut pcm = Vec::new();
    for p in &after.packets[2..] {
        decoder.decode(p, &mut pcm).expect("decode");
    }
    assert_eq!(pcm.len(), 60 * OPUS_FRAME_SAMPLES * 2);
}

#[test]
fn a_failed_segment_start_leaves_no_file_behind() {
    // D86: the BOS page is already on disk when the comment header turns out invalid.
    let dir = temp_dir("segment-start-fails");
    let m = meta(dir.path(), 0);
    let bad = [("BAD=NAME".to_string(), "x".to_string())];
    let err = SegmentWriter::create(&m, 312, &bad).err().expect("an invalid comment name fails");
    assert!(err.to_string().contains("invalid comment field name"), "{err}");
    assert!(!m.path.exists(), "the half-written segment file was removed");
    // The path is free again for the next attempt.
    drop(SegmentWriter::create(&m, 312, &[]).expect("create again"));
    assert!(m.path.exists());
}

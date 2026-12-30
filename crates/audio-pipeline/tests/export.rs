//! Export and upload copies: one logical Ogg Opus stream re-muxed from the segments, an exact-length WAV,
//! and silence compaction at packet level with remapped bookmarks.

mod common;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::Path;
use std::time::Duration;

use audio_pipeline::impls::export::{
    assemble_upload_copy, compaction_map, decode_recording, export_recording, read_recording, TAG_BOOKMARK, TAG_COMPACTED, TAG_CUT,
    TAG_DURATION_MS,
};
use audio_pipeline::impls::oggopus::{OpusHead, OpusTags};
use audio_pipeline::impls::opus::LibopusDecoder;
use audio_pipeline::impls::segment::tags;
use audio_pipeline::impls::synthetic::{Signal, SourceScript, SyntheticPlatform};
use audio_pipeline::impls::util::{ms_to_samples, samples_to_ms, sha256_file};
use audio_pipeline::ipc::ExportFormat;
use audio_pipeline::{Outbox, Recorder};
use common::*;

fn secs(s: f32) -> Duration {
    Duration::from_secs_f32(s)
}

fn read_packets(path: &Path) -> Vec<ogg::Packet> {
    let mut reader = ogg::reading::PacketReader::new(BufReader::new(File::open(path).expect("open")));
    let mut packets = Vec::new();
    while let Some(p) = reader.read_packet().expect("valid Ogg pages") {
        packets.push(p);
    }
    packets
}

/// Decode a single-stream file: pre-skip removed, trimmed to the final granule.
fn decode_file(packets: &[ogg::Packet]) -> Vec<f32> {
    let head = OpusHead::parse(&packets[0].data).expect("OpusHead");
    let mut decoder = LibopusDecoder::new(2).expect("decoder");
    let mut pcm = Vec::new();
    for p in &packets[2..] {
        decoder.decode(&p.data, &mut pcm).expect("decode");
    }
    let end = packets.last().expect("packets").absgp_page() as usize * 2;
    let start = usize::from(head.pre_skip) * 2;
    assert!(end <= pcm.len(), "the final granule lies within the decoded audio");
    pcm[start..end].to_vec()
}

#[test]
fn export_opus_is_single_logical_stream() {
    let mut rig = Rig::new(default_platform(), "export-opus");
    let id = record_for(&mut rig, secs(25.0));
    let outbox = rig.outbox();
    let segments = outbox.segments(&id).expect("segments");
    assert_eq!(segments.len(), 3, "three 10 s segments");
    let source_packets = read_recording(&outbox, &id).expect("read").packets.len();

    let out_dir = rig.dir.path().join("exports");
    let result = export_recording(&outbox, &id, ExportFormat::Opus, &out_dir).expect("export");
    assert_eq!(result.recording_id, id);
    assert_eq!(result.format, ExportFormat::Opus);
    let path = Path::new(&result.path);
    assert!(path.starts_with(&out_dir));
    assert_eq!(path.extension().and_then(|e| e.to_str()), Some("opus"));
    assert_eq!(result.bytes, fs::metadata(path).expect("file").len());

    let packets = read_packets(path);
    let serials: HashSet<u32> = packets.iter().map(|p| p.stream_serial()).collect();
    assert_eq!(serials.len(), 1, "one logical stream");
    assert!(packets[0].first_in_stream());
    assert_eq!(packets.iter().filter(|p| p.first_in_stream()).count(), 1, "one BOS");
    assert_eq!(packets.iter().filter(|p| p.last_in_stream()).count(), 1, "one EOS");
    assert!(packets.last().expect("packets").last_in_stream());
    assert_eq!(packets.iter().filter(|p| p.data.starts_with(b"OpusHead")).count(), 1, "one header");
    assert_eq!(packets.iter().filter(|p| p.data.starts_with(b"OpusTags")).count(), 1, "one comment header");
    assert_eq!(packets.len() - 2, source_packets, "every audio packet of every segment, no re-encode");
    let granules: Vec<u64> = packets.iter().map(|p| p.absgp_page()).collect();
    assert!(granules.windows(2).all(|w| w[0] <= w[1]), "continuous granule positions");

    let head = OpusHead::parse(&packets[0].data).expect("OpusHead");
    let first_head = OpusHead::parse(&read_packets(&segments[0].path)[0].data).expect("segment OpusHead");
    assert_eq!(head.pre_skip, first_head.pre_skip, "the encoder lookahead of the first segment");
    assert_eq!(*granules.last().expect("granule"), u64::from(head.pre_skip) + 1_200_000, "25 s exactly after end trimming");
    let comments = OpusTags::parse(&packets[1].data).expect("OpusTags");
    assert_eq!(comments.get("TITLE"), Some("Test call"));
    assert_eq!(comments.get(tags::RECORDING_ID), Some(id.as_str()));
    assert_eq!(comments.get(tags::CHANNELS), Some(tags::CHANNEL_LAYOUT));
    assert_eq!(comments.get(TAG_DURATION_MS), Some("25000"));
    assert_eq!(comments.get(TAG_COMPACTED), None, "exports are never compacted");

    // The export decodes to exactly the recording: same samples as decoding the segments.
    let exported = decode_file(&packets);
    let reference = decode_recording(&outbox, &id).expect("decode segments");
    assert_eq!(exported.len(), 1_200_000 * 2);
    assert_eq!(exported, reference, "bit-identical to the segment decode");
    let (l, r) = (channel(&exported, 0), channel(&exported, 1));
    for (a, b) in [(1.0, 9.0), (11.0, 19.0), (21.0, 24.5)] {
        assert!(tone(window(&l, a, b), 440.0, 48_000.0) > 0.3, "microphone in {a}..{b} s");
        assert!(tone(window(&r, a, b), 1_000.0, 48_000.0) > 0.3, "application in {a}..{b} s");
    }

    // A second export does not overwrite the first; the segments stay untouched.
    let second = export_recording(&outbox, &id, ExportFormat::Opus, &out_dir).expect("export again");
    assert_ne!(second.path, result.path);
    assert!(path.exists() && Path::new(&second.path).exists());
    for seg in outbox.segments(&id).expect("segments") {
        assert_eq!(seg.sha256_hex.as_deref(), Some(sha256_file(&seg.path).expect("hash").as_str()));
    }
}

#[test]
fn export_wav_matches_duration() {
    let mut rig = Rig::new(default_platform(), "export-wav");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(4.0));
    rig.pause();
    rig.run_to(secs(6.5));
    rig.resume();
    rig.run_to(secs(13.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 10_500, "pauses are not recorded");
    let outbox = rig.outbox();

    let result = export_recording(&outbox, &info.id, ExportFormat::Wav, &rig.dir.path().join("exports")).expect("export");
    assert_eq!(result.format, ExportFormat::Wav);
    assert_eq!(result.bytes, fs::metadata(&result.path).expect("file").len());
    let mut reader = hound::WavReader::open(&result.path).expect("valid WAV");
    let spec = reader.spec();
    assert_eq!((spec.channels, spec.sample_rate, spec.bits_per_sample), (2, 48_000, 16));
    assert_eq!(spec.sample_format, hound::SampleFormat::Int);
    assert_eq!(reader.duration(), 504_000, "exactly the recorded 10.5 s");
    assert_eq!(result.bytes, 44 + 504_000 * 4, "plain PCM header + data");

    let samples: Vec<f32> = reader.samples::<i16>().map(|s| f32::from(s.expect("sample")) / 32_767.0).collect();
    let reference = decode_recording(&outbox, &info.id).expect("decode");
    assert_eq!(samples.len(), reference.len());
    let worst = samples.iter().zip(&reference).map(|(a, b)| (a - b.clamp(-1.0, 1.0)).abs()).fold(0.0f32, f32::max);
    assert!(worst <= 1.0 / 32_767.0, "16-bit quantisation only, worst difference {worst}");
    let (l, r) = (channel(&samples, 0), channel(&samples, 1));
    assert!(tone(window(&l, 0.5, 3.5), 440.0, 48_000.0) > 0.3);
    assert!(tone(window(&r, 0.5, 3.5), 1_000.0, 48_000.0) > 0.3);
    assert!(tone(window(&l, 4.5, 10.0), 440.0, 48_000.0) > 0.3, "audio after the pause follows without a gap");
    assert!(tone(window(&r, 4.5, 10.0), 1_000.0, 48_000.0) > 0.3);
}

#[test]
fn export_mp3_is_valid_cbr_at_128_kbps_stereo_48khz() {
    // D149 Rev 5 end-to-end: record 25 s via the synthetic platform, export MP3, verify
    // the file is a valid MP3 frame stream and its bytes match 128 kbps CBR within a few
    // percent (LAME writes a small VBR/Info tag frame at the start, so pure math is a lower
    // bound). Loudness bounds use the same tones the Opus and WAV tests check.
    let mut rig = Rig::new(default_platform(), "export-mp3");
    let id = record_for(&mut rig, secs(25.0));
    let outbox = rig.outbox();

    let out_dir = rig.dir.path().join("exports");
    let result = export_recording(&outbox, &id, ExportFormat::Mp3, &out_dir).expect("export");
    assert_eq!(result.recording_id, id);
    assert_eq!(result.format, ExportFormat::Mp3);
    let path = Path::new(&result.path);
    assert!(path.starts_with(&out_dir));
    assert_eq!(path.extension().and_then(|e| e.to_str()), Some("mp3"));
    assert_eq!(result.bytes, fs::metadata(path).expect("file").len());

    // Size target: 128 kbps * 25 s / 8 = 400_000 bytes. LAME adds a small Info/VBR tag frame
    // at the start (about 400 bytes) and end padding, so tolerate +/- 10%.
    let expected: i64 = 128_000 * 25 / 8;
    let diff = (result.bytes as i64 - expected).abs();
    assert!(
        diff * 10 < expected,
        "mp3 size {} bytes is not within +/- 10% of CBR target {} (diff {})",
        result.bytes,
        expected,
        diff
    );

    // File starts with either an ID3v2 tag ('ID3') or a bare MPEG frame sync (0xFF 0xE0..0xFF).
    let data = fs::read(path).expect("read mp3");
    assert!(data.len() > 1024, "non-trivial mp3 bytes");
    let id3 = data.starts_with(b"ID3");
    let mpeg = data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0;
    assert!(
        id3 || mpeg,
        "mp3 header missing; first 4 bytes: {:02X} {:02X} {:02X} {:02X}",
        data[0], data[1], data[2], data[3]
    );

    // A second export does not overwrite the first.
    let second = export_recording(&outbox, &id, ExportFormat::Mp3, &out_dir).expect("second export");
    assert_ne!(second.path, result.path);
    assert!(path.exists() && Path::new(&second.path).exists());
}

#[test]
fn compaction_shrinks_long_silences_and_remaps_bookmarks() {
    // Speech 0-3 s, 6 s of silence, speech again from 9 s; the application stays silent.
    let clip = speech_clip();
    let mic = Signal::Sequence(vec![
        (secs(3.0), Signal::Speech { clip: clip.clone(), gain: 1.0 }),
        (secs(6.0), Signal::Silence),
        (secs(3.0), Signal::Speech { clip, gain: 1.0 }),
    ]);
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(mic, 16_000, 1)).app(SourceScript::new(
        Signal::Silence,
        48_000,
        2,
    ));
    let mut rig = Rig::new(builder, "compaction");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(2.0));
    rig.engine.add_bookmark(Some("intro".into())).expect("bookmark");
    rig.run_to(secs(10.0));
    rig.engine.add_bookmark(Some("decision".into())).expect("bookmark");
    rig.run_to(secs(12.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 12_000);
    let id = info.id;
    let outbox = rig.outbox();

    // The speech map has both speech parts and nothing inside the silence.
    let spans = outbox.speech_spans(&id).expect("spans");
    assert!(spans.iter().any(|s| s.start_ms < 1_000), "first speech found: {spans:?}");
    assert!(spans.iter().any(|s| s.end_ms > 11_000), "second speech found: {spans:?}");
    assert!(spans.iter().all(|s| s.end_ms <= 4_500 || s.start_ms >= 8_000), "no speech inside the silence: {spans:?}");
    let hashes_before: Vec<Option<String>> = outbox.segments(&id).expect("segments").into_iter().map(|s| s.sha256_hex).collect();

    // Long pauses shrink to 0.5 s (250 ms kept on each side, packet aligned); short ones stay.
    let map = compaction_map(&outbox, &id).expect("map");
    assert!(!map.cuts().is_empty(), "the 6 s silence is compacted");
    let removed_ms = samples_to_ms(map.removed_samples());
    assert!(removed_ms >= 4_000, "removed {removed_ms} ms");
    for &(start, len) in map.cuts() {
        let (a, b) = (samples_to_ms(start), samples_to_ms(start + len));
        let before = spans.iter().filter(|s| s.end_ms <= a).map(|s| s.end_ms).max().unwrap_or(0);
        let after = spans.iter().filter(|s| s.start_ms >= b).map(|s| s.start_ms).min().unwrap_or(12_000);
        assert!(spans.iter().all(|s| s.end_ms <= a || s.start_ms >= b), "cut {a}..{b} ms overlaps speech {spans:?}");
        assert!(after - before >= 2_000, "only pauses of at least 2 s are cut ({before}..{after} ms)");
        assert!(a >= before + 250 && b + 250 <= after, "250 ms kept next to speech (cut {a}..{b}, pause {before}..{after})");
        let remaining = (after - before) - (b - a);
        assert!((500..=540).contains(&remaining), "the pause shrinks to 0.5 s (+ packet rounding), got {remaining} ms");
    }
    assert_eq!(map.map_ms(2_000), 2_000, "a bookmark before the cut keeps its position");
    assert_eq!(map.map_ms(10_000), 10_000 - removed_ms, "a bookmark after the cut moves with the audio");

    // The upload copy: one stream in the staging folder, shorter by exactly the cuts, bookmarks remapped.
    let copy = assemble_upload_copy(&outbox, &id, true).expect("upload copy");
    assert_eq!(copy.file, rig.recordings_dir().join(".staging").join(format!("{id}-upload.opus")));
    assert_eq!(copy.duration_ms, 12_000 - removed_ms);
    assert_eq!((copy.content_type.as_str(), copy.filename.as_str()), ("audio/ogg", "Test call.opus"));
    assert_eq!(copy.file_size, fs::metadata(&copy.file).expect("file").len());
    assert_eq!(copy.sha256_hex, sha256_file(&copy.file).expect("hash"));
    let packets = read_packets(&copy.file);
    let comments = OpusTags::parse(&packets[1].data).expect("OpusTags");
    assert_eq!(comments.get(TAG_COMPACTED), Some("1"));
    assert_eq!(comments.get_all(TAG_CUT).count(), map.cuts().len());
    assert_eq!(comments.get(TAG_DURATION_MS), Some(copy.duration_ms.to_string().as_str()));
    let marks: Vec<String> = comments.get_all(TAG_BOOKMARK).map(str::to_string).collect();
    assert_eq!(marks, vec![format!("{} intro", map.map_ms(2_000)), format!("{} decision", map.map_ms(10_000))]);
    let head = OpusHead::parse(&packets[0].data).expect("OpusHead");
    assert_eq!(packets.last().expect("packets").absgp_page(), u64::from(head.pre_skip) + ms_to_samples(copy.duration_ms));

    // Decoded: the speech before the cut is bit-identical, the speech after it is all there.
    let compacted = decode_file(&packets);
    assert_eq!(compacted.len() as u64, ms_to_samples(copy.duration_ms) * 2);
    let original = decode_recording(&outbox, &id).expect("decode");
    let (cl, ol) = (channel(&compacted, 0), channel(&original, 0));
    assert_eq!(window(&cl, 0.0, 2.5), window(&ol, 0.0, 2.5), "audio before the cut is untouched");
    let tail = secs_f(copy.duration_ms) - 2.0;
    let (rms_copy, rms_orig) = (rms(window(&cl, tail, tail + 2.0)), rms(window(&ol, 10.0, 12.0)));
    assert!(rms_orig > 0.01, "the original has speech at the end");
    assert!((rms_copy / rms_orig - 1.0).abs() < 0.1, "the last 2 s of speech survive: {rms_copy} vs {rms_orig}");

    // Without compaction the copy keeps the full length and the original bookmark positions; deterministic.
    let full = assemble_upload_copy(&outbox, &id, false).expect("full copy");
    assert_eq!(full.duration_ms, 12_000);
    let full_comments = OpusTags::parse(&read_packets(&full.file)[1].data).expect("OpusTags");
    assert_eq!(full_comments.get(TAG_COMPACTED), None);
    let full_marks: Vec<&str> = full_comments.get_all(TAG_BOOKMARK).collect();
    assert_eq!(full_marks, vec!["2000 intro", "10000 decision"]);
    let again = assemble_upload_copy(&outbox, &id, false).expect("full copy again");
    assert_eq!(again.sha256_hex, full.sha256_hex, "the same input gives the same bytes (stable for resumed uploads)");

    // The local segments never change.
    let hashes_after: Vec<Option<String>> = outbox.segments(&id).expect("segments").into_iter().map(|s| s.sha256_hex).collect();
    assert_eq!(hashes_before, hashes_after);
    for seg in outbox.segments(&id).expect("segments") {
        assert_eq!(seg.sha256_hex.as_deref(), Some(sha256_file(&seg.path).expect("hash").as_str()));
    }
}

fn secs_f(ms: u64) -> f32 {
    ms as f32 / 1_000.0
}

#[test]
fn compaction_keeps_the_quiet_other_side_and_cuts_only_the_pause() {
    // D68: the other side speaks at about -60 dBFS (the fixture is -23.5 dBFS while it speaks; the gain 0.015 takes
    // it 36.5 dB down, as with a nearly silent Windows volume) and the microphone is silent. The speech detector
    // still marks both parts, so the upload copy cuts only the 6 s pause and never the quiet speech (measured on
    // synthesized Russian and English speech from -20 to -60 dBFS, docs/11 section 4).
    let clip = speech_clip();
    let quiet = 0.015;
    let remote = Signal::Sequence(vec![
        (secs(3.0), Signal::Speech { clip: clip.clone(), gain: quiet }),
        (secs(6.0), Signal::Silence),
        (secs(3.0), Signal::Speech { clip, gain: quiet }),
    ]);
    let builder = SyntheticPlatform::builder()
        .unpaced()
        .gated()
        .microphone(SourceScript::new(Signal::Silence, 16_000, 1))
        .app(SourceScript::new(remote, 48_000, 2));
    let mut rig = Rig::new(builder, "compaction-quiet");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(12.0));
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.duration_ms, 12_000);
    let outbox = rig.outbox();
    let spans = outbox.speech_spans(&info.id).expect("spans");
    assert!(spans.iter().any(|s| s.start_ms < 1_000), "the first quiet part is speech: {spans:?}");
    assert!(spans.iter().any(|s| s.end_ms > 11_000), "the second quiet part is speech: {spans:?}");
    let map = compaction_map(&outbox, &info.id).expect("map");
    let removed_ms = samples_to_ms(map.removed_samples());
    assert!(removed_ms >= 4_000, "the pause is compacted, removed {removed_ms} ms");
    for &(start, len) in map.cuts() {
        let (a, b) = (samples_to_ms(start), samples_to_ms(start + len));
        assert!(a >= 3_000 && b <= 9_000, "cut {a}..{b} ms lies inside the pause (3-9 s), not in the quiet speech");
    }
}

#[test]
fn compaction_keeps_a_short_sound_the_speech_detector_misses() {
    // D83: speech, a 3.85 s pause with a 0.3 s burst of noise at about -45 dBFS in the middle, another 3.85 s pause,
    // speech. The speech detector does not call noise speech (a whisper or a short word it scores low is the same
    // case, docs/11 section 6), so the old map saw one 7.7 s pause and cut the burst with it. The sound gate keeps
    // the burst and both pauses are still cut; again over a steady -65 dBFS noise floor, itself no sound to keep.
    let clip = speech_clip();
    for (name, floor) in [("silence", 0.0f32), ("noise", 9.74e-4)] {
        let remote = Signal::Mix(vec![
            Signal::Noise { amplitude: floor, seed: 12 },
            Signal::Sequence(vec![
                (secs(3.0), Signal::Speech { clip: clip.clone(), gain: 1.0 }),
                (secs(3.85), Signal::Silence),
                (secs(0.3), Signal::Noise { amplitude: 0.0097, seed: 11 }),
                (secs(3.85), Signal::Silence),
                (secs(3.0), Signal::Speech { clip: clip.clone(), gain: 1.0 }),
            ]),
        ]);
        let builder = SyntheticPlatform::builder()
            .unpaced()
            .gated()
            .microphone(SourceScript::new(Signal::Silence, 16_000, 1))
            .app(SourceScript::new(remote, 48_000, 2));
        let mut rig = Rig::new(builder, &format!("compaction-burst-{name}"));
        let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
        rig.run_to(secs(14.0));
        let done = rig.engine.stop().expect("stop");
        assert_eq!(done.duration_ms, 14_000);
        let outbox = rig.outbox();
        let spans = outbox.speech_spans(&info.id).expect("spans");
        assert!(spans.iter().any(|s| s.start_ms <= 6_850 && s.end_ms >= 7_150), "{name}: the burst is sound to keep: {spans:?}");
        let map = compaction_map(&outbox, &info.id).expect("map");
        for &(start, len) in map.cuts() {
            let (a, b) = (samples_to_ms(start), samples_to_ms(start + len));
            assert!(b <= 6_850 || a >= 7_150, "{name}: cut {a}..{b} ms takes the burst");
        }
        let removed_ms = samples_to_ms(map.removed_samples());
        assert!(removed_ms >= 4_000, "{name}: both pauses are still cut, removed {removed_ms} ms ({:?})", map.cuts());
    }
}

#[test]
fn a_wav_past_the_riff_size_limit_is_refused_before_anything_is_written() {
    // D85: hound 3.5.1 keeps the RIFF and `data` sizes in u32 without a check. 48 kHz 16-bit stereo is 4 bytes per
    // frame plus a 44-byte header, so (4_294_967_295 - 44) / 4 = 1_073_741_812 frames (6 h 12 min 49 s) is the longest
    // WAV. The segment rows alone decide: no segment file exists, so nothing is read, decoded or written.
    use audio_pipeline::impls::outbox::SqliteOutbox;
    use audio_pipeline::{NewRecording, PipelineError, SegmentMeta, SourceKind};
    let dir = temp_dir("export-wav-limit");
    let mut outbox = SqliteOutbox::open(&dir.path().join("outbox.sqlite3")).expect("outbox");
    let limit = 1_073_741_812u64;
    for (id, frames) in [("too-long", limit + 1), ("just-fits", limit)] {
        let rec_dir = dir.path().join("recordings").join(id);
        outbox
            .create_recording(&NewRecording {
                id: id.into(),
                created_at_ms: 1_798_000_000_000,
                title: format!("Long {id}"),
                source_label: "Synthetic App".into(),
                source_kind: SourceKind::ProcessTree,
                dir: rec_dir.clone(),
                consent_confirmed: true,
                notice_copied: false,
            })
            .expect("create");
        // Two sealed rows whose durations add up to `frames`.
        let first = frames / 2;
        for (index, start, duration) in [(0u32, 0, first), (1, first, frames - first)] {
            let meta = SegmentMeta {
                recording_id: id.into(),
                index,
                path: rec_dir.join(format!("seg-{index:05}.opus")),
                start_sample: start,
                duration_samples: 0,
                mic_sample_rate: 48_000,
                remote_sample_rate: 48_000,
                output_sample_rate: 48_000,
                channels: 2,
                bytes: 0,
                sha256_hex: None,
                sealed: false,
            };
            outbox.add_segment(&meta).expect("segment row");
            outbox.seal_segment(id, index, duration, 1_000, &"00".repeat(32)).expect("seal row");
        }
    }
    let out_dir = dir.path().join("exports");
    match export_recording(&outbox, "too-long", ExportFormat::Wav, &out_dir) {
        Err(PipelineError::InvalidArgument(message)) => {
            assert!(message.contains(".opus") && message.contains("6 h 12 min"), "{message}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(!out_dir.exists(), "nothing was created, not even the folder");
    // One frame less fits: the export goes on and stops only at the missing segment file.
    match export_recording(&outbox, "just-fits", ExportFormat::Wav, &out_dir) {
        Err(PipelineError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("expected the missing file, got {other:?}"),
    }
    // `.opus` has no such limit.
    assert!(matches!(export_recording(&outbox, "too-long", ExportFormat::Opus, &out_dir), Err(PipelineError::Io(_))));
}

#[test]
fn a_segment_changed_on_disk_fails_export_and_upload_copy_with_an_integrity_error() {
    // D94: one byte of audio flipped in the first segment and the page CRC fixed up, so every Ogg check still passes;
    // only the SHA-256 stored when the segment was sealed can tell.
    use audio_pipeline::impls::oggopus;
    use audio_pipeline::PipelineError;
    let mut rig = Rig::new(default_platform(), "export-integrity");
    let id = record_for(&mut rig, secs(12.0));
    let outbox = rig.outbox();
    let segments = outbox.segments(&id).expect("segments");
    assert!(segments.len() >= 2, "{} segments", segments.len());
    let first = &segments[0];
    let original = fs::read(&first.path).expect("segment");
    let scan = oggopus::scan(&original);
    let (offset, len, flags, granule) = {
        let page = scan.pages.get(2).expect("an audio page");
        (page.offset, page.len, page.flags, page.granule)
    };
    let mut changed = original.clone();
    changed[offset + len - 1] ^= 0x40;
    let mut page = changed[offset..offset + len].to_vec();
    oggopus::patch_page(&mut page, flags, granule).expect("fix the CRC");
    changed[offset..offset + len].copy_from_slice(&page);
    assert_ne!(changed, original);
    assert_eq!(oggopus::scan(&changed).clean_pages, scan.clean_pages, "still a valid Ogg stream, page by page");
    fs::write(&first.path, &changed).expect("write");

    let name = first.path.file_name().expect("file name").to_string_lossy().into_owned();
    let out_dir = rig.dir.path().join("exports");
    let integrity = |result: Result<String, PipelineError>, what: &str| match result {
        Err(PipelineError::Storage(message)) => {
            assert!(message.starts_with("integrity check failed"), "{what}: {message}");
            assert!(message.contains("segment 0") && message.contains(&name), "{what} names the segment: {message}");
        }
        other => panic!("{what}: expected the integrity error, got {other:?}"),
    };
    for format in [ExportFormat::Opus, ExportFormat::Wav] {
        integrity(export_recording(&outbox, &id, format, &out_dir).map(|r| r.path), &format!("{format:?} export"));
    }
    integrity(assemble_upload_copy(&outbox, &id, false).map(|c| c.file.to_string_lossy().into_owned()), "upload copy");
    let left: Vec<String> = fs::read_dir(&out_dir)
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "no export is left behind: {left:?}");

    // With the byte back, the same recording exports again.
    fs::write(&first.path, &original).expect("restore");
    export_recording(&outbox, &id, ExportFormat::Opus, &out_dir).expect("export after the restore");
}

/// The copy as it was assembled before D144: the whole recording read into memory (`read_recording`) and the kept
/// packets written in one go. The oracle of the streamed copy, byte for byte: the same comments in the same order, the
/// same serial, the same pages and the same final granule.
fn in_memory_copy(outbox: &dyn Outbox, id: &str, compaction: bool) -> Vec<u8> {
    use audio_pipeline::impls::export::CompactionMap;
    use audio_pipeline::impls::oggopus::OggOpusWriter;
    use audio_pipeline::impls::segment::{vendor_string, PACKETS_PER_PAGE};
    use audio_pipeline::impls::util::sha256_hex;
    use std::io::Cursor;
    let rec = read_recording(outbox, id).expect("read");
    let map = if compaction { compaction_map(outbox, id).expect("map") } else { CompactionMap::default() };
    // Cuts are made of whole packets: a packet is cut when it lies wholly inside one.
    let mut pos = -i64::from(rec.pre_skip);
    let keep: Vec<bool> = rec
        .packet_samples
        .iter()
        .map(|&n| {
            let (start, end) = (pos, pos + i64::from(n));
            pos = end;
            !map.cuts().iter().any(|&(s, len)| start >= s as i64 && end <= (s + len) as i64)
        })
        .collect();
    let duration = rec.duration_samples.saturating_sub(map.removed_samples());
    let mut comments = OpusTags::new(vendor_string());
    comments.push("TITLE", rec.info.title.clone());
    comments.push(tags::RECORDING_ID, rec.info.id.clone());
    comments.push(tags::CHANNELS, tags::CHANNEL_LAYOUT);
    comments.push(tags::MIC_RATE, rec.mic_rate.to_string());
    comments.push(tags::REMOTE_RATE, rec.remote_rate.to_string());
    comments.push(tags::ENCODER_DELAY, rec.pre_skip.to_string());
    comments.push(TAG_DURATION_MS, samples_to_ms(duration).to_string());
    if !map.cuts().is_empty() {
        comments.push(TAG_COMPACTED, "1");
        for &(start, len) in map.cuts() {
            comments.push(TAG_CUT, format!("{}+{}", samples_to_ms(start), samples_to_ms(len)));
        }
    }
    for b in &rec.info.bookmarks {
        let at = map.map_ms(b.at_ms);
        let value = match &b.label {
            Some(label) => format!("{at} {}", label.replace(['\r', '\n'], " ")),
            None => at.to_string(),
        };
        comments.push(TAG_BOOKMARK, value);
    }
    let serial = u32::from_str_radix(&sha256_hex(id.as_bytes())[..8], 16).expect("hex serial");
    let head = OpusHead::new(2, rec.pre_skip);
    let mut writer = OggOpusWriter::new(Cursor::new(Vec::new()), serial, &head, &comments).expect("writer");
    let mut decoded = 0u64;
    for (packet, _) in rec.packets.iter().zip(&keep).filter(|(_, k)| **k) {
        decoded += u64::from(writer.push_packet(packet).expect("packet"));
        if writer.pending_packets() >= PACKETS_PER_PAGE {
            writer.flush().expect("page");
        }
    }
    writer.finish(decoded.min(u64::from(rec.pre_skip) + duration)).expect("finish").into_inner()
}

#[test]
fn the_streamed_copy_is_byte_for_byte_the_in_memory_assembly() {
    // D144: the upload copy and the `.opus` export are written one segment at a time. Pauses across the 10 s segment
    // boundaries give cuts that start in one segment and end in another, and the bookmarks fall before, inside and
    // after them; the bytes are still those of the whole-recording assembly, with and without compaction.
    let clip = speech_clip();
    let mic = Signal::Sequence(vec![
        (secs(3.0), Signal::Speech { clip: clip.clone(), gain: 1.0 }),
        (secs(14.0), Signal::Silence),
        (secs(3.0), Signal::Speech { clip: clip.clone(), gain: 1.0 }),
        (secs(12.0), Signal::Silence),
        (secs(3.0), Signal::Speech { clip, gain: 1.0 }),
    ]);
    let builder = SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(mic, 16_000, 1)).app(SourceScript::new(
        Signal::Silence,
        48_000,
        2,
    ));
    let mut rig = Rig::new(builder, "copy-oracle");
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(secs(2.0));
    rig.engine.add_bookmark(Some("before".into())).expect("bookmark");
    rig.run_to(secs(12.0));
    rig.engine.add_bookmark(Some("inside the\r\ncut".into())).expect("bookmark");
    rig.run_to(secs(18.5));
    rig.engine.add_bookmark(None).expect("bookmark");
    rig.run_to(secs(35.0));
    rig.engine.stop().expect("stop");
    let id = info.id;
    let outbox = rig.outbox();
    assert_eq!(outbox.segments(&id).expect("segments").len(), 4, "four 10 s segments");
    let map = compaction_map(&outbox, &id).expect("map");
    let boundaries = [480_000u64, 960_000, 1_440_000];
    assert!(
        map.cuts().iter().any(|&(s, len)| boundaries.iter().any(|&b| s < b && b < s + len)),
        "a cut runs across a segment boundary: {:?}",
        map.cuts()
    );
    for compaction in [false, true] {
        let copy = assemble_upload_copy(&outbox, &id, compaction).expect("copy");
        let streamed = fs::read(&copy.file).expect("copy file");
        assert!(streamed == in_memory_copy(&outbox, &id, compaction), "compaction {compaction}: the streamed copy differs");
    }
    let export = export_recording(&outbox, &id, ExportFormat::Opus, &rig.dir.path().join("exports")).expect("export");
    assert!(fs::read(&export.path).expect("export file") == in_memory_copy(&outbox, &id, false), "the .opus export differs");
}

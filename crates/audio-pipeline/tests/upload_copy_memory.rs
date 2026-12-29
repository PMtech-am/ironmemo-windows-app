//! Peak heap of the upload copy, the `.opus` export, the compaction map and the decode does not grow with the length
//! of the recording (D144, founder answer 31): they read one segment at a time, where the code before D144 held every
//! packet of the recording in memory at once. `read_recording`, which still does, is the positive control: the same
//! measurement must see it grow.
//!
//! Its own test binary with a single test, so the counting allocator below sees this test alone. SQLite allocates
//! through its own C allocator, which is not counted; its page cache does not depend on the length of the recording.
//! The `.wav` export is its decode (measured here) plus hound's buffered writer.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use audio_pipeline::impls::export::{assemble_upload_copy, compaction_map, decode_recording_with, export_recording, read_recording};
use audio_pipeline::impls::opus::LibopusEncoder;
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::segment::SegmentWriter;
use audio_pipeline::ipc::{Bookmark, ExportFormat};
use audio_pipeline::{NewRecording, OpusEncoder, Outbox, SegmentMeta, SourceKind, SpeechSpan, OPUS_BITRATE_DEFAULT};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(n: usize) {
    let live = LIVE.fetch_add(n, SeqCst) + n;
    PEAK.fetch_max(live, SeqCst);
}

// SAFETY: every call goes to the system allocator unchanged; the counters only add up the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc(layout);
        if !p.is_null() {
            grow(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(layout);
        if !p.is_null() {
            grow(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size(), SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = System.realloc(ptr, layout, new_size);
        if !p.is_null() {
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, SeqCst);
            }
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Bytes live at the highest point of `f`, above what was live when it started.
fn peak_of<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    let out = f();
    (out, PEAK.load(SeqCst).saturating_sub(base))
}

/// 20 ms packets in a segment of the app's default length (`SEGMENT_SECONDS_DEFAULT`, 30 s).
const SEGMENT_PACKETS: u32 = 1_500;
/// Most the peak of a streamed operation may grow from the short to the long recording: segment rows, digests, cuts
/// and bookmarks grow with the length, by about 1 KiB a minute here.
const GROWTH_LIMIT: usize = 256 * 1024;
/// Least the whole-recording read must grow for the measurement to count (about 9 MB expected for 18 minutes).
const CONTROL_MIN: usize = 4 * 1024 * 1024;

/// One second of encoded stereo (440 Hz left, 1 kHz right) at the default bitrate: 50 real Opus packets, repeated.
fn packet_pool() -> (Vec<Vec<u8>>, u16) {
    let mut enc = LibopusEncoder::new(2, OPUS_BITRATE_DEFAULT).expect("encoder");
    let mut pool = Vec::new();
    for i in 0..50u32 {
        let pcm: Vec<f32> = (0..960u32)
            .flat_map(|n| {
                let t = (i * 960 + n) as f32 / 48_000.0;
                [0.3 * (std::f32::consts::TAU * 440.0 * t).sin(), 0.3 * (std::f32::consts::TAU * 1_000.0 * t).sin()]
            })
            .collect();
        let mut packet = Vec::new();
        enc.encode_frame(&pcm, &mut packet).expect("encode");
        pool.push(packet);
    }
    (pool, enc.pre_skip())
}

/// A sealed recording of `minutes` in 30 s segments, with one second of speech every 20 s (the compacted copy cuts
/// 18.5 s of every 20) and a bookmark every minute.
fn fabricate(outbox: &mut SqliteOutbox, root: &Path, id: &str, minutes: u32, pool: &[Vec<u8>], pre_skip: u16) {
    let rec_dir = root.join("recordings").join(id);
    outbox
        .create_recording(&NewRecording {
            id: id.into(),
            created_at_ms: 1_798_000_000_000,
            title: format!("Long call {minutes} min"),
            source_label: "Synthetic App".into(),
            source_kind: SourceKind::ProcessTree,
            dir: rec_dir.clone(),
            consent_confirmed: true,
            notice_copied: false,
        })
        .expect("recording");
    for index in 0..minutes * 2 {
        let meta = SegmentMeta {
            recording_id: id.into(),
            index,
            path: rec_dir.join(format!("seg-{index:05}.opus")),
            start_sample: u64::from(index) * u64::from(SEGMENT_PACKETS) * 960,
            duration_samples: 0,
            mic_sample_rate: 48_000,
            remote_sample_rate: 48_000,
            output_sample_rate: 48_000,
            channels: 2,
            bytes: 0,
            sha256_hex: None,
            sealed: false,
        };
        let mut writer = SegmentWriter::create(&meta, pre_skip, &[]).expect("segment");
        outbox.add_segment(&meta).expect("segment row");
        for k in 0..SEGMENT_PACKETS as usize {
            writer.write_packet(&pool[k % pool.len()], 960).expect("packet");
        }
        let (duration, bytes, sha) = writer.seal().expect("seal");
        outbox.seal_segment(id, index, duration, bytes, &sha).expect("seal row");
    }
    let spans: Vec<SpeechSpan> =
        (0..u64::from(minutes) * 3).map(|k| SpeechSpan { start_ms: k * 20_000, end_ms: k * 20_000 + 1_000 }).collect();
    outbox.add_speech_spans(id, &spans).expect("speech map");
    for m in 0..u64::from(minutes) {
        let bookmark = Bookmark { at_ms: m * 60_000 + 30_000, label: Some(format!("minute {m}")), created_at_ms: 1_798_000_000_000 };
        outbox.add_bookmark(id, &bookmark).expect("bookmark");
    }
}

/// Peak heap of each operation on one recording, in bytes.
struct Peaks {
    copy: usize,
    compacted: usize,
    export: usize,
    map: usize,
    decode: usize,
    read_all: usize,
}

fn measure(outbox: &SqliteOutbox, root: &Path, id: &str, minutes: u32) -> Peaks {
    let (copy, copy_peak) = peak_of(|| assemble_upload_copy(outbox, id, false).expect("copy"));
    assert_eq!(copy.duration_ms, u64::from(minutes) * 60_000, "{id}: the full copy");
    let (compacted, compacted_peak) = peak_of(|| assemble_upload_copy(outbox, id, true).expect("compacted copy"));
    assert!(compacted.duration_ms * 5 < copy.duration_ms, "{id}: compacted to {} of {} ms", compacted.duration_ms, copy.duration_ms);
    let exports = root.join("exports");
    let (export, export_peak) = peak_of(|| export_recording(outbox, id, ExportFormat::Opus, &exports).expect("export"));
    assert_eq!(export.bytes, copy.file_size, "{id}: the export is the full copy");
    let (map, map_peak) = peak_of(|| compaction_map(outbox, id).expect("map"));
    assert_eq!(map.cuts().len(), minutes as usize * 3, "{id}: one cut per pause");
    let mut frames = 0u64;
    let (_, decode_peak) = peak_of(|| {
        decode_recording_with(outbox, id, |block| {
            frames += block.len() as u64 / 2;
            Ok(())
        })
        .expect("decode")
    });
    assert_eq!(frames, u64::from(minutes) * 60 * 48_000, "{id}: every frame decoded");
    let (packets, read_peak) = peak_of(|| read_recording(outbox, id).expect("read").packets.len());
    assert_eq!(packets, (minutes * 2 * SEGMENT_PACKETS) as usize, "{id}: every packet read");
    Peaks { copy: copy_peak, compacted: compacted_peak, export: export_peak, map: map_peak, decode: decode_peak, read_all: read_peak }
}

#[test]
fn peak_heap_of_copies_exports_and_decode_does_not_grow_with_the_recording() {
    let dir = tempfile::Builder::new().prefix("upload-copy-memory").tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir");
    let mut outbox = SqliteOutbox::open(&dir.path().join("outbox.sqlite3")).expect("outbox");
    let (pool, pre_skip) = packet_pool();
    let (short_min, long_min) = (6u32, 24u32);
    fabricate(&mut outbox, dir.path(), "short", short_min, &pool, pre_skip);
    fabricate(&mut outbox, dir.path(), "long", long_min, &pool, pre_skip);
    let short = measure(&outbox, dir.path(), "short", short_min);
    let long = measure(&outbox, dir.path(), "long", long_min);

    let rows = [
        ("upload copy", short.copy, long.copy),
        ("compacted upload copy", short.compacted, long.compacted),
        (".opus export", short.export, long.export),
        ("compaction map", short.map, long.map),
        ("decode (.wav export)", short.decode, long.decode),
        ("read_recording (control)", short.read_all, long.read_all),
    ];
    println!("peak heap in bytes: operation | {short_min} min | {long_min} min | growth");
    for (what, s, l) in rows {
        println!("{what} | {s} | {l} | {}", l as i64 - s as i64);
    }
    let read_growth = long.read_all.saturating_sub(short.read_all);
    assert!(read_growth >= CONTROL_MIN, "the measurement must see whole-recording memory: read_recording grew by only {read_growth} bytes");
    for (what, s, l) in &rows[..5] {
        let growth = l.saturating_sub(*s);
        assert!(
            growth <= GROWTH_LIMIT,
            "{what}: peak heap grew by {growth} bytes from {short_min} to {long_min} minutes (limit {GROWTH_LIMIT}; the whole-recording read grew by {read_growth})"
        );
    }
    println!("PEAK HEAP FLAT: 5 operations within {GROWTH_LIMIT} bytes of growth, control grew by {read_growth} bytes");
}

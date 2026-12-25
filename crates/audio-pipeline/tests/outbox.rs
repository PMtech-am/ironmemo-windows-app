//! The SQLite journal: everything survives a reopen (as after a crash), and the upload queue keeps its
//! retry and resume state.

mod common;

use std::fs;
use std::path::Path;

use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::{
    Bookmark, CompletedPart, NewRecording, Outbox, PipelineError, RecordingPatch, RecordingState, SegmentMeta, SourceKind, SpeechSpan,
    UploadResume,
};
use common::temp_dir;

fn new_recording(root: &Path, id: &str, created_at_ms: i64) -> NewRecording {
    NewRecording {
        id: id.to_string(),
        created_at_ms,
        title: format!("Call {id}"),
        source_label: "Zoom".to_string(),
        source_kind: SourceKind::ProcessTree,
        dir: root.join(id),
        consent_confirmed: true,
        notice_copied: false,
    }
}

fn segment(root: &Path, id: &str, index: u32) -> SegmentMeta {
    SegmentMeta {
        recording_id: id.to_string(),
        index,
        path: root.join(id).join(format!("seg-{index:05}.opus")),
        start_sample: u64::from(index) * 1_440_000,
        duration_samples: 0,
        mic_sample_rate: 16_000,
        remote_sample_rate: 44_100,
        output_sample_rate: 48_000,
        channels: 2,
        bytes: 0,
        sha256_hex: None,
        sealed: false,
    }
}

#[test]
fn outbox_persists_across_reopen() {
    let dir = temp_dir("outbox");
    let db = dir.path().join("journal").join("outbox.sqlite3");
    let root = dir.path().join("recordings");
    {
        let mut o = SqliteOutbox::open(&db).expect("open creates the folder and the schema");
        o.create_recording(&new_recording(&root, "a", 1_000)).expect("create a");
        o.create_recording(&new_recording(&root, "b", 2_000)).expect("create b");
        for index in 0..2 {
            let seg = segment(&root, "a", index);
            fs::create_dir_all(seg.path.parent().expect("parent")).expect("dir");
            fs::write(&seg.path, b"OggS segment bytes").expect("segment file");
            o.add_segment(&seg).expect("add segment");
        }
        o.seal_segment("a", 0, 1_440_000, 18, "aa").expect("seal 0");
        o.add_bookmark("a", &Bookmark { at_ms: 1_500, label: Some("decision".into()), created_at_ms: 1_234 }).expect("bookmark");
        o.add_bookmark("a", &Bookmark { at_ms: 700, label: None, created_at_ms: 1_235 }).expect("bookmark");
        o.add_speech_spans("a", &[SpeechSpan { start_ms: 0, end_ms: 900 }, SpeechSpan { start_ms: 3_000, end_ms: 4_500 }]).expect("spans");
        o.update_recording(
            "a",
            &RecordingPatch {
                state: Some(RecordingState::Paused),
                duration_ms: Some(31_000),
                notice_copied: Some(true),
                last_error: Some("temporary".into()),
                ..RecordingPatch::default()
            },
        )
        .expect("update");
        // The connection is dropped here without any shutdown step, like a killed process.
    }

    let mut o = SqliteOutbox::open(&db).expect("reopen");
    let list = o.list_recordings().expect("list");
    assert_eq!(list.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["b", "a"], "newest first");
    let a = o.get_recording("a").expect("get").expect("a exists");
    assert_eq!(a.title, "Call a");
    assert_eq!(a.source_kind, SourceKind::ProcessTree);
    assert_eq!(a.state, RecordingState::Paused);
    assert_eq!(a.duration_ms, 31_000);
    assert!(a.consent_confirmed && a.notice_copied);
    assert_eq!(a.last_error.as_deref(), Some("temporary"));
    assert_eq!(a.segment_count, 2);
    assert_eq!(a.bytes, 18, "bytes of the sealed segments");
    assert_eq!(a.bookmarks.iter().map(|b| b.at_ms).collect::<Vec<_>>(), vec![700, 1_500], "bookmarks in timeline order");
    assert_eq!(a.bookmarks[1].label.as_deref(), Some("decision"));
    let segs = o.segments("a").expect("segments");
    assert_eq!(segs.len(), 2);
    assert!(segs[0].sealed && !segs[1].sealed);
    assert_eq!((segs[0].duration_samples, segs[0].sha256_hex.as_deref()), (1_440_000, Some("aa")));
    assert_eq!((segs[1].mic_sample_rate, segs[1].remote_sample_rate, segs[1].output_sample_rate), (16_000, 44_100, 48_000));
    assert_eq!(
        o.speech_spans("a").expect("spans"),
        vec![SpeechSpan { start_ms: 0, end_ms: 900 }, SpeechSpan { start_ms: 3_000, end_ms: 4_500 }]
    );
    let interrupted = o.interrupted_recordings().expect("interrupted");
    assert_eq!(
        interrupted.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b"],
        "recording/paused rows are found for recovery"
    );

    // Clearing the error and finishing.
    o.update_recording(
        "a",
        &RecordingPatch { state: Some(RecordingState::SavedLocal), last_error: Some(String::new()), ..RecordingPatch::default() },
    )
    .expect("update");
    let a = o.get_recording("a").expect("get").expect("a");
    assert_eq!((a.state, a.last_error), (RecordingState::SavedLocal, None));
    assert!(matches!(o.update_recording("missing", &RecordingPatch::default()), Err(PipelineError::NotFound(_))));

    // Deleting removes the rows and the segment files (and the folder once it is empty).
    let seg_path = segs[0].path.clone();
    o.delete_recording("a").expect("delete");
    assert!(o.get_recording("a").expect("get").is_none());
    assert!(o.segments("a").expect("segments").is_empty());
    assert!(o.speech_spans("a").expect("spans").is_empty());
    assert!(!seg_path.exists(), "segment files are removed");
    assert!(!root.join("a").exists(), "the empty recording folder is removed");
    assert!(matches!(o.delete_recording("a"), Err(PipelineError::NotFound(_))));
    drop(o);
    let o = SqliteOutbox::open(&db).expect("reopen");
    assert_eq!(o.list_recordings().expect("list").len(), 1);
}

#[test]
fn outbox_upload_queue_round_trip() {
    let dir = temp_dir("outbox-queue");
    let db = dir.path().join("outbox.sqlite3");
    let root = dir.path().join("recordings");
    let mut o = SqliteOutbox::open(&db).expect("open");
    o.create_recording(&new_recording(&root, "r1", 1_000)).expect("create");
    o.create_recording(&new_recording(&root, "r2", 2_000)).expect("create");
    assert!(o.next_upload(i64::MAX).expect("next").is_none(), "empty queue");
    assert!(matches!(o.enqueue_upload("missing", "ironmemo"), Err(PipelineError::NotFound(_))));

    o.enqueue_upload("r1", "ironmemo").expect("enqueue");
    assert_eq!(o.get_recording("r1").expect("get").expect("r1").state, RecordingState::Queued);
    let mut job = o.next_upload(0).expect("next").expect("due at once");
    assert_eq!((job.recording_id.as_str(), job.backend.as_str(), job.attempts, job.not_before_ms), ("r1", "ironmemo", 0, 0));
    assert_eq!(job.resume, UploadResume::default());
    assert_eq!(job.last_error, None);

    // A failed attempt: backoff, resume state and the reason are stored.
    job.attempts = 2;
    job.not_before_ms = 50_000;
    job.last_error = Some("The server is busy (HTTP 503).".into());
    job.resume = UploadResume {
        remote_recording_id: Some("srv-42".into()),
        upload_id: Some("up-7".into()),
        completed_parts: vec![
            CompletedPart { part_number: 1, etag: "\"e1\"".into(), sha256_hex: "11".repeat(32) },
            CompletedPart { part_number: 2, etag: "\"e2\"".into(), sha256_hex: "22".repeat(32) },
        ],
    };
    o.update_upload(&job).expect("update job");
    assert!(o.next_upload(49_999).expect("next").is_none(), "not due before not_before_ms");
    assert_eq!(o.next_upload(50_000).expect("next").as_ref(), Some(&job));

    // The order is by due time, then by queue time.
    o.enqueue_upload("r2", "local-export").expect("enqueue r2");
    assert_eq!(o.next_upload(i64::MAX).expect("next").expect("job").recording_id, "r2", "r2 is due now, r1 later");
    drop(o);

    let mut o = SqliteOutbox::open(&db).expect("reopen");
    assert_eq!(o.next_upload(50_000).expect("next").expect("job").recording_id, "r2");
    o.remove_upload("r2").expect("remove");
    assert_eq!(o.next_upload(50_000).expect("next").as_ref(), Some(&job), "the job survives a reopen unchanged");

    // Re-queueing for the same backend keeps the resume state and makes it due at once.
    o.enqueue_upload("r1", "ironmemo").expect("requeue");
    let again = o.next_upload(0).expect("next").expect("due");
    assert_eq!((again.attempts, again.not_before_ms, again.last_error.as_deref()), (0, 0, None));
    assert_eq!(again.resume, job.resume);
    // Another backend starts from scratch.
    o.enqueue_upload("r1", "local-export").expect("switch backend");
    let switched = o.next_upload(0).expect("next").expect("due");
    assert_eq!(switched.backend, "local-export");
    assert_eq!(switched.resume, UploadResume::default());

    o.remove_upload("r1").expect("remove");
    assert!(o.next_upload(i64::MAX).expect("next").is_none());
    assert!(matches!(o.update_upload(&job), Err(PipelineError::NotFound(_))), "updating a removed job fails");
    // Deleting a recording drops its job too.
    o.enqueue_upload("r1", "ironmemo").expect("enqueue");
    o.delete_recording("r1").expect("delete");
    assert!(o.next_upload(i64::MAX).expect("next").is_none());
}

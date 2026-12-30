//! Crash-safe SQLite journal ([`Outbox`]) on rusqlite 0.44 (bundled SQLite).
//!
//! `journal_mode=WAL` + `synchronous=FULL` (fully ACID in WAL mode, docs/04 §9), `busy_timeout` 5 s,
//! foreign keys on, a `schema_version` table for migrations. Every trait method is one transaction. One
//! connection per component: the engine and the uploader each open their own [`SqliteOutbox`] on the same
//! file and WAL lets them work concurrently.
//!
//! Additive columns of later builds are added in place, without a new schema version, so an older build still opens
//! the journal (it names its columns and never reads them): `uploads.compaction` is the compaction flag pinned at a
//! job's first attempt (D42), `NULL` until then ([`UploadJournal::pinned_compaction`]).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde_json::{json, Value};

use crate::impls::uploader::{ParkedJobs, UploadJournal, PARKED};
use crate::impls::util::{staging_file_name, storage_err, unix_ms, STAGING_DIR};
use crate::{
    Bookmark, CompletedPart, NewRecording, Outbox, PipelineError, RecordingInfo, RecordingPatch, RecordingState, Result, SegmentMeta,
    SourceKind, SpeechSpan, UploadJob, UploadResume,
};

const SCHEMA_VERSION: i64 = 1;

const SCHEMA_V1: &str = "
CREATE TABLE recordings (
    id                TEXT PRIMARY KEY,
    created_at_ms     INTEGER NOT NULL,
    title             TEXT NOT NULL,
    source_label      TEXT NOT NULL,
    source_kind       TEXT NOT NULL,
    dir               TEXT NOT NULL,
    state             TEXT NOT NULL,
    duration_ms       INTEGER NOT NULL DEFAULT 0,
    bytes             INTEGER NOT NULL DEFAULT 0,
    speech_ms         INTEGER,
    remote_id         TEXT,
    last_error        TEXT,
    consent_confirmed INTEGER NOT NULL,
    notice_copied     INTEGER NOT NULL
);
CREATE INDEX recordings_created ON recordings(created_at_ms);
CREATE INDEX recordings_state ON recordings(state);
CREATE TABLE segments (
    recording_id       TEXT NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    idx                INTEGER NOT NULL,
    path               TEXT NOT NULL,
    start_sample       INTEGER NOT NULL,
    duration_samples   INTEGER NOT NULL,
    mic_sample_rate    INTEGER NOT NULL,
    remote_sample_rate INTEGER NOT NULL,
    output_sample_rate INTEGER NOT NULL,
    channels           INTEGER NOT NULL,
    bytes              INTEGER NOT NULL,
    sha256_hex         TEXT,
    sealed             INTEGER NOT NULL,
    PRIMARY KEY (recording_id, idx)
);
CREATE TABLE bookmarks (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id  TEXT NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    at_ms         INTEGER NOT NULL,
    label         TEXT,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX bookmarks_recording ON bookmarks(recording_id);
CREATE TABLE speech_spans (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    recording_id TEXT NOT NULL REFERENCES recordings(id) ON DELETE CASCADE,
    start_ms     INTEGER NOT NULL,
    end_ms       INTEGER NOT NULL
);
CREATE INDEX speech_recording ON speech_spans(recording_id);
CREATE TABLE uploads (
    recording_id        TEXT PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
    backend             TEXT NOT NULL,
    attempts            INTEGER NOT NULL DEFAULT 0,
    not_before_ms       INTEGER NOT NULL DEFAULT 0,
    remote_recording_id TEXT,
    upload_id           TEXT,
    completed_parts     TEXT NOT NULL DEFAULT '[]',
    last_error          TEXT,
    enqueued_at_ms      INTEGER NOT NULL
);
";

fn db(e: rusqlite::Error) -> PipelineError {
    storage_err(e)
}

fn to_i64(v: u64, what: &str) -> Result<i64> {
    i64::try_from(v).map_err(|_| PipelineError::InvalidArgument(format!("{what} {v} exceeds the storable range")))
}

fn from_i64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// IPC (camelCase) name of a source kind, as stored.
fn kind_str(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::ProcessTree => "processTree",
        SourceKind::SystemOutput => "systemOutput",
        SourceKind::Microphone => "microphone",
    }
}

fn parse_kind(s: &str) -> SourceKind {
    match s {
        "processTree" => SourceKind::ProcessTree,
        "microphone" => SourceKind::Microphone,
        _ => SourceKind::SystemOutput,
    }
}

/// IPC (camelCase) name of a recording state, as stored.
fn state_str(state: RecordingState) -> &'static str {
    match state {
        RecordingState::Recording => "recording",
        RecordingState::Paused => "paused",
        RecordingState::Interrupted => "interrupted",
        RecordingState::SavedLocal => "savedLocal",
        RecordingState::Queued => "queued",
        RecordingState::Uploading => "uploading",
        RecordingState::Uploaded => "uploaded",
        RecordingState::Failed => "failed",
    }
}

fn parse_state(s: &str) -> RecordingState {
    match s {
        "recording" => RecordingState::Recording,
        "paused" => RecordingState::Paused,
        "interrupted" => RecordingState::Interrupted,
        "queued" => RecordingState::Queued,
        "uploading" => RecordingState::Uploading,
        "uploaded" => RecordingState::Uploaded,
        "failed" => RecordingState::Failed,
        _ => RecordingState::SavedLocal,
    }
}

fn parts_to_json(parts: &[CompletedPart]) -> String {
    Value::Array(parts.iter().map(|p| json!({"partNumber": p.part_number, "etag": p.etag, "sha256Hex": p.sha256_hex})).collect())
        .to_string()
}

fn parts_from_json(s: &str) -> Vec<CompletedPart> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(s) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            Some(CompletedPart {
                part_number: u32::try_from(v.get("partNumber")?.as_u64()?).ok()?,
                etag: v.get("etag")?.as_str()?.to_string(),
                sha256_hex: v.get("sha256Hex")?.as_str()?.to_string(),
            })
        })
        .collect()
}

const RECORDING_COLUMNS: &str = "id, title, created_at_ms, duration_ms, bytes, speech_ms, source_label, source_kind, \
     state, remote_id, last_error, consent_confirmed, notice_copied";

fn recording_from_row(row: &Row<'_>) -> rusqlite::Result<RecordingInfo> {
    Ok(RecordingInfo {
        id: row.get(0)?,
        title: row.get(1)?,
        created_at_ms: row.get(2)?,
        duration_ms: from_i64(row.get(3)?),
        bytes: from_i64(row.get(4)?),
        speech_ms: row.get::<_, Option<i64>>(5)?.map(from_i64),
        source_label: row.get(6)?,
        source_kind: parse_kind(&row.get::<_, String>(7)?),
        state: parse_state(&row.get::<_, String>(8)?),
        remote_id: row.get(9)?,
        last_error: row.get(10)?,
        consent_confirmed: row.get::<_, i64>(11)? != 0,
        notice_copied: row.get::<_, i64>(12)? != 0,
        segment_count: 0,
        bookmarks: Vec::new(),
    })
}

const SEGMENT_COLUMNS: &str = "recording_id, idx, path, start_sample, duration_samples, mic_sample_rate, \
     remote_sample_rate, output_sample_rate, channels, bytes, sha256_hex, sealed";

fn segment_from_row(row: &Row<'_>) -> rusqlite::Result<SegmentMeta> {
    Ok(SegmentMeta {
        recording_id: row.get(0)?,
        index: row.get(1)?,
        path: PathBuf::from(row.get::<_, String>(2)?),
        start_sample: from_i64(row.get(3)?),
        duration_samples: from_i64(row.get(4)?),
        mic_sample_rate: row.get(5)?,
        remote_sample_rate: row.get(6)?,
        output_sample_rate: row.get(7)?,
        channels: row.get(8)?,
        bytes: from_i64(row.get(9)?),
        sha256_hex: row.get(10)?,
        sealed: row.get::<_, i64>(11)? != 0,
    })
}

const UPLOAD_COLUMNS: &str = "recording_id, backend, attempts, not_before_ms, remote_recording_id, upload_id, completed_parts, last_error";

fn job_from_row(row: &Row<'_>) -> rusqlite::Result<UploadJob> {
    Ok(UploadJob {
        recording_id: row.get(0)?,
        backend: row.get(1)?,
        attempts: row.get(2)?,
        not_before_ms: row.get(3)?,
        resume: UploadResume {
            remote_recording_id: row.get(4)?,
            upload_id: row.get(5)?,
            completed_parts: parts_from_json(&row.get::<_, String>(6)?),
        },
        last_error: row.get(7)?,
    })
}

/// [`Outbox`] on one SQLite connection.
pub struct SqliteOutbox {
    conn: Connection,
    path: PathBuf,
}

impl SqliteOutbox {
    /// Open (or create and migrate) the journal at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(db)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(db)?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).map_err(db)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(PipelineError::Storage(format!("SQLite refused WAL mode (got {mode})")));
        }
        conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;").map_err(db)?;
        let mut outbox = Self { conn, path: path.to_path_buf() };
        outbox.migrate()?;
        Ok(outbox)
    }

    /// Path of the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn migrate(&mut self) -> Result<()> {
        // IMMEDIATE: the engine and the uploader open the journal at the same time; the second waits for the first
        // migration instead of acting on what it read before that one committed.
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);").map_err(db)?;
        let version: Option<i64> = tx.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0)).map_err(db)?;
        match version {
            None => {
                tx.execute_batch(SCHEMA_V1).map_err(db)?;
                tx.execute("INSERT INTO schema_version (version) VALUES (?1)", params![SCHEMA_VERSION]).map_err(db)?;
            }
            Some(v) if v > SCHEMA_VERSION => {
                return Err(PipelineError::Storage(format!("journal schema {v} is newer than this build supports ({SCHEMA_VERSION})")));
            }
            Some(_) => {}
        }
        let pinned = tx
            .prepare("SELECT 1 FROM pragma_table_info('uploads') WHERE name = 'compaction'")
            .and_then(|mut stmt| stmt.exists([]))
            .map_err(db)?;
        if !pinned {
            tx.execute_batch("ALTER TABLE uploads ADD COLUMN compaction INTEGER;").map_err(db)?;
        }
        tx.commit().map_err(db)
    }

    fn recording_exists(conn: &Connection, id: &str) -> Result<bool> {
        conn.query_row("SELECT 1 FROM recordings WHERE id = ?1", params![id], |_| Ok(())).optional().map(|r| r.is_some()).map_err(db)
    }

    fn load_recording(conn: &Connection, id: &str) -> Result<Option<RecordingInfo>> {
        let sql = format!("SELECT {RECORDING_COLUMNS} FROM recordings WHERE id = ?1");
        let Some(mut info) = conn.query_row(&sql, params![id], recording_from_row).optional().map_err(db)? else {
            return Ok(None);
        };
        info.segment_count =
            conn.query_row("SELECT COUNT(*) FROM segments WHERE recording_id = ?1", params![id], |r| r.get(0)).map_err(db)?;
        let mut stmt =
            conn.prepare("SELECT at_ms, label, created_at_ms FROM bookmarks WHERE recording_id = ?1 ORDER BY at_ms, seq").map_err(db)?;
        info.bookmarks = stmt
            .query_map(params![id], |r| Ok(Bookmark { at_ms: from_i64(r.get(0)?), label: r.get(1)?, created_at_ms: r.get(2)? }))
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(Some(info))
    }
}

impl Outbox for SqliteOutbox {
    fn create_recording(&mut self, rec: &NewRecording) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO recordings (id, created_at_ms, title, source_label, source_kind, dir, state, \
                 consent_confirmed, notice_copied) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    rec.id,
                    rec.created_at_ms,
                    rec.title,
                    rec.source_label,
                    kind_str(rec.source_kind),
                    rec.dir.to_string_lossy(),
                    state_str(RecordingState::Recording),
                    i64::from(rec.consent_confirmed),
                    i64::from(rec.notice_copied),
                ],
            )
            .map_err(db)?;
        Ok(())
    }

    fn update_recording(&mut self, id: &str, patch: &RecordingPatch) -> Result<()> {
        let mut sets: Vec<&'static str> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        use rusqlite::types::Value as V;
        if let Some(title) = &patch.title {
            sets.push("title = ?");
            values.push(V::Text(title.clone()));
        }
        if let Some(state) = patch.state {
            sets.push("state = ?");
            values.push(V::Text(state_str(state).to_string()));
        }
        if let Some(d) = patch.duration_ms {
            sets.push("duration_ms = ?");
            values.push(V::Integer(to_i64(d, "duration")?));
        }
        if let Some(b) = patch.bytes {
            sets.push("bytes = ?");
            values.push(V::Integer(to_i64(b, "size")?));
        }
        if let Some(s) = patch.speech_ms {
            sets.push("speech_ms = ?");
            values.push(V::Integer(to_i64(s, "speech duration")?));
        }
        if let Some(r) = &patch.remote_id {
            sets.push("remote_id = ?");
            values.push(V::Text(r.clone()));
        }
        if let Some(e) = &patch.last_error {
            sets.push("last_error = ?");
            values.push(if e.is_empty() { V::Null } else { V::Text(e.clone()) });
        }
        if let Some(n) = patch.notice_copied {
            sets.push("notice_copied = ?");
            values.push(V::Integer(i64::from(n)));
        }
        let tx = self.conn.transaction().map_err(db)?;
        if !Self::recording_exists(&tx, id)? {
            return Err(PipelineError::NotFound(format!("recording {id}")));
        }
        if !sets.is_empty() {
            let sql = format!("UPDATE recordings SET {} WHERE id = ?", sets.join(", "));
            values.push(V::Text(id.to_string()));
            tx.execute(&sql, rusqlite::params_from_iter(values.iter())).map_err(db)?;
        }
        tx.commit().map_err(db)
    }

    fn get_recording(&self, id: &str) -> Result<Option<RecordingInfo>> {
        let tx = self.conn.unchecked_transaction().map_err(db)?;
        let info = Self::load_recording(&tx, id)?;
        tx.commit().map_err(db)?;
        Ok(info)
    }

    fn list_recordings(&self) -> Result<Vec<RecordingInfo>> {
        let tx = self.conn.unchecked_transaction().map_err(db)?;
        let sql = format!("SELECT {RECORDING_COLUMNS} FROM recordings ORDER BY created_at_ms DESC, rowid DESC");
        let mut list = {
            let mut stmt = tx.prepare(&sql).map_err(db)?;
            let rows = stmt.query_map([], recording_from_row).map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
        };
        let mut counts: HashMap<String, u32> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT recording_id, COUNT(*) FROM segments GROUP BY recording_id").map_err(db)?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))).map_err(db)?;
            for row in rows {
                let (id, n) = row.map_err(db)?;
                counts.insert(id, n);
            }
        }
        let mut marks: HashMap<String, Vec<Bookmark>> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT recording_id, at_ms, label, created_at_ms FROM bookmarks ORDER BY at_ms, seq").map_err(db)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, Bookmark { at_ms: from_i64(r.get(1)?), label: r.get(2)?, created_at_ms: r.get(3)? }))
                })
                .map_err(db)?;
            for row in rows {
                let (id, bm) = row.map_err(db)?;
                marks.entry(id).or_default().push(bm);
            }
        }
        tx.commit().map_err(db)?;
        for info in &mut list {
            info.segment_count = counts.get(&info.id).copied().unwrap_or(0);
            info.bookmarks = marks.remove(&info.id).unwrap_or_default();
        }
        Ok(list)
    }

    fn delete_recording(&mut self, id: &str) -> Result<()> {
        let tx = self.conn.transaction().map_err(db)?;
        let dir: Option<String> =
            tx.query_row("SELECT dir FROM recordings WHERE id = ?1", params![id], |r| r.get(0)).optional().map_err(db)?;
        let Some(dir) = dir else {
            return Err(PipelineError::NotFound(format!("recording {id}")));
        };
        let paths: Vec<String> = {
            let mut stmt = tx.prepare("SELECT path FROM segments WHERE recording_id = ?1").map_err(db)?;
            let rows = stmt.query_map(params![id], |r| r.get(0)).map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
        };
        for table in ["uploads", "speech_spans", "bookmarks", "segments"] {
            tx.execute(&format!("DELETE FROM {table} WHERE recording_id = ?1"), params![id]).map_err(db)?;
        }
        tx.execute("DELETE FROM recordings WHERE id = ?1", params![id]).map_err(db)?;
        tx.commit().map_err(db)?;
        // Rows first, files second: a failure here leaves orphaned files, never rows pointing at nothing.
        for p in paths {
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(error = %e, "could not remove a segment file of a deleted recording"),
            }
        }
        let dir = PathBuf::from(dir);
        if let Some(root) = dir.parent() {
            let staged = root.join(STAGING_DIR).join(staging_file_name(id));
            let _ = fs::remove_file(staged);
        }
        // D147 writes a TITLE.txt beside the segments; remove it so the empty folder can be removed below. Any other
        // file the user put there stays, and so does the folder with it.
        let _ = fs::remove_file(dir.join("TITLE.txt"));
        // Only an empty folder is removed; anything else the user put there stays.
        let _ = fs::remove_dir(&dir);
        Ok(())
    }

    fn add_segment(&mut self, seg: &SegmentMeta) -> Result<()> {
        self.conn
            .execute(
                &format!("INSERT INTO segments ({SEGMENT_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"),
                params![
                    seg.recording_id,
                    seg.index,
                    seg.path.to_string_lossy(),
                    to_i64(seg.start_sample, "start sample")?,
                    to_i64(seg.duration_samples, "duration")?,
                    seg.mic_sample_rate,
                    seg.remote_sample_rate,
                    seg.output_sample_rate,
                    seg.channels,
                    to_i64(seg.bytes, "size")?,
                    seg.sha256_hex,
                    i64::from(seg.sealed),
                ],
            )
            .map_err(db)?;
        Ok(())
    }

    fn seal_segment(&mut self, recording_id: &str, index: u32, duration_samples: u64, bytes: u64, sha256_hex: &str) -> Result<()> {
        let tx = self.conn.transaction().map_err(db)?;
        let changed = tx
            .execute(
                "UPDATE segments SET duration_samples = ?1, bytes = ?2, sha256_hex = ?3, sealed = 1 \
                 WHERE recording_id = ?4 AND idx = ?5",
                params![to_i64(duration_samples, "duration")?, to_i64(bytes, "size")?, sha256_hex, recording_id, index],
            )
            .map_err(db)?;
        if changed == 0 {
            return Err(PipelineError::NotFound(format!("segment {index} of recording {recording_id}")));
        }
        tx.execute(
            "UPDATE recordings SET bytes = (SELECT COALESCE(SUM(bytes), 0) FROM segments \
             WHERE recording_id = ?1 AND sealed = 1) WHERE id = ?1",
            params![recording_id],
        )
        .map_err(db)?;
        tx.commit().map_err(db)
    }

    fn segments(&self, recording_id: &str) -> Result<Vec<SegmentMeta>> {
        let sql = format!("SELECT {SEGMENT_COLUMNS} FROM segments WHERE recording_id = ?1 ORDER BY idx");
        let mut stmt = self.conn.prepare(&sql).map_err(db)?;
        let rows = stmt.query_map(params![recording_id], segment_from_row).map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn add_bookmark(&mut self, recording_id: &str, bookmark: &Bookmark) -> Result<()> {
        let tx = self.conn.transaction().map_err(db)?;
        if !Self::recording_exists(&tx, recording_id)? {
            return Err(PipelineError::NotFound(format!("recording {recording_id}")));
        }
        tx.execute(
            "INSERT INTO bookmarks (recording_id, at_ms, label, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
            params![recording_id, to_i64(bookmark.at_ms, "bookmark position")?, bookmark.label, bookmark.created_at_ms],
        )
        .map_err(db)?;
        tx.commit().map_err(db)
    }

    fn add_speech_spans(&mut self, recording_id: &str, spans: &[SpeechSpan]) -> Result<()> {
        let tx = self.conn.transaction().map_err(db)?;
        {
            let mut stmt = tx.prepare("INSERT INTO speech_spans (recording_id, start_ms, end_ms) VALUES (?1, ?2, ?3)").map_err(db)?;
            for s in spans {
                stmt.execute(params![recording_id, to_i64(s.start_ms, "span start")?, to_i64(s.end_ms, "span end")?]).map_err(db)?;
            }
        }
        tx.commit().map_err(db)
    }

    fn speech_spans(&self, recording_id: &str) -> Result<Vec<SpeechSpan>> {
        let mut stmt =
            self.conn.prepare("SELECT start_ms, end_ms FROM speech_spans WHERE recording_id = ?1 ORDER BY start_ms, seq").map_err(db)?;
        let rows = stmt
            .query_map(params![recording_id], |r| Ok(SpeechSpan { start_ms: from_i64(r.get(0)?), end_ms: from_i64(r.get(1)?) }))
            .map_err(db)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
    }

    fn enqueue_upload(&mut self, recording_id: &str, backend: &str) -> Result<()> {
        let tx = self.conn.transaction().map_err(db)?;
        if !Self::recording_exists(&tx, recording_id)? {
            return Err(PipelineError::NotFound(format!("recording {recording_id}")));
        }
        tx.execute(
            "INSERT INTO uploads (recording_id, backend, enqueued_at_ms) VALUES (?1, ?2, ?3) \
             ON CONFLICT(recording_id) DO UPDATE SET \
               remote_recording_id = CASE WHEN uploads.backend = excluded.backend THEN uploads.remote_recording_id END, \
               upload_id = CASE WHEN uploads.backend = excluded.backend THEN uploads.upload_id END, \
               completed_parts = CASE WHEN uploads.backend = excluded.backend THEN uploads.completed_parts ELSE '[]' END, \
               compaction = CASE WHEN uploads.backend = excluded.backend THEN uploads.compaction END, \
               backend = excluded.backend, attempts = 0, not_before_ms = 0, last_error = NULL",
            params![recording_id, backend, unix_ms()],
        )
        .map_err(db)?;
        tx.execute(
            "UPDATE recordings SET state = ?1, last_error = NULL WHERE id = ?2",
            params![state_str(RecordingState::Queued), recording_id],
        )
        .map_err(db)?;
        tx.commit().map_err(db)
    }

    fn next_upload(&mut self, now_ms: i64) -> Result<Option<UploadJob>> {
        let sql = format!(
            "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE not_before_ms <= ?1 \
             ORDER BY not_before_ms, enqueued_at_ms, rowid LIMIT 1"
        );
        self.conn.query_row(&sql, params![now_ms], job_from_row).optional().map_err(db)
    }

    fn update_upload(&mut self, job: &UploadJob) -> Result<()> {
        let changed = self
            .conn
            .execute(
                "UPDATE uploads SET backend = ?1, attempts = ?2, not_before_ms = ?3, remote_recording_id = ?4, \
                 upload_id = ?5, completed_parts = ?6, last_error = ?7 WHERE recording_id = ?8",
                params![
                    job.backend,
                    job.attempts,
                    job.not_before_ms,
                    job.resume.remote_recording_id,
                    job.resume.upload_id,
                    parts_to_json(&job.resume.completed_parts),
                    job.last_error,
                    job.recording_id,
                ],
            )
            .map_err(db)?;
        if changed == 0 {
            return Err(PipelineError::NotFound(format!("upload job for recording {}", job.recording_id)));
        }
        Ok(())
    }

    fn remove_upload(&mut self, recording_id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM uploads WHERE recording_id = ?1", params![recording_id]).map_err(db)?;
        Ok(())
    }

    fn interrupted_recordings(&self) -> Result<Vec<RecordingInfo>> {
        let tx = self.conn.unchecked_transaction().map_err(db)?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM recordings WHERE state IN (?1, ?2) ORDER BY created_at_ms, rowid").map_err(db)?;
            let rows = stmt
                .query_map(params![state_str(RecordingState::Recording), state_str(RecordingState::Paused)], |r| r.get(0))
                .map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(info) = Self::load_recording(&tx, &id)? {
                out.push(info);
            }
        }
        tx.commit().map_err(db)?;
        Ok(out)
    }
}

impl UploadJournal for SqliteOutbox {
    fn park_server_jobs(&mut self, message: &str, local_backends: &[&str]) -> Result<ParkedJobs> {
        // Every statement binds `?1` message, `?2` the parked marker, `?3...` the local backends (SQLite counts
        // parameters up to the highest number used, so the unused ones bind harmlessly).
        let server = |column: &str| {
            if local_backends.is_empty() {
                "1 = 1".to_string()
            } else {
                let marks: Vec<String> = (0..local_backends.len()).map(|i| format!("?{}", i + 3)).collect();
                format!("{column} NOT IN ({})", marks.join(", "))
            }
        };
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&message, &PARKED];
        values.extend(local_backends.iter().map(|b| b as &dyn rusqlite::ToSql));
        let tx = self.conn.transaction().map_err(db)?;
        let failed: Vec<String> = {
            let sql = format!(
                "SELECT r.id FROM uploads u JOIN recordings r ON r.id = u.recording_id \
                 WHERE {} AND r.state IN ('queued', 'uploading', 'failed') AND ?1 IS NOT NULL AND ?2 IS NOT NULL \
                 ORDER BY u.enqueued_at_ms, u.rowid",
                server("u.backend")
            );
            let mut stmt = tx.prepare(&sql).map_err(db)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(values.iter()), |r| r.get(0)).map_err(db)?;
            rows.collect::<rusqlite::Result<Vec<String>>>().map_err(db)?
        };
        // A parked job starts afresh (D70): no server state, and no compaction flag of the attempts before.
        let sql = format!(
            "UPDATE uploads SET not_before_ms = ?2, last_error = ?1, remote_recording_id = NULL, upload_id = NULL, \
             completed_parts = '[]', compaction = NULL WHERE {}",
            server("backend")
        );
        let jobs = tx.execute(&sql, rusqlite::params_from_iter(values.iter())).map_err(db)?;
        for id in &failed {
            tx.execute(
                "UPDATE recordings SET state = ?1, last_error = ?2 WHERE id = ?3",
                params![state_str(RecordingState::Failed), message, id],
            )
            .map_err(db)?;
        }
        tx.commit().map_err(db)?;
        Ok(ParkedJobs { jobs, failed })
    }

    fn upload_job(&self, recording_id: &str) -> Result<Option<UploadJob>> {
        let sql = format!("SELECT {UPLOAD_COLUMNS} FROM uploads WHERE recording_id = ?1");
        self.conn.query_row(&sql, params![recording_id], job_from_row).optional().map_err(db)
    }

    fn failed_recordings(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM recordings WHERE state = ?1", params![state_str(RecordingState::Failed)], |r| r.get(0))
            .map_err(db)?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn pinned_compaction(&mut self, recording_id: &str, current: bool) -> Result<bool> {
        let tx = self.conn.transaction().map_err(db)?;
        tx.execute(
            "UPDATE uploads SET compaction = COALESCE(compaction, ?2) WHERE recording_id = ?1",
            params![recording_id, i64::from(current)],
        )
        .map_err(db)?;
        let pinned: Option<Option<i64>> = tx
            .query_row("SELECT compaction FROM uploads WHERE recording_id = ?1", params![recording_id], |r| r.get(0))
            .optional()
            .map_err(db)?;
        tx.commit().map_err(db)?;
        Ok(pinned.flatten().map_or(current, |flag| flag != 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> tempfile::TempDir {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
        fs::create_dir_all(&target).expect("target tmp");
        tempfile::Builder::new().prefix(prefix).tempdir_in(&target).expect("temp dir")
    }

    fn pinned(outbox: &SqliteOutbox, id: &str) -> Option<i64> {
        outbox.conn.query_row("SELECT compaction FROM uploads WHERE recording_id = ?1", params![id], |r| r.get(0)).expect("row")
    }

    #[test]
    fn a_journal_of_an_earlier_build_gains_the_compaction_pin() {
        let dir = temp_dir("outbox-pin");
        let path = dir.path().join("outbox.sqlite3");
        {
            // A journal as the builds before this one wrote it: schema 1 without the column, one job waiting.
            let conn = Connection::open(&path).expect("open");
            conn.execute_batch(SCHEMA_V1).expect("schema");
            conn.execute_batch(
                "CREATE TABLE schema_version (version INTEGER NOT NULL); INSERT INTO schema_version (version) VALUES (1);
                 INSERT INTO recordings (id, created_at_ms, title, source_label, source_kind, dir, state, consent_confirmed,
                   notice_copied) VALUES ('rec-1', 1, 'Call', 'App', 'processTree', 'D:/r/rec-1', 'queued', 1, 0);
                 INSERT INTO uploads (recording_id, backend, remote_recording_id, upload_id, enqueued_at_ms)
                   VALUES ('rec-1', 'ironmemo', 'srv-1', 'mp:', 1);",
            )
            .expect("old rows");
        }
        let mut outbox = SqliteOutbox::open(&path).expect("migrated");
        assert_eq!(pinned(&outbox, "rec-1"), None, "the column exists and the job has no flag yet");
        let job = outbox.upload_job("rec-1").expect("read").expect("job");
        assert_eq!((job.resume.remote_recording_id.as_deref(), job.resume.upload_id.as_deref()), (Some("srv-1"), Some("mp:")));
        // The first attempt pins the setting of that moment; later ones keep it, whatever the setting says then.
        assert!(!outbox.pinned_compaction("rec-1", false).expect("pin"));
        assert!(!outbox.pinned_compaction("rec-1", true).expect("pinned"));
        drop(outbox);
        let mut outbox = SqliteOutbox::open(&path).expect("reopened");
        assert!(!outbox.pinned_compaction("rec-1", true).expect("kept across a restart"));
        // A retry, a parked job's Upload with the same backend and an attempt's own update keep the job's flag ...
        let mut job = outbox.upload_job("rec-1").expect("read").expect("job");
        job.attempts = 3;
        outbox.update_upload(&job).expect("update");
        outbox.enqueue_upload("rec-1", "ironmemo").expect("enqueue");
        assert_eq!(pinned(&outbox, "rec-1"), Some(0));
        // ... another backend is another job ...
        outbox.enqueue_upload("rec-1", "local").expect("enqueue");
        assert_eq!(pinned(&outbox, "rec-1"), None);
        assert!(outbox.pinned_compaction("rec-1", true).expect("pin"));
        // ... and a park of the server jobs (D70) starts the job afresh.
        outbox.enqueue_upload("rec-1", "ironmemo").expect("enqueue");
        assert!(outbox.pinned_compaction("rec-1", true).expect("pin"));
        outbox.park_server_jobs("Signed out.", &["local"]).expect("park");
        assert_eq!(pinned(&outbox, "rec-1"), None);
        assert!(!outbox.pinned_compaction("rec-1", false).expect("pin"));
        // Without a job there is nothing to pin.
        assert!(outbox.pinned_compaction("no-such-recording", true).expect("no job"));
        // Opening again does not add the column twice.
        drop(outbox);
        SqliteOutbox::open(&path).expect("opened a third time");
    }
}

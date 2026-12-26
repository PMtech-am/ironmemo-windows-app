//! # audio-pipeline — OS-agnostic core of IronMemo Recorder
//!
//! FROZEN CONTRACT (stage 6.5, see `docs/06.5-contract-freeze.md`; revision 2 of 2026-12-26 adds
//! [`SourceConditions`], [`CaptureSource::conditions`], [`AudioPlatform::default_output_id`] and
//! [`TokenProvider::session_expired`], all with default bodies). Change only through a recorded plan
//! amendment. This crate contains ZERO operating-system audio API types: the Windows capture layer
//! (`crates/capture-win`) and a future macOS layer implement [`AudioPlatform`] / [`CaptureSource`].
//!
//! Data flow (one recording):
//! `CaptureSource` (mic) + `CaptureSource` (app or system output) -> per-source [`Resampler`] to
//! [`PIPELINE_SAMPLE_RATE`] -> timeline alignment by monotonic timestamps -> stereo frame
//! (L = mic "me", R = remote "them") -> [`OpusEncoder`] (20 ms) -> Ogg segments of
//! [`SEGMENT_SECONDS_DEFAULT`] s on disk, journaled in the [`Outbox`] -> after Stop an
//! [`UploadBackend`] (IronMemo API or local export). [`Vad`] runs beside the encoder and only produces a
//! speech map; it never deletes captured audio.

pub mod impls;
pub mod ipc;

use std::path::PathBuf;
use std::time::Duration;

pub use ipc::{
    AppEvent, AppSource, Bookmark, Levels, MicrophoneInfo, MicrophoneRole, PlatformCapabilities, RecorderStatus,
    RecordingInfo, RecordingState, SourceKind, SourceSpec, StartRequest, Warning, WarningCode,
};

/// Internal sample rate after resampling; Opus native rate.
pub const PIPELINE_SAMPLE_RATE: u32 = 48_000;
/// Output channels of every recording.
pub const OUTPUT_CHANNELS: u16 = 2;
/// Interleaved output channel index of the microphone ("me").
pub const CHANNEL_MIC: usize = 0;
/// Interleaved output channel index of the remote side ("them": app or system output).
pub const CHANNEL_REMOTE: usize = 1;
/// Opus frame length per channel: 20 ms at 48 kHz.
pub const OPUS_FRAME_SAMPLES: usize = 960;
/// Default Opus bitrate for the stereo speech stream (bits per second).
pub const OPUS_BITRATE_DEFAULT: u32 = 48_000;
/// Default and maximum length of one crash-safe Ogg Opus segment file (master prompt: 30-60 s).
pub const SEGMENT_SECONDS_DEFAULT: u32 = 30;
/// Upper bound for [`EngineConfig::segment_seconds`].
pub const SEGMENT_SECONDS_MAX: u32 = 60;
/// Ogg pages are flushed to disk at least this often while recording.
pub const PAGE_FLUSH_INTERVAL: Duration = Duration::from_millis(1_000);
/// Audio loss budget on a crash or kill of the recorder process.
pub const MAX_CRASH_LOSS_MS: u64 = 5_000;
/// Remote channel digital silence this long, while the mic has speech, raises `WarningCode::SilenceFromSource`.
pub const SILENCE_WATCHDOG_SECS: u32 = 20;
/// Recordings shorter than this are deleted automatically after Stop (accidental clicks).
pub const MIN_KEEP_SECONDS: u32 = 5;
/// Recordings with less speech than this need a confirmation before upload.
pub const MIN_SPEECH_SECONDS_FOR_UPLOAD: u32 = 10;
/// Upload copy: silences at least this long are compacted (packet level, no re-encode).
pub const SILENCE_COMPACT_MIN_MS: u64 = 2_000;
/// Upload copy: each compacted silence keeps this much audio.
pub const SILENCE_COMPACT_KEEP_MS: u64 = 500;
/// Default maximum duration of one recording (minutes); the user can set 60..=480.
pub const MAX_DURATION_MINUTES_DEFAULT: u32 = 240;
/// Free disk space below this raises `WarningCode::LowDisk`.
pub const LOW_DISK_WARN_BYTES: u64 = 500 * 1024 * 1024;
/// Free disk space below this stops the recording cleanly (segments sealed).
pub const LOW_DISK_STOP_BYTES: u64 = 100 * 1024 * 1024;
/// `WarningCode::DurationLimitSoon` is raised this long before the duration cap.
pub const DURATION_WARNING_LEAD_SECS: u32 = 300;
/// Rate of `AppEvent::Levels` while recording or testing.
pub const LEVELS_EVENT_HZ: u32 = 15;
/// The engine polls [`CaptureSource::health`] and free disk space at this interval.
pub const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(1_000);
/// Official minimum Windows build for per-process loopback (AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS).
pub const PROCESS_CAPTURE_MIN_BUILD_OFFICIAL: u32 = 20_348;
/// Builds from here up to the official minimum may enable process capture only after a passing self-test.
pub const PROCESS_CAPTURE_MIN_BUILD_EXPERIMENTAL: u32 = 19_041;

/// Every error the pipeline reports. Variants map 1:1 to user-facing messages (docs/05 §7).
#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    /// The source cannot be opened (no device, no such process, activation refused).
    #[error("capture source unavailable: {0}")]
    SourceUnavailable(String),
    /// The captured application's root process exited.
    #[error("the captured application exited")]
    TargetExited,
    /// The endpoint disappeared or the default device changed; caller may reopen.
    #[error("audio device invalidated (unplugged or default device changed)")]
    DeviceInvalidated,
    /// Another application holds the endpoint in exclusive mode.
    #[error("audio device is in exclusive use by another application")]
    ExclusiveMode,
    /// The application's session meter shows sound while the capture is digital silence (likely DRM).
    #[error("protected audio suspected: the application plays sound but capture is silent")]
    ProtectedAudioSuspected,
    /// Feature not available on this OS build or hardware.
    #[error("not supported here: {0}")]
    Unsupported(String),
    /// Invalid or unexpected audio format.
    #[error("audio format error: {0}")]
    Format(String),
    /// Opus or Ogg failure.
    #[error("codec error: {0}")]
    Codec(String),
    /// SQLite outbox or file-system failure.
    #[error("storage error: {0}")]
    Storage(String),
    /// Transport failure (DNS, TLS, timeout, connection reset).
    #[error("network error: {0}")]
    Network(String),
    /// Recording cannot start before the user confirmed consent (California Penal Code 632 / 632.7 UX).
    #[error("consent confirmation required before recording")]
    ConsentRequired,
    /// Unknown id (recording, device, process).
    #[error("not found: {0}")]
    NotFound(String),
    /// A caller-supplied value is out of range or malformed.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The server refused the upload with an API error code (e.g. `error.402.insufficient_credits`).
    #[error("upload rejected: {code}: {message}")]
    UploadRejected {
        /// Machine-readable API error code.
        code: String,
        /// Human-readable message.
        message: String,
    },
    /// No valid credentials; the user must sign in (or use local mode).
    #[error("sign-in required")]
    AuthRequired,
    /// Operation not valid in the current recorder phase.
    #[error("invalid state: {0}")]
    InvalidState(String),
    /// Wrapped I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result alias used across the pipeline.
pub type Result<T> = std::result::Result<T, PipelineError>;

// ---------------------------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------------------------

/// Nominal stream format of a source (the per-block rate in [`AudioBlock`] is authoritative).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamFormat {
    /// Samples per second per channel.
    pub sample_rate: u32,
    /// Interleaved channel count.
    pub channels: u16,
}

/// Flags reported by the OS for a captured block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockFlags {
    /// The OS reports a gap before this block (glitch, device change, resume).
    pub discontinuity: bool,
    /// The OS marked the block as silence; `samples` are zeros.
    pub silent: bool,
    /// The OS timestamp is unreliable for this block.
    pub timestamp_error: bool,
}

/// A block of captured PCM.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioBlock {
    /// Interleaved f32 samples in [-1.0, 1.0].
    pub samples: Vec<f32>,
    /// Interleaved channel count of `samples`.
    pub channels: u16,
    /// Sample rate of THIS block as delivered (Bluetooth HFP may switch 8/16/32 kHz mid-stream).
    pub sample_rate: u32,
    /// Monotonic capture time of the first frame in nanoseconds; one clock shared by all sources.
    pub timestamp_ns: u64,
    /// OS flags.
    pub flags: BlockFlags,
}

impl AudioBlock {
    /// Number of frames (samples per channel) in the block.
    pub fn frames(&self) -> usize {
        if self.channels == 0 {
            0
        } else {
            self.samples.len() / usize::from(self.channels)
        }
    }

    /// Duration of the block.
    pub fn duration(&self) -> Duration {
        if self.sample_rate == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(self.frames() as f64 / f64::from(self.sample_rate))
        }
    }
}

/// Liveness of a running source, polled about once per second by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceHealth {
    /// Delivering (or able to deliver) audio.
    Ok,
    /// The captured application's root process exited (process capture streams zeros afterwards).
    TargetExited,
    /// The device is gone or the default device changed; reopen with the same [`SourceSpec`].
    DeviceLost,
    /// Another application holds the endpoint exclusively.
    ExclusiveMode,
    /// Session meter shows sound but capture is silent.
    ProtectedAudioSuspected,
    /// Any other unrecoverable condition.
    Failed(String),
}

/// Runtime conditions of an output-device source (device loopback, "Весь звук ПК") that the engine turns
/// into warnings; polled with [`CaptureSource::health`] (revision 2, questions 15 and 16).
/// `None` = unknown or not applicable (microphones, per-process capture, platforms without endpoint volume).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SourceConditions {
    /// The recorded output endpoint is muted in the OS mixer.
    pub output_muted: Option<bool>,
    /// The output endpoint's master volume in dB as the OS reports it (0.0 = full volume).
    pub output_volume_db: Option<f32>,
    /// Gain the source applies to compensate the OS volume, in dB (0.0 = none).
    pub compensation_gain_db: f32,
    /// The OS loopback tap sits after the volume control: `Some(false)` once a block proved it is before
    /// (a peak above what the reported volume allows), `None` while unproven.
    pub tap_after_volume: Option<bool>,
}

/// One capture stream (microphone, one application tree, or the whole system output).
///
/// Pull model: the engine runs one thread per source calling [`CaptureSource::read`] in a loop.
/// Implementations must never fabricate audio: a silent source returns zero-valued blocks or `Ok(None)`.
pub trait CaptureSource: Send {
    /// What this source captures.
    fn spec(&self) -> &SourceSpec;
    /// Nominal format chosen at open time.
    fn format(&self) -> StreamFormat;
    /// Start streaming.
    fn start(&mut self) -> Result<()>;
    /// Wait up to `timeout` for the next block. `Ok(None)` means no data yet (not an error).
    fn read(&mut self, timeout: Duration) -> Result<Option<AudioBlock>>;
    /// Stop streaming; safe to call twice.
    fn stop(&mut self) -> Result<()>;
    /// Cheap liveness probe (target process alive, device valid, exclusive-mode probe on demand).
    fn health(&mut self) -> SourceHealth;
    /// Output mute, volume and compensation of a device-loopback source (revision 2). Sources without
    /// such conditions keep the default body.
    fn conditions(&mut self) -> SourceConditions {
        SourceConditions::default()
    }
}

/// Platform audio layer: enumeration and opening of sources. Implemented by `capture-win`.
pub trait AudioPlatform: Send + Sync {
    /// OS build and which capture modes are available.
    fn capabilities(&self) -> PlatformCapabilities;
    /// Applications with an audio session plus running known meeting apps, grouped by root process.
    fn list_app_sources(&self) -> Result<Vec<AppSource>>;
    /// Capture endpoints; Bluetooth and built-in flags are filled from device properties, never from names.
    fn list_microphones(&self) -> Result<Vec<MicrophoneInfo>>;
    /// Open (not start) a capture source.
    fn open(&self, spec: &SourceSpec) -> Result<Box<dyn CaptureSource>>;
    /// Current value of the monotonic clock used for [`AudioBlock::timestamp_ns`].
    fn now_ns(&self) -> u64;
    /// Free bytes on the volume holding `path` (low-disk warning and clean auto-stop).
    fn free_disk_bytes(&self, path: &std::path::Path) -> Result<u64>;
    /// Keep the system from idle sleep while recording (`true`) or release the request (`false`).
    fn set_keep_awake(&self, active: bool) -> Result<()>;
    /// Play a sine tone from THIS process on the default output device and block until done.
    /// Used by the onboarding self-test (capture of our own PID) and by tests.
    fn play_test_tone(&self, frequency_hz: f32, duration: Duration, amplitude: f32) -> Result<()>;
    /// Endpoint id of the default output device, the one [`AudioPlatform::play_test_tone`] plays on
    /// (revision 2, question 23: the "Весь звук ПК" self-test listens to that device). `Ok(None)` = unknown.
    fn default_output_id(&self) -> Result<Option<String>> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------------
// DSP
// ---------------------------------------------------------------------------------------------

/// Sample-rate converter for one source; supports tiny ratio changes for clock-drift correction.
pub trait Resampler: Send {
    /// Input rate in Hz.
    fn input_rate(&self) -> u32;
    /// Output rate in Hz (normally [`PIPELINE_SAMPLE_RATE`]).
    fn output_rate(&self) -> u32;
    /// Interleaved channel count.
    fn channels(&self) -> u16;
    /// Convert interleaved input; appends interleaved output (may append nothing while buffering).
    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<()>;
    /// Drain internal buffers at end of stream.
    fn flush(&mut self, out: &mut Vec<f32>) -> Result<()>;
    /// Multiply the conversion ratio by `factor` (e.g. 1.0001) to track drift between device clocks.
    fn set_ratio_adjust(&mut self, factor: f64) -> Result<()>;
}

/// One VAD decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VadFrame {
    /// First sample of the frame, counted at the VAD input rate from stream start.
    pub start_sample: u64,
    /// Frame length in input samples.
    pub len: u32,
    /// Speech probability 0..1.
    pub probability: f32,
    /// Thresholded decision.
    pub speech: bool,
}

/// Lightweight voice activity detector (earshot; no ONNX/Silero). Produces a speech map only.
pub trait Vad: Send {
    /// Expected input rate of `push` (the implementation downsamples internally if needed).
    fn input_rate(&self) -> u32;
    /// Feed mono samples; appends zero or more decisions.
    fn push(&mut self, mono: &[f32], out: &mut Vec<VadFrame>) -> Result<()>;
    /// Reset state (new recording or after a long gap).
    fn reset(&mut self);
}

/// A detected speech interval in recording time (pauses excluded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeechSpan {
    /// Start, ms from recording start.
    pub start_ms: u64,
    /// End, ms from recording start.
    pub end_ms: u64,
}

/// Opus encoder for the interleaved stereo stream.
pub trait OpusEncoder: Send {
    /// Channels (2).
    fn channels(&self) -> u16;
    /// Sample rate (48 000).
    fn sample_rate(&self) -> u32;
    /// Samples per channel per frame ([`OPUS_FRAME_SAMPLES`]).
    fn frame_samples(&self) -> usize;
    /// Encoder pre-skip in 48 kHz samples (written to OpusHead).
    fn pre_skip(&self) -> u16;
    /// Target bitrate in bits per second.
    fn bitrate(&self) -> u32;
    /// Encode exactly `frame_samples() * channels()` interleaved samples. Clears `out`, then writes one
    /// Opus packet into it (packet boundaries are needed by the Ogg muxer).
    fn encode_frame(&mut self, interleaved: &[f32], out: &mut Vec<u8>) -> Result<()>;
}

// ---------------------------------------------------------------------------------------------
// Persistence (crash-safe journal + upload queue)
// ---------------------------------------------------------------------------------------------

/// A new recording row.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRecording {
    /// UUID v4 string.
    pub id: String,
    /// Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Display title (defaults to source label + local date-time).
    pub title: String,
    /// UI label of the remote source ("Zoom", "Весь звук ПК").
    pub source_label: String,
    /// Kind of the remote source.
    pub source_kind: SourceKind,
    /// Directory holding this recording's segment files.
    pub dir: PathBuf,
    /// The user ticked the consent checkbox before start.
    pub consent_confirmed: bool,
    /// The user copied the consent notice before start.
    pub notice_copied: bool,
}

/// Partial update of a recording row (None = unchanged).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingPatch {
    /// New title.
    pub title: Option<String>,
    /// New state.
    pub state: Option<RecordingState>,
    /// Recorded duration (pauses excluded).
    pub duration_ms: Option<u64>,
    /// Total bytes of sealed segments.
    pub bytes: Option<u64>,
    /// Speech duration from the VAD map.
    pub speech_ms: Option<u64>,
    /// Server-side recording id after upload.
    pub remote_id: Option<String>,
    /// Last error message (`Some(String::new())` clears it).
    pub last_error: Option<String>,
    /// Consent notice copied (may become true during recording).
    pub notice_copied: Option<bool>,
}

/// One Ogg Opus segment file of a recording.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentMeta {
    /// Owning recording.
    pub recording_id: String,
    /// 0-based order.
    pub index: u32,
    /// Absolute path of the `.opus` file.
    pub path: PathBuf,
    /// First sample of this segment in the 48 kHz recording timeline.
    pub start_sample: u64,
    /// Samples per channel written (final value when sealed).
    pub duration_samples: u64,
    /// Microphone rate as delivered by the OS for this segment (0 = no mic).
    pub mic_sample_rate: u32,
    /// Remote-source rate as delivered by the OS for this segment.
    pub remote_sample_rate: u32,
    /// Output rate (48 000).
    pub output_sample_rate: u32,
    /// Output channels (2).
    pub channels: u16,
    /// File size in bytes (final value when sealed).
    pub bytes: u64,
    /// SHA-256 of the sealed file, lowercase hex.
    pub sha256_hex: Option<String>,
    /// Closed cleanly (false = open or torn by a crash).
    pub sealed: bool,
}

/// Upload resume state (multipart progress) persisted between attempts and app restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadResume {
    /// Server recording id once created.
    pub remote_recording_id: Option<String>,
    /// Server upload-session id once started.
    pub upload_id: Option<String>,
    /// Parts already accepted by storage.
    pub completed_parts: Vec<CompletedPart>,
}

/// One uploaded multipart part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedPart {
    /// 1-based part number.
    pub part_number: u32,
    /// Storage ETag.
    pub etag: String,
    /// SHA-256 of the part, lowercase hex.
    pub sha256_hex: String,
}

/// A queued upload.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadJob {
    /// Recording to upload.
    pub recording_id: String,
    /// Backend id ("ironmemo" or "local-export").
    pub backend: String,
    /// Attempts so far.
    pub attempts: u32,
    /// Do not retry before this Unix ms.
    pub not_before_ms: i64,
    /// Multipart progress.
    pub resume: UploadResume,
    /// Last error.
    pub last_error: Option<String>,
}

/// Crash-safe SQLite journal of recordings, segments, annotations and the upload queue.
/// WAL + `synchronous=FULL`; every method is a single transaction.
pub trait Outbox: Send {
    /// Insert a recording in state `recording`.
    fn create_recording(&mut self, rec: &NewRecording) -> Result<()>;
    /// Apply a partial update.
    fn update_recording(&mut self, id: &str, patch: &RecordingPatch) -> Result<()>;
    /// One recording with bookmarks.
    fn get_recording(&self, id: &str) -> Result<Option<RecordingInfo>>;
    /// All recordings, newest first.
    fn list_recordings(&self) -> Result<Vec<RecordingInfo>>;
    /// Remove rows and the segment files of a recording.
    fn delete_recording(&mut self, id: &str) -> Result<()>;
    /// Register a segment as soon as its file is created (before audio is written).
    fn add_segment(&mut self, seg: &SegmentMeta) -> Result<()>;
    /// Mark a segment sealed with final duration, size and hash.
    fn seal_segment(&mut self, recording_id: &str, index: u32, duration_samples: u64, bytes: u64, sha256_hex: &str) -> Result<()>;
    /// Segments of a recording in order.
    fn segments(&self, recording_id: &str) -> Result<Vec<SegmentMeta>>;
    /// Store a bookmark.
    fn add_bookmark(&mut self, recording_id: &str, bookmark: &Bookmark) -> Result<()>;
    /// Append speech spans from the VAD.
    fn add_speech_spans(&mut self, recording_id: &str, spans: &[SpeechSpan]) -> Result<()>;
    /// Speech map of a recording.
    fn speech_spans(&self, recording_id: &str) -> Result<Vec<SpeechSpan>>;
    /// Queue (or re-queue) an upload.
    fn enqueue_upload(&mut self, recording_id: &str, backend: &str) -> Result<()>;
    /// Next due job, if any.
    fn next_upload(&mut self, now_ms: i64) -> Result<Option<UploadJob>>;
    /// Persist job progress or result.
    fn update_upload(&mut self, job: &UploadJob) -> Result<()>;
    /// Drop a job (done or cancelled).
    fn remove_upload(&mut self, recording_id: &str) -> Result<()>;
    /// Recordings left in `recording`/`paused` by a crash, for recovery at startup.
    fn interrupted_recordings(&self) -> Result<Vec<RecordingInfo>>;
}

// ---------------------------------------------------------------------------------------------
// Upload, account, tokens
// ---------------------------------------------------------------------------------------------

/// What to upload.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadRequest {
    /// Local recording id.
    pub recording_id: String,
    /// Single Ogg Opus file assembled from the segments (upload copy).
    pub file: PathBuf,
    /// File size in bytes (the server needs it up front).
    pub file_size: u64,
    /// SHA-256 of the file, lowercase hex.
    pub sha256_hex: String,
    /// `audio/ogg`.
    pub content_type: String,
    /// Suggested file name.
    pub filename: String,
    /// Duration of the upload copy in ms.
    pub duration_ms: u64,
    /// Progress from an earlier attempt.
    pub resume: UploadResume,
}

/// Server or exporter receipt.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadReceipt {
    /// Backend id.
    pub backend: String,
    /// Remote recording id, or the exported file path for local export.
    pub remote_id: String,
    /// Bytes accepted.
    pub bytes: u64,
    /// Hash the receiver confirmed (or computed).
    pub sha256_hex: String,
}

/// Result of one upload attempt.
#[derive(Debug, Clone, PartialEq)]
pub enum UploadOutcome {
    /// Finished and verified.
    Uploaded(UploadReceipt),
    /// Transient failure (offline, 408/429/5xx); retry after the delay, keeping `resume`.
    RetryLater {
        /// Delay before the next attempt.
        after_ms: u64,
        /// Why.
        reason: String,
        /// Progress to keep.
        resume: UploadResume,
    },
    /// Permanent refusal (e.g. `error.402.insufficient_credits`); needs a user action.
    Rejected {
        /// API error code.
        code: String,
        /// Message.
        message: String,
    },
}

/// Destination for finished recordings: the IronMemo API adapter or the local exporter.
pub trait UploadBackend: Send + Sync {
    /// Stable id: "ironmemo" or "local-export".
    fn id(&self) -> &'static str;
    /// One attempt; `progress(sent, total)` is called as bytes are accepted.
    fn upload(&self, request: &UploadRequest, progress: &dyn Fn(u64, u64)) -> Result<UploadOutcome>;
}

/// Supplies API credentials (Windows: Credential Manager via the app shell). Never logged.
pub trait TokenProvider: Send + Sync {
    /// Current access token, refreshed if needed; `Ok(None)` = signed out (local mode).
    fn access_token(&self) -> Result<Option<String>>;
    /// The last refresh was refused because the stored sign-in expired (not a sign-out or an account
    /// switch); uploads then say "the session expired" (revision 2, question 30).
    fn session_expired(&self) -> bool {
        false
    }
}

/// Plan, credits and limits as far as the API reveals them (all optional: shapes are not frozen server-side).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Entitlement {
    /// Plan name.
    pub plan: Option<String>,
    /// Remaining credits.
    pub credits_balance: Option<f64>,
    /// Per-recording processing cap on the free plan (seconds).
    pub free_cap_seconds: Option<u32>,
    /// Credits per minute of audio for the default quality.
    pub credits_per_minute: Option<f64>,
    /// Server says the account may record and upload now.
    pub can_record: Option<bool>,
}

/// Who is signed in (fields optional: profile shape is not frozen server-side).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountProfile {
    /// Account e-mail.
    pub email: Option<String>,
    /// Display name.
    pub display_name: Option<String>,
}

/// Account queries against the IronMemo API.
pub trait AccountApi: Send + Sync {
    /// Credits and limits before and during recording.
    fn entitlement(&self) -> Result<Entitlement>;
    /// Profile of the signed-in user.
    fn profile(&self) -> Result<AccountProfile>;
}

// ---------------------------------------------------------------------------------------------
// Engine facade used by the app shell
// ---------------------------------------------------------------------------------------------

/// Receives events for the UI (levels ~15 Hz, status, warnings, upload progress).
pub trait EventSink: Send + Sync {
    /// Deliver one event; must not block.
    fn emit(&self, event: AppEvent);
}

/// Recording engine configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineConfig {
    /// Root folder for recordings (one subfolder per recording).
    pub recordings_dir: PathBuf,
    /// SQLite outbox file.
    pub database_path: PathBuf,
    /// Segment length, clamped to 10..=[`SEGMENT_SECONDS_MAX`].
    pub segment_seconds: u32,
    /// Opus bitrate.
    pub opus_bitrate: u32,
    /// Auto-stop limit.
    pub max_duration_minutes: u32,
    /// Remote-silence watchdog threshold.
    pub silence_watchdog_secs: u32,
    /// Shorter recordings are deleted after Stop.
    pub min_keep_seconds: u32,
    /// Run the VAD speech map.
    pub vad_enabled: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            recordings_dir: PathBuf::from("recordings"),
            database_path: PathBuf::from("ironmemo-outbox.sqlite3"),
            segment_seconds: SEGMENT_SECONDS_DEFAULT,
            opus_bitrate: OPUS_BITRATE_DEFAULT,
            max_duration_minutes: MAX_DURATION_MINUTES_DEFAULT,
            silence_watchdog_secs: SILENCE_WATCHDOG_SECS,
            min_keep_seconds: MIN_KEEP_SECONDS,
            vad_enabled: true,
        }
    }
}

/// The recording engine as seen by the app shell (implemented in `impls`, constructor documented in
/// docs/06.5). All methods return quickly; audio work happens on engine threads.
pub trait Recorder: Send {
    /// Repair recordings a crash left open (truncate torn Ogg pages, seal segments, mark `interrupted`).
    /// Call once at startup before [`Recorder::start`]; returns the repaired recordings.
    fn recover(&mut self) -> Result<Vec<RecordingInfo>>;
    /// Open sources, create the recording and start capturing. Requires `request.consent_confirmed`.
    fn start(&mut self, request: &StartRequest) -> Result<RecordingInfo>;
    /// Replace the remote source while recording (new app window after the old one exited, or the switch
    /// to system output when an app delivers silence). The timeline continues; a discontinuity is marked.
    fn switch_source(&mut self, source: &SourceSpec) -> Result<RecorderStatus>;
    /// Stop writing audio; the timeline does not advance while paused.
    fn pause(&mut self) -> Result<()>;
    /// Continue after a pause.
    fn resume(&mut self) -> Result<()>;
    /// Finish: seal segments, apply the min-length rule, return the final row.
    fn stop(&mut self) -> Result<RecordingInfo>;
    /// Bookmark at the current recording position.
    fn add_bookmark(&mut self, label: Option<String>) -> Result<Bookmark>;
    /// Zero the microphone channel without stopping.
    fn set_mic_muted(&mut self, muted: bool) -> Result<()>;
    /// Current status snapshot.
    fn status(&self) -> RecorderStatus;
}

//! Tray state derived from engine events (docs/05 section 2), independent of Tauri so it can be tested.
//!
//! Priority: an active recording wins (a critical warning turns it into `Error`, a pause into `Paused`,
//! starting and stopping count as `Recording` so the red icon appears at once and stays until the segments
//! are sealed); without a recording: `Uploading` while bytes move, `Offline` while the network is down and
//! uploads wait, `Error` while an upload failed and needs the user, else `Idle`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;

use audio_pipeline::ipc::{AppEvent, Phase, RecorderStatus, RecordingInfo, RecordingState, SourceKind, TrayState, WarningCode};

use crate::state::AppState;
use crate::store_update::{Answer, Probe};

/// Warnings that turn the tray red during a recording (sound is being lost or the recording is at risk).
pub const CRITICAL_WARNINGS: &[WarningCode] = &[
    WarningCode::SilenceFromSource,
    WarningCode::SourceSilentWhilePlaying,
    WarningCode::SourceExited,
    WarningCode::MicrophoneLost,
    WarningCode::ExclusiveMode,
    WarningCode::LowDisk,
];

/// Why the tray shows `Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayProblem {
    /// A critical warning of the running recording.
    Warning(WarningCode),
    /// An upload failed permanently.
    UploadFailed,
}

/// Everything the tray renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayView {
    /// Icon state.
    pub state: TrayState,
    /// Recorder phase.
    pub phase: Phase,
    /// Recorded time.
    pub elapsed_ms: u64,
    /// Remote source label.
    pub source_label: Option<String>,
    /// Remote source kind.
    pub source_kind: Option<SourceKind>,
    /// Overall upload progress 0..=100 while uploading.
    pub upload_percent: Option<u8>,
    /// Recordings waiting in the queue.
    pub queued: usize,
    /// Cause of `Error`.
    pub problem: Option<TrayProblem>,
}

/// Folds engine events into the tray state.
#[derive(Debug, Default)]
pub struct TrayTracker {
    phase: Option<Phase>,
    elapsed_ms: u64,
    source_label: Option<String>,
    source_kind: Option<SourceKind>,
    status_warnings: BTreeSet<WarningCodeKey>,
    event_warnings: BTreeSet<WarningCodeKey>,
    uploading: BTreeMap<String, (u64, u64)>,
    queued: BTreeSet<String>,
    failed: BTreeSet<String>,
    offline: bool,
}

/// `WarningCode` is not `Ord`; the tracker keys sets by its position in [`ALL_WARNINGS`].
type WarningCodeKey = usize;

const ALL_WARNINGS: &[WarningCode] = &[
    WarningCode::SilenceFromSource,
    WarningCode::SourceSilentWhilePlaying,
    WarningCode::SourceExited,
    WarningCode::DeviceChanged,
    WarningCode::MicrophoneLost,
    WarningCode::MicrophoneSilent,
    WarningCode::LowDisk,
    WarningCode::LowCredits,
    WarningCode::ExclusiveMode,
    WarningCode::BluetoothMic,
    WarningCode::DurationLimitSoon,
    WarningCode::DurationLimitReached,
    WarningCode::SpeakerEcho,
    WarningCode::Offline,
    WarningCode::UploadFailed,
    WarningCode::ProcessCaptureUnavailable,
];

fn key(code: WarningCode) -> WarningCodeKey {
    ALL_WARNINGS.iter().position(|c| *c == code).unwrap_or(usize::MAX)
}

fn code_of(key: WarningCodeKey) -> Option<WarningCode> {
    ALL_WARNINGS.get(key).copied()
}

impl TrayTracker {
    /// Empty tracker (idle).
    pub fn new() -> Self {
        Self::default()
    }

    /// Current phase (idle before the first status).
    pub fn phase(&self) -> Phase {
        self.phase.unwrap_or(Phase::Idle)
    }

    /// Apply an event; returns `true` when anything the tray shows may have changed.
    pub fn apply(&mut self, event: &AppEvent) -> bool {
        match event {
            AppEvent::Status(status) => {
                self.apply_status(status);
                true
            }
            AppEvent::Warning(warning) => {
                if warning.code == WarningCode::Offline {
                    self.offline = warning.active;
                } else if warning.active {
                    self.event_warnings.insert(key(warning.code));
                } else {
                    self.event_warnings.remove(&key(warning.code));
                }
                true
            }
            AppEvent::UploadProgress(progress) => {
                let id = progress.recording_id.clone();
                self.uploading.remove(&id);
                self.queued.remove(&id);
                self.failed.remove(&id);
                match progress.state {
                    RecordingState::Uploading => {
                        self.uploading.insert(id, (progress.sent_bytes, progress.total_bytes));
                        self.offline = false;
                    }
                    RecordingState::Queued => {
                        self.queued.insert(id);
                    }
                    RecordingState::Failed => {
                        self.failed.insert(id);
                    }
                    RecordingState::Uploaded => {
                        self.offline = false;
                    }
                    _ => {}
                }
                true
            }
            _ => false,
        }
    }

    fn apply_status(&mut self, status: &RecorderStatus) {
        let was_active = self.phase() != Phase::Idle;
        self.phase = Some(status.phase);
        self.elapsed_ms = status.elapsed_ms;
        self.source_label = status.source_label.clone();
        self.source_kind = status.source_kind;
        self.status_warnings = status.warnings.iter().filter(|w| w.active).map(|w| key(w.code)).collect();
        if status.phase == Phase::Idle && was_active {
            // Warnings raised during the recording end with it.
            self.event_warnings.clear();
        }
    }

    /// Forget a deleted recording.
    pub fn forget_recording(&mut self, id: &str) {
        self.uploading.remove(id);
        self.queued.remove(id);
        self.failed.remove(id);
    }

    /// Start-up (D109): the uploads the last session left, before any event tells of them. A refused or parked upload
    /// counts as failed; a queued one, or one a crash interrupted mid-upload (the uploader queues it again), as queued.
    pub fn seed(&mut self, recordings: &[RecordingInfo]) {
        for recording in recordings {
            match recording.state {
                RecordingState::Failed => {
                    self.failed.insert(recording.id.clone());
                }
                RecordingState::Queued | RecordingState::Uploading => {
                    self.queued.insert(recording.id.clone());
                }
                _ => {}
            }
        }
    }

    fn critical_warning(&self) -> Option<WarningCode> {
        CRITICAL_WARNINGS
            .iter()
            .copied()
            .find(|code| self.status_warnings.contains(&key(*code)) || self.event_warnings.contains(&key(*code)))
    }

    /// The tray state.
    pub fn state(&self) -> TrayState {
        self.view().state
    }

    /// Everything the tray renders.
    pub fn view(&self) -> TrayView {
        let phase = self.phase();
        let upload_percent = if self.uploading.is_empty() {
            None
        } else {
            let (sent, total) = self.uploading.values().fold((0u64, 0u64), |(s, t), (a, b)| (s.saturating_add(*a), t.saturating_add(*b)));
            let percent = sent.min(total).saturating_mul(100).checked_div(total).unwrap_or(0);
            Some(u8::try_from(percent).unwrap_or(100))
        };
        let (state, problem) = if phase != Phase::Idle {
            match self.critical_warning() {
                Some(code) => (TrayState::Error, Some(TrayProblem::Warning(code))),
                None if phase == Phase::Paused => (TrayState::Paused, None),
                None => (TrayState::Recording, None),
            }
        } else if !self.uploading.is_empty() {
            (TrayState::Uploading, None)
        } else if self.offline && !self.queued.is_empty() {
            (TrayState::Offline, None)
        } else if !self.failed.is_empty() {
            (TrayState::Error, Some(TrayProblem::UploadFailed))
        } else {
            (TrayState::Idle, None)
        };
        TrayView {
            state,
            phase,
            elapsed_ms: self.elapsed_ms,
            source_label: self.source_label.clone(),
            source_kind: self.source_kind,
            upload_percent,
            queued: self.queued.len(),
            problem,
        }
    }

    /// Active warning codes (status and events), for diagnostics.
    pub fn active_warnings(&self) -> Vec<WarningCode> {
        self.status_warnings.union(&self.event_warnings).filter_map(|k| code_of(*k)).collect()
    }
}

/// Notices in the status stream that a recording ended, whoever ended it (Stop in the UI, tray, hotkey,
/// indicator, quit, or the engine itself at the duration cap or on low disk).
#[derive(Debug, Default)]
pub struct EndWatcher {
    active: Option<String>,
}

impl EndWatcher {
    /// The id of the recording that just ended, once per recording.
    pub fn observe(&mut self, event: &AppEvent) -> Option<String> {
        let AppEvent::Status(status) = event else {
            return None;
        };
        if status.phase == Phase::Idle {
            return self.active.take();
        }
        match &status.recording_id {
            // A new id without an idle status in between: the previous recording ended too.
            Some(id) if self.active.as_deref() != Some(id.as_str()) => self.active.replace(id.clone()),
            _ => None,
        }
    }
}

/// Work for the tray/indicator thread.
pub enum ReactorMsg {
    /// An engine or shell event (status, warning, upload progress).
    Event(AppEvent),
    /// The UI language changed: rebuild menu and tooltip.
    LanguageChanged,
    /// A recording was deleted.
    Forget(String),
    /// A Store update check came back (D145).
    StoreChecked(Probe),
    /// Windows staged a newer version of the package while the app runs (D145).
    UpdateStaged(String),
    /// The person answered the restart question (D145).
    UpdateAnswer(Answer),
    /// "Restart to update" from the tray menu or the question (D145); refused unless the app is quiet.
    RestartForUpdate,
    /// Stop the thread (quit).
    Shutdown,
}

/// Sending side of the tray thread; never blocks (unbounded channel).
#[derive(Clone)]
pub struct ReactorHandle {
    tx: mpsc::Sender<ReactorMsg>,
}

impl ReactorHandle {
    /// New channel; the receiver goes to the tray thread.
    pub fn channel() -> (Self, mpsc::Receiver<ReactorMsg>) {
        let (tx, rx) = mpsc::channel();
        (Self { tx }, rx)
    }

    fn send(&self, msg: ReactorMsg) {
        // A closed channel means the tray thread already stopped at quit; nothing to update then.
        let _ = self.tx.send(msg);
    }

    /// Forward an event.
    pub fn event(&self, event: AppEvent) {
        self.send(ReactorMsg::Event(event));
    }

    /// The language changed.
    pub fn language_changed(&self) {
        self.send(ReactorMsg::LanguageChanged);
    }

    /// A recording was deleted.
    pub fn forget(&self, id: &str) {
        self.send(ReactorMsg::Forget(id.to_string()));
    }

    /// A Store update check came back.
    pub fn store_checked(&self, probe: Probe) {
        self.send(ReactorMsg::StoreChecked(probe));
    }

    /// Windows staged version `version` of the package.
    pub fn update_staged(&self, version: String) {
        self.send(ReactorMsg::UpdateStaged(version));
    }

    /// The restart question was answered.
    pub fn update_answer(&self, answer: Answer) {
        self.send(ReactorMsg::UpdateAnswer(answer));
    }

    /// Restart to finish a waiting update (the tray thread checks the app is quiet first).
    pub fn restart_for_update(&self) {
        self.send(ReactorMsg::RestartForUpdate);
    }

    /// Stop the tray thread.
    pub fn shutdown(&self) {
        self.send(ReactorMsg::Shutdown);
    }
}

/// Events the tray thread needs (the UI gets every event directly).
pub fn tray_relevant(event: &AppEvent) -> bool {
    matches!(event, AppEvent::Status(_) | AppEvent::Warning(_) | AppEvent::UploadProgress(_))
}

/// The tracker the tray starts with (D109): seeded from the stored recordings, so a failed or queued upload of the last
/// session shows at once instead of "idle" until an event tells of it. Events queued meanwhile apply on top, in order.
pub fn startup_tracker(state: &AppState) -> TrayTracker {
    let mut tracker = TrayTracker::new();
    if let Ok(services) = state.services() {
        match services.history.list() {
            Ok(recordings) => tracker.seed(&recordings),
            Err(err) => tracing::warn!(error = %err, "the tray could not read the recordings at start-up"),
        }
    }
    tracker
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::status;
    use audio_pipeline::ipc::{UploadProgress, Warning};

    #[test]
    fn end_watcher_reports_each_finished_recording_once() {
        let mut watcher = EndWatcher::default();
        let with_id = |phase: Phase, id: &str| {
            let mut s = status(phase);
            s.recording_id = Some(id.into());
            AppEvent::Status(s)
        };
        assert_eq!(watcher.observe(&AppEvent::Status(status(Phase::Idle))), None, "nothing was recording");
        assert_eq!(watcher.observe(&with_id(Phase::Recording, "a")), None);
        assert_eq!(watcher.observe(&with_id(Phase::Paused, "a")), None);
        assert_eq!(watcher.observe(&warning(WarningCode::LowDisk, true)), None, "other events are ignored");
        assert_eq!(watcher.observe(&with_id(Phase::Stopping, "a")), None);
        assert_eq!(watcher.observe(&AppEvent::Status(status(Phase::Idle))).as_deref(), Some("a"));
        assert_eq!(watcher.observe(&AppEvent::Status(status(Phase::Idle))), None, "reported once");
        assert_eq!(watcher.observe(&with_id(Phase::Recording, "b")), None);
        assert_eq!(watcher.observe(&with_id(Phase::Recording, "c")).as_deref(), Some("b"), "a missed idle status");
    }

    fn warning(code: WarningCode, active: bool) -> AppEvent {
        AppEvent::Warning(Warning { code, message: String::new(), at_ms: 0, active })
    }

    fn progress(id: &str, state: RecordingState, sent: u64, total: u64) -> AppEvent {
        AppEvent::UploadProgress(UploadProgress { recording_id: id.into(), sent_bytes: sent, total_bytes: total, state, message: None })
    }

    #[test]
    fn tray_state_follows_recorder_phase() {
        let mut tracker = TrayTracker::new();
        assert_eq!(tracker.state(), TrayState::Idle);
        let expected = [
            (Phase::Idle, TrayState::Idle),
            (Phase::Starting, TrayState::Recording),
            (Phase::Recording, TrayState::Recording),
            (Phase::Paused, TrayState::Paused),
            (Phase::Recording, TrayState::Recording),
            (Phase::Stopping, TrayState::Recording),
            (Phase::Idle, TrayState::Idle),
        ];
        for (phase, state) in expected {
            assert!(tracker.apply(&AppEvent::Status(status(phase))));
            assert_eq!(tracker.state(), state, "phase {phase:?}");
        }

        tracker.apply(&AppEvent::Status(status(Phase::Recording)));
        tracker.apply(&warning(WarningCode::SilenceFromSource, true));
        let view = tracker.view();
        assert_eq!(view.state, TrayState::Error);
        assert_eq!(view.problem, Some(TrayProblem::Warning(WarningCode::SilenceFromSource)));
        tracker.apply(&warning(WarningCode::BluetoothMic, true));
        tracker.apply(&warning(WarningCode::SilenceFromSource, false));
        assert_eq!(tracker.state(), TrayState::Recording, "non-critical warnings keep the red dot");

        let mut paused = status(Phase::Paused);
        paused.warnings.push(Warning { code: WarningCode::LowDisk, message: String::new(), at_ms: 5, active: true });
        tracker.apply(&AppEvent::Status(paused));
        assert_eq!(tracker.state(), TrayState::Error, "a critical status warning wins over the pause");

        tracker.apply(&warning(WarningCode::MicrophoneLost, true));
        tracker.apply(&AppEvent::Status(status(Phase::Idle)));
        assert_eq!(tracker.state(), TrayState::Idle, "recording warnings end with the recording");
        assert!(!tracker.apply(&AppEvent::RecordingsChanged));
    }

    #[test]
    fn uploads_offline_queue_and_failures_drive_the_idle_tray() {
        let mut tracker = TrayTracker::new();
        tracker.apply(&progress("a", RecordingState::Uploading, 42, 100));
        let view = tracker.view();
        assert_eq!(view.state, TrayState::Uploading);
        assert_eq!(view.upload_percent, Some(42));

        tracker.apply(&AppEvent::Status(status(Phase::Recording)));
        assert_eq!(tracker.state(), TrayState::Recording, "recording wins over uploading");
        tracker.apply(&AppEvent::Status(status(Phase::Idle)));

        tracker.apply(&progress("a", RecordingState::Queued, 0, 100));
        tracker.apply(&progress("b", RecordingState::Queued, 0, 100));
        assert_eq!(tracker.state(), TrayState::Idle, "queued uploads alone are not a state");
        tracker.apply(&warning(WarningCode::Offline, true));
        let view = tracker.view();
        assert_eq!(view.state, TrayState::Offline);
        assert_eq!(view.queued, 2);

        tracker.apply(&progress("a", RecordingState::Failed, 0, 100));
        tracker.apply(&warning(WarningCode::Offline, false));
        assert_eq!(tracker.view().problem, Some(TrayProblem::UploadFailed));
        tracker.forget_recording("a");
        tracker.apply(&progress("b", RecordingState::Uploaded, 100, 100));
        assert_eq!(tracker.state(), TrayState::Idle);
    }

    #[test]
    fn the_tray_starts_with_the_uploads_the_last_session_left() {
        let harness = crate::test_support::Harness::with_engine();
        for (id, state) in [
            ("failed", RecordingState::Failed),
            ("queued", RecordingState::Queued),
            ("cut-mid-upload", RecordingState::Uploading),
            ("saved", RecordingState::SavedLocal),
            ("uploaded", RecordingState::Uploaded),
            ("interrupted", RecordingState::Interrupted),
        ] {
            let mut info = crate::test_support::recording(id);
            info.state = state;
            harness.insert_recording(info);
        }
        let mut tracker = startup_tracker(&harness.state);
        let view = tracker.view();
        assert_eq!(view.state, TrayState::Error, "a parked upload of the last session needs the user");
        assert_eq!(view.problem, Some(TrayProblem::UploadFailed));
        assert_eq!(view.queued, 2);
        tracker.apply(&warning(WarningCode::Offline, true));
        assert_eq!(tracker.state(), TrayState::Offline, "the waiting uploads wait for the network");

        // Events move them on as usual.
        tracker.apply(&warning(WarningCode::Offline, false));
        tracker.apply(&progress("failed", RecordingState::Queued, 0, 0));
        tracker.apply(&progress("queued", RecordingState::Uploaded, 10, 10));
        tracker.apply(&progress("cut-mid-upload", RecordingState::Uploaded, 10, 10));
        let view = tracker.view();
        assert_eq!((view.state, view.queued), (TrayState::Idle, 1));

        assert_eq!(startup_tracker(&crate::test_support::Harness::without_engine().state).view().state, TrayState::Idle);
    }

    #[test]
    fn every_warning_code_has_a_key() {
        for code in ALL_WARNINGS {
            assert_eq!(code_of(key(*code)), Some(*code));
        }
        assert!(tray_relevant(&AppEvent::Status(status(Phase::Idle))));
        assert!(!tray_relevant(&AppEvent::SourcesChanged));
    }
}

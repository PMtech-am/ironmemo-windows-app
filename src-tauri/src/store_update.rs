//! Restart for a waiting Microsoft Store update (decision D145).
//!
//! Only the Store package (channel `msix`) asks: NSIS and MSI have no updater at all (D139). Since D143, Windows 11
//! 24H2 and later finish a Store update of a running app at its next start, and a tray app may run for weeks; so when
//! there is evidence that an update waits for the app to close (see `capture_win::store`) and the app is idle, it
//! offers a full restart: "Перезапустить" / "Позже". The decisions here are pure and tested with a fake source; the
//! Store is reached only through [`UpdateSource`], which [`source_for`] builds for the `msix` channel alone.
//!
//! Idle ("quiet") means not recording (every recorder phase but Idle counts) and no upload moving, for at least
//! [`QUIET_FOR`] in a row. The Store is asked [`FIRST_CHECK_DELAY`] after start and then every [`CHECK_INTERVAL`], only
//! while quiet, never while a check is out, and not again once an update waits or the package turned out not to be the
//! Store's. "Позже" keeps the question away for [`SNOOZE`]; the tray menu keeps a restart item meanwhile.
//!
//! Before a restart the app leaves a memo in its data folder ([`restart_memo`]); the next start reads and removes it
//! ([`after_restart`]), logs whether the update applied and does not ask again for [`SNOOZE`] either way: a restart
//! that did not apply the update must not bring the question back within minutes.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use audio_pipeline::ipc::{Phase, TrayState};

use crate::tray_state::TrayView;

/// The distribution channel of the Microsoft Store package (`crate::os::distribution`).
pub const MSIX: &str = "msix";
/// The first Store check waits this long after start.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(10 * 60);
/// Later checks are at least this far apart.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
/// The app must be quiet this long in a row before a check or the question.
pub const QUIET_FOR: Duration = Duration::from_secs(5 * 60);
/// "Позже" keeps the question away this long.
pub const SNOOZE: Duration = Duration::from_secs(24 * 60 * 60);
/// Each Store call waits at most this long.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// A restart memo older than this is not from a restart (the relaunch takes seconds): the app was started by hand.
pub const MEMO_FRESH_FOR: Duration = Duration::from_secs(60 * 60);

/// Not recording and no upload moving: the moment a restart interrupts nothing.
pub fn quiet(view: &TrayView) -> bool {
    view.phase == Phase::Idle && view.state != TrayState::Uploading
}

/// What a Store check found (OS-independent; the Windows source maps `capture_win::store::StoreAnswer` to it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The Store was not asked: no package identity, or a package the Store did not sign.
    Ineligible(String),
    /// The Store gave no usable answer (no network, a WinRT error, no answer in time): nothing happens.
    NoAnswer(String),
    /// The Store answered.
    Answer {
        /// An update of this package waits only for the app to close.
        waiting: bool,
        /// The queue as read, for the log.
        queue: String,
        /// The newest version the Store offers, for the log only.
        offered: Option<String>,
    },
}

/// Where the answer comes from: the Store in the app, a fake in tests.
pub trait UpdateSource: Send + Sync {
    /// Ask once (blocking; the tray thread runs it on a worker).
    fn probe(&self) -> Probe;
}

/// The update source for a distribution channel: built (by `real`, which reaches the Store) for `msix` only.
pub fn source_for(channel: &str, real: impl FnOnce() -> Arc<dyn UpdateSource>) -> Option<Arc<dyn UpdateSource>> {
    (channel == MSIX).then(real)
}

/// The source this build uses: the Store for the `msix` channel on Windows, none otherwise.
pub fn platform_source(channel: &str) -> Option<Arc<dyn UpdateSource>> {
    #[cfg(windows)]
    {
        source_for(channel, || Arc::new(StoreSource))
    }
    #[cfg(not(windows))]
    {
        let _ = channel;
        None
    }
}

/// The Store, through `capture_win::store`.
#[cfg(windows)]
pub struct StoreSource;

#[cfg(windows)]
impl UpdateSource for StoreSource {
    fn probe(&self) -> Probe {
        use capture_win::store::{self, StoreAnswer};
        match store::probe(PROBE_TIMEOUT) {
            StoreAnswer::Ineligible(why) => Probe::Ineligible(why),
            StoreAnswer::NoAnswer(why) => Probe::NoAnswer(why),
            StoreAnswer::Answer { queue, offered } => {
                Probe::Answer { waiting: store::waits_for_restart(&queue), queue: store::queue_text(&queue), offered }
            }
        }
    }
}

/// The person's answer to the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Restart now.
    Restart,
    /// Ask again later (also closing the box).
    Later,
}

/// Why the app believes an update waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// The Store queue holds an update of this package paused until the app closes.
    StoreQueue,
    /// Windows staged a newer version of this package while the app ran.
    Staged,
}

/// What the start after a restart for an update found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterRestart {
    /// Another version runs now: the update applied.
    Applied { from: String },
    /// The same version runs again: the update did not apply.
    NotApplied,
    /// A version is unknown, so nothing can be compared.
    Unknown,
}

/// The memo left before a restart for an update: the running package version (may be empty) and the time.
pub fn restart_memo(version: &str, unix_secs: u64) -> String {
    format!("{version}\n{unix_secs}\n")
}

/// Read a memo at start-up, given the running version and the time; `None` for a malformed memo or one not written
/// within [`MEMO_FRESH_FOR`] before now (up to 5 minutes ahead are taken as a clock adjustment).
pub fn after_restart(memo: &str, current: Option<&str>, now_unix: u64) -> Option<AfterRestart> {
    let mut lines = memo.lines();
    let from = lines.next()?.trim();
    let at: u64 = lines.next()?.trim().parse().ok()?;
    if at > now_unix.saturating_add(300) || now_unix.saturating_sub(at) > MEMO_FRESH_FOR.as_secs() {
        return None;
    }
    Some(match current {
        Some(running) if !from.is_empty() && running == from => AfterRestart::NotApplied,
        Some(_) if !from.is_empty() => AfterRestart::Applied { from: from.to_string() },
        _ => AfterRestart::Unknown,
    })
}

/// Seconds since 1970 (0 for a clock before it).
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// Leave the memo at `path` before a restart.
pub fn leave_restart_memo(path: &Path, version: &str) -> std::io::Result<()> {
    std::fs::write(path, restart_memo(version, unix_now()))
}

/// Read and remove the memo at `path`; `None` when there is none.
pub fn take_restart_memo(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let _ = std::fs::remove_file(path);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// When to ask the Store and when to ask the person; fed with the time and the tray view by the tray thread.
#[derive(Debug)]
pub struct Advisor {
    started: Instant,
    quiet_since: Option<Instant>,
    last_check: Option<Instant>,
    checking: bool,
    ineligible: bool,
    ready: Option<Evidence>,
    asking: bool,
    snoozed_until: Option<Instant>,
}

impl Advisor {
    /// Start counting at `now` (the app start).
    pub fn new(now: Instant) -> Self {
        Self {
            started: now,
            quiet_since: None,
            last_check: None,
            checking: false,
            ineligible: false,
            ready: None,
            asking: false,
            snoozed_until: None,
        }
    }

    /// The app is quiet (or not) at `now`; quiet time counts from the first quiet observation in a row.
    pub fn observe(&mut self, quiet: bool, now: Instant) {
        if !quiet {
            self.quiet_since = None;
        } else if self.quiet_since.is_none() {
            self.quiet_since = Some(now);
        }
    }

    fn quiet_long_enough(&self, now: Instant) -> bool {
        self.quiet_since.is_some_and(|since| now.saturating_duration_since(since) >= QUIET_FOR)
    }

    fn snoozed(&self, now: Instant) -> bool {
        self.snoozed_until.is_some_and(|until| now < until)
    }

    fn check_wanted(&self) -> bool {
        !self.ineligible && self.ready.is_none() && !self.checking
    }

    fn check_time(&self) -> Instant {
        match self.last_check {
            None => self.started + FIRST_CHECK_DELAY,
            Some(last) => last + CHECK_INTERVAL,
        }
    }

    /// Ask the Store now.
    pub fn check_due(&self, now: Instant) -> bool {
        self.check_wanted() && self.quiet_long_enough(now) && now >= self.check_time()
    }

    /// A check went out at `now`.
    pub fn check_started(&mut self, now: Instant) {
        self.checking = true;
        self.last_check = Some(now);
    }

    /// A check came back.
    pub fn check_finished(&mut self, probe: &Probe) {
        self.checking = false;
        match probe {
            Probe::Answer { waiting: true, .. } => {
                self.ready.get_or_insert(Evidence::StoreQueue);
            }
            Probe::Ineligible(_) => self.ineligible = true,
            Probe::Answer { waiting: false, .. } | Probe::NoAnswer(_) => {}
        }
    }

    /// Windows staged a newer version while the app runs.
    pub fn staged(&mut self) {
        self.ready.get_or_insert(Evidence::Staged);
    }

    /// The evidence that an update waits, if any (the tray shows its restart item meanwhile).
    pub fn ready(&self) -> Option<Evidence> {
        self.ready
    }

    /// Ask the person now.
    pub fn prompt_due(&self, now: Instant) -> bool {
        let quiet = self.quiet_long_enough(now); // Negative control (D145): `true` here must fail no_prompt_while_recording_or_uploading.
        self.ready.is_some() && !self.asking && quiet && !self.snoozed(now)
    }

    /// The question is on screen.
    pub fn prompt_shown(&mut self) {
        self.asking = true;
    }

    /// The person answered at `now`.
    pub fn answered(&mut self, answer: Answer, now: Instant) {
        self.asking = false;
        if answer == Answer::Later {
            self.snoozed_until = Some(now + SNOOZE);
        }
    }

    /// The app has just restarted for an update (a memo was found at start): no question for [`SNOOZE`]; the Store is
    /// still asked, so the tray item shows what waits.
    pub fn snooze_after_restart(&mut self, now: Instant) {
        self.snoozed_until = Some(now + SNOOZE); // Negative control (D145): without this, after_a_restart_the_question_waits_a_day fails.
    }

    /// How long the tray thread may sleep before something here can fall due; `None` while the app is not quiet
    /// (the next event wakes it) or when nothing is pending.
    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        let quiet_at = self.quiet_since? + QUIET_FOR;
        let check = self.check_wanted().then(|| self.check_time().max(quiet_at));
        let prompt = (self.ready.is_some() && !self.asking).then(|| self.snoozed_until.map_or(quiet_at, |until| until.max(quiet_at)));
        let at = match (check, prompt) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        at.map(|t| t.saturating_duration_since(now))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use audio_pipeline::ipc::{AppEvent, RecordingState, UploadProgress};

    use super::*;
    use crate::test_support::status;
    use crate::tray_state::TrayTracker;

    const MINUTE: Duration = Duration::from_secs(60);

    fn upload(id: &str, state: RecordingState) -> AppEvent {
        AppEvent::UploadProgress(UploadProgress { recording_id: id.into(), sent_bytes: 1, total_bytes: 10, state, message: None })
    }

    fn waiting() -> Probe {
        Probe::Answer { waiting: true, queue: "*1/4/10".into(), offered: Some("1.0.1.0".into()) }
    }

    /// Counts probes; answers with a fixed probe.
    struct FakeSource {
        answer: Probe,
        calls: AtomicUsize,
    }

    impl UpdateSource for FakeSource {
        fn probe(&self) -> Probe {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }

    /// Drive an advisor and a source the way the tray thread does, minute by minute, with the app quiet throughout.
    fn run_minutes(advisor: &mut Advisor, source: Option<&FakeSource>, start: Instant, minutes: u64) -> Vec<u64> {
        let mut checks = Vec::new();
        for minute in 0..=minutes {
            let now = start + MINUTE * minute as u32;
            advisor.observe(true, now);
            if let Some(source) = source {
                if advisor.check_due(now) {
                    advisor.check_started(now);
                    let probe = source.probe();
                    advisor.check_finished(&probe);
                    checks.push(minute);
                }
            }
        }
        checks
    }

    #[test]
    fn only_the_store_package_builds_a_store_source() {
        let built = AtomicUsize::new(0);
        let fake = || -> Arc<dyn UpdateSource> {
            built.fetch_add(1, Ordering::SeqCst);
            Arc::new(FakeSource { answer: waiting(), calls: AtomicUsize::new(0) })
        };
        for channel in ["nsis", "msi", "dev", "", "MSIX ", "store"] {
            assert!(source_for(channel, fake).is_none(), "channel {channel:?}");
        }
        assert_eq!(built.load(Ordering::SeqCst), 0, "the Store source was built outside the Store package");
        assert!(source_for(MSIX, fake).is_some());
        assert_eq!(built.load(Ordering::SeqCst), 1);
        assert!(platform_source("dev").is_none() && platform_source("nsis").is_none() && platform_source("msi").is_none());
    }

    /// Outside a Store package (this test process) the real source answers without creating a StoreContext.
    #[cfg(windows)]
    #[test]
    fn the_real_source_never_reaches_the_store_outside_a_store_package() {
        let probe = StoreSource.probe();
        assert!(matches!(probe, Probe::Ineligible(_)), "{probe:?}");
        assert_eq!(capture_win::store::store_context_calls(), 0);
    }

    #[test]
    fn no_prompt_while_recording_or_uploading() {
        let start = Instant::now();
        let mut advisor = Advisor::new(start);
        advisor.staged();
        let mut tracker = TrayTracker::new();
        let mut now = start;
        let mut step = |tracker: &TrayTracker, advisor: &mut Advisor, minutes: u32, what: &str| {
            for _ in 0..minutes {
                now += MINUTE;
                advisor.observe(quiet(&tracker.view()), now);
                assert!(!advisor.prompt_due(now), "the restart question during {what}");
            }
            now
        };
        for phase in [Phase::Starting, Phase::Recording, Phase::Paused, Phase::Recording, Phase::Stopping] {
            tracker.apply(&AppEvent::Status(status(phase)));
            step(&tracker, &mut advisor, 90, &format!("{phase:?}"));
        }
        tracker.apply(&AppEvent::Status(status(Phase::Idle)));
        tracker.apply(&upload("a", RecordingState::Uploading));
        step(&tracker, &mut advisor, 90, "an upload");

        // Once the upload is done the app is quiet; the question waits for the quiet period.
        tracker.apply(&upload("a", RecordingState::Uploaded));
        let quiet_from = step(&tracker, &mut advisor, 1, "the first quiet minute");
        advisor.observe(quiet(&tracker.view()), quiet_from + QUIET_FOR - MINUTE);
        assert!(!advisor.prompt_due(quiet_from + QUIET_FOR - MINUTE), "before the quiet period is over");
        advisor.observe(quiet(&tracker.view()), quiet_from + QUIET_FOR);
        assert!(advisor.prompt_due(quiet_from + QUIET_FOR), "after it");
    }

    #[test]
    fn later_keeps_the_question_away_for_a_day_and_a_restart_refused_asks_again() {
        let start = Instant::now();
        let mut advisor = Advisor::new(start);
        advisor.observe(true, start);
        assert!(!advisor.prompt_due(start + QUIET_FOR), "no evidence, no question");
        advisor.staged();
        let t = start + QUIET_FOR;
        assert!(advisor.prompt_due(t));
        advisor.prompt_shown();
        assert!(!advisor.prompt_due(t + MINUTE), "one question at a time");
        advisor.answered(Answer::Later, t + MINUTE);
        assert!(!advisor.prompt_due(t + MINUTE + SNOOZE - MINUTE), "within a day of Later");
        assert!(advisor.prompt_due(t + MINUTE + SNOOZE), "a day after Later");
        assert_eq!(advisor.ready(), Some(Evidence::Staged), "the tray item stays meanwhile");

        // "Restart" while a recording started under the open box is refused by the tray thread: no snooze then.
        advisor.prompt_shown();
        let later = t + MINUTE + SNOOZE + MINUTE;
        advisor.answered(Answer::Restart, later);
        advisor.observe(false, later);
        advisor.observe(true, later + MINUTE);
        assert!(!advisor.prompt_due(later + MINUTE + QUIET_FOR - MINUTE));
        assert!(advisor.prompt_due(later + MINUTE + QUIET_FOR), "asked again once quiet");
    }

    #[test]
    fn the_store_is_asked_after_the_start_delay_then_every_few_hours_only_while_quiet() {
        let start = Instant::now();
        let source =
            FakeSource { answer: Probe::Answer { waiting: false, queue: "none".into(), offered: None }, calls: AtomicUsize::new(0) };
        let mut advisor = Advisor::new(start);
        let checks = run_minutes(&mut advisor, Some(&source), start, 13 * 60);
        assert_eq!(checks, vec![10, 250, 490, 730], "first after 10 minutes, then every 4 hours");
        assert_eq!(source.calls.load(Ordering::SeqCst), 4);

        // Not quiet: no check, however long.
        let mut busy = Advisor::new(start);
        for minute in 0..=24 * 60u32 {
            let now = start + MINUTE * minute;
            busy.observe(false, now);
            assert!(!busy.check_due(now), "a Store check while recording or uploading");
        }
        assert_eq!(busy.next_wake(start), None, "a busy app sleeps until an event");

        // Quiet only from minute 30: the first check waits for the quiet period.
        let mut late = Advisor::new(start);
        late.observe(true, start + MINUTE * 30);
        assert!(!late.check_due(start + MINUTE * 34));
        assert!(late.check_due(start + MINUTE * 35));
        // One check at a time.
        late.check_started(start + MINUTE * 35);
        assert!(!late.check_due(start + MINUTE * 35 + CHECK_INTERVAL * 2), "a check is still out");
    }

    #[test]
    fn only_positive_evidence_leads_to_the_question() {
        let start = Instant::now();
        for probe in [
            Probe::NoAnswer("no network".into()),
            Probe::Answer { waiting: false, queue: "*1/0/3".into(), offered: Some("1.0.1.0".into()) },
            Probe::Ineligible("package not signed by the Store".into()),
        ] {
            let mut advisor = Advisor::new(start);
            let source = FakeSource { answer: probe.clone(), calls: AtomicUsize::new(0) };
            run_minutes(&mut advisor, Some(&source), start, 30 * 60);
            assert_eq!(advisor.ready(), None, "{probe:?}");
            assert!(!advisor.prompt_due(start + MINUTE * 30 * 60), "{probe:?}");
        }

        // A package the Store did not sign is asked once, never again.
        let mut sideloaded = Advisor::new(start);
        let source = FakeSource { answer: Probe::Ineligible("developer signature".into()), calls: AtomicUsize::new(0) };
        assert_eq!(run_minutes(&mut sideloaded, Some(&source), start, 48 * 60), vec![10]);

        // A waiting update: no more checks, the question once quiet.
        let mut advisor = Advisor::new(start);
        let source = FakeSource { answer: waiting(), calls: AtomicUsize::new(0) };
        assert_eq!(run_minutes(&mut advisor, Some(&source), start, 24 * 60), vec![10]);
        assert_eq!(advisor.ready(), Some(Evidence::StoreQueue));
        assert!(advisor.prompt_due(start + MINUTE * 24 * 60));

        // Staging seen by Windows needs no check at all.
        let mut staged = Advisor::new(start);
        staged.observe(true, start);
        staged.staged();
        assert!(staged.prompt_due(start + QUIET_FOR));
        assert!(!staged.check_due(start + FIRST_CHECK_DELAY), "no check once an update waits");
    }

    #[test]
    fn without_a_source_nothing_is_ever_asked() {
        let start = Instant::now();
        let mut advisor = Advisor::new(start);
        assert!(run_minutes(&mut advisor, None, start, 72 * 60).is_empty());
        assert!(!advisor.prompt_due(start + MINUTE * 72 * 60));
    }

    #[test]
    fn a_restart_memo_tells_whether_the_update_applied() {
        let memo = restart_memo("1.2.3.0", 1_000_000);
        let applied = Some(AfterRestart::Applied { from: "1.2.3.0".to_string() });
        assert_eq!(after_restart(&memo, Some("1.2.4.0"), 1_000_010), applied);
        assert_eq!(after_restart(&memo, Some("1.2.3.0"), 1_000_010), Some(AfterRestart::NotApplied));
        assert_eq!(after_restart(&memo, None, 1_000_010), Some(AfterRestart::Unknown));
        assert_eq!(after_restart(&restart_memo("", 1_000_000), Some("1.2.3.0"), 1_000_010), Some(AfterRestart::Unknown));
        // Written over an hour ago: the app was started by hand later, not by the restart.
        assert_eq!(after_restart(&memo, Some("1.2.3.0"), 1_000_000 + MEMO_FRESH_FOR.as_secs() + 1), None);
        assert_eq!(after_restart(&memo, Some("1.2.3.0"), 1_000_000 + MEMO_FRESH_FOR.as_secs()), Some(AfterRestart::NotApplied));
        // From further ahead than a clock adjustment.
        assert_eq!(after_restart(&memo, Some("1.2.3.0"), 1_000_000 - 301), None);
        assert_eq!(after_restart(&memo, Some("1.2.3.0"), 1_000_000 - 300), Some(AfterRestart::NotApplied));
        for broken in ["", "1.2.3.0", "1.2.3.0\nsoon", "1.2.3.0\n-5\n"] {
            assert_eq!(after_restart(broken, Some("1.2.3.0"), 1_000_010), None, "{broken:?}");
        }
    }

    #[test]
    fn after_a_restart_the_question_waits_a_day() {
        let t0 = Instant::now();
        let mut advisor = Advisor::new(t0);
        advisor.snooze_after_restart(t0);
        advisor.observe(true, t0);
        // The Store is still asked, so the tray item can show what waits.
        assert!(advisor.check_due(t0 + FIRST_CHECK_DELAY));
        advisor.check_started(t0 + FIRST_CHECK_DELAY);
        advisor.check_finished(&waiting());
        assert_eq!(advisor.ready(), Some(Evidence::StoreQueue));
        assert!(!advisor.prompt_due(t0 + FIRST_CHECK_DELAY), "the restart question came back right after a restart for an update");
        assert!(!advisor.prompt_due(t0 + SNOOZE - Duration::from_secs(1)), "the restart question came back within a day");
        assert!(advisor.prompt_due(t0 + SNOOZE));
    }

    #[test]
    fn the_tray_thread_wakes_when_something_falls_due() {
        let start = Instant::now();
        let mut advisor = Advisor::new(start);
        assert_eq!(advisor.next_wake(start), None, "not observed quiet yet");
        advisor.observe(true, start);
        assert_eq!(advisor.next_wake(start), Some(FIRST_CHECK_DELAY), "the first check");
        advisor.check_started(start + FIRST_CHECK_DELAY);
        assert_eq!(advisor.next_wake(start + FIRST_CHECK_DELAY), None, "a check is out");
        advisor.check_finished(&Probe::NoAnswer("timeout".into()));
        assert_eq!(advisor.next_wake(start + FIRST_CHECK_DELAY), Some(CHECK_INTERVAL), "the next check");
        advisor.staged();
        assert_eq!(advisor.next_wake(start + FIRST_CHECK_DELAY), Some(Duration::ZERO), "the question is due now");
        advisor.prompt_shown();
        assert_eq!(advisor.next_wake(start + FIRST_CHECK_DELAY), None, "the question is on screen");
        advisor.answered(Answer::Later, start + FIRST_CHECK_DELAY);
        assert_eq!(advisor.next_wake(start + FIRST_CHECK_DELAY), Some(SNOOZE), "after Later");
    }

    #[test]
    fn quiet_means_no_recording_and_no_upload_moving() {
        let mut tracker = TrayTracker::new();
        assert!(quiet(&tracker.view()));
        tracker.apply(&upload("q", RecordingState::Queued));
        tracker.apply(&AppEvent::Warning(audio_pipeline::ipc::Warning {
            code: audio_pipeline::ipc::WarningCode::Offline,
            message: String::new(),
            at_ms: 0,
            active: true,
        }));
        assert_eq!(tracker.state(), TrayState::Offline);
        assert!(quiet(&tracker.view()), "uploads waiting for the network survive a restart");
        tracker.apply(&upload("f", RecordingState::Failed));
        assert!(quiet(&tracker.view()), "a parked upload survives a restart");
        tracker.apply(&upload("q", RecordingState::Uploading));
        assert!(!quiet(&tracker.view()), "an upload moving");
        tracker.apply(&upload("q", RecordingState::Uploaded));
        tracker.apply(&AppEvent::Status(status(Phase::Recording)));
        assert!(!quiet(&tracker.view()), "a recording");
    }
}

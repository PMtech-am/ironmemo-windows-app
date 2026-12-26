//! The writers that may stop answering (question 32, D118; AUDIO-POLICY.md §5): the encoder (segment files and their
//! outbox rows), the outbox (the speech spans of the analysis) and the free-space query of the recordings drive.
//!
//! * [`Handoff`]: the mixer's side of the bounded queue to the encoder or the analysis. While the queue is full the
//!   mixer waits as long as the consumer keeps taking messages (a busy moment, an unpaced test); once the consumer has
//!   taken nothing for the deadline, the queue counts as stalled: the audio it cannot take is dropped and counted
//!   without waiting, and reaches the consumer as one gap message in front of the next message it takes. A consumer
//!   that takes a message again has answered: the mixer waits for it like before.
//! * [`Progress`]: what a writer thread is doing, so the mixer sees how long it has been stuck.
//! * [`DiskWatch`]: `diskNotResponding` from the longest stuck writer, raised after the deadline and cleared once every
//!   writer has answered again for a while.
//! * [`SpaceProbe`]: the free space of the recordings drive, queried on a thread of its own with a bounded wait (a
//!   network share that went away can hold the query for a minute, and the mixer must keep taking capture).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::Change;
use crate::impls::util::{lock, samples_to_ms};
use crate::{Result, WarningCode};

/// Step of the wait for room in a full queue.
const OFFER_STEP: Duration = Duration::from_millis(1);
/// A free-space thread that has not even started the query after this long is starved of CPU (a loaded machine), not
/// held by the drive: the query's own wait counts from its start.
const PROBE_START_WAIT: Duration = Duration::from_secs(2);
/// Step of the wait for the free-space answer (the start of the query is seen by polling).
const PROBE_STEP: Duration = Duration::from_millis(5);

/// What a writer thread is doing, shared with the mixer.
#[derive(Debug)]
pub(crate) struct Progress {
    origin: Instant,
    /// Messages the consumer took from its queue.
    taken: AtomicU64,
    /// Start of the current piece of work (ns since `origin`, plus 1); 0 while waiting for work.
    busy_since: AtomicU64,
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

impl Progress {
    pub(crate) fn new() -> Self {
        Self { origin: Instant::now(), taken: AtomicU64::new(0), busy_since: AtomicU64::new(0) }
    }

    fn stamp(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX - 1).saturating_add(1)
    }

    /// A message was taken from the queue; the work on it starts now.
    pub(crate) fn took(&self) {
        self.taken.fetch_add(1, Ordering::SeqCst);
        self.busy_since.store(self.stamp(), Ordering::SeqCst);
    }

    /// Work starts; work already going on keeps its start.
    pub(crate) fn begin(&self) {
        let _ = self.busy_since.compare_exchange(0, self.stamp(), Ordering::SeqCst, Ordering::SeqCst);
    }

    /// The work goes on and has just made a step (one more frame written): its stuck time starts over.
    pub(crate) fn refresh(&self) {
        if self.busy_since.load(Ordering::SeqCst) != 0 {
            self.busy_since.store(self.stamp(), Ordering::SeqCst);
        }
    }

    /// Waiting for work again.
    pub(crate) fn idle(&self) {
        self.busy_since.store(0, Ordering::SeqCst);
    }

    pub(crate) fn taken(&self) -> u64 {
        self.taken.load(Ordering::SeqCst)
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.busy_since.load(Ordering::SeqCst) != 0
    }

    /// How long the current piece of work has been going on without a step (zero while waiting for work).
    pub(crate) fn stuck_for(&self, now: Instant) -> Duration {
        match self.busy_since.load(Ordering::SeqCst) {
            0 => Duration::ZERO,
            since => now.saturating_duration_since(self.origin + Duration::from_nanos(since - 1)),
        }
    }
}

/// How an offer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offer {
    /// The queue took the message.
    Taken,
    /// The queue is stalled: the message was dropped, its samples join the gap.
    Dropped,
    /// The consumer is gone.
    Gone,
}

/// The mixer's side of a bounded queue to a writer (see the module documentation).
pub(crate) struct Handoff<M> {
    /// Name of the queue in the log.
    name: &'static str,
    tx: SyncSender<M>,
    /// The consumer's progress.
    progress: Arc<Progress>,
    deadline: Duration,
    /// Samples dropped and not handed over yet.
    gap: u64,
    /// Samples dropped in the current outage (for the log).
    dropped: u64,
    /// The consumer's `taken` when the mixer last saw it move, and when.
    seen: (u64, Instant),
    /// Since when the queue counts as stalled, and the consumer's `taken` at that moment.
    stalled: Option<(Instant, u64)>,
}

impl<M> Handoff<M> {
    pub(crate) fn new(name: &'static str, tx: SyncSender<M>, progress: Arc<Progress>, deadline: Duration) -> Self {
        let seen = (progress.taken(), Instant::now());
        Self { name, tx, progress, deadline, gap: 0, dropped: 0, seen, stalled: None }
    }

    /// Offer `msg`, which carries `samples` of recorded audio (0 for a control message). A pending gap goes first, as
    /// `gap(samples)`. While the queue is full the call waits as long as the consumer takes messages; a stalled queue
    /// drops `msg` at once.
    pub(crate) fn offer(&mut self, msg: M, samples: u64, gap: impl Fn(u64) -> M) -> Offer {
        self.check_answered();
        let mut msg = msg;
        loop {
            if self.gap > 0 {
                match self.tx.try_send(gap(self.gap)) {
                    Ok(()) => {
                        self.gap = 0;
                        continue;
                    }
                    Err(TrySendError::Disconnected(_)) => return Offer::Gone,
                    Err(TrySendError::Full(_)) => {}
                }
            } else {
                match self.tx.try_send(msg) {
                    Ok(()) => return Offer::Taken,
                    Err(TrySendError::Disconnected(_)) => return Offer::Gone,
                    Err(TrySendError::Full(back)) => msg = back,
                }
            }
            if self.stalled.is_some() || !self.consumer_alive() {
                self.gap += samples;
                self.dropped += samples;
                return Offer::Dropped;
            }
            std::thread::sleep(OFFER_STEP);
        }
    }

    /// While the queue is full: whether the consumer took a message within the deadline. It has been stuck at least
    /// since the mixer last saw it move. When it is stuck that long, the queue counts as stalled from now on.
    fn consumer_alive(&mut self) -> bool {
        let now = Instant::now();
        let taken = self.progress.taken();
        if taken != self.seen.0 {
            self.seen = (taken, now);
            return true;
        }
        if now.saturating_duration_since(self.seen.1) < self.deadline {
            return true;
        }
        self.stalled = Some((now, taken));
        tracing::warn!(
            queue = self.name,
            waited_ms = self.deadline.as_millis() as u64,
            "the writer takes nothing: the disk is not answering; audio is dropped until it answers"
        );
        false
    }

    /// A stalled consumer that took a message since has answered again.
    fn check_answered(&mut self) {
        if let Some((_, at_stall)) = self.stalled {
            let taken = self.progress.taken();
            if taken != at_stall {
                tracing::warn!(
                    queue = self.name,
                    dropped_ms = samples_to_ms(self.dropped),
                    "the writer takes audio again after the disk did not answer"
                );
                self.stalled = None;
                self.dropped = 0;
                self.seen = (taken, Instant::now());
            }
        }
    }

    /// How long the consumer has not answered while its queue is stalled (zero otherwise), counted from the start of the
    /// wait that found it stuck.
    pub(crate) fn stalled_for(&mut self, now: Instant) -> Duration {
        self.check_answered();
        self.stalled.map_or(Duration::ZERO, |(since, _)| now.saturating_duration_since(since) + self.deadline)
    }

    /// Samples dropped and not handed over yet.
    #[cfg(test)]
    pub(crate) fn pending_gap(&self) -> u64 {
        self.gap
    }

    /// The sender and the samples dropped and not handed over yet (for the closer, which may wait).
    pub(crate) fn into_parts(self) -> (SyncSender<M>, u64) {
        (self.tx, self.gap)
    }
}

/// `diskNotResponding` (question 32): raised once a writer has not answered for `stall_after`, cleared once every
/// writer has answered (none stuck that long) for `clear_after`.
#[derive(Debug)]
pub(crate) struct DiskWatch {
    stall_after: Duration,
    clear_after: Duration,
    raised: bool,
    /// Since when every writer answers while the warning is shown.
    answering_since: Option<Instant>,
}

impl DiskWatch {
    pub(crate) fn new(stall_after: Duration, clear_after: Duration) -> Self {
        Self { stall_after, clear_after, raised: false, answering_since: None }
    }

    /// `stuck`: how long the writer stuck longest has not answered. Appends the change of the warning.
    pub(crate) fn update(&mut self, stuck: Duration, now: Instant, out: &mut Vec<Change>) {
        if stuck >= self.stall_after {
            self.answering_since = None;
            if !self.raised {
                self.raised = true;
                out.push(Change::Raise(WarningCode::DiskNotResponding));
            }
        } else if self.raised {
            let since = *self.answering_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= self.clear_after {
                self.raised = false;
                self.answering_since = None;
                out.push(Change::Clear(WarningCode::DiskNotResponding));
            }
        }
    }
}

/// What the free-space thread hands back.
#[derive(Default)]
struct ProbeShared {
    answer: Mutex<Option<Result<u64>>>,
    ready: Condvar,
    progress: Progress,
}

/// The free space of the recordings drive, queried on a thread of its own (see the module documentation).
pub(crate) struct SpaceProbe {
    tx: SyncSender<()>,
    shared: Arc<ProbeShared>,
}

impl SpaceProbe {
    /// Start the query thread; `query` is the platform's free-space call for the recordings folder. The thread is never
    /// joined: one stuck in the call ends by itself once the call returns (the request channel is gone by then).
    pub(crate) fn spawn(query: impl Fn() -> Result<u64> + Send + 'static) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let shared = Arc::new(ProbeShared::default());
        let theirs = Arc::clone(&shared);
        std::thread::Builder::new().name("im-disk-space".into()).spawn(move || {
            while rx.recv().is_ok() {
                theirs.progress.begin();
                let answer = query();
                // Stored before the thread counts as idle: an idle probe has no answer on its way.
                *lock(&theirs.answer) = Some(answer);
                theirs.progress.idle();
                theirs.ready.notify_all();
            }
        })?;
        Ok(Self { tx, shared })
    }

    /// The free space: an answer that came in after an earlier wait ran out, or a fresh one within `wait` of the start of
    /// the query (a thread that has not started it yet is waited for up to [`PROBE_START_WAIT`]). `None` while the last
    /// query still runs (the drive does not answer) or when the wait ran out.
    pub(crate) fn query(&self, wait: Duration) -> Option<Result<u64>> {
        let mut answer = lock(&self.shared.answer);
        if let Some(a) = answer.take() {
            return Some(a);
        }
        if self.shared.progress.is_busy() || self.tx.try_send(()).is_err() {
            return None;
        }
        let sent = Instant::now();
        let mut began: Option<Instant> = None;
        loop {
            if let Some(a) = answer.take() {
                return Some(a);
            }
            let now = Instant::now();
            if began.is_none() && self.shared.progress.is_busy() {
                began = Some(now);
            }
            let deadline = began.map_or(sent + PROBE_START_WAIT, |b| b + wait);
            if now >= deadline {
                return None;
            }
            let step = (deadline - now).min(PROBE_STEP);
            answer = self.shared.ready.wait_timeout(answer, step).map(|(g, _)| g).unwrap_or_else(|p| p.into_inner().0);
        }
    }

    /// How long the running query has not answered (zero while none runs).
    pub(crate) fn stuck_for(&self, now: Instant) -> Duration {
        self.shared.progress.stuck_for(now)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;

    use super::*;

    const DEADLINE: Duration = Duration::from_millis(200);

    /// A consumer of numbered messages that takes one each time it gets a go on `steps`.
    fn consumer(rx: Receiver<i64>, progress: Arc<Progress>, steps: Receiver<()>) -> std::thread::JoinHandle<Vec<i64>> {
        std::thread::spawn(move || {
            let mut got = Vec::new();
            while steps.recv().is_ok() {
                match rx.recv() {
                    Ok(v) => {
                        progress.took();
                        got.push(v);
                        progress.idle();
                    }
                    Err(_) => break,
                }
            }
            got.extend(rx.try_iter());
            got
        })
    }

    #[test]
    fn a_full_queue_waits_for_a_working_consumer_and_drops_once_it_stops_answering() {
        // Messages carry 10 samples each; a gap is sent as its negative sample count.
        let (tx, rx) = mpsc::sync_channel::<i64>(2);
        let progress = Arc::new(Progress::new());
        let (go, steps) = mpsc::channel::<()>();
        let worker = consumer(rx, Arc::clone(&progress), steps);
        let mut queue = Handoff::new("test", tx, Arc::clone(&progress), DEADLINE);
        let gap = |samples: u64| -(samples as i64);
        // The consumer takes one message every 20 ms: a full queue waits for it, nothing is lost.
        let feeder = std::thread::spawn({
            let go = go.clone();
            move || {
                for _ in 0..6 {
                    std::thread::sleep(Duration::from_millis(20));
                    let _ = go.send(());
                }
            }
        });
        for v in 1..=8 {
            assert_eq!(queue.offer(v, 10, gap), Offer::Taken, "message {v}");
        }
        feeder.join().expect("feeder");
        // The consumer stops answering: after the deadline (counted from its last take) the queue counts as stalled and
        // drops at once.
        let started = Instant::now();
        assert_eq!(queue.offer(9, 10, gap), Offer::Dropped);
        let waited = started.elapsed();
        assert!(waited >= DEADLINE / 2 && waited < DEADLINE * 5, "waited {waited:?} before dropping");
        let started = Instant::now();
        assert_eq!(queue.offer(10, 10, gap), Offer::Dropped);
        assert!(started.elapsed() < DEADLINE / 2, "a stalled queue never waits");
        assert_eq!(queue.pending_gap(), 20);
        assert!(queue.stalled_for(Instant::now()) >= DEADLINE);
        // It answers again (takes the two queued messages): the gap goes first, then the next message.
        for _ in 0..3 {
            go.send(()).expect("step");
        }
        assert!(wait_for(|| progress.taken() >= 8), "the consumer took the queued messages");
        assert_eq!(queue.stalled_for(Instant::now()), Duration::ZERO, "answered again");
        assert_eq!(queue.offer(11, 10, gap), Offer::Taken);
        assert_eq!(queue.pending_gap(), 0);
        drop(go);
        drop(queue);
        let got = worker.join().expect("consumer");
        assert_eq!(got, vec![1, 2, 3, 4, 5, 6, 7, 8, -20, 11], "the dropped samples arrive as one gap in their place");
    }

    #[test]
    fn a_control_message_is_dropped_without_a_gap_and_a_gone_consumer_is_reported() {
        let (tx, rx) = mpsc::sync_channel::<i64>(1);
        let progress = Arc::new(Progress::new());
        let mut queue = Handoff::new("test", tx, progress, Duration::from_millis(20));
        assert_eq!(queue.offer(1, 0, |s| -(s as i64)), Offer::Taken);
        assert_eq!(queue.offer(2, 0, |s| -(s as i64)), Offer::Dropped, "nobody takes anything");
        assert_eq!(queue.pending_gap(), 0, "a message without audio leaves no gap");
        drop(rx);
        assert_eq!(queue.offer(3, 10, |s| -(s as i64)), Offer::Gone);
        let (_, gap) = queue.into_parts();
        assert_eq!(gap, 0);
    }

    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        done()
    }

    #[test]
    fn progress_tells_how_long_a_writer_has_been_stuck() {
        let p = Progress::new();
        let t0 = Instant::now();
        assert_eq!(p.stuck_for(t0), Duration::ZERO, "waiting for work");
        p.took();
        std::thread::sleep(Duration::from_millis(30));
        let stuck = p.stuck_for(Instant::now());
        assert!(stuck >= Duration::from_millis(30), "{stuck:?}");
        p.begin();
        assert!(p.stuck_for(Instant::now()) >= Duration::from_millis(30), "begin keeps the start of work going on");
        p.refresh();
        assert!(p.stuck_for(Instant::now()) < Duration::from_millis(30), "a step starts the count over");
        p.idle();
        assert!(!p.is_busy());
        assert_eq!(p.stuck_for(Instant::now()), Duration::ZERO);
        assert_eq!(p.taken(), 1);
    }

    #[test]
    fn the_disk_warning_is_raised_after_the_deadline_and_cleared_after_writes_answer_again() {
        let mut watch = DiskWatch::new(Duration::from_secs(3), Duration::from_secs(5));
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut out = Vec::new();
        watch.update(Duration::from_secs(2), at(2), &mut out);
        assert!(out.is_empty(), "2 s without an answer is no outage yet");
        watch.update(Duration::from_secs(3), at(3), &mut out);
        assert_eq!(out, vec![Change::Raise(WarningCode::DiskNotResponding)]);
        watch.update(Duration::from_secs(9), at(9), &mut out);
        watch.update(Duration::ZERO, at(10), &mut out);
        watch.update(Duration::ZERO, at(14), &mut out);
        assert_eq!(out.len(), 1, "4 s of answers are not enough");
        watch.update(Duration::from_secs(4), at(14), &mut out);
        watch.update(Duration::ZERO, at(15), &mut out);
        watch.update(Duration::ZERO, at(19), &mut out);
        assert_eq!(out.len(), 1, "a new outage started the count over");
        watch.update(Duration::ZERO, at(20), &mut out);
        assert_eq!(out, vec![Change::Raise(WarningCode::DiskNotResponding), Change::Clear(WarningCode::DiskNotResponding)]);
    }

    #[test]
    fn the_free_space_query_answers_within_its_wait_or_is_skipped_while_it_hangs() {
        let (release, hang) = mpsc::channel::<()>();
        let hang = Mutex::new(hang);
        let calls = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&calls);
        let probe = SpaceProbe::spawn(move || {
            // The second call hangs until released, like a network share that went away.
            if counted.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = lock(&hang).recv();
            }
            Ok(42)
        })
        .expect("probe");
        assert!(matches!(probe.query(Duration::from_secs(10)), Some(Ok(42))), "a quick answer");
        let started = Instant::now();
        assert!(probe.query(Duration::from_millis(100)).is_none(), "the hanging query is given up on");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(probe.query(Duration::from_secs(10)).is_none(), "no new query while one hangs, and no wait");
        assert!(wait_for(|| probe.stuck_for(Instant::now()) >= Duration::from_millis(100)), "the hang is seen");
        release.send(()).expect("release");
        assert!(wait_for(|| probe.stuck_for(Instant::now()) == Duration::ZERO));
        assert!(matches!(probe.query(Duration::from_secs(10)), Some(Ok(42))), "the late answer is used");
        assert!(matches!(probe.query(Duration::from_secs(10)), Some(Ok(42))), "then a fresh one");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}

//! Mixer thread: two sources -> one 48 kHz stereo timeline (AUDIO-POLICY.md §3, docs/04 §6).
//!
//! Each source block is downmixed to mono, resampled to 48 kHz and placed at the capture position of its
//! timestamp (`timestamp_ns - start_ns` in 48 kHz samples). The next block normally continues where the
//! previous one ended; the timeline is re-anchored on an OS discontinuity, a rate change or a deviation of
//! more than 40 ms, and the gap is silence. Slow clock drift between a device and the monotonic clock is
//! measured over 10 s windows and corrected with a ratio adjustment of at most ±0.1 % once it exceeds
//! 20 ms. Audio is emitted up to the *frontier* — the position every live source has reached; a source
//! that delivers nothing for 1.5 s while the other runs 1.5 s ahead stops holding the frontier (its part
//! becomes silence) until it delivers again.
//!
//! Commands from the API carry the platform clock and take effect at that capture position: pause and
//! resume cut the paused range out of the recording, mute zeroes L, stop ends the recording once every
//! source has delivered up to the stop position (or after a 2 s grace). A stop also arrives as a flag in
//! [`SessionShared`], checked on every pass of the loop, so it never waits behind a full queue (D118).
//! Positions, levels and watchdogs count recorded samples. A gap without audio from any source longer than
//! [`MAX_GAP`] is cut out and published in [`SessionShared::gaps`] for the bookmark positions (D116).
//!
//! A device that is being retried after a loss ([`MixerMsg::Retrying`], or a microphone that was missing
//! at the start) does not hold the frontier; its channel is silence and its warning (`microphoneLost`, or
//! `sourceExited` for the remote side) stays active until it delivers again ([`MixerMsg::Reopened`]).
//! Blocks stamped far in the future of the platform clock (a broken device clock) are placed where the
//! source's previous block ended instead, so one bad timestamp cannot push a channel out of the timeline.
//!
//! Watchers (revision 2): the output conditions of the remote source ([`ConditionWatch`]: `outputMuted`,
//! `lowOutputVolume`, and the keep-sound minimum of a device-loopback channel sent to the analysis), clipping of the
//! microphone as the device delivers it ([`ClipWatch`]: `microphoneClipping`), and the disk ([`DiskWatch`]:
//! `diskNotResponding`). The mixer never waits for the disk (question 32): frames go to the encoder and the analysis
//! through [`super::disk::Handoff`], the free space is queried on a thread of its own ([`SpaceProbe`]), and at the end
//! the capture devices are released at once and the last writes are left to the closer ([`super::close`]).

use std::collections::{HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::analysis::{remote_minimum_rms, AnaMsg, AnalysisHandle};
use super::clipping::ClipWatch;
use super::close::{self, Completion};
use super::conditions::{keep_sound_lowering_db, ConditionWatch};
use super::disk::{DiskWatch, Offer, Progress, SpaceProbe};
use super::encoder::{EncMsg, EncoderHandle};
use super::fold::MicFold;
use super::source::SourceHandle;
use super::{cut_before, Change, Command, MixerMsg, Reporter, Role, SessionShared, SharedOutbox, StopReason, Timing, WritingGuard};
use crate::impls::resample::RubatoResampler;
use crate::impls::util::{lock, position_of, samples_to_ms};
use crate::{
    AppEvent, AudioBlock, AudioPlatform, EngineConfig, Levels, Resampler, Result, SourceConditions, SourceHealth, SourceKind, WarningCode,
    DURATION_WARNING_LEAD_SECS, LEVELS_EVENT_HZ, LOW_DISK_STOP_BYTES, LOW_DISK_WARN_BYTES, OPUS_FRAME_SAMPLES, PIPELINE_SAMPLE_RATE,
};

const RATE: i64 = PIPELINE_SAMPLE_RATE as i64;
const RATE_U: u64 = PIPELINE_SAMPLE_RATE as u64;
/// Wait this long for the next message.
const TICK: Duration = Duration::from_millis(10);
/// Messages handled between two emission passes.
const DRAIN_BATCH: usize = 64;
/// Emit at most this many samples per step (100 ms).
const CHUNK: i64 = 4_800;
/// Interleaved length of one Opus frame.
const FRAME_LEN: usize = OPUS_FRAME_SAMPLES * 2;
/// One `Levels` event per this many recorded samples (15 Hz).
const LEVEL_WINDOW: usize = (PIPELINE_SAMPLE_RATE / LEVELS_EVENT_HZ) as usize;
/// Re-anchor a source when its blocks deviate more than 40 ms from the expected position.
const REALIGN: i64 = RATE * 40 / 1_000;
/// Drift measurement window (10 s of output).
const DRIFT_WINDOW: f64 = 10.0 * RATE as f64;
/// Start correcting drift above 20 ms of mean deviation.
const DRIFT_ENGAGE: f64 = RATE as f64 * 0.020;
/// Largest ratio adjustment for drift (±0.1 %).
const DRIFT_MAX: f64 = 0.001;
/// A source more than this far behind the others stops holding the frontier when it reports
/// [`MixerMsg::Idle`] (read, but no audio for 1.5 s) ...
const STALL_SAMPLES: i64 = RATE * 3 / 2;
/// ... or when its thread has sent nothing at all for this long (a hung driver call). A thread that is
/// merely starved of CPU never reports idle, so unpaced runs stay deterministic under load.
const HANG_WALL: Duration = Duration::from_secs(10);
/// After Stop, wait at most this long for the sources to reach the stop position.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// A source whose input reached the stop position within 1 ms counts as complete.
const STOP_TOLERANCE: i64 = RATE / 1_000;
/// Gaps without audio from any source longer than this are cut out like a pause (system sleep).
const MAX_GAP: i64 = 120 * RATE;
/// `deviceChanged` stays active this long (recorded samples).
const DEVICE_CHANGED_HOLD: u64 = 5 * RATE_U;
/// Wait at most this long for the capture threads to end after Stop.
const END_WAIT: Duration = Duration::from_secs(3);
/// A block whose timestamp lies more than this ahead of the platform clock has a broken timestamp. Real
/// blocks are stamped in the past; unpaced synthetic sources run at most 0.5 s ahead of the slowest one.
const FUTURE_SLACK: i64 = 2 * RATE;
/// How long the once-a-second free-space check waits for the answer once the query runs (a query thread still waiting
/// for the CPU is given longer, [`SpaceProbe::query`]). A drive that answers takes microseconds; one that does not is
/// not asked again until it has answered (the query thread is seen stuck meanwhile, a late answer is used next time).
const SPACE_WAIT: Duration = Duration::from_millis(250);
/// Step of the mixer's watch over the closer at the end.
const CLOSE_STEP: Duration = Duration::from_millis(10);

/// Initial parameters of one track.
pub(crate) struct TrackInit {
    pub gen: u32,
    pub label: String,
    /// What the source captures (the keep-sound minimum follows the conditions of a device loopback only).
    pub kind: SourceKind,
    pub rate: u32,
    /// The device could not be opened; its thread keeps trying ([`super::source::spawn_waiting`]).
    pub lost: bool,
}

/// Everything the mixer thread owns.
pub(crate) struct Setup {
    pub platform: Arc<dyn AudioPlatform>,
    pub outbox: SharedOutbox,
    pub reporter: Arc<Reporter>,
    pub shared: Arc<SessionShared>,
    pub rx: Receiver<MixerMsg>,
    pub config: EngineConfig,
    pub timing: Timing,
    pub recording_id: String,
    pub dir: PathBuf,
    pub start_ns: u64,
    pub sources: Vec<SourceHandle>,
    pub mic: Option<TrackInit>,
    pub remote: TrackInit,
    pub encoder: EncoderHandle,
    pub analysis: AnalysisHandle,
    /// Busy while the analysis's spans wait for the outbox.
    pub outbox_progress: Arc<Progress>,
    pub writing: WritingGuard,
}

/// Thread body: mix until stopped, then release the capture devices and hand the end to the closer, which publishes the
/// outcome.
pub(crate) fn run(setup: Setup) {
    let mut mixer = Mixer::new(setup);
    let reason = match std::panic::catch_unwind(AssertUnwindSafe(|| mixer.mix_loop())) {
        Ok(reason) => reason,
        Err(_) => {
            tracing::error!("mixer loop panicked");
            StopReason::Failed("internal error while mixing".into())
        }
    };
    mixer.finish(reason);
}

// ---------------------------------------------------------------------------------------------
// Track buffers
// ---------------------------------------------------------------------------------------------

struct Chunk {
    start: i64,
    data: Vec<f32>,
    head: usize,
}

impl Chunk {
    fn begin(&self) -> i64 {
        self.start + self.head as i64
    }

    fn end(&self) -> i64 {
        self.start + self.data.len() as i64
    }
}

/// Resampled mono audio of one source by capture position; positions without data read as silence.
struct TrackBuf {
    chunks: VecDeque<Chunk>,
    /// Coverage: positions below `end` are decided (audio or a gap of silence).
    end: i64,
}

impl TrackBuf {
    fn new(start: i64) -> Self {
        Self { chunks: VecDeque::new(), end: start }
    }

    /// Append `data` at `pos`, dropping what lies below `lower` (already emitted or before this source's
    /// window), below the end of existing data, or at/after `upper`.
    fn push(&mut self, pos: i64, data: &[f32], lower: i64, upper: Option<i64>) {
        let mut pos = pos;
        let mut data = data;
        if let Some(up) = upper {
            if pos >= up {
                return;
            }
            let keep = usize::try_from(up - pos).unwrap_or(usize::MAX).min(data.len());
            data = &data[..keep];
        }
        let floor = lower.max(self.chunks.back().map_or(i64::MIN, Chunk::end));
        if pos < floor {
            let skip = usize::try_from(floor - pos).unwrap_or(usize::MAX);
            if skip >= data.len() {
                return;
            }
            data = &data[skip..];
            pos = floor;
        }
        if data.is_empty() {
            return;
        }
        let new_end = pos + data.len() as i64;
        match self.chunks.back_mut() {
            Some(last) if last.end() == pos => last.data.extend_from_slice(data),
            _ => self.chunks.push_back(Chunk { start: pos, data: data.to_vec(), head: 0 }),
        }
        self.end = self.end.max(new_end);
    }

    /// First position >= `pos` that holds audio.
    fn first_data_from(&self, pos: i64) -> Option<i64> {
        self.chunks.iter().find(|c| c.end() > pos).map(|c| c.begin().max(pos))
    }

    /// Fill `out` with positions `[from, from + out.len())` (silence where there is no audio) and drop them.
    fn read(&mut self, from: i64, out: &mut [f32]) {
        out.fill(0.0);
        let to = from + out.len() as i64;
        for c in &self.chunks {
            let (b, e) = (c.begin(), c.end());
            if b >= to {
                break;
            }
            let s = b.max(from);
            let t = e.min(to);
            if s < t {
                let src = c.head + (s - b) as usize;
                let len = (t - s) as usize;
                out[(s - from) as usize..(s - from) as usize + len].copy_from_slice(&c.data[src..src + len]);
            }
        }
        self.discard_before(to);
    }

    fn discard_before(&mut self, pos: i64) {
        while let Some(c) = self.chunks.front_mut() {
            if c.end() <= pos {
                self.chunks.pop_front();
                continue;
            }
            if c.begin() < pos {
                c.head += (pos - c.begin()) as usize;
                if c.head >= 1 << 16 && c.head * 2 >= c.data.len() {
                    c.data.drain(..c.head);
                    c.start += c.head as i64;
                    c.head = 0;
                }
            }
            break;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Feeds: placement, resampling, drift
// ---------------------------------------------------------------------------------------------

struct Feed {
    rate: u32,
    resampler: Option<RubatoResampler>,
    /// Capture position of the first output sample since the last re-anchor.
    anchor: i64,
    /// Output samples placed since the anchor.
    produced: i64,
    /// Output samples the input since the anchor should have produced.
    expected: f64,
    /// Capture position of the end of the last input block.
    input_end: i64,
    factor: f64,
    engaged: bool,
    drift_sum: f64,
    drift_n: u32,
    drift_span: f64,
    aligned: bool,
    /// Microphone only: how its channels become mono (D52); other sources are averaged.
    fold: Option<MicFold>,
    mono: Vec<f32>,
    out: Vec<f32>,
}

impl Feed {
    fn new(start: i64) -> Self {
        Self {
            rate: 0,
            resampler: None,
            anchor: start,
            produced: 0,
            expected: 0.0,
            input_end: start,
            factor: 1.0,
            engaged: false,
            drift_sum: 0.0,
            drift_n: 0,
            drift_span: 0.0,
            aligned: false,
            fold: None,
            mono: Vec::new(),
            out: Vec::new(),
        }
    }

    /// Where the next block continues the current alignment (`None` before the first block or after a
    /// flush).
    fn continuation(&self) -> Option<i64> {
        self.aligned.then(|| self.anchor + self.expected.round() as i64)
    }

    fn push(&mut self, block: &AudioBlock, pos: i64, buf: &mut TrackBuf, lower: i64, upper: Option<i64>) -> Result<()> {
        let frames = block.frames();
        if frames == 0 || block.sample_rate == 0 {
            return Ok(());
        }
        let ch = usize::from(block.channels);
        self.mono.clear();
        // A NaN or infinity from a broken driver would poison the resampler and the encoder state for the
        // rest of the recording: such samples become silence.
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        if ch == 1 {
            self.mono.extend(block.samples[..frames].iter().copied().map(finite));
        } else if let Some(fold) = self.fold.as_mut() {
            if block.flags.discontinuity || block.sample_rate != self.rate {
                fold.reset();
            }
            fold.fold(&block.samples[..frames * ch], ch, block.sample_rate, &mut self.mono);
        } else {
            let scale = 1.0 / ch as f32;
            self.mono.extend(block.samples.chunks_exact(ch).map(|f| f.iter().copied().map(finite).sum::<f32>() * scale));
        }
        let ratio = f64::from(PIPELINE_SAMPLE_RATE) / f64::from(block.sample_rate);
        let deviation = pos - (self.anchor + self.expected.round() as i64);
        let realign = !self.aligned || block.flags.discontinuity || block.sample_rate != self.rate || deviation.abs() > REALIGN;
        if realign {
            self.flush(buf, lower, upper)?;
            if self.resampler.is_none() || block.sample_rate != self.rate {
                self.resampler = Some(RubatoResampler::new(block.sample_rate, PIPELINE_SAMPLE_RATE, 1)?);
                self.factor = 1.0;
                self.engaged = false;
            }
            self.rate = block.sample_rate;
            self.anchor = pos;
            self.produced = 0;
            self.expected = 0.0;
            self.drift_sum = 0.0;
            self.drift_n = 0;
            self.drift_span = 0.0;
            self.aligned = true;
        } else {
            self.drift_sum += deviation as f64;
            self.drift_n += 1;
        }
        let Some(resampler) = self.resampler.as_mut() else {
            return Ok(());
        };
        self.out.clear();
        resampler.process(&self.mono, &mut self.out)?;
        buf.push(self.anchor + self.produced, &self.out, lower, upper);
        self.produced += self.out.len() as i64;
        let span = frames as f64 * ratio * self.factor;
        self.expected += span;
        self.input_end = pos + (frames as f64 * ratio).round() as i64;
        self.drift_span += span;
        if self.drift_span >= DRIFT_WINDOW {
            if self.drift_n > 0 {
                let mean = self.drift_sum / f64::from(self.drift_n);
                if self.engaged || mean.abs() > DRIFT_ENGAGE {
                    self.engaged = true;
                    // Positive deviation: blocks arrive later than placed, so stretch (more output per input).
                    let factor = (1.0 + mean / DRIFT_WINDOW).clamp(1.0 - DRIFT_MAX, 1.0 + DRIFT_MAX);
                    if (factor - self.factor).abs() > 1e-7 {
                        resampler.set_ratio_adjust(factor)?;
                        self.factor = factor;
                        tracing::debug!(factor, mean_deviation = mean, "clock drift correction");
                    }
                }
            }
            self.drift_sum = 0.0;
            self.drift_n = 0;
            self.drift_span = 0.0;
        }
        Ok(())
    }

    /// Emit the resampler tail of the current alignment; the next block re-anchors.
    fn flush(&mut self, buf: &mut TrackBuf, lower: i64, upper: Option<i64>) -> Result<()> {
        if !self.aligned {
            return Ok(());
        }
        self.aligned = false;
        if let Some(resampler) = self.resampler.as_mut() {
            self.out.clear();
            resampler.flush(&mut self.out)?;
            buf.push(self.anchor + self.produced, &self.out, lower, upper);
            self.produced += self.out.len() as i64;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrackState {
    /// Open, no audio yet.
    Waiting,
    /// Delivering.
    Live,
    /// Silent for too long while the other source runs ahead, or its device is being retried; does not
    /// hold the frontier.
    Stalled,
    /// Gone (lost or stopped).
    Ended,
}

struct Track {
    role: Role,
    gen: u32,
    label: String,
    kind: SourceKind,
    feed: Feed,
    buf: TrackBuf,
    state: TrackState,
    /// Last message of any kind from this source's thread.
    last_msg: Instant,
    /// The source reported that it delivers nothing.
    idle: bool,
    /// The device is gone and its thread keeps trying to reopen it.
    lost: bool,
    /// A block with a broken (far-future) timestamp was already logged.
    bad_clock_logged: bool,
    os_rate: u32,
    min_pos: i64,
    max_pos: Option<i64>,
}

impl Track {
    fn new(role: Role, gen: u32, label: String, kind: SourceKind, rate: u32, start: i64) -> Self {
        let mut feed = Feed::new(start);
        if role == Role::Mic {
            feed.fold = Some(MicFold::default());
        }
        Self {
            role,
            gen,
            label,
            kind,
            feed,
            buf: TrackBuf::new(start),
            state: TrackState::Waiting,
            last_msg: Instant::now(),
            idle: false,
            lost: false,
            bad_clock_logged: false,
            os_rate: rate,
            min_pos: start,
            max_pos: None,
        }
    }

    fn from_init(role: Role, init: TrackInit, start: i64) -> Self {
        let mut track = Self::new(role, init.gen, init.label, init.kind, init.rate, start);
        if init.lost {
            track.lost = true;
            track.state = TrackState::Stalled;
        }
        track
    }

    fn blocking(&self) -> bool {
        matches!(self.state, TrackState::Waiting | TrackState::Live)
    }

    /// `clock` is the capture position of the platform clock when the block arrived.
    fn on_block(&mut self, block: &AudioBlock, start_ns: u64, emitted: i64, clock: i64) {
        if self.state == TrackState::Ended {
            return;
        }
        self.last_msg = Instant::now();
        if block.frames() == 0 || block.sample_rate == 0 {
            // Carries no audio: neither proof of life nor a position.
            return;
        }
        if self.state == TrackState::Stalled {
            tracing::info!(role = ?self.role, source = %self.label, "capture source delivers again");
        }
        self.idle = false;
        self.lost = false;
        self.state = TrackState::Live;
        self.os_rate = block.sample_rate;
        let mut pos = position_of(block.timestamp_ns, start_ns);
        if pos > clock.saturating_add(FUTURE_SLACK) {
            if !self.bad_clock_logged {
                self.bad_clock_logged = true;
                tracing::warn!(role = ?self.role, ahead_ms = (pos - clock) * 1_000 / RATE, "capture block stamped in the future; placed after the previous block");
            }
            pos = self.feed.continuation().unwrap_or(clock);
        }
        let lower = self.min_pos.max(emitted);
        if let Err(e) = self.feed.push(block, pos, &mut self.buf, lower, self.max_pos) {
            tracing::warn!(role = ?self.role, error = %e, "could not place a capture block");
        }
    }

    /// The device is gone and being retried: the channel stops holding the frontier until it delivers.
    fn mark_lost(&mut self, emitted: i64) {
        if self.state == TrackState::Ended {
            return;
        }
        self.flush_feed(emitted);
        self.lost = true;
        self.idle = false;
        self.state = TrackState::Stalled;
    }

    fn flush_feed(&mut self, emitted: i64) {
        let lower = self.min_pos.max(emitted);
        if let Err(e) = self.feed.flush(&mut self.buf, lower, self.max_pos) {
            tracing::warn!(role = ?self.role, error = %e, "could not flush a resampler");
        }
    }

    fn end(&mut self, emitted: i64) {
        if self.state != TrackState::Ended {
            self.flush_feed(emitted);
            self.state = TrackState::Ended;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Levels
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct LevelMeter {
    n: usize,
    sum_l: f64,
    sum_r: f64,
    peak_l: f32,
    peak_r: f32,
}

fn db(x: f32) -> f32 {
    if x.is_finite() && x > 0.0 {
        (20.0 * x.log10()).max(-100.0)
    } else {
        -100.0
    }
}

impl LevelMeter {
    fn add(&mut self, l: &[f32], r: &[f32], reporter: &Reporter) {
        for (a, b) in l.iter().zip(r) {
            self.sum_l += f64::from(a * a);
            self.sum_r += f64::from(b * b);
            self.peak_l = self.peak_l.max(a.abs());
            self.peak_r = self.peak_r.max(b.abs());
            self.n += 1;
            if self.n == LEVEL_WINDOW {
                let n = self.n as f64;
                reporter.emit(AppEvent::Levels(Levels {
                    me_rms_db: db((self.sum_l / n).sqrt() as f32),
                    me_peak_db: db(self.peak_l),
                    them_rms_db: db((self.sum_r / n).sqrt() as f32),
                    them_peak_db: db(self.peak_r),
                }));
                *self = Self::default();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Mixer
// ---------------------------------------------------------------------------------------------

/// Commands that take effect at a capture position.
#[derive(Debug, Clone, Copy)]
enum Positional {
    Pause,
    Resume,
    Mute(bool),
}

struct Mixer {
    platform: Arc<dyn AudioPlatform>,
    outbox: SharedOutbox,
    reporter: Arc<Reporter>,
    shared: Arc<SessionShared>,
    rx: Receiver<MixerMsg>,
    config: EngineConfig,
    timing: Timing,
    recording_id: String,
    dir: PathBuf,
    start_ns: u64,
    sources: Vec<SourceHandle>,
    ended: HashSet<(u8, u32)>,
    mic: Option<Track>,
    remote: Track,
    retiring: Option<(Track, i64)>,
    encoder: Option<EncoderHandle>,
    analysis: Option<AnalysisHandle>,
    /// Next capture position to emit.
    f: i64,
    recorded: u64,
    paused: bool,
    muted: bool,
    pending: Vec<(i64, Positional)>,
    /// Pause intervals (and skipped gaps) as capture positions, for mapping source positions to warnings.
    cuts: Vec<(i64, Option<i64>)>,
    stop_at: Option<i64>,
    stop_since: Option<Instant>,
    flushed: bool,
    auto_stop: Option<StopReason>,
    frame: Vec<f32>,
    l: Vec<f32>,
    r: Vec<f32>,
    levels: LevelMeter,
    next_status: u64,
    next_disk: u64,
    max_samples: u64,
    lead_samples: u64,
    soon_raised: bool,
    device_changed_until: Option<u64>,
    exclusive_role: Option<Role>,
    /// Pause and mute as the API set them (the recording keeps no microphone audio meanwhile: no clipping hint).
    cmd_paused: bool,
    cmd_muted: bool,
    /// `outputMuted` and `lowOutputVolume` of the current remote source.
    conditions: ConditionWatch,
    /// Last output conditions of the current remote source.
    remote_conditions: Option<SourceConditions>,
    /// Keep-sound minimum (RMS) of the remote channel the analysis should use, and whether it still has to get it.
    remote_minimum: f64,
    remote_minimum_due: bool,
    clipping: ClipWatch,
    disk: DiskWatch,
    /// What the encoder thread does (busy inside a write that does not return).
    encoder_progress: Arc<Progress>,
    /// Busy while the analysis's spans wait for the outbox.
    outbox_progress: Arc<Progress>,
    /// The free-space query thread (`None` when it could not be started: the query runs here).
    space: Option<SpaceProbe>,
    /// Device rates of the last frame (for the gap the closer hands to the encoder).
    last_rates: (u32, u32),
    /// Changes of the watchers, applied right away.
    changes: Vec<Change>,
    /// Keeps the repair away from this recording; handed to the closer.
    writing: Option<WritingGuard>,
}

fn role_key(role: Role) -> u8 {
    match role {
        Role::Mic => 0,
        Role::Remote => 1,
    }
}

/// Warning shown while the device of `role` is gone.
fn lost_warning(role: Role) -> WarningCode {
    match role {
        Role::Mic => WarningCode::MicrophoneLost,
        Role::Remote => WarningCode::SourceExited,
    }
}

impl Mixer {
    fn new(s: Setup) -> Self {
        let max_samples = u64::from(s.config.max_duration_minutes) * 60 * RATE_U;
        let space = {
            let platform = Arc::clone(&s.platform);
            let dir = s.dir.clone();
            match SpaceProbe::spawn(move || platform.free_disk_bytes(&dir)) {
                Ok(probe) => Some(probe),
                Err(e) => {
                    tracing::warn!(error = %e, "the free-space thread could not be started; the mixer asks the drive itself");
                    None
                }
            }
        };
        Self {
            mic: s.mic.map(|m| Track::from_init(Role::Mic, m, 0)),
            remote: Track::from_init(Role::Remote, s.remote, 0),
            encoder_progress: Arc::clone(&s.encoder.progress),
            outbox_progress: s.outbox_progress,
            space,
            disk: DiskWatch::new(s.timing.disk_stall_after, s.timing.disk_clear_after),
            writing: Some(s.writing),
            platform: s.platform,
            outbox: s.outbox,
            reporter: s.reporter,
            shared: s.shared,
            rx: s.rx,
            config: s.config,
            timing: s.timing,
            recording_id: s.recording_id,
            dir: s.dir,
            start_ns: s.start_ns,
            sources: s.sources,
            ended: HashSet::new(),
            retiring: None,
            encoder: Some(s.encoder),
            analysis: Some(s.analysis),
            f: 0,
            recorded: 0,
            paused: false,
            muted: false,
            pending: Vec::new(),
            cuts: Vec::new(),
            stop_at: None,
            stop_since: None,
            flushed: false,
            auto_stop: None,
            frame: Vec::with_capacity(FRAME_LEN),
            l: Vec::new(),
            r: Vec::new(),
            levels: LevelMeter::default(),
            next_status: RATE_U,
            next_disk: RATE_U,
            max_samples,
            lead_samples: u64::from(DURATION_WARNING_LEAD_SECS) * RATE_U,
            soon_raised: false,
            device_changed_until: None,
            exclusive_role: None,
            cmd_paused: false,
            cmd_muted: false,
            conditions: ConditionWatch::default(),
            remote_conditions: None,
            remote_minimum: remote_minimum_rms(0.0),
            remote_minimum_due: false,
            clipping: ClipWatch::default(),
            last_rates: (0, 0),
            changes: Vec::new(),
        }
    }

    fn mix_loop(&mut self) -> StopReason {
        loop {
            match self.rx.recv_timeout(TICK) {
                Ok(msg) => {
                    self.handle(msg);
                    for _ in 0..DRAIN_BATCH {
                        match self.rx.try_recv() {
                            Ok(msg) => self.handle(msg),
                            Err(_) => break,
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // Every sender is gone (the engine was dropped): finish what was captured.
                    let at = self.f;
                    self.request_stop(at);
                    std::thread::sleep(TICK);
                }
            }
            self.check_stop_request();
            if let Some(reason) = self.auto_stop.take() {
                return reason;
            }
            if self.encoder.as_ref().is_some_and(|e| e.failed.load(Ordering::SeqCst)) {
                return StopReason::Failed("could not write the recording to disk".into());
            }
            self.watch_disk();
            self.update_stalls();
            if self.stop_at.is_some() && !self.flushed && self.stop_ready() {
                self.flush_all();
                self.flushed = true;
            }
            if let Err(reason) = self.emit() {
                return reason;
            }
            if self.flushed && self.stop_at.is_some_and(|p| self.f >= p) {
                return StopReason::User;
            }
        }
    }

    // ----- messages --------------------------------------------------------------------------

    fn track_mut(&mut self, role: Role, gen: u32) -> Option<&mut Track> {
        match role {
            Role::Mic => self.mic.as_mut().filter(|t| t.gen == gen),
            Role::Remote => {
                if self.remote.gen == gen {
                    Some(&mut self.remote)
                } else {
                    self.retiring.as_mut().map(|(t, _)| t).filter(|t| t.gen == gen)
                }
            }
        }
    }

    fn is_current(&self, role: Role, gen: u32) -> bool {
        match role {
            Role::Mic => self.mic.as_ref().is_some_and(|t| t.gen == gen),
            Role::Remote => self.remote.gen == gen,
        }
    }

    fn handle(&mut self, msg: MixerMsg) {
        match msg {
            MixerMsg::Block { role, gen, block } => {
                if role == Role::Mic && self.is_current(Role::Mic, gen) {
                    // Clipping happens before the app (microphone gain, converter): the samples as the device delivered them.
                    let kept = !self.cmd_paused && !self.cmd_muted;
                    self.clipping.block(&block.samples, usize::from(block.channels), block.sample_rate, kept, &mut self.changes);
                    if !self.changes.is_empty() {
                        let at = samples_to_ms(self.recorded_at_ns(block.timestamp_ns));
                        self.apply_changes(at);
                    }
                }
                let (start_ns, emitted) = (self.start_ns, self.f);
                let clock = position_of(self.platform.now_ns(), start_ns);
                if let Some(track) = self.track_mut(role, gen) {
                    track.on_block(&block, start_ns, emitted, clock);
                }
            }
            MixerMsg::Conditions { gen, conditions, at_ns } => {
                if self.is_current(Role::Remote, gen) {
                    if let Some(track) = self.track_mut(Role::Remote, gen) {
                        track.last_msg = Instant::now();
                    }
                    self.conditions.update(&conditions, at_ns, &mut self.changes);
                    if !self.changes.is_empty() {
                        let at = samples_to_ms(self.recorded_at_ns(at_ns));
                        self.apply_changes(at);
                    }
                    self.remote_conditions = Some(conditions);
                    self.update_remote_minimum();
                }
            }
            MixerMsg::Health { role, gen, health, at_ns } => {
                if let Some(track) = self.track_mut(role, gen) {
                    track.last_msg = Instant::now();
                }
                self.on_health(role, gen, health, at_ns);
            }
            MixerMsg::Idle { role, gen } => {
                if let Some(track) = self.track_mut(role, gen) {
                    track.last_msg = Instant::now();
                    track.idle = true;
                }
            }
            MixerMsg::BluetoothMic { gen, at_ns, active } => {
                if self.is_current(Role::Mic, gen) {
                    let at = samples_to_ms(self.recorded_at_ns(at_ns));
                    if active {
                        self.reporter.raise(
                            WarningCode::BluetoothMic,
                            "The microphone now records a Bluetooth headset in hands-free mode (narrowband audio).",
                            at,
                        );
                    } else {
                        self.reporter.clear(WarningCode::BluetoothMic, at);
                    }
                }
            }
            MixerMsg::Reopened { role, gen, at_ns } => {
                let mut was_lost = false;
                if let Some(track) = self.track_mut(role, gen) {
                    track.last_msg = Instant::now();
                    was_lost = track.lost;
                }
                if self.is_current(role, gen) {
                    let at = self.recorded_at_ns(at_ns);
                    if was_lost {
                        tracing::info!(role = ?role, "capture device is back");
                        self.reporter.clear(lost_warning(role), samples_to_ms(at));
                    }
                    self.reporter.raise(WarningCode::DeviceChanged, "An audio device changed; capture was reopened.", samples_to_ms(at));
                    self.device_changed_until = Some(at.max(self.recorded) + DEVICE_CHANGED_HOLD);
                }
            }
            MixerMsg::Retrying { role, gen, reason, at_ns, warn } => {
                let emitted = self.f;
                if let Some(track) = self.track_mut(role, gen) {
                    track.last_msg = Instant::now();
                    track.mark_lost(emitted);
                }
                tracing::warn!(role = ?role, reason = %reason, "capture device lost; retrying until it is back");
                if role == Role::Remote && self.is_current(role, gen) {
                    self.forget_conditions(samples_to_ms(self.recorded_at_ns(at_ns)));
                }
                if warn && self.is_current(role, gen) {
                    let at = samples_to_ms(self.recorded_at_ns(at_ns));
                    let message = match role {
                        Role::Mic => "The microphone disappeared; the remote side keeps recording until it is back.",
                        Role::Remote => "The output device disappeared; the microphone keeps recording until it is back.",
                    };
                    self.reporter.raise(lost_warning(role), message, at);
                }
            }
            MixerMsg::Lost { role, gen, reason, at_ns } => {
                self.ended.insert((role_key(role), gen));
                let current = self.is_current(role, gen);
                let emitted = self.f;
                if let Some(track) = self.track_mut(role, gen) {
                    track.end(emitted);
                }
                tracing::warn!(role = ?role, reason = %reason, "capture source lost");
                if current {
                    let at = samples_to_ms(self.recorded_at_ns(at_ns));
                    if role == Role::Remote {
                        self.forget_conditions(at);
                    }
                    match role {
                        Role::Mic => {
                            self.reporter.raise(
                                WarningCode::MicrophoneLost,
                                "The microphone disappeared; the remote side keeps recording.",
                                at,
                            );
                        }
                        Role::Remote => {
                            self.reporter.raise(
                                WarningCode::SourceExited,
                                "The remote audio source stopped; the microphone keeps recording.",
                                at,
                            );
                        }
                    }
                }
            }
            MixerMsg::Ended { role, gen } => {
                self.ended.insert((role_key(role), gen));
                let emitted = self.f;
                if let Some(track) = self.track_mut(role, gen) {
                    track.end(emitted);
                }
            }
            MixerMsg::Command { at_ns, cmd } => self.command(at_ns, cmd),
        }
    }

    fn on_health(&mut self, role: Role, gen: u32, health: SourceHealth, at_ns: u64) {
        if !self.is_current(role, gen) {
            return;
        }
        let at = samples_to_ms(self.recorded_at_ns(at_ns));
        match health {
            SourceHealth::Ok => {
                if self.exclusive_role == Some(role) {
                    self.reporter.clear(WarningCode::ExclusiveMode, at);
                    self.exclusive_role = None;
                }
                if role == Role::Remote {
                    self.reporter.clear(WarningCode::SourceSilentWhilePlaying, at);
                }
            }
            SourceHealth::TargetExited => {
                if role == Role::Remote {
                    self.reporter.raise(WarningCode::SourceExited, "The captured application exited; the microphone keeps recording.", at);
                }
            }
            SourceHealth::ExclusiveMode => {
                if self.reporter.raise(WarningCode::ExclusiveMode, "Another application holds the audio device exclusively.", at) {
                    self.exclusive_role = Some(role);
                }
            }
            SourceHealth::ProtectedAudioSuspected => {
                if role == Role::Remote {
                    self.reporter.raise(
                        WarningCode::SourceSilentWhilePlaying,
                        "The application plays sound but the capture is silent; record the system output instead.",
                        at,
                    );
                }
            }
            SourceHealth::DeviceLost | SourceHealth::Failed(_) => {}
        }
    }

    fn command(&mut self, at_ns: u64, cmd: Command) {
        let pos = position_of(at_ns, self.start_ns).max(0).max(self.f);
        match cmd {
            Command::Stop => self.request_stop(pos),
            Command::SwitchRemote { gen, label, kind, rate, handle } => self.switch(pos, gen, label, kind, rate, handle),
            Command::Pause => {
                self.cmd_paused = true;
                self.cuts.push((pos, None));
                self.insert_pending(pos, Positional::Pause);
            }
            Command::Resume => {
                self.cmd_paused = false;
                if let Some(last) = self.cuts.iter_mut().rev().find(|c| c.1.is_none()) {
                    last.1 = Some(pos.max(last.0));
                }
                self.insert_pending(pos, Positional::Resume);
            }
            Command::Mute(muted) => {
                self.cmd_muted = muted;
                self.insert_pending(pos, Positional::Mute(muted));
            }
        }
    }

    /// Apply the watchers' changes at `at_ms`.
    fn apply_changes(&mut self, at_ms: u64) {
        for change in self.changes.drain(..) {
            self.reporter.apply(change, at_ms);
        }
    }

    /// The current remote source changed or is gone: its condition warnings are cleared and its keep-sound minimum is
    /// back to -70 dBFS until it reports again.
    fn forget_conditions(&mut self, at_ms: u64) {
        self.conditions.reset(&mut self.changes);
        self.apply_changes(at_ms);
        self.remote_conditions = None;
        self.update_remote_minimum();
    }

    /// The keep-sound minimum the remote channel needs now (question 16 A): lowered by the remaining attenuation of a
    /// device-loopback source; sent to the analysis in front of the next frame.
    fn update_remote_minimum(&mut self) {
        let device_loopback = self.remote.kind == SourceKind::SystemOutput;
        let lowering = keep_sound_lowering_db(device_loopback, self.remote_conditions.as_ref());
        let minimum = remote_minimum_rms(lowering);
        if (minimum - self.remote_minimum).abs() > minimum * 1e-6 {
            tracing::info!(lowering_db = lowering, "keep-sound minimum of the remote channel changed");
            self.remote_minimum = minimum;
            self.remote_minimum_due = true;
        }
    }

    fn insert_pending(&mut self, pos: i64, cmd: Positional) {
        let i = self.pending.iter().position(|(p, _)| *p > pos).unwrap_or(self.pending.len());
        self.pending.insert(i, (pos, cmd));
    }

    fn request_stop(&mut self, pos: i64) {
        if self.stop_at.is_none() {
            self.stop_at = Some(pos.max(self.f));
            self.stop_since = Some(Instant::now());
        }
    }

    /// A stop requested through [`SessionShared::stop_requested`] (D118) takes effect like the queued
    /// [`Command::Stop`] it stands for: at the capture position of its platform clock stamp.
    fn check_stop_request(&mut self) {
        if self.stop_at.is_none() && self.shared.stop_requested.load(Ordering::SeqCst) {
            let at_ns = self.shared.stop_at_ns.load(Ordering::SeqCst);
            self.command(at_ns, Command::Stop);
        }
    }

    fn switch(&mut self, pos: i64, gen: u32, label: String, kind: SourceKind, rate: u32, handle: SourceHandle) {
        tracing::info!(source = %label, "switching the remote source");
        let mut old = std::mem::replace(&mut self.remote, Track::new(Role::Remote, gen, label, kind, rate, pos));
        for h in &self.sources {
            if h.role == Role::Remote && h.gen == old.gen {
                h.request_stop();
            }
        }
        self.sources.push(handle);
        old.max_pos = Some(pos);
        self.retiring = Some((old, pos));
        let at = samples_to_ms(self.recorded_at(pos));
        for code in [WarningCode::SourceExited, WarningCode::SourceSilentWhilePlaying, WarningCode::SilenceFromSource] {
            self.reporter.clear(code, at);
        }
        self.forget_conditions(at);
    }

    /// Recorded position of capture position `pos` (known pauses and skipped gaps excluded; a pause pressed inside a
    /// skipped gap overlaps it and is excluded once).
    fn recorded_at(&self, pos: i64) -> u64 {
        let cut = cut_before(pos, self.cuts.iter().copied());
        u64::try_from(pos - cut).unwrap_or(0)
    }

    fn recorded_at_ns(&self, at_ns: u64) -> u64 {
        self.recorded_at(position_of(at_ns, self.start_ns).max(0))
    }

    // ----- frontier ----------------------------------------------------------------------------

    fn update_stalls(&mut self) {
        let mut ahead = i64::MIN;
        for t in self.mic.iter().chain(std::iter::once(&self.remote)) {
            if t.state == TrackState::Live {
                ahead = ahead.max(t.buf.end);
            }
        }
        if ahead == i64::MIN {
            return;
        }
        let now = Instant::now();
        let tracks = self.mic.iter_mut().chain(std::iter::once(&mut self.remote));
        for t in tracks.chain(self.retiring.iter_mut().map(|(t, _)| t)) {
            let silent = t.idle || now.duration_since(t.last_msg) >= HANG_WALL;
            if t.blocking() && ahead - t.buf.end > STALL_SAMPLES && silent {
                tracing::warn!(role = ?t.role, source = %t.label, "capture source stalled; filling with silence");
                t.state = TrackState::Stalled;
            }
        }
    }

    /// Highest position every live source has covered.
    fn limit(&self) -> Option<i64> {
        let mut limit: Option<i64> = None;
        let mut alive = false;
        let mut take = |end: i64| limit = Some(limit.map_or(end, |l| l.min(end)));
        if let Some(m) = &self.mic {
            alive |= m.state != TrackState::Ended;
            if m.blocking() {
                take(m.buf.end);
            }
        }
        alive |= self.remote.state != TrackState::Ended;
        if self.remote.blocking() {
            take(self.remote.buf.end);
        }
        if let Some((old, cut)) = &self.retiring {
            if old.blocking() && old.buf.end < *cut {
                take(old.buf.end);
            }
        }
        match limit {
            Some(l) => Some(l),
            // Every source is gone: keep the timeline running on the platform clock (silence).
            None if !alive => Some(position_of(self.platform.now_ns(), self.start_ns)),
            None => None,
        }
    }

    fn stop_ready(&self) -> bool {
        let Some(stop) = self.stop_at else {
            return false;
        };
        if self.stop_since.is_some_and(|t| t.elapsed() >= STOP_GRACE) {
            return true;
        }
        let ready = |t: &Track, target: i64| !t.blocking() || t.buf.end >= target || t.feed.input_end >= target - STOP_TOLERANCE;
        self.mic.as_ref().is_none_or(|m| ready(m, stop))
            && ready(&self.remote, stop)
            && self.retiring.as_ref().is_none_or(|(t, cut)| ready(t, (*cut).min(stop)))
    }

    fn flush_all(&mut self) {
        let emitted = self.f;
        if let Some(m) = self.mic.as_mut() {
            m.flush_feed(emitted);
        }
        self.remote.flush_feed(emitted);
        if let Some((t, _)) = self.retiring.as_mut() {
            t.flush_feed(emitted);
        }
    }

    /// No audio from any source from the frontier on for more than [`MAX_GAP`]: where audio resumes.
    fn long_gap(&self) -> Option<i64> {
        let f = self.f;
        let mut next: Option<i64> = None;
        let tracks = self.mic.iter().chain(std::iter::once(&self.remote)).chain(self.retiring.iter().map(|(t, _)| t));
        for t in tracks {
            match t.buf.first_data_from(f) {
                Some(p) if p <= f => return None,
                Some(p) => next = Some(next.map_or(p, |n| n.min(p))),
                None => {}
            }
        }
        next.filter(|n| n - f > MAX_GAP)
    }

    fn discard_until(&mut self, end: i64) {
        if let Some(m) = self.mic.as_mut() {
            m.buf.discard_before(end);
        }
        self.remote.buf.discard_before(end);
        if let Some((t, _)) = self.retiring.as_mut() {
            t.buf.discard_before(end);
        }
    }

    // ----- emission ----------------------------------------------------------------------------

    fn apply_due(&mut self) {
        while self.pending.first().is_some_and(|(p, _)| *p <= self.f) {
            let (_, cmd) = self.pending.remove(0);
            match cmd {
                Positional::Pause => self.paused = true,
                Positional::Resume => self.paused = false,
                Positional::Mute(m) => self.muted = m,
            }
        }
    }

    fn emit(&mut self) -> std::result::Result<(), StopReason> {
        let limit = if self.flushed { self.stop_at } else { self.limit().map(|l| self.stop_at.map_or(l, |p| l.min(p))) };
        let Some(limit) = limit else {
            return Ok(());
        };
        while self.f < limit {
            self.apply_due();
            if self.recorded >= self.max_samples {
                self.duration_reached();
                return Err(StopReason::DurationLimit);
            }
            let soon_at = self.max_samples.saturating_sub(self.lead_samples);
            if !self.soon_raised && self.recorded >= soon_at {
                self.soon_raised = true;
                self.reporter.raise(WarningCode::DurationLimitSoon, "The maximum recording length is near.", samples_to_ms(self.recorded));
            }
            let mut end = limit.min(self.f + CHUNK);
            if let Some((p, _)) = self.pending.first() {
                end = end.min((*p).max(self.f + 1));
            }
            if let Some((_, cut)) = &self.retiring {
                if *cut > self.f {
                    end = end.min(*cut);
                }
            }
            if self.paused {
                self.discard_until(end);
            } else {
                if let Some(next) = self.long_gap() {
                    tracing::warn!(seconds = (next - self.f) / RATE, "no audio from any source; the gap is cut out");
                    self.cuts.push((self.f, Some(next)));
                    // Published before any audio after the gap is emitted (D116): see `Session::bookmark_position`.
                    lock(&self.shared.gaps).push((self.f, next));
                    self.discard_until(next);
                    self.f = next;
                    continue;
                }
                // Chunks end exactly at the duration cap and at the "cap is near" position.
                let mut room = self.max_samples - self.recorded;
                if !self.soon_raised && soon_at > self.recorded {
                    room = room.min(soon_at - self.recorded);
                }
                end = end.min(self.f + i64::try_from(room).unwrap_or(i64::MAX));
                self.produce(end)?;
            }
            self.f = end;
            if self.retiring.as_ref().is_some_and(|(_, cut)| self.f >= *cut) {
                self.retiring = None;
            }
            self.after_chunk()?;
        }
        Ok(())
    }

    fn produce(&mut self, end: i64) -> std::result::Result<(), StopReason> {
        let from = self.f;
        let n = usize::try_from(end - from).unwrap_or(0);
        if n == 0 {
            return Ok(());
        }
        self.l.resize(n, 0.0);
        self.r.resize(n, 0.0);
        match self.mic.as_mut() {
            Some(m) => m.buf.read(from, &mut self.l[..n]),
            None => self.l[..n].fill(0.0),
        }
        if self.muted {
            self.l[..n].fill(0.0);
        }
        match self.retiring.as_mut() {
            Some((old, cut)) if from < *cut => {
                old.buf.read(from, &mut self.r[..n]);
                self.remote.buf.discard_before(end);
            }
            _ => self.remote.buf.read(from, &mut self.r[..n]),
        }
        self.levels.add(&self.l[..n], &self.r[..n], &self.reporter);
        for i in 0..n {
            self.frame.push(self.l[i]);
            self.frame.push(self.r[i]);
            if self.frame.len() == FRAME_LEN {
                self.send_frame(OPUS_FRAME_SAMPLES as u32)?;
            }
        }
        self.recorded += n as u64;
        self.shared.recorded.store(self.recorded, Ordering::SeqCst);
        Ok(())
    }

    /// Hand the frame to the encoder and the analysis. Neither hand-off waits for a writer that stopped answering
    /// (question 32): the frame is dropped and counted, and reaches the writer as part of a gap once it answers.
    fn send_frame(&mut self, samples: u32) -> std::result::Result<(), StopReason> {
        let pcm = Arc::new(std::mem::replace(&mut self.frame, Vec::with_capacity(FRAME_LEN)));
        let mic_rate = self.mic.as_ref().map_or(0, |m| m.os_rate);
        let remote_rate = self.remote.os_rate;
        self.last_rates = (mic_rate, remote_rate);
        // A lost microphone already has its own warning; "microphone silent" would only repeat it.
        let mic_live = self.mic.as_ref().is_some_and(|m| m.state != TrackState::Ended && !m.lost) && !self.muted;
        if let Some(enc) = self.encoder.as_mut() {
            let frame = EncMsg::Frame { pcm: Arc::clone(&pcm), samples, mic_rate, remote_rate };
            let gap = |samples: u64| EncMsg::Gap { samples, mic_rate, remote_rate };
            if enc.queue.offer(frame, u64::from(samples), gap) == Offer::Gone {
                return Err(StopReason::Failed("the encoder stopped unexpectedly".into()));
            }
        }
        if let Some(ana) = self.analysis.as_mut() {
            // The analysis thread only produces warnings and the speech map; losing it never stops a recording.
            let gap = |samples: u64| AnaMsg::Gap { samples };
            if self.remote_minimum_due && ana.queue.offer(AnaMsg::RemoteMinimum { rms: self.remote_minimum }, 0, gap) != Offer::Dropped {
                self.remote_minimum_due = false;
            }
            let _ = ana.queue.offer(AnaMsg::Frame { pcm, samples, mic_live }, u64::from(samples), gap);
        }
        Ok(())
    }

    fn after_chunk(&mut self) -> std::result::Result<(), StopReason> {
        let at = samples_to_ms(self.recorded);
        if self.recorded >= self.next_status {
            self.next_status = self.recorded - self.recorded % RATE_U + RATE_U;
            self.reporter.update(|s| s.elapsed_ms = at);
        }
        if self.recorded >= self.next_disk {
            self.next_disk = self.recorded - self.recorded % RATE_U + RATE_U;
            self.check_disk(at)?;
        }
        if self.device_changed_until.is_some_and(|u| self.recorded >= u) {
            self.device_changed_until = None;
            self.reporter.clear(WarningCode::DeviceChanged, at);
        }
        if self.recorded >= self.max_samples {
            self.duration_reached();
            return Err(StopReason::DurationLimit);
        }
        Ok(())
    }

    fn duration_reached(&self) {
        self.reporter.raise(
            WarningCode::DurationLimitReached,
            "The maximum recording length was reached; the recording was stopped and saved.",
            samples_to_ms(self.recorded),
        );
    }

    fn check_disk(&mut self, at: u64) -> std::result::Result<(), StopReason> {
        let answer = match &self.space {
            Some(space) => match space.query(SPACE_WAIT) {
                Some(answer) => answer,
                // The drive has not answered yet (`diskNotResponding` follows that query); asked again once it has.
                None => return Ok(()),
            },
            None => self.platform.free_disk_bytes(&self.dir),
        };
        match answer {
            Ok(free) if free < LOW_DISK_STOP_BYTES => {
                self.reporter.clear(WarningCode::LowDisk, at);
                self.reporter.raise(WarningCode::LowDisk, "Free disk space is critically low; the recording was stopped and saved.", at);
                Err(StopReason::LowDisk)
            }
            Ok(free) if free < LOW_DISK_WARN_BYTES => {
                self.reporter.raise(WarningCode::LowDisk, "Free disk space is low.", at);
                Ok(())
            }
            Ok(_) => {
                self.reporter.clear(WarningCode::LowDisk, at);
                Ok(())
            }
            Err(e) => {
                tracing::warn!(error = %e, "free disk space unknown");
                Ok(())
            }
        }
    }

    /// `diskNotResponding` (question 32) follows the writer that has not answered longest: the encoder inside a write,
    /// the analysis's spans waiting for the outbox, the free-space query, or a full queue that has taken nothing.
    fn watch_disk(&mut self) {
        let now = Instant::now();
        let mut stuck = self.encoder_progress.stuck_for(now).max(self.outbox_progress.stuck_for(now));
        if let Some(space) = &self.space {
            stuck = stuck.max(space.stuck_for(now));
        }
        if let Some(enc) = self.encoder.as_mut() {
            stuck = stuck.max(enc.queue.stalled_for(now));
        }
        if let Some(ana) = self.analysis.as_mut() {
            stuck = stuck.max(ana.queue.stalled_for(now));
        }
        self.disk.update(stuck, now, &mut self.changes);
        if !self.changes.is_empty() {
            let at = samples_to_ms(self.recorded);
            self.apply_changes(at);
        }
    }

    // ----- finish --------------------------------------------------------------------------------

    /// The end (question 32): the last frame is handed over (or joins the gap), the capture devices and keep-awake are
    /// released at once, and the last writes and the final state go to the closer ([`close`]), which publishes the
    /// outcome. The mixer watches the closer at most [`Timing::finish_wait`], keeping `diskNotResponding` up to date
    /// meanwhile; a closer that still waits for the disk then closes the recording alone once the disk answers.
    fn finish(&mut self, reason: StopReason) {
        tracing::info!(reason = ?reason, samples = self.recorded, "finishing the recording");
        self.reporter.update(|s| s.phase = crate::ipc::Phase::Stopping);
        // The output warnings of the remote source end with the recording (question 15).
        self.forget_conditions(samples_to_ms(self.recorded));
        if !self.frame.is_empty() {
            let samples = (self.frame.len() / 2) as u32;
            self.frame.resize(FRAME_LEN, 0.0);
            if self.send_frame(samples).is_err() {
                tracing::warn!("the last frame could not be encoded");
            }
        }
        self.stop_sources();
        if let Err(e) = self.platform.set_keep_awake(false) {
            tracing::warn!(error = %e, "could not release keep-awake");
        }
        // The free-space thread ends once its request channel is gone (a query stuck on the drive, once it returns).
        self.space = None;
        let completion = Completion {
            outbox: Arc::clone(&self.outbox),
            reporter: Arc::clone(&self.reporter),
            shared: Arc::clone(&self.shared),
            recording_id: self.recording_id.clone(),
            reason,
            recorded: self.recorded,
            rates: self.last_rates,
            min_keep_seconds: self.config.min_keep_seconds,
            vad_enabled: self.config.vad_enabled,
            encoder: self.encoder.take(),
            analysis: self.analysis.take(),
            _writing: self.writing.take().unwrap_or_else(|| WritingGuard::new(&self.recording_id)),
        };
        let Some(closer) = close::start(completion) else {
            // Closed on this thread already.
            return;
        };
        // Stored before the mixer can end, so the session counts as closed only once the closer has ended too.
        *lock(&self.shared.closer) = Some(closer);
        let deadline = Instant::now() + self.timing.finish_wait;
        while !self.shared.closer_done() {
            if Instant::now() >= deadline {
                tracing::warn!(
                    recording = %self.recording_id,
                    waited_ms = self.timing.finish_wait.as_millis() as u64,
                    "the disk is not answering; the recording is closed as soon as it answers"
                );
                return;
            }
            self.watch_disk();
            std::thread::sleep(CLOSE_STEP);
        }
    }

    /// Stop every capture thread and wait until they ended (draining their messages meanwhile). A thread
    /// still running after [`END_WAIT`] is stuck in a driver call: it is detached, so a hung audio driver
    /// cannot keep the recording from being saved (or the app from answering).
    fn stop_sources(&mut self) {
        for h in &self.sources {
            h.request_stop();
        }
        let deadline = Instant::now() + END_WAIT;
        loop {
            let pending = self.sources.iter().any(|h| !self.ended.contains(&(role_key(h.role), h.gen)) && !h.finished());
            if !pending || Instant::now() >= deadline {
                break;
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(MixerMsg::Ended { role, gen }) | Ok(MixerMsg::Lost { role, gen, .. }) => {
                    self.ended.insert((role_key(role), gen));
                }
                Ok(MixerMsg::Command { cmd: Command::SwitchRemote { handle, .. }, .. }) => {
                    handle.request_stop();
                    self.sources.push(handle);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        // A thread that sent `Ended` returns right after; give it a moment before deciding it is stuck.
        let settle = Instant::now() + Duration::from_millis(500);
        while self.sources.iter().any(|h| !h.finished()) && Instant::now() < settle {
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in &mut self.sources {
            if h.finished() {
                h.join();
            } else {
                h.detach();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_buffer_places_gaps_as_silence_and_never_rewrites_emitted_audio() {
        let mut b = TrackBuf::new(0);
        b.push(0, &[1.0; 10], 0, None);
        b.push(20, &[2.0; 10], 0, None);
        assert_eq!(b.end, 30);
        let mut out = vec![9.0; 25];
        b.read(0, &mut out);
        assert_eq!(&out[..10], &[1.0; 10]);
        assert_eq!(&out[10..20], &[0.0; 10]);
        assert_eq!(&out[20..25], &[2.0; 5]);
        // overlapping data below the already-emitted position is dropped
        b.push(22, &[3.0; 10], 25, None);
        let mut rest = vec![0.0; 7];
        b.read(25, &mut rest);
        assert_eq!(rest, vec![2.0, 2.0, 2.0, 2.0, 2.0, 3.0, 3.0]);
        // an upper bound cuts data at the switch position
        let mut c = TrackBuf::new(0);
        c.push(0, &[1.0; 10], 0, Some(4));
        assert_eq!(c.end, 4);
        assert_eq!(c.first_data_from(0), Some(0));
        assert_eq!(c.first_data_from(4), None);
    }

    #[test]
    fn feed_realigns_on_large_jumps_and_keeps_continuous_blocks_contiguous() {
        let mut feed = Feed::new(0);
        let mut buf = TrackBuf::new(0);
        let block = |ts_ms: u64| AudioBlock {
            samples: vec![0.5; 480],
            channels: 1,
            sample_rate: 48_000,
            timestamp_ns: ts_ms * 1_000_000,
            flags: Default::default(),
        };
        // 10 ms blocks with 2 ms of timestamp jitter stay contiguous
        feed.push(&block(0), 0, &mut buf, 0, None).expect("push");
        feed.push(&block(12), 576, &mut buf, 0, None).expect("push");
        assert_eq!(buf.end, 960);
        // a 100 ms jump re-anchors and leaves a gap
        feed.push(&block(120), 5_760, &mut buf, 0, None).expect("push");
        assert_eq!(buf.end, 6_240);
        assert_eq!(buf.first_data_from(960), Some(5_760));
    }

    fn mono_block(ts_ns: u64, value: f32) -> AudioBlock {
        AudioBlock { samples: vec![value; 480], channels: 1, sample_rate: 48_000, timestamp_ns: ts_ns, flags: Default::default() }
    }

    #[test]
    fn a_block_stamped_far_in_the_future_continues_after_the_previous_one() {
        const START: u64 = 1_000_000_000;
        let mut track = Track::new(Role::Mic, 0, "mic".into(), SourceKind::Microphone, 48_000, 0);
        track.on_block(&mono_block(START, 0.5), START, 0, 480);
        assert_eq!(track.buf.end, 480);
        // One hour ahead of the clock: a broken device timestamp, not a real gap.
        track.on_block(&mono_block(START + 3_600_000_000_000, 0.5), START, 0, 960);
        assert_eq!(track.buf.end, 960, "placed right after the first block");
        assert_eq!(track.buf.first_data_from(0), Some(0));
        // Within the slack a block keeps its own position (a real 1 s gap).
        track.on_block(&mono_block(START + 2_000_000_000, 0.5), START, 0, 96_000);
        assert_eq!(track.buf.first_data_from(960), Some(96_000));
    }

    #[test]
    fn empty_blocks_do_not_wake_a_track_and_non_finite_samples_become_silence() {
        const START: u64 = 1_000_000_000;
        let mut track = Track::new(Role::Remote, 0, "app".into(), SourceKind::ProcessTree, 48_000, 0);
        let empty = AudioBlock { samples: Vec::new(), channels: 2, sample_rate: 48_000, timestamp_ns: START, flags: Default::default() };
        track.on_block(&empty, START, 0, 0);
        assert_eq!(track.state, TrackState::Waiting, "no audio, no proof of life");
        let mut poisoned = mono_block(START, 0.25);
        poisoned.samples[10] = f32::NAN;
        poisoned.samples[20] = f32::INFINITY;
        track.on_block(&poisoned, START, 0, 480);
        assert_eq!(track.state, TrackState::Live);
        track.flush_feed(0);
        let mut out = vec![0.0; track.buf.end as usize];
        track.buf.read(0, &mut out);
        assert!(out.iter().all(|v| v.is_finite()), "no NaN or infinity reaches the encoder");
    }

    #[test]
    fn a_lost_track_stops_holding_the_frontier_until_it_delivers() {
        const START: u64 = 1_000_000_000;
        let init = TrackInit { gen: 0, label: "mic".into(), kind: SourceKind::Microphone, rate: 0, lost: true };
        let mut track = Track::from_init(Role::Mic, init, 0);
        assert!(!track.blocking(), "a missing microphone does not hold the timeline");
        assert!(track.lost);
        track.on_block(&mono_block(START, 0.5), START, 0, 480);
        assert!(track.blocking() && !track.lost && track.os_rate == 48_000);
        track.mark_lost(0);
        assert!(!track.blocking() && track.lost);
    }

    #[test]
    fn decibels_have_a_floor() {
        assert_eq!(db(0.0), -100.0);
        assert!((db(1.0)).abs() < 1e-6);
        assert!((db(0.1) + 20.0).abs() < 1e-4);
    }
}

//! Scripted [`AudioPlatform`] for engine tests and the crash harness — no audio hardware involved.
//!
//! Every source is a script: a signal (silence, sine, noise, speech from a WAV fixture, an overdriven
//! (clipped) waveform, isolated full-scale clicks, or a sequence of those), a sample rate and channel count,
//! plus optional events at virtual times: "the captured process exited", "the device was lost" (with a gap
//! before the reopened device delivers again), arbitrary health reports, output conditions of a
//! device-loopback source (mute, volume, compensation, tap position), a failing `open` (always, or until a
//! virtual time: a device that is not there yet), a `stop` that hangs like a stuck driver call. Free disk
//! space follows a schedule.
//!
//! Time is virtual. All sources share one clock; block timestamps are `EPOCH_NS + t`. Two pacings:
//! * [`Pacing::RealTime`] — blocks of 10 ms are delivered when the wall clock reaches their end (the
//!   crash harness);
//! * [`Pacing::Unpaced`] — blocks are delivered as fast as the engine reads them. Sources stay within
//!   [`LOCKSTEP`] of each other; with a *gate* ([`SyntheticPlatform::advance_to`]) they stop at the gate,
//!   and [`AudioPlatform::now_ns`] reports the gate, so a test can place pauses, bookmarks and stops at
//!   exact positions and the whole run is deterministic and much faster than real time.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::ipc::ProcessCaptureSupport;
use crate::{
    AppSource, AudioBlock, AudioPlatform, BlockFlags, CaptureSource, MicrophoneInfo, PipelineError, PlatformCapabilities, Result,
    SourceConditions, SourceHealth, SourceKind, SourceSpec, StreamFormat,
};

/// Virtual time zero as a monotonic timestamp (non-zero so that "0" never looks like a valid time).
pub const EPOCH_NS: u64 = 1_000_000_000;
/// Block length delivered by every synthetic source.
pub const BLOCK: Duration = Duration::from_millis(10);
/// Unpaced sources never run further than this ahead of the slowest open source.
pub const LOCKSTEP: Duration = Duration::from_millis(500);
/// Free disk space reported when no schedule is given (100 GiB).
pub const DEFAULT_FREE_DISK: u64 = 100 * 1024 * 1024 * 1024;

const NANOS: u64 = 1_000_000_000;

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// A microphone or an output device chosen by id, other than the scripted default microphone: a stand-in opens the
/// default by its id (D77) and must not count as the chosen device.
fn chosen_device(spec: &SourceSpec) -> bool {
    match spec {
        SourceSpec::Microphone { device_id: Some(id), .. } => id != SYNTHETIC_MIC_ID,
        SourceSpec::SystemOutput { device_id: Some(_), .. } => true,
        _ => false,
    }
}

/// How blocks are paced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pacing {
    /// Deliver each block when the wall clock reaches its end.
    RealTime,
    /// Deliver as fast as the reader asks (bounded by the lockstep window and an optional gate).
    Unpaced,
}

/// Mono speech clip (looped by [`Signal::Speech`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechClip {
    samples: Vec<f32>,
    rate: u32,
}

impl SpeechClip {
    /// Load a PCM WAV file (any channel count is mixed down to mono).
    pub fn from_wav(path: &Path) -> Result<Self> {
        let mut reader = hound::WavReader::open(path).map_err(|e| PipelineError::Format(format!("speech fixture: {e}")))?;
        let spec = reader.spec();
        let channels = usize::from(spec.channels.max(1));
        let interleaved: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => reader
                .samples::<f32>()
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| PipelineError::Format(format!("speech fixture: {e}")))?,
            hound::SampleFormat::Int => {
                let scale = (1u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
                reader
                    .samples::<i32>()
                    .map(|s| s.map(|v| v as f32 / scale))
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| PipelineError::Format(format!("speech fixture: {e}")))?
            }
        };
        let samples = interleaved.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32).collect();
        Ok(Self::from_samples(samples, spec.sample_rate))
    }

    /// Clip from mono samples at `rate`.
    pub fn from_samples(samples: Vec<f32>, rate: u32) -> Self {
        Self { samples, rate: rate.max(1) }
    }

    /// Clip length.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / f64::from(self.rate))
    }

    /// Linear interpolation at `t` seconds, looping.
    fn sample_at(&self, t: f64) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let len = self.samples.len();
        let pos = (t * f64::from(self.rate)).rem_euclid(len as f64);
        let i = pos.floor() as usize % len;
        let frac = (pos - pos.floor()) as f32;
        let a = self.samples[i];
        let b = self.samples[(i + 1) % len];
        a + (b - a) * frac
    }
}

/// Scripted waveform. Times are virtual seconds; a [`Signal::Sequence`] evaluates each part in its own
/// local time (a speech part starts at the beginning of its clip).
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    /// Digital silence.
    Silence,
    /// Sine tone.
    Sine {
        /// Frequency in Hz.
        freq_hz: f32,
        /// Peak amplitude (0..1).
        amplitude: f32,
    },
    /// Deterministic white noise.
    Noise {
        /// Peak amplitude (0..1).
        amplitude: f32,
        /// Generator seed.
        seed: u64,
    },
    /// A speech clip, looped.
    Speech {
        /// The clip.
        clip: Arc<SpeechClip>,
        /// Linear gain.
        gain: f32,
    },
    /// Consecutive parts; the last part lasts forever.
    Sequence(Vec<(Duration, Signal)>),
    /// `signal` starting `delay` later, scaled by `gain`; silence before. Noise inside keeps its sample index
    /// (only time-based parts move).
    Delayed {
        /// Delay.
        delay: Duration,
        /// Linear gain.
        gain: f32,
        /// The delayed waveform.
        signal: Box<Signal>,
    },
    /// Sum of waveforms, clamped to [-1, 1].
    Mix(Vec<Signal>),
    /// `signal` amplified by `gain` and cut at full scale like an overloaded microphone converter: every peak
    /// beyond ±1 becomes a flat run of samples at exactly ±1 (microphone clipping, question 21).
    Overdrive {
        /// Linear gain before the cut.
        gain: f32,
        /// The overdriven waveform.
        signal: Box<Signal>,
    },
    /// Isolated clicks: `amplitude` for `length` every `every` (from local time 0), silence between them. A
    /// full-scale click of 3 samples or more is one clipped run; a click never makes clipping sustained.
    Clicks {
        /// Distance between two clicks.
        every: Duration,
        /// Length of one click.
        length: Duration,
        /// Level of a click (1.0 = full scale).
        amplitude: f32,
    },
}

impl Signal {
    /// Value at virtual time `t` seconds; `n` is the absolute sample index (noise seed position).
    fn value(&self, t: f64, n: u64) -> f32 {
        match self {
            Signal::Silence => 0.0,
            Signal::Sine { freq_hz, amplitude } => {
                (amplitude * (2.0 * std::f64::consts::PI * f64::from(*freq_hz) * t).sin() as f32).clamp(-1.0, 1.0)
            }
            Signal::Noise { amplitude, seed } => {
                let mut x = seed ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                x ^= x >> 33;
                x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
                x ^= x >> 33;
                x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
                x ^= x >> 33;
                let unit = (x >> 40) as f32 / (1u64 << 24) as f32;
                (unit * 2.0 - 1.0) * amplitude
            }
            Signal::Speech { clip, gain } => (clip.sample_at(t) * gain).clamp(-1.0, 1.0),
            Signal::Sequence(parts) => {
                let mut start = 0.0f64;
                for (i, (len, part)) in parts.iter().enumerate() {
                    let end = start + len.as_secs_f64();
                    if t < end || i + 1 == parts.len() {
                        return part.value(t - start, n);
                    }
                    start = end;
                }
                0.0
            }
            Signal::Delayed { delay, gain, signal } => {
                let d = delay.as_secs_f64();
                if t < d {
                    0.0
                } else {
                    (signal.value(t - d, n) * gain).clamp(-1.0, 1.0)
                }
            }
            Signal::Mix(parts) => parts.iter().map(|p| p.value(t, n)).sum::<f32>().clamp(-1.0, 1.0),
            Signal::Overdrive { gain, signal } => (signal.value(t, n) * gain).clamp(-1.0, 1.0),
            Signal::Clicks { every, length, amplitude } => {
                let period = every.as_secs_f64();
                if period > 0.0 && t >= 0.0 && t.rem_euclid(period) < length.as_secs_f64() {
                    amplitude.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            }
        }
    }
}

/// Script of one source kind.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceScript {
    /// Waveform (the same on every channel).
    pub signal: Signal,
    /// Delivered sample rate.
    pub sample_rate: u32,
    /// Delivered channel count.
    pub channels: u16,
    /// The captured process exits at this virtual time: zeros afterwards, health `TargetExited`.
    pub exit_at: Option<Duration>,
    /// The device is lost at this virtual time (once per platform): `read` fails, health `DeviceLost`.
    pub device_lost_at: Option<Duration>,
    /// After a loss, the reopened device delivers from `device_lost_at + reopen_gap`.
    pub reopen_gap: Duration,
    /// Health reports from a virtual time on (the latest one applies).
    pub health_events: Vec<(Duration, SourceHealth)>,
    /// `open` fails with [`PipelineError::SourceUnavailable`] and this text.
    pub open_error: Option<String>,
    /// `open` fails with [`PipelineError::SourceUnavailable`] while the virtual clock is in `[from, until)`
    /// (a device that is not plugged in yet, or not back yet after a loss).
    pub unavailable: Option<(Duration, Duration)>,
    /// `stop` blocks this long (wall time) before returning: a driver call that hangs.
    pub hang_on_stop: Option<Duration>,
    /// Gain per channel (missing entries are 1.0): a microphone array with a channel in opposite phase (-1.0) or an
    /// empty channel (0.0).
    pub channel_gains: Vec<f32>,
    /// Another application takes the device exclusively at the first time and releases it at the second: `read`
    /// fails once with [`PipelineError::ExclusiveMode`] (like a loss, once per platform) and `open` fails with it in
    /// between; the reopened device delivers from the second time.
    pub exclusive: Option<(Duration, Duration)>,
    /// The device chosen by id fails at the first time (a stream opened with an explicit device id: `read` fails
    /// once, like a loss) and `open` with an explicit id fails until the second time; the default device (no id, or
    /// [`SYNTHETIC_MIC_ID`]) keeps working and delivers from the first time on.
    pub chosen_device_gone: Option<(Duration, Duration)>,
    /// `open` of the device chosen by id takes this long in wall time, like a slow activation (D76).
    pub slow_chosen_open: Option<Duration>,
    /// The audio service restarts in `[from, until)`: `read` fails once with [`PipelineError::DeviceInvalidated`]
    /// (like a loss) and `open` fails with it in between, unless [`Self::unavailable`] already refuses the open (a
    /// process that is gone); the reopened source delivers from the second time.
    pub service_down: Option<(Duration, Duration)>,
    /// Output conditions reported by [`CaptureSource::conditions`] from a virtual time on (the latest one applies;
    /// before the first, the default: nothing known), like a device-loopback source whose output is muted, turned
    /// down or compensated (revision 2, questions 15 and 16).
    pub conditions: Vec<(Duration, SourceConditions)>,
}

impl SourceScript {
    /// A healthy source with `signal` at `sample_rate` / `channels`.
    pub fn new(signal: Signal, sample_rate: u32, channels: u16) -> Self {
        Self {
            signal,
            sample_rate,
            channels,
            exit_at: None,
            device_lost_at: None,
            reopen_gap: Duration::ZERO,
            health_events: Vec::new(),
            open_error: None,
            unavailable: None,
            hang_on_stop: None,
            channel_gains: Vec::new(),
            exclusive: None,
            chosen_device_gone: None,
            slow_chosen_open: None,
            service_down: None,
            conditions: Vec::new(),
        }
    }

    /// Report output `conditions` from `t` on.
    pub fn conditions_at(mut self, t: Duration, conditions: SourceConditions) -> Self {
        self.conditions.push((t, conditions));
        self.conditions.sort_by_key(|(t, _)| *t);
        self
    }

    /// Opening the device chosen by id takes `d` of wall time (D76).
    pub fn slow_chosen_open(mut self, d: Duration) -> Self {
        self.slow_chosen_open = Some(d);
        self
    }

    /// The audio service restarts in `[from, until)`.
    pub fn service_down_between(mut self, from: Duration, until: Duration) -> Self {
        self.service_down = Some((from, until));
        self
    }

    /// The device chosen by id is gone in `[from, until)`; the default device keeps working.
    pub fn chosen_device_gone_between(mut self, from: Duration, until: Duration) -> Self {
        self.chosen_device_gone = Some((from, until));
        self
    }

    /// Another application holds the device exclusively in `[from, until)`.
    pub fn exclusive_between(mut self, from: Duration, until: Duration) -> Self {
        self.exclusive = Some((from, until));
        self
    }

    /// Scale channel `c` by `gains[c]`.
    pub fn channel_gains(mut self, gains: Vec<f32>) -> Self {
        self.channel_gains = gains;
        self
    }

    /// The captured process exits at `t`.
    pub fn exit_at(mut self, t: Duration) -> Self {
        self.exit_at = Some(t);
        self
    }

    /// The device is lost at `t`; the reopened device starts delivering `gap` later.
    pub fn device_lost_at(mut self, t: Duration, gap: Duration) -> Self {
        self.device_lost_at = Some(t);
        self.reopen_gap = gap;
        self
    }

    /// Report `health` from `t` on.
    pub fn health_at(mut self, t: Duration, health: SourceHealth) -> Self {
        self.health_events.push((t, health));
        self.health_events.sort_by_key(|(t, _)| *t);
        self
    }

    /// `open` fails with `message`.
    pub fn open_error(mut self, message: impl Into<String>) -> Self {
        self.open_error = Some(message.into());
        self
    }

    /// `open` fails while the virtual clock is in `[from, until)`.
    pub fn unavailable_between(mut self, from: Duration, until: Duration) -> Self {
        self.unavailable = Some((from, until));
        self
    }

    /// `stop` hangs for `d` of wall time.
    pub fn hang_on_stop(mut self, d: Duration) -> Self {
        self.hang_on_stop = Some(d);
        self
    }
}

#[derive(Default)]
struct ClockState {
    gate: Option<u64>,
    cursors: BTreeMap<u64, u64>,
    last_now: u64,
    next_id: u64,
    loss_fired: HashSet<SourceKind>,
    resume_at: HashMap<SourceKind, u64>,
    opens: Vec<SourceSpec>,
}

impl ClockState {
    fn min_cursor(&self) -> Option<u64> {
        self.cursors.values().copied().min()
    }
}

struct Inner {
    pacing: Pacing,
    created: Instant,
    scripts: HashMap<SourceKind, SourceScript>,
    microphones: Vec<MicrophoneInfo>,
    /// The listed default microphone is a Bluetooth headset from this virtual time on (`true`: in hands-free mode,
    /// `false`: LE Audio).
    mic_bluetooth_from: Option<(Duration, bool)>,
    /// `list_microphones` fails.
    list_fails: bool,
    apps: Vec<AppSource>,
    disk: Vec<(Duration, u64)>,
    state: Mutex<ClockState>,
    cond: Condvar,
    keep_awake: AtomicBool,
    keep_awake_calls: AtomicU32,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, ClockState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Virtual nanoseconds since [`EPOCH_NS`].
    fn now_virtual(&self, st: &ClockState) -> u64 {
        match self.pacing {
            Pacing::RealTime => ns(self.created.elapsed()),
            Pacing::Unpaced => match st.gate {
                Some(g) => g,
                None => st.min_cursor().unwrap_or(st.last_now),
            },
        }
    }
}

/// Builder of a [`SyntheticPlatform`].
pub struct SyntheticPlatformBuilder {
    pacing: Pacing,
    gated: bool,
    scripts: HashMap<SourceKind, SourceScript>,
    disk: Vec<(Duration, u64)>,
    mic_bluetooth_from: Option<(Duration, bool)>,
    bluetooth_mic: Option<String>,
    list_fails: bool,
}

impl SyntheticPlatformBuilder {
    /// Deliver as fast as possible.
    pub fn unpaced(mut self) -> Self {
        self.pacing = Pacing::Unpaced;
        self
    }

    /// Deliver in real time.
    pub fn real_time(mut self) -> Self {
        self.pacing = Pacing::RealTime;
        self
    }

    /// Start with a gate at virtual time 0 (unpaced only): nothing is delivered before
    /// [`SyntheticPlatform::advance_to`].
    pub fn gated(mut self) -> Self {
        self.gated = true;
        self
    }

    /// Microphone script.
    pub fn microphone(mut self, script: SourceScript) -> Self {
        self.scripts.insert(SourceKind::Microphone, script);
        self
    }

    /// Application (process tree) script.
    pub fn app(mut self, script: SourceScript) -> Self {
        self.scripts.insert(SourceKind::ProcessTree, script);
        self
    }

    /// System output script.
    pub fn system_output(mut self, script: SourceScript) -> Self {
        self.scripts.insert(SourceKind::SystemOutput, script);
        self
    }

    /// From virtual time `from` on, the listed default microphone is a Bluetooth headset in hands-free mode (Windows
    /// made a headset that connected the default device; `Duration::ZERO`: from the start).
    pub fn default_microphone_bluetooth_from(mut self, from: Duration) -> Self {
        self.mic_bluetooth_from = Some((from, true));
        self
    }

    /// From virtual time `from` on, the listed default microphone is a Bluetooth LE Audio headset (Bluetooth, not
    /// hands-free: 32 kHz, the headphones keep their quality; D77).
    pub fn default_microphone_le_audio_from(mut self, from: Duration) -> Self {
        self.mic_bluetooth_from = Some((from, false));
        self
    }

    /// A Bluetooth headset in hands-free mode with device id `id` is listed next to the scripted default microphone
    /// (not the default); opening it records the microphone script (D77).
    pub fn bluetooth_microphone(mut self, id: &str) -> Self {
        self.bluetooth_mic = Some(id.to_string());
        self
    }

    /// `list_microphones` fails (D77).
    pub fn microphone_list_fails(mut self) -> Self {
        self.list_fails = true;
        self
    }

    /// Free disk space from each virtual time on (the latest entry applies).
    pub fn free_disk_schedule(mut self, schedule: Vec<(Duration, u64)>) -> Self {
        self.disk = schedule;
        self.disk.sort_by_key(|(t, _)| *t);
        self
    }

    /// Build the platform.
    pub fn build(self) -> SyntheticPlatform {
        let microphones = self
            .scripts
            .get(&SourceKind::Microphone)
            .map(|s| {
                let mut list = vec![MicrophoneInfo {
                    device_id: SYNTHETIC_MIC_ID.to_string(),
                    name: "Synthetic Microphone".to_string(),
                    is_default: true,
                    is_communications_default: true,
                    is_builtin: true,
                    is_bluetooth: false,
                    is_hands_free: false,
                    sample_rate: s.sample_rate,
                    channels: s.channels,
                }];
                if let Some(id) = &self.bluetooth_mic {
                    list.push(MicrophoneInfo {
                        device_id: id.clone(),
                        name: "Synthetic Bluetooth Headset".to_string(),
                        is_default: false,
                        is_communications_default: false,
                        is_builtin: false,
                        is_bluetooth: true,
                        is_hands_free: true,
                        sample_rate: s.sample_rate,
                        channels: s.channels,
                    });
                }
                list
            })
            .unwrap_or_default();
        let apps = if self.scripts.contains_key(&SourceKind::ProcessTree) {
            vec![AppSource {
                root_pid: SYNTHETIC_APP_PID,
                root_started_at_ms: None,
                exe_name: "Synthetic.exe".to_string(),
                label: "Synthetic App".to_string(),
                known_app: None,
                process_count: 1,
                has_audio_session: true,
                playing: true,
                notes: Vec::new(),
            }]
        } else {
            Vec::new()
        };
        let state = ClockState { gate: if self.gated && self.pacing == Pacing::Unpaced { Some(0) } else { None }, ..Default::default() };
        SyntheticPlatform {
            inner: Arc::new(Inner {
                pacing: self.pacing,
                created: Instant::now(),
                scripts: self.scripts,
                microphones,
                mic_bluetooth_from: self.mic_bluetooth_from,
                list_fails: self.list_fails,
                apps,
                disk: self.disk,
                state: Mutex::new(state),
                cond: Condvar::new(),
                keep_awake: AtomicBool::new(false),
                keep_awake_calls: AtomicU32::new(0),
            }),
        }
    }
}

/// Device id of the scripted microphone.
pub const SYNTHETIC_MIC_ID: &str = "synthetic-mic";
/// Root PID of the scripted application.
pub const SYNTHETIC_APP_PID: u32 = 4242;

/// The scripted platform (see the module documentation).
#[derive(Clone)]
pub struct SyntheticPlatform {
    inner: Arc<Inner>,
}

impl SyntheticPlatform {
    /// Start building (unpaced, ungated, no sources).
    pub fn builder() -> SyntheticPlatformBuilder {
        SyntheticPlatformBuilder {
            pacing: Pacing::Unpaced,
            gated: false,
            scripts: HashMap::new(),
            disk: Vec::new(),
            mic_bluetooth_from: None,
            bluetooth_mic: None,
            list_fails: false,
        }
    }

    /// Spec of the scripted application.
    pub fn app_spec() -> SourceSpec {
        SourceSpec::ProcessTree {
            root_pid: SYNTHETIC_APP_PID,
            root_started_at_ms: None,
            exe_name: "Synthetic.exe".to_string(),
            label: "Synthetic App".to_string(),
        }
    }

    /// Spec of the scripted system output.
    pub fn system_output_spec() -> SourceSpec {
        SourceSpec::SystemOutput { device_id: None, label: "System output".to_string() }
    }

    /// Let unpaced sources deliver up to virtual time `t` (sets or moves the gate).
    pub fn advance_to(&self, t: Duration) {
        let mut st = self.inner.lock();
        st.gate = Some(ns(t));
        drop(st);
        self.inner.cond.notify_all();
    }

    /// Remove the gate: unpaced sources run freely (still in lockstep with each other).
    pub fn release(&self) {
        let mut st = self.inner.lock();
        if let Some(g) = st.gate.take() {
            st.last_now = st.last_now.max(g);
        }
        drop(st);
        self.inner.cond.notify_all();
    }

    /// Wait until every open, running source has delivered audio up to virtual time `t`.
    pub fn wait_delivered(&self, t: Duration, timeout: Duration) -> bool {
        let target = ns(t);
        let deadline = Instant::now() + timeout;
        let mut st = self.inner.lock();
        loop {
            if st.cursors.values().all(|&c| c >= target) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            st = self.inner.cond.wait_timeout(st, deadline - now).map(|(g, _)| g).unwrap_or_else(|p| p.into_inner().0);
        }
    }

    /// Current virtual time.
    pub fn virtual_now(&self) -> Duration {
        let st = self.inner.lock();
        Duration::from_nanos(self.inner.now_virtual(&st))
    }

    /// Every spec passed to `open`, in order.
    pub fn opens(&self) -> Vec<SourceSpec> {
        self.inner.lock().opens.clone()
    }

    /// Sources currently started and delivering.
    pub fn running_sources(&self) -> usize {
        self.inner.lock().cursors.len()
    }

    /// Last value passed to `set_keep_awake`.
    pub fn keep_awake_active(&self) -> bool {
        self.inner.keep_awake.load(Ordering::SeqCst)
    }

    /// Number of `set_keep_awake` calls.
    pub fn keep_awake_calls(&self) -> u32 {
        self.inner.keep_awake_calls.load(Ordering::SeqCst)
    }
}

impl AudioPlatform for SyntheticPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            os_build: 26_100,
            process_capture: ProcessCaptureSupport::Official,
            system_output_capture: self.inner.scripts.contains_key(&SourceKind::SystemOutput),
            remote_session: false,
        }
    }

    fn list_app_sources(&self) -> Result<Vec<AppSource>> {
        Ok(self.inner.apps.clone())
    }

    fn list_microphones(&self) -> Result<Vec<MicrophoneInfo>> {
        if self.inner.list_fails {
            return Err(PipelineError::SourceUnavailable("scripted: the microphones cannot be listed".into()));
        }
        let mut list = self.inner.microphones.clone();
        if let Some((from, hands_free)) = self.inner.mic_bluetooth_from {
            let now = self.inner.now_virtual(&self.inner.lock());
            if now >= ns(from) {
                for m in list.iter_mut().filter(|m| m.is_default) {
                    m.name = if hands_free { "Synthetic Bluetooth Headset" } else { "Synthetic LE Audio Headset" }.to_string();
                    m.is_builtin = false;
                    m.is_bluetooth = true;
                    m.is_hands_free = hands_free;
                }
            }
        }
        Ok(list)
    }

    fn open(&self, spec: &SourceSpec) -> Result<Box<dyn CaptureSource>> {
        let kind = spec.kind();
        let script = self
            .inner
            .scripts
            .get(&kind)
            .cloned()
            .ok_or_else(|| PipelineError::SourceUnavailable(format!("no scripted {kind:?} source")))?;
        if let Some(d) = script.slow_chosen_open.filter(|_| chosen_device(spec)) {
            std::thread::sleep(d);
        }
        let mut st = self.inner.lock();
        st.opens.push(spec.clone());
        if let Some(message) = &script.open_error {
            return Err(PipelineError::SourceUnavailable(message.clone()));
        }
        let now = self.inner.now_virtual(&st);
        if script.unavailable.is_some_and(|(from, until)| (ns(from)..ns(until)).contains(&now)) {
            return Err(PipelineError::SourceUnavailable(format!("scripted {kind:?} device is not available yet")));
        }
        if script.exclusive.is_some_and(|(from, until)| (ns(from)..ns(until)).contains(&now)) {
            return Err(PipelineError::ExclusiveMode);
        }
        if script.service_down.is_some_and(|(from, until)| (ns(from)..ns(until)).contains(&now)) {
            return Err(PipelineError::DeviceInvalidated);
        }
        if chosen_device(spec) && script.chosen_device_gone.is_some_and(|(from, until)| (ns(from)..ns(until)).contains(&now)) {
            return Err(PipelineError::SourceUnavailable(format!("scripted chosen {kind:?} device is gone")));
        }
        if script.sample_rate == 0 || script.channels == 0 {
            return Err(PipelineError::Format("scripted source has no format".into()));
        }
        let start = match st.resume_at.remove(&kind) {
            Some(t) => t,
            None => self.inner.now_virtual(&st),
        };
        let id = st.next_id;
        st.next_id += 1;
        drop(st);
        let rate = u64::from(script.sample_rate);
        let next_frame = (u128::from(start) * u128::from(rate)).div_ceil(u128::from(NANOS)) as u64;
        Ok(Box::new(SyntheticSource {
            inner: Arc::clone(&self.inner),
            spec: spec.clone(),
            kind,
            script,
            id,
            next_frame,
            started: false,
            stopped: false,
            dead: false,
        }))
    }

    fn now_ns(&self) -> u64 {
        let st = self.inner.lock();
        EPOCH_NS + self.inner.now_virtual(&st)
    }

    fn free_disk_bytes(&self, _path: &Path) -> Result<u64> {
        let now = self.virtual_now();
        Ok(self.inner.disk.iter().rev().find(|(t, _)| *t <= now).map(|(_, b)| *b).unwrap_or(DEFAULT_FREE_DISK))
    }

    fn set_keep_awake(&self, active: bool) -> Result<()> {
        self.inner.keep_awake.store(active, Ordering::SeqCst);
        self.inner.keep_awake_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn play_test_tone(&self, _frequency_hz: f32, duration: Duration, _amplitude: f32) -> Result<()> {
        if self.inner.pacing == Pacing::RealTime {
            std::thread::sleep(duration);
        }
        Ok(())
    }
}

/// One scripted capture stream.
struct SyntheticSource {
    inner: Arc<Inner>,
    spec: SourceSpec,
    kind: SourceKind,
    script: SourceScript,
    id: u64,
    next_frame: u64,
    started: bool,
    stopped: bool,
    dead: bool,
}

impl SyntheticSource {
    fn rate(&self) -> u64 {
        u64::from(self.script.sample_rate)
    }

    /// Virtual ns of frame `n`.
    fn frame_ns(&self, n: u64) -> u64 {
        (u128::from(n) * u128::from(NANOS) / u128::from(self.rate())) as u64
    }

    fn block_frames(&self) -> u64 {
        (self.rate() * ns(BLOCK) / NANOS).max(1)
    }

    fn cursor(&self) -> u64 {
        self.frame_ns(self.next_frame)
    }

    fn unregister(&mut self) {
        let mut st = self.inner.lock();
        st.cursors.remove(&self.id);
        if let Some(c) = st.cursors.values().copied().min() {
            st.last_now = st.last_now.max(c);
        }
        drop(st);
        self.inner.cond.notify_all();
    }

    fn generate(&self, frames: u64) -> AudioBlock {
        let channels = usize::from(self.script.channels);
        let rate = self.rate() as f64;
        let exit_ns = self.script.exit_at.map(ns);
        let mut samples = Vec::with_capacity(frames as usize * channels);
        let mut all_zero = true;
        for i in 0..frames {
            let n = self.next_frame + i;
            let t_ns = self.frame_ns(n);
            let v = if exit_ns.is_some_and(|e| t_ns >= e) { 0.0 } else { self.script.signal.value(n as f64 / rate, n) };
            for c in 0..channels {
                let s = v * self.script.channel_gains.get(c).copied().unwrap_or(1.0);
                if s != 0.0 {
                    all_zero = false;
                }
                samples.push(s);
            }
        }
        AudioBlock {
            samples,
            channels: self.script.channels,
            sample_rate: self.script.sample_rate,
            timestamp_ns: EPOCH_NS + self.cursor(),
            flags: BlockFlags { discontinuity: false, silent: all_zero, timestamp_error: false },
        }
    }
}

impl CaptureSource for SyntheticSource {
    fn spec(&self) -> &SourceSpec {
        &self.spec
    }

    fn format(&self) -> StreamFormat {
        StreamFormat { sample_rate: self.script.sample_rate, channels: self.script.channels }
    }

    fn start(&mut self) -> Result<()> {
        if self.stopped || self.dead {
            return Err(PipelineError::InvalidState("synthetic source already closed".into()));
        }
        if !self.started {
            self.started = true;
            let cursor = self.cursor();
            let mut st = self.inner.lock();
            st.cursors.insert(self.id, cursor);
            drop(st);
            self.inner.cond.notify_all();
        }
        Ok(())
    }

    fn read(&mut self, timeout: Duration) -> Result<Option<AudioBlock>> {
        if self.dead {
            return Err(PipelineError::DeviceInvalidated);
        }
        if !self.started || self.stopped {
            return Err(PipelineError::InvalidState("synthetic source is not running".into()));
        }
        let frames = self.block_frames();
        let start_ns = self.cursor();
        let end_ns = self.frame_ns(self.next_frame + frames);
        if let Some(lost) = self.script.device_lost_at.map(ns) {
            if start_ns >= lost {
                let mut st = self.inner.lock();
                if st.loss_fired.insert(self.kind) {
                    st.resume_at.insert(self.kind, lost + ns(self.script.reopen_gap));
                    drop(st);
                    self.dead = true;
                    self.unregister();
                    return Err(PipelineError::DeviceInvalidated);
                }
            }
        }
        if let Some((from, until)) = self.script.chosen_device_gone.map(|(f, u)| (ns(f), ns(u))) {
            if chosen_device(&self.spec) && (from..until).contains(&start_ns) {
                let mut st = self.inner.lock();
                if st.loss_fired.insert(self.kind) {
                    st.resume_at.insert(self.kind, from);
                    drop(st);
                    self.dead = true;
                    self.unregister();
                    return Err(PipelineError::DeviceInvalidated);
                }
            }
        }
        if let Some((from, until)) = self.script.exclusive.map(|(f, u)| (ns(f), ns(u))) {
            if (from..until).contains(&start_ns) {
                let mut st = self.inner.lock();
                if st.loss_fired.insert(self.kind) {
                    st.resume_at.insert(self.kind, until);
                    drop(st);
                    self.dead = true;
                    self.unregister();
                    return Err(PipelineError::ExclusiveMode);
                }
            }
        }
        if let Some((from, until)) = self.script.service_down.map(|(f, u)| (ns(f), ns(u))) {
            if (from..until).contains(&start_ns) {
                let mut st = self.inner.lock();
                if st.loss_fired.insert(self.kind) {
                    st.resume_at.insert(self.kind, until);
                    drop(st);
                    self.dead = true;
                    self.unregister();
                    return Err(PipelineError::DeviceInvalidated);
                }
            }
        }
        let deadline = Instant::now() + timeout;
        match self.inner.pacing {
            Pacing::RealTime => loop {
                let now = ns(self.inner.created.elapsed());
                if now >= end_ns {
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_nanos(end_ns - now).min(left).min(Duration::from_millis(5)));
            },
            Pacing::Unpaced => {
                let mut st = self.inner.lock();
                loop {
                    // Lockstep holds under a gate too. Without it a source whose thread is starved of CPU fell
                    // seconds behind the other one after a large gate step, and the mixer (rightly) filled it
                    // with silence: `engine_starts_without_a_microphone_and_adds_it_when_it_appears` failed in
                    // 2 of 15 runs of the parallel engine suite. Real sources are paced by the clock instead.
                    let in_step = st.min_cursor().is_none_or(|m| start_ns <= m + ns(LOCKSTEP));
                    let allowed = in_step && st.gate.is_none_or(|g| end_ns <= g);
                    if allowed {
                        break;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(None);
                    }
                    st = self.inner.cond.wait_timeout(st, deadline - now).map(|(g, _)| g).unwrap_or_else(|p| p.into_inner().0);
                }
            }
        }
        let block = self.generate(frames);
        self.next_frame += frames;
        let cursor = self.cursor();
        let mut st = self.inner.lock();
        st.cursors.insert(self.id, cursor);
        drop(st);
        self.inner.cond.notify_all();
        Ok(Some(block))
    }

    fn stop(&mut self) -> Result<()> {
        if !self.stopped {
            self.stopped = true;
            if self.started && !self.dead {
                self.unregister();
            }
            if let Some(hang) = self.script.hang_on_stop {
                std::thread::sleep(hang);
            }
        }
        Ok(())
    }

    fn health(&mut self) -> SourceHealth {
        if self.dead {
            return SourceHealth::DeviceLost;
        }
        let now = Duration::from_nanos(self.cursor());
        if self.script.exit_at.is_some_and(|e| now >= e) {
            return SourceHealth::TargetExited;
        }
        self.script.health_events.iter().rev().find(|(t, _)| *t <= now).map(|(_, h)| h.clone()).unwrap_or(SourceHealth::Ok)
    }

    fn conditions(&mut self) -> SourceConditions {
        let now = Duration::from_nanos(self.cursor());
        self.script.conditions.iter().rev().find(|(t, _)| *t <= now).map(|(_, c)| *c).unwrap_or_default()
    }
}

impl Drop for SyntheticSource {
    fn drop(&mut self) {
        if self.started && !self.stopped && !self.dead {
            self.unregister();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gated_sources_stop_at_the_gate_and_the_clock_follows_it() {
        let p = SyntheticPlatform::builder()
            .unpaced()
            .gated()
            .microphone(SourceScript::new(Signal::Sine { freq_hz: 440.0, amplitude: 0.5 }, 16_000, 1))
            .build();
        assert_eq!(p.now_ns(), EPOCH_NS);
        let spec = SourceSpec::Microphone { device_id: None, label: "m".into(), default_role: crate::MicrophoneRole::Communications };
        let mut s = p.open(&spec).expect("open");
        s.start().expect("start");
        assert!(s.read(Duration::from_millis(5)).expect("read").is_none(), "gate at 0 blocks delivery");
        p.advance_to(Duration::from_millis(30));
        let mut frames = 0;
        while let Some(b) = s.read(Duration::from_millis(5)).expect("read") {
            assert_eq!(b.timestamp_ns, EPOCH_NS + frames as u64 * 1_000_000_000 / 16_000);
            frames += b.frames();
        }
        assert_eq!(frames, 480);
        assert_eq!(p.now_ns(), EPOCH_NS + 30_000_000);
        assert!(p.wait_delivered(Duration::from_millis(30), Duration::from_millis(10)));
        s.stop().expect("stop");
        assert_eq!(p.running_sources(), 0);
    }

    fn drain(s: &mut dyn CaptureSource) -> usize {
        let mut frames = 0;
        while let Some(b) = s.read(Duration::from_millis(5)).expect("read") {
            frames += b.frames();
        }
        frames
    }

    #[test]
    fn gated_sources_stay_in_lockstep_after_a_large_gate_step() {
        let p = SyntheticPlatform::builder()
            .unpaced()
            .gated()
            .microphone(SourceScript::new(Signal::Sine { freq_hz: 440.0, amplitude: 0.5 }, 16_000, 1))
            .app(SourceScript::new(Signal::Sine { freq_hz: 1_000.0, amplitude: 0.5 }, 48_000, 2))
            .build();
        let mut mic = p
            .open(&SourceSpec::Microphone { device_id: None, label: "m".into(), default_role: crate::MicrophoneRole::Communications })
            .expect("open mic");
        let mut app = p.open(&SyntheticPlatform::app_spec()).expect("open app");
        mic.start().expect("start mic");
        app.start().expect("start app");
        p.advance_to(Duration::from_secs(3));
        // The application thread has read nothing yet (starved): the microphone stops 500 ms ahead of it (the
        // block that starts on that line included), not at the gate 3 s away.
        let mut mic_frames = drain(&mut *mic);
        assert_eq!(mic_frames, 8_160);
        let mut app_frames = 0;
        for _ in 0..20 {
            app_frames += drain(&mut *app);
            mic_frames += drain(&mut *mic);
            let (m, a) = (mic_frames as f64 / 16_000.0, app_frames as f64 / 48_000.0);
            assert!((m - a).abs() <= 0.52, "lockstep: microphone at {m} s, application at {a} s");
        }
        assert_eq!((mic_frames, app_frames), (48_000, 144_000), "both reach the gate");
        assert!(p.wait_delivered(Duration::from_secs(3), Duration::from_millis(10)));
    }

    #[test]
    fn device_loss_fires_once_and_the_reopened_source_resumes_after_the_gap() {
        let p = SyntheticPlatform::builder()
            .unpaced()
            .microphone(SourceScript::new(Signal::Silence, 48_000, 1).device_lost_at(Duration::from_millis(20), Duration::from_millis(100)))
            .build();
        let spec = SourceSpec::Microphone { device_id: None, label: "m".into(), default_role: crate::MicrophoneRole::Communications };
        let mut s = p.open(&spec).expect("open");
        s.start().expect("start");
        assert!(s.read(Duration::from_millis(5)).expect("read").is_some());
        assert!(s.read(Duration::from_millis(5)).expect("read").is_some());
        assert!(matches!(s.read(Duration::from_millis(5)), Err(PipelineError::DeviceInvalidated)));
        assert_eq!(s.health(), SourceHealth::DeviceLost);
        let mut again = p.open(&spec).expect("reopen");
        again.start().expect("start");
        let b = again.read(Duration::from_millis(5)).expect("read").expect("block");
        assert_eq!(b.timestamp_ns, EPOCH_NS + 120_000_000);
        assert!(again.read(Duration::from_millis(5)).expect("read").is_some(), "loss happens only once");
        assert_eq!(p.opens().len(), 2);
    }

    #[test]
    fn sequence_parts_use_local_time_and_exit_zeroes_the_signal() {
        let seq = Signal::Sequence(vec![
            (Duration::from_secs(1), Signal::Silence),
            (Duration::from_secs(1), Signal::Sine { freq_hz: 1.0, amplitude: 1.0 }),
        ]);
        assert_eq!(seq.value(0.5, 0), 0.0);
        assert!((seq.value(1.25, 0) - 1.0).abs() < 1e-6, "quarter period of the local sine");
        let p = SyntheticPlatform::builder()
            .unpaced()
            .app(SourceScript::new(Signal::Sine { freq_hz: 100.0, amplitude: 0.5 }, 48_000, 2).exit_at(Duration::from_millis(10)))
            .build();
        let mut s = p.open(&SyntheticPlatform::app_spec()).expect("open");
        s.start().expect("start");
        let first = s.read(Duration::from_millis(5)).expect("read").expect("block");
        assert!(first.samples.iter().any(|v| *v != 0.0));
        let second = s.read(Duration::from_millis(5)).expect("read").expect("block");
        assert!(second.flags.silent && second.samples.iter().all(|v| *v == 0.0));
        assert_eq!(s.health(), SourceHealth::TargetExited);
    }

    #[test]
    fn scripted_conditions_follow_the_source_position_and_clipping_signals_hit_full_scale() {
        let muted =
            SourceConditions { output_muted: Some(true), output_volume_db: Some(-20.0), compensation_gain_db: 6.0, tap_after_volume: None };
        let p = SyntheticPlatform::builder()
            .unpaced()
            .system_output(SourceScript::new(Signal::Silence, 48_000, 2).conditions_at(Duration::from_millis(20), muted))
            .build();
        let mut s = p.open(&SyntheticPlatform::system_output_spec()).expect("open");
        s.start().expect("start");
        assert_eq!(s.conditions(), SourceConditions::default(), "nothing known before the first entry");
        s.read(Duration::from_millis(5)).expect("read").expect("block");
        assert_eq!(s.conditions(), SourceConditions::default(), "10 ms delivered");
        s.read(Duration::from_millis(5)).expect("read").expect("block");
        assert_eq!(s.conditions(), muted, "from 20 ms on");
        // Overdrive: a flat top at exactly full scale; clicks: full scale for their length, silence between.
        let overdriven = Signal::Overdrive { gain: 4.0, signal: Box::new(Signal::Sine { freq_hz: 1.0, amplitude: 0.5 }) };
        assert_eq!(overdriven.value(0.25, 0), 1.0);
        assert_eq!(overdriven.value(0.75, 0), -1.0);
        assert!((overdriven.value(0.02, 0) - 4.0 * 0.5 * (2.0 * std::f32::consts::PI * 0.02).sin()).abs() < 1e-4, "below the cut");
        let clicks = Signal::Clicks { every: Duration::from_millis(700), length: Duration::from_millis(2), amplitude: 1.0 };
        assert_eq!(clicks.value(0.001, 0), 1.0);
        assert_eq!(clicks.value(0.003, 0), 0.0);
        assert_eq!(clicks.value(0.7005, 0), 1.0);
        assert_eq!(clicks.value(0.5, 0), 0.0);
    }
}

//! Shared helpers of the integration tests: temp dirs inside the target folder, an event collector,
//! a scripted engine, Goertzel tone detection.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_pipeline::impls::engine::{Engine, Timing};
use audio_pipeline::impls::outbox::SqliteOutbox;
use audio_pipeline::impls::synthetic::{Signal, SourceScript, SpeechClip, SyntheticPlatform, SyntheticPlatformBuilder};
use audio_pipeline::ipc::Phase;
use audio_pipeline::{AppEvent, EngineConfig, EventSink, Outbox, Recorder, SourceSpec, StartRequest, Warning, WarningCode};

/// Temp dir under the worktree's target folder (on D:), removed on drop.
pub fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp dir")
}

/// Event sink that keeps everything.
#[derive(Default)]
pub struct Collector {
    events: Mutex<Vec<AppEvent>>,
}

impl EventSink for Collector {
    fn emit(&self, event: AppEvent) {
        self.events.lock().unwrap_or_else(|p| p.into_inner()).push(event);
    }
}

impl Collector {
    pub fn events(&self) -> Vec<AppEvent> {
        self.events.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Every raised (active) warning with `code`.
    pub fn raised(&self, code: WarningCode) -> Vec<Warning> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                AppEvent::Warning(w) if w.code == code && w.active => Some(w),
                _ => None,
            })
            .collect()
    }

    /// Every clear (inactive warning event) of `code`.
    pub fn cleared(&self, code: WarningCode) -> Vec<Warning> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                AppEvent::Warning(w) if w.code == code && !w.active => Some(w),
                _ => None,
            })
            .collect()
    }

    /// `(at_ms, active)` of every event of warning `code`, in order.
    pub fn warning_events(&self, code: WarningCode) -> Vec<(u64, bool)> {
        self.events()
            .into_iter()
            .filter_map(|e| match e {
                AppEvent::Warning(w) if w.code == code => Some((w.at_ms, w.active)),
                _ => None,
            })
            .collect()
    }

    pub fn count(&self, pred: impl Fn(&AppEvent) -> bool) -> usize {
        self.events().iter().filter(|e| pred(e)).count()
    }
}

/// Speech fixture (6 s, 16 kHz mono).
pub fn speech_clip() -> Arc<SpeechClip> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("speech-16k-mono-6s.wav");
    Arc::new(SpeechClip::from_wav(&path).expect("speech fixture"))
}

pub fn sine(freq_hz: f32) -> Signal {
    Signal::Sine { freq_hz, amplitude: 0.5 }
}

/// Microphone 440 Hz at 16 kHz mono, application 1000 Hz at 48 kHz stereo.
pub fn default_platform() -> SyntheticPlatformBuilder {
    SyntheticPlatform::builder().unpaced().gated().microphone(SourceScript::new(sine(440.0), 16_000, 1)).app(SourceScript::new(
        sine(1_000.0),
        48_000,
        2,
    ))
}

/// Engine settings for tests: the bitrate is the one the app records at (src-tauri services.rs
/// `RECORDING_OPUS_BITRATE`, D19), not the crate default of 48 kbit/s. At 48 kbit/s the Opus encoder codes two
/// unrelated steady signals as mid only for whole stretches (measured on 2026-12-24: a 440 Hz microphone and a 1 kHz
/// application came back in both channels at half level for 0.3 s at a time), so a test that looks at one channel
/// would check the codec's stereo decision instead of the engine (D64).
pub fn config(dir: &Path) -> EngineConfig {
    EngineConfig {
        recordings_dir: dir.join("recordings"),
        database_path: dir.join("outbox.sqlite3"),
        segment_seconds: 10,
        opus_bitrate: 64_000,
        ..EngineConfig::default()
    }
}

pub fn request(source: SourceSpec) -> StartRequest {
    StartRequest {
        source,
        microphone_id: None,
        microphone_role: audio_pipeline::MicrophoneRole::Communications,
        record_microphone: true,
        consent_confirmed: true,
        notice_copied: false,
        title: Some("Test call".to_string()),
    }
}

/// A scripted engine with its platform, events and folders.
pub struct Rig {
    pub platform: Arc<SyntheticPlatform>,
    pub engine: Engine,
    pub events: Arc<Collector>,
    pub dir: tempfile::TempDir,
    pub db: PathBuf,
    gate: Duration,
    paused_since: Option<Duration>,
    paused_total: Duration,
}

impl Rig {
    pub fn new(builder: SyntheticPlatformBuilder, prefix: &str) -> Self {
        Self::with_config(builder, prefix, |_| {})
    }

    pub fn with_config(builder: SyntheticPlatformBuilder, prefix: &str, tweak: impl FnOnce(&mut EngineConfig)) -> Self {
        let dir = temp_dir(prefix);
        let platform = Arc::new(builder.build());
        let events = Arc::new(Collector::default());
        let mut cfg = config(dir.path());
        tweak(&mut cfg);
        let db = cfg.database_path.clone();
        let outbox = SqliteOutbox::open(&db).expect("outbox");
        let mut engine = Engine::new(platform.clone(), Box::new(outbox), events.clone(), cfg).expect("engine");
        // Unpaced sources keep the queues to the encoder and the analysis full, and on a loaded machine a slow SQLite
        // commit is no stalled disk: the rig's writers count as not answering only after 30 s (question 32). The tests
        // of a stalled disk set their own deadlines.
        engine.set_timing(Timing { disk_stall_after: Duration::from_secs(30), ..Timing::default() });
        Self { platform, engine, events, dir, db, gate: Duration::ZERO, paused_since: None, paused_total: Duration::ZERO }
    }

    /// A second connection to the journal (like the uploader or a test would open).
    pub fn outbox(&self) -> SqliteOutbox {
        SqliteOutbox::open(&self.db).expect("outbox")
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.dir.path().join("recordings")
    }

    /// Recorded time the engine should reach at gate `t` (pauses excluded).
    fn expected_ms(&self, t: Duration) -> u64 {
        let paused = self.paused_total + self.paused_since.map_or(Duration::ZERO, |p| t.saturating_sub(p));
        t.saturating_sub(paused).as_millis() as u64
    }

    /// Let the gated sources run to virtual time `t` and wait until the engine has emitted (almost) all of it.
    pub fn run_to(&mut self, t: Duration) {
        self.gate = t;
        self.platform.advance_to(t);
        assert!(self.platform.wait_delivered(t, Duration::from_secs(30)), "sources did not reach {t:?}");
        let target = self.expected_ms(t);
        let reached = wait_until(Duration::from_secs(30), || {
            let s = self.engine.status();
            s.phase == Phase::Idle || s.elapsed_ms + 50 >= target
        });
        assert!(reached, "engine did not reach {target} ms (at {} ms)", self.engine.status().elapsed_ms);
    }

    /// Step the gate in `step` increments from the current gate up to `t`; stops early when the engine
    /// stopped by itself.
    pub fn step_to(&mut self, t: Duration, step: Duration) {
        while self.gate < t {
            let next = (self.gate + step).min(t);
            self.run_to(next);
            if self.engine.status().phase == Phase::Idle {
                return;
            }
        }
    }

    /// Pause at the current gate.
    pub fn pause(&mut self) {
        self.engine.pause().expect("pause");
        self.paused_since = Some(self.gate);
    }

    /// Resume at the current gate.
    pub fn resume(&mut self) {
        self.engine.resume().expect("resume");
        if let Some(p) = self.paused_since.take() {
            self.paused_total += self.gate.saturating_sub(p);
        }
    }
}

pub fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

/// One channel of interleaved stereo.
pub fn channel(interleaved: &[f32], ch: usize) -> Vec<f32> {
    interleaved.as_chunks::<2>().0.iter().map(|f| f[ch]).collect()
}

/// Goertzel magnitude of `freq` in `x` (normalised to the amplitude of a full-scale sine).
pub fn tone(x: &[f32], freq: f32, rate: f32) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    let w = 2.0 * std::f64::consts::PI * f64::from(freq) / f64::from(rate);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = f64::from(v) + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    (2.0 * power.max(0.0).sqrt() / x.len() as f64) as f32
}

/// Samples `[a_s, b_s)` (seconds) of a 48 kHz mono signal.
pub fn window(x: &[f32], a_s: f32, b_s: f32) -> &[f32] {
    let a = ((a_s * 48_000.0) as usize).min(x.len());
    let b = ((b_s * 48_000.0) as usize).min(x.len());
    &x[a..b]
}

pub fn rms(x: &[f32]) -> f32 {
    if x.is_empty() {
        return 0.0;
    }
    (x.iter().map(|v| f64::from(*v) * f64::from(*v)).sum::<f64>() / x.len() as f64).sqrt() as f32
}

/// Start, run to `t` (gated), stop; returns the recording id.
pub fn record_for(rig: &mut Rig, t: Duration) -> String {
    let info = rig.engine.start(&request(SyntheticPlatform::app_spec())).expect("start");
    rig.run_to(t);
    let done = rig.engine.stop().expect("stop");
    assert_eq!(done.id, info.id);
    info.id
}

pub fn outbox_dyn(o: &SqliteOutbox) -> &dyn Outbox {
    o
}

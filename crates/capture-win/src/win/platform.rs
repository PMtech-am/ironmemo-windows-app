//! `AudioPlatform` for Windows: capability probe, source enumeration, opening of capture sources and the
//! small OS services the engine needs (clock, free disk space, keep-awake, test tone, the default output's id).
//!
//! Calls that touch COM run on a short-lived helper thread with its own MTA (`run_in_mta`), so the caller
//! (possibly a UI thread in an STA) never shares an apartment with a WASAPI object.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use audio_pipeline::ipc::{AppSource, MicrophoneInfo, MicrophoneRole, PlatformCapabilities, ProcessCaptureSupport, SourceSpec};
use audio_pipeline::{AudioPlatform, CaptureSource, PipelineError, Result, PROCESS_CAPTURE_MIN_BUILD_EXPERIMENTAL};
use wasapi::{DeviceEnumerator, Direction, Role};

use super::clock::qpc_now_ns;
use super::com::run_in_mta;
use super::devices::{list_microphones, system_output_available, wasapi_error, wasapi_failure};
use super::power::{self, HighQos, PowerRequest};
use super::process::{file_description, file_name, process_snapshot, OpenProcessError, ProcessHandle};
use super::render::{render_tone, ToneSpec};
use super::sessions::render_sessions;
use super::source::{sample_candidates, Plan, WasapiSource};
use crate::apps::{exe_stem, filetime_to_unix_ms, group_sources, known_app_label, ProcessTable, SessionEntry};
use crate::hresult::AudioFailure;
use crate::output::OutputCandidate;
use crate::{os, process_capture_support};

/// The WASAPI implementation of [`AudioPlatform`].
#[derive(Debug)]
pub struct WindowsAudioPlatform {
    os_build: u32,
    process_capture: ProcessCaptureSupport,
    /// While a recording runs: no idle sleep, and the process tagged high QoS when Windows allowed it (D62).
    keep_awake: Mutex<Option<(PowerRequest, Option<HighQos>)>>,
}

impl WindowsAudioPlatform {
    /// Probe the OS build and check that the audio device enumerator can be created.
    pub fn new() -> Result<Self> {
        let os_build = os::build();
        run_in_mta("capture-win-probe", || DeviceEnumerator::new().map(drop).map_err(|e| wasapi_error("audio device enumerator", &e)))?;
        Ok(Self { os_build, process_capture: process_capture_support(os_build), keep_awake: Mutex::new(None) })
    }
}

/// Executable names are compared case-insensitively, with or without the extension (`Zoom` = `zoom.exe`).
fn exe_names_match(actual: &str, expected: &str) -> bool {
    actual.eq_ignore_ascii_case(expected) || exe_stem(actual).eq_ignore_ascii_case(exe_stem(expected))
}

/// Largest accepted difference between the expected and the actual start time. Both values come from the
/// same FILETIME truncated to milliseconds; the tolerance only absorbs a rounding done by a caller.
const START_TIME_TOLERANCE_MS: u64 = 1;

/// Open the root process of a process-tree spec and prove it is the process the caller means: alive, the
/// same start time (PID reuse) and the same executable. Process loopback of a dead or wrong PID streams
/// zeros without any error, so this check is the only protection.
fn verify_target(pid: u32, started_at_ms: Option<u64>, exe_name: &str) -> Result<ProcessHandle> {
    if pid == 0 || pid == 4 {
        return Err(PipelineError::InvalidArgument(format!("PID {pid} is a system process, not an application")));
    }
    let handle = match ProcessHandle::open(pid) {
        Ok(handle) => handle,
        Err(OpenProcessError::NotRunning) => {
            return Err(PipelineError::SourceUnavailable(format!("process {pid} is not running")));
        }
        Err(OpenProcessError::AccessDenied(reason)) => {
            return Err(PipelineError::SourceUnavailable(format!("process {pid} cannot be opened: {reason}")));
        }
    };
    if handle.has_exited() {
        return Err(PipelineError::SourceUnavailable(format!("process {pid} has exited")));
    }
    if let Some(expected) = started_at_ms {
        match handle.creation_time().and_then(filetime_to_unix_ms) {
            Some(actual) if actual.abs_diff(expected) <= START_TIME_TOLERANCE_MS => {}
            Some(actual) => {
                return Err(PipelineError::SourceUnavailable(format!(
                    "process {pid} started at {actual} ms, not at {expected} ms: the PID now belongs to another process"
                )));
            }
            None => {
                return Err(PipelineError::SourceUnavailable(format!(
                    "the start time of process {pid} cannot be read, so a reused PID cannot be ruled out"
                )));
            }
        }
    }
    if !exe_name.is_empty() {
        if let Some(path) = handle.image_path() {
            let actual = file_name(&path);
            if !exe_names_match(actual, exe_name) {
                return Err(PipelineError::SourceUnavailable(format!("process {pid} runs {actual}, not {exe_name}")));
            }
        }
    }
    Ok(handle)
}

/// Display label of an unrecognised application: the version resource's FileDescription, else the
/// executable name without its extension.
fn app_label(pid: u32, exe_name: &str) -> String {
    ProcessHandle::open(pid)
        .ok()
        .and_then(|handle| handle.image_path())
        .and_then(|path| file_description(&path))
        .unwrap_or_else(|| exe_stem(exe_name).to_string())
}

/// The wasapi role of the Windows default microphone the person chose (revision 2, question 20).
fn wasapi_role(role: MicrophoneRole) -> wasapi::Role {
    match role {
        MicrophoneRole::Console => wasapi::Role::Console,
        MicrophoneRole::Communications => wasapi::Role::Communications,
    }
}

impl AudioPlatform for WindowsAudioPlatform {
    fn capabilities(&self) -> PlatformCapabilities {
        let system_output_capture = run_in_mta("capture-win-caps", || Ok(system_output_available())).unwrap_or(false);
        PlatformCapabilities {
            os_build: self.os_build,
            process_capture: self.process_capture,
            system_output_capture,
            remote_session: os::remote_session(),
        }
    }

    fn list_app_sources(&self) -> Result<Vec<AppSource>> {
        // Sessions first, processes second: every process that owns a listed session and is still running
        // is then in the snapshot.
        let sessions = run_in_mta("capture-win-sessions", || {
            let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error("audio device enumerator", &e))?;
            Ok(render_sessions(&enumerator, false).into_iter().map(|s| SessionEntry { pid: s.pid, active: s.active }).collect::<Vec<_>>())
        })?;
        let entries =
            process_snapshot(true).map_err(|e| PipelineError::SourceUnavailable(format!("process snapshot failed: {}", e.message())))?;
        let table = ProcessTable::new(entries);
        let groups = group_sources(&table, &sessions, std::process::id());
        Ok(groups
            .into_iter()
            .map(|group| {
                let label = match group.known_app {
                    Some(app) => known_app_label(app).to_string(),
                    None => app_label(group.root_pid, &group.exe_name),
                };
                AppSource {
                    root_pid: group.root_pid,
                    root_started_at_ms: group.root_created.and_then(filetime_to_unix_ms),
                    exe_name: group.exe_name,
                    label,
                    known_app: group.known_app,
                    process_count: group.process_count,
                    has_audio_session: group.has_audio_session,
                    playing: group.playing,
                    notes: group.notes,
                }
            })
            .collect())
    }

    fn list_microphones(&self) -> Result<Vec<MicrophoneInfo>> {
        run_in_mta("capture-win-microphones", list_microphones)
    }

    fn open(&self, spec: &SourceSpec) -> Result<Box<dyn CaptureSource>> {
        let source = match spec {
            SourceSpec::ProcessTree { root_pid, root_started_at_ms, exe_name, .. } => {
                if self.process_capture == ProcessCaptureSupport::Unavailable {
                    return Err(PipelineError::Unsupported(format!(
                        "per-application capture needs Windows build {PROCESS_CAPTURE_MIN_BUILD_EXPERIMENTAL} or later \
                         (this is build {}); record the system output instead",
                        self.os_build
                    )));
                }
                let target = verify_target(*root_pid, *root_started_at_ms, exe_name)?;
                WasapiSource::open(spec.clone(), Plan::ProcessTree { pid: *root_pid }, Some(target))?
            }
            SourceSpec::SystemOutput { device_id, .. } => {
                WasapiSource::open(spec.clone(), Plan::SystemOutput { device_id: device_id.clone() }, None)?
            }
            SourceSpec::Microphone { device_id, default_role, .. } => {
                let plan = Plan::Microphone { device_id: device_id.clone(), role: wasapi_role(*default_role) };
                WasapiSource::open(spec.clone(), plan, None)?
            }
        };
        Ok(Box::new(source))
    }

    fn now_ns(&self) -> u64 {
        qpc_now_ns()
    }

    fn free_disk_bytes(&self, path: &Path) -> Result<u64> {
        power::free_disk_bytes(path)
    }

    fn set_keep_awake(&self, active: bool) -> Result<()> {
        let mut slot = self.keep_awake.lock().unwrap_or_else(PoisonError::into_inner);
        if active {
            if slot.is_none() {
                let request = PowerRequest::system_required()?;
                // Best effort: a refusal leaves the system's own QoS heuristics, the recording goes on.
                let qos = HighQos::enter().inspect_err(|e| tracing::warn!(error = %e, "could not tag the process high QoS")).ok();
                *slot = Some((request, qos));
            }
        } else {
            // Dropping the request clears it; dropping the QoS guard restores the earlier power throttling.
            *slot = None;
        }
        Ok(())
    }

    fn play_test_tone(&self, frequency_hz: f32, duration: Duration, amplitude: f32) -> Result<()> {
        let spec = ToneSpec { frequency_hz, amplitude, duration };
        spec.validate()?;
        run_in_mta("capture-win-tone", || render_tone(&spec, &mut || {}))
    }

    fn default_output_id(&self) -> Result<Option<String>> {
        run_in_mta("capture-win-default-output", default_output_id)
    }
}

/// Endpoint id of the console default render endpoint: the device [`render_tone`] (and so `play_test_tone`)
/// plays on. `Ok(None)` when Windows has no default output (no active render endpoint). Must run in an MTA.
fn default_output_id() -> Result<Option<String>> {
    let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error("audio device enumerator", &e))?;
    match enumerator.get_default_device_for_role(Direction::Render, Role::Console) {
        Ok(device) => device.get_id().map(Some).map_err(|e| wasapi_error("default output id", &e)),
        Err(error) if wasapi_failure(&error) == AudioFailure::NotFound => Ok(None),
        Err(error) => Err(wasapi_error("default output device", &error)),
    }
}

impl WindowsAudioPlatform {
    /// The candidates «Весь звук ПК» without an endpoint id chooses from ([`crate::output::choose_output`]):
    /// every active output with its default roles and mute, the most call-like class of its sessions, and whether
    /// one of those sessions was audible while their meters were read every 50 ms for `listen`.
    pub fn output_candidates(&self, listen: Duration) -> Result<Vec<OutputCandidate>> {
        run_in_mta("capture-win-outputs", move || {
            let enumerator = DeviceEnumerator::new().map_err(|e| wasapi_error("audio device enumerator", &e))?;
            Ok(sample_candidates(&enumerator, listen, true))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_names_compare_without_case_and_extension() {
        assert!(exe_names_match("Zoom.exe", "zoom.exe"));
        assert!(exe_names_match("Zoom.exe", "Zoom"));
        assert!(exe_names_match("ms-teams.exe", "MS-TEAMS.EXE"));
        assert!(!exe_names_match("Zoom.exe", "Teams.exe"));
        assert!(!exe_names_match("chrome.exe", "chrome_proxy.exe"));
    }

    #[test]
    fn system_pids_and_missing_processes_are_rejected_before_activation() {
        assert!(matches!(verify_target(0, None, ""), Err(PipelineError::InvalidArgument(_))));
        assert!(matches!(verify_target(4, None, ""), Err(PipelineError::InvalidArgument(_))));
        assert!(matches!(verify_target(0x7FFF_FFF0, None, ""), Err(PipelineError::SourceUnavailable(_))));
    }

    #[test]
    fn the_own_process_passes_verification_only_with_its_real_identity() {
        let pid = std::process::id();
        let started = super::super::process::process_start_time_ms(pid).expect("own start time");
        let exe = std::env::current_exe().expect("own exe");
        let exe_name = exe.file_name().and_then(|n| n.to_str()).expect("utf-8 exe name").to_string();
        assert!(verify_target(pid, Some(started), &exe_name).is_ok());
        assert!(verify_target(pid, None, "").is_ok());
        let reused = verify_target(pid, Some(started.saturating_sub(60_000)), &exe_name);
        assert!(matches!(reused, Err(PipelineError::SourceUnavailable(m)) if m.contains("another process")));
        let wrong_exe = verify_target(pid, Some(started), "Zoom.exe");
        assert!(matches!(wrong_exe, Err(PipelineError::SourceUnavailable(m)) if m.contains("Zoom.exe")));
    }

    #[test]
    fn keep_awake_is_idempotent_in_both_directions() {
        let _serial = power::QOS_TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let platform = WindowsAudioPlatform {
            os_build: os::build(),
            process_capture: process_capture_support(os::build()),
            keep_awake: Mutex::new(None),
        };
        platform.set_keep_awake(true).expect("first request");
        let tagged = platform.keep_awake.lock().expect("lock").as_ref().is_some_and(|(_, qos)| qos.is_some());
        assert!(tagged, "the process is tagged high QoS while a recording runs (D62)");
        platform.set_keep_awake(true).expect("second request is a no-op");
        platform.set_keep_awake(false).expect("release");
        platform.set_keep_awake(false).expect("second release is a no-op");
        assert!(platform.keep_awake.lock().expect("lock").is_none());
    }
}

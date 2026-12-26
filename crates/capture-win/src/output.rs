//! Which render endpoint "Весь звук ПК" records when the user did not pick one.
//!
//! Windows has two default outputs: the console default (speakers) and the communications default (often
//! a headset). Meeting apps may also play to an endpoint of their own choice. Looping back only the
//! console default then records nothing of the call, so the endpoint is chosen by what is playing on it:
//! an active session of a meeting app beats a browser, a browser beats any other active session, and any
//! active session beats silence. Inside one class the output where that class is actually audible wins
//! (founder answer 19 Б: a call app often keeps an active but silent stream on the speakers while the call
//! plays in the headset); then ties go to the console default, then to the communications default.
//!
//! Audible: a session of the endpoint's most call-like class showed a session-meter peak
//! (`IAudioMeterInformation`, read every 50 ms) above 0.01 (-40 dBFS, the "playing" threshold of
//! AUDIO-POLICY.md, [`crate::detect::SESSION_PLAYING_PEAK`]) at least once within the recent window, and the
//! endpoint is not muted. The window is the time since the previous check (1.5 s) for a running loopback, and
//! a short listen when the loopback opens and the classes tie. Only the top class counts, so music on another
//! output never makes that output win against a call (a pause in the call does not hand the recording to it).
//!
//! A running loopback moves only when another endpoint is strictly better: a more call-like class; the same
//! class audible there and not here; or, while nothing at all plays on either, the console default the
//! user switched to. Two endpoints of the same class that are both audible, or both silent while something is
//! active on them (a pause in the call), keep the recording where it is. The Windows layer asks for the same
//! answer twice in a row (1.5 s apart) before it reopens. Pure and platform independent (unit-tested).

use audio_pipeline::ipc::KnownApp;

use crate::apps::{is_browser, known_app};

/// What plays on an endpoint, ordered from least to most likely call audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputActivity {
    /// No active session.
    Silent,
    /// An active session of some other application.
    Other,
    /// An active session of a browser (web calls, but also any web audio).
    Browser,
    /// An active session of a desktop meeting app (Teams, Zoom, Discord, Slack, Telegram, WhatsApp).
    CallApp,
}

/// Activity class of the application that owns an active session (`exe_name` of its root process).
pub fn activity_of_owner(exe_name: &str, package_family: Option<&str>) -> OutputActivity {
    match known_app(exe_name, package_family) {
        Some(KnownApp::Chrome | KnownApp::Edge) => OutputActivity::Browser,
        Some(_) => OutputActivity::CallApp,
        None if is_browser(exe_name) => OutputActivity::Browser,
        None => OutputActivity::Other,
    }
}

/// One active render endpoint as the chooser sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputCandidate {
    /// Endpoint id.
    pub id: String,
    /// It is the console default output.
    pub is_console_default: bool,
    /// It is the communications default output.
    pub is_communications_default: bool,
    /// The most call-like active session on it.
    pub activity: OutputActivity,
    /// A session of that class was audible on it within the recent window, and the endpoint is not muted.
    pub audible: bool,
}

/// An active render endpoint as the Windows layer read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputEndpoint {
    /// Endpoint id.
    pub id: String,
    /// It is the console default output.
    pub is_console_default: bool,
    /// It is the communications default output.
    pub is_communications_default: bool,
    /// It is muted: nothing on it is audible (and its loopback is digital silence).
    pub muted: bool,
}

/// An active audio session of another process, as the Windows layer read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionObservation {
    /// Render endpoint the session plays on.
    pub endpoint_id: String,
    /// Class of the session's owner ([`activity_of_owner`]).
    pub activity: OutputActivity,
    /// Its meter showed sound (above 0.01) within the audibility window.
    pub audible: bool,
}

/// The candidates for `endpoints`: each one's most call-like session class ([`OutputActivity::Silent`]
/// without sessions), audible when a session of exactly that class was audible and the endpoint is not muted.
pub fn build_candidates(endpoints: &[OutputEndpoint], sessions: &[SessionObservation]) -> Vec<OutputCandidate> {
    endpoints
        .iter()
        .map(|endpoint| {
            let on_endpoint = || sessions.iter().filter(|s| s.endpoint_id == endpoint.id);
            let activity = on_endpoint().map(|s| s.activity).max().unwrap_or(OutputActivity::Silent);
            let audible = !endpoint.muted && on_endpoint().any(|s| s.activity == activity && s.audible);
            OutputCandidate {
                id: endpoint.id.clone(),
                is_console_default: endpoint.is_console_default,
                is_communications_default: endpoint.is_communications_default,
                activity,
                audible,
            }
        })
        .collect()
}

/// Whether audibility could change [`choose_output`]'s answer: the most call-like class above
/// [`OutputActivity::Silent`] is shared by two or more endpoints (otherwise the class alone decides and the
/// session meters need not be read before opening).
pub fn audibility_matters(candidates: &[OutputCandidate]) -> bool {
    let Some(top) = candidates.iter().map(|c| c.activity).max() else { return false };
    top > OutputActivity::Silent && candidates.iter().filter(|c| c.activity == top).count() > 1
}

/// Index of the endpoint to record: the highest activity; inside it the audible endpoint; ties go to the
/// console default, then the communications default, then the earlier entry. `None` only for an empty list.
pub fn choose_output(candidates: &[OutputCandidate]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (index, candidate) in candidates.iter().enumerate() {
        let better = match best {
            None => true,
            Some(b) => rank(candidate) > rank(&candidates[b]),
        };
        if better {
            best = Some(index);
        }
    }
    best
}

fn rank(candidate: &OutputCandidate) -> (OutputActivity, bool, bool, bool) {
    (candidate.activity, candidate.audible, candidate.is_console_default, candidate.is_communications_default)
}

/// Should a running loopback of `current` move to `best` (the result of [`choose_output`])? Only when `best`
/// is strictly more call-like; or of the same class, audible while `current` is not; or when nothing plays on
/// either and `best` is the console default while `current` no longer is (the user changed the default output,
/// or the call on another endpoint ended).
pub fn should_move(current: &OutputCandidate, best: &OutputCandidate) -> bool {
    if best.id == current.id {
        return false;
    }
    if best.activity != current.activity {
        return best.activity > current.activity;
    }
    if best.audible != current.audible {
        return best.audible;
    }
    best.activity == OutputActivity::Silent && best.is_console_default && !current.is_console_default
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: &str, console: bool, comms: bool, activity: OutputActivity) -> OutputCandidate {
        OutputCandidate { id: id.into(), is_console_default: console, is_communications_default: comms, activity, audible: false }
    }

    fn heard(id: &str, console: bool, comms: bool, activity: OutputActivity) -> OutputCandidate {
        OutputCandidate { audible: true, ..c(id, console, comms, activity) }
    }

    fn endpoint(id: &str, console: bool, comms: bool, muted: bool) -> OutputEndpoint {
        OutputEndpoint { id: id.into(), is_console_default: console, is_communications_default: comms, muted }
    }

    fn session(endpoint: &str, activity: OutputActivity, audible: bool) -> SessionObservation {
        SessionObservation { endpoint_id: endpoint.into(), activity, audible }
    }

    #[test]
    fn owners_are_classified_by_root_executable() {
        assert_eq!(activity_of_owner("ms-teams.exe", None), OutputActivity::CallApp);
        assert_eq!(activity_of_owner("Zoom.exe", None), OutputActivity::CallApp);
        assert_eq!(activity_of_owner("x.exe", Some("MSTeams_8wekyb3d8bbwe")), OutputActivity::CallApp);
        assert_eq!(activity_of_owner("chrome.exe", None), OutputActivity::Browser);
        assert_eq!(activity_of_owner("msedge.exe", None), OutputActivity::Browser);
        assert_eq!(activity_of_owner("spotify.exe", None), OutputActivity::Other);
    }

    #[test]
    fn call_on_the_headset_beats_silent_speakers() {
        let list = [c("speakers", true, false, OutputActivity::Silent), c("headset", false, true, OutputActivity::CallApp)];
        assert_eq!(choose_output(&list), Some(1));
    }

    #[test]
    fn call_app_beats_a_browser_on_the_console_default() {
        let list = [c("speakers", true, false, OutputActivity::Browser), c("headset", false, true, OutputActivity::CallApp)];
        assert_eq!(choose_output(&list), Some(1));
    }

    #[test]
    fn call_app_on_a_third_endpoint_is_found() {
        let list = [
            c("speakers", true, false, OutputActivity::Other),
            c("headset", false, true, OutputActivity::Silent),
            c("usb-dac", false, false, OutputActivity::CallApp),
        ];
        assert_eq!(choose_output(&list), Some(2));
    }

    #[test]
    fn ties_go_to_the_console_default_then_communications() {
        let quiet = [
            c("a", false, false, OutputActivity::Silent),
            c("comms", false, true, OutputActivity::Silent),
            c("console", true, false, OutputActivity::Silent),
        ];
        assert_eq!(choose_output(&quiet), Some(2));
        let no_console = [c("a", false, false, OutputActivity::Other), c("comms", false, true, OutputActivity::Other)];
        assert_eq!(choose_output(&no_console), Some(1));
        let same = [c("a", false, false, OutputActivity::Other), c("b", false, false, OutputActivity::Other)];
        assert_eq!(choose_output(&same), Some(0));
        assert_eq!(choose_output(&[]), None);
    }

    #[test]
    fn a_running_loopback_moves_only_for_something_better() {
        let speakers_quiet = c("speakers", true, false, OutputActivity::Silent);
        let headset_call = c("headset", false, true, OutputActivity::CallApp);
        assert!(should_move(&speakers_quiet, &headset_call));
        // The call ended: back to the console default.
        let headset_quiet = c("headset", false, true, OutputActivity::Silent);
        assert!(should_move(&headset_quiet, &speakers_quiet));
        // Something equally call-like elsewhere that is not the console default: stay.
        let other_quiet = c("usb", false, false, OutputActivity::Silent);
        assert!(!should_move(&headset_quiet, &other_quiet));
        // Music on the speakers does not pull the loopback away from a running call.
        let speakers_music = c("speakers", true, false, OutputActivity::Other);
        assert!(!should_move(&headset_call, &speakers_music));
        // The user changed the console default while nothing plays.
        let old_default = c("old", false, false, OutputActivity::Silent);
        let new_default = c("new", true, false, OutputActivity::Silent);
        assert!(should_move(&old_default, &new_default));
        assert!(!should_move(&new_default, &new_default));
    }

    #[test]
    fn ranking_prefers_the_output_that_is_actually_audible() {
        // Founder answer 19 (A44): the call app keeps an active but silent stream on the speakers (the console
        // default) while the call plays in the headset. Same class on both: the audible one wins.
        let speakers_silent_stream = c("speakers", true, false, OutputActivity::CallApp);
        let headset_call = heard("headset", false, true, OutputActivity::CallApp);
        let list = [speakers_silent_stream.clone(), headset_call.clone()];
        assert_eq!(choose_output(&list), Some(1));
        // A running loopback of the silent speakers moves to the call.
        assert!(should_move(&speakers_silent_stream, &headset_call));

        // Audibility never lets a lower class beat a higher one: music on the speakers against the call app's
        // silent stream in the headset (a pause in the call) keeps the call.
        let speakers_music = heard("speakers", true, false, OutputActivity::Other);
        let headset_pause = c("headset", false, true, OutputActivity::CallApp);
        assert_eq!(choose_output(&[speakers_music.clone(), headset_pause.clone()]), Some(1));
        assert!(!should_move(&headset_pause, &speakers_music));

        // A pause in the call recorded from the headset while the call app's silent stream sits on the speakers:
        // the console default wins the tie for a fresh choice, but a running loopback stays.
        assert_eq!(choose_output(&[speakers_silent_stream.clone(), headset_pause.clone()]), Some(0));
        assert!(!should_move(&headset_pause, &speakers_silent_stream));
        // Both audible: the console default wins a fresh choice, a running loopback of the other one stays.
        let speakers_call = heard("speakers", true, false, OutputActivity::CallApp);
        assert_eq!(choose_output(&[headset_call.clone(), speakers_call.clone()]), Some(1));
        assert!(!should_move(&headset_call, &speakers_call));

        // The builder: audibility counts only for sessions of the endpoint's top class, and never on a muted
        // endpoint.
        let endpoints = [endpoint("speakers", true, false, false), endpoint("headset", false, true, false)];
        let sessions = [
            session("speakers", OutputActivity::CallApp, false),
            session("speakers", OutputActivity::Other, true),
            session("headset", OutputActivity::CallApp, true),
        ];
        let built = build_candidates(&endpoints, &sessions);
        assert_eq!(
            built,
            vec![c("speakers", true, false, OutputActivity::CallApp), heard("headset", false, true, OutputActivity::CallApp)]
        );
        assert_eq!(choose_output(&built), Some(1), "music on the speakers does not count for the call class");
        assert!(audibility_matters(&built));
        let muted = [endpoint("speakers", true, false, false), endpoint("headset", false, true, true)];
        let built = build_candidates(&muted, &sessions);
        assert!(!built[1].audible, "a muted headset is not audible");
        assert_eq!(choose_output(&built), Some(0));
        let lone = build_candidates(&endpoints, &[session("headset", OutputActivity::Other, true)]);
        assert_eq!(lone[0], c("speakers", true, false, OutputActivity::Silent));
        assert!(!audibility_matters(&lone), "one active endpoint: the class decides");
        assert!(!audibility_matters(&build_candidates(&endpoints, &[])), "nothing plays anywhere");
        assert!(!audibility_matters(&[]));
    }
}

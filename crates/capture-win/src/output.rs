//! Which render endpoint "Весь звук ПК" records when the user did not pick one.
//!
//! Windows has two default outputs: the console default (speakers) and the communications default (often
//! a headset). Meeting apps may also play to an endpoint of their own choice. Looping back only the
//! console default then records nothing of the call, so the endpoint is chosen by what is playing on it:
//! an active session of a meeting app beats a browser, a browser beats any other active session, and any
//! active session beats silence. Ties go to the console default, then to the communications default.
//! A running loopback moves only when another endpoint is strictly better, or when the console default
//! changed and nothing better plays elsewhere (the Windows layer asks for the same answer twice in a row
//! before it reopens). Pure and platform independent (unit-tested).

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
}

/// Index of the endpoint to record: the highest activity; ties go to the console default, then the
/// communications default, then the earlier entry. `None` only for an empty list.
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

fn rank(candidate: &OutputCandidate) -> (OutputActivity, bool, bool) {
    (candidate.activity, candidate.is_console_default, candidate.is_communications_default)
}

/// Should a running loopback of `current` move to `best` (the result of [`choose_output`])? Only when
/// `best` is strictly more call-like, or equally so and the console default while `current` no longer is
/// (the user changed the default output, or the call on another endpoint ended).
pub fn should_move(current: &OutputCandidate, best: &OutputCandidate) -> bool {
    if best.id == current.id {
        return false;
    }
    best.activity > current.activity || (best.activity == current.activity && best.is_console_default && !current.is_console_default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(id: &str, console: bool, comms: bool, activity: OutputActivity) -> OutputCandidate {
        OutputCandidate { id: id.into(), is_console_default: console, is_communications_default: comms, activity }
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
}

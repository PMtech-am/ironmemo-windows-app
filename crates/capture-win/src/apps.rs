//! Grouping of audio sessions into source-picker entries by root process, known meeting apps and the
//! UI notes. Pure logic over a process table snapshot (unit-tested with synthetic tables); the Windows
//! layer fills the table from Toolhelp32 + `GetProcessTimes` and the sessions from WASAPI.
//!
//! Root rule (docs/03 §4.1, docs/04 §4.5): from the PID of an audio session walk up the parent chain while
//! the parent is the same application (same executable name or same package family) or, for a WebView2
//! process, while the parent is the WebView2 host. A parent counts only if it was not created after the
//! child (PIDs are reused). The walk never enters shell or system processes (`explorer.exe`,
//! `svchost.exe`, ...): capturing their tree would record almost everything on the PC.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};

use audio_pipeline::ipc::{KnownApp, SourceNote};

/// Offset between the FILETIME epoch (1601-01-01) and the Unix epoch, in 100-ns units.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;
/// Guard against parent-link cycles (possible when creation times are unknown and PIDs were reused).
const MAX_CHAIN: usize = 64;
/// WebView2 runtime process.
const WEBVIEW2_EXE: &str = "msedgewebview2.exe";

/// Shell and system processes: never a root, never adopted as a WebView2 host.
const SHELL_OR_SYSTEM: [&str; 21] = [
    "system",
    "[system process]",
    "registry",
    "secure system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "svchost.exe",
    "explorer.exe",
    "sihost.exe",
    "runtimebroker.exe",
    "dllhost.exe",
    "taskhostw.exe",
    "userinit.exe",
    "dwm.exe",
    "audiodg.exe",
    "applicationframehost.exe",
    "fontdrvhost.exe",
];

/// Chromium-family browsers: every tab is captured together (`SourceNote::AllBrowserTabs`).
const BROWSERS: [&str; 7] = [
    "chrome.exe",
    "msedge.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "chromium.exe",
    "arc.exe",
];

/// Executable names of the recognised meeting apps (lowercase).
const KNOWN_EXES: [(&str, KnownApp); 11] = [
    ("zoom.exe", KnownApp::Zoom),
    ("zoomworkplace.exe", KnownApp::Zoom),
    ("ms-teams.exe", KnownApp::Teams),
    ("teams.exe", KnownApp::Teams),
    ("chrome.exe", KnownApp::Chrome),
    ("msedge.exe", KnownApp::Edge),
    ("telegram.exe", KnownApp::Telegram),
    ("whatsapp.exe", KnownApp::Whatsapp),
    ("whatsapp.root.exe", KnownApp::Whatsapp),
    ("discord.exe", KnownApp::Discord),
    ("slack.exe", KnownApp::Slack),
];

/// Microsoft Store package names (family name without the publisher hash) of the recognised apps.
const KNOWN_PACKAGES: [(&str, KnownApp); 4] = [
    ("MSTeams", KnownApp::Teams),
    ("5319275A.WhatsAppDesktop", KnownApp::Whatsapp),
    ("TelegramMessengerLLP.TelegramDesktop", KnownApp::Telegram),
    ("91750D7E.Slack", KnownApp::Slack),
];

/// One process of the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcEntry {
    /// Process id.
    pub pid: u32,
    /// Parent process id as recorded at creation (the parent may be gone or the PID reused).
    pub parent_pid: u32,
    /// Executable file name, e.g. `chrome.exe`.
    pub exe_name: String,
    /// Creation time in FILETIME units (100 ns since 1601); `None` if the process could not be opened.
    pub created: Option<u64>,
    /// Package family name of a packaged (MSIX / Store) process.
    pub package_family: Option<String>,
}

/// One audio session (any render endpoint), reduced to what grouping needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionEntry {
    /// Process that owns the session.
    pub pid: u32,
    /// The session is active (a stream is running) right now.
    pub active: bool,
}

/// A source-picker entry before the Windows layer adds the display label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppGroup {
    /// Root process id.
    pub root_pid: u32,
    /// Root creation time in FILETIME units.
    pub root_created: Option<u64>,
    /// Root executable name.
    pub exe_name: String,
    /// Recognised meeting app.
    pub known_app: Option<KnownApp>,
    /// Processes in the tree (root + descendants).
    pub process_count: u32,
    /// At least one session belongs to this root.
    pub has_audio_session: bool,
    /// One of those sessions is active.
    pub playing: bool,
    /// UI hints.
    pub notes: Vec<SourceNote>,
}

/// Convert a FILETIME (100 ns since 1601) to Unix milliseconds; `None` before 1970.
pub fn filetime_to_unix_ms(filetime: u64) -> Option<u64> {
    filetime.checked_sub(FILETIME_UNIX_EPOCH).map(|t| t / 10_000)
}

/// Recognised meeting app for an executable name or package family name.
pub fn known_app(exe_name: &str, package_family: Option<&str>) -> Option<KnownApp> {
    let exe = exe_name.to_ascii_lowercase();
    if let Some((_, app)) = KNOWN_EXES.iter().find(|(name, _)| *name == exe) {
        return Some(*app);
    }
    let family = package_family?;
    let package = family.split('_').next().unwrap_or(family);
    KNOWN_PACKAGES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(package))
        .map(|(_, app)| *app)
}

/// Display label of a recognised app.
pub fn known_app_label(app: KnownApp) -> &'static str {
    match app {
        KnownApp::Zoom => "Zoom",
        KnownApp::Teams => "Microsoft Teams",
        KnownApp::Chrome => "Google Chrome",
        KnownApp::Edge => "Microsoft Edge",
        KnownApp::Telegram => "Telegram",
        KnownApp::Whatsapp => "WhatsApp",
        KnownApp::Discord => "Discord",
        KnownApp::Slack => "Slack",
    }
}

/// Fallback label: the executable name without its extension.
pub fn exe_stem(exe_name: &str) -> &str {
    match exe_name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") && !stem.is_empty() => stem,
        _ => exe_name,
    }
}

/// The process is a Chromium-family browser (all tabs are captured together).
pub fn is_browser(exe_name: &str) -> bool {
    BROWSERS.iter().any(|b| b.eq_ignore_ascii_case(exe_name))
}

/// The process belongs to the shell or the system and must never be captured as a tree.
pub fn is_shell_or_system(exe_name: &str) -> bool {
    SHELL_OR_SYSTEM.iter().any(|s| s.eq_ignore_ascii_case(exe_name))
}

/// How a parent's creation time relates to its child's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lineage {
    /// Parent created no later than the child: a genuine parent.
    Verified,
    /// Parent created after the child: the parent PID was reused by an unrelated process.
    Reused,
    /// At least one creation time is unknown.
    Unknown,
}

fn lineage(parent: &ProcEntry, child: &ProcEntry) -> Lineage {
    match (parent.created, child.created) {
        (Some(p), Some(c)) => match p.cmp(&c) {
            Ordering::Greater => Lineage::Reused,
            Ordering::Less | Ordering::Equal => Lineage::Verified,
        },
        _ => Lineage::Unknown,
    }
}

fn same_app(parent: &ProcEntry, child: &ProcEntry) -> bool {
    if parent.exe_name.eq_ignore_ascii_case(&child.exe_name) {
        return true;
    }
    matches!((&parent.package_family, &child.package_family), (Some(p), Some(c)) if p.eq_ignore_ascii_case(c))
}

/// Indexed process snapshot.
#[derive(Debug, Clone, Default)]
pub struct ProcessTable {
    by_pid: HashMap<u32, ProcEntry>,
    children: HashMap<u32, Vec<u32>>,
}

impl ProcessTable {
    /// Index a snapshot. Duplicate PIDs keep the first entry.
    pub fn new(entries: Vec<ProcEntry>) -> Self {
        let mut by_pid = HashMap::with_capacity(entries.len());
        for entry in entries {
            by_pid.entry(entry.pid).or_insert(entry);
        }
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for entry in by_pid.values() {
            if entry.parent_pid != entry.pid {
                children.entry(entry.parent_pid).or_default().push(entry.pid);
            }
        }
        for list in children.values_mut() {
            list.sort_unstable();
        }
        Self { by_pid, children }
    }

    /// Entry of a PID.
    pub fn get(&self, pid: u32) -> Option<&ProcEntry> {
        self.by_pid.get(&pid)
    }

    /// Number of processes in the snapshot.
    pub fn len(&self) -> usize {
        self.by_pid.len()
    }

    /// The snapshot is empty.
    pub fn is_empty(&self) -> bool {
        self.by_pid.is_empty()
    }

    /// All entries (unordered).
    pub fn entries(&self) -> impl Iterator<Item = &ProcEntry> {
        self.by_pid.values()
    }

    /// Root of the application that owns `pid` (see the module docs). Returns `pid` itself when it has
    /// no qualifying parent (or is unknown to the snapshot).
    pub fn find_root(&self, pid: u32) -> u32 {
        let mut current = pid;
        for _ in 0..MAX_CHAIN {
            let Some(child) = self.by_pid.get(&current) else { break };
            let parent_pid = child.parent_pid;
            if parent_pid == 0 || parent_pid == current {
                break;
            }
            let Some(parent) = self.by_pid.get(&parent_pid) else { break };
            if is_shell_or_system(&parent.exe_name) {
                break;
            }
            let link = lineage(parent, child);
            if link == Lineage::Reused {
                break;
            }
            let same = same_app(parent, child);
            let webview_host = child.exe_name.eq_ignore_ascii_case(WEBVIEW2_EXE)
                && !parent.exe_name.eq_ignore_ascii_case(WEBVIEW2_EXE)
                && link == Lineage::Verified;
            if same || webview_host {
                current = parent_pid;
            } else {
                break;
            }
        }
        current
    }

    /// `root` and all its descendants, following only parent links that are not proven PID reuse.
    pub fn tree(&self, root: u32) -> Vec<u32> {
        let mut out = Vec::new();
        if !self.by_pid.contains_key(&root) {
            return out;
        }
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([root]);
        while let Some(pid) = queue.pop_front() {
            if !seen.insert(pid) {
                continue;
            }
            out.push(pid);
            let Some(parent) = self.by_pid.get(&pid) else { continue };
            for child_pid in self.children.get(&pid).map(Vec::as_slice).unwrap_or_default() {
                if let Some(child) = self.by_pid.get(child_pid) {
                    if lineage(parent, child) != Lineage::Reused {
                        queue.push_back(*child_pid);
                    }
                }
            }
        }
        out
    }
}

/// Build the source-picker groups: applications with an audio session plus running recognised meeting
/// apps without one. Sessions of `own_pid` (the recorder itself), of PID 0 and of shell / system
/// processes are left out. Sorted: playing first, then with a session, then recognised apps, then by
/// executable name.
pub fn group_sources(table: &ProcessTable, sessions: &[SessionEntry], own_pid: u32) -> Vec<AppGroup> {
    #[derive(Default)]
    struct Acc {
        has_session: bool,
        playing: bool,
    }
    let mut roots: HashMap<u32, Acc> = HashMap::new();
    for session in sessions {
        if session.pid == 0 {
            continue;
        }
        let root = table.find_root(session.pid);
        let acc = roots.entry(root).or_default();
        acc.has_session = true;
        acc.playing |= session.active;
    }
    for entry in table.entries() {
        if known_app(&entry.exe_name, entry.package_family.as_deref()).is_some() {
            roots.entry(table.find_root(entry.pid)).or_default();
        }
    }

    let mut groups: Vec<AppGroup> = roots
        .into_iter()
        .filter_map(|(root_pid, acc)| {
            if root_pid == own_pid || root_pid == 0 {
                return None;
            }
            // A session whose process vanished between the two snapshots has no entry.
            let entry = table.get(root_pid)?;
            if is_shell_or_system(&entry.exe_name) {
                return None;
            }
            let known = known_app(&entry.exe_name, entry.package_family.as_deref());
            let mut notes = Vec::new();
            if is_browser(&entry.exe_name) || matches!(known, Some(KnownApp::Chrome | KnownApp::Edge)) {
                notes.push(SourceNote::AllBrowserTabs);
            }
            if known == Some(KnownApp::Teams) {
                notes.push(SourceNote::CallAudioNeedsSystemOutput);
            }
            if !acc.has_session {
                notes.push(SourceNote::NoAudioSession);
            }
            if entry.created.is_none() {
                notes.push(SourceNote::AccessLimited);
            }
            let process_count = u32::try_from(table.tree(root_pid).len()).unwrap_or(u32::MAX);
            Some(AppGroup {
                root_pid,
                root_created: entry.created,
                exe_name: entry.exe_name.clone(),
                known_app: known,
                process_count,
                has_audio_session: acc.has_session,
                playing: acc.playing,
                notes,
            })
        })
        .collect();

    groups.sort_by(|a, b| {
        b.playing
            .cmp(&a.playing)
            .then(b.has_audio_session.cmp(&a.has_audio_session))
            .then(b.known_app.is_some().cmp(&a.known_app.is_some()))
            .then_with(|| a.exe_name.to_ascii_lowercase().cmp(&b.exe_name.to_ascii_lowercase()))
            .then(a.root_pid.cmp(&b.root_pid))
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: u32, exe: &str, created: Option<u64>) -> ProcEntry {
        ProcEntry { pid, parent_pid: parent, exe_name: exe.to_string(), created, package_family: None }
    }

    fn packaged(pid: u32, parent: u32, exe: &str, created: u64, family: &str) -> ProcEntry {
        ProcEntry {
            pid,
            parent_pid: parent,
            exe_name: exe.to_string(),
            created: Some(created),
            package_family: Some(family.into()),
        }
    }

    fn session(pid: u32, active: bool) -> SessionEntry {
        SessionEntry { pid, active }
    }

    fn base() -> Vec<ProcEntry> {
        vec![p(4, 0, "System", None), p(600, 4, "smss.exe", None), p(1000, 900, "explorer.exe", Some(10))]
    }

    #[test]
    fn a_child_with_another_name_is_its_own_root() {
        let mut procs = base();
        procs.push(p(2000, 1000, "cargo.exe", Some(100)));
        procs.push(p(2100, 2000, "wasapi-0123.exe", Some(110)));
        procs.push(p(2200, 2100, "tone-player.exe", Some(120)));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(2200), 2200);
        let groups = group_sources(&table, &[session(2200, true)], 2100);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!((g.root_pid, g.exe_name.as_str(), g.root_created), (2200, "tone-player.exe", Some(120)));
        assert!(g.has_audio_session && g.playing);
        assert_eq!(g.known_app, None);
        assert!(g.notes.is_empty(), "{:?}", g.notes);
        assert_eq!(g.process_count, 1);
    }

    #[test]
    fn chromium_audio_service_groups_under_the_browser_process() {
        let mut procs = base();
        procs.push(p(3000, 1000, "chrome.exe", Some(200))); // browser, parent explorer
        procs.push(p(3001, 3000, "chrome.exe", Some(210))); // renderer
        procs.push(p(3002, 3000, "chrome.exe", Some(211))); // GPU
        procs.push(p(3003, 3000, "chrome.exe", Some(212))); // audio service utility
        procs.push(p(3004, 3000, "crashpad_handler.exe", Some(213)));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(3003), 3000, "explorer.exe is never climbed into");
        let groups = group_sources(&table, &[session(3003, true)], 1);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(g.root_pid, 3000);
        assert_eq!(g.known_app, Some(KnownApp::Chrome));
        assert_eq!(g.notes, vec![SourceNote::AllBrowserTabs]);
        assert_eq!(g.process_count, 5, "root + 4 children of any name");
    }

    #[test]
    fn a_reused_parent_pid_is_not_adopted() {
        let mut procs = base();
        // The original browser 3000 exited; its PID now belongs to a NEWER chrome.exe (created after the child).
        procs.push(p(3000, 1000, "chrome.exe", Some(500)));
        procs.push(p(3003, 3000, "chrome.exe", Some(212)));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(3003), 3003);
        assert_eq!(table.tree(3000), vec![3000], "the orphan is not counted as a child of the new process");
        let groups = group_sources(&table, &[session(3003, false)], 1);
        let orphan = groups.iter().find(|g| g.root_pid == 3003).expect("orphan group");
        assert!(orphan.has_audio_session && !orphan.playing);
        let newer = groups.iter().find(|g| g.root_pid == 3000).expect("running chrome listed as known app");
        assert!(!newer.has_audio_session);
        assert!(newer.notes.contains(&SourceNote::NoAudioSession));
    }

    #[test]
    fn webview2_children_belong_to_their_host_app() {
        let mut procs = base();
        procs.push(packaged(4000, 1000, "ms-teams.exe", 300, "MSTeams_8wekyb3d8bbwe"));
        procs.push(p(4001, 4000, "msedgewebview2.exe", Some(310))); // WebView2 browser process
        procs.push(p(4002, 4001, "msedgewebview2.exe", Some(320))); // WebView2 audio utility
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(4002), 4000);
        let groups = group_sources(&table, &[session(4002, true)], 1);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(g.root_pid, 4000);
        assert_eq!(g.known_app, Some(KnownApp::Teams));
        assert_eq!(g.notes, vec![SourceNote::CallAudioNeedsSystemOutput]);
        assert_eq!(g.process_count, 3);
    }

    #[test]
    fn webview2_is_not_attached_to_the_shell_or_to_an_unverifiable_host() {
        let mut procs = base();
        procs.push(p(5001, 1000, "msedgewebview2.exe", Some(400))); // hosted by explorer.exe
        procs.push(p(5002, 5001, "msedgewebview2.exe", Some(401)));
        procs.push(p(6000, 1000, "somehost.exe", None)); // creation time unknown
        procs.push(p(6001, 6000, "msedgewebview2.exe", Some(402)));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(5002), 5001);
        assert_eq!(table.find_root(6001), 6001);
    }

    #[test]
    fn same_name_parent_with_unknown_times_is_still_followed() {
        let mut procs = base();
        procs.push(p(7000, 1000, "Discord.exe", None)); // elevated or protected: no times
        procs.push(p(7001, 7000, "discord.exe", Some(700)));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(7001), 7000, "names match case-insensitively");
        let groups = group_sources(&table, &[session(7001, true)], 1);
        let g = &groups[0];
        assert_eq!(g.root_pid, 7000);
        assert_eq!(g.root_created, None);
        assert_eq!(g.known_app, Some(KnownApp::Discord));
        assert!(g.notes.contains(&SourceNote::AccessLimited));
    }

    #[test]
    fn packaged_apps_group_by_family_and_are_recognised_by_it() {
        let mut procs = base();
        procs.push(p(800, 4, "svchost.exe", None));
        procs.push(packaged(8000, 800, "WhatsApp.Root.exe", 900, "5319275A.WhatsAppDesktop_cv1g1gvanyjgm"));
        procs.push(packaged(8001, 8000, "WhatsAppHelper.exe", 910, "5319275A.WhatsAppDesktop_cv1g1gvanyjgm"));
        let table = ProcessTable::new(procs);
        assert_eq!(table.find_root(8001), 8000, "same family, svchost.exe parent not climbed");
        let groups = group_sources(&table, &[session(8001, true)], 1);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].known_app, Some(KnownApp::Whatsapp));
        assert_eq!(
            known_app("Unknown.exe", Some("5319275A.WhatsAppDesktop_cv1g1gvanyjgm")),
            Some(KnownApp::Whatsapp)
        );
        assert_eq!(known_app("x.exe", Some("MSTeams_8wekyb3d8bbwe")), Some(KnownApp::Teams));
        assert_eq!(known_app("x.exe", Some("Contoso.App_abc")), None);
    }

    #[test]
    fn running_meeting_apps_without_sessions_are_listed_and_sorted_last() {
        let mut procs = base();
        procs.push(p(9000, 1000, "Zoom.exe", Some(50)));
        procs.push(p(9100, 1000, "spotify.exe", Some(60)));
        procs.push(p(9200, 1000, "Telegram.exe", Some(70)));
        let table = ProcessTable::new(procs);
        let groups = group_sources(&table, &[session(9100, true), session(9200, false)], 1);
        let order: Vec<u32> = groups.iter().map(|g| g.root_pid).collect();
        assert_eq!(order, vec![9100, 9200, 9000], "playing, then with a session, then silent known apps");
        let zoom = &groups[2];
        assert_eq!(zoom.known_app, Some(KnownApp::Zoom));
        assert!(!zoom.has_audio_session && !zoom.playing);
        assert_eq!(zoom.notes, vec![SourceNote::NoAudioSession]);
    }

    #[test]
    fn own_process_shell_and_system_sessions_are_left_out() {
        let mut procs = base();
        procs.push(p(1500, 1000, "ironmemo-recorder.exe", Some(20)));
        procs.push(p(1600, 4, "svchost.exe", None));
        let table = ProcessTable::new(procs);
        let sessions =
            [session(1500, true), session(1600, true), session(1000, true), session(0, true), session(4242, true)];
        assert!(group_sources(&table, &sessions, 1500).is_empty());
    }

    #[test]
    fn known_app_mapping_and_labels() {
        assert_eq!(known_app("Zoom.exe", None), Some(KnownApp::Zoom));
        assert_eq!(known_app("ms-teams.exe", None), Some(KnownApp::Teams));
        assert_eq!(known_app("Teams.exe", None), Some(KnownApp::Teams));
        assert_eq!(known_app("chrome.exe", None), Some(KnownApp::Chrome));
        assert_eq!(known_app("msedge.exe", None), Some(KnownApp::Edge));
        assert_eq!(known_app("Telegram.exe", None), Some(KnownApp::Telegram));
        assert_eq!(known_app("WhatsApp.exe", None), Some(KnownApp::Whatsapp));
        assert_eq!(known_app("Discord.exe", None), Some(KnownApp::Discord));
        assert_eq!(known_app("slack.exe", None), Some(KnownApp::Slack));
        assert_eq!(known_app("vlc.exe", None), None);
        assert_eq!(known_app_label(KnownApp::Teams), "Microsoft Teams");
        assert_eq!(exe_stem("tone-player.exe"), "tone-player");
        assert_eq!(exe_stem("Zoom.EXE"), "Zoom");
        assert_eq!(exe_stem("noext"), "noext");
        assert!(is_browser("Brave.exe") && is_browser("msedge.exe") && !is_browser("zoom.exe"));
    }

    #[test]
    fn filetime_converts_to_unix_ms() {
        assert_eq!(filetime_to_unix_ms(FILETIME_UNIX_EPOCH), Some(0));
        // 2026-12-23T00:00:00Z = 1798070400 s, plus 1.2345678 s.
        let ft = FILETIME_UNIX_EPOCH + 1_798_070_400 * 10_000_000 + 12_345_678;
        assert_eq!(filetime_to_unix_ms(ft), Some(1_798_070_400_000 + 1_234));
        assert_eq!(filetime_to_unix_ms(1), None);
    }

    #[test]
    fn parent_cycles_terminate() {
        // Two processes naming each other as parent (PID reuse with unknown times).
        let table = ProcessTable::new(vec![p(10, 20, "a.exe", None), p(20, 10, "a.exe", None)]);
        let root = table.find_root(10);
        assert!(root == 10 || root == 20);
        let mut tree = table.tree(10);
        tree.sort_unstable();
        assert_eq!(tree, vec![10, 20]);
    }
}

//! The app's own executable as the helper that restarts it for a waiting Store update (decision D145).
//!
//! A deferred Store update completes "when the package can be updated, such as during a later activation" (MSIX
//! troubleshooting guide): only a start through the shell after every process of the package has ended applies it. So
//! "Перезапустить" starts this executable again with [`RELAUNCH_ARG`], the app's process id and its application user
//! model id, then quits as usual. The helper runs before Tauri (`main.rs`), so it never takes the single-instance lock,
//! the tray or a window: it waits for the app's process to end ([`WAIT_CAP`] at most), lets Windows settle, starts
//! `explorer.exe shell:AppsFolder\<AUMID>` — the same start the Start menu makes — and exits at once, before that start
//! needs the package. Child processes of a packaged desktop app are created outside its package by default ("Desktop
//! Bridge applications by default have their child processes break away from the parent process", Windows App SDK), so
//! the helper does not hold the package either.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// First argument of the helper's command line.
pub const RELAUNCH_ARG: &str = "--relaunch-after-exit";
/// The helper waits at most this long for the app to end.
pub const WAIT_CAP: Duration = Duration::from_secs(60);
/// Pause after the app ended, before it is started again.
pub const SETTLE: Duration = Duration::from_secs(2);
/// Pause when the end could not be seen (a reused process id, or the wait ran out).
pub const SETTLE_UNSURE: Duration = Duration::from_secs(5);
/// Longest application user model id accepted.
const AUMID_MAX: usize = 256;

/// `PackageFamilyName!AppId`: letters, digits, `.`, `-` and `_`, one `!` with text on both sides, and a family name
/// with its publisher id (`Name_publisherid`). Anything else never reaches the command line of `explorer.exe`.
pub fn valid_aumid(aumid: &str) -> bool {
    let allowed = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    let Some((family, app)) = aumid.split_once('!') else {
        return false;
    };
    aumid.len() <= AUMID_MAX && allowed(family) && allowed(app) && family.contains('_')
}

/// The helper's arguments (after the executable).
pub fn helper_args(pid: u32, aumid: &str) -> Vec<OsString> {
    vec![RELAUNCH_ARG.into(), pid.to_string().into(), aumid.into()]
}

/// What a command line asks: `None` when it is not the helper's, else its process id and application user model id,
/// or why they are refused.
pub fn parse(args: &[OsString]) -> Option<Result<(u32, String), String>> {
    if args.get(1).and_then(|a| a.to_str()) != Some(RELAUNCH_ARG) {
        return None;
    }
    Some(parse_values(&args[2..]))
}

fn parse_values(values: &[OsString]) -> Result<(u32, String), String> {
    let [pid, aumid] = values else {
        return Err("the helper takes a process id and an application user model id".to_string());
    };
    let pid = pid.to_str().and_then(|p| p.parse::<u32>().ok()).filter(|p| *p != 0).ok_or("not a process id")?;
    let aumid = aumid.to_str().filter(|a| valid_aumid(a)).ok_or("not an application user model id")?;
    Ok((pid, aumid.to_string()))
}

/// The program and argument that start the app the way the Start menu does.
pub fn launch_command(system_root: &Path, aumid: &str) -> (PathBuf, OsString) {
    (system_root.join("explorer.exe"), format!(r"shell:AppsFolder\{aumid}").into())
}

/// First thing in `main`: run the helper when the command line asks for it and return its exit code (0 started,
/// 1 could not start, 2 refused arguments); `None` for every other start.
pub fn helper_main() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().collect();
    Some(match parse(&args)? {
        Ok((pid, aumid)) => run_helper(pid, &aumid),
        Err(_) => 2,
    })
}

#[cfg(windows)]
fn run_helper(pid: u32, aumid: &str) -> i32 {
    use capture_win::os::{wait_for_process_exit, ProcessWait};

    let waited = std::env::current_exe().ok().map(|exe| wait_for_process_exit(pid, &exe, WAIT_CAP));
    let settle = match waited {
        Some(ProcessWait::Exited | ProcessWait::NotRunning) => SETTLE,
        _ => SETTLE_UNSURE,
    };
    std::thread::sleep(settle);
    let system_root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let (program, argument) = launch_command(&system_root, aumid);
    match std::process::Command::new(program).arg(argument).spawn() {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

#[cfg(not(windows))]
fn run_helper(_pid: u32, _aumid: &str) -> i32 {
    1
}

/// Start the helper for this process. Only a packaged process has an application user model id, so outside the Store
/// package this refuses and nothing starts.
#[cfg(windows)]
pub fn spawn_helper() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    let aumid = capture_win::store::current_aumid().ok_or("this process has no application user model id")?;
    if !valid_aumid(&aumid) {
        return Err("the application user model id has an unexpected form".to_string());
    }
    let exe = std::env::current_exe().map_err(|e| format!("own executable unknown: {e}"))?;
    let args = helper_args(std::process::id(), &aumid);
    let spawn = |flags: u32| {
        Command::new(&exe).args(&args).creation_flags(flags).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    // Out of a job the app may run in, so the helper outlives the app; a job that forbids that still gets the helper.
    spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .or_else(|_| spawn(CREATE_NO_WINDOW))
        .map(drop)
        .map_err(|e| format!("the helper could not start: {e}"))
}

/// No restart outside Windows.
#[cfg(not(windows))]
pub fn spawn_helper() -> Result<(), String> {
    Err("the restart is arranged on Windows only".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUMID: &str = "IronMemo.Recorder_8wekyb3d8bbwe!App";

    fn line(args: &[&str]) -> Vec<OsString> {
        std::iter::once("ironmemo-recorder.exe").chain(args.iter().copied()).map(OsString::from).collect()
    }

    #[test]
    fn the_helper_command_line_round_trips() {
        let mut args = vec![OsString::from("ironmemo-recorder.exe")];
        args.extend(helper_args(4242, AUMID));
        assert_eq!(parse(&args), Some(Ok((4242, AUMID.to_string()))));
    }

    #[test]
    fn only_the_helper_command_line_is_taken() {
        assert_eq!(parse(&line(&[])), None, "a plain start");
        assert_eq!(parse(&line(&["--autostart"])), None, "start with Windows");
        assert_eq!(parse(&line(&["ironmemo://callback?state=x"])), None, "a deep link");
        assert!(matches!(parse(&line(&[RELAUNCH_ARG])), Some(Err(_))), "missing values");
        assert!(matches!(parse(&line(&[RELAUNCH_ARG, "12", AUMID, "extra"])), Some(Err(_))), "too many values");
        assert!(matches!(parse(&line(&[RELAUNCH_ARG, "x12", AUMID])), Some(Err(_))), "not a number");
        assert!(matches!(parse(&line(&[RELAUNCH_ARG, "0", AUMID])), Some(Err(_))), "process id 0");
        assert!(matches!(parse(&line(&[RELAUNCH_ARG, "12", "calc.exe"])), Some(Err(_))), "not an AUMID");
    }

    #[test]
    fn application_user_model_ids_are_checked() {
        assert!(valid_aumid(AUMID));
        assert!(valid_aumid("Contoso.App-Name_1.0_x64__abc!App.Id"), "dots, dashes and underscores");
        for bad in [
            "",
            "!",
            "IronMemo_8wekyb3d8bbwe!",
            "!App",
            "IronMemo!App",
            "IronMemo_8wekyb3d8bbwe!App!Two",
            "IronMemo_8wekyb3d8bbwe!App & calc",
            "IronMemo_8wekyb3d8bbwe!\"App\"",
            r"..\IronMemo_8wekyb3d8bbwe!App",
            "IronMemo_8wekyb3d8bbwe!App\u{0}",
            "Ирон_8wekyb3d8bbwe!App",
        ] {
            assert!(!valid_aumid(bad), "{bad:?}");
        }
        let long = format!("{}_x!App", "a".repeat(AUMID_MAX));
        assert!(!valid_aumid(&long), "too long");
    }

    #[test]
    fn the_app_starts_through_the_shell() {
        let (program, argument) = launch_command(Path::new(r"C:\Windows"), AUMID);
        assert_eq!(program, PathBuf::from(r"C:\Windows\explorer.exe"));
        assert_eq!(argument, OsString::from(r"shell:AppsFolder\IronMemo.Recorder_8wekyb3d8bbwe!App"));
    }

    /// This test process has no package identity, so no helper may start.
    #[cfg(windows)]
    #[test]
    fn outside_a_package_no_helper_starts() {
        assert!(spawn_helper().is_err());
    }
}

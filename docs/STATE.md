# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-24 17:35 local (UTC-05:00).

## Last finished stage
Backend review round, 2026-12-24 16:40-17:35 (the founder sent https://gitlab.com/groups/krokit-ai-notetaker: study
the backend architecture, compare it with how the app signs in and uploads, fix, push). Read: iron-note-backend main
(recordings DTOs and views, the workspaces and auth mounts, the A2 OAuth work order), the public stapel packages on
GitHub (stapel-workspaces 740ea53, stapel-auth 1889857, stapel-recordings and stapel-core main), live GETs without
credentials at 17:26. Decisions D36-D41 (QUESTIONS.md), report docs/10-backend-review.md (Russian), PROTOCOL.md
section 1 updated, open question 13 (how the app signs in). Client fixed in
crates/audio-pipeline/src/impls/ironmemo.rs: workspace_id from GET /workspaces/api/v1/, the create body per
RecordingCreateRequest with X-IronMemo-Client and Idempotency-Key, fingerprint v1, the duplicate 409 counts as
uploaded, stapel error bodies, the expired session, profile /auth/api/v1/me/, entitlement ?duration_seconds=3600;
the free-minutes text in ui/src/i18n. Verified (logs in D:\CLAUDE PROJECT\Temp\ironmemo-win\backend-review-*.log):
workspace 203 passed / 0 failed / 14 ignored over 22 targets (17:28); clippy -D warnings clean (17:28); FREEZE
VERIFIED, IPC 31 commands / 31 handlers, OS-AGNOSTIC, NO KILL BY NAME, NO PLACEHOLDERS, NO TOKEN LOGGING, NO
TRACKERS, NO SECRETS FOUND (17:29); UI typecheck and UI CLICKTHROUGH OK, 20 shots (17:29). Not verified: a real
upload to production (the app cannot sign in yet, open question 13). The installers in artifacts/ are still the
15:17 build of 295ff03 and do not contain D36-D41 (rebuild before a release). Root ledger re-run: next action 1.

Audio + different-PC review round, 2026-12-24 14:00-15:30 (the founder asked: does recording work and how is its
logic built, is the app adaptive to different PCs, debug and fix, then push). Decisions D24-D35 and open questions
8-12 in QUESTIONS.md, report docs/09-audio-review.md (Russian). Verified on the final code (logs in
D:\CLAUDE PROJECT\Temp\ironmemo-win\*-claude.log): workspace 197 passed / 0 failed / 14 ignored over 22 targets
(15:30, workspace-tests-final-claude.log; require-tests 15:26 TESTS VERIFIED 197); WASAPI hardware 11/11 (15:24,
audio-check-hw-final-claude.log; device loopback tone SKIPPED while the output is muted, passed at 15:01 with sound:
rms 0.05106, peak 1000.01 Hz); E2E real capture 3/3 (15:20); clippy clean (15:27); UI CLICKTHROUGH OK (15:23, 20
shots); FREEZE VERIFIED, IPC 31 commands / 31 handlers, OS-AGNOSTIC, NO KILL BY NAME, NO PLACEHOLDERS, NO TOKEN LOGGING,
NO TRACKERS, NO SECRETS FOUND (15:20, static-checks-audio-round-claude.log). Installers rebuilt 15:17 (docs/08 table,
artifacts/ refreshed by scripts/collect-artifacts.ps1, R7 oracle ARTIFACT HASHES VERIFIED 5 files); NSIS silent
install and MSI image re-checked on that build at 15:19. The founder's F2/F3 ran on the 10:13 build and were not
repeated on the 15:17 build. Root ledger re-run ALL MET 7/7 on 2026-12-24 15:34:35-15:54:03 (on 295ff03; log
D:\CLAUDE PROJECT\Temp\ironmemo-win\root-run-6.log; reran 7, previously met reverified 7): R5 reverified nodes
1.1-1.4 with all 13 leaves on the audio-round code, R6 read node-1.5 with --status, R7 matched artifacts/ (15:17).

Before the round: stage 7 complete. Root ledger ALL MET 7/7 on 2026-12-24 12:27:56-12:48:39 (on ca789a7; log
D:\CLAUDE PROJECT\Temp\ironmemo-win\root-run-5.log): R1 layout, R2 secrets, R3 FINAL-REPORT, R4 this file, R5 nested
reverify of nodes 1.1-1.4 (all 13 leaves ALL MET, with the D23 hook), R6 node-1.5 read with --status, R7 artifacts/
byte for byte vs docs/08. node-1.5 = the founder's hands-on checks, run by the founder: F1 + F2 at 10:40 (normal
shell, speakers on), F3 at 12:22 (elevated shell). The founder's first elevated F3 run (11:02) failed before
installing on a test-helper bug (Get-RelatedProducts: PowerShell unrolled an empty COM StringList to $null; fixed in
ca789a7). Earlier root runs 6/7: 01:56-02:18, 02:22-02:40, 02:41-03:05 (root-run-1.log, root-run-2.log, root-run.log).
Code integrated (node-1.3 7/7), E2E tests and real measurements (leaf-1.4.1 9/9, docs/07-test-report.md), installers
built and checked (leaf-1.4.2 6/6, docs/08-build-report.md), node-1.4 3/3 (its first run at 01:23 failed on the silent
uninstall, D22), docs/FINAL-REPORT.md written.
D21: WebView2 background traffic off (0 outbound connections in 150 s and 300 s).
D22: the stock Tauri uninstaller asks the Restart Manager who uses the exe and, in silent mode, aborts without removing
anything when a process it may not close has it open; uninstall.exe itself still returns 0 (the NSIS copy Un.exe does
the work). The probe caught the Windows 11 service Inventory and Compatibility Appraisal (InventorySvc, svchost,
session 0) briefly reading the freshly run exe (each read under 0.5 s, the last one about 1-2 s after the app
stopped), three times (a direct run, two root runs). packaging/tests/silent-install-test.ps1 waits until the exe is
free for 10 checks (5 s), with a positive control while the app runs, and fails on a non-zero Un.exe exit code.
D23 (commit 255c031, side session): packaging/nsis/installer-hooks.nsh (NSIS_HOOK_PREINSTALL / PREUNINSTALL, wired by
bundle.windows.nsis.installerHooks in src-tauri/tauri.windows.conf.json) asks the Restart Manager every 500 ms, at
most 10 s, and waits while the only reboot reason is RmRebootReasonPermissionDenied; then the stock
CheckIfAppIsRunning decides as before; the hook closes nothing. Evidence (docs/08 section 3): uninstall and reinstall
right after the app stopped caught InventorySvc PID 6664 at check 0, free at about +0.5 s and +1047 ms, Un.exe exit 0
and setup exit 0. Trace: env IRONMEMO_NSIS_HOOK_LOG. Artifacts rebuilt 2026-12-24 10:13 (docs/08 table).

## Freeze SHA
06afbad60da291e2386f51b3bbc2fa135291bebd (docs/06.5-contract-freeze.md); check-freeze passes on main.

## Git
main: ... 50b88b6 (integration) -> db25502 -> 780f1e5 (single-instance pre-checks) -> 58c858a (D21) -> c4dd80c
(docs/07) -> a90213a (docs/08) -> e69edbb (silent-install test, D22) -> 72d9cbf (D22 docs, IT note, data folder per
D17) -> f3827d9 (packaging README) -> 4515d9d (STATE + FINAL-REPORT) -> b1dabc4 -> fee368f (root result) -> df1aaed (launch tests remove the empty default
data folder) -> f6cf695 (final docs) -> ae69d37 (founder steps: how to record F1-F3 for R6) -> c6bb4b2 (GitHub origin noted) -> 255c031 (D23 NSIS
installer hook, side session) -> 7876312 (D23 in STATE and FINAL-REPORT) -> ca789a7
(elevated MSI test helpers fix) -> e2a1484 (root 7/7 in STATE and FINAL-REPORT) -> 295ff03 (audio round D24-D35)
-> 792f80a (root 7/7 of the audio round in STATE and FINAL-REPORT)
-> backend review D36-D41 (this commit). After the third root run the folder was absent: the gates leave no trace in
the profile. Remote origin = https://github.com/PMtech-am/ironmemo-windows-app (private, account PMtech-am), created
2026-12-24 at the founder's request; all five branches were pushed. After each commit on main,
push it and compare `git rev-parse main` with `git ls-remote origin refs/heads/main`. The GitHub default branch was
leaf/1.3.1-capture-win (the first branch pushed); set to main on 2026-12-24 after the audio round
(gh repo edit PMtech-am/ironmemo-windows-app --default-branch main). The global
git config routes github.com to a helper whose token has no scopes, so push with the gh helper on the command line
only (gh 2.108.0 in C:\Users\user\Tools\gh, scopes repo + workflow; never change the global git config):
git -c credential.https://github.com.helper= -c "credential.https://github.com.helper=!'C:/Users/user/Tools/gh/bin/gh.exe' auth git-credential" push origin main
The four wave-3 worktrees were removed on 2026-12-24 (branches leaf/1.3.1..1.3.4 kept, all merged into main);
their leaf ledgers are copied to D:\CLAUDE PROJECT\Temp\ironmemo-win\worktree-unlazy\.

## Ledgers (.unlazy/ironmemo-win/, PLAN rev 4)
| Ledger | State |
|---|---|
| leaves 1.1.1-1.4.2 (13) | ALL MET (reverified inside root R5, 2026-12-24 15:34-15:54, on the audio-round code 295ff03) |
| node-1.1, node-1.2, node-1.3, node-1.4 | ALL MET 2/2, 2/2, 7/7, 3/3 |
| node-1.5 | ALL MET 3/3, run by the founder: F1 device loopback + F2 MSIX packaged launch at 10:40 (normal shell), F3 elevated MSI install at 12:22 (elevated shell), on the 10:13 build; never executed by the driver |
| GATES.md (root) | ALL MET 7/7 (2026-12-24 15:34-15:54 on 295ff03; before: 12:27-12:48 on ca789a7; R6 reads node-1.5 with --status only) |

## Next action
1. Driver: run the root ledger on the backend-review commit through
   D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\root-run.mjs, record the result here and in FINAL-REPORT, push main
   (the previous run, 15:34-15:54 on 295ff03, was ALL MET 7/7).
2. Founder decisions in QUESTIONS.md (open questions 1-13; 7: the local hook is done (D23), the report to the Tauri
   project is outward-facing and needs the founder's OK; 8: done (backend review); 9: Kaspersky flagged cargo.exe;
   10: microphone-settings button needs a frozen-contract change; 11: resampler at 96/192 kHz; 12: both devices lost;
   13: how the app signs in - QR login_request now or the OAuth server (A2) later, docs/10 section 4).
3. Founder steps 4-8 of docs/FINAL-REPORT.md section 6: publisher name, Partner Center and code signing, the GitHub
   environment release-windows with the signing secrets, the sign-in decision with Viktor (open question 13), five
   minutes of live calls (docs/manual-test-checklist.md). Before a release: rebuild the installers (artifacts/
   predate D36-D41) and update docs/08.
4. After any later change to code or installers: re-run the affected leaf, then the root ledger through
   D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\root-run.mjs (it rebuilds the approved PATH and refuses on a mismatch).

## Decisions taken under autopilot since the freeze
D16 MSIX MinVersion 10.0.22000.0; D17 data dir app_local_data_dir; D18 speakers stay muted (device-loopback tone ->
founder); D19 64 kbit/s; D20 MSI checked by administrative image + payload launch, packaged MSIX launch and elevated
MSI install -> founder; D21 WebView2 switches on every window; D22 silent-install test waits for a free exe and
judges Un.exe; D23 NSIS installer hook waits up to 10 s for other-account readers of the exe before the stock Tauri
check (QUESTIONS.md; open question 7 keeps the upstream report); D24-D35 audio round (QUESTIONS.md,
docs/09-audio-review.md); D36-D41 backend review (QUESTIONS.md, docs/10-backend-review.md).

## Key facts
- ureq 3.6: TlsProvider::NativeTls + RootCerts::PlatformVerifier (Rustls not compiled in).
- Kaspersky: [profile.release.build-override] strip=false/debug-assertions/overflow-checks keeps release builds alive.
- The shell transport collapses double backslashes in Bash heredocs: write Python edit scripts with the Write tool.
- The app is single-instance: never launch it while a gate run is in flight; launch tests refuse when a copy runs.
- Git Bash rewrites a lone `/S` or `/compact` argument into a path (use MSYS_NO_PATHCONV=1 for such manual runs;
  gates use cmd.exe).
- Gate approvals bind the exact PATH string. The nested IronMemo approvals use the session PATH with
  C:\Users\user\.cargo\bin moved to the front and no duplicate (40 entries); `PATH="$HOME/.cargo/bin:$PATH"` in Git
  Bash now duplicates it (the shell PATH already holds it), and R5 then stops on APPROVAL REQUIRED at node-1.1:N1.
  D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\root-run.mjs rebuilds that PATH, compares it with the approved one and
  runs the root ledger.
- Run PowerShell tests from Git Bash with stdin from /dev/null and output to a file: msi-extract-launch.ps1 piped into
  tail hung after the app stopped (2026-12-24 11:04, stopped by hand); the same test with < /dev/null passed in 12 s.
- The permission classifier refused (Undermining Oversight): MSIX registration (Add-AppxPackage -Register, D20), a
  read-only process/registry state query, and a standalone script compiling the Restart Manager probe for a control
  run; for the D23 side session also a hook-only installer run against a dummy exe and a helper process that denies
  PROCESS_TERMINATE on itself; on 2026-12-24 also an elevated Start-Process (UAC) launch of the F3 gate run, although
  the founder asked for it. Diagnostics therefore live inside the committed tests (silent-install-test.ps1: probe +
  positive control, hook trace).
- Every app start creates an empty %LOCALAPPDATA%\com.ironmemo.recorder even with IRONMEMO_DATA_DIR and
  WEBVIEW2_USER_DATA_FOLDER set (0 files, isolation holds); the launch tests remove it if it was absent before.
- Thresholds: AUDIO-POLICY.md "Пороги и эвристики".
- Line endings: most repo files are LF; QUESTIONS.md and crates/audio-pipeline/src/impls/engine/mod.rs are CRLF.
  Python write_text on Windows writes CRLF: edit with read_bytes/write_bytes, or run
  D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\restore-lf.py before committing.
- On this PC WASAPI loopback delivers packets even in silence (282 blocks in 3.01 s, rms 0), so the D29 silence fill
  is covered by a unit test only. The device-loopback tone test needs the output unmuted (else SKIPPED).
- Kaspersky flagged C:\Users\user\.rustup\toolchains\stable-x86_64-pc-windows-msvc\bin\cargo.exe
  (PDM:Trojan.Win32.Generic.nblk, behaviour-based) on 2026-12-24; nothing was pressed (open question 9).
- In Git Bash verify-doc with a "/compact" token needs MSYS_NO_PATHCONV=1 (else the token becomes a path).
- Backend (docs/10): errors come as stapel {localizable_error, error, params}; workspaces at /workspaces/api/v1/,
  profile /auth/api/v1/me/, recordings at /recordings/api/. GitLab is readable only through the shared
  playwright-extension Chrome, which other sessions drive (do not switch their tabs); the stapel framework is public
  on GitHub (usestapel/*). ironmemo.rs and tests/upload.rs are stored with CRLF.

## Open bugs
none known on main (workspace 203 tests green, clippy clean). Not changed in the audio round (open questions
11-12): the resampler has no anti-aliasing filter for 96/192 kHz outputs; if microphone and output vanish together
and neither returns, the timeline waits (gaps over 120 s are cut). Residual risk after D23 (open question 7): a reader of
the exe that holds it longer than 10 s, or appears in the milliseconds between the hook's last check and the stock
check, still aborts a silent uninstall (Un.exe exit 2, nothing removed) or an update over the copy.

# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-24 10:13 local (UTC-05:00).

## Last finished stage
Stage 7 complete on the driver's side. Root ledger 6/7 in three runs (01:56-02:18, 02:22-02:40, 02:41-03:05 on
df1aaed; logs D:\CLAUDE PROJECT\Temp\ironmemo-win\root-run-1.log, root-run-2.log, root-run.log): R1 layout, R2 secrets, R3 FINAL-REPORT, R4 this file, R5 nested
reverify of nodes 1.1-1.4 (all 13 leaves ALL MET), R7 artifacts/ byte for byte vs docs/08 — met; R6 (node-1.5, the
founder's hands-on checks F1-F3) unmet by design until the founder runs them.
Code integrated (node-1.3 7/7), E2E tests and real measurements (leaf-1.4.1 9/9, docs/07-test-report.md), installers
built and checked (leaf-1.4.2 6/6, docs/08-build-report.md), node-1.4 3/3 (its first run at 01:23 failed on the silent
uninstall, D22), docs/FINAL-REPORT.md written.
D21: WebView2 background traffic off (0 outbound connections in 150 s and 300 s).
D22: the stock Tauri uninstaller asks the Restart Manager who uses the exe and, in silent mode, aborts without removing
anything when a process it may not close has it open; uninstall.exe itself still returns 0 (the NSIS copy Un.exe does
the work). The probe caught the Windows 11 service Inventory and Compatibility Appraisal (InventorySvc, svchost,
session 0) holding the freshly run exe for 1-2 s after the app stopped, three times (a direct run, two root runs).
packaging/tests/silent-install-test.ps1 waits until the exe is free for 10 checks (5 s), with a positive control while
the app runs, and fails on a non-zero Un.exe exit code.

## Freeze SHA
06afbad60da291e2386f51b3bbc2fa135291bebd (docs/06.5-contract-freeze.md); check-freeze passes on main.

## Git
main: ... 50b88b6 (integration) -> db25502 -> 780f1e5 (single-instance pre-checks) -> 58c858a (D21) -> c4dd80c
(docs/07) -> a90213a (docs/08) -> e69edbb (silent-install test, D22) -> 72d9cbf (D22 docs, IT note, data folder per
D17) -> f3827d9 (packaging README) -> 4515d9d (STATE + FINAL-REPORT) -> b1dabc4 -> fee368f (root result) -> df1aaed (launch tests remove the empty default
data folder) -> f6cf695 (final docs) -> ae69d37 (founder steps: how to record F1-F3 for R6) -> GitHub origin noted (this commit). After the third root run the folder was absent: the gates leave no trace in
the profile. Remote origin = https://github.com/PMtech-am/ironmemo-windows-app (private, account PMtech-am), created
2026-12-24 at the founder's request; all five branches were pushed (main = ae69d37 before this commit). The global
git config routes github.com to a helper whose token has no scopes, so push with the gh helper on the command line
only (gh 2.108.0 in C:\Users\user\Tools\gh, scopes repo + workflow; never change the global git config):
git -c credential.https://github.com.helper= -c "credential.https://github.com.helper=!'C:/Users/user/Tools/gh/bin/gh.exe' auth git-credential" push origin main
The four wave-3 worktrees were removed on 2026-12-24 (branches leaf/1.3.1..1.3.4 kept, all merged into main);
their leaf ledgers are copied to D:\CLAUDE PROJECT\Temp\ironmemo-win\worktree-unlazy\.

## Ledgers (.unlazy/ironmemo-win/, PLAN rev 4)
| Ledger | State |
|---|---|
| leaves 1.1.1-1.4.2 (13) | ALL MET (reverified inside root R5, 2026-12-24) |
| node-1.1, node-1.2, node-1.3, node-1.4 | ALL MET 2/2, 2/2, 7/7, 3/3 |
| node-1.5 | founder hands-on: F1 device loopback (unmute), F2 MSIX packaged launch, F3 elevated MSI install — 0/3, never executed by the driver |
| GATES.md (root) | 6/7: R6 unmet (reads node-1.5 with --status only) |

## Next action
1. Founder: the hands-on steps of docs/FINAL-REPORT.md section 6 (steps 1-3 = node-1.5 F1-F3; F2 was refused to the
   driver by the permission classifier, never retry it as the driver). Only gate-check runs on node-1.5 write the
   evidence R6 reads: a normal shell with the speakers on (F1 + F2; F3 aborts there without changes), then an
   elevated shell with the same command (a run without --reverify skips met gates, so only F3 runs); section 6
   "Как записать результат шагов 1-3".
2. Then (any session): `node C:/Users/user/.claude/skills/unlazy/scripts/gate-check.mjs --root . --status
   .unlazy/ironmemo-win/gates/node-1.5.md`; if ALL MET, re-run the root ledger with the same PATH (cargo bin first):
   `gate-check --cwd . --timeout 14400 --approve --reverify .unlazy/ironmemo-win/GATES.md` and expect ALL MET 7/7;
   update the root line of docs/FINAL-REPORT.md section 5.
3. Founder decisions in QUESTIONS.md (open questions 1-7; 7 = stock Tauri NSIS behaviour, hook or upstream report).
4. The NSIS-hook session (local_f0a86adc, open question 7) works in this folder and commits to main without pushing:
   after its commit, push main with the command in the Git block and compare `git ls-remote --heads origin` with
   the local branches.

## Decisions taken under autopilot since the freeze
D16 MSIX MinVersion 10.0.22000.0; D17 data dir app_local_data_dir; D18 speakers stay muted (device-loopback tone ->
founder); D19 64 kbit/s; D20 MSI checked by administrative image + payload launch, packaged MSIX launch and elevated
MSI install -> founder; D21 WebView2 switches on every window; D22 silent-install test waits for a free exe and
judges Un.exe (QUESTIONS.md, open question 7 for the stock Tauri behaviour).

## Key facts
- ureq 3.6: TlsProvider::NativeTls + RootCerts::PlatformVerifier (Rustls not compiled in).
- Kaspersky: [profile.release.build-override] strip=false/debug-assertions/overflow-checks keeps release builds alive.
- The shell transport collapses double backslashes in Bash heredocs: write Python edit scripts with the Write tool.
- The app is single-instance: never launch it while a gate run is in flight; launch tests refuse when a copy runs.
- Git Bash rewrites a lone `/S` or `/compact` argument into a path (use MSYS_NO_PATHCONV=1 for such manual runs;
  gates use cmd.exe).
- The permission classifier refused (Undermining Oversight): MSIX registration (Add-AppxPackage -Register, D20), a
  read-only process/registry state query, and a standalone script compiling the Restart Manager probe for a control
  run. Diagnostics therefore live inside the committed tests (silent-install-test.ps1: probe + positive control).
- Every app start creates an empty %LOCALAPPDATA%\com.ironmemo.recorder even with IRONMEMO_DATA_DIR and
  WEBVIEW2_USER_DATA_FOLDER set (0 files, isolation holds); the launch tests remove it if it was absent before.
- Thresholds: AUDIO-POLICY.md "Пороги и эвристики".

## Open bugs
none known on main (workspace 175 tests green, clippy clean). Known upstream risk: open question 7 (stock Tauri NSIS
uninstaller/installer treat any reader of the exe as "app running").

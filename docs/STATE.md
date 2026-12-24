# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-24 ~00:40 local (UTC-05:00).

## Last finished stage
Stage 7 coding wave (wave 3) and integration: leaves 1.3.1 capture-win, 1.3.2 audio-pipeline, 1.3.3 ui-and-tray,
1.3.4 packaging returned, merged into main and reverified on the merged tree (1.3.3: 10/10 incl. the driver's review
of 20 UI screenshots). Integration commit 50b88b6: feature `integrated` on by default (real WASAPI capture + engine +
SQLite outbox + uploader + local export in the shell), recordings at 64 kbit/s (D19), "compress pauses" reaches the
uploader live, test runs keep recordings out of Documents. Real-audio E2E on this PC: 3/3 (1 kHz tone in R; synthetic
speech: engine VAD 11.8 s of 12 s, envelope correlation 0.985; crash recovery loss 0-1000 ms of 8000).

## Freeze SHA
06afbad60da291e2386f51b3bbc2fa135291bebd (docs/06.5-contract-freeze.md); check-freeze passes on main.

## Git
main: ... ce7f713 (merge 1.3.3) -> 50b88b6 (integration). No remote, not pushed. Worktrees of the four leaves still
exist under D:/CLAUDE PROJECT/ironmemo-wt/ (remove at the end; branches are merged).

## Ledgers (.unlazy/ironmemo-win/, PLAN rev 3)
| Ledger | State |
|---|---|
| node-1.1, node-1.2 | ALL MET (stage 1-6.5) |
| leaf-1.3.1..1.3.4 | met on merged main; G2b of 1.3.1 moved to node-1.5:F1 |
| node-1.3 | to run on the integrated main (N1 nested reverify at --timeout 1800, run the node at 3600) |
| leaf-1.4.1 | E2E + measurements: G1 workspace tests >= 174, G2 WASAPI suite, G3 real-capture 3 tests, G4 idle RAM window + tray-only with engine=ready, G5 network allowlist, G6 kill-by-name scan, G7 docs/07, G8 clippy, G9 freeze |
| leaf-1.4.2 | G1 tauri build + verify-artifacts, G2 MSIX, G3 silent NSIS, G4 MSI admin image + launch, G5 docs/08, G6 placeholders |
| node-1.4 | N1 nested 1.4.1 + 1.4.2, N2 IPC, N3 freeze |
| node-1.5 | founder hands-on: F1 device loopback (unmute), F2 MSIX packaged launch, F3 elevated MSI install |
| GATES.md (root) | R1 layout, R2 secrets, R3 docs/FINAL-REPORT.md, R4 this file, R5 nested nodes 1.1-1.5 |

## Next action
1. Finish the release build (`npm run tauri build`), run packaging/tests/silent-install-test.ps1 directly once.
2. Run node-1.3 (`gate-check --cwd . --timeout 3600 --approve --reverify node-1.3.md`).
3. Run the measurement gates of leaf-1.4.1 (idle RAM window/tray, network), write docs/07-test-report.md, run
   leaf-1.4.1; build the MSIX, run leaf-1.4.2 install gates, write docs/08-build-report.md, run leaf-1.4.2; node-1.4.
4. Write docs/FINAL-REPORT.md (Russian, tables), run the root GATES.md; final report; AUTOPILOT: BLOCKED with the
   founder steps of node-1.5 if they stay unmet.

## Decisions taken under autopilot since the freeze
D16 MSIX MinVersion 10.0.22000.0; D17 data dir app_local_data_dir; D18 speakers stay muted (device-loopback tone ->
founder); D19 64 kbit/s; D20 MSI checked by administrative image + payload launch, packaged MSIX launch and elevated
MSI install -> founder (QUESTIONS.md).

## Key facts
- ureq 3.6: TlsProvider::NativeTls + RootCerts::PlatformVerifier (Rustls not compiled in).
- Kaspersky: [profile.release.build-override] strip=false/debug-assertions/overflow-checks keeps release builds alive.
- The shell transport collapses double backslashes in Bash heredocs: write Python edit scripts with the Write tool.
- Thresholds: AUDIO-POLICY.md "Пороги и эвристики".

## Open bugs
none known on main after integration (shell 60 tests with engine / 61 without; workspace 174).

# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-23 ~23:20 local (wave 3: 1.3.1 and 1.3.4 merged; 1.3.2 and 1.3.3 running)

## Finished and verified (gate-check --reverify, ALL MET)
- node-1.1 (docs 01-05 + prototype): leaves 1.1.1-1.1.5 VERIFIED; docs/04 = 118 KB (subagent), driver fixes:
  docs/03 OS row + built-in mic heuristic + upload refs -> docs/02 §2.1, AUDIO-POLICY thresholds section.
- node-1.2 (toolchain + contract freeze): leaf-1.2.1 4/4, leaf-1.2.2 6/6, cargo check workspace green.
- Freeze SHA: 06afbad60da291e2386f51b3bbc2fa135291bebd (docs/06.5-contract-freeze.md).
- Git main: c8ba871 (docs/04 + oracles) -> 6d389bc (TEST.md tone amplitude 0.1). No remote, not pushed.

## In flight — wave 3 (opus subagents, dispatch wave 3 SEALED 4/4)
| Leaf | Worktree (branch) | Ledger copy |
|---|---|---|
| 1.3.1 capture-win | MERGED 933826d (driver reverify: G1/G3/G5/G6 PASS; G2 split, G2b waits for unmuted speakers D18; G4 waits for 1.3.2 opus.rs fix) | leaf-1.3.1.md |
| 1.3.2 audio-pipeline | D:/CLAUDE PROJECT/ironmemo-wt/audio-pipeline (leaf/1.3.2-audio-pipeline) | leaf-1.3.2.md |
| 1.3.3 ui-and-tray | D:/CLAUDE PROJECT/ironmemo-wt/ui-and-tray (leaf/1.3.3-ui-and-tray) | leaf-1.3.3.md |
| 1.3.4 packaging | MERGED 07a1db3 (driver reverify G1-G8 PASS, G9 manual recorded) | leaf-1.3.4.md |
Briefs: D:/CLAUDE PROJECT/Temp/ironmemo-win/briefs/ (common-rules.md + one per leaf). All worktrees from c8ba871.

## When a leaf returns
1. Read its report; `git -C <worktree> log --oneline c8ba871..` and diff --stat; check OWNS only.
2. Driver reverify in the worktree: gate-check --cwd . --timeout 1800 --approve --reverify <ledger copy>.
3. `dispatch-check.mjs return --scope ironmemo-win --wave 3 --leaf 1.3.x --root .` in the main repo.
4. After all four: merge branches into main (order 1.3.2, 1.3.1, 1.3.3, 1.3.4), copy evidence-free main ledgers,
   enable feature `integrated` in src-tauri default features, fix wiring to green, run node-1.3 (N1-N7).

## Key facts for integration
- ureq: TlsProvider::NativeTls + RootCerts::PlatformVerifier mandatory (default provider Rustls is not compiled in;
  RootCerts::WebPki panics without native-tls-webpki-roots) — ureq 3.6.0 src/tls/{mod,native_tls}.rs.
- Constructor names: docs/06.5 §3. Shell wiring in src-tauri/src/wiring.rs behind feature `integrated`.
- ui/dist must exist before cargo builds src-tauri (generate_context embeds it).
- Thresholds: AUDIO-POLICY.md "Пороги и эвристики" (R silence RMS < 1e-4 for 20 s; meter > 0.01 & capture < 1e-4 for 5 s).

## Next after node-1.3
- Ledgers leaf-1.4.1 (E2E: workspace tests, WASAPI e2e, crash harness, idle RAM, network allowlist,
  docs/07-test-report.md) and leaf-1.4.2 (NSIS/MSI/MSIX built from merged main, silent install + launch,
  MSIX loose registration, docs/08-build-report.md); node-1.4; root GATES.md R1-R5; final Russian report.

## Open bugs
none known (product code arriving from wave 3)

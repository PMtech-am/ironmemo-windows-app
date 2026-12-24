# QUESTIONS & DECISIONS (autopilot: no questions to the user; defaults decided and logged here)

## Decided by Claude under autopilot (revisable by the founder)

| # | Date | Decision | Why | Alternatives dropped |
|---|---|---|---|---|
| D1 | 2026-12-23 | Project scaffold in D:\CLAUDE PROJECT\ironmemo-windows-app (ASCII path) + git (master prompt requires a freeze commit) | master prompt explicitly asks for git commit at stage 6.5 | no git (bootstrap-overlay default "ask") |
| D2 | 2026-12-23 | Toolchain installed early, before stage 6 batch message: VS 2022 Build Tools 17.14 (to D:\BuildTools2022, saves C: space), Win11 SDK 26100, Rust stable MSVC via winget | user said "continue without questions"; install takes long and needed UAC; C: has only 21 GB free | VS 2026 Build Tools 18.x (newer layout, less battle-tested with cc-rs/Tauri); portable MSVC scripts (third-party, license auto-accept) |
| D3 | 2026-12-23 | Site/app audited only via cookie-less urllib + jina remote screenshots | stage-2 safety rule: logged-out only | user Chrome profile / built-in browser pane (may hold sessions) |
| D4 | 2026-12-23 | Desktop uploads the finished recording after Stop with the existing multipart upload protocol; chunks live in a local crash-safe journal | backend needs file_size_bytes up front; no append-chunk API exists | stream chunks during recording (needs new backend endpoint) |
| D5 | 2026-12-23 | Our crates/audio-pipeline stays 100 % OS-agnostic so the macOS project can vendor it | sibling macOS session started its own audio-pipeline | coordinate live with the other session (would interfere with its run) |
| D6 | 2026-12-23 | `krokai init . --no-claude-md` in the project; `law/` holds only CA PEN 632 / 632.7 texts from Wayback raw snapshots of official leginfo pages (live site 403) | krokai rule: verbatim statute quotes must be byte-checkable; folder had no casefile | asking the user (autopilot); quoting without a corpus |
| D7 | 2026-12-23 | tauri-cli 2.x from npm (`@tauri-apps/cli`, prebuilt) instead of `cargo install tauri-cli` | Kaspersky (primary AV, Defender passive) deletes a freshly linked build-script exe of windows_x86_64_msvc 0.48.5 -> "os error 5"; disabling AV is not ours to do | excluding folders in AV (security setting change); compiling with other profiles (same heuristic risk) |
| D8 | 2026-12-23 | Stage order: design (leaf 1.1.5) right after PRD; architecture doc waits for the stage-4 research | design depends on PRD scope; tech constraints already measured by spike | strictly sequential 1.1.3 -> 1.1.4 -> 1.1.5 (idle wait) |
| D9 | 2026-12-23 | Teams/WhatsApp/Chrome: per-process capture by root PID with include-tree; silent-target and dead-PID watchdog are P0 | spike: dead or wrong PID streams zeros without any error | trusting activation success |

## Stage-6 forks (decided under autopilot; the founder can override)

| Fork | Question | Default taken (autopilot) | Why | Alternatives |
|---|---|---|---|---|
| F1 | Distribution channel for v1 | default: NSIS per-user setup.exe + MSI from `tauri build` (channel D/A without Store); Store MSIX scaffold (makeappx manifest + script, channel B) and a self-signed test MSIX (channel C) | ships today without Store review or certificates; MSIX ready when the founder opens a Partner Center account | Store-first (manual review, App Capability Justification for microphone); EV certificate (not recommended) |
| F2 | API contract | default: IronMemo adapter implements the existing multipart upload protocol (docs/02 §3) behind a clean `UploadBackend` trait + fully working local `.opus`/`.wav` export; login = configurable OAuth PKCE client, local mode until the backend exposes a public client | no PKCE server in the public bundle; recording must work without the backend | wait for Victor; cookie-based webview login (fragile, mixes web trackers into the app) |
| F3 | Stereo split L = mic, R = remote | default: yes, record stereo | keeps "me / them" separation locally and for future multichannel STT; server downmixes to mono 16 kHz today | mono mix (smaller upload, loses separation) |
| F4 | `bundle.publisher` legal name | default: "Oxford Construction LLC" (the party of the current Terms of Service), never "IronMemo"; test MSIX signed as `CN=Oxford Construction LLC TEST` | publisher must be a legal entity and differ from productName; this is the entity users contract with today | ALCHEMAX LLC (old Privacy 2.2); a new LLC after 2027-01-01 (pending lawyer/CPA) |
| F5 | Updater and signing in MVP builds | default: updater plugin wired but OFF in local builds (no signing key on this PC; `TAURI_SIGNING_PRIVATE_KEY` lives only in the GitHub Environment `release-windows` with founder approval); Authenticode signing step in CI is conditional on secrets | keys must never touch this machine or logs | updater ON with a throwaway key (would force users onto an unofficial key) |

## Open questions for the founder

1. Publisher legal name for bundle.publisher / AppxManifest Publisher: Oxford Construction LLC vs ALCHEMAX LLC vs new LLC after 2027-01-01 (lawyer + CPA, ИТОГ T1-02/T1-03). Default in config = fork F4 until the founder decides.
2. Distribution channel for v1 (A Store EXE/MSI, B Store MSIX, C self-signed beta, D GitHub NSIS). Default chosen at stage 6 — see docs/06-toolchain.md.
3. Store markets vs Terms "US only" (52 % of sign-ups are CIS).
4. Auto-upload after Stop: default OFF until counsel confirms it counts as "User-Initiated Upload" (Terms §8).
5. Domain ironmemo.com expires 2027-02-09 (product#L303) — renewal status unknown.

## Open questions for the backend engineer (Victor) — see docs/02 §6
OAuth PKCE public client / QR device-flow tokens; Bearer on /recordings/api; ogg/opus content_type, limit, max_parts; append-chunk; entitlement fields; source tag + min-version kill-switch; multichannel STT; credit basis after VAD.

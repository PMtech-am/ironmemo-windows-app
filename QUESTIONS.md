# QUESTIONS & DECISIONS (autopilot: no questions to the user; defaults decided and logged here)

## Decided by Claude under autopilot (revisable by the founder)

| # | Date | Decision | Why | Alternatives dropped |
|---|---|---|---|---|
| D1 | 2026-12-23 | Project scaffold in D:\CLAUDE PROJECT\ironmemo-windows-app (ASCII path) + git (master prompt requires a freeze commit) | master prompt explicitly asks for git commit at stage 6.5 | no git (bootstrap-overlay default "ask") |
| D2 | 2026-12-23 | Toolchain installed early, before stage 6 batch message: VS 2022 Build Tools 17.14 (to D:\BuildTools2022, saves C: space), Win11 SDK 26100, Rust stable MSVC via winget | user said "continue without questions"; install takes long and needed UAC; C: has only 21 GB free | VS 2026 Build Tools 18.x (newer layout, less battle-tested with cc-rs/Tauri); portable MSVC scripts (third-party, license auto-accept) |
| D3 | 2026-12-23 | Site/app audited only via cookie-less urllib + jina remote screenshots | stage-2 safety rule: logged-out only | user Chrome profile / built-in browser pane (may hold sessions) |
| D4 | 2026-12-23 | Desktop uploads the finished recording after Stop with the existing multipart upload protocol; chunks live in a local crash-safe journal | backend needs file_size_bytes up front; no append-chunk API exists | stream chunks during recording (needs new backend endpoint) |
| D5 | 2026-12-23 | Our crates/audio-pipeline stays 100 % OS-agnostic so the macOS project can vendor it | sibling macOS session started its own audio-pipeline | coordinate live with the other session (would interfere with its run) |

## Open questions for the founder

1. Publisher legal name for bundle.publisher / AppxManifest Publisher: Oxford Construction LLC vs ALCHEMAX LLC vs new LLC after 2027-01-01 (lawyer + CPA, ИТОГ T1-02/T1-03). Placeholder in config until decided.
2. Distribution channel for v1 (A Store EXE/MSI, B Store MSIX, C self-signed beta, D GitHub NSIS). Default chosen at stage 6 — see docs/06-toolchain.md.
3. Store markets vs Terms "US only" (52 % of sign-ups are CIS).
4. Auto-upload after Stop: default OFF until counsel confirms it counts as "User-Initiated Upload" (Terms §8).
5. Domain ironmemo.com expires 2027-02-09 (product#L303) — renewal status unknown.

## Open questions for the backend engineer (Victor) — see docs/02 §6
OAuth PKCE public client / QR device-flow tokens; Bearer on /recordings/api; ogg/opus content_type, limit, max_parts; append-chunk; entitlement fields; source tag + min-version kill-switch; multichannel STT; credit basis after VAD.

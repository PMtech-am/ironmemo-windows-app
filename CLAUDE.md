# IronMemo Recorder for Windows — thin tray recorder (Tauri v2 + Rust + React/Vite)

Bot-free meeting recorder: per-process WASAPI loopback + microphone, local VAD, Opus chunks,
crash-safe SQLite outbox, upload to IronMemo (app.ironmemo.com) or local .opus/.wav export.
Global rules (~/.claude/CLAUDE.md) apply; project specifics below.

## Session boot — read in this order
1. `docs/STATE.md` — last finished stage, next action, freeze SHA, open bugs.
2. `.unlazy/ironmemo-win/PLAN.md` (leaf dispatch table) + `status.log`; ledgers in `gates/`.
3. `QUESTIONS.md` — decisions taken under autopilot, open questions for founder/backend.
4. `git status` + `git log --oneline -5`.
Read-state does not survive compaction or a model switch: re-read a file before Edit.

## Layout
- `crates/audio-pipeline` — OS-agnostic core (traits, VAD, Opus/Ogg, outbox, upload). ZERO windows/WASAPI types.
- `crates/capture-win` — WASAPI process/device loopback, microphone, Bluetooth detection (Windows only).
- `src-tauri` — Tauri v2 shell (tray, windows, IPC commands, auth, keyring).
- `ui` — React/Vite/Tailwind UI; `ui/src/contract/ipc.ts` mirrors `crates/audio-pipeline/src/ipc.rs`.
- `packaging/` (NSIS/MSI config, MSIX manifest + scripts), `.github/workflows/`, `docs/`.
- Frozen contract files (change only via a recorded plan amendment): `crates/audio-pipeline/src/lib.rs`,
  `crates/audio-pipeline/src/ipc.rs`, `src-tauri/capabilities/*.json`, `ui/src/contract/**`.

## Invariants
- Disk is canonical; compaction summaries are information, not evidence.
- "Verified" = a command and its output in the same turn; otherwise observed / assumed / planned.
- Numbers (RAM, sizes, test counts) are measured by a command, never recalled or estimated.
- Secrets are never read or logged: no .env, *.pfx/*.p12/*.p8, TAURI_SIGNING_PRIVATE_KEY, Credential
  Manager dumps, browser cookies; never log OAuth `code=`, tokens or Authorization headers.
- Privacy defaults are product invariants: auto-record OFF, autostart OFF, visible red indicator while
  capturing, consent reminder before recording, zero third-party trackers, no remote IPC origins.
- No Silero/ONNX/ort, no Whisper, no Screenpipe. meetily (MIT) is reference only; borrowed code keeps MIT NOTICE.
- Tests kill only PIDs they spawned (saved PID / Job Object), never `taskkill /IM`.
- Temp files → `D:\CLAUDE PROJECT\Temp\ironmemo-win\`, named by topic + AI, never on C: or scratchpad.
- .md/.txt documents are edited by scripts (python re.sub / PowerShell -replace), Edit only for code.
- Subagents get critical rules verbatim in their brief and run with model "opus".
- Paid calls: none planned; any paid API call needs a plan file first, no auto-retry on billable errors.

## Build (Git Bash)
`export PATH="/c/Users/user/.cargo/bin:$PATH"`; MSVC from `D:\BuildTools2022` (found via vswhere);
CMake 3.31 (only for the fallback `opus` crate) at `D:\BuildTools2022\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin`.
`MSYS_NO_PATHCONV=1` for arguments starting with `/`.

## Compact instructions
Preserve: current stage + leaf states; freeze SHA; modified files; verified vs unverified split; open
decisions; rejected approaches with reasons; exact next 3 actions; paths docs/STATE.md and .unlazy/ironmemo-win/.

## Do not
- Do not rename or move the project root (auto-memory and worktrees are bound to the path).
- Do not port website stubs (meeting bot, AI agents, integrations, analytics, "GDPR compliant") — docs/02 §5.
- Do not call `cargo tauri build` output an MSIX; MSIX is built separately with makeappx.
- Do not recommend EV certificates for SmartScreen.

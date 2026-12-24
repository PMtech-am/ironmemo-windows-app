# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-23 (stage 2 closed)

## Last finished stage
Stage 1 (docs/01-local-audit.md) and Stage 2 (docs/02-site-and-api-audit.md) — both leaves
VERIFIED by unlazy gates (leaf-1.1.1 3/3, leaf-1.1.2 3/3).

## In flight
- Background research subagents (model opus): stage-3 competitors + CA PC 632/632.7 verbatim
  (-> D:\CLAUDE PROJECT\Temp\ironmemo-win\stage3-competitors-claude.md) and stage-4 technical
  verification (-> D:\CLAUDE PROJECT\Temp\ironmemo-win\stage4-tech-verify-claude.md).

## Toolchain (installed early, 2026-12-23, verified by hello-world build)
- Rust 1.100.1 stable-x86_64-pc-windows-msvc (rustup 1.29.3, C:\Users\user\.rustup / .cargo)
- VS 2022 Build Tools 17.14.47, MSVC 14.44.35207 at D:\BuildTools2022 (UAC approved at the PC)
- Windows SDK 10.0.26100.0: makeappx.exe + signtool.exe in C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64
- CMake 3.31.6-msvc6 bundled with VS (not 4.x) at D:\BuildTools2022\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin
- Node 24.16.0, npm 12.0.2, pnpm 12.10.1, git 2.54, Python 3.12.10, WebView2 159.0.4402.78
- Missing (optional): gh, vcpkg, standalone cmake, clang
- Git Bash quirk: export PATH="/c/Users/user/.cargo/bin:$PATH" before cargo; MSYS_NO_PATHCONV=1 for args starting with "/"

## Key facts (details in docs/01, docs/02)
- Upload protocol: POST /recordings/api/recordings -> POST .../{id}/upload-sessions -> presigned PUT (multipart: start/manifest/complete with sha256+etag) -> finalize {file_size_bytes}. Needs file size up front -> desktop uploads after Stop.
- Auth: web = cookies; client supports Bearer getToken; QR login both ways /auth/api/v1/qr/generate|{id}/status|{key}/confirm (device-flow candidate); no PKCE server found in bundle.
- Server stores Opus mono 16 kHz -> stereo split gives no diarization gain until multichannel STT.
- Free cap 600 s/recording (free_cap_seconds via GET /recordings/api/entitlement).
- Design: app primary #0066cc, fg #2d3340, dark bg #1a1d29/card #242731, radius 4/8/12/20, Inter + JetBrains Mono, lucide icons.
- Sibling project D:\CLAUDE PROJECT\ironmemo-macos-app (no commits) plans its own audio-pipeline.

## Next action
Write docs/03-product-requirements.md from stage3 research when the subagent returns; then
docs/04 (from stage4 research), docs/05 + prototype, then contract freeze (stage 6.5).

## Freeze SHA
not yet (stage 6.5 pending)

## Open bugs
none (no code yet)

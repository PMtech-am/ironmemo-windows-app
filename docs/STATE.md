# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-23 ~20:00 local (stage 5 closed, stage 3 G1 passed)

## Last finished stage
- Stage 1 (docs/01) and Stage 2 (docs/02): leaves 1.1.1, 1.1.2 VERIFIED.
- Stage 5 (docs/05-design-spec.md + docs/05-prototype.html): leaf 1.1.5 VERIFIED 3/3
  (G3 runnable: scripts/gates/proto_clickthrough.py, 18 screens, 0 console errors, 0 external requests).
- Stage 3 (docs/03-product-requirements.md, 65 KB): leaf 1.1.3 G1 PASS; manual G2 waits for the
  blog-factcheck subagent report (D:/CLAUDE PROJECT/Temp/ironmemo-win/factcheck-docs03-claude.md).
- Git HEAD: 1109ab5 (branch main, no remote, not pushed).

## In flight
- Background subagents (model opus): stage-4 technical verification
  (-> D:/CLAUDE PROJECT/Temp/ironmemo-win/stage4-tech-verify-claude.md) and blog-factcheck of docs/03.
- Stage-3 research subagent finished (stage3-competitors-claude.md, 60 565 bytes).

## Spike results (measured 2026-12-23, D:/CLAUDE PROJECT/Temp/ironmemo-win/spike-results-claude.md)
- WASAPI process loopback via wasapi 0.28 `new_application_loopback_client(pid, true)` works on this PC
  (build 26300): 1 kHz tone RMS 0.1405, FFT peak 1000.5 Hz; isolation exact (silent target = 0).
- Non-existent PID and exited target: NO error, stream of zeros -> watchdog + PID liveness required.
- Include-tree is dynamic (grandchild spawned after start is captured).
- Opus: unsafe-libopus 0.2.0 (pure Rust, no CMake) primary; opus 0.3.1 needs CMake (VS 3.31 works).
- VAD: earshot 2.0.0 (zero deps, no ONNX) and webrtc-vad both clean on silence/-40 dBFS noise.
- Fixture: D:/CLAUDE PROJECT/Temp/ironmemo-win/fixtures/speech-48k-mono.wav (TTS, 985 918 bytes).

## Open facts to reconcile in docs/04 (from stage-3 agent hand-back)
- OBS enables process capture from build 19041 (S71, commit 1aa92f2) while MS docs say 20348:
  plan = official 20348, runtime self-test on 19041-20347, never advertise 19045.
- Stage-4 research reportedly found Teams desktop CALL audio arrives as zeros via process loopback:
  verify in stage4 file; if true, Teams default = "Весь звук ПК" + honest note in docs/03/05.

## Toolchain (installed early, verified by builds)
- Rust 1.100.1 MSVC; VS 2022 Build Tools 17.14 at D:/BuildTools2022 (MSVC 14.44); SDK 10.0.26100
  (makeappx, signtool); CMake 3.31.6 bundled with VS; Node 24.16, npm, pnpm, git, Python 3.12.10,
  WebView2 159; Playwright Chromium (headless) for prototype gate. Missing optional: gh, vcpkg, clang.
- Git Bash: export PATH="/c/Users/user/.cargo/bin:$PATH"; MSYS_NO_PATHCONV=1 for args starting with "/".

## Key facts (details in docs/01-03)
- Upload: POST /recordings/api/recordings -> upload-sessions -> presigned PUT (multipart, sha256+etag)
  -> finalize {file_size_bytes}; needs size up front -> upload after Stop (D4).
- Auth: web cookies; Bearer supported by client; QR login endpoints; no PKCE server in bundle.
- Law corpus: law/CA-PEN-632.txt, law/CA-PEN-632.7.txt (Wayback raw snapshots; live leginfo 403);
  krokai casefile.json (docs added as tier A); krokai check: 4/4 statute quotes verified.
- Design: primary #0066cc, rec #dc2626, VU me #0066cc / them #10b981, Inter/Segoe UI, 360x520.

## Next action
1. When stage-4 research arrives: write docs/04-windows-tech-architecture.md (>=15000 bytes, gate
   leaf-1.1.4), reconcile Teams/19041 facts into docs/03 and docs/05.
2. When factcheck arrives: fix wrong claims in docs/03 (script edits), mark leaf-1.1.3:G2.
3. Stage 6: docs/06-toolchain.md + forks in QUESTIONS.md; stage 6.5 contract freeze (workspace, traits).

## Freeze SHA
not yet (stage 6.5 pending)

## Open bugs
none (no product code yet)

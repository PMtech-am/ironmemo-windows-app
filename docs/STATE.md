# STATE — IronMemo Windows recorder (single writer: main session)

Updated: 2026-12-29 21:24 local (UTC-05:00).

## Last finished stage
Store restart prompt, 2026-12-29 (decision D145, the follow-up of D143; docs/13 section 8). In the Store package
only (channel msix, and a StoreContext only after Package::Current().SignatureKind() == Store), after 5 quiet minutes
(recorder Idle, no upload moving) the app asks the Store 10 min after start and then every 4 h whether an update waits
for it to close (a Store queue item of this family, kind Update, extended state 10 or 14; or PackageCatalog
staging/updating of a newer version while it runs; the offered version alone is only logged), each WinRT call bounded
at 30 s. With evidence it shows a TaskDialog «Перезапустить» / «Позже» (24 h snooze; tray item «Перезапустить для
обновления» meanwhile), never during a recording or an upload. «Перезапустить» starts the app's own exe as a helper
(`--relaunch-after-exit <pid> <AUMID>`, handled in main before Tauri) and quits; the helper waits for the exit and
starts explorer.exe shell:AppsFolder\<AUMID>; a memo in the data folder (store-update-restart.txt) makes the next
start log whether the update applied and wait 24 h before asking again. New tests 22 (capture-win 5, shell 17),
negative controls 5/5 (scripts\srp-negative-controls.py), Cargo.lock unchanged (new windows features of capture-win
only). Not verified: a real Store install (no Partner Center account). An exe from the package folder started by the
app runs inside the package, so the helper keeps the package in use while it waits and exits right after starting
explorer.exe; whether the relaunch always applies the update shows only there (docs/13 section 8 says what to look
at). Docs: QUESTIONS.md (D145), docs/13 section 8, STATUS.md section 7, FINAL-REPORT section 9. Logs and scripts:
D:\CLAUDE PROJECT\Temp\ironmemo-win\srp-logs\, srp-controls\, srp-research\ and scripts\srp-*.
Full verification 21:14-21:23 on d6bedf4 plus this round's change
(D:\CLAUDE PROJECT\Temp\ironmemo-win\verify-srp\summary.log): 42 steps, all exit 0 - workspace 491 passed / 0 failed /
21 ignored, the shell without the engine 191, clippy x3, round and required tests (the new shell and capture-win
tests by name), the previous round's memory test and controls, the five negative controls, fmt, freeze, IPC,
workflow, the MSIX gate and its two control sets, secrets, UI-OK, the network self-test, eol 0, locks unchanged. The
first run (20:58-21:08, logs in verify-srp\run1\) on the code before the restart memo: 42 of 42 steps exit 0. Not
re-run: the hardware suites and the root ledger (R5 plays sound; a new yes is needed).

Upload copy streaming, 2026-12-29 (decision D144, founder answer 31, review item LA6). The upload copy, the .opus
export, compaction_map and the decode for .wav read the segments in two passes, one segment (at most 60 s) in memory
at a time: the plan pass checks each segment against its stored SHA-256 (D94, the same error) and keeps only the header
facts, the compaction cuts (a streaming Compactor makes the old plan's decisions packet by packet) and each segment's
digest; the write pass reads the segments again, refuses one whose digest changed since the plan pass (a storage error
the uploader retries; with a stored hash the D94 integrity error comes first) and streams the kept packets into the
writer. read_recording (the whole recording in memory) stays for tests and tools. The copy is byte for byte the same
(D42): the SHA-256 of 42 outputs of 6 engine recordings kept on disk were equal before and after the change (HASHES
IDENTICAL 42 of 42). New tests: the_streamed_copy_is_byte_for_byte_the_in_memory_assembly,
the_streaming_compactor_makes_the_whole_recording_plan (3000 layouts), a_segment_that_changes_between_the_passes_is_refused
and tests/upload_copy_memory.rs (its own binary, counting allocator: peak 236-332 KB for 6 and 24 min recordings,
growth at most 25.9 KB; read_recording grew by 10.4 MB). Negative controls 3/3: the old export.rs fails the memory
test, a page flushed one packet early fails the byte test, a Compactor without the pre-skip fails the property test;
export.rs restored byte for byte each time. Open (D144): the comment header of the copy carries the app version, so its
bytes change with every version bump and a multipart upload interrupted across an update starts over (docs/13
section 8). Docs: QUESTIONS.md (D144, question 31), docs/13 section 8, docs/12 (LA6), STATUS.md section 6,
FINAL-REPORT section 9. Logs and scripts: D:\CLAUDE PROJECT\Temp\ironmemo-win\ucs-*.log, ucs-controls\ and
scripts\ucs-*.
Full verification 09:55-10:03 on 2f41d97 plus this round's change
(D:\CLAUDE PROJECT\Temp\ironmemo-win\verify-ucs\summary.log): 40 steps, all exit 0 - workspace 469 passed / 0 failed /
21 ignored, the shell without the engine 174, clippy x3, round and required tests (the four new ones by name), the
memory test (PEAK HEAP FLAT) and the three negative controls (NEGATIVE CONTROLS OK 3/3), fmt, freeze, IPC, workflow,
the MSIX gate and its two control sets, secrets, UI-OK, the network self-test, eol 0, locks unchanged. The first full
run (09:42-09:50, logs in verify-ucs\run1\) had 39 of 40 steps at exit 0: round-tests failed once on the
timing-sensitive engine test stalled_disk_raises_disk_not_responding (no tone in 61-69 s, "written after the drive
answered"); it passed in the same run's workspace tests and required tests, in 5 of 5 single reruns and in a rerun of
the step (ROUND-TESTS-OK, 47 round tests); the decode at its end (export.rs, changed in this round) hands the decoder
the same packets in the same order as before, so the same files give the same samples (decode hashes equal 42 of 42):
the missing tone lies in what the engine wrote (backlog item in docs/13 section 8). Not re-run: the hardware suites
and the root ledger (R5 plays sound; a new yes is needed).

MSIX deferred update, 2026-12-28/29 (decision D143, the follow-up of D139 for channel B, founder decision В8; founder
question 42). The MSIX manifest declares `xmlns:uap17`, lists uap17 in IgnorableNamespaces and sets
`<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>` in Properties: on Windows 11 24H2 (build 26100) and later a
Store update waits until the app is closed or the PC restarts instead of closing a running recording; required Windows
updates and restarts still close the app (D34 seals the recording on WM_ENDSESSION); Windows 11 before 24H2 skips the
element. MinVersion stays 10.0.22000.0 (question 42 asks the founder about 10.0.26100.0: every Windows 11 version
before 24H2 is out of servicing) and MaxVersionTested 10.0.26100.0, which must not drop: below the build that brought
uap17, Windows treats the namespace as inapplicable and ignores the element (makeappx 10.0.26100.9457 says so for
10.0.22000.0; microsoft/terminal PR #18252). scripts/gates/check-msix-manifest.mjs checks the namespace, the ignorable
entry, one element inside Properties, the value defer and MaxVersionTested >= 10.0.26100.0 (GATE CONTROLS OK 15/15);
packaging/msix/build-msix.ps1 reads the manifest back from the packed .msix before signing and deletes a package
without it (BUILD CHECK CONTROLS OK 9/9; an end-to-end build without the element: exit 1, no package left, the
template restored byte for byte). A Store-channel build passed (MSIX BUILT, 7391219 bytes). Second opinion, simple
panel: 9 of 13 channels answered (7 families), $0.0659; all 7 families kept the XML and MaxVersionTested
10.0.26100.0. Docs: QUESTIONS.md (D143, the В8 row, question 42), docs/13 sections 8, 9 and 10, STATUS.md section 5,
PACKAGING.md section 3, packaging/README.md section 2, docs/ms-store-submission-pack.md, FINAL-REPORT section 9. Not
verified: a real Store install and update on 24H2 or later (no Store account yet; docs/13 section 8 lists what to look
at). Logs and scripts: D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-defer-check\ and
D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\msix-defer-*.
Full verification 08:49-08:54 on 018ecb0 plus this round's change
(D:\CLAUDE PROJECT\Temp\ironmemo-win\verify-msix-defer\summary.log): 38 steps, all exit 0 - workspace 465 passed / 0 failed / 21
ignored, the shell without the engine 174, clippy x3, round and required tests, fmt, freeze, IPC, workflow, the MSIX
gate and its two control sets, secrets, UI-OK, the network self-test, eol 0; the end-to-end build without the element
again failed as it must (BUILD NEGATIVE CONTROL OK, 08:48). Not re-run: the hardware suites and the root ledger (R5
plays sound; a new yes is needed).

Git order and review gaps, 2026-12-28 (the founder's brief of 2026-12-28 with the [SYNC] issues ironmemo-windows-app#24
and ironmemo-macos-app#13; split by message with the session «IronMemo macOS приложение», which took all macOS work,
so this session did only Windows; decisions D138-D142). PR #25 (founder decisions В1-В4 and В8 of issue #24) was
verified on its head b154bbc (the macOS session's run 17:40-17:46, its logs checked here: workspace 460 passed / 0
failed / 21 ignored, the shell without the engine 171, clippy x3 and all gates clean; the founder-answers
click-through failed on two stale link words), fixed in 53ae764 (FOUNDER
ANSWERS UI CHECK OK) and merged pinned to that head: e20cc51. The local main had diverged with two commits never pushed
(af7a6da Hardening v2, 9932ed4 founder B1-B4); origin holds the same rounds (944a3e2..5296b72 and PR #25), and the two
lines differed only in docs/15-grok-4.7-review.md and that click-through. The old line is kept as branch
backup/pre-sync-2026-12-28 (9932ed4), main = origin/main, and its full docs/15 (10209 bytes; origin's 37b37fe holds a
4638-byte Russian summary of the same review) is restored. Review gaps closed without frozen files: D138 an unknown
balance or price raises the low-credits warning and the window says the price is unknown; D139 no self-updater, with a
guard test (a Store update may still close a running MSIX app unless the package defers it: docs/13 section 8); D140
the server abort of an explicit Cancel on a thread of its own (the negative control caught the synchronous PR #25
hook); D141 a Cancel confirmation that is true for both upload paths. Docs: PROTOCOL.md section 1.3 (the abort route
and when it is sent), AUDIO-POLICY.md section 6 and KILL-CRITERIA.md K5 (compaction off by default), docs/13 sections
4 (questions 23-24 for Victor), 5.4, 5.6, 8 and 9, QUESTIONS.md (D138-D142, the founder decisions of issue #24,
questions 39-41 answered), STATUS.md, FINAL-REPORT steps 6, 7 and 14. Full verification 18:05-18:11 on e20cc51 plus
this round's code (D:\CLAUDE PROJECT\Temp\ironmemo-win\verify-review-gaps\summary.log): 36 steps, all exit 0 -
workspace 465 passed / 0 failed / 21 ignored, the shell without the engine 174, clippy x3, round and required tests,
fmt, freeze, IPC, workflow, secrets, UI-OK (build, node tests, 4 click-throughs), the network self-test, eol 0. Not
re-run: the hardware suites and the root ledger (R5 plays sound; a new yes is needed in this session). Found on
2026-12-28: the repository is public since its creation on 2026-12-24 (GitHub: created_at and the PublicEvent both
2026-12-24T15:05:20Z), while these docs said private; the choice is the founder's (docs/13 section 5.4).

Founder-answers round, 2026-12-26 (the founder answered 30 of the 38 open questions; the answers verbatim and their
reading: D:\CLAUDE PROJECT\Temp\ironmemo-win\CHECKPOINT-founder-answers.md and QUESTIONS.md; the outcome of every
answer: docs/13-founder-answers.md; decisions D126-D137). Contract revision 2 (IPC v2, eccf6a6) and revision 3
(sign-in errors travel in LoginState, 1554696 = the new Freeze SHA). Eight Claude Opus work packages in worktrees,
each re-verified by the driver with gate-check and merged: wp-a (device-loopback compensation, output conditions,
audibility ranking, silent-output detector), wp-e (four engine warnings, no wait on a stalled disk), wp-u (one PUT,
multipart after a mid-body failure, Q22 client fixes, expired-session text, held staging copy), wp-f (owner-only
folders, shared-folder flag, default-output self-test, release test mode), wp-ci (release pipeline, one signing job
behind an environment), wp-n (network test tolerates the WebView2 runtime traffic, answer 29), wp-s (sign-in by
browser and by e-mail code, second factor, refresh rotation, session expired, baked addresses in release), wp-ui
(the round's screens). wp-a is 9/10: G5 needs a second audio output (founder step, docs/13 section 5.6). The installer
network check on 08e0182 caught a regression of the round: signed out, the app asked the sign-in server for its
methods at start-up (one connection to app.ironmemo.com). Fixed in 0ec9b2a (D136): NETWORK ALLOWLIST OK (remote=0, udp=0, samples=289, seconds=150, tolerated=0, hosts=none); idle own WS
36.2 / 23.8 / 36.6 MB (window / tray / after close) against 41.0 / 28.8 / 41.2 MB before the fix. Full verification 09:02-09:08 on
0ec9b2a (D:\CLAUDE PROJECT\Temp\ironmemo-win\full-verify-founder\summary.log): workspace 455 passed / 0 failed / 21 ignored
over 22 targets, the shell without the engine 171, clippy clean, all gates, UI-OK, node 57/57, hardware 16 + 3 + 3
with sound; only the two-output hardware test fails (one output on this PC). Measurements (fa-hw-measure.log):
compensation at -17.26 dB volume = 17.26 dB gain, error 0.55 dB; our capture ducks other sound by 0.00 dB
(control: 18.08 dB). Installers rebuilt 08:48-08:58 on 0ec9b2a (docs/08). Live attack ran once 09:00 on 0ec9b2a
(answer 37): HACK-LIVE OK, no hole in the installed app; do not ship the bare exe (docs/12 item 9). Paid CI
(answer 36): runs 51953031746 on 08e0182 and 51957842106 on 0ec9b2a, both success, no secret read, nothing
published (D:\CLAUDE PROJECT\Temp\ironmemo-win\paid-ci-plan-founder-answers.md). F1 test note fix ce535e4 (test code). Docs
commit 79bafe6, root run 11 (09:41-10:03 on 79bafe6, D:\CLAUDE PROJECT\Temp\ironmemo-win\root-run-11.log): ALL MET (7 met,
reran 7, previously met reverified 6 (R5 was unmet after root run 10)); root run 10 on the same commit (09:14-09:36) was UNMET 1: R5, because leaves 1.3.1 and 1.4.1 G2 ran the new two-output hardware test, which fails by design on a one-output PC; both G2 now skip it by name like the full verification and wp-a G6 (approved and re-run before root run 11). Then this docs commit, pushed. Open: round gate G2 (second audio output) and
G10 (release for Viktor: three founder answers).

Review-hardening round, 2026-12-25 10:48 - 19:23 (autopilot; the founder: «делай со звуком все ок» - the test tones may
play - then, verbatim in .unlazy/review-hardening/GATES.md: check words in different languages, the app must have its
icon, a summary of how the app records sound, a review as an experienced security engineer and programmer of the
logic and the code with every found bug fixed, then a hacker pass that finds and closes holes; continue until done;
push). Root run 8 (10:48:11-11:11:37 on ddc9936, root-run-8.log): ALL MET (7 met, reran 7, previously met reverified
6), the first root run with the hardware suites playing sound. Languages: 30 languages, 70 voices, 8400 words at 6
levels with and without noise, plus continuous speech: the pause compaction lost 18 words before D83 and 7 after,
continuous speech 176 ms -> 0 ms (LANG-COMPARE oracle, docs/11 section 7). Icon: D82 (NSIS installer, its
uninstaller and the idle tray icon; ICONS OK files=2, 579 brand pixels of 1024). Reviews: three Claude Opus reviewers
(security, audio logic, app logic; reports in D:\CLAUDE PROJECT\Temp\ironmemo-win\reviews\) - 40 findings (medium
8, low 19, info 13): 37 accepted and fixed, 2 later, 1 noted; hacker pass: 28 attacks, 10 holes closed, 17 held, 1
later (docs/12-security-and-logic-review.md; the live attack script was refused by the permission classifier, open
question 37). Fixes D82-D125 in six Claude Opus work packages plus driver edits, each with tests and negative
controls (133 controls, all caught). Verified 17:19-17:29 (D:\CLAUDE PROJECT\Temp\ironmemo-win\full-verify\
summary.log): workspace 353 passed / 0 failed / 14 ignored over 22 targets, the shell without the engine 125, clippy
clean, all CI gates, node 30/30, three clickthroughs. Installers rebuilt 17:37 (docs/08; ICONS OK, WINDOW RENDERS OK,
SILENT INSTALL OK, MSI EXTRACT LAUNCH OK, idle WS 38.1 / 23.4 / 36.3 MB, NETWORK ALLOWLIST OK samples=170). Hardware
with sound 18:22-18:38: E2E 3/3; WASAPI 11/11 after D125 (device loopback records after the Windows volume: at 14 % =
-29.72 dB the tone came 28.8 dB below process loopback; open question 16). D124: the idle RAM test waits up to 60 s for
the WebView2 window (6-33 s on this PC, the same for the ddc9936 build; open question 38). Re-checks 18:50-18:53
(precommit\summary.log, 35 checks exit 0). Commit 8e81310 (code + docs), root run 9 (18:54:33-19:23:24 on 8e81310, root-run-9.log):
ALL MET (7 met, reran 7, previously met reverified 7), then this docs commit, pushed.

Follow-up round after the backend review, 2026-12-24 17:35 - 2026-12-25 03:04 (autopilot; the founder: continue
without questions until done, then check what was missed; audio quality on all devices and languages, at least 50
problems from the web; reports in tables with an output-token table for every second-opinion model). Commits on main
after 8b2bf51: b851921 (independent review G3, D42-D48), a298bd9 (D49 rustfmt, the fmt gate skips frozen files),
fbbbf3a (D50), a316caa (D51), e7d61c2 (D52), 4fbe49d (D53-D59), 12580b0 (D60), aa8413c (D61-D64), 851576c (D65, open
questions 15-28), 28dea50 (D66), 2992ea7 (D67, D68), 0276dc5 (second opinion, batch A - uploads and the account:
D69-D75), 7593cd7 (docs/11-audio-quality-review.md: 102 problems from opened sources in 8 languages, fact-checked;
AUDIO-POLICY round 2; IT note on WebView2 traffic), ba943b1 (second opinion, batch B - audio: D76-D81), then the
round-2 docs commit (docs/07, docs/08, this file, FINAL-REPORT). Second opinion G4 (codex GPT-6.1 Sol and agy4neon
Gemini 4 Neon, subscription CLIs, $0; report D:\CLAUDE PROJECT\Temp\ironmemo-win\second-opinion-backend-review.md,
triage D:\CLAUDE PROJECT\Temp\ironmemo-win\g4-triage.md): 39 findings, 23 accepted (all 8 named by both families),
13 rejected with proof, 2 to the backlog; output tokens codex 31351, agy4neon 82233. Verified on the tree of ba943b1
(D:\CLAUDE PROJECT\Temp\ironmemo-win\batchB-checks.log, 02:39-02:41): cargo test --workspace 266 passed / 0 failed /
14 ignored over 22 targets, the shell without the engine 73 passed, clippy -D warnings clean, all 13 CI gates;
negative controls 12/12 (batch A, mutate-batch-a.py) and 17/17 (batch B, mutate-batch-b.py) caught. Installers
rebuilt 2026-12-25 02:53 on ba943b1 (docs/08 table, artifacts/ refreshed by scripts/collect-artifacts.ps1, the R7
oracle ARTIFACT HASHES VERIFIED 5 files); SILENT INSTALL OK (02:55) and MSI EXTRACT LAUNCH OK (02:56) on that build;
idle Working Set of the own process 38.0 / 23.3 / 38.1 MB (window / tray only / after the close button, 02:56-02:58)
and NETWORK ALLOWLIST OK (remote=0, udp=0, samples=267, seconds=150) at 03:00 (docs/07 sections 6-7, log
ram-network-round2.log). Not re-run: the WASAPI and E2E hardware suites - they play a 1 kHz tone and synthetic speech
through the speakers, and the output of this PC is not muted (volume 0.10, read-only check
D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\check-mute.ps1 at 02:54); the driver neither plays sound while the
founder is away nor changes audio settings (D18). Root run 7 (2026-12-24 17:37:44-18:03:58 on 8b2bf51,
root-run-7.log): UNMET 1, met 6 - R5 failed on leaf-1.4.1:G5, WebView2 runtime traffic to Exchange Online (open
question 29: 9 of 13 runs 17:37-19:04 had it, none of 12 runs since 19:10, none at 03:00). Root run 8 not run: R5
re-executes the hardware suites (next action 1).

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
1554696ba7f401bc7de7f003bef3dc59d3915eaf (contract revision 3 of 2026-12-26, docs/06.5-contract-freeze.md section 10;
revision 2: eccf6a6, section 9; the original freeze: 06afbad); check-freeze passes on main.

## Git
main: ... 50b88b6 (integration) -> db25502 -> 780f1e5 (single-instance pre-checks) -> 58c858a (D21) -> c4dd80c
(docs/07) -> a90213a (docs/08) -> e69edbb (silent-install test, D22) -> 72d9cbf (D22 docs, IT note, data folder per
D17) -> f3827d9 (packaging README) -> 4515d9d (STATE + FINAL-REPORT) -> b1dabc4 -> fee368f (root result) -> df1aaed (launch tests remove the empty default
data folder) -> f6cf695 (final docs) -> ae69d37 (founder steps: how to record F1-F3 for R6) -> c6bb4b2 (GitHub origin noted) -> 255c031 (D23 NSIS
installer hook, side session) -> 7876312 (D23 in STATE and FINAL-REPORT) -> ca789a7
(elevated MSI test helpers fix) -> e2a1484 (root 7/7 in STATE and FINAL-REPORT) -> 295ff03 (audio round D24-D35)
-> 792f80a (root 7/7 of the audio round in STATE and FINAL-REPORT)
-> 8b2bf51 (backend review D36-D41) -> b851921 (D42-D48) -> a298bd9 (D49) -> fbbbf3a (D50) -> a316caa (D51)
-> e7d61c2 (D52) -> 4fbe49d (D53-D59) -> 12580b0 (D60) -> aa8413c (D61-D64) -> 851576c (D65) -> 28dea50 (D66)
-> 2992ea7 (D67, D68) -> 0276dc5 (D69-D75) -> 7593cd7 (docs/11) -> ba943b1 (D76-D81) -> 882da9d (round-2 docs)
-> ddc9936 (missed-items pass) -> 8e81310 (review round D82-D125) -> bde201c (review-round docs)
-> founder-answers round: eccf6a6 (contract revision 2) -> 78ccda0 -> 1554696 (revision 3, Freeze SHA) -> 3f1be9d -> 91a65d3 (merge wp-n) -> 45ee61f -> f485bf9 (wp-f) -> 89c9b20 (wp-a) -> 6848813 -> 9503e9b (wp-ui) -> a2bc443 -> 94568a3 (wp-ci) -> a6384e8 -> f3bad94 (wp-s) -> 6ef1f32 (wp-e) -> 87a5b2f -> e15ec5f (wp-u) -> 08e0182 -> 0ec9b2a (D136) -> ce535e4 (F1 note) -> 79bafe6 (round docs)
-> 53f841d (founder-answers STATE and FINAL-REPORT)
-> Hardening v2 (another orchestrator, W-R1..W-R9): 944a3e2 (STATUS.md) -> 37b37fe (docs/15) -> 9737aab -> 6eec59f -> ee380cb -> 29c5466 -> 58b3784 -> 2bfc1b0 -> c160cd9 -> 072a8a0 -> 5296b72
-> PR #25 (founder decisions В1-В4, В8): 6fa05e1 -> 3b91630 -> d442840 -> 4d05471 -> c23afbc -> b154bbc -> 53ae764 -> e20cc51 (merge)
-> git order and review gaps D138-D142: 018ecb0
-> MSIX deferred update D143: 2f41d97
-> upload copy streaming D144: d6bedf4
-> Store restart prompt D145 (this commit).
After the third root run the folder was absent: the gates leave no trace in
the profile. Remote origin = https://github.com/PMtech-am/ironmemo-windows-app (account PMtech-am), created
2026-12-24 at the founder's request and public since then (found on 2026-12-28: GitHub gives 2026-12-24T15:05:20Z for
both created_at and the PublicEvent; these docs had called it private); all five branches were pushed. After each commit on main,
push it and compare `git rev-parse main` with `git ls-remote origin refs/heads/main`. The GitHub default branch was
leaf/1.3.1-capture-win (the first branch pushed); set to main on 2026-12-24 after the audio round
(gh repo edit PMtech-am/ironmemo-windows-app --default-branch main). The global
git config routes github.com to a helper whose token has no scopes (never change the global git config). Since
2026-12-28 the repository's own .git/config resets that list and uses gh (an empty `helper =`, then
`helper = !'C:/Users/user/Tools/gh/bin/gh.exe' auth git-credential`; gh 2.108.0 in C:\Users\user\Tools\gh, scopes
repo + workflow), so a plain `git push origin main` works.
The four wave-3 worktrees were removed on 2026-12-24 (branches leaf/1.3.1..1.3.4 kept, all merged into main);
their leaf ledgers are copied to D:\CLAUDE PROJECT\Temp\ironmemo-win\worktree-unlazy\.

## Ledgers (.unlazy/ironmemo-win/, PLAN rev 4)
| Ledger | State |
|---|---|
| leaves 1.1.1-1.4.2 (13) | last full pass inside root R5 2026-12-26 09:41-10:03 on 79bafe6 (root run 11, with sound); before: root run 9 2026-12-25 18:54-19:23 on 8e81310 |
| node-1.1, node-1.2, node-1.3, node-1.4 | ALL MET 2/2, 2/2, 7/7, 3/3 |
| node-1.5 | ALL MET 3/3, run by the founder: F1 device loopback + F2 MSIX packaged launch at 10:40 (normal shell), F3 elevated MSI install at 12:22 (elevated shell), on the 10:13 build; never executed by the driver; 2026-12-25 the driver ran the F1 command directly at 14 % volume after D125: TESTS VERIFIED (the ledger keeps the founder's run) |
| GATES.md (root) | ALL MET 7/7 (2026-12-26 09:41-10:03 on 79bafe6; root-run-11.log; reran 7, previously met reverified 6 (R5 was unmet after root run 10)); root run 10 (09:14-09:36 on 79bafe6) UNMET 1 (R5: the two-output hardware test in leaves 1.3.1 and 1.4.1 G2, now skipped there by name); before: ALL MET 7/7 (2026-12-25 18:54-19:23 on 8e81310, root run 9) and ALL MET 7/7 (2026-12-25 10:48-11:11 on ddc9936, root run 8, the first with sound); root run 7 (2026-12-24 17:37-18:03 on 8b2bf51) UNMET 1 (network, open question 29); R6 reads node-1.5 with --status only |
| .unlazy/backend-followup/GATES.md (round 2026-12-24/25) | G2-G5, G7, G8 met; G1 (root 7/7 on HEAD) and G6 (memory) close with gate-check after this commit is pushed |
| .unlazy/review-hardening/GATES.md (round 2026-12-25) | G3 (30 languages), G4 (icons), G5 (triage) pass by command; G1, G2, G6-G9 close with gate-check after this commit is pushed |
| .unlazy/founder-answers/GATES.md (round 2026-12-26) | G1, G3-G6, G8 pass by command; G7, G9, G11 manual with evidence (full verification, paid CI runs, live attack); G2 unmet (wp-a G5: a second audio output, founder step; the test itself passed on 2026-12-28 with a Bluetooth headset as the second output, issue #9 comment, but the ledger was not re-run); G10 unmet (release for Viktor waits for the founder's three answers); G12-G14 close with gate-check after this commit is pushed |
| git order and review gaps (2026-12-28) | no ledger of its own; checks: D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\verify-review-gaps-claude.sh (36 steps, all exit 0, 18:05-18:11) and gs-negative-abort.py (NEGATIVE CONTROL OK); the root ledger was not re-run (R5 plays sound: ask first) |
| MSIX deferred update (2026-12-28/29) | no ledger of its own; checks: D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\msix-defer-gate-controls.py (GATE CONTROLS OK 15/15), msix-defer-buildcheck-controls.ps1 (BUILD CHECK CONTROLS OK 9/9), msix-defer-build-negative.py (BUILD NEGATIVE CONTROL OK) the Store-channel build (MSIX BUILT) and verify-msix-defer.sh (38 steps, all exit 0, 08:49-08:54); the root ledger was not re-run (R5 plays sound: ask first) |
| Upload copy streaming (2026-12-29) | no ledger of its own; checks: the before/after hash run (HASHES IDENTICAL 42 of 42; D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\ucs-zz_copy_hashes.rs.txt, ucs-hashes-before.txt, ucs-hash-verify-final.log), tests/upload_copy_memory.rs (PEAK HEAP FLAT), scripts\ucs-negative-controls.py (NEGATIVE CONTROLS OK 3/3) and verify-ucs.sh (40 steps, all exit 0, 09:55-10:03; the first run 09:42-09:50 had one timing failure of an engine test, see the stage paragraph); the root ledger was not re-run (R5 plays sound: ask first) |
| Store restart prompt (2026-12-29) | no ledger of its own; checks: scripts\srp-negative-controls.py (NEGATIVE CONTROLS OK 5/5) and verify-srp.sh (42 steps, all exit 0, 21:14-21:23; the first run 20:58-21:08 on the code before the restart memo, also 42 of 42); not verified on a real Store install; the root ledger was not re-run (R5 plays sound: ask first) |

## Next action
1. Founder: the repository is public since its creation (2026-12-24): keep it public or make it private (on GitHub
   Free a private repository gets no environments; docs/13 section 5.4). Say who `igorsaevets` is (write access since
   2026-12-28 11:57 UTC; answer 36 asked for read access for Viktor). Then the environment release-windows with the
   signing secrets, a required reviewer and v* tag protection. Inviting anyone, creating an environment or secrets,
   pushing a v* tag and publishing a release each need the founder's explicit yes (round gate G10).
2. With the founder: the live production test (issue #11: a real account, uploads below and above 10 MiB with a
   network cut, the result checked on the server) and five minutes of live calls by docs/manual-test-checklist.md
   (issue #9; its two-output test passed on 2026-12-28).
3. Founder: the Kaspersky exclusion for cargo.exe (answer 9 B; docs/13 section 5.1; builds use toolchain 1.101.0
   meanwhile). Lawyer: the Terms for other markets (answer 3 B) and the wording of the consent sentence (В3).
4. Viktor: docs/13 section 4, questions 1-24 (issue #7). Unanswered founder questions 6, 8, 11, 12, 25-28 and 42
   (MinVersion of the Store package, D143). Backlog: docs/13 section 8 (the check of the MSIX deferred update and of
   the restart prompt of D145 on a real Store install, the app version in the comment header of the upload copy found
   with D144, and others).
5. After any later change to code or installers: re-run the affected leaf, then the root ledger through
   D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\root-run.mjs (it rebuilds the approved PATH and refuses on a
   mismatch). Its log must start with `start HH:MM:SS on <sha>` and end with `ROOT_EXIT=<n> end HH:MM:SS`
   (founder-check root-latest reads both). R5 plays a 1 kHz tone and synthetic speech: allowed for this round by
   answers 16, 18 and 19; in a later session ask first.

## Decisions taken under autopilot since the freeze
D16 MSIX MinVersion 10.0.22000.0; D17 data dir app_local_data_dir; D18 speakers stay muted (device-loopback tone ->
founder); D19 64 kbit/s; D20 MSI checked by administrative image + payload launch, packaged MSIX launch and elevated
MSI install -> founder; D21 WebView2 switches on every window; D22 silent-install test waits for a free exe and
judges Un.exe; D23 NSIS installer hook waits up to 10 s for other-account readers of the exe before the stock Tauri
check (QUESTIONS.md; open question 7 keeps the upstream report); D24-D35 audio round (QUESTIONS.md,
docs/09-audio-review.md); D36-D41 backend review (QUESTIONS.md, docs/10-backend-review.md); D42-D48 review of the
backend fixes (G3); D49-D50 code style and the synthetic lockstep; D51-D68 second audio round
(docs/11-audio-quality-review.md, AUDIO-POLICY.md); D69-D81 fixes from the second opinion G4 (uploads and the account
D69-D75, audio D76-D81); D82-D125 review round 2026-12-25 (QUESTIONS.md, docs/12-security-and-logic-review.md): icon D82, sound gate D83-D84, audio crate D85-D96, shell security D97-D102, D111, D114, D119, UI D103, D108, D123, CI D110, D112, D113, shell logic D104-D107, D109, D115, D120-D122, engine D116-D118, tests D124-D125; D126-D137 founder-answers round 2026-12-26 (QUESTIONS.md, docs/13-founder-answers.md): answer readings D126-D129, owner-only folders and wide groups D130-D131, release pipeline and GitHub plan limits D132, stalled disk D133, sign-in D134, upload D135, the start-up sign-in request removed D136, the RAM negative control waits 0 s D137; D138-D142 git order and review gaps 2026-12-28 (QUESTIONS.md): the credits warning fails closed D138, no self-updater D139, the server abort off the cancel path D140, a true Cancel confirmation D141, the git and GitHub order D142; D143 the MSIX package defers a Store update while the app runs, 2026-12-29 (QUESTIONS.md, docs/13 sections 8 and 9); D144 the upload copy, the .opus export and the decode read one segment at a time, 2026-12-29 (QUESTIONS.md, docs/13 section 8, docs/12 LA6); D145 the Store package offers a full restart when a deferred update waits and the app is idle, 2026-12-29 (QUESTIONS.md, docs/13 section 8).

## Key facts
- Store restart (D145): StoreContext only in channel msix and only for a Store-signed package
  (Package::Current().SignatureKind() == Store); a developer-signed MSIX never asks the Store. An exe from the package
  folder started by the app runs inside the package, so the relaunch helper keeps the package in use until it exits
  (right after starting explorer.exe). windows 0.62 keeps IAsyncOperation in the windows-future crate and does not
  re-export it: the Store calls poll Status() instead of naming the type, so Cargo.lock stays unchanged.
- Upload copy (D144): the copy, the .opus export, compaction_map and decode_recording_with read one segment at a time
  in two passes; read_recording keeps the whole recording in memory and is for tests and tools only. The bytes of the
  copy include the app version (the vendor string in its OpusTags).
- MSIX manifest (D143): MaxVersionTested stays 10.0.26100.0 or higher, or Windows treats uap17 as inapplicable and
  silently ignores `<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>`; the gate and build-msix.ps1 refuse a
  lower value. The order inside Properties is free (xs:all in the SDK 26100 schema).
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
  positive control, hook trace). On 2026-12-25 it also refused the live hack script (hack-live-tests.ps1, open
  question 37), a registry/file read of the WebView2 runtime version and a CPU-load query; none was retried. On
  2026-12-26, after answer 37, the live attack script ran once (HACK-LIVE OK).
- Every app start creates an empty %LOCALAPPDATA%\com.ironmemo.recorder even with IRONMEMO_DATA_DIR and
  WEBVIEW2_USER_DATA_FOLDER set (0 files, isolation holds); the launch tests remove it if it was absent before.
- Thresholds: AUDIO-POLICY.md "Пороги и эвристики".
- Line endings: most repo files are LF; 28 tracked files are CRLF (2026-12-25), among them QUESTIONS.md,
  crates/audio-pipeline/src/impls/engine/mod.rs and analysis.rs, export.rs, uploader.rs and ironmemo.rs,
  crates/audio-pipeline/tests/upload.rs and export.rs, docs/05-design-spec.md, src-tauri/src/self_test.rs.
  D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\eol-vs-head.py [--fix] compares every changed file with HEAD.
- Never `cargo fmt --all` (it reformats the frozen lib.rs): rustfmt --edition 2021 <files>, then
  restore-eol-after-fmt.py (temp scripts), then node scripts/gates/check-fmt.mjs (D49).
- Speakers: on 2026-12-25 the founder allowed the test tones («делай со звуком все ок»); the output was unmuted at 14 %
  (-29.72 dB, read-only D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\check-volume-db.ps1) and root runs 8 and 9
  played the tones. In a later session ask again before sound-playing runs. Device loopback on this PC records after
  the Windows volume (D125, open question 16).
- WebView2 window creation takes 6-8 s, now and then up to 33 s on this PC, at the first start and at a reopen alike,
  the same for the build before the review round (D124); measure-idle-ram.ps1 waits up to 60 s (-WindowWaitSeconds).
  On the 2026-12-26 builds the window came back after 0.5 s (cause not investigated); the RAM negative control
  therefore waits 0 s (D137).
- Hung `cargo check --target aarch64-apple-darwin` processes of the macOS session (cargo 27048 and 63668 with rustc
  5444 and 34988, since 2026-12-23/24) are not this project's: never stop them (gone by 2026-12-28 17:41).
  Python write_text on Windows writes CRLF: edit with read_bytes/write_bytes, or run
  D:\CLAUDE PROJECT\Temp\ironmemo-win\scripts\restore-lf.py before committing.
- On this PC WASAPI loopback delivers packets even in silence (282 blocks in 3.01 s, rms 0), so the D29 silence fill
  is covered by a unit test only. The device-loopback tone test needs the output unmuted (else SKIPPED).
- Kaspersky flagged C:\Users\user\.rustup\toolchains\stable-x86_64-pc-windows-msvc\bin\cargo.exe
  (PDM:Trojan.Win32.Generic.nblk, behaviour-based) on 2026-12-24; nothing was pressed; answer 9 B: the exclusion is a
  founder step (docs/13 section 5.1).
- In Git Bash verify-doc with a "/compact" token needs MSYS_NO_PATHCONV=1 (else the token becomes a path).
- Backend (docs/10): errors come as stapel {localizable_error, error, params}; workspaces at /workspaces/api/v1/,
  profile /auth/api/v1/me/, recordings at /recordings/api/. GitLab is readable only through the shared
  playwright-extension Chrome, which other sessions drive (do not switch their tabs); the stapel framework is public
  on GitHub (usestapel/*). ironmemo.rs and tests/upload.rs are stored with CRLF.
- The repository is public (since 2026-12-24): code, history, issues and CI artifacts are visible to anyone; never
  commit personal data, tokens or logs with addresses, and keep issue and PR text free of them too.

## Open bugs
none known on main (2026-12-28: workspace 465 passed / 0 failed / 21 ignored on e20cc51 plus the D138-D141 code,
clippy clean; the hardware suites were last green with sound on 2026-12-26; the two-output test passed on 2026-12-28
with a Bluetooth headset, issue #9; the unanswered questions and those for Victor are product, backend or legal
decisions, not known bugs). Verified in `crates/audio-pipeline/src/impls/resample.rs` and `tests/resample.rs` (D63): rates `< 32 kHz` and `> 48 kHz` (8, 16, 96, 192 kHz) already use the 256-tap Blackman-Harris windowed-sinc anti-aliasing filter (>60 dB stopband rejection). Not changed (open question 12, unanswered): if microphone and output vanish together
and neither returns, the timeline waits (gaps over 120 s are cut). Residual risk after D23 (open question 7): a reader of
the exe that holds it longer than 10 s, or appears in the milliseconds between the hook's last check and the stock
check, still aborts a silent uninstall (Un.exe exit 2, nothing removed) or an update over the copy.

# 15 — Независимое ревью Grok 4.7 High (IronMemo Windows)

**Дата:** 2026-12-27  
**Оркестратор:** Antigravity (Gemini Neon High)  
**Ревьюер:** `grokbuild47` — **Grok 4.7 (`grok-4.7-build`, `effort: high`)**, xAI-подписка (`$0`, `--no-fallback`, `--answer-cap 0`, `grok 1.0.116`)  
**Объект ревью:** `D:\CLAUDE PROJECT\ironmemo-windows-app` (HEAD `53f841d`)

---

## 1. Телеметрия и верификация прогона

| Параметр | Значение (`diagnostics.json`) |
|---|---|
| Канал / модель | `grokbuild47` · `grok-4.7` (served: `grok-4.7-build`) @ `high` |
| Длительность | `434.0 с` (13 агентных шагов) |
| Входящие токены (с кэшем) | `166 363` (+ `1 183 488` cached) |
| **Исходящие токены (всего)** | **`33 509`** |
| **Из них reasoning-токены** | **`24 641`** |
| Размер ответа на диске | `29 474` байт (`~7 368` ток. текста) |
| Стоимость | Подписка xAI (`$0`; CLI-оценка `$0.4127` — не биллинг) |
| Канарейка (`rustls` + `withGlobalTauri: true`) | **ПРОЙДЕНА (опровергнута по файлам с точными цитатами `Cargo.toml:36-38` и `tauri.conf.json:19-21`)** |
| Цитаты (`citecheck`) | 7 проверено: `5 LIVE`, `2 SKIPPED`, `0 DEAD` |
| Маркер завершения | `WIN-GROK47-REVIEW-DONE` — присутствует, `exit=0`, `warnings=[]` |

---

## 2. Триаж оркестратора (сверка каждого тезиса с кодом на диске)

### Принято и подтверждено по коду / документации
1. **Необратимая защёлка `tap_before_volume` и скачок до `0.999`** (`crates/capture-win/src/compensation.rs:211-229`) — подтверждено построчно: одиночный пик выше `volume_factor * +3 dB` навсегда выключает компенсацию до конца стрима, а на блоке перехода `jump_to(limit)` поднимает пик до `FULL_SCALE_LIMIT` (`0.999`) до 20 мс рампы.
2. **Finalize без повторной отправки файла после `SessionGone`** (`crates/audio-pipeline/src/impls/ironmemo.rs:737-756`) — подтверждено построчно: код действительно создаёт новую сессию и финализирует её без повторного PUT, опираясь на предположение о фиксированном ключе объекта в MinIO; при `nginx proxy_request_buffering on` (подтверждено по докам nginx) не проверено на реальном сервере.
3. **1-секундный таймаут барьера смены аккаунта** (`crates/audio-pipeline/src/impls/uploader.rs:388-396`) — подтверждено построчно: по истечении `PARK_ACK_WAIT` смена аккаунта идёт дальше при активной загрузке.
4. **Loopback HTTP в release `settings.json`** (`ironmemo.rs:215-222`, `docs/13-founder-answers.md:291`) — подтверждено.
5. **Per-user DLL sideloading в NSIS-установке** (`docs/12`, `docs/13:241-246`) — аргумент Grok принят: в per-user NSIS любой процесс текущего пользователя может положить DLL рядом с подписанным exe, сохраняя валидную подпись; фикс `SetDefaultDllDirectories` + `/DELAYLOAD` нужен до публичного NSIS, а не только для «голого exe».
6. **96/192 кГц алиасинг ресемплера** (`docs/STATE.md:263`) — корректно указано противоречие с «Open bugs: none known».
7. **Пробелы CI/подписи** (`release-windows.yml:198, 300, 468`) — подтверждены 7-дневный retention exe для `sign`, отсутствие `--no-binary-patching` в `tauri bundle`, отсутствие реального прогона `sign`/`artifact-signing-cli`, а также актуальные лимиты планов GitHub (environment secrets — Pro/Team/Enterprise, required reviewers в private repo — только Enterprise).
8. **Credits fail-open** (`src-tauri/src/credits.rs:32-47`) — подтверждено построчно: отсутствующая/некорректная цена возвращает `false` («не мало кредитов»).
9. **WebView2 онлайн-бутстраппер** (`tauri.conf.json`) — подтверждено: offline/fixedVersion не заданы, в корпоративной сети с закрытым доступом к Microsoft установка упадёт.
10. **SmartScreen и EV-сертификат** — подтверждено по официальной странице Microsoft Learn (обновлено 2026-08-17): EV больше не даёт мгновенной репутации SmartScreen; нужно закладывать предупреждение в инструкцию бета-тестерам.

### Требует дополнительной проверки / открыто (не доказано до конца без живого стенда)
- Поведение `switch_to_parts` и `check_finished` на реальном MinIO + nginx (сам Grok честно указал это в «Weakest point»).
- Поведение парсера `entitlement`/`action-costs` в Windows-клиенте на живых ответах `app.ironmemo.com` (на macOS этот парсер уже сломан — на Windows нужно прогнать живую сверку с реальным JSON).

---

## 3. Полный оригинальный отчёт Grok 4.7 High (без сокращений)

> Ниже приведён полный, несокращённый вывод `grokbuild47` (`D:\ironmemo-ops\review-windows\GROKBUILD47.md`).

---

### Executive Summary & Canary
- Claim: *"Windows uses `rustls` for TLS in `ureq` and sets `withGlobalTauri: true`."* → **Refuted on both halves** (`Cargo.toml:36-38` uses `native-tls` / Windows schannel; `tauri.conf.json:20` sets `"withGlobalTauri": false`).
- **Production Readiness Score**: **5 / 10** as a signed beta for Viktor · **3 / 10** as a first customer download.
- **Release Blockers**:
  1. No authenticated session and no upload have ever hit production.
  2. Sign job and draft release have never run; new Authenticode publisher still faces SmartScreen warnings.
  3. Two-output "Whole PC" ranking and silent-output flag have never run on 2 devices.
  4. Backend mixes stereo to mono (`-ac 1`) without channel leveling and re-encodes to 24 kbps mono, throwing away 64 kbps stereo and risking buried far-end/mic speech.

### Key Findings by Area
1. **Silent Wrong Results**:
   - `compensation.rs:211-229`: irreversible `tap_before_volume = true` latch on a single +3 dB peak + `0.999 / block_peak` transition spike; +30 dB cap leaves sliders below −30 dB quiet.
   - 96/192 kHz resampler aliasing (`STATE.md:263-264`).
   - `ironmemo.rs:730-750`: finalize-without-resend after `SessionGone` + `ironmemo.rs:696-697` skipped re-PUT under `nginx proxy_request_buffering on`.
   - `uploader.rs:116, 388-395`: 1-second account-switch barrier timeout during active PUT; no-abort policy leaves ghost recordings and 6-hour server emails.
   - `credits.rs:32-47`: missing/unparseable price fails open to "not low" → surprise 402 on upload.
   - `ironmemo.rs:215-222` & `docs/13:291`: release build still accepts loopback HTTP in `settings.json` and sends tokens there.
   - Per-user NSIS DLL sideloading (10 planted DLLs loaded in live test).
2. **Auth & Upload vs Live `app.ironmemo.com` (2026-12-27 anonymous GETs)**:
   - Confirmed live: `/workspaces/api/v1/` (401), `/auth/api/v1/me/` (401), `/recordings/api/` (401), `/recordings/api/recordings` without slash (401; trailing slash returns 404).
   - Unverified: presign TTL vs `proxy_request_buffering on`, `x-amz-checksum-sha256` & `Content-Type` (`ironmemo.rs:955`) signature match, live 409 idempotency, `/qr-confirm` guest/logged-out behavior, legal terms line for email-code signup (`ad_consent=unknown`).
3. **CI / Supply Chain (`release-windows.yml`)**:
   - 5-job secret split is sound on paper, but `sign`/`publish` never ran.
   - GitHub plan limits verified (2026-12-27): private repo environment secrets need Pro/Team/Enterprise; required reviewers need Enterprise.
   - 7-day exe artifact retention (`:198`) risks failing slow approvals; `tauri bundle` (`:468`) lacks `--no-binary-patching`; `artifact-signing-cli --locked` (`:300`) unverified; test MSIX + `.cer` in 30-day unsigned artifact; WebView2 online bootstrapper fails behind strict corporate proxies; Tauri NSIS Restart Manager bug (`tauri-apps/tauri#16809`) still open.
4. **UNASKED & Pragmatic / Grey Alternatives**:
   - Ship Viktor a signed beta without Enterprise/Store: GitHub Pro private repo + `v*` tag ruleset, OR sign once locally with Artifact Signing / OV cert + send NSIS + `SHA256SUMS` out-of-band (or test MSIX + temporary cert for Viktor only).
   - Use **VB-CABLE** or a second virtual output on the Windows dev PC to run the ignored 2-output WASAPI test immediately without buying hardware.
   - Client-side slow per-channel normalization before Opus as a pragmatic temporary workaround if Viktor cannot fix server-side `-ac 1` before first users.
   - Do **not** unify `capture-win` with macOS Core Audio; share only OS-agnostic outbox/upload/sign-in layers.
   - Add `SetDefaultDllDirectories` before the first NSIS drop; gate or low-pass >48 kHz outputs; consider `abort` on explicit user Cancel (question 39B).
5. **Weakest Point of Review**:
   - Did not execute the app or read `switch_to_parts` / `check_finished`; finalize-without-resend and compensation latch require live reproduction on real nginx/MinIO and a full-scale sound at 14% volume.

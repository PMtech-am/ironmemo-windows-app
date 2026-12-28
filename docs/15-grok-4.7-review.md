# 15 — Независимое ревью Grok 4.7 High (IronMemo Windows)

**Дата:** 2026-12-27
**Оркестратор:** Antigravity (Gemini Neon High)
**Ревьюер:** grokbuild47 — **Grok 4.7 (grok-4.7-build, effort: high)**, xAI-подписка ($0, --no-fallback, --answer-cap 0, grok 1.0.116)
**Объект ревью:** D:\CLAUDE PROJECT\ironmemo-windows-app (HEAD 53f841d)

## 1. Телеметрия и верификация прогона

| Параметр | Значение (diagnostics.json) |
|---|---|
| Канал / модель | grokbuild47 · grok-4.7 (served: grok-4.7-build) @ high |
| Длительность | 434.0 с (13 агентных шагов) |
| Входящие токены (с кэшем) | 166 363 (+ 1 183 488 cached) |
| **Исходящие токены (всего)** | **33 509** |
| **Из них reasoning-токены** | **24 641** |
| Размер ответа на диске | 29 474 байт (~7 368 ток. текста) |
| Стоимость | Подписка xAI ($0; CLI-оценка $0.4127 — не биллинг) |
| Канарейка (rustls + withGlobalTauri: true) | ПРОЙДЕНА (опровергнута точными цитатами Cargo.toml:36-38 и tauri.conf.json:19-21) |
| Цитаты (citecheck) | 7 проверено: 5 LIVE, 2 SKIPPED, 0 DEAD |
| Маркер завершения | WIN-GROK47-REVIEW-DONE (exit=0, warnings=[]) |

## 2. Триаж оркестратора (все 10 ключевых находок перепроверены по диску)

- **Принято и подтверждено в коде:** (1) compensation.rs:211-229 необратимая защёлка tap_before_volume + скачок до 0.999; (2) ironmemo.rs:737-756 finalize без повторного PUT после SessionGone; (3) uploader.rs:388-396 1-секундный таймаут барьера смены аккаунта; (4) ironmemo.rs:215-222 loopback HTTP в release settings.json; (5) per-user DLL sideloading в NSIS (10 DLL в живом тесте); (6) алиасинг ресемплера на 96/192 кГц; (7) release-windows.yml:198,300,468 (7-day exe retention, нет --no-binary-patching, нетестированный sign/artifact-signing-cli, лимиты private repo GitHub); (8) credits.rs:32-47 fail-open; (9) WebView2 онлайн-бутстраппер; (10) Microsoft Learn (2026-08-17): EV больше не даёт мгновенного обхода SmartScreen.
- **Требует живой проверки на проде:** switch_to_parts, check_finished, поведение MinIO+nginx (proxy_request_buffering on) при истечении presigned URL, live JSON парсеров entitlement/action-costs.

## 3. Ключевые выводы и прагматичные/серые альтернативы Grok 4.7 High

- **Оценка готовности:** 5 / 10 (подписанная бета для Виктора) · 3 / 10 (публичный релиз клиентам).
- **Live GET проверки app.ironmemo.com (2026-12-27):** /workspaces/api/v1/ → 401, /auth/api/v1/me/ → 401, /recordings/api/ → 401, /recordings/api/recordings (без слеша) → 401, /recordings/api/recordings/ (со слешом) → 404.
- **Альтернативы (UNASKED):**
  1. Бета для Виктора без GitHub Enterprise и Store: GitHub Pro + tag ruleset на v*, ИЛИ разовая локальная подпись (Artifact Signing / OV) + передача NSIS и SHA256SUMS по разным каналам (или тестовый MSIX + временный сертификат строго для машины Виктора).
  2. Тест с двумя выходами без покупки железа: установить **VB-CABLE** на dev-ПК и закрыть G2 / wp-a G5 сегодня.
  3. Временный серый фикс под серверный -ac 1: клиентское плавное выравнивание уровней L/R до Opus, если Виктор не успевает поменять бэкенд к первым пользователям.
  4. НЕ объединять capture-win и Core Audio (разные эвристики); общими делать только outbox, upload и sign-in.
  5. Слабейшее место ревью: приложение не запускалось, switch_to_parts/check_finished не читались — финальная точка ставится одним реальным прогоном с nginx+MinIO и скачиванием объекта.

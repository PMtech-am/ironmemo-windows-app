# IronMemo Recorder for Windows — Сводный статус проекта и итоги ревью Grok 4.7 High

**Дата актуализации:** 2026-12-27
**Репозиторий:** https://github.com/PMtech-am/ironmemo-windows-app (private, ветка main, базовый HEAD 53f841d)
**Локальный путь:** D:\CLAUDE PROJECT\ironmemo-windows-app
**Стек:** Tauri v2 (2.13.1) + Rust (1.100.1, 100 файлов / 49 721 LOC) + React/Vite/TypeScript (30 файлов / 7 297 LOC) + WASAPI + Opus 64 кбит/с стерео + SQLite outbox
**Издатель (по F4 / ответу 1):** Oxford Construction LLC · identifier: com.ironmemo.recorder · productName: IronMemo Recorder

---

## 1. Краткий вердикт (после независимого ревью Grok 4.7 High)

| Метрика | Значение |
|---|---|
| **Общий статус разработки** | Ядро, UI, локальная сборка NSIS/MSI/тестовый MSIX и 455 unit/integration тестов завершены (root run 11 ALL MET 7/7 на 79bafe6, коммит 53f841d) |
| **Оценка готовности (Grok 4.7 High)** | **5 / 10** как подписанная бета для Виктора · **3 / 10** как публичный релиз для платящих клиентов |
| **Независимое ревью** | Выполнено **2026-12-27** через grokbuild47 (grok-4.7 @ high, xAI-подписка, $0, 33 509 исходящих токенов / 24 641 reasoning, канарейка пройдена, 5 live-цитат, все ключевые выводы перепроверены оркестратором по исходникам). Полный отчёт: [docs/15-grok-4.7-review.md](docs/15-grok-4.7-review.md) |
| **Главные блокеры релиза** | (1) Ни одного боевого входа/загрузки против реального app.ironmemo.com + nginx/MinIO; (2) Джоба подписи (sign) и draft-release ни разу не запускались по тегу v*; (3) Тест с двумя аудиовыходами не пройден (на ПК 1 выход); (4) Сервер сводит стерео в моно -ac 1 без выравнивания каналов и стирает теги IRONMEMO_CUT |

---

## 2. Что ГОТОВО и подтверждено (Done / Verified Ready)

- [x] **OS-agnostic ядро (crates/audio-pipeline)** и нативный захват **crates/capture-win** разделены; контракт заморожен (Freeze SHA 1554696, ревизия 3, check-freeze зелёный).
- [x] **Безопасный транспорт и оболочка** (подтверждено Grok 4.7 High по исходникам): TLS через системный schannel (ureq + native-tls, RootCerts::PlatformVerifier — без rustls, совместим с корпоративными прокси/root CA); редиректы отключены; withGlobalTauri: false; browser confirmation строит URL локально от зашитого base URL, игнорируя scan_url от сервера (signin.rs:206-207).
- [x] **Приватность и нулевой фоновый трафик**: auto-record OFF, autostart OFF, красный индикатор записи, NETWORK ALLOWLIST OK (remote=0, udp=0, samples=289, 150s) после фикса D136.
- [x] **Память и размер (сборка 0ec9b2a, 2026-12-26 08:51)**: Idle Working Set 36.2 MB (окно) / 23.8 MB (трей) / 36.6 MB (после закрытия окна); NSIS 6.62 MiB, MSI 8.77 MiB, test MSIX 7.05 MiB, exe 17.2 MiB.
- [x] **Анонимные маршруты боевого API совпадают** (проверено live GET 2026-12-27): GET /workspaces/api/v1/ (401), GET /auth/api/v1/me/ (401), GET /recordings/api/recordings без слеша (401; со слешом — 404), формат ошибок Stapel (localizable_error).
- [x] **Функциональность раунда ответов основателя (D126–D137)**: вход через браузер и по коду из письма + 2FA + refresh rotation; один PUT → multipart (10 MiB) после обрыва посреди тела; удержание staging-копии FILE_SHARE_READ (D135); компенсация громкости «Весь звук ПК» до +30 dB (на 1 выходе при -17.26 dB ошибка 0.55 dB, ducking 0.00 dB); защита от зависшего диска (D133); owner-only ACL папок (D130); тест речи на 30 языках (7 слов потерь из 8 400, 0 мс связной речи, D83).
- [x] **Автотесты и CI без ключей**: cargo test --workspace --locked 455 passed / 0 failed / 21 ignored; clippy -D warnings чист; 13 CI-гейтов; UI 57/57; живая проверка взломом hack-live-tests.ps1 (HACK-LIVE OK); два зелёных прогона release-windows.yml без секретов (51953031746 и 51957842106).

---

## 3. Статус ревью Grok 4.7 High — подтверждённые находки

| ID | Приоритет | Находка Grok 4.7 High (с локатором) | Верификация | Действие |
|---|---|---|---|---|
| **W-R1** | **CRITICAL** | **Необратимая защёлка компенсации громкости + скачок до 0.999** (compensation.rs:211-229): одиночный пик на +3 дБ выше системной громкости навсегда ставит tap_before_volume = true до конца записи, а на блоке перехода jump_to(limit) клиппит слог до 0.999. | ПОДТВЕРЖДЕНО В КОДЕ | Сделать детекцию устойчивой/обратимой и убрать скачок к 0.999. |
| **W-R2** | **CRITICAL** | **Finalize без повторной отправки файла** (ironmemo.rs:737-756): при SessionGone после PUT клиент создаёт новую сессию и финализирует её без повторного PUT. При nginx proxy_request_buffering on может пометить пустой объект как uploaded. | ПОДТВЕРЖДЕНО В КОДЕ | Проверить на реальном nginx+MinIO со скачиванием итогового объекта. |
| **W-R3** | **HIGH** | **Per-user DLL sideloading в NSIS** (docs/12, docs/13 §5.5): загружено 10 подброшенных DLL из папки exe. NSIS ставит приложение в per-user папку, сохраняя валидную подпись exe. | ПОДТВЕРЖДЕНО | Добавить SetDefaultDllDirectories + /DELAYLOAD до первого NSIS-релиза. |
| **W-R4** | **HIGH** | **Loopback HTTP в release settings.json** (ironmemo.rs:215-222, docs/13 §8): release-сборка принимает любой loopback/localhost из settings.json и шлёт туда токен. | ПОДТВЕРЖДЕНО В КОДЕ | Запретить loopback в release вне IRONMEMO_TEST_MODE=1 + файла-метки. |
| **W-R5** | **HIGH** | **1-секундный барьер смены аккаунта** (uploader.rs:116, 388-396): активный PUT может завершиться под старым аккаунтом; no-abort оставляет призрачные записи (письмо через 6 ч). | ПОДТВЕРЖДЕНО В КОДЕ | Усилить отмену/ожидание при смене аккаунта; решить вопрос 39 по abort. |
| **W-R6** | **HIGH** | **Алиасинг на 96/192 кГц** (STATE.md:263): в ресемплере нет антиалиасинг-фильтра выше 48 кГц. | ПОДТВЕРЖДЕНО | Добавить low-pass перед децимацией >48 кГц или явное предупреждение. |
| **W-R7** | **MEDIUM** | **CI/Signing мины** (release-windows.yml:198, 300, 468): retention exe 7 дней, tauri bundle без --no-binary-patching, artifact-signing-cli --locked не проверялся; на private Free нет environment secrets, required reviewers — только Enterprise. | ПОДТВЕРЖДЕНО | Retention 30d, проверить --no-binary-patching, тестовый прогон v0.1.0-rc, ruleset на v*. |
| **W-R8** | **MEDIUM** | **WebView2 онлайн-бутстраппер** (tauri.conf.json): без offlineInstaller установка падает за строгим корп. прокси. | ПОДТВЕРЖДЕНО | Опубликовать allowlist URL Microsoft для IT или offline-вариант. |
| **W-R9** | **MEDIUM** | **Credits fail-open** (credits.rs:32-47): при ошибке парсера цены возвращает «не мало кредитов» → внезапный 402 при загрузке. | ПОДТВЕРЖДЕНО В КОДЕ | Сверить парсер entitlement/action-costs с живым JSON app.ironmemo.com. |

---

## 4. Что ОСТАЛОСЬ сделать — пошаговый план

1. **Боевой прогон против app.ironmemo.com (Главный блокер)**: вход браузером и по коду из письма (+2FA), проверка парсеров entitlement/action-costs, загрузка <10 MiB и >10 MiB с обрывом сети (multipart) и скачиванием итогового файла, проверка SessionGone при proxy_request_buffering on (W-R2).
2. **Фиксы по итогам Grok 4.7 High**: W-R1 (compensation.rs), W-R3 (SetDefaultDllDirectories для NSIS), W-R4 (запрет loopback в release), W-R6 (low-pass >48 кГц), W-R7 (CI retention 30d + --no-binary-patching + прогон v0.1.0-rc).
3. **Железо и живые звонки**: тест с 2 аудиовыходами (USB/BT наушники или бесплатный **VB-CABLE** — закрывает G2 / wp-a G5), 5 минут живых звонков по docs/manual-test-checklist.md, исключение Kaspersky для cargo.exe (docs/13 §5.1).
4. **Решения основателя, Виктор и юрист**: 3 ответа для выпуска Виктору (G10: репо, логин Виктора, тариф GitHub + ruleset v* + ключи Azure Artifact Signing / OV; SmartScreen потребует репутации, EV больше не ускоряет); вопросы Виктору (главный — выравнивание каналов L/R до серверного -ac 1, IRONMEMO_CUT, гонка uploading, хосты хранилища Q34); решения Q39–Q41 + юрист по не-US рынкам и согласию при email-регистрации.
5. **Пост-бета**: потоковая сборка копии >2 ч (Q31), Microsoft Partner Center + MSIX Store, синхронизация auth/upload/outbox с macOS.

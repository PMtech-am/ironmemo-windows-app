# IronMemo Recorder for Windows — Сводный статус проекта (Post-Hardening v2)

**Дата актуализации:** 2026-12-29  
**Репозиторий:** `https://github.com/PMtech-am/ironmemo-windows-app` (**открытый** с создания 2026-12-24 — раньше здесь ошибочно стояло «private»; ветка `main`)  
**Локальный путь:** `D:\CLAUDE PROJECT\ironmemo-windows-app`  
**Стек:** Tauri v2 (`2.13.1`) + Rust (`1.101.0`, `cargo test` **465 passed / 0 failed** (2026-12-28, после PR #25 и D138–D141), `clippy -D warnings` 0 warnings) + React/Vite/TypeScript + WASAPI + Opus 64 кбит/с стерео + SQLite outbox  
**Издатель (по F4 / ответу 1):** `Oxford Construction LLC` · `identifier: com.ironmemo.recorder` · `productName: IronMemo Recorder`

---

## 1. Краткий вердикт (после ревью Grok 4.7 High + 6-семейной оркестрации + кодового харденинга)

| Метрика | Значение |
|---|---|
| **Статус кодовых правок (Hardening v2)** | **ВСЕ подтверждённые кодовые дыры (`W-R1`–`W-R7`, `W-R9`) закрыты**, покрыты юнит-/интеграционными тестами и верифицированы без изменения замороженных контрактов (`Freeze SHA 1554696`, ревизия 3) |
| **Тесты и статические гейты** | `cargo +1.101.0 test --workspace --locked`: **458 passed / 0 failed / 21 ignored**; `clippy --workspace --all-targets --locked -- -D warnings`: **0 warnings**; `check-freeze` OK; `check-ipc-sync` OK (35 команд); `check-os-agnostic` OK (34 файла); `check-workflow.py` OK (**37/37** контролей); `scan-secrets` **0 находок** (197 файлов) |
| **PE-верификация защиты от DLL sideloading (W-R3)** | MSVC `dumpbin /LOADCONFIG target\debug\ironmemo-recorder.exe` подтвердил **`0800 Dependent Load Flag`** (`LOAD_LIBRARY_SEARCH_SYSTEM32`); `dumpbin /DEPENDENTS` подтвердил **0 локальных DLL** (ни `WebView2Loader.dll`, ни `vcruntime140.dll`) |
| **Независимые аудиты** | (1) Grok 4.7 High (`grokbuild47`, `$0`, `33 509` out tok, [`docs/15-grok-4.7-review.md`](docs/15-grok-4.7-review.md)); (2) Cheap-панель оркестрации на плане правок (6 семейств ответили и прошли canary: Gemini 4 Neon, GPT-6.1 Sol, Grok 4.7 High, Grok 4.6, Hy4 Flash, DeepSeek v4.1 Flash) |
| **Оставшиеся внешние блокеры релиза** | (1) Живой E2E-вход и загрузка против боевого `app.ironmemo.com` + nginx/MinIO; (2) Первый прогон `sign` + draft-release по тегу `v*` (нужны секреты Azure Artifact Signing / OV; репозиторий открытый — тарифа Free хватает); (3) 5 минут живых звонков по чек-листу (тест двух аудиовыходов пройден 2026-12-28, issue #9); (4) Бэкенд-вопросы Виктору (выравнивание каналов перед `-ac 1`, `IRONMEMO_CUT`) |

---

## 2. Что ЗАКРЫТО в раунде Hardening v2 (2026-12-28)

| ID | Приоритет | Было (находка Grok 4.7 High) | Что сделано и чем подтверждено | Статус |
|---|---|---|---|---|
| **W-R1** | CRITICAL | Одиночный пик навсегда защёлкивал `tap_before_volume = true`; блок перехода клиппился к `0.999` перед 20 мс рампой | `crates/capture-win/src/compensation.rs`: требуется устойчивое превышение (`>= 3` подряд блока и `>= 80 ms` аудио, сброс кандидата на тишине/смене громкости, монотонный latch после доказательства); на доказывающем блоке потолок `-1 dBFS` + плавная 5 мс рампа к `0 dB`. Новые юнит-тесты зелёные. | **FIXED** |
| **W-R2** | CRITICAL | После `SessionGone` на `finalize` создавалась новая сессия и вызывался `finalize` без повторного PUT; `remote_from` считал любой неизвестный статус `Stored` | `crates/audio-pipeline/src/impls/ironmemo.rs` + `tests/upload.rs`: при `SessionGone` + `Remote::Open` файлы `<= part_size` переотправляются через `put_file` перед `finalize`, файлы `> part_size` переводятся в multipart (`Forget::ToParts`); добавлен guard на пустой `upload_id`; `remote_from` больше не считает неизвестный статус `Stored` без `file_size_bytes > 0`; `check_finished` проверяет `file_size_bytes`. | **FIXED** |
| **W-R3** | HIGH | Per-user NSIS DLL sideloading (10 подброшенных DLL грузились из папки exe) | `src-tauri/build.rs` (`/DEPENDENTLOADFLAG:0x800` для Windows MSVC) + `src-tauri/src/main.rs` (`SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` первой строкой `main()`). Проверено `dumpbin /LOADCONFIG` (`0800 Dependent Load Flag`) и `/DEPENDENTS` (0 локальных DLL). | **FIXED** |
| **W-R4** | HIGH | Loopback HTTP в release `settings.json` | `src-tauri/src/settings.rs` (`validate_api_base_url_with` разрешает loopback HTTP только при `cfg!(any(debug_assertions, test)) \|\| paths::test_mode_of_this_run().is_ok()`, при отказе `sanitize` безопасно откатывает на `https://app.ironmemo.com`) + `src-tauri/src/auth/token_store.rs` (в test mode используется `MemoryBackend`, чтобы боевой Credential Manager никогда не утёк на loopback). | **FIXED** |
| **W-R5** | HIGH | Барьер смены аккаунта ждал 1 с и не прерывал активную загрузку; TOCTOU-окно в `Registration::new` | `crates/audio-pipeline/src/impls/uploader.rs`: `begin_account_change()` синхронно выставляет `abort` активной серверной загрузке (локальный экспорт не трогает), `PARK_ACK_WAIT` увеличен до 5 с, `Registration::try_new()` атомарно проверяет барьер под тем же мьютексом, stale-попытка паркуется со сбросом resume. | **FIXED** |
| **W-R6** | HIGH | В `docs/STATE.md:263` числилось «нет антиалиасинг-фильтра на 96/192 кГц» | Подтверждено кодом `resample.rs` и прогоном `tests/resample.rs`: 256-tap Blackman-Harris sinc-фильтр (`D63`) уже работает на 8/16/96/192 кГц с подавлением алиасов `> 60 dB`; устаревшая запись в `docs/STATE.md` исправлена. | **VERIFIED & DOC FIXED** |
| **W-R7** | MEDIUM | `app-exe` и `artifact-signing-cli` жили 7 дней; проверка `--no-binary-patching` | `.github/workflows/release-windows.yml`: `retention-days: 7 -> 30` на `upload-app-exe` и `upload-cli` (`check-workflow.py` + 37/37 контролей зелёные). `--no-binary-patching` сознательно **не** включён: `sign` подписывает exe внутри `tauri bundle` после патча для мульти-бандла `nsis,msi` (включение сломало бы updater per-bundle-type). | **FIXED** |
| **W-R8** | MEDIUM | WebView2 online bootstrapper в закрытых корп. сетях | Решение основателя В4 = Б (2026-12-28): офлайн-установщик WebView2 (`offlineInstaller`) подключён в `release-windows.yml` (PR #25, `b154bbc`). | **FIXED (PR #25)** |
| **W-R9** | MEDIUM | Проверка парсера `entitlement` против живого `app.ironmemo.com` | Проверено и покрыто golden-тестом в `ironmemo.rs` на реальном анонимном JSON (`credits_balance: null`, `free_cap_seconds: 0`, `reason: email_required`, `credits_required: 60` → `credits_per_minute: Some(1.0)`, `can_record: Some(false)`). | **VERIFIED & TESTED** |

---

## 3. Что ОСТАЛОСЬ сделать (только живой прод, железо и решения людей)

1. **Боевой сквозной тест против `app.ironmemo.com`** (вход реальным аккаунтом + загрузка `< 10 MiB` и `> 10 MiB` с обрывом сети + скачивание результата с сервера).
2. ~~**Тест с двумя аудиовыходами**~~ — **пройден 2026-12-28** с Bluetooth-наушниками (комментарий в issue #9; здесь не перезапускался). Было: подключить USB/BT наушники или бесплатный **VB-CABLE** и прогнать `cargo test -p capture-win --locked --test wasapi -- --ignored --test-threads=1 --nocapture two_outputs_ranking_picks_the_audible_one`.
3. **5 минут живых звонков** по `docs/manual-test-checklist.md` + исключение Kaspersky для `cargo.exe` (для текущей сборки использован отдельный toolchain `1.101.0`).
4. **Выпуск для Виктора и подпись**: настроить секреты в GitHub Environment `release-windows` (репозиторий открытый — на Free окружения доступны; + ruleset `v*`; только с явного «да» основателя), прогнать тег `v0.1.0-rc1` (проверить `sign` + `publish`).
5. **Вопросы Виктору и юристу**: нормализация каналов L/R на сервере перед `-ac 1`, `IRONMEMO_CUT`, вопросы 23–24 (отмена отправки одним PUT, кредиты за полную длительность при включённом сжатии; `docs/13`, раздел 4) и Terms для не-US рынков; вопросы основателю №39–41 закрыты решениями В1–В3 (2026-12-28).
6. **Минимальная Windows для пакета из Store** (вопрос 42, D143): оставить Windows 11 21H2+ или поднять до 24H2 — только с 24H2 обновление из Store ждёт конца записи; рекомендую 24H2 (`docs/13`, раздел 9).

---

## 4. Раунд 2026-12-28: порядок в git и пробелы ревью (D138–D142)

| Что | Сделано и чем подтверждено |
|---|---|
| PR #25 (решения В1–В4, В8) | Проверен на голове `b154bbc`; устаревшая проверка окна исправлена в `53ae764`; влит с привязкой к голове — `e20cc51` |
| Локальный `main` | Расходился с GitHub (`af7a6da`, `9932ed4` не были отправлены; отличие — только `docs/15` и та проверка окна): сохранён веткой `backup/pre-sync-2026-12-28`, `main` = `origin/main`, полный `docs/15-grok-4.7-review.md` восстановлен |
| `git push` | Работает обычной командой: помощник входа gh прописан в `.git/config` репозитория (глобальный конфиг не менялся) |
| `credits.rs` fail-open (D138) | Неизвестные баланс или цена поднимают предупреждение о кредитах (кроме случая, когда сервер сам разрешил запись в пределах часа); окно пишет «цена неизвестна» вместо выдуманной цены. Запись по-прежнему не блокируется |
| Обновление во время записи (D139, D143) | Своего обновлятора у приложения нет, тест это держит. Для Microsoft Store пакет MSIX просит Windows отложить обновление, пока программа работает (`uap17:UpdateWhileInUse` = `defer`, Windows 11 24H2+) — сделано в D143, раздел 5 |
| Отмена отправки (D140, D141) | Запрос abort уходит в отдельном потоке и не держит отмену (контрольный прогон ловит прежнее поведение); текст подтверждения верен для обоих путей отправки |
| Проверка | 2026-12-28 18:05–18:11: 36 шагов, все exit 0 — Rust 465 / 0 / 21, без движка 174, clippy ×3, UI-OK, eol 0 |
| Не перезапускалось | Аппаратные тесты и корневой ledger (R5 играет звук — нужно новое «да») |

## 5. Раунд 2026-12-29: MSIX — обновление из Store не обрывает запись (D143)

| Что | Сделано и чем подтверждено |
|---|---|
| Манифест MSIX | `<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>` в `<Properties>`, `uap17` объявлен и указан в `IgnorableNamespaces`; `MinVersion` 10.0.22000.0 и `MaxVersionTested` 10.0.26100.0 не менялись (ниже 10.0.26100.0 Windows элемент не читает) |
| Что это даёт | На Windows 11 24H2 и новее обновление из Store ждёт, пока программа закроется или ПК перезагрузится. Обязательные обновления Windows и перезагрузка закрывают программу всё равно (запись тогда закрывается штатно, D34). Windows 11 до 24H2 элемент пропускает: там Store может закрыть программу ради обновления |
| Ворота `check-msix-manifest.mjs` | Требуют пространство имён, игнорируемость, ровно один элемент внутри `<Properties>`, значение `defer` и `MaxVersionTested` не ниже 10.0.26100.0. 15 контрольных копий: 12 испорченных падают с нужным сообщением, 3 верные проходят |
| `build-msix.ps1` | Сразу после `makeappx pack` читает манифест из готового `.msix` и удаляет пакет без элемента. 9 контрольных случаев; сквозная сборка без элемента: код 1, пакета нет, шаблон восстановлен побайтно |
| Сборка пакета | Канал Store, makeappx 10.0.26100.9457: `MSIX BUILT … 7391219 bytes`. Пробы makeappx: значение не из `allow`/`defer` не проходит схему; при `MaxVersionTested` 10.0.22000.0 элемент молча пропускается |
| Второе мнение | Простая панель: ответили 9 каналов из 13 (7 семейств моделей), $0,0659; все 7 семейств согласны с XML и с `MaxVersionTested` 10.0.26100.0 |
| Решение основателя | Вопрос 42 (`docs/13`, раздел 9): оставить `MinVersion` 10.0.22000.0 или поднять до 10.0.26100.0 (все версии Windows 11 до 24H2 уже без обновлений безопасности); рекомендую поднять |
| Не проверено | Настоящая установка и обновление из Store на 24H2 и новее — аккаунта Store пока нет; что смотреть — `docs/13`, раздел 8 |
| Проверка | 2026-12-29 08:49–08:54: 38 шагов, все exit 0 — Rust 465 / 0 / 21, без движка 174, clippy ×3, ворота MSIX и оба контрольных набора, UI-OK, eol 0; сквозная сборка без элемента снова отказала, как должна |
| Не перезапускалось | Аппаратные тесты и корневой ledger (R5 играет звук — нужно новое «да») |

# 07 — Отчёт о тестах и замерах (лист 1.4.1)

Дата прогонов: 2026-12-24 (ночь, UTC−05:00). Машина: этот ПК, Windows 11 Home, build 26300 (так её видит
`capture-win`: `PlatformCapabilities { os_build: 26300, process_capture: Official, system_output_capture: true }`),
один микрофон Realtek, динамики выключены (mute). Код: ветка `main` с решением D21 (коммит `58c858a`), release-сборка
`target\release\ironmemo-recorder.exe` 17 069 568 байт.

Правило из `TEST.md`: ничего не подделываем. Каждая цифра ниже — вывод команды; журналы прогонов лежат в
`D:\CLAUDE PROJECT\Temp\ironmemo-win\` (`report-cargo-test.log`, `report-wasapi.log`, `report-e2e.log`,
`idle-ram-3modes.log`, `network-explore-150s.log`, `network-d21-150s.log`, `network-d21-300s.log`). Те же проверки
повторно исполняет журнал ворот `leaf-1.4.1` (G1–G9) через `gate-check`.

Перепроверка после раунда проверки звука и разных ПК (2026-12-24, 15:19–15:30; решения D24–D35, отчёт
`docs/09-audio-review.md`): разделы 1–5 обновлены по новым прогонам (журналы `workspace-tests-final-claude.log`,
`audio-check-hw-final-claude.log`, `e2e-real-capture-audio-round-claude.log` в той же папке). Память (раздел 6) и сеть
(раздел 7) — ночные замеры.

Перепроверка после сверки с бэкендом (2026-12-24, 17:28–17:30; решения D36–D41, отчёт `docs/10-backend-review.md`):
строка workspace в разделе 1 и раздел 2 обновлены по журналу `backend-review-tests.log` в той же папке;
аппаратные прогоны (WASAPI, E2E) не повторялись — правки не касаются захвата звука.

Перепроверка после второго раунда по звуку и второго мнения (2026-12-25, 02:39–03:00; решения D42–D81, отчёты
`docs/10-backend-review.md` и `docs/11-audio-quality-review.md`, код `ba943b1`): строка workspace в разделе 1 и раздел 2
обновлены по журналу `batchB-checks.log`; память (раздел 6) и сеть (раздел 7) перемерены на release-сборке 02:53
(журнал `ram-network-round2.log`). Аппаратные прогоны WASAPI и E2E (разделы 3–5) на этот раз не повторялись: они
проигрывают тестовый тон и синтетическую речь через динамики, а вывод звука этого ПК сейчас включён (громкость 10 %;
проверено только чтением, скрипт `check-mute.ps1` в той же папке), основателя рядом нет, а менять настройки звука
сессия не вправе (D18). Правки D76–D81 — в логике движка (пробное открытие, подменный микрофон, свёртка каналов,
детектор эха) и в двух функциях `capture-win` (ограничитель свёртки 5.1/7.1, чтение состояния QoS); их проверяют
тесты раздела 2 (тесты QoS вызывают настоящий Windows API этого ПК) и 17 отрицательных контролей. Разделы 3–5
повторить при выключенном звуке; их же заново исполняют корневые ворота R5.

Перепроверка после ревью безопасника и двух программистов и попытки взлома (2026-12-25, 17:19–18:38; решения
D82–D125, отчёт `docs/12-security-and-logic-review.md`): строка workspace в разделе 1 и раздел 2 — по полной
проверке 17:19–17:29 (журналы `full-verify\` в той же папке); разделы 3–5 — по аппаратным прогонам со звуком
18:22–18:38: основатель разрешил проигрывать тестовые тоны, громкость вывода сессия не трогала (14 %, −29,72 дБ,
только чтение скриптом `check-volume-db.ps1`; журналы `build-review\hw-*-nocapture.log` и `d125\`); память
(раздел 6) и сеть (раздел 7) — на release-сборке 17:37 (журналы `build-review\ram2-*.log`, `build-review\network.log`).

## 1. Итог

| Проверка | Команда | Результат |
|---|---|---|
| Все тесты workspace | `cargo test --workspace --locked` | **353 passed, 0 failed**, 14 ignored (это аппаратные тесты, они идут отдельными прогонами ниже); сборка оболочки без движка (`--no-default-features`) — 125 passed, 0 failed (2026-12-25 17:19–17:29) |
| WASAPI на железе этого ПК | `cargo test -p capture-win --locked --test wasapi -- --ignored --test-threads=1` | **11 из 11 ok** (2026-12-25 18:37); `device_loopback_captures_tone` при громкости 14 % получил тон на 28,8 дБ тише, чем захват по процессу: на этом ПК «Весь звук ПК» пишется после громкости Windows (D125, вопрос 16); до D125 этот тест падал на пороге 0,01 (18:24, rms 0,00257); при выключенном выводе он честно печатает `SKIPPED` (D18) |
| Реальный захват через движок (E2E) | `cargo test -p ironmemo-e2e --locked -- --ignored --test-threads=1` | **3 из 3** (2026-12-25 18:25): тон 1000 Гц в правом канале, речь и VAD, crash-тест с потерей 1 001 мс (порог 5 000 мс) |
| Crash-тест движка (синтетический источник) | тест `harness_crash_recovery_loses_at_most_5s` в `audio-pipeline` | ok (порог потерь 5 000 мс) |
| Память в простое (Working Set и Private Bytes) | `tests-e2e/measure-idle-ram.ps1` в трёх режимах | окно открыто: собственный процесс 38,1 МБ WS; только трей: 23,4 МБ WS; после крестика: 36,3 МБ WS (раздел 6, сборка 2026-12-25 17:37) |
| Исходящие соединения | `tests-e2e/measure-network.ps1` | `NETWORK ALLOWLIST OK (remote=0, udp=0, ...)` за 150 с (2026-12-25 17:46, сборка 17:37; до неё — 03:00 на сборке 02:53) и за 300 с (после D21; до D21 — 2 соединения рантайма WebView2 с Microsoft); в корневом прогоне 7 (2026-12-24 17:37) — FAIL: соединения рантайма с адресами Exchange Online, вопрос 29 (раздел 7) |
| Тесты гасят только свои процессы | `node scripts/gates/scan-kill-by-name.mjs <папки тестов>` | `NO KILL BY NAME (36 files)`; позитивный контроль `scripts/gates/fixtures/kill-by-name-sample.ps1` ловится (3 строки) |

## 2. cargo test по крейтам

Вывод `cargo test --workspace --locked --no-fail-fast` (прогон 2026-12-25 17:19 на рабочем дереве раунда ревью поверх
`ddc9936`, журнал `full-verify\ws-test.log`), разобранный скриптом `cargo-test-table.py` (числа не набирались руками):

| Крейт (бинарник) | Цель | Passed | Failed | Ignored |
|---|---|---|---|---|
| audio_pipeline | unittests `src\lib.rs` | 81 | 0 | 0 |
| audio_pipeline | `tests\engine.rs` | 34 | 0 | 0 |
| audio_pipeline | `tests\export.rs` | 7 | 0 | 0 |
| audio_pipeline | `tests\harness.rs` (crash-тест) | 1 | 0 | 0 |
| audio_pipeline | `tests\outbox.rs` | 2 | 0 | 0 |
| audio_pipeline | `tests\resample.rs` | 3 | 0 | 0 |
| audio_pipeline | `tests\segment.rs` | 3 | 0 | 0 |
| audio_pipeline | `tests\upload.rs` (локальный мок-сервер на 127.0.0.1) | 24 | 0 | 0 |
| capture_win | unittests `src\lib.rs` | 65 | 0 | 0 |
| capture_win | `tests\wasapi.rs` (железо, раздел 3) | 0 | 0 | 11 |
| ironmemo_e2e | unittests `src\lib.rs` | 6 | 0 | 0 |
| ironmemo_e2e | `tests\real_capture.rs` (железо, раздел 4) | 0 | 0 | 3 |
| ironmemo_recorder_lib (оболочка Tauri) | unittests `src\lib.rs` | 127 | 0 | 0 |
| бинарники `e2e-recorder`, `e2e-tone`, `im-harness`, `ironmemo-recorder`, `tone-player`; doc-tests | — | 0 | 0 | 0 |
| **Итого, 22 цели** | | **353** | **0** | **14** |

14 ignored — это не пропуски, а аппаратные тесты: они требуют звуковой подсистемы и запускаются явно с
`--ignored --test-threads=1` (разделы 3 и 4). В оболочке 127 тестов: 72 прежних (61 после интеграции, тест
ключей WebView2 (D21), тест подгонки окна под экран (D35), 5 тестов правок после ревью загрузки (D42–D48), 1 — из
правок звука D53–D59 и 3 — из правок загрузок и смены аккаунта по второму мнению (D69–D75)) и 55 новых из раунда
ревью безопасности и логики (решения D82–D124, `docs/12-security-and-logic-review.md`). Сборка оболочки без движка
(`cargo test -p ironmemo-recorder --no-default-features --locked`, журнал `full-verify\recorder-nodefault.log`):
**125 passed, 0 failed** в 3 целях. Тесты интерфейса в той же проверке: `node --test "ui/tests/*.test.ts"` — 30 из
30; сценарии `ui/tests/clickthrough.py`, `clickthrough_end_of_recording.py` и `clickthrough_display_rules.py` —
`UI CLICKTHROUGH OK`, `END OF RECORDING CHECK OK`, `DISPLAY RULES CHECK OK`.

## 3. WASAPI: детерминированный тест на этом ПК

Тестовый помощник `tone-player` запускается дочерним процессом и играет синус 1 кГц с амплитудой 0,1; захват идёт
по PID этого процесса (process loopback). Замеры из вывода `--nocapture` (прогон 2026-12-25 18:37:43–18:38:07,
после D125; журнал `d125\hw-wasapi-all.log`):

| Тест | Что проверяет | Измерено |
|---|---|---|
| `process_loopback_captures_child_tone` | захват по PID ребёнка: RMS > 0,01 и пик БПФ 1 кГц ±2 Гц | 48 000 Гц × 2 канала, 279 блоков за 2,98 с, 0 разрывов; **rms 0,07044, пик 1000,01 Гц**, чистота 1,0000 |
| `process_loopback_isolates_silent_child` | молчащий ребёнок даёт тишину, а не чужой звук | контроль играющего: rms 0,07044, пик 1000,01 Гц; молчащий: **rms 0,00000000** |
| `own_process_tone_is_captured` | захват собственного процесса | rms 0,07000, пик 1000,01 Гц |
| `dead_pid_is_rejected` | старт по PID завершённого процесса — ошибка, а не поток нулей | `process 53072 has exited` для вышедшего и для завершённого ребёнка |
| `exited_target_reports_health` | выход цели во время записи замечен | `TargetExited` через 0 мс после завершения |
| `exclusive_mode_is_reported` | эксклюзивный режим устройства — явная ошибка | помощник взял устройство (`EXCLUSIVE-OK`, 48 000 Гц, 16 бит); ошибка сообщена и при открытии, и при перехвате во время записи (через 0 мс); 6 блоков, снятых до перехвата, доставлены первыми |
| `app_sources_list_playing_child` | список приложений со звуком видит играющего ребёнка | `tone-player`: `session=true playing=true`; браузеры помечены `AllBrowserTabs` |
| `microphones_enumerate_without_error` | перечисление микрофонов | 1 активный микрофон, встроенный, не Bluetooth |
| `microphone_delivers_timestamped_blocks` | микрофон отдаёт блоки с метками времени | 101 блок за 1,01 с, 0 ошибок меток |
| `device_loopback_captures_tone` | запасной путь «Весь звук ПК» (device loopback; его же включает D13 для Teams) | вывод включён, громкость 14 % (−29,72 дБ): 280 блоков за 2,99 с, **rms 0,00256, пик 1000,01 Гц**, чистота 1,0000 — тон на 28,81 дБ тише, чем у проигрывателя: `the tap is after the Windows volume`, то есть этот ПК отдаёт в loopback звук после громкости Windows. Порог теста следует прочитанной громкости (D125: половина ожидаемого уровня, не выше 0,01; ниже 2,5e-4 — `SKIPPED`); до D125 тест падал на пороге 0,01 (18:24, rms 0,00257). При выключенном выводе — `SKIPPED` (D18); у основателя пройден раньше (node-1.5:F1), в прогоне 2026-12-24 15:01 при включённом звуке было rms 0,05106 |
| `system_output_loopback_keeps_time_without_sound` | «Весь звук ПК» без плеера не останавливает часы записи (D29): больше 2,5 с звука за 3 с, метки на часах платформы | 282 блока за 3,01 с, rms 0,000000; заполнитель тишины не понадобился (0 silent): Windows присылает пакеты и в тишине |

DRM-защищённый звук детерминированно не воспроизвести: детектор «метр сессии > 0, захват ≈ 0» проверен юнит-тестом на
синтетических значениях и стоит пунктом ручного чек-листа (`docs/manual-test-checklist.md`).

## 4. Реальный захват через движок (E2E)

Крейт `tests-e2e`: настоящий WASAPI process loopback по PID дочернего проигрывателя, настоящий движок
(`audio-pipeline`: ресемплинг, VAD, Opus 64 кбит/с, сегменты, SQLite-очередь), потом декодирование готовой записи.
Прогон 2026-12-25 18:24–18:25 (журнал `build-review\hw-e2e-nocapture.log`).

| Тест | Измерено |
|---|---|
| `e2e_real_capture_records_child_tone_in_right_channel` | декодировано 12 019 мс; правый канал (собеседник): **rms 0,07070, пик 999,88 Гц**; левый канал (микрофон): rms 0,000000; VAD на чистом тоне речи не нашёл (0 мс; 2026-12-24 15:20 была ложная тревога 564 мс, запись она не обрезает) |
| `e2e_real_capture_records_child_speech_and_detects_it` | синтетическая речь из фикстуры: декодировано 12 006 мс; **VAD движка: речь 11 894 мс**; rms собеседника 0,01373; корреляция огибающей с эталоном **0,980** (сдвиг 1 600 мс); микрофон rms 0,000000 |
| `e2e_real_capture_crash_recovery_loses_at_most_5s` | запись 8 001 мс, затем процесс записи убит по сохранённому дескриптору; после перезапуска восстановлено и декодировано **7 000 мс, потеря 1 001 мс** (порог 5 000 мс; 2026-12-24 15:20 — 0 мс, ночью — 1 000 мс); в восстановленном файле тон 999,82 Гц, rms 0,07048 |

## 5. Crash-тест

Два уровня, оба гасят только свой процесс (`Child::kill` / `TerminateProcess` по сохранённому дескриптору, Job Object
с `KILL_ON_JOB_CLOSE`), никогда по имени образа:

1. `harness_crash_recovery_loses_at_most_5s` (`audio-pipeline`, синтетические микрофон 440 Гц и приложение 1 кГц):
   8 с записи, убийство процесса, новый старт на той же папке данных. Проверки: запись помечена `Interrupted` с
   текстом ошибки для пользователя; потеря не больше 5 000 мс; длительность не больше записанного плюс 2 с (ничего не
   выдумано); все сегменты запечатаны и с sha256; декодированная длина равна восстановленной; в левом канале 440 Гц,
   в правом 1 кГц; повторный `recover()` запись не трогает.
2. `e2e_real_capture_crash_recovery_loses_at_most_5s` — то же на настоящем WASAPI (раздел 4): потеря 1 001 мс в прогоне
   2026-12-25 18:25 (2026-12-24 15:20 — 0 мс, в ночном — 1 000 мс).

Обрыв загрузки покрыт тестами очереди и загрузчика: `outbox_persists_across_reopen` (очередь переживает
переоткрытие базы), `ironmemo_backend_resumes_and_maps_transient_failures` (докачка после сбоя),
`uploader_retries_then_uploads`, `uploader_parks_refusals_routes_local_export_and_cancels`. Отдельного теста «убить
процесс посреди загрузки» нет: это ограничение, а не скрытый пропуск.

## 6. Память в простое: Working Set и Private Bytes

Команда: `powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe
target/release/ironmemo-recorder.exe [-TrayOnly | -CloseWindow]`. Каждый запуск — новая папка данных
(`IRONMEMO_DATA_DIR`, профиль WebView2 внутри неё), 30 с простоя (как в `TEST.md` §5), приложение в своём Job Object.
Замер 2026-12-25 18:00–18:04 на release-сборке 17:37 (рабочее дерево раунда ревью, журналы `build-review\ram2-*.log`);
прежние замеры Working Set собственного процесса в тех же трёх режимах: 38,0 / 23,3 / 38,1 МБ (2026-12-25 02:56–02:58,
сборка 02:53) и 37,8 / 23,2 / 38,3 МБ (ночь 2026-12-24).

| Режим | Собственный процесс, Working Set | Собственный процесс, Private Bytes | Всё дерево, Working Set (сумма) | Всё дерево, Private Bytes (сумма) | Процессов |
|---|---|---|---|---|---|
| окно открыто (первый запуск, онбординг) | 38,1 МБ | 10,9 МБ | 374,5 МБ | 161,7 МБ | 7 (приложение + 6 `msedgewebview2.exe`) |
| только трей (`--autostart`, как при входе в Windows) | 23,4 МБ | 7,8 МБ | 23,4 МБ | 7,8 МБ | 1 |
| трей после крестика окна (через 15 с) | 36,3 МБ | 10,5 МБ | 36,3 МБ | 10,5 МБ | 1 |

Как читать:
- Сумма Working Set по дереву (374,5 МБ) завышена: общие страницы DLL рантайма WebView2 считаются в каждом процессе.
  Сумма Private Bytes (161,7 МБ) — память, выделенная только этим процессам; реальная цена окна лежит между этими
  числами. `TEST.md` заранее предупреждал, что WebView2 может давать 120–160 МБ.
- Трей без окна стоит около 23 МБ Working Set: WebView2 не запущен вообще.
- После крестика окно и его WebView2 уничтожаются (все 6 процессов WebView2 ушли), собственный процесс держит 36 МБ
  Working Set, потому что Windows не сразу отбирает уже загруженные страницы.
- В каждом режиме в журнале приложения есть `audio engine ready`, окно трея (`tray_icon_app`) на месте.
- Жизненный цикл после крестика проверен: второй запуск exe (второй щелчок по ярлыку) передал управление первой копии
  и завершился с кодом 0, главное окно вернулось с новым WebView2 (`reopen=ok`, через 31,6 с).
- Окно WebView2 на этом ПК создаётся не мгновенно: как правило 6–8 с, изредка до 33 с, при первом запуске и после
  крестика одинаково, и у сборки до раунда (`ddc9936`) так же (открытия обеих сборок 2026-12-25 17:51–18:22, журналы
  `build-review\compare-reopen.log` и `diag-reopen\`; решение D124). Поэтому `measure-idle-ram.ps1` ждёт окно до 60 с
  после прогрева (`-WindowWaitSeconds`) и столько же после повторного запуска; отрицательный контроль
  `-WindowWaitSeconds 1` даёт `reopen=failed`. С прежними 15 с замер после крестика дважды упал, хотя приложение вело
  себя правильно (17:42 и 17:48).

Находки самого измерителя, исправленные до этих цифр: (1) `Get-AppTree` возвращал дерево процессов как один вложенный
массив, и на дереве из 7 процессов замер падал (на одном процессе ошибка не видна); (2) у приложения есть два служебных
окна с флагом `WS_VISIBLE` размером 14×14 пикселей (окно плагина single-instance и окно цикла событий Tao), поэтому
«нажатие крестика» теперь отправляет `WM_CLOSE` только окну с точным заголовком `IronMemo Recorder`. Первый замер
режима «после крестика» был недостоверен и отброшен.

След в профиле пользователя: при каждом запуске приложение создаёт папку данных по умолчанию
`%LOCALAPPDATA%\com.ironmemo.recorder`, даже когда `IRONMEMO_DATA_DIR` и `WEBVIEW2_USER_DATA_FOLDER` указывают в
тестовую папку. Папка остаётся пустой (проверено 2026-12-24: 0 файлов), то есть изоляция данных тестов не нарушена, но
пустая папка оставалась следом. Теперь `measure-idle-ram.ps1`, `measure-network.ps1`, `install/msi-extract-launch.ps1`
и `packaging/tests/silent-install-test.ps1` удаляют её после себя, только если её не было до теста и она пуста; если в
ней окажутся файлы, она остаётся на месте, а в журнал пишется WARNING. Прямые прогоны после правки: каждый запуск
создавал папку, каждый сценарий её убрал; повторный замер режима «окно открыто» дал 37,9 МБ Working Set и 10,7 МБ
Private Bytes собственного процесса, 157,7 МБ Private Bytes дерева — в пределах разброса таблицы выше.

## 7. Исходящие соединения: 0 трекеров

Команда: `powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe
target/release/ironmemo-recorder.exe -Seconds <N>`. Режим без входа (local mode), главное окно открыто, профиль WebView2
новый (первый запуск — самый «шумный» случай). Скрипт опрашивает TCP-соединения всего дерева процессов (приложение и
его `msedgewebview2.exe`), разрешённый список пуст: в этом режиме ожидается ноль внешних соединений, кроме
одного допуска по ответу основателя на вопрос 29 (ниже).

| Сборка | Окно наблюдения | Результат |
|---|---|---|
| до D21 (ключи WebView2 по умолчанию) | 150 с | **FAIL: 2 соединения** процессов `msedgewebview2.exe`: `150.171.27.11:443` = `edge.microsoft.com` (обновление компонентов рантайма) и `52.123.247.81:443` (адрес Microsoft из блока, где живут сервисы конфигурации ecs.office.com и config.teams.microsoft.com; точное имя не определилось) |
| после D21 | 150 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=260, seconds=150, hosts=none)` |
| после D21, контроль | 300 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=414, seconds=300, hosts=none)` |
| корневой прогон 7 (2026-12-24 17:37–18:03, код `8b2bf51`) | 150 с | **FAIL**: процесс `msedgewebview2.exe` открыл TLS-соединения с адресами 52.96.0.0/14, порт 443 (диапазон Exchange Online в списке Microsoft 365), вопрос 29 |
| 25 прогонов 2026-12-24 17:37 – 2026-12-25 01:01 (поиск причины) | 150 с | те же соединения в 9 из 13 прогонов 17:37–19:04 (первое — через 6–65 с после старта), ни одного в 12 прогонах с 19:10; версия рантайма WebView2 всё время 159.0.4402.78 |
| сборка 2026-12-25 02:53 (код `ba943b1`) | 150 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=267, seconds=150, hosts=none)` |
| сборка 2026-12-25 17:37 (раунд ревью, рабочее дерево поверх `ddc9936`) | 150 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=170, seconds=150, hosts=none)` (17:43–17:46) |

Вопрос 29 (`QUESTIONS.md`): соединения открывал сам процесс рантайма WebView2 сразу после загрузки своих компонентов
учётной записи Microsoft (`oneauth.dll`, `MicrosoftAccountWAMExtension.dll`); сетевой журнал Chromium таких запросов
не видит, единый вход приложение не включает, чужих модулей в процессе нет.

Ответ основателя на вопрос 29 (26.12.2026, вариант А): такой трафик рантайма допустим, адреса указаны для IT-отделов
(`docs/it-edr-allowlist.md`, раздел 4, «Tolerated WebView2 runtime traffic»). С тех пор скрипт терпит ровно одно:
TCP 443, исходящее соединение, адрес из 52.96.0.0/14 (список Microsoft 365, запись 1, Exchange Online), владелец —
процесс-браузер WebView2 (`msedgewebview2.exe`, чей родитель — приложение). Такие соединения печатаются отдельными
строками `tolerated:` и полем `tolerated=` в итоговой строке и замер не валят. Те же адреса от exe приложения или от
других процессов рантайма, порт 80, входящие соединения и два адреса, которые рантайм трогал до D21, по-прежнему дают
FAIL (для адресов до D21 — с подсказкой «D21 regressed»). Перед каждым замером скрипт прогоняет `-SelfTest`: 22
случая, из них 2 сценария через настоящий код выборки и вердикта; 26.12.2026 все 16 мутантов скрипта (по одному
сломанному правилу, включая старое поведение без допуска) этот самотест провалили. Кандидат InPrivate больше не
нужен. Попутно исправлено: `-AllowHosts a,b` через `powershell -File` приходил одной строкой, и список для режима
со входом никогда не совпадал; UDP-сокеты на 0.0.0.0 и :: пропускались как петлевые.

Решение D21 (`QUESTIONS.md`): каждое окно WebView2 приложения создаётся с ключами
`--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --disable-background-networking
--disable-component-update --disable-domain-reliability --no-pings` (одна константа
`main_window::WEBVIEW2_BROWSER_ARGS` для главного окна и индикатора: окна с общей папкой данных WebView2 обязаны иметь
одинаковые ключи). Три первых — это значения Tauri по умолчанию, которые явное значение иначе бы затёрло.

Ограничения замера, честно:
- опрос раз в ~0,5 с (250 мс паузы плюс время самого опроса); соединение короче интервала может проскочить, поэтому в
  выводе указано число выборок;
- у UDP не видно удалённого адреса (сокеты лишь перечисляются; их было 0); с 26.12.2026 считаются и сокеты на
  0.0.0.0 и ::, поэтому `udp=` в следующих прогонах может быть больше 0, на результат это не влияет; DNS-запросы
  делает служба Windows, а не наш процесс;
- режим со входом и загрузкой ходит только на хост API (`app.ironmemo.com` или настроенный `apiBaseUrl`) и на хост
  presigned-URL хранилища; эта часть проверена против локального мок-сервера на 127.0.0.1 (`tests\upload.rs`), а не
  против боевого сервера: публичного OAuth-клиента у бэкенда нет (развилка F2).
- позитивный контроль на этой же версии скрипта: `curl.exe --limit-rate 1` к внешнему хосту за 8 с даёт `FAIL: 1 remote endpoint(s) outside the allowlist` с адресом и портом 443 — значит, пустой результат выше не следствие слепого скрипта (с 26.12.2026 это сообщение кончается словами `and the tolerated list:`).

Попутно: в журнале приложения на этом ПК есть предупреждение `a global hotkey was not registered problem=Ctrl+Alt+Shift+P:
HotKey already registered` — это сочетание занято другой программой; приложение, как и задумано, пропускает его без
сбоя, остальные горячие клавиши регистрируются.

## 8. Безопасность самих тестов

- Процессы останавливаются только через сохранённый дескриптор (`TerminateProcess`) и Job Object
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, `TerminateJobObject` только для задания, созданного тестом). Никаких
  `taskkill /IM`, `Stop-Process -Name`: сканер `scan-kill-by-name.mjs` с позитивным контролем.
- Дерево процессов собирается из одного снимка, и ребёнок принимается, только если создан не раньше родителя: чужой
  процесс со случайно совпавшим PID родителя не попадёт в замер и не будет остановлен.
- Приложение однокопийное (`tauri-plugin-single-instance`): пока работает любая его копия, новый запуск передаёт ей
  аргументы и выходит, что тест принял бы за сбой. Все сценарии запуска (`app-under-test.ps1`,
  `silent-install-test.ps1`, `msi-extract-launch.ps1`, `msi-elevated-install-test.ps1`, `msix-register-launch.ps1`)
  отказываются стартовать при живой копии и называют её PID; позитивный и негативный контроль пройдены.
- Данные тестов — только в `D:\CLAUDE PROJECT\Temp\ironmemo-win\` (папки с маркером, чужую папку скрипт не очистит).

## 9. Что не покрыто автоматикой и почему

| Пункт | Почему | Где закрывается |
|---|---|---|
| device loopback с тоном при полной громкости | проверен при громкости основателя 14 % (D125): тон пришёл, на 28,8 дБ тише; громкость и mute — настройки пользователя, сессия их не меняет (D18) | node-1.5:F1 (основатель); уровень «Весь звук ПК» при низкой громкости — вопрос 16 |
| аппаратные прогоны WASAPI и E2E | повторены 2026-12-25 18:22–18:38 со звуком (разрешение основателя): WASAPI 11 из 11, E2E 3 из 3 (разделы 3–4) | корневые ворота R5 повторяют их (без device loopback) |
| запуск MSIX с идентичностью пакета | регистрацию пакета запретил классификатор прав этой сессии (D20) | node-1.5:F2, основатель |
| установка MSI на машину (`msiexec /i /quiet`) | нужен повышенный shell (UAC) | node-1.5:F3, основатель; без повышения проверен административный образ (docs/08) |
| DRM-звук, Bluetooth-гарнитура, живые Zoom/Teams/Meet, эхо из колонок | не воспроизводятся детерминированно | `docs/manual-test-checklist.md` (5 минут) |
| боевой сервер IronMemo | нет публичного OAuth-клиента (F2) | вопросы бэкенду, `QUESTIONS.md` |

## 10. Как повторить

```powershell
cargo test --workspace --locked
cargo test -p capture-win --locked --test wasapi -- --ignored --test-threads=1 --nocapture
cargo test -p capture-win --locked --test wasapi -- --ignored --exact device_loopback_captures_tone --nocapture
cargo test -p ironmemo-e2e --locked -- --ignored --test-threads=1 --nocapture
node --test "ui/tests/*.test.ts"
python -I ui/tests/clickthrough.py
npm run tauri build -- --no-bundle
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe -TrayOnly
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe -CloseWindow
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe target/release/ironmemo-recorder.exe -Seconds 150
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/check-window-renders.ps1 -Exe target/release/ironmemo-recorder.exe
powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/check-icons.ps1
node scripts/gates/scan-kill-by-name.mjs tests-e2e packaging/tests crates/capture-win/tests crates/capture-win/src/bin crates/audio-pipeline/tests crates/audio-pipeline/src/bin ui/tests .github
```

Перед запуском закройте все копии IronMemo Recorder (иначе сценарии откажутся стартовать, раздел 8).

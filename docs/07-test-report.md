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

## 1. Итог

| Проверка | Команда | Результат |
|---|---|---|
| Все тесты workspace | `cargo test --workspace --locked` | **266 passed, 0 failed**, 14 ignored (это аппаратные тесты, они идут отдельными прогонами ниже); сборка оболочки без движка (`--no-default-features`) — 73 passed, 0 failed (2026-12-25 02:39–02:41) |
| WASAPI на железе этого ПК | `cargo test -p capture-win --locked --test wasapi -- --ignored --test-threads=1` | **11 из 11 ok** (15:24); `device_loopback_captures_tone` при выключенном выводе честно печатает `SKIPPED` (D18); со включённым звуком он прошёл у основателя (node-1.5:F1) и в прогоне 15:01: rms 0,05106, пик 1000,01 Гц; после D76–D81 не повторялся (звук не выключен, см. выше) |
| Реальный захват через движок (E2E) | `cargo test -p ironmemo-e2e --locked -- --ignored --test-threads=1` | **3 из 3** (15:20): тон 1000 Гц в правом канале, речь и VAD, crash-тест с потерей 0 мс (ночью — 1 000 мс); после D76–D81 не повторялся (звук не выключен) |
| Crash-тест движка (синтетический источник) | тест `harness_crash_recovery_loses_at_most_5s` в `audio-pipeline` | ok (порог потерь 5 000 мс) |
| Память в простое (Working Set и Private Bytes) | `tests-e2e/measure-idle-ram.ps1` в трёх режимах | окно открыто: собственный процесс 38,0 МБ WS; только трей: 23,3 МБ WS; после крестика: 38,1 МБ WS (раздел 6, сборка 2026-12-25 02:53) |
| Исходящие соединения | `tests-e2e/measure-network.ps1` | `NETWORK ALLOWLIST OK (remote=0, udp=0, ...)` за 150 с (2026-12-25 03:00, сборка 02:53) и за 300 с (после D21; до D21 — 2 соединения рантайма WebView2 с Microsoft); в корневом прогоне 7 (2026-12-24 17:37) — FAIL: соединения рантайма с адресами Exchange Online, вопрос 29 (раздел 7) |
| Тесты гасят только свои процессы | `node scripts/gates/scan-kill-by-name.mjs <папки тестов>` | `NO KILL BY NAME (27 files)`; позитивный контроль `scripts/gates/fixtures/kill-by-name-sample.ps1` ловится (3 строки) |

## 2. cargo test по крейтам

Вывод `cargo test --workspace --locked --no-fail-fast` (прогон 2026-12-25 02:39 на дереве коммита `ba943b1`, журнал
`batchB-checks.log`), разобранный скриптом `cargo-test-table.py` (числа не набирались руками):

| Крейт (бинарник) | Цель | Passed | Failed | Ignored |
|---|---|---|---|---|
| audio_pipeline | unittests `src\lib.rs` | 67 | 0 | 0 |
| audio_pipeline | `tests\engine.rs` | 28 | 0 | 0 |
| audio_pipeline | `tests\export.rs` | 4 | 0 | 0 |
| audio_pipeline | `tests\harness.rs` (crash-тест) | 1 | 0 | 0 |
| audio_pipeline | `tests\outbox.rs` | 2 | 0 | 0 |
| audio_pipeline | `tests\resample.rs` | 3 | 0 | 0 |
| audio_pipeline | `tests\segment.rs` | 2 | 0 | 0 |
| audio_pipeline | `tests\upload.rs` (локальный мок-сервер на 127.0.0.1) | 16 | 0 | 0 |
| capture_win | unittests `src\lib.rs` | 65 | 0 | 0 |
| capture_win | `tests\wasapi.rs` (железо, раздел 3) | 0 | 0 | 11 |
| ironmemo_e2e | unittests `src\lib.rs` | 6 | 0 | 0 |
| ironmemo_e2e | `tests\real_capture.rs` (железо, раздел 4) | 0 | 0 | 3 |
| ironmemo_recorder_lib (оболочка Tauri) | unittests `src\lib.rs` | 72 | 0 | 0 |
| бинарники `e2e-recorder`, `e2e-tone`, `im-harness`, `ironmemo-recorder`, `tone-player`; doc-tests | — | 0 | 0 | 0 |
| **Итого, 22 цели** | | **266** | **0** | **14** |

14 ignored — это не пропуски, а аппаратные тесты: они требуют звуковой подсистемы и запускаются явно с
`--ignored --test-threads=1` (разделы 3 и 4). В оболочке 72 теста: 61 после интеграции, тест ключей WebView2 (D21),
тест подгонки окна под экран (D35), 5 тестов правок после ревью загрузки (D42–D48), 1 — из правок звука D53–D59 и 3 —
из правок загрузок и смены аккаунта по второму мнению (D69–D75). Сборка оболочки без движка
(`cargo test -p ironmemo-recorder --no-default-features --locked`, тот же журнал, 02:41): **73 passed, 0 failed**
в 3 целях.

## 3. WASAPI: детерминированный тест на этом ПК

Тестовый помощник `tone-player` запускается дочерним процессом и играет синус 1 кГц с амплитудой 0,1; захват идёт
по PID этого процесса (process loopback). Замеры из вывода `--nocapture` (прогон 2026-12-24 15:24):

| Тест | Что проверяет | Измерено |
|---|---|---|
| `process_loopback_captures_child_tone` | захват по PID ребёнка: RMS > 0,01 и пик БПФ 1 кГц ±2 Гц | 48 000 Гц × 2 канала, 281 блок за 3,00 с, 0 разрывов; **rms 0,07024, пик 1000,01 Гц**, чистота 1,0000 |
| `process_loopback_isolates_silent_child` | молчащий ребёнок даёт тишину, а не чужой звук | контроль играющего: rms 0,07024, пик 1000,01 Гц; молчащий: **rms 0,00000000** |
| `own_process_tone_is_captured` | захват собственного процесса | rms 0,07003, пик 1000,01 Гц |
| `dead_pid_is_rejected` | старт по PID завершённого процесса — ошибка, а не поток нулей | `process 59944 has exited` для вышедшего и для завершённого ребёнка |
| `exited_target_reports_health` | выход цели во время записи замечен | `TargetExited` через 0 мс после завершения |
| `exclusive_mode_is_reported` | эксклюзивный режим устройства — явная ошибка | помощник взял устройство (`EXCLUSIVE-OK`, 48 000 Гц, 16 бит); ошибка сообщена и при открытии, и при перехвате во время записи (через 1 мс) |
| `app_sources_list_playing_child` | список приложений со звуком видит играющего ребёнка | `tone-player`: `session=true playing=true`; браузеры помечены `AllBrowserTabs` |
| `microphones_enumerate_without_error` | перечисление микрофонов | 1 активный микрофон, встроенный, не Bluetooth |
| `microphone_delivers_timestamped_blocks` | микрофон отдаёт блоки с метками времени | 101 блок за 1,01 с, 0 ошибок меток |
| `device_loopback_captures_tone` | запасной путь «Весь звук ПК» (device loopback) | **SKIPPED**: устройство вывода выключено, его loopback — цифровая тишина. Тест не выдаёт себя за зелёный: оракул ворот требует отсутствия `SKIPPED`, поэтому проверка вынесена в node-1.5:F1. В прогоне 15:01 звук был включён: 281 блок за 3,00 с, **rms 0,05106, пик 1000,01 Гц**, чистота 1,0000 |
| `system_output_loopback_keeps_time_without_sound` | «Весь звук ПК» без плеера не останавливает часы записи (D29): больше 2,5 с звука за 3 с, метки на часах платформы | 282 блока за 3,01 с, rms 0,000000; заполнитель тишины не понадобился (0 silent): Windows присылает пакеты и в тишине |

DRM-защищённый звук детерминированно не воспроизвести: детектор «метр сессии > 0, захват ≈ 0» проверен юнит-тестом на
синтетических значениях и стоит пунктом ручного чек-листа (`docs/manual-test-checklist.md`).

## 4. Реальный захват через движок (E2E)

Крейт `tests-e2e`: настоящий WASAPI process loopback по PID дочернего проигрывателя, настоящий движок
(`audio-pipeline`: ресемплинг, VAD, Opus 64 кбит/с, сегменты, SQLite-очередь), потом декодирование готовой записи.
Прогон 2026-12-24 15:20.

| Тест | Измерено |
|---|---|
| `e2e_real_capture_records_child_tone_in_right_channel` | декодировано 12 002 мс; правый канал (собеседник): **rms 0,07098, пик 1000,03 Гц**; левый канал (микрофон): rms 0,000000; VAD на чистом тоне отметил 564 мс как речь (ожидаемая ложная тревога на тоне, запись не обрезается) |
| `e2e_real_capture_records_child_speech_and_detects_it` | синтетическая речь из фикстуры: декодировано 12 001 мс; **VAD движка: речь 11 809 мс**; rms собеседника 0,01379; корреляция огибающей с эталоном **0,998** (сдвиг 1 500 мс); микрофон rms 0,000000 |
| `e2e_real_capture_crash_recovery_loses_at_most_5s` | запись 8 000 мс, затем процесс записи убит по сохранённому дескриптору; после перезапуска восстановлено и декодировано **8 000 мс, потеря 0 мс** (порог 5 000 мс; в ночном прогоне — 1 000 мс); в восстановленном файле тон 1000,00 Гц, rms 0,07059 |

## 5. Crash-тест

Два уровня, оба гасят только свой процесс (`Child::kill` / `TerminateProcess` по сохранённому дескриптору, Job Object
с `KILL_ON_JOB_CLOSE`), никогда по имени образа:

1. `harness_crash_recovery_loses_at_most_5s` (`audio-pipeline`, синтетические микрофон 440 Гц и приложение 1 кГц):
   8 с записи, убийство процесса, новый старт на той же папке данных. Проверки: запись помечена `Interrupted` с
   текстом ошибки для пользователя; потеря не больше 5 000 мс; длительность не больше записанного плюс 2 с (ничего не
   выдумано); все сегменты запечатаны и с sha256; декодированная длина равна восстановленной; в левом канале 440 Гц,
   в правом 1 кГц; повторный `recover()` запись не трогает.
2. `e2e_real_capture_crash_recovery_loses_at_most_5s` — то же на настоящем WASAPI (раздел 4): потеря 0 мс в прогоне
   15:20 (в ночном — 1 000 мс).

Обрыв загрузки покрыт тестами очереди и загрузчика: `outbox_persists_across_reopen` (очередь переживает
переоткрытие базы), `ironmemo_backend_resumes_and_maps_transient_failures` (докачка после сбоя),
`uploader_retries_then_uploads`, `uploader_parks_refusals_routes_local_export_and_cancels`. Отдельного теста «убить
процесс посреди загрузки» нет: это ограничение, а не скрытый пропуск.

## 6. Память в простое: Working Set и Private Bytes

Команда: `powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe
target/release/ironmemo-recorder.exe [-TrayOnly | -CloseWindow]`. Каждый запуск — новая папка данных
(`IRONMEMO_DATA_DIR`, профиль WebView2 внутри неё), 30 с простоя (как в `TEST.md` §5), приложение в своём Job Object.
Замер 2026-12-25 02:56–02:58 на release-сборке 02:53 (коммит `ba943b1`, журнал `ram-network-round2.log`); ночной
замер 2026-12-24 дал 37,8 / 23,2 / 38,3 МБ Working Set собственного процесса в тех же трёх режимах.

| Режим | Собственный процесс, Working Set | Собственный процесс, Private Bytes | Всё дерево, Working Set (сумма) | Всё дерево, Private Bytes (сумма) | Процессов |
|---|---|---|---|---|---|
| окно открыто (первый запуск, онбординг) | 38,0 МБ | 10,8 МБ | 373,1 МБ | 161,1 МБ | 7 (приложение + 6 `msedgewebview2.exe`) |
| только трей (`--autostart`, как при входе в Windows) | 23,3 МБ | 7,7 МБ | 23,3 МБ | 7,7 МБ | 1 |
| трей после крестика окна (через 15 с) | 38,1 МБ | 10,7 МБ | 38,1 МБ | 10,7 МБ | 1 |

Как читать:
- Сумма Working Set по дереву (373 МБ) завышена: общие страницы DLL рантайма WebView2 считаются в каждом процессе.
  Сумма Private Bytes (161,1 МБ) — память, выделенная только этим процессам; реальная цена окна лежит между этими
  числами. `TEST.md` заранее предупреждал, что WebView2 может давать 120–160 МБ.
- Трей без окна стоит около 23 МБ Working Set: WebView2 не запущен вообще.
- После крестика окно и его WebView2 уничтожаются (все 6 процессов WebView2 ушли), собственный процесс держит 38 МБ
  Working Set, потому что Windows не сразу отбирает уже загруженные страницы.
- В каждом режиме в журнале приложения есть `audio engine ready`, окно трея (`tray_icon_app`) на месте.
- Жизненный цикл после крестика проверен: второй запуск exe (второй щелчок по ярлыку) передал управление первой копии
  и завершился с кодом 0, главное окно вернулось с новым WebView2 (`reopen=ok`).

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
его `msedgewebview2.exe`), разрешённый список пуст: в этом режиме ожидается ноль внешних соединений.

| Сборка | Окно наблюдения | Результат |
|---|---|---|
| до D21 (ключи WebView2 по умолчанию) | 150 с | **FAIL: 2 соединения** процессов `msedgewebview2.exe`: `150.171.27.11:443` = `edge.microsoft.com` (обновление компонентов рантайма) и `52.123.247.81:443` (адрес Microsoft из блока, где живут сервисы конфигурации ecs.office.com и config.teams.microsoft.com; точное имя не определилось) |
| после D21 | 150 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=260, seconds=150, hosts=none)` |
| после D21, контроль | 300 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=414, seconds=300, hosts=none)` |
| корневой прогон 7 (2026-12-24 17:37–18:03, код `8b2bf51`) | 150 с | **FAIL**: процесс `msedgewebview2.exe` открыл TLS-соединения с адресами 52.96.0.0/14, порт 443 (диапазон Exchange Online в списке Microsoft 365), вопрос 29 |
| 25 прогонов 2026-12-24 17:37 – 2026-12-25 01:01 (поиск причины) | 150 с | те же соединения в 9 из 13 прогонов 17:37–19:04 (первое — через 6–65 с после старта), ни одного в 12 прогонах с 19:10; версия рантайма WebView2 всё время 159.0.4402.78 |
| сборка 2026-12-25 02:53 (код `ba943b1`) | 150 с | `NETWORK ALLOWLIST OK (remote=0, udp=0, samples=267, seconds=150, hosts=none)` |

Вопрос 29 (`QUESTIONS.md`): соединения открывал сам процесс рантайма WebView2 сразу после загрузки своих компонентов
учётной записи Microsoft (`oneauth.dll`, `MicrosoftAccountWAMExtension.dll`); сетевой журнал Chromium таких запросов
не видит, единый вход приложение не включает, чужих модулей в процессе нет. В разрешённый список адреса не внесены:
замер по-прежнему падает, если это повторится. Кандидат исправления — окно WebView2 в режиме InPrivate (Tauri
`incognito(true)`), принимается, только если все прогоны InPrivate тихие, а контрольные это воспроизводят.

Решение D21 (`QUESTIONS.md`): каждое окно WebView2 приложения создаётся с ключами
`--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --disable-background-networking
--disable-component-update --disable-domain-reliability --no-pings` (одна константа
`main_window::WEBVIEW2_BROWSER_ARGS` для главного окна и индикатора: окна с общей папкой данных WebView2 обязаны иметь
одинаковые ключи). Три первых — это значения Tauri по умолчанию, которые явное значение иначе бы затёрло.

Ограничения замера, честно:
- опрос раз в ~0,5 с (250 мс паузы плюс время самого опроса); соединение короче интервала может проскочить, поэтому в
  выводе указано число выборок;
- у UDP не видно удалённого адреса (сокеты лишь перечисляются; их было 0); DNS-запросы делает служба Windows, а не
  наш процесс;
- режим со входом и загрузкой ходит только на хост API (`app.ironmemo.com` или настроенный `apiBaseUrl`) и на хост
  presigned-URL хранилища; эта часть проверена против локального мок-сервера на 127.0.0.1 (`tests\upload.rs`), а не
  против боевого сервера: публичного OAuth-клиента у бэкенда нет (развилка F2).
- позитивный контроль на этой же версии скрипта: `curl.exe --limit-rate 1` к внешнему хосту за 8 с даёт `FAIL: 1 remote endpoint(s) outside the allowlist` с адресом и портом 443 — значит, пустой результат выше не следствие слепого скрипта.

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
| device loopback с тоном | динамики выключены; включать звук — настройка пользователя (D18) | node-1.5:F1, основатель |
| аппаратные прогоны WASAPI и E2E после D76–D81 | они проигрывают звук, а вывод 2026-12-25 был включён; выключать или включать звук — настройка пользователя (D18) | повторить при выключенном звуке; корневые ворота R5 |
| запуск MSIX с идентичностью пакета | регистрацию пакета запретил классификатор прав этой сессии (D20) | node-1.5:F2, основатель |
| установка MSI на машину (`msiexec /i /quiet`) | нужен повышенный shell (UAC) | node-1.5:F3, основатель; без повышения проверен административный образ (docs/08) |
| DRM-звук, Bluetooth-гарнитура, живые Zoom/Teams/Meet, эхо из колонок | не воспроизводятся детерминированно | `docs/manual-test-checklist.md` (5 минут) |
| боевой сервер IronMemo | нет публичного OAuth-клиента (F2) | вопросы бэкенду, `QUESTIONS.md` |

## 10. Как повторить

```powershell
cargo test --workspace --locked
cargo test -p capture-win --locked --test wasapi -- --ignored --test-threads=1 --nocapture
cargo test -p ironmemo-e2e --locked -- --ignored --test-threads=1 --nocapture
npm run tauri build -- --no-bundle
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe -TrayOnly
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-idle-ram.ps1 -Exe target/release/ironmemo-recorder.exe -CloseWindow
powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/measure-network.ps1 -Exe target/release/ironmemo-recorder.exe -Seconds 150
node scripts/gates/scan-kill-by-name.mjs tests-e2e packaging/tests crates/capture-win/tests crates/capture-win/src/bin crates/audio-pipeline/tests crates/audio-pipeline/src/bin ui/tests .github
```

Перед запуском закройте все копии IronMemo Recorder (иначе сценарии откажутся стартовать, раздел 8).

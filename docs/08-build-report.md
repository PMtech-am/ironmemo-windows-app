# 08 — Отчёт о сборке и установщиках (лист 1.4.2)

Дата: 2026-12-24, 10:13 (UTC−05:00; пересборка воротами leaf-1.4.2 после хука D23). Машина: этот ПК, Windows 11
Home build 26300. Исходники: `main` с решением D21 (последнее изменение кода приложения — коммит `58c858a`) и хуком
установщика NSIS D23 (`packaging/nsis/installer-hooks.nsh`). Все размеры и SHA256 ниже посчитаны командами
(`Get-FileHash`, `scripts/collect-artifacts.ps1`), журналы — в `D:\CLAUDE PROJECT\Temp\ironmemo-win\`: `b142-*.log`
(сборка 01:02), `gate-leaf-1.3.4-hook.log` и `gate-leaf-1.4.2-hook.log` (пересборка с хуком D23, ворота обоих листов).

## 1. Поставляемые артефакты

Копии лежат в `D:\CLAUDE PROJECT\ironmemo-windows-app\artifacts\` (папка не в git). Каждая пересборка
`target\release\bundle` даёт новые хеши, а ворота пересобирают установщики несколько раз, поэтому поставкой считается
именно эта папка; корневые ворота R7 (`scripts/gates/verify-artifact-hashes.mjs`) сверяют её с таблицей ниже байт в
байт (размер в bytes и SHA256).

| File | Bytes | SHA256 | What it is | Built |
|---|---|---|---|---|
| `IronMemo Recorder_0.1.0_x64-setup.exe` | 6655778 | `A1F7AC5051987FC49675B87512140327E2AAD8CE0CD1A1BF7DD18A2A651478CB` | NSIS installer, per-user (`/S` silent) | 2026-12-24 10:13 |
| `IronMemo Recorder_0.1.0_x64_en-US.msi` | 8790016 | `DE16D496C2FCDE767809371FA7E4F0E18A5FF383762FA2B208188F22AC437411` | MSI, per-machine (`msiexec /i ... /quiet`, needs an elevated shell) | 2026-12-24 10:13 |
| `IronMemoRecorder_0.1.0.0_x64_test.msix` | 6970111 | `2FAF88994129F1034D414A819168B70B3C2BDBF0740095F8DFA62AA75934F3CD` | test MSIX, self-signed (Publisher CN=Oxford Construction LLC TEST) | 2026-12-24 10:13 |
| `IronMemoRecorder_0.1.0.0_x64_test.cer` | 1072 | `526F65E1252E87CE3F903360DB1150A255712BB53712D4C5465F41182C86BC3E` | public certificate of the test MSIX (no private key) | 2026-12-24 10:13 |
| `ironmemo-recorder.exe` | 17069568 | `2BBF4D5E457DD804B6C2A8D4693CBE503AF4DFFCAC2B8C303AB31352C0F04E07` | the application binary inside the installers (listed for its size) | 2026-12-24 10:13 |

Размеры для людей: NSIS 6,35 МиБ, MSI 8,38 МиБ, MSIX 6,65 МиБ, сам exe 16,3 МиБ (17 069 568 bytes; release-профиль
`opt-level 3`, LTO, `codegen-units 1`, `strip`). Exe в таблице — копия из `target\release` после шага MSI: Tauri
вписывает в бинарник тип пакета перед каждым бандлом, поэтому exe внутри NSIS отличается от этого файла несколькими
байтами при том же размере.

## 2. Как собрано

| Шаг | Команда | Результат |
|---|---|---|
| NSIS + MSI | `npm run tauri build` (tauri-cli 2.13.1; NSIS 3.13 и WiX 3.14.1 из кэша tauri-cli) | `Finished 2 bundles`: `...\bundle\nsis\IronMemo Recorder_0.1.0_x64-setup.exe (6.35 MiB)`, `...\bundle\msi\IronMemo Recorder_0.1.0_x64_en-US.msi (8.38 MiB)` |
| MSIX (канал Test) | `powershell -NoProfile -ExecutionPolicy Bypass -File packaging/msix/build-msix.ps1 -OutDir "D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out"` | `MSIX BUILT ...IronMemoRecorder_0.1.0.0_x64_test.msix 6970111 bytes` |

Детали шага MSIX (из журнала `b142-msix.log` сборки 01:02; скрипт и раскладка с тех пор не менялись): раскладка из 25 картинок, `makepri` собрал `resources.pri`
(7 именованных ресурсов, 27 кандидатов), `makeappx` 10.0.26100.9457 упаковал 28 файлов (`Package creation succeeded`,
в пакете 32 записи вместе с манифестом, картой блоков и подписью). Подпись: скрипт создал одноразовый самоподписанный
сертификат `CN=Oxford Construction LLC TEST` в `Cert:\CurrentUser\My` с неэкспортируемым ключом, подписал пакет
`signtool` и сразу удалил сертификат вместе с ключом; рядом с пакетом остался только открытый `.cer`. Проверка подписи
даёт `UnknownError` — так и должно быть: этому сертификату на ПК никто не доверяет. Манифест: `runFullTrust` перед
`microphone`, протокол `ironmemo`, версия из 4 частей, `MinVersion 10.0.22000.0` (D16). Это MSIX из скрипта
`makeappx`, а не вывод `tauri build`: Tauri MSIX не собирает (правило K9).

При сборке NSIS tauri-cli скачал загрузчик WebView2 с `go.microsoft.com` (режим `embedBootstrapper`): установщик сам
поставит рантайм WebView2, если его нет (на Windows 11 он есть).

Kaspersky на этом ПК удаляет свежесобранные build-script exe с «os error 5»; помогает
`[profile.release.build-override]` (без strip, с debug-assertions и overflow-checks) в корневом `Cargo.toml` — так
release-сборки проходят без исключений в антивирусе.

## 3. Проверки установщиков

### NSIS: тихая установка, запуск, тихое удаление

`powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/silent-install-test.ps1` → `SILENT INSTALL OK`.

| Шаг | Измерено |
|---|---|
| До установки | установки нет, ключей и ярлыков нет (иначе тест прерывается, ничего не меняя) |
| `setup.exe /S` в Job Object | код 0 за 2,4 с; exe в `%LOCALAPPDATA%\IronMemo Recorder\` (17 069 568 bytes), DisplayVersion 0.1.0, Publisher Oxford Construction LLC |
| Протокол | `HKCU:\Software\Classes\ironmemo` → `"...\ironmemo-recorder.exe" "%1"` |
| Запуск с тестовой папкой данных | PID жив через 10 с, в задании 7 процессов, Working Set главного процесса 39 677 952 bytes (37,8 МБ) |
| Остановка | `TerminateProcess` по сохранённому дескриптору; дочерних процессов не осталось |
| `uninstall.exe /S` | код 0, задание пустое через 2,7 с, копия `Un.exe` — код 0 за 1,88 с; папка установки, ключ удаления, ключ протокола и ярлыки удалены |
| Хук установщика (D23) | журнал `IRONMEMO_NSIS_HOOK_LOG`: при установке `install ... does not exist, nothing to wait for`; при удалении `uninstall check 0: RmGetList 0, users 0, reboot reasons 0`; `uninstall done after 0 pauses: free, the stock check runs` |
| Уборка | удалён `HKCU:\Software\Oxford Construction LLC\IronMemo Recorder` (NSIS оставляет его по замыслу), тестовые папки удалены |

#### Тихое удаление сразу после остановки приложения (находка 2026-12-24)

Первый прогон ворот node-1.4 (01:23, вложенный leaf-1.4.2:G3 после свежей пересборки) упал: `uninstall.exe /S`
вернул 0 за 0,9 с, но ничего не удалил — папка установки, ключ удаления, ключ протокола и оба ярлыка остались.
Повторный запуск удалятора в блоке уборки теста через ~15 с удалил всё, и следующий прогон начался с проверки «до»
без находок. Причина — в сценарии удалятора Tauri (`process.nsh`, макрос `CheckIfAppIsRunning`, первая команда
секции Uninstall): он спрашивает Restart Manager, какие процессы держат `ironmemo-recorder.exe`, и если среди них
есть процесс, который удалятор закрыть не вправе (причина `RmRebootReasonPermissionDenied`), в тихом режиме делает
`Abort` до удаления чего-либо. Сам `uninstall.exe` этого не ждёт: NSIS копирует его в `%TEMP%` как `Un.exe`,
запускает копию и сразу выходит с кодом 0.

Тест дополнен (коммит `e69edbb`): та же проба Restart Manager с положительным контролем (пока приложение работает,
проба обязана показать его PID), ожидание, пока exe свободен 10 проверок подряд (5 с), и учёт кодов выхода всех
процессов удалятора (настоящий результат — код `Un.exe`). Прямые прогоны после правки, повторный node-1.4 и три
корневых прогона — `SILENT INSTALL OK`, `Un.exe` с кодом 0; трижды проба поймала держателя
(`D:\CLAUDE PROJECT\Temp\ironmemo-win\silent-install-inventorysvc-evidence.txt`):

| Строка журнала теста | Что значит |
|---|---|
| `while the app runs: PID 54072 ironmemo-recorder.exe 'IronMemo Recorder' type=1 session=1 (probe control)` | положительный контроль: проба видит работающее приложение |
| `after closing the test's handles: PID 6664 svchost.exe 'Служба инвентаризации и оценки совместимости' type=1000 session=0 (reboot reasons 0x1); free for 5 s after 5.8 s` | прямой прогон: системная служба Windows 11 Inventory and Compatibility Appraisal (LocalSystem) держала только что запускавшийся exe после остановки приложения; удалятор Tauri в это время прервался бы |
| `... PID 6664 svchost.exe '...' service=InventorySvc type=1000 session=0 (reboot reasons 0x1); free for 5 s after 6.3 s` | корневой прогон (02:17): та же служба, короткое имя `InventorySvc` сообщил сам Restart Manager |
| `... service=InventorySvc type=1000 session=0 (reboot reasons 0x1); free for 5 s after 6.8 s` | третий корневой прогон (03:04): снова она |

Сколько служба держит файл (уточнено днём 2026-12-24): без держателя 10 проверок занимают 4,6–4,7 с (шаг 0,5 с), с
держателем ожидание было 5,8; 6,3 и 6,8 с. Это не длительность удержания: счётчик «10 проверок подряд» начинается
заново после каждой проверки с держателем, поэтому разница показывает, когда служба читала exe в последний раз, —
примерно через 1–2 с после остановки приложения. Само чтение короткое: проба раз в 100 мс во время удаления видела
службу каждый раз одной пробой (через 0,26; 0,84 и 1,10 с после старта удалятора), а хук D23 в прогонах ниже застаёт
её одной проверкой — через 0,5 с exe уже свободен.

Решение D22: тест ждёт свободный exe — люди и IT-скрипты удаляют программу через секунды или минуты после её
закрытия, — а не повторяет удаление; заметка для IT — `docs/it-edr-allowlist.md` §3. Та же проверка стоит в секции
Install перед заменой exe, поэтому переустановка или обновление поверх работающей копии подвержены тому же риску
(открытый вопрос 7 в `QUESTIONS.md`). Сам риск позже закрыт хуком установщика (решение D23, ниже); тест по-прежнему
ждёт свободный exe, чтобы его обычный прогон от хука не зависел.

#### Хук установщика NSIS: ожидание чужих держателей exe (решение D23)

`packaging/nsis/installer-hooks.nsh` подключён ключом `bundle.windows.nsis.installerHooks` в
`src-tauri/tauri.windows.conf.json`. Tauri вставляет `NSIS_HOOK_PREINSTALL` и `NSIS_HOOK_PREUNINSTALL` первыми
командами секций Install и Uninstall, прямо перед штатной проверкой `CheckIfAppIsRunning` (в сгенерированном
`target\release\nsis\x64\installer.nsi` — строки 396–397 и 534–535, штатная проверка — 400 и 538). Хук раз в 500 мс,
не дольше 10 с, спрашивает Restart Manager, кто держит `$INSTDIR\ironmemo-recorder.exe`, и ждёт, пока единственная
причина — `RmRebootReasonPermissionDenied` (процесс, который эта учётная запись закрыть не вправе); после такого
держателя exe должен быть свободен две проверки подряд. Любой другой ответ (exe свободен, его держит процесс своей
учётной записи, Restart Manager не ответил) сразу передаёт решение штатной проверке, как раньше; хук ничего не
закрывает и ничего не пропускает. Если задана переменная окружения `IRONMEMO_NSIS_HOOK_LOG`, каждая проверка и решение
дописываются в этот файл. Тест тихой установки задаёт её для каждого запуска установщика и удалятора и падает, если
запуск не оставил ни строки; в обычном прогоне журнал показывает `install ... does not exist, nothing to wait for` при
первой установке и `uninstall check 0: RmGetList 0, users 0, reboot reasons 0`, `free, the stock check runs` при
удалении.

Проверка на сборке 09:54 из тех же исходников, что поставка 10:13 в §1 (пересборка даёт другие байты; setup 6655491
bytes, SHA256 `CC346842E652C1FCAD8D19A460E283120CA32ACF5E1349A0902AD856CC646EAE`):
ключ `-NoFreeExeWait` запускает удалятор сразу после остановки приложения, `-ReinstallRightAfterStop` — тот же
`setup.exe /S` поверх установленной копии (путь обновления), `-StartDelayMs` сдвигает этот запуск. Удаление: 5 прогонов,
в 1–4 первая проверка нашла exe свободным (`Un.exe` 0,56–0,71 с, код 0), в 5-м застала службу. Переустановка:
2 прогона, в 1-м exe был свободен (setup 0,91 с), во 2-м (задержка 300 мс) — снова служба.

| Строка журнала теста | Что значит |
|---|---|
| `uninstall check 0: RmGetList 0, users 1, reboot reasons 1, first user PID 6664 '...' service=InventorySvc type=1000` | первая проверка хука удалятора: exe держит служба InventorySvc, причина «нет прав»; штатная проверка в этот момент прервала бы удаление |
| `+532 ms: uninstall check 1: ... users 0`, `+1047 ms: uninstall check 2: ... users 0`, `uninstall done after 2 pauses: free, the stock check runs` | через полсекунды exe свободен, вторая проверка это подтвердила; хук ждал 1047 мс и передал решение штатной проверке |
| `Un.exe PID 29508 exit code 0, started +0.44 s, ran 1.65 s` | копия удалятора отработала; папка, ключи и ярлыки удалены, `SILENT INSTALL OK` |
| `install check 0: ... users 1, reboot reasons 1, first user PID 6664 '...' service=InventorySvc type=1000`, затем `+516 ms` и `+1047 ms` — `users 0`, `install done after 2 pauses: free, the stock check runs` | то же в секции Install при установке поверх копии: setup — код 0 за 2,03 с, `SILENT INSTALL OK` |

Журналы: `D:\CLAUDE PROJECT\Temp\ironmemo-win\silent-install-hook-evidence-uninstall-inventorysvc.log` и
`D:\CLAUDE PROJECT\Temp\ironmemo-win\silent-install-hook-evidence-reinstall-inventorysvc.log`. Время работы `Un.exe` без
ожидания зависит от загрузки ПК (0,56–0,71 с в прогонах 1–4, 1,05 и 1,88 с в обычных прогонах ворот leaf-1.3.4 и
leaf-1.4.2), поэтому ожидание доказывают отметки времени в журнале хука (+532 и +1047 мс), а не длительность.

Почему тест больше не опрашивает Restart Manager, пока работает установщик или удалятор: первая версия проверки
опрашивала его из фонового потока раз в 100 мс, а запрос на мгновение открывает exe в спрашивающем процессе. В одном
прогоне проба теста показала держателем саму копию удалятора рядом со службой, в другом удаление прервалось
(`Un.exe` код 2 за 0,43 с, ничего не удалено; уборка теста удалила всё повторным запуском удалятора) — по всей
видимости, хук увидел держателем процесс теста своей учётной записи и передал решение штатной проверке. Теперь
сведения даёт только журнал самого хука.

Что хук не закрывает:
- держатель, который не отпускает exe дольше 10 с: тихое удаление прерывается, как раньше (код 2, ничего не удалено);
- держатель, пришедший между последней проверкой хука и штатной проверкой (их разделяют миллисекунды);
- процесс своей учётной записи, держащий exe в момент проверки (в прогонах не встречался): решает штатная проверка — в
  тихом режиме закрывает его через Restart Manager или прерывает удаление;
- держатель, открывший exe уже после штатной проверки и до удаления файла: не измерено.

Отчёт в проект Tauri, чтобы штатная проверка ждала сама, — только с согласия основателя (открытый вопрос 7 в
`QUESTIONS.md`).

### MSI: административный образ и запуск (без повышения прав)

MSI собран per-machine (`ALLUSERS = 1`, Program Files), поэтому `msiexec /i ... /quiet` требует повышенного shell;
у сессии его нет, и получать его через подтверждение UAC она не вправе (D20). Без повышения проверено всё остальное:
`powershell -NoProfile -ExecutionPolicy Bypass -File tests-e2e/install/msi-extract-launch.ps1` →
`MSI EXTRACT LAUNCH OK version=0.1.0 scope=perMachine exe=PFiles\IronMemo Recorder\ironmemo-recorder.exe alive=10s processes=7`.

| Шаг | Измерено |
|---|---|
| Таблица Property | ProductName IronMemo Recorder, ProductVersion 0.1.0, Manufacturer Oxford Construction LLC, UpgradeCode `{DA8D0CC5-81FD-5381-BB63-BD07E8006E7B}`, ALLUSERS 1 |
| `msiexec /a "<msi>" /qn TARGETDIR=<папка> /l*v <журнал>` | код 0 (административный образ: файлы распакованы, в системе ничего не зарегистрировано) |
| Содержимое | 1 файл: `PFiles\IronMemo Recorder\ironmemo-recorder.exe`, 17 069 568 bytes, версия файла 0.1.0 |
| Подпись Authenticode | `NotSigned`: локальные сборки не подписаны; CI подписывает, когда в окружении `release-windows` заданы секреты сертификата |
| Запуск exe из образа | жив через 10 с, 7 процессов в задании; остановлен по дескриптору, папка удалена |

Полная установка на машину и удаление — шаг основателя node-1.5:F3 (скрипт
`tests-e2e/install/msi-elevated-install-test.ps1`, из PowerShell «от имени администратора»).

### MSIX: запуск с идентичностью пакета

Регистрацию пакета (`Add-AppxPackage -Register`) классификатор прав этой сессии запретил («Undermining Oversight»),
поэтому сессия её не повторяет и не обходит (D20). Скрипт готов: `tests-e2e/install/msix-register-launch.ps1`
регистрирует раскладку в режиме разработчика (на этом ПК он включён), запускает приложение через
`IApplicationActivationManager`, проверяет, что процесс работает в контексте пакета (`GetPackageFullName`), живёт 10 с,
останавливает его по дескриптору и удаляет пакет. Это шаг основателя node-1.5:F2.

## 4. Память: Working Set

Подробно — `docs/07-test-report.md`, раздел 6 (release-сборка, 30 с простоя, своя папка данных):

| Режим | Собственный процесс, Working Set | Дерево процессов, Private Bytes |
|---|---|---|
| окно открыто | 37,8 МБ | 158,5 МБ (7 процессов) |
| только трей (`--autostart`) | 23,2 МБ | 7,6 МБ (1 процесс) |
| трей после крестика окна | 38,3 МБ | 10,7 МБ (1 процесс) |

Установленная из NSIS копия в тесте установки: 37,8 МБ Working Set главного процесса через 10 с после запуска.

## 5. Ограничения и что дальше

- Локальные артефакты не подписаны Authenticode (SmartScreen покажет предупреждение при скачивании); подпись — в
  `.github/workflows/release-windows.yml`, только с секретами в окружении `release-windows` и одобрением основателя.
- Тестовый MSIX подписан одноразовым сертификатом и для установки двойным щелчком требует импорта `.cer` в
  `LocalMachine\TrustedPeople` (повышенные права, меняет хранилище доверия машины) — поэтому проверка идёт через
  регистрацию раскладки в режиме разработчика (F2). Магазинный MSIX подписывает Microsoft после сертификации
  (`docs/ms-store-submission-pack.md`).
- Хеши выше относятся к копиям в `artifacts\`; файлы в `target\release\bundle` после следующей пересборки будут другими.

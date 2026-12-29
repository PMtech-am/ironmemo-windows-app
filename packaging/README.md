# packaging/ — сборка установщиков IronMemo Recorder

Каналы и правила — в `PACKAGING.md` и `docs/04-windows-tech-architecture.md` §13–§15. Здесь — как собрать
каждый артефакт руками и в CI и что из этого только для тестов.
Документы для людей вне разработки: `docs/ms-store-submission-pack.md` (Partner Center, каналы A и B),
`docs/it-edr-allowlist.md` (одна страница для корпоративного ИТ и EDR), `docs/manual-test-checklist.md`
(ручная проверка на реальных звонках за 5 минут).

Главное различие: `tauri build` собирает **только** NSIS `*-setup.exe` и MSI. MSIX он не собирает (issue
tauri #4818); MSIX делает отдельный скрипт `packaging/msix/build-msix.ps1` через `makeappx`.

## Что где лежит

| Путь | Что это |
|---|---|
| `src-tauri/tauri.windows.conf.json` | Windows-часть конфига Tauri (сливается поверх `tauri.conf.json`): NSIS `installMode: currentUser`, языки NSIS English + Russian, WebView2 `embedBootstrapper`, WiX `en-US` и закреплённый `upgradeCode`, `allowDowngrades: false`. Подписи здесь нет — она только в CI |
| `packaging/nsis/tauri.microsoftstore.conf.json` | вариант для Store-листинга EXE/MSI (канал A): WebView2 `offlineInstaller`, автономный установщик (+≈127 МБ по документации Tauri) |
| `packaging/nsis/ci-signing.ps1` | помощник задания `sign`: план подписи по флагам «секрет есть/нет» (`-Plan`), merge-конфиг подписи для `tauri bundle` (`-Method`), удаление импортированного сертификата (`-Cleanup`), проверка подписанного bundle по байтам (`-Verify`: подпись установщиков, exe внутри NSIS и MSI, `.sig`) |
| `packaging/nsis/installer-hooks.nsh` | хуки NSIS `NSIS_HOOK_PREINSTALL` и `NSIS_HOOK_PREUNINSTALL` (подключены ключом `installerHooks` в `src-tauri/tauri.windows.conf.json`): перед штатной проверкой Tauri `CheckIfAppIsRunning` ждут до 10 с, пока exe держат только процессы, которые эта учётная запись закрыть не вправе (служба Windows InventorySvc, антивирус); необязательный журнал проверок — в файл из переменной окружения `IRONMEMO_NSIS_HOOK_LOG`; решение D23 |
| `packaging/msix/AppxManifest.xml` | шаблон манифеста MSIX (каналы B и C) |
| `packaging/msix/Assets/*.png` | 25 картинок с квалификаторами `scale-100/200/400`, `targetsize-16…256`, `altform-unplated` |
| `packaging/msix/make-assets.py` | генератор этих картинок из `packaging/icon-source/ironmemo-recorder-1024.png` (Pillow) |
| `packaging/msix/build-msix.ps1` | сборка MSIX: staging → `makepri` → `makeappx pack` → подпись тестовым сертификатом |
| `packaging/tests/silent-install-test.ps1` | тест тихой установки NSIS, запуска и тихого удаления |
| `.github/workflows/release-windows.yml` | CI-конвейер релиза: `checks`, `build` без секретов, `signing-tools`, `sign` (единственное задание с секретами), `publish` (черновик релиза только из подписанного набора) |
| `.github/requirements/workflow-oracle.txt` | PyYAML 6.0.3 с sha256 всех колёс для оракула workflow (`pip install --require-hashes`) |
| `scripts/gates/fixtures/workflow-controls/` | контрольные workflow для `check-workflow.py --controls` (по одному на правило) и их генератор `make-controls.py` |

## 1. NSIS и MSI локально

```bash
# Git Bash, из корня репозитория
export PATH="/c/Users/user/.cargo/bin:$PATH"
export npm_config_cache="D:/CLAUDE PROJECT/Temp/ironmemo-win/npm-cache"
# Только на ПК с Kaspersky: см. «Известные проблемы», п. 1
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=false
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_DEBUG_ASSERTIONS=true
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_OVERFLOW_CHECKS=true
npm run tauri build
node scripts/gates/verify-artifacts.mjs
```

Результат: `target/release/bundle/nsis/IronMemo Recorder_<версия>_x64-setup.exe` и
`target/release/bundle/msi/IronMemo Recorder_<версия>_x64_en-US.msi`. При первой сборке Tauri скачивает NSIS,
`nsis_tauri_utils`, WiX 3.14 и загрузчик WebView2 (нужен доступ к github.com и go.microsoft.com). Для MSI на
машине должен быть компонент Windows VBSCRIPT (на этом ПК есть, MSI собрался).

Что настроено в `tauri.windows.conf.json` и почему:

- `nsis.installMode: currentUser` — установка без прав администратора в `%LOCALAPPDATA%\IronMemo Recorder`,
  ключи в HKCU. MSI у Tauri всегда per-machine (нужен администратор) — это канал для ИТ.
- `webviewInstallMode: embedBootstrapper` — загрузчик WebView2 (≈1,8 МБ) внутри установщика; на Windows 11 и
  на машинах с WebView2 он не запускается. `downloadBootstrapper` (по умолчанию у Tauri) не берём: он качает
  загрузчик через PowerShell, что не любят EDR и прокси.
- `nsis.languages: ["English", "Russian"]` — язык установщика выбирается по языку Windows (интерфейс
  приложения тоже RU/EN). MSI один, `en-US`.
- `wix.upgradeCode` закреплён значением, которое Tauri сейчас выводит из productName
  (`npx tauri inspect wix-upgrade-code`). Так переименование продукта не сломает обновление MSI. Менять нельзя.
- `allowDowngrades: false` — тихая установка не ставит старую версию поверх новой (у журнала SQLite есть
  миграции схемы; старая версия не обязана читать новую схему).

Тихая установка и удаление (для ИТ): `"<setup>.exe" /S`, удаление
`"%LOCALAPPDATA%\IronMemo Recorder\uninstall.exe" /S`; MSI — `msiexec /i "<файл>.msi" /quiet /norestart` и
`msiexec /x "<файл>.msi" /quiet /norestart`. Удалятор NSIS без `/DELETEAPPDATA` оставляет данные приложения и
ключ `HKCU\Software\Oxford Construction LLC\IronMemo Recorder` (запомненная папка установки).

Store-листинг EXE/MSI (канал A) требует автономного установщика:

```bash
npm run tauri build -- --config packaging/nsis/tauri.microsoftstore.conf.json
```

Файлы получаются с теми же именами, что и обычные, поэтому собирайте этот вариант отдельно (в отдельном
клоне или после копирования обычных артефактов). Подпись Authenticode для канала A обязательна (политика
Store 10.2.9) — это делает CI.

## 2. MSIX (каналы B и C)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging/msix/build-msix.ps1 -OutDir "D:\CLAUDE PROJECT\Temp\ironmemo-win\msix-out"
```

Нужен уже собранный `target\release\ironmemo-recorder.exe` (п. 1), иначе скрипт падает с понятным сообщением.
`-OutDir` обязан лежать вне репозитория. Скрипт:

1. находит `makeappx.exe`, `makepri.exe`, `signtool.exe` в
   `C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\` (или в новейшем SDK, или в `-SdkBinDir`);
2. проверяет, что exe — PE для выбранной архитектуры (`-Arch x64` по умолчанию), что в `tauri.conf.json` нет
   `bundle.resources` / `externalBin` (MSIX несёт только exe), что картинки на месте и нужного размера;
3. собирает `<OutDir>\layout-x64` (exe + `Assets\` + манифест с вписанными через XML DOM `Identity`:
   версия из `tauri.conf.json` как `a.b.c.0`, Publisher, Name, архитектура);
4. строит `resources.pri` (`makepri`), чтобы `Assets\Square44x44Logo.png` и другие ссылки манифеста
   разрешались в файлы нужного масштаба;
5. `makeappx pack /h SHA256 /d <layout> /p <out>.msix`;
6. читает `AppxManifest.xml` из готового `.msix`; если в `<Properties>` нет ровно одного
   `<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>`, `uap17` не указан в `IgnorableNamespaces` или
   `MaxVersionTested` ниже 10.0.26100.0, удаляет пакет и падает (D143: обновление из Store не должно обрывать идущую
   запись);
7. канал Test: создаёт временный самоподписанный сертификат `CN=Oxford Construction LLC TEST` в
   `Cert:\CurrentUser\My` (ключ неэкспортируемый), подписывает `signtool sign /fd SHA256 /sha1 <отпечаток> /s My`,
   кладёт рядом только публичную часть (`.cer`) и **всегда** удаляет сертификат вместе с ключом в блоке
   `finally` (проверяет, что контейнера ключа больше нет). PFX не создаётся, в Root / TrustedPeople и в хранилища
   LocalMachine ничего не добавляется;
8. печатает `MSIX BUILT <полный путь>.msix <размер> bytes` (или `MSIX BUILD FAILED: …` и код 1).

**Только для тестов (канал C):** такой MSIX подписан одноразовым сертификатом, которого больше нет; каждая
сборка — новый сертификат. Чтобы поставить его на машину тестера, администратор этой машины сам
импортирует `.cer` этой сборки в `Cert:\LocalMachine\TrustedPeople` (это изменение настроек безопасности —
ручной шаг человека, скрипты его не делают) и ставит `Add-AppxPackage <файл>.msix`. Без доверия к
сертификату на машине с режимом разработчика можно зарегистрировать распакованный layout:
`Add-AppxPackage -Register <OutDir>\layout-x64\AppxManifest.xml`.

Канал B (Store): `-Channel Store -IdentityName <Name> -Publisher <CN=…>` — значения со страницы Product
identity в Partner Center. Пакет не подписывается: Store подписывает его сам после сертификации.

Особенности MSIX, которые надо помнить: записи HKCU изнутри пакета виртуализуются (поэтому deep link
`ironmemo` и автозапуск объявлены в манифесте; автозапуск `Enabled="false"`); удаление пакета стирает его
AppData; апдейтер приложения в MSIX выключен (обновляет Store); `MinVersion` = Windows 11 (10.0.22000.0),
потому что MSIX не может нести установщик WebView2, а в Windows 11 он встроен.
На Windows 11 24H2 и новее обновление из Store ждёт, пока программа закроется
(`<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>`, D143); обязательные обновления Windows и перезагрузка
закрывают её всё равно. `MaxVersionTested` не опускать ниже 10.0.26100.0: тогда Windows молча пропускает этот элемент.

Картинки: `python -I packaging/msix/make-assets.py` перегенерирует `Assets\` из иконки 1024 px;
`--check` сравнивает с закоммиченными по пикселям и падает, если они устарели. PNG закоммичены, поэтому
скрипту сборки и CI Python не нужен.

## 3. Тест тихой установки

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging/tests/silent-install-test.ps1
```

Берёт новейший `target\release\bundle\nsis\*-setup.exe`, записывает состояние ДО и **прерывается, ничего не
меняя**, если найдёт установку или её части (папку установки, ключ удаления, запись удаления с тем же
DisplayName в HKCU/HKLM, ключ `HKCU\Software\Oxford Construction LLC\IronMemo Recorder`, ключ схемы
`ironmemo`, ярлыки, значение автозапуска, которое удалятор стирает по имени). Дальше: `setup.exe /S` в Job
Object → ожидание по дескриптору → запуск установленного exe с `IRONMEMO_DATA_DIR` (по умолчанию
`D:\CLAUDE PROJECT\Temp\ironmemo-win\silent-install-data`) и `WEBVIEW2_USER_DATA_FOLDER` внутри неё, с
`IRONMEMO_TEST_MODE=1` и файлом-меткой `.ironmemo-test-data` в этой папке (без них выпускная сборка папку не
берёт, D130) →
PID жив все 10 с (`-AliveSeconds`, как в TEST.md §6) → контроль пробы Restart Manager (пока приложение работает,
она обязана показать его PID) → остановка `TerminateProcess` по сохранённому дескриптору (никогда по имени образа) →
тест закрывает свои дескрипторы и ждёт, пока Restart Manager 10 проверок подряд (5 с) не видит ни одного процесса,
держащего exe, и пишет в журнал, кто держал (удалятор Tauri делает тот же запрос и в тихом режиме молча
прерывается, если exe открыт процессом, который он закрыть не вправе, — например службой Windows «Inventory and
Compatibility Appraisal», решение D22) → `uninstall.exe /S` в Job Object (job дожидается и копии удалятора `Un.exe`,
которую NSIS запускает из TEMP; тест пишет код выхода каждого процесса, ненулевой код копии — провал) → проверка,
что папка, ключ удаления, ключ схемы и ярлыки исчезли → удаление только того, что создал сам тест. Журнал шагов —
`silent-install-last.log` рядом с папкой данных.
Итог — строка `SILENT INSTALL OK` (или `SILENT INSTALL FAILED` / `ABORTED` с причинами и кодом 1).
`/DELETEAPPDATA` тест не передаёт, чтобы удалятор не стёр папки `%APPDATA%\com.ironmemo.recorder` /
`%LOCALAPPDATA%\com.ironmemo.recorder`, которые тест не создавал; в `%APPDATA%` тест не заглядывает.

Хук установщика (D23): каждый запуск `setup.exe` и `uninstall.exe` тест делает с переменной
`IRONMEMO_NSIS_HOOK_LOG=<папка работы>\nsis-hook-<шаг>.log`; хук дописывает туда строку на каждую проверку Restart
Manager и строку с решением, тест переносит их в журнал (`hook trace +<мс> ms: ...`) и падает, если запуск не оставил
ни строки (установщик собран без хука). Пока работает установщик или удалятор, тест сам Restart Manager не спрашивает:
такой запрос на мгновение открывает exe в спрашивающем процессе, и хук увидел бы держателем сам тест. Ключ
`-NoFreeExeWait` запускает удалятор сразу после остановки приложения, без ожидания свободного exe;
`-ReinstallRightAfterStop` перед этим ещё раз запускает тот же `setup.exe /S` поверх установленной копии (так идёт
обновление); `-StartDelayMs` сдвигает этот первый запуск на заданные миллисекунды, чтобы первая проверка хука пришлась
на чтение exe службой. Строка `hook check` говорит по журналу, переждал ли хук процесс другой учётной записи
(`the hook waited the reader out`), не понадобился ли он (`not exercised`) или что ещё видно в журнале. Ворота
запускают тест без этих ключей.

## 4. CI: `.github/workflows/release-windows.yml`

Запуск: вручную (`workflow_dispatch`) или push тега `v*`. Все задания — `windows-latest` (Windows Server 2025; NSIS
в образе нет, Tauri скачивает его сам). Права по умолчанию `contents: read`, `contents: write` — только у `publish`.
Actions закреплены полными SHA коммитов, pip ставит пакеты только с `--require-hashes`, npm — только
`npm ci --ignore-scripts`, кэшей нет. Как запускать, кто одобряет окружение, какой ruleset защищает теги и что
остаётся риском — в `PACKAGING.md` §6.

| Задание | Что делает |
|---|---|
| `checks` | `cargo fmt --check` через гейт `check-fmt` (замороженные файлы контракта сохраняют свою вёрстку, D49), `cargo clippy -D warnings`, `cargo test --workspace --locked`, сборка UI, гейты: `check-ipc-sync --handlers`, `check-freeze`, `check-os-agnostic`, `verify-workspace`, `verify-layout`, `scan-trackers`, `scan-token-logging`, `check-msix-manifest`, `scan-placeholders`, `scan-secrets`; PyYAML из `.github/requirements/workflow-oracle.txt` и `check-workflow` вместе с контрольными workflow |
| `build` (без секретов) | `npm ci --ignore-scripts`; `tauri build --no-bundle`; exe приложения — артефакт `app-exe-<версия>` (7 дней: столько `sign` может ждать одобрения) с SHA-256 в выходах задания; `tauri bundle --no-sign` NSIS + MSI; тестовый MSIX (канал C) и, если заданы переменные Partner Center, Store-MSIX (канал B); `verify-artifacts`; набор помечается как неподписанный (`_UNSIGNED` в именах, `UNSIGNED-README.txt`, `SHA256SUMS.txt`) и выкладывается как `ironmemo-recorder-windows-<версия>-unsigned` (30 дней); тест тихой установки на чистом раннере |
| `signing-tools` (без секретов; только теги и только для Azure) | `cargo install artifact-signing-cli --version 0.12.0 --locked` на отдельном раннере; exe — артефакт, SHA-256 — выход задания |
| `sign` (окружение `release-windows`, только теги `v*`) | план подписи (есть ли секреты, без их значений); без метода — дальше ничего; иначе закреплённый Rust (только для `cargo metadata` и `rustc -vV`), Tauri CLI из корневого lock-файла, exe из `build` по artifact id со сверкой SHA-256, `artifact-signing-cli` из `signing-tools` (Azure) со сверкой SHA-256; проверка, что отслеживаемые файлы не изменились; подготовка подписи отдельным шагом для Azure или для PFX; `tauri bundle` NSIS + MSI с подписью (exe внутри подписывается до упаковки, `.sig` пишутся после подписи установщиков); импортированный сертификат сразу удаляется; `ci-signing.ps1 -Verify`; `SHA256SUMS.txt`; артефакт `ironmemo-recorder-windows-<версия>-signed` |
| `publish` (только теги `v*` и только при подписанном наборе) | скачивает набор `sign` по artifact id, сверяет `SHA256SUMS.txt` и подписи Authenticode, создаёт черновик GitHub Release |

Без ключей подписи запуск зелёный: результат — артефакт `...-unsigned`, `sign` останавливается после плана,
`publish` пропускается; ничего неподписанного не публикуется (`PACKAGING.md` §6.3).

Секреты и переменные (всё необязательно; без них выпуск неподписан и не публикуется):

| Имя | Тип | Зачем |
|---|---|---|
| `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` | секреты окружения `release-windows` | Azure Artifact Signing (Basic $9.99 в месяц) через `artifact-signing-cli` в `signCommand` |
| `ARTIFACT_SIGNING_ENDPOINT`, `ARTIFACT_SIGNING_ACCOUNT`, `ARTIFACT_SIGNING_PROFILE` | переменные репозитория | адрес, аккаунт и профиль сертификата Artifact Signing (условие `signing-tools` видит только переменные репозитория) |
| `WINDOWS_CERTIFICATE_PFX_BASE64`, `WINDOWS_CERTIFICATE_PASSWORD` | секреты окружения | OV-сертификат файлом .pfx (такие выдавали до 2023-06-01; новые OV-ключи живут в железе или облачном HSM) |
| `WINDOWS_TIMESTAMP_URL` | переменная | RFC 3161 TSA для PFX-пути (по умолчанию `http://timestamp.digicert.com`) |
| `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | секреты окружения | подпись артефактов апдейтера (`.sig`); ключ живёт только здесь, никогда на рабочем ПК |
| `TAURI_UPDATER_PUBKEY` | переменная | открытый ключ к `TAURI_SIGNING_PRIVATE_KEY` (содержимое `.pub`); без него план подписи падает, если задан закрытый ключ |
| `MSIX_STORE_IDENTITY_NAME`, `MSIX_STORE_PUBLISHER` | переменные репозитория | Identity из Partner Center для Store-MSIX |

EV-сертификат не нужен: с 2024 года он не даёт преимущества в SmartScreen; варианты — OV Authenticode или
Azure Artifact Signing.

Ограничение GitHub для закрытого репозитория: окружения и rulesets есть на Pro, Team и Enterprise Cloud, а required
reviewers — только на Enterprise Cloud; на Free нет ни того, ни другого (подробно и с точными настройками —
`PACKAGING.md` §6.5). Варианты (docs/04 §15): отдельный публичный репозиторий релизов; GitHub Enterprise; закрытый
репозиторий с ruleset на теги `v*` и минимумом коллабораторов.

Файлы в `SHA256SUMS.txt` и в релизе переименованы без пробелов (`IronMemo-Recorder_<версия>_x64-setup.exe`),
потому что GitHub всё равно заменяет пробелы в именах файлов релиза. `SHA256SUMS.txt` пишется с переводами строк LF,
поэтому подходит и `sha256sum -c`.

## 5. Известные проблемы и непроверенное

1. **Kaspersky на этом ПК блокирует release-сборку.** Сборочные скрипты `tauri-runtime` и
   `tauri-runtime-wry`, слинкованные с профилем release (`strip = true`, без debug-assertions), антивирус удаляет
   или не даёт запустить (`os error 5`, повтор не помогает). Обход без изменения настроек антивируса — три
   переменные `CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_*` из п. 1: они меняют только сборку build-скриптов и
   proc-macro, а сам exe собирается прежним release-профилем. Постоянное решение — секция
   `[profile.release.build-override]` (`strip = false`, `debug-assertions = true`, `overflow-checks = true`) в
   корневом `Cargo.toml` (файл ведёт драйвер). В CI антивируса нет, переменные не нужны.
2. Работает ли deep link `ironmemo://…` внутри MSIX через argv (как в NSIS/MSI), не проверено: манифест
   объявляет `uap:Protocol`, а передача URL в командную строку упакованного full-trust приложения
   документацией Microsoft явно описана только для `uap3:Protocol Parameters="&quot;%1&quot;"`. Проверить на
   канале C; если URL не приходит, перейти на `uap3:Protocol` (сейчас гейт требует именно `uap:Protocol`).
3. Workflow ни разу не запускался на GitHub (это платно, ключей подписи ещё нет). Проверено на этом ПК: оракул
   `check-workflow.py` (`WORKFLOW VERIFIED (5 jobs, secrets only in: sign)`, 37 контрольных workflow падают каждый
   со своим правилом), actionlint 1.7.12, 15 проверок режимов `ci-signing.ps1` с фиктивными значениями, `-Verify` на
   неподписанном локальном bundle (отрицательный контроль: NotSigned) и 17 проверок тестового скрипта для распаковки
   exe из MSI и проверки `.sig` на синтетических подписях. Подпись настоящим сертификатом, Azure Artifact Signing,
   скачивание артефактов между заданиями и одобрение окружения не проверены.
4. Установщики, собранные в этом листе, содержат каркас приложения (скрытое главное окно без логики);
   драйвер пересоберёт их после интеграции теми же командами.

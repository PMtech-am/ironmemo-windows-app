# PACKAGING — как собираем и распространяем

Решение по умолчанию (развилка F1): NSIS `setup.exe` + MSI из `tauri build`; заготовка Store MSIX через
`makeappx` и самоподписанный тестовый MSIX. `tauri build` **не** собирает MSIX — это отдельный путь.

## 1. Каналы

| Канал | Что | Обновления | Подпись | Статус |
|---|---|---|---|---|
| A | Store-листинг нашего EXE/MSI (политика Store 10.2.9: автономный тихий подписанный установщик по версионному URL) | updater приложения | Authenticode обязательно | после подписи |
| B | Store MSIX (makeappx, ручной `AppxManifest.xml`) | только Store, updater выключен | подписывает Store | заготовка |
| C | самоподписанный MSIX (`CN=Oxford Construction LLC TEST`) для внутренней беты | вручную | тестовый сертификат (машины тестеров должны ему доверять) | собираем локально |
| D | NSIS и MSI в GitHub Releases закрытого репозитория (ответ 36) | updater, когда его подключат (§4) | обязательно: CI публикует только подписанный набор, черновиком | CI готов (§6), на GitHub не запускался |

EV-сертификат не нужен: с 2024 года он не даёт бонуса в SmartScreen. Варианты подписи — OV Authenticode или
Azure Artifact Signing (бывш. Trusted Signing).

## 2. Локальная сборка (этот ПК)

```powershell
npm run tauri build
```

- Корневой `package.json` вызывает `@tauri-apps/cli` 2.13.1 (из npm: `cargo install tauri-cli` здесь блокирует
  антивирус). `beforeBuildCommand` собирает `ui` (`npm run build` в `ui/`).
- Результат: `target\release\bundle\nsis\IronMemo Recorder_<версия>_x64-setup.exe` и
  `target\release\bundle\msi\IronMemo Recorder_<версия>_x64_en-US.msi`.
- MSI требует компонент Windows VBSCRIPT и WiX 3.14 (Tauri скачивает WiX и NSIS в кэш при первой сборке).
- Конфигурация: `src-tauri/tauri.conf.json` (приложение) + `src-tauri/tauri.windows.conf.json` (только
  `bundle.windows`: `nsis.installMode = currentUser`, `webviewInstallMode`, язык WiX, хуки установщика NSIS `installerHooks`; подписи там нет, она только в CI).
- `bundle.publisher = "Oxford Construction LLC"` ≠ `productName` (развилка F4).

### Тихая установка и удаление (для ИТ и тестов)

| Пакет | Установка | Удаление |
|---|---|---|
| NSIS | `"IronMemo Recorder_<v>_x64-setup.exe" /S` (на пользователя) | `"%LOCALAPPDATA%\IronMemo Recorder\uninstall.exe" /S` |
| MSI | `msiexec /i "IronMemo Recorder_<v>_x64_en-US.msi" /quiet /norestart` | `msiexec /x "<тот же msi>" /quiet /norestart` |

## 3. MSIX (каналы B и C)

- Шаблон `packaging/msix/AppxManifest.xml`: `Identity` (Name, Publisher = CN сертификата, Version `x.y.z.0`),
  `TargetDeviceFamily Windows.Desktop`, приложение `EntryPoint="Windows.FullTrustApplication"`,
  расширения `uap:Protocol Name="ironmemo"` (deep link) и `desktop:StartupTask` (выключен; в MSIX записи HKCU
  виртуализуются, поэтому deep link и автозапуск — только через манифест).
- Порядок в `<Capabilities>`: сначала `<rescap:Capability Name="runFullTrust" />`, затем
  `<DeviceCapability Name="microphone" />`.
- В `<Properties>`: `<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>` (D143); `uap17` объявлен в `<Package>` и
  указан в `IgnorableNamespaces`. На Windows 11 24H2 (сборка 26100) и новее обновление из Store ждёт, пока программа
  закроется или ПК перезагрузится, и не обрывает запись; обязательные обновления Windows и перезагрузка закрывают её
  всё равно; Windows 11 до 24H2 элемент пропускает. `MaxVersionTested` — не ниже 10.0.26100.0: ниже Windows считает
  uap17 неприменимым и молча пропускает элемент. Это проверяют ворота `scripts/gates/check-msix-manifest.mjs` и сам
  `build-msix.ps1` (читает манифест из готового пакета и не оставляет пакет без элемента).
- Скрипт `packaging/msix/build-msix.ps1`: собрать staging из `target\release` + иконки `Square*Logo.png`,
  `StoreLogo.png` → `makepri` (`resources.pri`) → `makeappx pack /h SHA256 /d <staging> /p <out>.msix` → проверка `AppxManifest.xml` внутри пакета (D143) → для
  канала C подпись `signtool sign /fd SHA256 /sha1 <отпечаток> /s My` тестовым сертификатом (`/tr <TSA> /td SHA256`
  только с `-TimestampUrl`). Сертификат одноразовый: `New-SelfSignedCertificate` создаёт его в
  `Cert:\CurrentUser\My` с неэкспортируемым ключом (`-KeyExportPolicy NonExportable`). Рядом с пакетом
  выгружается только открытая часть, `.cer` без закрытого ключа (чтобы администратор тестера мог доверять этой
  сборке); сам сертификат вместе с закрытым ключом скрипт всегда удаляет в блоке `finally`. Файл `.pfx` не
  создаётся, пароль не нужен, в Root, TrustedPeople и хранилища LocalMachine ничего не добавляется; `-OutDir`
  должен быть вне репозитория (D113).
- Проверка на этом ПК без изменения доверия к сертификатам: режим разработчика включён → регистрация
  распакованного пакета `Add-AppxPackage -Register <staging>\AppxManifest.xml`. Установка подписанного
  `.msix` требует доверия тестовому сертификату в `LocalMachine\TrustedPeople` — это изменение настроек
  безопасности, делает человек (ручной шаг).
- MSIX: updater выключен; удаление пакета стирает данные приложения (журнал SQLite) — предупредить в описании.
- WebView2: на Windows 11 предустановлен; MSIX не может нести Evergreen-установщик.
- App Capability Justification для `runFullTrust` и `microphone` — в `docs/ms-store-submission-pack.md`.

## 4. Обновления

Плагин updater в приложение пока не подключён: в `src-tauri/Cargo.toml` нет `tauri-plugin-updater`, в
`src-tauri/tauri.conf.json` нет раздела `plugins.updater`. CI заранее готовит подписанные артефакты для него: если в
окружении `release-windows` есть секрет `TAURI_SIGNING_PRIVATE_KEY`, а в переменной `TAURI_UPDATER_PUBKEY` лежит его
открытый ключ (содержимое `.pub`, которое написал `tauri signer generate`), `packaging/nsis/ci-signing.ps1 -Method`
включает `bundle.createUpdaterArtifacts` и `plugins.updater.pubkey` в merge-конфиге шага `tauri bundle`, и Tauri CLI
пишет `.sig` рядом с подписанными установщиками. Без открытого ключа `tauri bundle` отказывается писать `.sig`
(«plugins > updater doesn't exist»), поэтому план подписи в таком случае сразу падает с понятным сообщением.
Локальные сборки и MSIX — без updater. `TAURI_SIGNING_PRIVATE_KEY` никогда не попадает на этот ПК и в логи.

## 5. Подпись

Подписывает только задание `sign` в CI и только когда в окружении `release-windows` есть секреты одного из методов:
Azure Artifact Signing (`artifact-signing-cli` через `bundle.windows.signCommand`) или PFX-сертификат
(`signtool sign /fd SHA256 /tr <RFC 3161 TSA> /td SHA256` по отпечатку из хранилища пользователя);
`ci-signing.ps1 -Plan` берёт первый полный метод. Подпись настраивается до `tauri bundle` (merge-конфиг `--config`):
Tauri подписывает exe приложения до того, как NSIS и WiX его упакуют, затем плагины NSIS, деинсталлятор, установщик
и MSI, все с отметкой времени. Подписать готовые установщики потом нельзя: exe внутри остался бы неподписанным (Smart
App Control и EDR оценивают установленный exe, а не только установщик), а `.sig` апдейтера покрывал бы уже другие
байты. Сертификаты с 2026-03-01 живут не больше 460 дней.

## 6. CI

`.github/workflows/release-windows.yml`, только раннеры `windows-latest` (GitHub-hosted, новая машина на каждое
задание). Запуск: вручную (`workflow_dispatch`) или push тега `v*`. Права по умолчанию `contents: read`. Решение по
ответу 36 (2026-12-26) закрывает открытый вопрос 36 из D110: сборка идёт без единого секрета, подписывает отдельное
задание, к секретам допускает окружение.

### 6.1. Задания

| Задание | Секреты | Что делает |
|---|---|---|
| `checks` | нет | fmt, clippy, тесты, сборка UI, гейты контракта, `scan-secrets`, оракул workflow и его контрольные workflow |
| `build` | нет | компилирует один раз (`tauri build --no-bundle`); exe приложения — артефакт `app-exe-<версия>` (7 дней: столько `sign` может ждать одобрения), его SHA-256 и artifact id — выходы задания; `tauri bundle --no-sign` (NSIS + MSI), тестовый MSIX (канал C) и Store-MSIX (канал B, если заданы переменные Partner Center); помечает набор как неподписанный и выкладывает `ironmemo-recorder-windows-<версия>-unsigned` (30 дней); тест тихой установки |
| `signing-tools` | нет | только для Azure Artifact Signing и только на тегах: `cargo install artifact-signing-cli --version 0.12.0 --locked` на отдельном раннере, чтобы дерево крейтов (build-скрипты, proc-macro) никогда не работало рядом с секретами; exe — артефакт, SHA-256 — выход задания |
| `sign` | да, единственное | только теги `v*` и окружение `release-windows`; ничего не компилирует: закреплённый Rust (Tauri CLI вызывает только `cargo metadata --no-deps` и `rustc -vV`), Tauri CLI из корневого lock-файла, exe из `build` по artifact id со сверкой SHA-256; подписывает один шаг — `tauri bundle` (для PFX перед ним отдельный шаг импортирует сертификат и видит только секреты PFX); затем `ci-signing.ps1 -Verify`, `SHA256SUMS.txt` и загрузка `ironmemo-recorder-windows-<версия>-signed` |
| `publish` | только `github.token` | только теги `v*` и только если `sign` выложил подписанный набор: скачивает его по artifact id, сверяет `SHA256SUMS.txt` с хешем, который передал `sign`, и подписи Authenticode, создаёт черновик релиза (`gh release create --draft --verify-tag`); единственное задание с `contents: write` |

Порядок секретов внутри `sign` (D110 сохранён): план видит только флаги «секрет есть/нет»; подготовка Azure не
получает значений секретов; подготовка PFX получает только секреты PFX и импортирует сертификат в
`Cert:\CurrentUser\My`; ключ апдейтера и учётные данные Azure есть только у шага `tauri bundle`, и только когда они
нужны по плану; перед первым шагом со значением секрета задание падает, если отслеживаемые файлы изменились после
checkout; импортированный сертификат удаляется сразу после `tauri bundle`, даже после ошибки.

### 6.2. Exe подписан до упаковки, `.sig` — по финальным байтам

- `build` компилирует один раз и до `tauri bundle` снимает SHA-256 с `target/release/ironmemo-recorder.exe`
  (bundle на время вписывает в exe тип пакета и потом возвращает исходные байты).
- `sign` скачивает этот exe по artifact id (download-artifact сверяет digest артефакта), сравнивает SHA-256 с
  выходом `build` и проверяет, что exe ещё не подписан. Затем `tauri bundle --config <merge-конфиг>` с подписью: для
  каждого типа установщика Tauri вписывает тип пакета, подписывает exe, упаковывает NSIS или MSI, подписывает
  установщик и возвращает неподписанную копию exe; после всех пакетов Tauri CLI пишет `.sig` (tauri-cli 2.13.1:
  `sign_updaters` идёт после `bundle_project`).
- `ci-signing.ps1 -Verify` проверяет результат по байтам, без секретов: оба установщика Valid, с отметкой времени и
  одним издателем (subject сертификата: по Microsoft Learn, «Artifact Signing certificate management», сертификаты
  Azure Artifact Signing обновляются ежедневно и живут 72 часа, поэтому отпечатки установщиков и exe могут
  различаться — это пишется в лог, а другой издатель роняет задание); exe внутри NSIS (распаковка 7-Zip из образа
  раннера) и внутри MSI (кабинет читается через Windows Installer API только на чтение и распаковывается
  `expand.exe`, ничего не устанавливается) подписан тем же издателем и с отметкой времени; остальные PE-файлы
  перечисляются, неподписанный даёт предупреждение; каждый
  `.sig` сделан ключом с key id из `TAURI_UPDATER_PUBKEY`, его trusted comment называет этот установщик и версию, и он
  записан после последнего изменения установщика. Любое расхождение — задание падает до загрузки набора.
- Неподписанные установщики из `build` — другие файлы (тот же exe без подписи). Их не подписывают задним числом и не
  публикуют.

### 6.3. Без ключей подписи

Первый запуск почти наверняка будет без ключей, и он всё равно зелёный:

- `build` всегда выкладывает `ironmemo-recorder-windows-<версия>-unsigned`: `*_x64-setup_UNSIGNED.exe`,
  `*_x64_en-US_UNSIGNED.msi`, тестовый MSIX с `.cer`, `UNSIGNED-README.txt` и `SHA256SUMS.txt` (строки с LF:
  подходят и `sha256sum -c SHA256SUMS.txt`, и `Get-FileHash <файл> -Algorithm SHA256`). Шаг разметки падает, если у
  установщиков вдруг есть подпись или рядом лежат `.sig`.
- На теге `sign` запускается, план не находит полного метода (`method=none`), остальные шаги пропускаются,
  `signed=false`; `publish` пропускается. На ручном запуске с ветки `sign` и `publish` не запускаются вообще.
- Решение: без подписи не публикуется ничего, ни релиз, ни черновик. Отброшенный вариант — черновик с пометкой
  «unsigned»: его легко опубликовать по ошибке, а у неподписанных файлов нет `.sig` для updater. Правило держит
  оракул: `PUBLISH_ONLY_SIGNED` (publish зависит только от `sign`, запускается только при
  `needs.sign.outputs.signed == 'true'` и скачивает только артефакт `sign`) и `UNSIGNED_MARKED`; сам `publish`
  ещё раз отказывается от файлов с `UNSIGNED` в имени и без действительной подписи.

### 6.4. Как запустить

1. Первый запуск, без ключей: GitHub → Actions → release-windows → Run workflow → ветка `main` (это
   `workflow_dispatch`). Дождаться зелёного запуска, скачать артефакт `...-unsigned`, сверить `SHA256SUMS.txt`.
2. Выпуск: версия `a.b.c` одинакова в `Cargo.toml` (`workspace.package.version`) и `src-tauri/tauri.conf.json`
   (задание `build` сверяет её с тегом). Тег на проверенном коммите: `git tag va.b.c <sha>`, затем
   `git push origin va.b.c` — это может только тот, у кого есть обход ruleset (§6.5). Другой путь: Run workflow с
   уже существующим тегом в поле «Use workflow from».
3. Если у окружения есть required reviewers, задание `sign` ждёт: в запуске нажать Review deployments, отметить
   `release-windows`, Approve and deploy.
4. После зелёного `publish` открыть черновик релиза, проверить файлы и `SHA256SUMS.txt`, нажать Publish release.

Каждый запуск расходует минуты Windows-раннеров приватного репозитория (сверх включённых в тариф — платно); на
теге работают до пяти заданий.

### 6.5. Кто одобряет и что настроить в GitHub (делает владелец репозитория)

Что даёт тариф GitHub в приватном репозитории (документация GitHub, проверено 2026-12-26):

| Тариф | Environment, секреты окружения, правило веток и тегов | Required reviewers, wait timer, запрет обхода для администраторов | Rulesets |
|---|---|---|---|
| Free | нет | нет | нет |
| Pro, Team | да | нет (только в публичных репозиториях) | да |
| Enterprise Cloud | да | да | да |

Кто одобряет: required reviewers окружения `release-windows` — владелец репозитория и ещё один человек с доступом
(до шести). Включённый «Prevent self-review» не даёт тому, кто запустил выпуск (поставил тег), одобрить его самому;
включать его, только если reviewers двое и больше, иначе одобрить будет некому. Репозиторий закрытый (ответ 36),
поэтому reviewers доступны только на GitHub Enterprise Cloud. На Pro и Team одобрение человека — это право создать
тег `v*`: его даёт только обход ruleset (роль Repository admin), а окружение пускает к секретам только теги `v*`.
На Free нет ни окружений, ни rulesets: туда секреты подписи не класть, выпуск останется неподписанным.
Как ведёт себя задание с `environment` в приватном репозитории на Free, я не проверял.

Окружение: Settings → Environments → New environment → имя `release-windows`:
- Deployment branches and tags → Selected branches and tags → Add deployment branch or tag rule → Ref type: Tag,
  Name pattern: `v*`;
- Required reviewers (Enterprise Cloud): владелец и второй человек; Prevent self-review — по правилу выше;
- «Allow administrators to bypass configured protection rules» — выключить (где опция есть);
- Environment secrets — секреты из таблицы §6.6.

Ruleset для тегов выпуска: Settings → Rules → Rulesets → New ruleset → New tag ruleset:
- Ruleset name: `release-tags`; Enforcement status: Active;
- Bypass list: Add bypass → Repository admin;
- Target tags: Add target → Include by pattern → `v*`;
- Rules: Restrict creations, Restrict updates, Restrict deletions, Block force pushes — включить; остальные
  правила не трогать; Create.

Ещё: Settings → Actions → General → Workflow permissions: «Read repository contents and packages permissions»
(`contents: write` задание `publish` запрашивает само). Переменные `ARTIFACT_SIGNING_*` и `MSIX_STORE_*` —
переменные репозитория (Settings → Secrets and variables → Actions → Variables): условие задания `signing-tools` и
шаг Store-MSIX в `build` видят только их, а не переменные окружения.

### 6.6. Секреты и переменные

| Имя | Тип и место | Зачем |
|---|---|---|
| `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` | секреты окружения `release-windows` | Azure Artifact Signing через `artifact-signing-cli` в `signCommand` |
| `ARTIFACT_SIGNING_ENDPOINT`, `ARTIFACT_SIGNING_ACCOUNT`, `ARTIFACT_SIGNING_PROFILE` | переменные репозитория | адрес (например `https://eus.codesigning.azure.net`), аккаунт и профиль сертификата |
| `WINDOWS_CERTIFICATE_PFX_BASE64`, `WINDOWS_CERTIFICATE_PASSWORD` | секреты окружения | OV-сертификат файлом .pfx (такие выдавали до 2023-06-01; новые ключи OV живут в железе или облачном HSM) |
| `WINDOWS_TIMESTAMP_URL` | переменная | RFC 3161 TSA для PFX (по умолчанию `http://timestamp.digicert.com`) |
| `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | секреты окружения | подпись `.sig` апдейтера; ключ живёт только здесь |
| `TAURI_UPDATER_PUBKEY` | переменная | открытый ключ к `TAURI_SIGNING_PRIVATE_KEY` (содержимое `.pub`); обязателен, если задан закрытый ключ |
| `MSIX_STORE_IDENTITY_NAME`, `MSIX_STORE_PUBLISHER` | переменные репозитория | Identity из Partner Center для Store-MSIX |

Все необязательны: без них выпуск собирается неподписанным и не публикуется (§6.3).

### 6.7. Цепочка поставок

- Каждый `uses:` закреплён полным SHA коммита с комментарием версии: checkout v7.0.1, setup-node v7.2.0,
  upload-artifact v7.0.2, download-artifact v8.0.2.
- pip ставит только PyYAML для оракула и только так:
  `python -m pip install --require-hashes --only-binary :all: --no-deps -r .github/requirements/workflow-oracle.txt`.
  Файл закрепляет `pyyaml==6.0.3` и sha256 всех 72 колёс, которые публикует PyPI; sdist исключён, собирать из
  исходников pip не будет.
- npm — только `npm ci --ignore-scripts` из lock-файлов. Корневой `package-lock.json` содержит только
  `@tauri-apps/cli` 2.13.1 и его платформенные пакеты, а в корневом `package.json` нет скриптов установки и
  `pretauri`/`posttauri` (правило `ROOT_LOCKFILE`), поэтому `sign` получает только Tauri CLI; дерево UI ставят только
  `checks` и `build`.
- Кэшей нет (setup-node с `package-manager-cache: false`, нет actions/cache): кэш, записанный запуском с ветки, мог бы
  попасть в сборку тега.
- Артефакты передаются между заданиями только по artifact id из выходов заданий; download-artifact сверяет digest
  (`digest-mismatch` остаётся `error`), а `sign` сверяет SHA-256 exe приложения и `artifact-signing-cli.exe`.
- NSIS 3.13 с плагинами и WiX 3.14.1 Tauri скачивает в `%LOCALAPPDATA%\tauri` и проверяет хешами, зашитыми в tauri-cli
  2.13.1 (tauri-bundler 2.11.1).

### 6.8. Оракул

`python -I scripts/gates/check-workflow.py` печатает `WORKFLOW VERIFIED (5 jobs, secrets only in: sign)` и падает с
`[ПРАВИЛО] сообщение` на каждом нарушении. Правила: `TRIGGERS`, `PERMISSIONS`, `RUNNER`, `ACTION_PINNED`,
`CHECKOUT_CREDENTIALS`, `NO_CACHE`, `PIP_HASHES`, `PIP_REQUIREMENTS`, `NPM_LOCKFILE`, `ROOT_LOCKFILE`, `JOB_LAYOUT`,
`SECRETS_OUTSIDE_SIGN`, `GITHUB_TOKEN_OUTSIDE_PUBLISH`, `SIGN_ENVIRONMENT`, `SIGN_ON_TAGS_ONLY`, `SIGN_BUILDS_CODE`,
`ARTIFACT_BY_ID`, `POST_BUNDLE_SIGNING`, `SIGNED_SET_VERIFIED`, `PUBLISH_ONLY_SIGNED`, `UNSIGNED_MARKED`,
`SECRET_IN_SCRIPT`, `SECRET_LITERAL`, правила S3 (`S3_BUILD_SECRET`, `S3_BOTH_METHODS`, `S3_UPDATER_IN_PREP`,
`S3_TREE_CHECK`), `REQUIRED_STEPS` и `S15_INSTALL_MODE` (D112); описание каждого — в начале скрипта.
`--controls scripts/gates/fixtures/workflow-controls` прогоняет базовую копию workflow (должна пройти) и 37
контрольных workflow, по одному на нарушение; каждый должен упасть ровно со своими правилами, иначе прогон падает.
Старый контроль `scripts/gates/fixtures/workflow-secrets-in-build-steps.yml` по-прежнему падает с правилами S3.
После правки workflow контрольные файлы пересоздаёт
`python -I scripts/gates/fixtures/workflow-controls/make-controls.py`.

### 6.9. Остаточный риск

1. Required reviewers в закрытом репозитории — только на Enterprise Cloud. На Pro и Team второго человека нет:
   одобрение — это право создать тег `v*`, оно у администраторов. На Free нет и этого.
2. `sign` всё ещё запускает чужой код рядом с секретами: Tauri CLI из npm (sha512 в lock-файле), а он — `cargo
   metadata` и `rustc -vV` закреплённого toolchain, makensis и WiX (хеши в CLI), signtool из Windows SDK образа или
   `artifact-signing-cli` из задания `signing-tools`; плюс образ раннера и закреплённые actions в том же задании.
   Бутстраппер WebView2 для MSI скачивается с go.microsoft.com прямо в шаге с секретами (Tauri очищает папку WiX перед
   каждой сборкой): без хеша, вкладывается в MSI как данные и на раннере не запускается.
3. Подпись удостоверяет то, что собрал `build`. Если `build` скомпрометирован (вредоносный build-скрипт крейта или
   npm-пакет UI), `sign` подпишет вредоносный exe: SHA-256 защищает только передачу. Помогают `--locked`, ревью
   изменений `Cargo.lock` и `ui/package-lock.json`, минимум коллабораторов.
4. Кто может поставить тег `v*`, тот запускает подпись с workflow и скриптами этого коммита. Что помечается тегом,
   проверяет человек.
5. Секреты долгоживущие: `AZURE_CLIENT_SECRET` (замена — OIDC federated credential: нужны azure/login,
   `id-token: write` и настройка в Azure; отдельная доработка), PFX с паролем, ключ апдейтера. Они в памяти раннера на
   время своих шагов; раннер одноразовый; импортированный сертификат удаляется сразу после `tauri bundle`.
6. Workflow ни разу не запускался на GitHub (это платно, ключей пока нет). Проверено на этом ПК: оракул и 37
   контрольных workflow, actionlint 1.7.12, режимы `ci-signing.ps1` с фиктивными значениями, `-Verify` на
   неподписанном локальном bundle (отрицательный контроль), распаковка exe из неподписанного MSI. Не проверено:
   подпись настоящим сертификатом и через Azure; распаковка NSIS через 7-Zip (на этом ПК 7-Zip нет); ставит ли
   `artifact-signing-cli` 0.12.0 отметку времени без отдельного ключа (если нет, `-Verify` остановит выпуск
   сообщением «signed without a timestamp», и в `signCommand` нужно добавить его ключ адреса TSA). Первые запуски —
   без ключей.
7. Черновик релиза видят все, у кого есть доступ на запись в репозиторий.

Варианты устройства выпуска для закрытого репозитория (отдельный публичный репозиторий релизов, GitHub Enterprise) —
в `docs/04-windows-tech-architecture.md` §15.

## 7. Версии

Одна версия в `Cargo.toml` (`workspace.package.version`) и `tauri.conf.json`; MSIX — четыре числа (`0.1.0.0`).

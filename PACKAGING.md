# PACKAGING — как собираем и распространяем

Решение по умолчанию (развилка F1): NSIS `setup.exe` + MSI из `tauri build`; заготовка Store MSIX через
`makeappx` и самоподписанный тестовый MSIX. `tauri build` **не** собирает MSIX — это отдельный путь.

## 1. Каналы

| Канал | Что | Обновления | Подпись | Статус |
|---|---|---|---|---|
| A | Store-листинг нашего EXE/MSI (политика Store 10.2.9: автономный тихий подписанный установщик по версионному URL) | updater приложения | Authenticode обязательно | после подписи |
| B | Store MSIX (makeappx, ручной `AppxManifest.xml`) | только Store, updater выключен | подписывает Store | заготовка |
| C | самоподписанный MSIX (`CN=Oxford Construction LLC TEST`) для внутренней беты | вручную | тестовый сертификат (машины тестеров должны ему доверять) | собираем локально |
| D | NSIS на GitHub Releases | updater | желательно; без подписи — предупреждения SmartScreen | собираем локально |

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
  `bundle.windows`: `nsis.installMode = currentUser`, `webviewInstallMode`, язык WiX, хук подписи).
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
- Скрипт `packaging/msix/build-msix.ps1`: собрать staging из `target\release` + иконки `Square*Logo.png`,
  `StoreLogo.png` → `makepri` (`resources.pri`) → `makeappx pack /h SHA256 /d <staging> /p <out>.msix` → для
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

Плагин updater подключается фичей `updater` и конфигом с публичным ключом только в CI (`release-windows`).
Локальные сборки и MSIX — без updater. `TAURI_SIGNING_PRIVATE_KEY` никогда не попадает на этот ПК и в логи.

## 5. Подпись

Только в CI и только если в GitHub Environment `release-windows` есть секреты: `signtool sign /fd SHA256 /tr <RFC 3161 TSA> /td SHA256`
(PFX из секрета) или Azure Artifact Signing. Сертификаты с 2026-03-01 живут не больше 460 дней.

## 6. CI

`.github/workflows/release-windows.yml`: `windows-latest`, ASCII `working-directory`, шаги: `cargo test --workspace --locked`,
`npm ci --ignore-scripts` + сборка UI, гейты контракта, `npm run tauri build`, подпись (Environment `release-windows`), MSIX
через `makeappx`, артефакты. Секреты только в Environment. Required reviewers для Environment в приватном
репозитории на тарифах Free/Pro/Team недоступны — варианты в `docs/04-windows-tech-architecture.md`.
Секреты и чужой код (D110): сборка Cargo и Vite и установка `artifact-signing-cli` идут в шагах без секретов; план
подписи видит только, заданы ли секреты (true/false); подготовка Azure и PFX — разные шаги; ключ апдейтера
`TAURI_SIGNING_PRIVATE_KEY` есть только у шага `tauri bundle`; перед первым шагом с секретами задание падает, если
отслеживаемые файлы изменились после checkout. Это порядок шагов, а не изоляция: отдельное задание подписи ещё не
сделано. Правила проверяет `scripts/gates/check-workflow.py` (контроль
`scripts/gates/fixtures/workflow-secrets-in-build-steps.yml` даёт FAIL).

## 7. Версии

Одна версия в `Cargo.toml` (`workspace.package.version`) и `tauri.conf.json`; MSIX — четыре числа (`0.1.0.0`).

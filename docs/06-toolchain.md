# 06. Тулчейн: диагностика, установка, развилки (2026-12-23)

Этап 6 мастер-промта. Диагностика одной командой, что установлено и зачем, и не больше пяти развилок с
дефолтами. Под автопилотом развилки решены дефолтами и записаны в `QUESTIONS.md` (F1–F5) — основатель может
поменять любую.

## 1. Диагностика одной командой

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\diagnose-toolchain.ps1
```

Скрипт `scripts/diagnose-toolchain.ps1` читает только версии и пути (никаких секретов) и печатает таблицу
и строку `DIAGNOSIS DONE: N checks, missing: …`. Вывод на этом ПК 23.12.2026:

| Инструмент | Статус | Версия | Где / примечание |
|---|---|---|---|
| Windows build | OK | build 26300.9711 (реестр пишет «Windows 10 Home» — известная особенность Windows 11; в коде опираемся только на номер сборки) | process loopback официально с 20348 |
| Developer Mode | ON | — | нужен только для регистрации распакованного MSIX без сертификата |
| rustc / cargo | OK | 1.100.1 (2026-11-25 / 2026-11-05) | `C:\Users\user\.cargo\bin` |
| rustup default | OK | stable-x86_64-pc-windows-msvc | — |
| tauri-cli | OK через npm | 2.13.1 (`@tauri-apps/cli`) | `cargo install tauri-cli` заблокирован антивирусом (см. §3) |
| node / npm / pnpm | OK | v24.16.0 / 12.0.2 / 12.10.1 | — |
| git | OK | 2.54.0.windows.1 | — |
| gh (GitHub CLI) | нет | — | опционально: удалённого репозитория пока нет |
| python | OK | 3.12.10 | скрипты гейтов, Playwright |
| vcpkg | нет | — | не нужен: Opus — чистый Rust (`unsafe-libopus`) |
| MSVC `cl.exe` | OK | 14.44.35207 | `D:\BuildTools2022\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64\cl.exe` |
| CMake (из VS) | OK | 3.31.6-msvc6 (не 4.x) | нужен только запасному крейту `opus` |
| CMake (PATH) | нет в PATH | — | так и задумано |
| `makeappx.exe` / `signtool.exe` | OK | SDK 10.0.26100.0 | `C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\` |
| WebView2 runtime | OK | 159.0.4402.78 | Evergreen |
| кэш бандлера Tauri | пуст | — | первая сборка скачает NSIS и WiX |

## 2. Что установлено (и когда)

| Что | Как | Когда | Зачем |
|---|---|---|---|
| Visual Studio 2022 Build Tools 17.14 (C++ workload, MSVC 14.44) | winget, папка `D:\BuildTools2022` (на C: мало места), UAC подтверждён у ПК | 23.12.2026 | компилятор и линкер для Rust MSVC |
| Windows SDK 10.0.26100 | вместе с Build Tools | 23.12.2026 | `makeappx`, `signtool`, заголовки WASAPI |
| Rust stable MSVC (rustup 1.29.3) | winget Rustlang.Rustup | 23.12.2026 | ядро приложения |
| `@tauri-apps/cli` 2.13.1 | npm (кэш npm на D:) | 23.12.2026 | сборка NSIS/MSI (`tauri build`) |
| Playwright Chromium (headless) | был установлен | — | гейт кликабельного прототипа |
| Не ставили: gh, vcpkg, отдельный CMake, clang | — | — | не нужны для MVP (gh — когда появится удалённый репозиторий) |

Проверка компиляции крейтов на этом MSVC (спайк `D:\CLAUDE PROJECT\Temp\ironmemo-win\spike\`, результаты в
`spike-results-claude.md`): `unsafe-libopus` 0.2.0, `opus` 0.3.1 (с CMake 3.31), `earshot` 2.0.0, `webrtc-vad`
0.4.0, `rusqlite` 0.44.0 (SQLite 3.55.0), `ogg` 0.9.2, `keyring` 3.6.3, `rubato` 5.1.1, `wasapi` 0.28.0,
`realfft` 3.5.1, `windows` 0.62.2 — все собрались и отработали.

## 3. Находки окружения (важно для сборки и для ИТ/EDR)

1. **Антивирус удаляет свежесобранные исполняемые файлы.** Основной антивирус — Kaspersky (Защитник Windows в
   пассивном режиме, Smart App Control выключен; прочитано через `Get-MpComputerStatus` и `SecurityCenter2`).
   При `cargo install tauri-cli` после линковки build-скрипта крейта `windows_x86_64_msvc 0.48.5` остаётся
   только `.pdb`, а `build_script_build.exe` исчезает → `os error 5`. Одинаково в `%TEMP%` на C: и в папке на D:.
   Решение (D7): prebuilt CLI из npm. Отключать или менять исключения антивируса — не наше решение.
   **Вывод для продукта:** эвристики AV/EDR могут так же отнестись к нашему неподписанному `.exe`, который
   пишет звук других приложений — это аргумент за подпись Authenticode и за 1-страничный allowlist для ИТ.
2. **`cargo install` по умолчанию собирает в `%TEMP%` на C:.** По правилам проекта временные файлы — только
   на D:; для любых `cargo install` указывать `--target-dir "D:\CLAUDE PROJECT\Temp\ironmemo-win\…"`.
3. **Кэш npm** для наших команд — `D:\CLAUDE PROJECT\Temp\ironmemo-win\npm-cache` (`npm_config_cache`).
4. **Git Bash:** перед cargo — `export PATH="/c/Users/user/.cargo/bin:$PATH"`; аргументы, начинающиеся с `/`,
   — с `MSYS_NO_PATHCONV=1`.

## 4. Развилки (≤ 5) и принятые дефолты

Полная таблица с альтернативами — `QUESTIONS.md`, раздел «Stage-6 forks».

| Развилка | Дефолт (принят под автопилотом) |
|---|---|
| F1. Канал дистрибуции | NSIS per-user `setup.exe` + MSI из `tauri build`; заготовка Store MSIX (manifest + `makeappx`) и самоподписанный тестовый MSIX; EV не рекомендуем |
| F2. Контракт API | адаптер IronMemo по существующему multipart-протоколу за трейтом `UploadBackend` + рабочий локальный экспорт `.opus`/`.wav`; вход — конфигурируемый PKCE-клиент, локальный режим до готовности бэкенда |
| F3. Стерео L = микрофон, R = собеседники | да |
| F4. `bundle.publisher` | «Oxford Construction LLC» (сторона действующих Terms), не «IronMemo»; тестовый MSIX — `CN=Oxford Construction LLC TEST` |
| F5. Updater и подпись | плагин обновлений подключён, но выключен в локальных сборках; ключи только в GitHub Environment `release-windows` с одобрением основателя |

## 5. Сводка этапов 1–5 (сообщение-пакет этапа 6)

| Этап | Документ | Итог |
|---|---|---|
| 1 | `docs/01-local-audit.md` | реальные функции против заглушек, STT $0.21–0.33/ч, маржа 21–26 %, юрлица, инфраструктура |
| 2 | `docs/02-site-and-api-audit.md` | дизайн-токены, маршруты API (только схемы), граница Web/Desktop, запрещённые заглушки |
| 3 | `docs/03-product-requirements.md` | 8+2 конкурента, JTBD, приложения и дерево процессов, Bluetooth, защита 2-часовой записи, CA §632/§632.7, маржа, MVP / v1.1 / Non-Goals |
| 4 | `docs/04-windows-tech-architecture.md` | пишется после исследования этапа 4 |
| 5 | `docs/05-design-spec.md`, `docs/05-prototype.html` | трей 6 состояний, окно 360×520, индикатор, онбординг; прототип прокликан (0 ошибок, 0 внешних запросов) |

Следующий шаг — этап 6.5: Cargo workspace, замороженные OS-agnostic трейты и IPC, `cargo check`, git-коммит
заморозки.

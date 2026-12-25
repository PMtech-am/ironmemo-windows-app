# PROTOCOL — какие протоколы говорит IronMemo Recorder

Контракт заморожен на этапе 6.5 (`docs/06.5-contract-freeze.md`). Источники фактов об API — `docs/02-site-and-api-audit.md`
§2 (только схемы маршрутов из публичного бандла). Где факт не подтверждён бэкендом, написано «вопрос к Виктору».
С 2026-12-24 разделы 1.1–1.3 сверены с кодом бэкенда (GitLab-группа krokit-ai-notetaker, проект iron-note-backend)
и с живыми ответами app.ironmemo.com: `docs/10-backend-review.md`.

## 1. API IronMemo

- **Базовый адрес:** настройка `apiBaseUrl`; по умолчанию origin веб-приложения `https://app.ironmemo.com`
  (подтверждено: все сервисы стоят за одним nginx под префиксами `/auth`, `/recordings`, `/workspaces`, …; docs/10 §1).
  Допустимы только `https` на `ironmemo.com` и его поддоменах или `http` к этому компьютеру (`localhost`,
  `127.0.0.1`, `[::1]`: локальные тестовые серверы); из окна адрес не меняется вовсе (D97).
- **Редиректы не выполняются** ни для API и хранилища, ни для обмена токенов: любой ответ 3xx — ошибка,
  а 3xx от хранилища никогда не считается сохранённым файлом (D93).
- **Авторизация запросов:** `Authorization: Bearer <access_token>` (клиент веба умеет Bearer, docs/02 §2.2).
  На 401 — один раз обновить токен через refresh, повторить запрос; снова 401 → `PipelineError::AuthRequired`.
  Каждый запрос к API несёт `X-IronMemo-Client: desktop-windows/<версия>` (веб шлёт `web/…`, расширение `ext/…`;
  сервер только пишет его в журнал). Ошибки сервера приходят в форме stapel
  `{localizable_error, error, params, error_language}`: код — `localizable_error`, текст — `error`.
- **Никогда не логируем и не пишем в файлы/диагностику:** заголовок `Authorization`, access/refresh токены,
  параметр `code=` из deep link, `Set-Cookie`, presigned URL целиком (в журнал идут только схема, хост, порт и
  путь — без query с подписью).
- **Таймауты:** соединение 15 с; запрос к API — 60 с целиком; PUT файла без общего предела, но каждое чтение и
  запись должны продвигаться за 60 с. **Повторы:** первые 6 — как у веба, 500 мс → 30 с (экспонента, джиттер
  ±10 %), дальше раз в 5 минут без предела, никогда не раньше `Retry-After` в секундах; повтор на статусах 0
  (сеть), 408, 429, ≥ 500.

### 1.1 Вход: OAuth 2.0 Authorization Code + PKCE (RFC 7636)

1. Оболочка создаёт `code_verifier` (32 случайных байта, base64url без `=`), `code_challenge = BASE64URL(SHA256(verifier))`,
   `state` (32 случайных байта). Всё хранится только в памяти процесса.
2. Открывает системный браузер: `<authorize_url>?response_type=code&client_id=<id>&redirect_uri=ironmemo://auth/callback&code_challenge=<c>&code_challenge_method=S256&state=<s>`.
3. Windows запускает `ironmemo://auth/callback?code=…&state=…`; `tauri-plugin-single-instance` (фича `deep-link`)
   передаёт URL уже запущенному экземпляру. Принимаем только путь `auth/callback`, сверяем `state`,
   иначе отбрасываем без логирования query.
4. `POST <token_url>` (`grant_type=authorization_code`, `code`, `redirect_uri`, `client_id`, `code_verifier`) →
   `access_token`, `refresh_token`, `expires_in`.
5. Refresh token — в Windows Credential Manager через `keyring` (служба `IronMemo Recorder`, учётка
   `refresh-token`). Лимит blob 2560 байт (≈ 1280 символов UTF-16): длиннее — частями `refresh-token.0..N`.
   Access token — только в памяти. `logout` удаляет все записи.

**Статус (сверено с кодом 2026-12-24, docs/10 §4):** сервер авторизации OAuth (django-oauth-toolkit, работа «A2»)
в коде iron-auth собран, но не выпущен: `/.well-known/oauth-authorization-server` на проде отвечает 404. По его
настройкам redirect допускается только `http`/`https` и loopback `127.0.0.1` на любом порту — схему
`ironmemo://` он отклонит; нужен заранее заведённый клиент для десктопа или переход на loopback-redirect.
Токены stapel обновляются через `POST /auth/api/v1/token/refresh/` с JSON `{refresh}` → `{access, refresh}`
(с ротацией), а не OAuth-формой `grant_type=refresh_token`. `authorize_url`, `token_url`, `client_id` задаются
конфигурацией; пока они пусты — `Account.loginAvailable = false`, приложение работает в локальном режиме
(запись + экспорт). Работающий сегодня путь без сервера авторизации — вход по QR-запросу (`login_request`,
`/auth/api/v1/qr/…`): решение основателя (QUESTIONS.md, вопрос 13).

### 1.2 Кредиты до и во время записи

- `GET /recordings/api/entitlement?duration_seconds=3600` — котировка часовой встречи (форма —
  `EntitlementResponse` iron-recordings): `full_length_allowed`; `remaining_seconds` — остаток бесплатного запаса,
  он ограничивает следующую запись (запас один на аккаунт и тратится один раз, а не «первые N минут каждой
  записи»; `null`, когда тариф или кошелёк оплачивает всё); `credits_required` — цена часа, отсюда кредиты в
  минуту (= /60; цена линейная, `max(1, ceil(минуты × ставка))`); `credits_balance`, `covered_by`, `reason`.
  Без `duration_seconds` сервер отвечает только лимит аккаунта, а поля котировки пустые.
- `GET /recordings/api/action-costs` — стоимость; 1 кредит = 1 мин Quality / 0,6 Economy (публичная /pricing).
- Когда: перед стартом (оценка «хватит на ≈ N мин») и раз в 5 минут во время записи → `WarningCode::LowCredits`.
  Запись локально никогда не блокируется из-за кредитов: деньги стоит только обработка.

### 1.3 Загрузка после Stop

Протокол требует `file_size_bytes` заранее (docs/02 §2.1), поэтому грузим один собранный файл после Stop.

1. Собрать копию для загрузки: сегменты одной записи → один логический поток Ogg Opus (переписать страницы
   с одним serial и сквозной granule, без перекодирования); при `vadCompaction` — паузы ≥ 2 с сжать до 0,5 с
   на уровне пакетов, закладки пересчитать. Локальные сегменты не трогаем.
2. Рабочее пространство: `GET /workspaces/api/v1/` → `preferred_workspace_id`, иначе `default_workspace_id`,
   иначе личное (`type: personal`, роль `owner`), иначе первое с ролью выше `viewer`. Список читается заново
   в начале каждой загрузки и после `error.403.forbidden_workspace` (D44). Затем `POST /recordings/api/recordings` с
   `Idempotency-Key: ironmemo-desktop-<локальный id>` и телом `{workspace_id, title, source_type: "other",
   filename, fingerprint, allow_duplicate: false, diag}` (схема — `RecordingCreateRequest`; `workspace_id` и
   `title` обязательны, `diag` — сведения о файле и клиенте) → `id`. Ответ 200 вместо 201 — запись прошлой
   попытки с тем же ключом: если у неё уже есть файл, загрузка считается выполненной; если она упала — создание
   под производными ключами `<ключ>-r`, `-r2`, `-r3` (всегда в этом порядке), а если упали все — отказ
   `client.recordings_failed`; создания без ключа нет (D46, D73). Упавшую запись, в которой
   уже лежит этот самый файл, сервер отклоняет как дубликат, и приложение ссылается на неё: повторный запуск того
   же файла платный (`allow_duplicate`) и решается только человеком, в вебе.
3. Простой путь (эндпоинты известны точно): `POST /recordings/api/recordings/{recording_id}/upload-sessions`
   (`{fingerprint, allow_duplicate: false, filename, content_type}`) → `{presigned_url, upload_id, …}` →
   `PUT presigned_url` (`Content-Type: audio/ogg`, только https, без `Authorization`) →
   `POST …/upload-sessions/{upload_id}/finalize` с `{file_size_bytes}`. Сессия живёт 15 минут, и finalize после
   её конца получает `error.400.upload_session_expired` (или 404/410): тогда запись запрашивается заново и, пока
   она ждёт файл, новая сессия финализируется сразу, без повторной отправки — ключ хранилища у записи постоянный,
   а подписанную ссылку S3 проверяет в начале запроса; файл уходит снова, только если finalize ответил `409`
   (D42). Повтор с сохранённым `recording_id`, но без сохранённого файла сначала спрашивает
   `GET /recordings/api/recordings/{id}`: файл уже есть — загрузка выполнена; запись упала, удалена или недоступна
   (404/410, `403 forbidden_workspace` после смены аккаунта) — создаётся новая; новую сессию получает только
   запись, которая ещё ждёт файл (D43). Если ответ finalize называет другой файл (другой SHA-256 или
   fingerprint), загрузка отклоняется (`client.finalize_mismatch`): запись уже закрыта с другим файлом, а повтор
   нашёл бы её готовой и счёл файл отправленным (D74). `fingerprint` — fingerprint v1
   из stapel_recordings.chunked: SHA-256 от `stapel-upload-v1\n`, размера и размера части (10 МиБ) с переводами
   строк и SHA-256 каждой части.
4. Многочастный путь (`POST /recordings/api/recordings/{id}/multipart`, части по 10 МиБ, сессии на 24 часа,
   сервер советует его для файлов больше 10 МБ) пока не включён (вопрос 14). PUT, начатый до конца сессии, S3
   доводит до конца, и с D42 файл уходит один раз; хранилище, которое проверяет срок ссылки в конце запроса,
   отклонит PUT дольше 15 минут — тогда час записи (64 кбит/с ≈ 29 МБ) требует не меньше ~0,26 Мбит/с.
   Прогресс частей хранится в `UploadResume`.
5. Ответы: путь загрузки кредиты не проверяет (цена считается при обработке; гость без подтверждённой почты
   получает `403 error.403.email_required`), но 402 на всякий случай → `Rejected` (состояние `failed`);
   `error.409.recording_needs_reupload` (сегодня его шлют только повтор транскрипции и разблокировка, загрузчик
   их не вызывает) → загрузка заново; `error.400.recording_upload_size_invalid`
   → `Rejected`; `error.503.recording_upload_unverifiable`, 408/429/5xx, обрыв сети → `RetryLater`.
   `error.409.recording_upload_duplicate {recording_id}` (этот файл у владельца уже есть) → загрузка считается
   выполненной, квитанция указывает на существующую запись: один файл обрабатывается и оплачивается один раз.
   `error.403.email_required` (гость без подтверждённой почты) → `Rejected` с текстом сервера.
6. Автозагрузка после Stop выключена по умолчанию (`autoUploadAfterStop = false`). Запись, во время которой кто-то
   вошёл или вышел, сама не отправляется и ждёт кнопки Upload (D75).
7. Выход и вход (D47, D69, D70): пока хранилище токенов меняется, очередь загрузок закрыта. Все загрузки на
   сервер паркуются одной транзакцией журнала до записи токена и ещё раз после неё — состояние `failed` с текстом
   «Signed out. Sign in and press Upload to send this recording.» или «You signed in. Press Upload to send this
   recording to the account that is signed in now.»; запись на сервере и сессия прежнего входа забываются
   (Upload начинает заново под тем, кто вошёл; тот же аккаунт находит свою запись по `Idempotency-Key`, файл
   уходит ещё раз). Парковка, которую журнал не принял, повторяется, и до неё ничего не отправляется. Локальный
   экспорт не трогается. Поколение аккаунта в хранилище токенов меняется при каждом входе и выходе (и когда
   снимается просроченный вход) вместе со сбросом токена доступа (D71); загрузчик запоминает его в начале
   попытки, а адаптер IronMemo проверяет до и после чтения токена для каждого запроса, перед отправкой файла
   (D72) и во время неё: после смены ничего больше не отправляется, загрузка паркуется. Запрос, уже ушедший в
   сеть, заканчивается под прежним входом.

## 2. Deep link

Схема `ironmemo` регистрируется установщиком (NSIS/MSI: HKCU или HKLM по режиму установки; MSIX —
`uap:Protocol` в манифесте). Единственный принимаемый путь — `ironmemo://auth/callback`. Любой другой URL
игнорируется; в лог пишется только «unsupported deep link», без query.

## 3. IPC между UI и оболочкой

Источник истины — `crates/audio-pipeline/src/ipc.rs`; зеркала и проверка — `docs/06.5-contract-freeze.md` §4.

## 4. Локальные файлы

- Папка данных приложения: `%LOCALAPPDATA%\com.ironmemo.recorder\` (Tauri `app_local_data_dir()`: журнал
  `outbox.sqlite3`, `logs\`, `settings.json`; там же данные WebView2). Не `%LOCALAPPDATA%\IronMemo Recorder\`:
  туда ставит программу NSIS в режиме per-user, а данные внутри папки установки путают удаление (D17).
  Для тестов и «портативного» режима — переменная `IRONMEMO_DATA_DIR` (тесты пишут только в
  `D:\CLAUDE PROJECT\Temp\ironmemo-win\…`).
- Записи: `recordingsDir` (по умолчанию `Документы\IronMemo Recordings`; при заданной `IRONMEMO_DATA_DIR` — `<папка данных>\recordings`, чтобы тестовый запуск ничего не писал в «Документы») → папка `YYYY-MM-DD_HHMMSS_<id8>` →
  `seg-00000.opus`, `seg-00001.opus`, …; экспорт — `recordingsDir\exports\<название>.opus|.wav`.
- Журнал SQLite: WAL, `synchronous=FULL`, `busy_timeout` 5 с, таблица `schema_version` для миграций.

### 4.1 Формат сегмента (RFC 7845 / RFC 3533)

| Поле | Значение |
|---|---|
| контейнер | Ogg, один логический поток на файл, случайный serial (`getrandom`) |
| `OpusHead` | 19 байт: версия 1, каналы 2, pre-skip из `OPUS_GET_LOOKAHEAD`, input rate 48 000, gain 0, mapping family 0 |
| `OpusTags` | vendor `IronMemo Recorder <версия> / unsafe-libopus 1.3.1`; `IRONMEMO_RECORDING_ID`, `IRONMEMO_SEGMENT_INDEX`, `IRONMEMO_START_SAMPLE`, `IRONMEMO_MIC_RATE`, `IRONMEMO_REMOTE_RATE`, `IRONMEMO_CHANNELS=L:mic,R:remote` |
| пакеты | Opus 20 мс, 64 кбит/с (D19), VOIP, сигнал «голос», complexity 9 |
| granule | число сэмплов 48 кГц с учётом pre-skip |
| сброс страниц | не реже раза в 1 с (`PAGE_FLUSH_INTERVAL`) |
| закрытие | страница EOS, длительность/размер/sha256 → `Outbox::seal_segment` |

## 5. Сеть: что приложение вправе открывать

| Куда | Когда |
|---|---|
| хост `apiBaseUrl` | вход, кредиты, рабочие пространства, создание записи и сессий загрузки |
| хост из `presigned_url` (только https) | PUT звука |
| `authorize_url`, `token_url` (конфигурация) | только при входе |
| эндпоинт обновлений (GitHub Releases) | только в сборках с фичей `updater` (CI), не в локальных и не в MSIX |

Никакой аналитики, трекеров, crash-репортеров, Яндекс Вебвизора, сторонних шрифтов и CDN. WebView2 грузит
только встроенные файлы (CSP `default-src 'self'`).

## 6. Диагностика

`export_diagnostics` пишет zip в `recordingsDir\exports`: логи (уже без токенов и query), `settings.json` без
секретов, `AppInfo`, список устройств с замаскированными именами, метаданные последних 20 записей без названий
и без звука.

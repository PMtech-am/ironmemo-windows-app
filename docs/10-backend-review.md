# 10. Сверка приложения с бэкендом IronMemo (GitLab), 2026-12-24

Задача основателя: изучить архитектуру проекта в GitLab (ссылка https://gitlab.com/groups/krokit-ai-notetaker),
сверить с ней, как приложение входит в аккаунт и отправляет записи, исправить расхождения и залить на GitHub.

**Источники (все первичные):**

- код бэкенда в GitLab-группе krokit-ai-notetaker, проект iron-note-backend, ветка main (чтение 2026-12-24, доступ
  Reporter, только чтение);
- открытые пакеты фреймворка stapel, на котором построен бэкенд: GitHub usestapel/stapel-workspaces (коммит 740ea53),
  usestapel/stapel-auth (коммит 1889857), usestapel/stapel-recordings и usestapel/stapel-core (ветка main);
- живые ответы app.ironmemo.com: только GET, без учётных данных, 2026-12-24 17:26 (UTC−5).

Инструменты фактчека статей (blog-factcheck и т. п.) не применялись: источник — сам код и ответы сервера. Каждый факт
ниже взят из файла или ответа, названного рядом. В GitLab ничего не записывалось, POST на боевой сервер не
отправлялся.

## 1. Как устроен бэкенд

Группа содержит 7 проектов: iron-note-backend (Python/Django, основной), iron-note-frontend (веб на TSX),
ironmemo-web, ironmemo-mcp, ironmemo-landing-backend, ai-notetaker-docs (TeX) и пустой project-ai-notetaker.

iron-note-backend — набор сервисов на Django поверх фреймворка stapel. Все сервисы стоят за одним nginx на
app.ironmemo.com под своими префиксами:

| Сервис | Префикс | Что делает (для приложения) |
|---|---|---|
| iron-auth | `/auth/api/v1/` | вход (почта, телефон, пароль, passkey, magic link, SSO, OAuth Google/GitHub/Zoom, QR), токены, профиль `me/` |
| iron-workspaces | `/workspaces/api/v1/` | рабочие пространства и роли; каждая запись живёт в одном из них |
| iron-recordings | `/recordings/api/` | записи, сессии загрузки, presigned PUT в хранилище MinIO, расшифровка, entitlement (лимиты и кредиты) |
| iron-billing | `/billing/api/v1/` | кошелёк кредитов, подписки |
| iron-cdn, iron-profiles, iron-notifications, iron-gdpr, iron-diarizer, iron-agent | свои префиксы | файлы, профили, уведомления, удаление данных, разделение спикеров, ИИ-ответы |

Инфраструктура: NATS (события между сервисами), PostgreSQL, Celery, Grafana/Prometheus. Ошибки всех сервисов
приходят в одной форме stapel: `{"localizable_error": "error.401.unauthorized", "error": "Authentication required",
"params": {…}, "error_language": "en"}` (живой ответ 17:26).

## 2. Что приложение делало не так и что исправлено

| № | Было в приложении | Как на сервере (источник) | Чем это кончалось | Что сделано |
|---|---|---|---|---|
| 1 | Создание записи без `workspace_id` | В `RecordingCreateRequest` поля `workspace_id: UUID` и `title: str` обязательны (iron-recordings/recordings_ext/dto.py) | **Каждая** загрузка получала бы 400 сразу после входа | Перед созданием: `GET /workspaces/api/v1/` и выбор пространства в порядке сервера (раздел 3); выбор запоминается (D36) |
| 2 | Профиль по `/me/` | `/me/` — страница веб-приложения (200 text/html); профиль — `/auth/api/v1/me/` (stapel-auth urls_v1, живой 401 JSON) | Почта в приложении не появлялась: ответ не JSON | Адрес `/auth/api/v1/me/`; сгенерированный `username` вида `user_550e8400` больше не показывается как имя (D41) |
| 3 | Разбор ошибок ждал `{code, message}` | Форма stapel `{localizable_error, error, params}` (живые ответы) | Коды терялись: «загрузить заново» (`recording_needs_reupload`) не срабатывало, пользователь видел общие фразы вместо текста сервера | Код — `localizable_error`, текст — `error`; старые формы тоже читаются (D40) |
| 4 | `fingerprint` = обычный SHA-256 файла | Fingerprint v1: SHA-256 от `stapel-upload-v1\n`, размера, размера части (10 МиБ) и SHA-256 каждой части (stapel_recordings.chunked) | Сервер не узнал бы тот же файл, загруженный через веб | Fingerprint v1; проверено на 5 эталонах, посчитанных отдельно по формуле сервера (D39) |
| 5 | Повторная отправка уже имеющегося у владельца файла | `409 error.409.recording_upload_duplicate {recording_id}` (решение владельца от 2026-10-14: «один файл покупается один раз», docs/decisions.md) | Запись в приложении помечалась «отклонена», хотя файл на сервере есть | Считается отправленной, квитанция указывает на существующую запись (D39) |
| 6 | После потери ответа на «создать запись» повтор создавал вторую | Заголовок `Idempotency-Key` (повтор возвращает ту же запись, 200 вместо 201); пустые записи через 6 часов помечаются `upload_abandoned`, и пользователю уходит письмо «загрузка не завершилась» (iron-recordings settings: 6 × 3600 с, письмо включено) | Лишняя пустая запись и письмо о незавершённой загрузке | Ключ `ironmemo-desktop-<локальный id>`; возвращённая запись с файлом считается отправленной, упавшая заменяется одним созданием без ключа (D38) |
| 7 | finalize после 15 минут → «отклонено навсегда» | Сессия живёт 15 минут, позже finalize → `400 error.400.upload_session_expired` (views.py, conf `UPLOAD_SESSION_TTL_SECONDS`) | Медленная отправка большого файла заканчивалась отказом | Новая сессия и повтор (D40) |
| 8 | Лишние поля `source`, `duration_ms`, `duration_seconds`, `content_type`, `file_size_bytes` | Сериализатор их молча отбрасывает; сведения о файле принимает блок `diag` (recordings_ext/upload_diag.py) | Сервер не знал размер и длительность до загрузки | Поля убраны; размер, длительность, расширение и тип — в `diag`, `source_type: "other"` (D37) |
| 9 | Нет заголовка клиента | Веб шлёт `X-IronMemo-Client: web/1.4.2`, расширение `ext/1.2.3`; сервер пишет его в журнал и в запись (core/client_header.py) | Запросы приложения не отличить от чужих | `X-IronMemo-Client: desktop-windows/0.1.0` в каждом запросе к API, не в PUT к хранилищу (D37) |
| 10 | «Первые N минут **каждой** записи бесплатно»; цена 1 кредит/мин придумана интерфейсом | Бесплатный запас — на аккаунт, тратится один раз; `remaining_seconds` ограничивает следующую запись. Без `?duration_seconds=` поля котировки пустые (EntitlementResponse; живой ответ 17:26: для часа `credits_required: 60`) | Неверный текст и выдуманная цена | Запрос с котировкой часа; остаток запаса, баланс и цена за минуту — из ответа сервера; новый текст в интерфейсе (D41) |

Что совпадало и не менялось: `Authorization: Bearer <токен>`; пути upload-sessions → presigned PUT → finalize;
тело finalize `{file_size_bytes}`; без `Authorization` в PUT к хранилищу (так же велит руководство фронтенда);
формат Opus разрешён (`UPLOAD_EXTENSION_ALLOWLIST` содержит ogg, oga, opus); предел файла 2 ГиБ.

## 3. Как приложение выбирает рабочее пространство

Ответ `GET /workspaces/api/v1/` (stapel-workspaces `WorkspaceListResponse`) содержит список пространств с ролью
пользователя, `preferred_workspace_id` (выбор самого человека), `default_workspace_id` (умолчание сервера).
Порядок выбора повторяет логику сервера: выбор человека → умолчание сервера → личное пространство
(`type: personal`, роль `owner`) → первое, где роль выше `viewer` (создавать записи может только `member` и выше,
iron-recordings `_check_workspace(minimum="member")`). Личное пространство сервер создаёт при первом входе
(`_ensure_landing_before_list`). Нет ни одного подходящего → понятный отказ `client.no_workspace`, запись не
создаётся. После `403 error.403.forbidden_workspace` (человек вышел из пространства, сменился аккаунт) список
читается заново.

## 4. Вход в аккаунт — главный открытый вопрос

**Как сейчас.** Приложение умеет только OAuth 2.0 с PKCE и возвратом на `ironmemo://auth/callback`; адреса и
`client_id` берутся из конфигурации. В обычной сборке их нет, поэтому вход недоступен, и отправка записей на сервер
в выпущенных сборках не работает вообще — исправления раздела 2 заработают, когда появится вход.

**Как на сервере.**

- Сервер авторизации OAuth (django-oauth-toolkit, работа «A2») по документу
  docs/01-architecture/mcp-oauth-a2-work-order.md (v3.4 от 2026-12-02): «built and reviewed, not released». Живая
  проверка 17:26: `/.well-known/oauth-authorization-server` → 404.
- Его настройки: PKCE S256 обязателен, без регистрации клиентов на лету (DCR выключен), клиенты-документы только с
  claude.ai и chatgpt.com, `ALLOWED_REDIRECT_URI_SCHEMES = ["http", "https"]`, `ALLOW_LOCALHOST_LOOPBACK = True`.
  Значит, `ironmemo://` он отклонит; нужен заранее заведённый клиент для десктопа и возврат на
  `http://127.0.0.1:<порт>`. Ещё одна деталь: обновление токена с «запасом 0» — если ответ на обновление потерялся и
  запрос повторён, вся цепочка токенов отзывается, и придётся войти заново.
- Токены stapel сегодня обновляются так: `POST /auth/api/v1/token/refresh/` с JSON `{refresh}` → `{access, refresh}`
  (stapel-auth sessions/views.py). Это не OAuth-форма `grant_type=refresh_token`, которую ждёт клиент приложения.
- Вход по QR включён: `/auth/api/v1/capabilities/` → `login.qr: true` (живой ответ 17:26).

**Варианты.**

| Вариант | Как работает | Плюсы | Минусы |
|---|---|---|---|
| **Б. QR-запрос `login_request` (рекомендую сейчас)** | Приложение получает ключ (`POST /auth/api/v1/qr/generate/` с `{"type": "login_request"}`), открывает ссылку `scan_url` в браузере; человек там уже вошёл или входит и подтверждает; приложение раз в 5 с спрашивает `GET /auth/api/v1/qr/<key>/status/` и при `fulfilled` получает `access_token` и `refresh_token`. Ключ живёт 5 минут и привязан к httponly-cookie `stapel_qr_<key>`, поэтому чужое устройство тот же ключ не опросит (403 `qr_device_mismatch`) | Работает на сервере уже сегодня; укладывается в замороженный контракт: `login` открывает системный браузер, итог приходит событием `Account` | Нужны работа в оболочке и одобрение бэкенда как способа входа для десктопа; обновление токенов — по схеме stapel; поле `loginAvailable` в замороженном `ipc.rs` описано как «настроен OAuth PKCE-клиент», смысл расширится |
| А. Ждать выпуска A2 | Заведённый клиент для десктопа, возврат на loopback `127.0.0.1` | Стандарт (RFC 8252), меньше своей логики | Срок выпуска неизвестен; придётся сменить `ironmemo://` на loopback |
| В. Код из письма в приложении | `email/request` + `email/verify` | Работает сегодня | Нужен экран ввода кода — это изменение замороженного контракта |

Решение — за основателем (QUESTIONS.md, вопрос 13).

## 5. Ответы на вопросы к бэкенду (docs/02 §6)

| Вопрос | Ответ по коду | Источник |
|---|---|---|
| Публичный OAuth PKCE-клиент | Сервер OAuth собран, не выпущен; redirect только http/https и loopback | раздел 4 |
| Токены через QR | Да: `login_request` отдаёт `access_token` и `refresh_token` подтверждённому устройству | docs/auth-frontend.md, живой `capabilities` |
| Bearer на `/recordings/api` | Да, `Authorization: Bearer`; CSRF для заголовочных клиентов не нужен | docs/frontend-recordings.md §1, живые 401 JSON |
| ogg/opus, `content_type`, пределы, части | ogg, oga, opus разрешены; файл до 2 ГиБ; часть многочастной загрузки 10 МиБ, не больше 10 000 частей; сессия 15 минут | stapel-recordings conf.py |
| Дозапись кусками (append-chunk) | Такого API нет; есть многочастная загрузка (`…/multipart`, части с presigned URL) | docs/frontend-recordings.md §3b |
| Поля entitlement | `full_length_allowed`, `free_cap_seconds`, `free_used_seconds`, `remaining_seconds`, `can_skip_payment`, `reason`, котировка `credits_required`, `credits_balance`, `credits_shortfall`, `covered_by` | recordings_ext/dto.py, живой ответ |
| Метка источника | Заголовок `X-IronMemo-Client`; поля `source` у записи нет | core/client_header.py |
| Выключатель старых версий клиента | В прочитанном коде не найден | — |
| Многоканальное распознавание | Не изучалось | — |
| Списание после сжатия пауз | По коду деньги списываются при конвертации, по длительности, которую измерил сервер в загруженном файле, — значит, по уже сжатой копии | recordings_ext/views.py (`_processing_gate`), affordability.py |

## 6. Проверки

| Проверка | Результат |
|---|---|
| `cargo test --workspace --locked` | 203 passed, 0 failed, 14 ignored, 22 цели (17:28; было 197, добавлено 6 тестов) |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | чисто (17:28) |
| Статические ворота | FREEZE VERIFIED, IPC CONTRACT VERIFIED (31 команда, 31 обработчик), OS-AGNOSTIC, NO KILL BY NAME, NO PLACEHOLDERS, NO TOKEN LOGGING, NO TRACKERS, NO SECRETS FOUND (17:29) |
| Интерфейс: `npm run typecheck` в ui и `python -I ui/tests/clickthrough.py` | без ошибок; UI CLICKTHROUGH OK, 20 снимков (17:29). Новый текст про бесплатные минуты на снимках не виден: в тестовом аккаунте макета бесплатного запаса нет |
| Новые тесты клиента | выбор пространства и отказ без него; тело создания по схеме сервера; fingerprint v1 на 5 эталонах; дубликат при создании и при сессии; повтор создания (200) с файлом, без файла и упавший; повторный поиск пространства после 403; истёкшая сессия; 503 проверки членства; живой ответ entitlement байт в байт |

**Не проверено:** настоящая загрузка на боевой сервер — входа в аккаунт пока нет (раздел 4), поэтому всё сверено
по коду сервера, его живым ответам без учётных данных и тестовому серверу на 127.0.0.1. Установщики в `artifacts/`
собраны в 15:17 из кода до этой сверки и этих исправлений не содержат: пересобрать перед выпуском.

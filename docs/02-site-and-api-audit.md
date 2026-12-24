# 02. Аудит сайта `ironmemo.com` и веб-приложения `app.ironmemo.com` (2026-12-23)

Этап 2 мастер-промта. Цель: снять дизайн-систему, восстановить по публичному бандлу маршруты API
(авторизация, загрузка, статус, кредиты), провести границу Web vs Desktop и составить список
ложных заглушек сайта, которые ЗАПРЕЩЕНО переносить в десктоп-приложение.

## 0. Метод и безопасность

| Что | Как | Почему так |
|---|---|---|
| HTML/CSS/JS | `python -I tools/fetch_public.py` (urllib, без cookie-jar, без заголовков авторизации, generic UA, случайные паузы 2-9 с, 39 запросов) | разлогиненный доступ гарантирован: у скрипта нет никаких cookies |
| Скриншоты | jina `capture_screenshot_url` (удалённый браузер Jina, сессий пользователя нет) | изолированное окно, как требует мастер-промт |
| Разбор бандла | статический анализ `tools/analyze_assets.py`, `tools/context_grep.py` (маскирует ключи/JWT) | скачанный код никогда не исполнялся |
| Что НЕ делалось | вход в аккаунт, профиль Chrome пользователя, перехват живых запросов, копирование `Authorization`, `Set-Cookie`, токенов | правило безопасности этапа 2 |

Сырые файлы: `D:\CLAUDE PROJECT\Temp\ironmemo-win\site-raw\` (index.json с sha256), разбор —
`analysis-assets.txt`, `ctx-upload.txt`, `ctx-auth.txt`, `page-facts.txt` там же.
Бандл приложения на 2026-12-23: `/assets/index-47lKxMao.js` (1 335 606 байт) — тот же файл, что в
аудите 13.12 (`D:\unlazy\ironmemo-audit\COMPACT-STATE.md`). Маркетинговый сайт — Next.js
(Turbopack, `/_next/static/immutable/chunks/*`), приложение — Vite + React + Radix UI + lucide-иконки.

## 1. Дизайн-система

### 1.1 Приложение `app.ironmemo.com` (CSS `index-QNTVGD5m.css`) — главный источник для десктопа

Десктоп-рекордер продолжает веб-приложение (пользователь после записи идёт в `app.ironmemo.com`),
поэтому базовые токены берём отсюда.

| Токен | Светлая тема (HEX) | Тёмная тема (HEX) | Назначение |
|---|---|---|---|
| `--background` | `#ffffff` | `#1a1d29` | фон окна |
| `--card` / `--popover` | `#ffffff` | `#242731` | карточки, поповеры |
| `--foreground` | `#2d3340` | `#ffffff` | основной текст |
| `--foreground-strong` | `#3a4151` | `#ffffff` | заголовки |
| `--muted-foreground` | `#6b7280` | `#9ca3af` (`--foreground-muted`) | вторичный текст |
| `--primary` | `#0066cc` | `#3b82f6` | кнопки, ссылки, фокус |
| `--primary-hover` | `#0052a3` | — | hover |
| `--primary-light` | `#e6f2ff` | — | подложки выбора |
| `--secondary` / `--muted` | `#f5f6f8` | — | вторичные поверхности |
| `--accent` | `#e8eaed` | — | hover строк |
| `--border` / `--input` | `#e5e7eb` | — | рамки, поля |
| `--destructive` | `#dc2626` | — | ошибки, ЗАПИСЬ (красный индикатор) |
| `--destructive-vivid` | `#fb2c36` | — | пульс индикатора записи |
| `--success` | `#16a34a` | — | загружено |
| `--warning` | `#f59e0b` | — | предупреждения (Bluetooth, кредиты) |
| `--chart-1..5` | `#0066cc`, `#10b981`, `#f59e0b`, `#8b5cf6`, `#ec4899` | — | VU-метр, графики |

Шкалы Stapel (внутренняя дизайн-система, префикс `--stapel-*`):

| Шкала | Значения |
|---|---|
| radius | `none 0`, `sm 4px`, `md 8px`, `lg 12px`, `xl 20px`, `full 9999px` |
| space | `4, 8, 12, 16, 24, 32, 48, 64 px` |
| font-size | `xs 12`, `sm 14`, `md 16`, `lg 18`, `xl 22`, `2xl 28`, `3xl 36 px` |
| shadow | `sm: 0 1px 2px 0 #0000000d`; `md: 0 4px 6px -1px #0000001a, 0 2px 4px -2px #0000001a`; `lg: 0 10px 15px -3px #0000001a` |
| font | sans: `"Inter","Helvetica Neue",Helvetica,Arial,system-ui,sans-serif`; mono: `"JetBrains Mono","SF Mono",Menlo,Consolas,monospace` |

### 1.2 Маркетинговый сайт `ironmemo.com` (CSS `1jvlm36lbia2p.css`)

| Токен Stapel | Светлая | Тёмная (`[data-theme=dark]`) |
|---|---|---|
| `--stapel-brand` | `#2563eb` | `#93c5fd` |
| `--stapel-brand-hover` / `-active` | `#1d4ed8` / `#1e40af` | `#bfdbfe` / `#dbeafe` |
| `--stapel-brand-subtle` | `#dbeafe` | `#1e3a8a` |
| `--stapel-text` / `-muted` | `#334155` / `#64748b` | `#f1f5f9` / `#94a3b8` |
| `--stapel-surface` / `-sunken` / `-raised` | `#ffffff` / `#f8fafc` / `#ffffff` | `#020617` / `#0f172a` / `#172033` |
| `--stapel-border` / `-subtle` | `#cbd5e1` / `#e2e8f0` | `#334155` / `#1e293b` |
| `--stapel-success` / `-bg` | `#047857` / `#d1fae5` | `#6ee7b7` / `#064e3b` |
| `--stapel-warning` / `-bg` | `#b45309` / `#fef3c7` | `#fcd34d` / `#78350f` |

`--radius: .625rem` (10 px). Заголовки визуально — Noto Sans (в CSS 3 упоминания `Noto Sans`),
тело — Stapel sans. Расхождение бренда: сайт `#2563eb`, приложение `#0066cc`. Для десктопа берём
`#0066cc` (как в приложении), в маркетинговых материалах Store — `#2563eb`. Записано как открытый вопрос дизайна.

### 1.3 Иконография, логотип, тон

- Иконки: lucide (бандл `icons-vendor-*.js`, 3 вхождения `lucide`) — в десктопе используем тот же набор (`lucide-react`, ISC).
- Логотип: глиф в скруглённом квадрате + словесный знак «IronMemo» (скриншот входа: белый глиф на `#0066cc`).
  Публичные файлы: `/favicon.ico`, `/favicon-16x16.png`, `/favicon-32x32.png`, `/apple-touch-icon.png` (180x180).
  Для иконки приложения 180 px мало (нужен исходник 1024 px или SVG) — ручной шаг для основателя.
- Экран входа (скриншот 2026-12-23): слева сплошная панель `#0066cc` с логотипом, справа белая форма
  «Sign in or create an account», вкладки Email / Phone / Password / Link / QR, кнопки
  «Continue with Google», «Continue as anonymous», «Continue with GitHub», плавающая пилюля «Chat with us».
- Тон текстов: короткие, честные, без жаргона, с конкретикой. Примеры из бандла:
  «Video is fine — we keep only the audio track, never the picture.»,
  «The chat didn't open — a browser extension or the network may be blocking it. Write to us here instead.»
  Тексты десктопа пишем в том же ключе: что происходит, что делать, без обещаний сверх реального.

## 2. Маршруты API из публичного бандла (только схемы)

Клиент API — типизированный (`Jy.GET("/recordings/api/recordings/{recording_id}", {params:{path:...}})`),
то есть у бэкенда есть OpenAPI-схемы по сервисам. Сервисы разнесены по префиксам. Ниже — только
пути и назначение; тела ответов, токены и cookies не копировались.

| Сервис | Метод | Путь | Назначение (по контексту бандла) |
|---|---|---|---|
| auth | POST | `/auth/api/v1` + `/oauth/login/` | вход через провайдера: `{provider, access_token}` (Google/GitHub) |
| auth | GET/POST/DELETE | `/auth/api/v1` + `/oauth/links/`, `/oauth/links/{provider}/` | привязка провайдеров |
| auth | POST | `/auth/api/v1` + `/password/forced-change/`, `/mfa/enroll/exchange/`, `/totp/challenge/verify/` | пароль, MFA/TOTP |
| auth | — | `/auth/api/v1/qr/...` | вход по QR (принимаются только URL этого же origin с таким префиксом) |
| me | GET/POST | `/me/`, `/me/preferred-workspace`, `/me/erasures` | профиль, рабочее пространство, удаление данных |
| workspaces | GET | `/workspaces/api/v1`, `/workspaces/api/workspaces/v1/` | рабочие пространства |
| recordings | POST | `/recordings/api/recordings` | создать запись (тело — метаданные) |
| recordings | GET | `/recordings/api/recordings?workspace_id=` | список записей |
| recordings | GET | `/recordings/api/recordings/{recording_id}` | статус записи |
| recordings | POST | `/recordings/api/recordings/{recording_id}/upload-sessions` | создать сессию загрузки → `presigned_url`, `upload_id` |
| recordings | POST | `/recordings/api/recordings/{recording_id}/upload-sessions/{upload_id}/finalize` | завершить загрузку: `{file_size_bytes}` |
| recordings | — | префикс `/recordings/api/v1/` (transport `start` / `manifest` / `complete`) | многочастная возобновляемая загрузка |
| recordings | GET | `/recordings/api/recordings/{recording_id}/jobs`, `/runs`, `/upload-trail`, `/transcript` | статус обработки, расшифровка |
| recordings | POST | `.../retry-transcribe`, `.../resummarize`, `.../unlock` | повтор, пересаммари, «разблокировать» платно |
| recordings | GET | `/recordings/api/entitlement?workspace_id=&recording=` | права/лимиты (в ответе есть `free_cap_seconds`) |
| recordings | GET | `/recordings/api/action-costs` | стоимость действий в кредитах |
| recordings | GET/POST | `/recordings/api/stt/languages`, `/stt/providers`, `/stt/preference`, `/vocabulary...` | языки, провайдеры STT, словари |
| recordings | POST/GET | `/recordings/api/ask`, `/ask/history`, `/search` | вопросы к ИИ, поиск |
| billing | POST | `/billing/api/v1` + `/checkout/simulate` | «mock payment» (staff only по подписи в UI; серверная авторизация не проверена) |
| user | POST/GET | `/user/account/close`, `/user/data-export/request` и `/status` | закрытие аккаунта, экспорт данных |

### 2.1 Протокол загрузки (восстановлен из бандла)

Простой путь (один PUT): `POST .../upload-sessions` (необязательное тело `{fingerprint, allow_duplicate}`)
→ ответ `{presigned_url, upload_id}` → `PUT presigned_url` (XHR, `Content-Type` файла) →
`POST .../upload-sessions/{upload_id}/finalize` с `{file_size_bytes}`.

Многочастный путь (возобновляемый): `start(recording_id, {file_size_bytes, content_type, fingerprint,
filename, allow_duplicate:false})` → `{upload_id, part_size_bytes, total_parts}`; на каждую часть
сервер «чеканит» отдельный presigned URL (ошибка `server minted no URL for this part`); часть шлётся
с `sha256`, ответом служит `etag`; `manifest(...)` → `{part_size_bytes, total_parts, uploaded_parts:
[{part_number, size, sha256, etag}]}` для докачки; `complete(recording_id, upload_id,
[{part_number, etag, sha256}])`. Политика клиента: 6 попыток, задержка 500 мс → 30 с, 3 повтора при
несовпадении контрольной суммы, 4 параллельные части. Ретраи на статусах 0, 408, 429, >=500.
Коды ошибок: `error.400.recording_multipart_parts_invalid` (больше `{max_parts}`),
`error.400.recording_upload_size_invalid` (больше `{limit}`), `error.503.recording_upload_unverifiable`,
`error.402.payment_required`, `error.402.insufficient_credits`, `error.409.recording_needs_reupload`.

**Вывод для десктопа (важно):** оба пути требуют знать `file_size_bytes` ДО начала загрузки.
Значит, лить 30-60-секундные чанки на сервер прямо во время записи этим протоколом нельзя:
десктоп пишет чанки в локальный crash-safe журнал, а после остановки собирает один Ogg/Opus-файл
и грузит его многочастно (докачка по `manifest`). Потоковая загрузка во время записи требует нового
эндпоинта (append-chunk) — вопрос к бэкенду (раздел 6).

### 2.2 Авторизация

- Веб работает в cookie-режиме: `cookieMode ?? true`, `credentials: "include"` (9 вхождений), отдельный
  refresh-API. Клиент умеет и Bearer: `getToken()` → `Authorization: Bearer <token>` (1 вхождение),
  плюс заголовок `X-Verification-Token` для 403-челленджа (`onVerificationChallenge`).
- Способы входа: email-код, телефон, пароль, magic link, QR, Google, GitHub, анонимный гость, MFA/TOTP.
- OAuth 2.0 Authorization Code + PKCE для сторонних клиентов в бандле НЕ найден (нет `code_verifier`,
  `pkce` = 0 вхождений). По локальным документам бэкенд строит «Подключённые приложения» (MR !423,
  OAuth для партнёров) — это кандидат на регистрацию десктоп-клиента. Вход по QR — кандидат на
  «device flow» для десктопа. Оба — вопросы к Виктору.

### 2.3 Кредиты и лимиты

`GET /recordings/api/entitlement` (параметры `workspace_id`, `recording`) возвращает, в частности,
`free_cap_seconds`; клиент сравнивает длительность записи с этим порогом (функция «превышает
бесплатный кап»). `GET /recordings/api/action-costs` отдаёт стоимость действий. Цены с публичной
страницы `/pricing`: 1 кредит = 1 минута в Quality, 0,6 — в Economy; вопрос к ИИ 3 кредита,
пересаммари 15; Free — 150 кредитов разово (~2,5 ч), записи до 10 минут; Starter $9/мес = 1 080,
Pro $19 = 2 400, Business $99 = 13 200; пакеты 500/$5, 2 100/$20, 5 400/$50, 11 000/$100;
на платных тарифах есть «долговые кредиты».

## 3. Трекеры и сторонние скрипты в вебе (в десктоп НЕ переносить)

| Что | Где найдено | В десктопе |
|---|---|---|
| Google Analytics 4 `G-L3Z599N22R` + Google Ads | `app.ironmemo.com` index.html, бандл | нет; только first-party технические события, если появится эндпоинт |
| Яндекс Метрика `111892936` с `webvisor: true` (запись сессий) | `app.ironmemo.com` index.html (в самом бандле строки `webvisor` нет — она в HTML) | ЗАПРЕЩЕНО |
| JivoSite чат (`code.jivosite.com/widget/...`) | бандл приложения | нет (ссылка «Написать в поддержку» открывает браузер) |
| Cookie-баннер «Yandex (Metrica, with session recording)» | обе площадки | не нужен: в десктопе нет трекеров |

## 4. Граница Web vs Desktop

| Функция | Веб `app.ironmemo.com` | Десктоп IronMemo Recorder |
|---|---|---|
| Захват звука звонка без бота (процесс или весь ПК) + микрофон | нет (Chrome-расширение пишет только вкладку) | **да — единственная причина существования десктопа** |
| Индикатор записи, согласие участников, VAD, локальный буфер, докачка | — | да |
| Вход | все способы | системный браузер (PKCE или QR/device-flow после поддержки бэкендом) |
| Остаток кредитов и кап бесплатной записи | да | только чтение (`entitlement`) ДО и ВО ВРЕМЯ записи |
| Загрузка | да (до лимита сервиса) | да, тем же протоколом после остановки |
| Расшифровка, саммари, Ask AI, поиск, словари, биллинг, настройки воркспейса | да | НЕТ — кнопка «Открыть в IronMemo» |
| Оплата | Stripe на вебе | НЕТ (ссылка на `/pricing` в браузере) |

## 5. Ложные заглушки сайта — ЗАПРЕЩЕНО переносить в приложение

| Заглушка / ложное обещание | Где живёт | Почему запрещено |
|---|---|---|
| «Meeting Platforms — Zoom, Google Meet, Microsoft Teams - auto-join or invite», «Join meetings automatically», бот в звонке | главная `ironmemo.com` | Terms: «IronMemo does not join your meetings to record them on your behalf» |
| «Works with Zoom, Teams & Meet» как интеграция | главная | реальной интеграции-бота нет; десктоп пишет звук локально, без подключения к платформам |
| «The AI agent created the tasks in Jira…», AI agents, Approve & Send, «Sales Follow-up Bot» | главная, строки `app.ai-agents.*` в бандле | агенты — заглушки (решение команды, `ironmemo-listing-verified-facts.md`) |
| Интеграции Jira, HubSpot, Salesforce, Notion, Slack, Zapier «5,000+ apps», страницы `/integrations/*` | главная, бандл сайта | «CRM, task trackers and messengers are in active development» — нет |
| «Team analytics», «Top request / Top complaint» дашборды | главная, `/pricing` (Pro/Business) | аналитика — заглушка |
| «GDPR Compliant» бейдж | главная, `/security` | не подтверждено юристом (аудиты 20.11 и 13.12) |
| «From recording to action in 60 seconds», «best AI model for each», «96.2%», «3x», «95 models» | главная, блог | недоказуемые цифры (аудиты 20.11, 13.12) |
| «Browser Extension — Coming soon» / «Desktop App — Coming soon» / `/download` 404 | главная | десктоп должен появиться под честным статусом; страница загрузки — ручной шаг сайта |
| «Free to try. Your file is processed and deleted.» | главная | хранение зависит от тарифа (Privacy §07) — не повторять |
| Invisible / secret recording | старые тексты (аудит 13.12) | несовместимо с CA PC §632, Store Policy; в десктопе всегда видимый индикатор |
| «Mock payment (internal)», `checkout/simulate` | бандл | никогда не вызывать из десктопа |

## 6. Открытые вопросы по API (к Виктору) — блокируют только «боевую» загрузку, не MVP

1. Регистрация десктоп-клиента OAuth 2.0 Authorization Code + PKCE (public client, redirect
   `ironmemo://auth/callback` или loopback `http://127.0.0.1:<port>/callback`) — есть ли сервер
   авторизации (MR !423 «Подключённые приложения») и когда?
2. Альтернатива: device-flow через существующий вход по QR (`/auth/api/v1/qr/`) — какой протокол?
3. Принимают ли `/recordings/api/*` заголовок `Authorization: Bearer <token>` от не-браузерного клиента?
   Срок жизни и ротация refresh-токена, отзыв из веб-кабинета.
4. Допустим ли `content_type: audio/ogg` (Opus) и какой `limit` размера / `max_parts`?
5. Нужен ли новый эндпоинт append-chunk для загрузки во время записи (сейчас нужен `file_size_bytes` заранее).
6. Контракт `entitlement`: поля баланса кредитов, `free_cap_seconds`, лимиты плана, флаг `can_record`.
7. Тег источника `source=desktop_win`, заголовок `min_supported_version` / kill-switch.
8. По какой длительности списываются кредиты: по фактической длине загруженного аудио (тогда VAD
   снижает и COGS, и выручку) или по длительности встречи (тогда VAD повышает маржу)?

## 7. Источники

| URL | Уровень | Дата | Что подтверждает |
|---|---|---|---|
| https://app.ironmemo.com/ (index.html) | T1 | 2026-12-23 | GA4, Яндекс Метрика `webvisor: true` |
| https://app.ironmemo.com/assets/index-47lKxMao.js | T1 | 2026-12-23 | маршруты API, протокол загрузки, auth-клиент, JivoSite |
| https://app.ironmemo.com/assets/index-QNTVGD5m.css | T1 | 2026-12-23 | токены приложения |
| https://ironmemo.com/_next/static/immutable/chunks/1jvlm36lbia2p.css | T1 | 2026-12-23 | токены сайта |
| https://ironmemo.com/ | T1 | 2026-12-23 | заглушки (бот, агенты, интеграции, «Desktop App Coming soon») |
| https://ironmemo.com/pricing | T1 | 2026-12-23 | кредиты и цены |
| https://ironmemo.com/security | T1 | 2026-12-23 | netcup, Австрия, ИИ-обработка в США |
| https://ironmemo.com/terms | T1 | 2026-12-23 | «does not join your meetings», User-Initiated Upload, только США, Oxford Construction LLC |
| https://ironmemo.com/download | T1 | 2026-12-23 | 404 |
| Скриншоты jina `app.ironmemo.com`, `ironmemo.com` | T1 | 2026-12-23 | визуальный стиль входа и главной |

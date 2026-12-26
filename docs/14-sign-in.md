# 14. Sign-in (2026-12-26)

Founder answers 13, 30 and 35 of 2026-12-26, built on contract revision 3 (docs/06.5-contract-freeze.md, section 10).
Sources: the sign-in research of the same day (`research-signin-opus.md`, sections A to F, the round's working notes)
and the code in `src-tauri/src/auth/`: `stapel.rs` (client of the sign-in server), `signin.rs` (the flows), `login.rs`
(the attempt in progress and the methods on offer), `token_store.rs` (the stored sign-in, renewal, session-expired
flag), plus `commands.rs` (`logout`) and `shell.rs` (start-up wiring). Every server call below is covered by tests
against local fakes or a scripted loopback server; no test talks to a real server.

## 1. What the person can choose (answer 13)

| Method | IPC | Offered when |
|---|---|---|
| Browser confirmation (the server's QR `login_request`) | `start_login("browser")` | the build has a sign-in server, its `GET capabilities/` says `login.qr` (or is not known yet), and neither `qr/generate/` nor a status poll answered 404 since the app started |
| E-mail code, then the account's second factor when it has one | `request_login_code(email)`, `submit_login_code(code)` | the build has a sign-in server and `login.email` is on (or not known yet) |
| OAuth 2.0 with PKCE through `ironmemo://auth/callback` | `start_login("oauth")` | only as the fallback: the build has all three OAuth values **and** the browser confirmation is not offered |

- `Account.loginMethods` lists them in this order and `loginAvailable` is true when the list is not empty. The browser
  confirmation and the e-mail code are shown side by side; OAuth is never shown next to a working browser confirmation.
- The capabilities are fetched only when the person starts a sign-in (`start_login`, `login` or
  `request_login_code`), when none are known yet or they are older than 10 minutes; a change of the methods on offer
  is sent as an `account` event. Before that a signed-out app opens no connection of its own (local mode, docs/07
  section 7; decision D136: the network measurement caught a fetch at start). A failed fetch keeps what was known;
  while nothing is known both server methods are offered, and an attempt reports `unavailable` if the server refuses
  it.
- `login` (revision 1) starts the browser confirmation when it is offered, else OAuth.
- Code widths and timings come from the capabilities too: `otp.email_code_length` and `otp.totp_code_length`
  (believed from 4 to 8, else 6), `otp.ttl_seconds` (60 to 3600, else 600 s), `otp.resend_cooldown_seconds` (up to
  3600, else 30 s).

## 2. One sign-in at a time

- `AuthManager` holds one attempt. A new attempt, `cancel_login` and `logout` end the one in progress: its worker
  stops, a waiting browser confirmation is withdrawn with `POST qr/<key>/reject/` (background, best effort), and the
  window gets `cancelled` when it had heard of the attempt.
- Every phase change goes out as `AppEvent::Login` while the attempt still holds the slot, so a late state of a replaced
  attempt can never follow its `cancelled`. A kept sign-in is followed by `AppEvent::Account`.
- A step or a poll that was on the network when its attempt ended writes nothing, and a token pair it brought back is
  logged out at the server at once (`POST logout/`), so no server session is left behind.
- `submit_login_code` runs one server step at a time; a second call while one is on the network gets `invalidState`.
- The secrets of an attempt (QR key, device cookie, scan page, e-mail address, second-factor challenge, PKCE verifier)
  live only in memory.

## 3. Browser confirmation (QR `login_request`)

1. `POST qr/generate/` with `{"type":"login_request"}`, without an `Authorization` header and without cookies. The
   answer must carry a `key` of 16 to 64 characters from `[A-Za-z0-9_-]` and a `Set-Cookie` line for
   `stapel_qr_<key>` whose value is the device nonce; `expires_in` gives the key's lifetime (300 s when absent).
   Anything else ends `failed` / `unexpected`. No answer gives `network`; 404, 408, 429 and 5xx give `unavailable`,
   and a 404 also removes the browser confirmation from `loginMethods` until the app restarts (an `AppEvent::Account`
   tells the window).
2. The page opened in the default browser is `<base>qr/<key>/scan/`, built from the sign-in server base of this build
   and the key. The server's own `scan_url` is never used: behind a proxy its scheme can be `http` (research A.11).
3. Phase `waitingForBrowser` with `expiresAtMs`.
4. A worker polls `GET qr/<key>/status/` every 5 s until the key ends. It sends exactly one cookie,
   `stapel_qr_<key>=<nonce>`, set by hand: the HTTP client has no cookie store and ignores every other `Set-Cookie`.

| Status answer | Result |
|---|---|
| `pending` | keep polling |
| `fulfilled` with `access_token` and `refresh_token` | the pair is checked (section 5) and kept: `succeeded` |
| `rejected` | `failed` / `declined` |
| `expired`, or the key's end reached | `expired` / `linkExpired` |
| 403 `error.403.qr_device_mismatch` | `failed` / `deviceMismatch` (the window may offer the e-mail code) |
| 404 | `failed` / `unavailable`; the method leaves `loginMethods` until the app restarts |
| 408, 429, 5xx | keep polling; the waiting state carries the note `unavailable` |
| no answer | keep polling; the waiting state carries the note `network` ("No connection to IronMemo. Still waiting for the confirmation.") |
| anything else | `failed` / `unexpected` |

5. "Open the browser again" is `start_login("browser")` while the confirmation waits: with at least 30 s left the same
   page opens again and the same state comes back; otherwise a new confirmation starts.
6. When the browser cannot be opened the confirmation is withdrawn and the command fails with `internal`.
7. Cancel: `POST qr/<key>/reject/` in the background, phase `cancelled`.

## 4. E-mail code and the second factor

### 4.1 Requesting the code

`request_login_code(email)` trims the address. An empty address, or one that is clearly not an address (no `@` with
text on both sides, spaces or control characters, longer than 254 characters), returns `failed` / `invalidEmail`
without touching the attempt in progress and without an event (the contract: "empty or not an address"). Otherwise the
app sends `POST email/request/` with `{"email","for_current_account":false}`.

- 200: `codeSent`; `email` is the masked address the server returns (`target`), else the address as typed;
  `codeLength`, `expiresAtMs` and `retryAfterMs` (when another code may be requested) follow the capabilities.
- The same address (any letter case) while its code waits is a resend on the same attempt; a refused resend keeps
  `codeSent` with the error noted. Another address starts a new attempt, which is how "change e-mail" works.

| Refusal | `LoginError` |
|---|---|
| no answer | `network` |
| 429 | `rateLimited`, `retryAfterMs` from `params.retry_after` |
| 422, 423 | `tooManyAttempts`, `retryAfterMs` |
| 400 with a captcha key | `unavailable` (the window offers the browser instead) |
| any other 400 | `invalidEmail` |
| 403 `error.403.registration_closed` | `registrationClosed` |
| 401 `error.401.account_disabled` | `accountDisabled` |
| any other 403, 404, 5xx | `unavailable` |
| anything else | `unexpected` |

### 4.2 Checking the code

`submit_login_code(code)` in `codeSent` removes spaces (nothing left gives the IPC error `invalidArgument`); anything
but up to 8 digits is refused locally as `invalidCode`. Then `POST email/verify/` with
`{"email","code","for_current_account":false}`.

| Answer | Result |
|---|---|
| 200 with `tokens` (`LOGGED_IN`, `REGISTERED`) | the pair is checked and kept: `succeeded` |
| 200 `TOTP_REQUIRED` | `twoFactorRequired`: `challenge_token` kept in memory, `expiresAtMs` from `expires_in` (300 s when absent), `codeLength` = the authenticator width |
| 200 `FIRST_LOGIN_REQUIRED` | `failed` / `finishOnWeb` |
| 400 `invalid_code`, `invalid_code_attempts` | stays `codeSent`; `invalidCode` with `attemptsRemaining` |
| 400 `code_expired` | stays `codeSent`; `codeExpired` (send a new code) |
| any other 400 | stays `codeSent`; `invalidCode` |
| 422, 423 | stays `codeSent`; `tooManyAttempts` with `retryAfterMs` |
| 429 | stays `codeSent`; `rateLimited` with `retryAfterMs` |
| 5xx, no answer | stays `codeSent`; `unavailable`, `network` |
| 403 `password_change_required`, `mfa_enrollment_required` | `failed` / `finishOnWeb` |
| 403 `registration_closed` | `failed` / `registrationClosed` |
| 401 `account_disabled` | `failed` / `accountDisabled` |
| anything else | `failed` / `unexpected` |

When the answer lists `credentials_removed` (the server removed sign-in methods somebody had set on the account before
its e-mail was proved) the app logs one line without details. Contract revision 3 has no field for it, so the window
shows nothing yet.

### 4.3 The second factor (TOTP step)

`submit_login_code(code)` in `twoFactorRequired` sends `POST totp/challenge/verify/`: digits of the authenticator width
go as `{"challenge_token","code"}`, anything else of 4 to 64 printable characters as
`{"challenge_token","backup_code"}`; other input is refused locally as `invalidCode`.

| Answer | Result |
|---|---|
| 200 with `tokens` | the pair is checked and kept: `succeeded` |
| 400 `invalid_code` while the challenge lasts, or any other 400 but `code_required` | stays `twoFactorRequired`; `invalidCode` (with `attemptsRemaining` when sent) |
| 400 `invalid_code` after the challenge ended, or a code typed after its end | `expired` / `codeExpired`: the person starts again with a new e-mail code |
| 422 or 423, 429, 5xx, no answer | stays; `tooManyAttempts`, `rateLimited`, `unavailable`, `network` |
| 200 asking for another challenge, 400 `code_required` | `failed` / `unexpected` |
| 403 and 401 as in 4.2 | `failed` with the same codes |

## 5. Finishing a sign-in, and the guest refusal

- The claims of the access and the refresh JWT are read without checking the signature (that is the server's job; the
  app needs only `exp`, `iat`, `email` and `is_anonymous`).
- `is_anonymous` true in either token means the browser was signed in as a guest: the pair is logged out at once
  (`POST logout/`, background), nothing is stored, and the attempt ends `failed` / `guestAccount`.
- Otherwise the sign-in is kept with the kind `stapel` (section 6): uploads still waiting are parked first (D47, D69);
  the access credential's lifetime comes from `exp` (or `exp - iat` when the local clock disagrees with the token,
  300 s without usable claims); an attempt started meanwhile is cancelled; the numbers of the previous account are
  dropped and the e-mail is taken from the JWT; local mode is switched off; `succeeded` and `AppEvent::Account` are
  sent; the profile is fetched in the background and the main window is shown.
- A pair that cannot be stored (Credential Manager refused it) is logged out at the server again and the attempt ends
  `failed` / `unexpected`.

## 6. The stored sign-in and its kind

- The refresh credential stays in Windows Credential Manager (service `IronMemo Recorder`, account `refresh-token`,
  split into `refresh-token.N` parts behind the marker `ironmemo-chunks:N:LEN:HASH` when long). Its kind is part of the
  same value, so kind and credential are always written and read together: `stapel:<credential>` for a sign-in of the
  IronMemo sign-in server, an OAuth credential as it is.
- A value without a prefix is an OAuth credential: every sign-in stored before this change keeps working and is renewed
  at the OAuth token endpoint. An OAuth credential that happens to begin with `stapel:` or `oauth:` is stored as
  `oauth:<credential>`.
- The access credential is kept in memory only.

## 7. Renewal with rotation

- The access credential is renewed 60 s before it ends, one renewal at a time, at the server that issued the sign-in.
- A stapel sign-in: `POST token/refresh/` with `{"refresh"}` and a 15 s limit. When no answer arrives the call is
  repeated once, at once: within its 10 s grace window the server answers a repeated previous credential with the pair
  the first rotation produced, so a lost answer does not end the sign-in. The answer `{"access","refresh"}` replaces
  both credentials (rotation). When Credential Manager refuses the new refresh credential it stays in memory, the next
  renewal sends it, and it is written again before that renewal and at quit (D106).
- An OAuth sign-in renews at the token endpoint as before; `invalid_grant` counts as expired, because OAuth does not
  say why a grant ended.

| Renewal answer (stapel) | Treated as | Effect |
|---|---|---|
| 401 `refresh_invalid`, `refresh_revoked` or `refresh_not_provided`, and the stored refresh JWT's `exp` is at most 60 s away | expired | sign-in removed, `sessionExpired` raised |
| the same keys, `exp` later or unknown | ended elsewhere (signed out on the website, a password change, a reused credential) | sign-in removed, no flag |
| 401 `account_disabled` | disabled | sign-in removed, no flag |
| no answer, 408, 429, 5xx | network | kept; the upload tries again later |
| anything else | protocol failure | kept; after 3 in a row the uploads wait for a new sign-in (LB15) |

The server gives the same `refresh_invalid` to an expired and to a forged credential (research C.2), so the app tells
them apart by the expiry inside its own credential. A removal moves the account generation: uploads in flight stop and
waiting ones are parked (D47). A renewal that finishes after the person signed out or signed in again is discarded.

## 8. Session expired (answer 30)

- `TokenStore` raises its flag only when a renewal is refused as expired, and raises it **before** the stored sign-in
  is removed, so whoever finds the sign-in gone already reads why. `TokenProvider::session_expired()` returns it.
- A new sign-in clears it once the new credential is stored, and so does an explicit sign-out. A sign-in ended
  elsewhere and a disabled account remove the sign-in without the flag.
- Every removal by a refused renewal sends `AppEvent::Account`; `Account.sessionExpired` is true while the app is signed
  out with the flag up.
- The flag lives in memory. After a restart the app shows the ordinary signed-out state, unless the first renewal at
  start is refused as expired again (the usual case after a long absence: the stored credential is still there).
- Texts (research F.6):

| Where | English | Russian |
|---|---|---|
| banner while `sessionExpired` | Your session has expired. Sign in again to upload. | Сессия истекла. Войдите снова, чтобы отправлять записи. |
| an upload parked because of it | Your session has expired. Sign in and press Upload to send this recording. | Сессия истекла. Войдите и нажмите «Отправить в IronMemo», чтобы отправить эту запись. |

The uploader chooses the second text through `TokenProvider::session_expired()` (research F.9); the upload code has no
hook for it yet, see section 15.

## 9. Sign-out and the server logout

`logout` (`commands::sign_out`):

1. the sign-in in progress is cancelled (a waiting browser confirmation is withdrawn);
2. the valid refresh credential and its kind are read (a renewed one still waiting for its write comes first);
3. the stored sign-in is removed with the uploads parked before and after (D47, D69), the access credential dropped and
   `sessionExpired` cleared;
4. for a stapel sign-in, `POST logout/` with `{"refresh_token"}` (note the field name, unlike `token/refresh/`) runs on
   a background thread with a 10 s limit and without an `Authorization` header. Its failure is only logged and never
   reaches the window. It is sent even when the local removal failed. An OAuth sign-in has no server logout.

The local sign-out never waits for the server: the window gets the signed-out account at once.

## 10. What is never logged

- Never: the QR key, the device nonce or its cookie, the scan page URL, the e-mail address, the e-mail code, the
  second-factor challenge or a backup code, an access or refresh credential, `Authorization` headers, request or answer
  bodies, and the server's prose `error` text.
- Logged: the method, the phase and the `LoginError` code of each published state ("sign-in phase changed"), the HTTP
  status, the server's error key from `localizable_error` (reduced to `[a-z0-9._]`, at most 96 characters) and a fixed
  English phrase. Transport failures are reduced to fixed phrases ("the request timed out", "the connection failed"),
  because their own text may contain the URL and with it the QR key; the browser opener's error is dropped for the same
  reason.
- `QrTicket`, `TokenPair` and `Renewed` print no values, and `TokenGrant` cannot be printed at all.
- The HTTP client (ureq) reports through the `log` crate, which the app does not forward to its log file.
- The test `sign_in_secrets_never_reach_the_log` runs a browser confirmation, an e-mail code with a wrong code and a
  second factor, and a refused renewal against a scripted loopback server with the real client, captures every log
  level, and checks that none of these values appears while the phase lines and the error keys do.

## 11. Release and debug builds (answer 35)

| Value | Release build | Debug build |
|---|---|---|
| `IRONMEMO_AUTH_BASE` (sign-in server base) | baked at build time (`option_env!`), default `https://app.ironmemo.com/auth/api/v1/` | the run-time environment variable first, then the baked value |
| `IRONMEMO_OAUTH_AUTHORIZE_URL`, `IRONMEMO_OAUTH_TOKEN_URL`, `IRONMEMO_OAUTH_CLIENT_ID` | baked only; OAuth is off unless all three were baked | run-time first, then baked |

- A release build never reads these variables at run time, so nothing planted in the environment can send a sign-in
  elsewhere.
- Values must use `https` (plain `http` only for loopback test servers) and carry no credentials or fragment; the base
  carries no query. A rejected base switches the browser confirmation and the e-mail code off (logged) instead of
  quietly using another server; a rejected OAuth value switches OAuth off.
- `IRONMEMO_DATA_DIR` and `IRONMEMO_LOG` (research F.8) belong to `paths.rs` and `logging.rs` and are not part of this
  change.

## 12. HTTP details

- User agent of sign-in calls: `IronMemoRecorder/<version> (Windows NT 10.0; Win64; x64)`, so the website's session
  list shows Windows.
- Native TLS with the Windows trust store; redirects are never followed (a 3xx counts as an unusable answer); answers
  are read up to 64 KiB. Limits: 20 s for sign-in calls, 15 s for `token/refresh/`, 10 s for `logout/` and
  `qr/<key>/reject/`.
- Errors are read from the envelope `{localizable_error, error, params}` only: the key, the HTTP status,
  `params.retry_after` (seconds, believed up to 24 h) and `params.attempts_remaining`.

## 13. Window texts

The window shows its own text for each `LoginError`; `LoginState.message` is the English fallback of research F.6,
for example "That code is not right. Check the latest e-mail. 2 attempts left." or "Too many codes requested. Try
again in 45 seconds.". The server's own text is never shown.

## 14. Open points for Viktor (research F.11)

The app does not wait for these; each one changes at most a text or a default.

1. Approve the QR `login_request` for a native desktop client, and let `/qr-confirm` name the device (the generate call
   could store the user agent).
2. On the website, `/login` versus `/sign-in`: does `safeScanRedirect` accept `/auth/api/v1/qr/<key>/scan/` for a
   browser that is signed out?
3. Is `STAPEL_TRUST_PROXY_SSL_HEADER` set, and does the stack's nginx forward `https`? The app builds the scan page
   itself either way.
4. May the app open `/qr-confirm?key=<key>` directly, and what does that page show a signed-out visitor?
5. Can a guest session confirm a `login_request`? The app refuses such a pair anyway.
6. What are the production JWT lifetimes, and does the refresh grace window really use the shared Redis?
7. Any plans for QR throttling or an e-mail captcha? A captcha today makes the e-mail code `unavailable`.
8. OAuth (A2): register a first-party desktop client whose tokens the upload API accepts, or keep OAuth off. It is
   offered only when a build bakes all three values.
9. Sign-ups from the desktop: consent (`ad_consent` is unknown; send `Sec-GPC`? an optional `signup_context`?) and the
   wording of the terms under the e-mail field.
10. Should auth calls carry `X-IronMemo-Client`? The recordings service reads it, the auth code read so far does not;
    the app does not send it.

## 15. Left for other packages

- Upload code: choose the session-expired parking text through `TokenProvider::session_expired()` (research F.9). The
  uploader has no hook for it yet, so `wiring.rs` passes nothing new; once it has one, the token store is the source.
- Window (`main_window.rs`): poll the browser confirmation at once when the main window gains focus (research F.4); the
  worker polls every 5 s meanwhile.
- UI and contract: a notice for `credentials_removed` and the sign-up notice under the e-mail field (research F.5) need
  a field and agreed wording.

## 16. Tests

| Test | What it pins down |
|---|---|
| `qr_generate_takes_the_key_and_the_nonce_cookie` | the key and the `stapel_qr_<key>` nonce come from the generate answer; a bad key or a missing cookie is refused |
| `scan_url_comes_from_the_baked_base_not_the_server_answer` | the page opened is built from the base of this build, whatever `scan_url` the server sends |
| `qr_status_answers_map_to_login_states` | every status answer of section 3 |
| `a_guest_confirmation_is_refused_and_logged_out` | `is_anonymous` pairs end `guestAccount` and are logged out |
| `email_code_request_maps_every_answer`, `email_code_verify_maps_every_answer` | the tables of 4.1 and 4.2 |
| `totp_step_signs_in_or_keeps_the_challenge` | the table of 4.3, code and backup code |
| `stapel_refresh_rotates_and_tells_expired_from_ended` | rotation, the retry after a lost answer, the table of section 7 |
| `an_expired_refresh_sets_session_expired_until_the_next_sign_in` | the flag is up before the removal and stays until a sign-in or a sign-out |
| `sign_out_sends_the_server_logout_in_the_background` | section 9 |
| `login_methods_offer_browser_and_email_code_and_oauth_only_as_fallback` | section 1 |
| `release_builds_read_only_baked_sign_in_values` | section 11 |
| `a_new_sign_in_cancels_the_one_in_progress` | section 2 |
| `legacy_tokens_without_a_kind_are_oauth` | section 6 |
| `sign_in_secrets_never_reach_the_log` | section 10 |

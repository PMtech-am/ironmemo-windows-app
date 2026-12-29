# Microsoft Store submission pack — IronMemo Recorder for Windows

Status: preparation material (2026-12-23). Nothing has been submitted; there is no Partner Center account yet.
Partner Center text is in English; notes for the founder are marked **RU**. Facts and sources: `PACKAGING.md`,
`docs/04-windows-tech-architecture.md` §13–§15 (Store Policies 7.20 = source S82, App capability declarations = S75),
`QUESTIONS.md` F1, F4, F5 and open questions 1–5.

## 1. Two ways into the Store

| | Channel A: list our EXE/MSI | Channel B: Store MSIX |
|---|---|---|
| What is uploaded | a link to our signed installer (`*-setup.exe` and/or `.msi`) at a versioned HTTPS URL | `.msix` built by `packaging/msix/build-msix.ps1 -Channel Store` (makeappx; `tauri build` does not produce MSIX) |
| Who signs | we do: Authenticode certificate chaining to the Microsoft Trusted Root Program, app exe and every PE file signed | Microsoft re-signs the package after certification; no certificate of our own needed |
| Updates | the app updater (Store does not update EXE/MSI listings) | Store only; the app updater stays off |
| Extra review | policy 10.2.9 checks of the installer | restricted capability `runFullTrust` → App Capability Justification, longer certification |
| Cost driver | code-signing: OV Authenticode or Azure Artifact Signing (Basic $9.99/month) | none for signing |
| Build config | `npm run tauri build -- --config packaging/nsis/tauri.microsoftstore.conf.json` (WebView2 offline installer, so the installer is standalone) + signing in CI | `-IdentityName` / `-Publisher` from Partner Center; WebView2 is part of Windows 11 (`MinVersion` 10.0.22000.0) |
| Fallback | — | if the Store rejects B, switch to A (`KILL-CRITERIA.md` K13) |

No EV certificate is needed for either channel: since 2024 EV no longer gives an instant SmartScreen reputation
advantage; OV and Azure Artifact Signing are the options (docs/04 §14).

**RU:** если нет бюджета на подпись — канал B (Store подписывает MSIX сам), но нужна одобренная справка по
`runFullTrust`. Если подпись уже есть (Artifact Signing или OV) — канал A проще проходит проверку и оставляет
наш апдейтер. Можно держать оба листинга не одновременно: начать с одного, второй — запасной.

## 2. Publisher identity (fork F4 — answered by the founder on 2026-12-26: Oxford Construction LLC)

- Default under autopilot: **Oxford Construction LLC** — the party of the current Terms of Service. The same
  legal name must appear everywhere: Partner Center account (company), Authenticode certificate subject
  (channel A), `bundle.publisher` in `src-tauri/tauri.conf.json`, `PublisherDisplayName` in
  `packaging/msix/AppxManifest.xml`.
- The publisher must differ from the product name (Tauri and Store rule), so "IronMemo" alone is not allowed.
- Changing the publisher after release is expensive: for MSIX the package family name changes (users get a new
  app, not an update); for EXE/MSI a new certificate subject restarts SmartScreen reputation.
- **RU:** вопрос 1 в `QUESTIONS.md` решён 26.12.2026 (ответ «а»): издатель — Oxford Construction LLC. Это имя
  идёт в аккаунт Partner Center, в сертификат подписи, в `bundle.publisher` и в `PublisherDisplayName`. Слово
  «Construction» по-прежнему может смутить B2B-ИТ (docs/01); сменить издателя после выпуска дорого.

## 3. Policy 10.2.9 checklist (channel A, EXE/MSI listing)

From Microsoft Store Policies 7.20 (summary in docs/04 §13):

| Requirement | How we meet it |
|---|---|
| Only `.exe` or `.msi` installers | NSIS `*-setup.exe` (per user) and MSI (per machine) from `tauri bundle` |
| Versioned HTTPS URL; the binary behind a URL never changes | one URL per release, e.g. a GitHub Release asset under `/releases/download/v0.1.0/`; a new build always gets a new version and URL. The URL must be public: assets of a private repository are not reachable — use a public release repository or a download host on ironmemo.com (note: the domain expires 2027-02-09, open question 5) |
| Silent install | NSIS: `setup.exe /S`; MSI: `msiexec /i <file>.msi /quiet /norestart` (UAC is allowed for the per-machine MSI) |
| Standalone installer, not a web downloader | build with `packaging/nsis/tauri.microsoftstore.conf.json` (WebView2 `offlineInstaller`) |
| Signed with a certificate chaining to the Microsoft Trusted Root Program; all PE files signed | CI signs the exe, the NSIS uninstaller, the installer and the MSI while bundling (`packaging/nsis/ci-signing.ps1`) |
| Desktop PCs only | x64 build; no Xbox/HoloLens |
| Policy 10.2.5 ("Store-only" distribution) | applies to games and Xbox, not to us; GitHub Releases (channel D) can continue |

Values to enter in Partner Center for the EXE/MSI package: installer URL, architecture x64, silent switch (`/S`
for EXE, `/quiet` for MSI), languages (English; the NSIS installer also contains Russian), return codes default.

## 4. App Capability Justification (channel B, MSIX)

Partner Center asks for it in the submission options because `runFullTrust` is a restricted capability.
Paste as is:

> **runFullTrust.** IronMemo Recorder is a Win32 desktop application (Rust + Tauri, WebView2 UI) packaged as MSIX
> with `EntryPoint="Windows.FullTrustApplication"`. Its core function needs Win32 audio APIs that are not
> available inside an AppContainer: WASAPI process loopback capture (`ActivateAudioInterfaceAsync` with
> `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, include-process-tree) to record the audio of one meeting
> application the user selects, WASAPI endpoint loopback to record the whole PC output when the user chooses
> "Whole PC sound", and a notification-area (tray) icon with a small always-on-top recording indicator.
> The app installs no drivers or services, injects nothing into other processes, does not run elevated, and
> starts recording only after an explicit user action. There is no UWP version of the app.
>
> **microphone.** The microphone is the user's own voice channel of the recording (left channel; the meeting
> audio is the right channel). Capture starts only when the user presses Record after a consent reminder; a red
> recording indicator and timer stay visible while capturing; automatic recording does not exist and launch at
> sign-in is off by default (the startup task is declared with `Enabled="false"`). Audio is encoded locally to
> Opus files and leaves the PC only when the user uploads a finished recording to their own IronMemo account.

Manifest facts the reviewer may check (`packaging/msix/AppxManifest.xml`): `<rescap:Capability
Name="runFullTrust"/>` comes before `<DeviceCapability Name="microphone"/>` (schema order); deep link
`uap:Protocol Name="ironmemo"` (sign-in callback); `desktop:StartupTask Enabled="false"`; no other capabilities.
`<uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>` in `<Properties>` (uap17 is listed in IgnorableNamespaces;
MaxVersionTested 10.0.26100.0): on Windows 11 24H2 and later a Store update waits until the app is closed instead of
closing a recording in progress; required Windows updates and restarts still close the app.

## 5. Privacy policy and data disclosures

- A Privacy policy URL is required: the app uses the microphone and records other applications' audio, which
  is personal information. Use the IronMemo privacy policy page on ironmemo.com (**RU:** точный URL подтверждает
  основатель; в docs/01 упоминается Privacy 3.0 и смена стороны договора между ALCHEMAX LLC и Oxford Construction LLC).
- The policy must name the same legal entity as the Store publisher and must cover the desktop app: what is
  recorded (microphone + one app or the whole PC output), local storage (Documents\IronMemo Recordings, local
  journal), upload only after a user action, retention by plan, that staff may open recordings on some plans
  (Privacy 3.0), no analytics or trackers in the desktop app, sign-in through the system browser.
- Store "data collection" questions: the desktop app itself sends no telemetry and contains no third-party
  analytics, crash reporters or ad SDKs; network access goes only to the IronMemo API and the storage host it
  returns for uploads (`PROTOCOL.md` §5).
- Consent: the app reminds the user before every recording to get everyone's consent (California Penal Code
  632). The listing text below repeats this.

## 6. Age rating (IARC questionnaire) — expected answers

- Violence, sexual content, gambling, controlled substances, crude humour: none.
- User-to-user communication or user-generated content shared with other users: no (recordings go only to the
  user's own account; the app does not let people talk to each other).
- Location sharing: no. Unrestricted web browsing: no (the UI loads only bundled files).
- Digital purchases inside the app: no; credits are bought on the website. Check Store policy 10.8 at
  submission time if a "Top up credits" link opens the website from the app.
- Expected result: the lowest age band (3+/Everyone). The final rating comes from the questionnaire.
- **RU (ответ основателя 3Б, 26.12.2026):** открыть и другие страны. Сейчас Terms говорят «offered and supported
  for use in the United States», а 52 % регистраций — СНГ, поэтому порядок такой: (1) юрист меняет Terms
  (страны, применимое право, обработка данных и передача за границу, возрастные ограничения стран); (2) Privacy
  Policy и раздел 5 сверяются с новыми Terms; (3) только потом в Partner Center → Availability → Markets
  выбираются рынки. Пока Terms не изменены, листинг остаётся только для США. Санкционные ограничения на
  отдельные страны проверяет тот же юрист; Store сам скрывает недоступные рынки.

## 7. Listing text (English)

- **Product name:** IronMemo Recorder
- **Category:** Productivity
- **Short description (≤ 100 characters):** Record your mic and one meeting app, then send it to IronMemo.
- **Description:**

  IronMemo Recorder is a small tray recorder for your calls. Pick the meeting app — Zoom, Google Meet in your
  browser, Slack, Discord, Telegram or another app — and it records that app's sound together with your
  microphone, without inviting a bot into the meeting. Microsoft Teams calls are recorded with the
  "Whole PC sound" option.

  - Your voice and the other side go to separate stereo channels.
  - Recordings are saved on your PC as compact Opus files while you record, so a crash or a power cut loses
    at most a few seconds.
  - When you stop, upload the recording to your IronMemo account for transcription and notes, or export it as
    .opus or .wav.
  - A red indicator and timer are always visible while recording. Nothing records automatically, and the app
    does not start with Windows unless you turn that on.
  - Before every recording the app reminds you to get everyone's consent.
  - No ads, no analytics, no trackers.

  Requires an IronMemo account for uploads (local recording and export work without one).
- **Channel B (MSIX) only, add to the description:** "Uninstalling the app removes its settings and upload
  queue; recordings saved in Documents\IronMemo Recordings stay on your PC." Windows deletes the AppData of a
  packaged app on uninstall (`PACKAGING.md` §3); the recordings folder is not redirected.
- **Keywords:** meeting recorder, call recorder, Zoom recorder, record Google Meet, audio recorder, transcription
- **What's new (0.1.0):** First release.
- **Not allowed in the listing** (they are not true for this app, docs/02 §5): meeting bots, "joins your meetings",
  AI agents, integrations, "GDPR compliant".
- **Screenshots:** at least one 1366×768 or larger screenshot of the main window and the recording indicator,
  taken from the real app after integration (the current build is a skeleton).

## 8. What the founder does by hand

1. Publisher legal entity: decided, Oxford Construction LLC (section 2, answer 1). Markets: other countries
   too (answer 3 Б), but only after counsel has updated the Terms; until then the US only (section 6).
2. Create a company developer account in Partner Center under that entity; pass the identity and company
   verification (it can take days); check the current registration fee on the sign-up page.
3. Reserve the app name "IronMemo Recorder" (Apps and games → New product → MSIX or PWA app, or EXE/MSI app).
4. Channel B: open Product management → Product identity and copy `Package/Identity/Name`,
   `Package/Identity/Publisher` and `Package/Properties/PublisherDisplayName`; put them into the CI variables
   `MSIX_STORE_IDENTITY_NAME` and `MSIX_STORE_PUBLISHER` (or pass them to `build-msix.ps1 -Channel Store`).
5. Channel A: obtain signing (Azure Artifact Signing account or an OV certificate) and store it as secrets of the
   GitHub Environment `release-windows`; publish signed installers at a public versioned HTTPS URL.
6. Publish the privacy policy covering the desktop app (section 5) and enter its URL.
7. Fill in the IARC questionnaire, the listing text (section 7), screenshots and the App Capability
   Justification (section 4, channel B only), then submit.

**RU:** шаги 1–7 — только руками: нужны юрлицо, оплата, проверка личности и решения основателя; скрипты и CI
здесь ничего не делают сами.

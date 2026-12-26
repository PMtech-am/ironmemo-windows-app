# IronMemo Recorder for Windows — note for corporate IT and EDR teams

Applies to release 0.1.x. Paths, registry keys and switches below were read from the installers built from this
repository (Tauri 2.13.1 NSIS and WiX templates) and from `PROTOCOL.md`; the network list is `PROTOCOL.md` §5.
Publisher: Oxford Construction LLC. Product: IronMemo Recorder (`com.ironmemo.recorder`).

## 1. What the app does

A small tray recorder for calls. It records two things into one stereo Opus file on the PC:

| Channel | How Windows gives it the audio |
|---|---|
| Left: the user's microphone | WASAPI shared-mode capture of the selected microphone (a Bluetooth headset mic is never picked automatically) |
| Right: one meeting app the user picks (Zoom, Google Meet in Chrome/Edge, Slack, Discord, Telegram, WhatsApp) | WASAPI **process loopback**: `ActivateAudioInterfaceAsync` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, including the app's process tree. Documented for Windows 11 and Windows Server 2022 (build 20348+); on Windows 10 2004–22H2 (builds 19041–19045) it is used only after the app's own self-test passes, otherwise the user records "Whole PC sound" |
| Right, "Whole PC sound" option (used for Microsoft Teams) | WASAPI device loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`) of the default output device |

Recording starts only after the user ticks a consent box and presses Record; a red always-on-top indicator with a
timer stays visible. Uploads happen only when the user sends a finished recording (auto-send is off by default).

The app does **not**: install drivers, virtual audio devices, services or scheduled tasks; inject code into or read
the memory of other processes; capture the screen or keystrokes (global hotkeys Ctrl+Alt+Shift+R/B/P are
registered with `RegisterHotKey`, no keyboard hook); record automatically; open listening network ports (the UI is
served from inside the process); need administrator rights for the per-user NSIS installer.

Other OS touch points: one Windows Credential Manager entry (service `IronMemo Recorder`, account
`refresh-token`, split into `refresh-token.0..N` when long); the URL scheme `ironmemo://` (sign-in callback only);
the clipboard (write only, when the user copies the consent notice). Through the Windows shell it opens the default
browser (sign-in, website links) and File Explorer ("Open folder").

## 2. Binaries, folders and registry

| | NSIS `*-setup.exe` (per user) | MSI (per machine) | MSIX |
|---|---|---|---|
| Program | `%LOCALAPPDATA%\IronMemo Recorder\ironmemo-recorder.exe` + `uninstall.exe` | `C:\Program Files\IronMemo Recorder\ironmemo-recorder.exe` | `C:\Program Files\WindowsApps\<package full name>\ironmemo-recorder.exe` (read-only, per user) |
| Admin rights | no | yes (UAC) | no |
| Shortcuts | Start menu + desktop (`/NS` skips both) | Start menu + public desktop | Start menu |
| URL scheme | `HKCU\Software\Classes\ironmemo` | `HKLM\Software\Classes\ironmemo` | `uap:Protocol` in the package manifest |
| Uninstall entry | `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\IronMemo Recorder` | MSI entry, UpgradeCode `da8d0cc5-81fd-5381-bb63-bd07e8006e7b` | Settings → Apps; `Get-AppxPackage` |
| Other keys | `HKCU\Software\Oxford Construction LLC\IronMemo Recorder` (install folder, installer language) | `HKLM\Software\Oxford Construction LLC\IronMemo Recorder` (`InstallDir`) | — |
| Launch at sign-in (off by default) | HKCU `...\CurrentVersion\Run` value `IronMemo Recorder` | same | `desktop:StartupTask`, declared disabled |

Child processes: `msedgewebview2.exe` (Microsoft Edge WebView2 Runtime, signed by Microsoft) for the window.

Data (all builds): `%LOCALAPPDATA%\com.ironmemo.recorder\` holds the app data (journal `outbox.sqlite3`, logs,
`settings.json`) and the WebView2 profile; it is not the NSIS install folder. Recordings `Documents\IronMemo Recordings\` (one
folder per recording with 30–60 s `seg-*.opus` files; exports and the diagnostics zip in `exports\`). For the
MSIX, Windows redirects newly created AppData files into a private per-user, per-package location and removes it
on uninstall. Uninstalling never deletes recordings.

## 3. Silent install and uninstall

```
:: NSIS, per user: run as the signed-in user, NOT as SYSTEM (as SYSTEM it installs into the SYSTEM profile)
IronMemo-Recorder_0.1.0_x64-setup.exe /S
IronMemo-Recorder_0.1.0_x64-setup.exe /S /NS            (/NS = no Start menu and desktop shortcuts)
"%LOCALAPPDATA%\IronMemo Recorder\uninstall.exe" /S

:: MSI, per machine (elevated)
msiexec /i "IronMemo-Recorder_0.1.0_x64_en-US.msi" /quiet /norestart /l*v "%TEMP%\ironmemo-msi.log"
msiexec /x "IronMemo-Recorder_0.1.0_x64_en-US.msi" /quiet /norestart
```

MSIX comes from the Microsoft Store once the listing is live (Store app, or `winget install --source msstore`
with the product ID from the Store page). Removal: `Get-AppxPackage *IronMemoRecorder* | Remove-AppxPackage`.
The `*_test.msix` + `.cer` from CI are signed with a throwaway self-signed certificate: internal testers only,
never for a fleet.

- Installer exit code 0 means success; for the uninstaller see below (`/S` install and uninstall are exercised by
  `packaging/tests/silent-install-test.ps1`).
- In silent mode the NSIS installer and uninstaller close a running IronMemo Recorder through the Restart Manager
  (exact exe path, forced). Do not push updates while people record: the recording is cut, and the crash journal
  is designed to restore it on the next start minus the last few seconds.
- `uninstall.exe /S` returns 0 at once: the NSIS uninstaller copies itself to `%TEMP%` as `Un.exe`, starts the copy
  and exits; the copy does the work. Before it deletes anything, the copy (and the installer, before it replaces an
  installed copy: reinstall or update) asks the Restart Manager which processes have the exe open. Processes of other
  accounts that it may not close are waited out for up to 10 s (an installer hook added to the stock Tauri script).
  Measured on Windows 11: the system service Inventory and Compatibility Appraisal (`InventorySvc` in `svchost.exe`,
  session 0) briefly reads a freshly run exe within about two seconds after the app exits; antivirus scans can do the
  same. If such a process still has the exe open after 10 s, the copy stops before deleting anything (the Tauri
  script calls `Abort`; NSIS documents exit code 2 for that) and the installer ends with an error. In scripts, check
  afterwards that `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\IronMemo Recorder` is gone, and run the
  uninstaller again if not. To see what the installer or uninstaller found, set the environment variable
  `IRONMEMO_NSIS_HOOK_LOG` to a file path before starting it: each check (with the process ID, name and service of
  the first process that has the exe open) and the decision are appended to that file.
- Newer MSI versions replace older ones; downgrades are refused.
- Use one installer type per machine: the MSI looks up the folder of an earlier NSIS install in
  `HKCU\Software\Oxford Construction LLC\IronMemo Recorder` and reuses it when found.
- If the WebView2 Runtime is missing (rare on Windows 11), the NSIS/MSI installer runs Microsoft's WebView2
  bootstrapper, which downloads the runtime from Microsoft.
- `uninstall.exe /S /DELETEAPPDATA` also removes `%APPDATA%\com.ironmemo.recorder` and
  `%LOCALAPPDATA%\com.ironmemo.recorder`.

## 4. Network destinations

Outbound HTTPS (TCP 443) only; nothing inbound.

| Destination | When |
|---|---|
| `app.ironmemo.com` (or the configured `apiBaseUrl` host) | sign-in, credit balance, creating recordings and upload sessions |
| storage host from the presigned upload URL (https only; chosen by the IronMemo API) | uploading a finished recording after the user clicks Send |
| `authorize_url` / `token_url` from the configuration | sign-in only (the page opens in the default browser) |
| GitHub Releases (github.com and its download hosts) | update checks, only in builds with the updater; never in the MSIX |

No analytics, trackers, crash reporters, third-party fonts or CDNs; WebView2 loads only files bundled in the
app (CSP `default-src 'self'`). Local recording and export work fully offline.

The Edge WebView2 Runtime's own background traffic is switched off as well: the app starts every WebView2 window with
`--disable-background-networking --disable-component-update --disable-domain-reliability --no-pings` (plus Tauri's
default `--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection`). Measured on Windows 11 with a fresh
profile and the main window open: without these switches the runtime opened `edge.microsoft.com:443` (component
updater) and a second Microsoft address within 150 s of idle; with them, no outbound connection from the app's
process tree in 300 s (414 socket samples; `tests-e2e/measure-network.ps1`, docs/07-test-report.md).

One exception was seen, and it is not the app's own traffic: on 2026-12-24, in 9 of 13 test runs between 17:37 and
19:04 (local time), the WebView2 browser process opened TLS connections to 52.96.0.0/14, port 443 - the range
Microsoft publishes for Exchange Online (Microsoft 365 endpoint list, ID 1) - right after the runtime loaded its
Microsoft account components (OneAuth, Web Account Manager). None of the 12 runs after that did. IronMemo does not turn
on single sign-on and does not send these requests; the switches above do not cover them. If your EDR reports
`msedgewebview2.exe` (child of `ironmemo-recorder.exe`) -> 52.96.0.0/14:443, this is that runtime behaviour.

### Tolerated WebView2 runtime traffic (decision of 2026-12-26)

On 2026-12-26 IronMemo's founder answered question 29 of `QUESTIONS.md` with option A ("acceptable: list these
addresses for the clients' IT departments"): this runtime traffic is accepted and listed here instead of being switched
off. Besides the app's own destinations, the release network test (`tests-e2e/measure-network.ps1`) tolerates exactly
this row:

| Destination | Protocol and port | Allowed only for | Where the range comes from |
|---|---|---|---|
| 52.96.0.0/14 | TCP 443, outgoing | the WebView2 browser process: `msedgewebview2.exe` whose parent process is `ironmemo-recorder.exe` | Measured on 2026-12-24 (9 of 13 runs between 17:37 and 19:04): 8 distinct addresses were logged (52.96.122.82, 52.96.165.50, 52.96.165.146, 52.96.173.226, 52.96.184.2, 52.96.186.162, 52.96.189.18, 52.97.109.146), and each of the 6 runs that recorded the owning process names the WebView2 browser process. The range is the block Microsoft publishes for Exchange Online (Microsoft 365 endpoint list, worldwide instance, entry ID 1, read 2026-12-25); the logged addresses are a sample of it |

The test still fails, on purpose, for:

- the same addresses from `ironmemo-recorder.exe` itself or from any other `msedgewebview2.exe` process of the app
  (the runtime's renderer, GPU and utility processes, children of the browser process): the recorder's own traffic
  goes only to the destinations listed at the start of this section;
- any other address from WebView2, including the rest of Microsoft's Exchange Online entry (for example 40.96.0.0/13
  and its IPv6 blocks) and the neighbouring Exchange Online block 52.100.0.0/14, none of which was seen;
- the two Microsoft addresses the runtime contacted before the switches above were added (`edge.microsoft.com` at
  150.171.27.11, the component updater, and 52.123.247.81): seeing them again would mean the switches stopped working;
- the tolerated block on another port (for example TCP 80), and any incoming connection.

For IT and EDR teams:

- Outbound rules per process: allow `msedgewebview2.exe` (child of `ironmemo-recorder.exe`) -> 52.96.0.0/14, TCP 443.
  Proxies that filter by name can use the host names Microsoft lists for the same entry (`outlook.office.com`,
  `outlook.office365.com`, `outlook.cloud.microsoft`); which name the runtime looked up was not recorded, so the
  address range is the measured part. The test PC reached these servers over IPv4 only; whether the runtime uses the
  IPv6 blocks of the same Microsoft entry on IPv6 networks was not measured.
- Blocking this traffic instead is your call: IronMemo does not use these connections (its window shows only files
  bundled in the app). How the runtime behaves when they are blocked has not been tested.
- Do not extend the rule to `ironmemo-recorder.exe` or to other Microsoft 365 ranges: IronMemo needs neither.

## 5. Verify a download (SHA256 and signature)

Every release has `SHA256SUMS.txt` (lines `<sha256>  <file name>`).

```powershell
$f = 'IronMemo-Recorder_0.1.0_x64-setup.exe'
$expected = ((Get-Content .\SHA256SUMS.txt) | Where-Object { $_ -like "*  $f" }).Split(' ')[0]
(Get-FileHash -Algorithm SHA256 $f).Hash -eq $expected      # True = file matches the release
certutil -hashfile IronMemo-Recorder_0.1.0_x64-setup.exe SHA256
Get-AuthenticodeSignature .\IronMemo-Recorder_0.1.0_x64-setup.exe | Format-List Status, SignerCertificate
```

Installers are Authenticode-signed only once code signing is set up in the release pipeline (Azure Artifact
Signing or an OV certificate). Until then `Get-AuthenticodeSignature` reports `NotSigned` and the SHA256 from
the release page is the integrity check. Store MSIX packages are signed by Microsoft.

## 6. Kaspersky, Microsoft Defender and other EDR

**Why it may be flagged:** it captures audio of other processes and the microphone (a spyware-like pattern), it
is a new low-prevalence binary (unsigned until signing is in place), it writes a file every 30–60 s and flushes
audio about once a second while recording, registers `ironmemo://` under `HKCU\Software\Classes`, writes a
Credential Manager entry, and the NSIS uninstaller copies itself to `%TEMP%` and runs from there.

**What to allowlist, best first:**
1. The publisher certificate (signed releases): signer `Oxford Construction LLC`. With Azure Artifact Signing
   the leaf certificate changes every few days, so allow by publisher name and issuer, not by thumbprint.
2. The SHA256 of each release file (from `SHA256SUMS.txt`); it changes with every version.
3. The path of `ironmemo-recorder.exe` (section 2). The NSIS path is user-writable, so this is the weakest rule.

Also allow microphone and audio capture for the app in any device-control or privacy module, and keep its
`msedgewebview2.exe` children allowed. Outbound network rules per process: the app's destinations are listed in
section 4; its WebView2 browser process may also reach 52.96.0.0/14 on TCP 443 (section 4, "Tolerated WebView2
runtime traffic").

**Kaspersky:** Kaspersky products restrict what untrusted or restricted applications may access, which can include
audio recording devices, and may quarantine new unsigned executables. If recordings come out silent or the app
does not start, add the app to trusted applications by certificate or hash in the Kaspersky policy (Kaspersky
Security Center for managed fleets). Component names differ between product versions; check the Kaspersky
documentation for your version. Building from source: on our development PC Kaspersky blocked freshly compiled
Rust build scripts with "access denied" (os error 5); the workaround is in `packaging/README.md`.

**Microsoft Defender and Windows:**
- SmartScreen may show "Windows protected your PC" for a new or unsigned download; signed releases build
  reputation over time. The Store package is not affected.
- Smart App Control (Windows 11) can block unsigned apps and has no per-app exceptions: use a signed release
  or the Store package.
- Controlled folder access protects `Documents`: allow `ironmemo-recorder.exe` (Windows Security → Virus & threat
  protection → Ransomware protection) or move the recordings folder, otherwise saving recordings fails.
- The attack surface reduction rule "Block executable files from running unless they meet a prevalence, age, or
  trusted list criterion" can block a new release: add a file hash or certificate indicator.
- Microphone privacy: Settings → Privacy & security → Microphone must allow microphone access and "Let desktop
  apps access your microphone" (NSIS/MSI); the MSIX appears in the per-app list.

**Other EDR (CrowdStrike, SentinelOne and similar):** expect the behaviours above; allow by certificate or hash.
Besides its own WebView2 children, the app starts other programs only through the Windows shell (browser,
File Explorer).

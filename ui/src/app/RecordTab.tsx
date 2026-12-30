// "Запись" tab: before the start (docs/05 3.1), during the recording (3.2) and after Stop (3.3).
import { useEffect, useRef, useState, type KeyboardEvent } from 'react';
import type {
  AppSource,
  ExportFormat,
  KnownApp,
  MicrophoneInfo,
  PlatformCapabilities,
  RecordingInfo,
  Settings,
  SourceSpec,
  StartRequest,
  Warning,
} from '../contract/ipc';
import type { Dict } from '../i18n';
import { en } from '../i18n/en';
import { Banner, PlayingIcon, Timer, useElapsed, VuMeters, type BannerAction } from './components';
import { interruptedText, remoteSessionHint, uploadErrorText } from './displayRules';
import { stopError, stopErrorText } from './endOfRecording';
import { fileName, hms, megabytes } from './format';
import { call } from './ipc';
import { defaultMicrophone, micOptions, microphoneRole, offersMicrophonePrivacy, openMicrophonePrivacy } from './microphones';
import { isActive, useModel, type Model } from './model';
import { SessionExpiredBanner } from './SignIn';
import { canSignIn, sessionExpired } from './signInRules';
import { creditsUnknown, knownCreditsPerMinute, warningKind, warningText, wholePcAlternatives } from './warnings';

// ---------------------------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------------------------

const APP_ICONS: Record<KnownApp, { color: string; text: string }> = {
  zoom: { color: '#2d8cff', text: 'Z' },
  teams: { color: '#5b5fc7', text: 'T' },
  chrome: { color: '#34a853', text: 'C' },
  edge: { color: '#0f7bd6', text: 'E' },
  telegram: { color: '#27a7e7', text: 'Tg' },
  whatsapp: { color: '#25d366', text: 'W' },
  discord: { color: '#5865f2', text: 'D' },
  slack: { color: '#611f69', text: 'S' },
};

export const WHOLE_PC = 'all';

export interface SourceRow {
  key: string;
  label: string;
  sub: string;
  playing: boolean;
  icon: { color: string; text: string };
  hint: string | null;
  spec: SourceSpec;
}

function wholePcSpec(t: Dict, label = t.sources.wholePc): SourceSpec {
  return { kind: 'systemOutput', deviceId: null, label };
}

function appKey(app: AppSource): string {
  return `${app.rootPid}:${app.exeName}`;
}

/** Whether single-app capture may be offered (docs/05 3.1: builds below 20348). */
export function appsAllowed(caps: PlatformCapabilities | null, settings: Settings | null): boolean {
  if (!caps) return false;
  if (caps.processCapture === 'official') return true;
  return caps.processCapture === 'experimental' && settings?.processCaptureSelfTest === true;
}

export function sourceRows(t: Dict, apps: AppSource[], caps: PlatformCapabilities | null, settings: Settings | null): SourceRow[] {
  const rows: SourceRow[] = [];
  if (appsAllowed(caps, settings)) {
    const experimental = caps?.processCapture === 'experimental';
    for (const app of apps) {
      const viaSystem = app.knownApp === 'teams' || app.notes.includes('callAudioNeedsSystemOutput');
      const label = app.notes.includes('allBrowserTabs') ? t.sources.allTabs(app.label) : app.label;
      const parts = viaSystem
        ? [t.sources.teamsSub]
        : [
            app.playing ? t.sources.playing : t.sources.silent,
            t.sources.processes(app.processCount),
            app.notes.includes('accessLimited') ? t.sources.accessLimited : '',
            experimental ? t.sources.experimental : '',
          ];
      rows.push({
        key: appKey(app),
        label,
        sub: parts.filter(Boolean).join(' · '),
        playing: app.playing,
        icon: app.knownApp ? APP_ICONS[app.knownApp] : { color: '#9ca3af', text: (app.label.trim()[0] ?? '?').toUpperCase() },
        hint: viaSystem ? t.sources.teamsHint : null,
        spec: viaSystem
          ? wholePcSpec(t, `${app.label} · ${t.sources.wholePcLower}`)
          : { kind: 'processTree', rootPid: app.rootPid, rootStartedAtMs: app.rootStartedAtMs, exeName: app.exeName, label: app.label },
      });
    }
  }
  rows.push({
    key: WHOLE_PC,
    label: t.sources.wholePc,
    sub: t.sources.wholePcSub,
    playing: false,
    icon: { color: '#6b7280', text: '∑' },
    hint: null,
    spec: wholePcSpec(t),
  });
  return rows;
}

export function effectiveSource(rows: SourceRow[], selected: string | null): SourceRow {
  const chosen = rows.find((r) => r.key === selected);
  if (chosen) return chosen;
  return rows.find((r) => r.playing && r.key !== WHOLE_PC) ?? rows[rows.length - 1];
}

function SourceList({ rows, selected }: { rows: SourceRow[]; selected: SourceRow }) {
  const m = useModel();
  const { t } = m;
  const [showAll, setShowAll] = useState(false);
  const foldable = rows.filter((r) => !r.playing && r.key !== selected.key && r.key !== WHOLE_PC);
  const visible = showAll ? rows : rows.filter((r) => !foldable.includes(r));
  return (
    <div className="src" role="radiogroup" aria-label={t.sources.group}>
      {visible.map((row) => {
        const on = row.key === selected.key;
        return (
          <label key={row.key} className={`row${on ? ' sel' : ''}`} data-src={row.key}>
            <input
              type="radio"
              name="source"
              className="sr-only"
              checked={on}
              onChange={() => m.setSelectedSource(row.key)}
            />
            <span className="ico" style={{ background: row.icon.color }} aria-hidden="true">
              {row.icon.text}
            </span>
            <span className="nm">
              {row.label}
              <small>{row.sub}</small>
            </span>
            {row.playing && <PlayingIcon label={t.sources.playingIcon} />}
          </label>
        );
      })}
      {selected.hint && <p className="muted hint">{selected.hint}</p>}
      {foldable.length > 0 && !showAll && (
        <button type="button" className="more" id="showAll" onClick={() => setShowAll(true)}>
          {t.sources.showAll(foldable.length)}
        </button>
      )}
      {showAll && foldable.length > 0 && (
        <button type="button" className="more" id="showAll" onClick={() => setShowAll(false)}>
          {t.sources.collapse}
        </button>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Microphone
// ---------------------------------------------------------------------------------------------

export function initialMic(settings: Settings | null, mics: MicrophoneInfo[]): string {
  if (settings?.microphoneId && mics.some((m) => m.deviceId === settings.microphoneId)) return settings.microphoneId;
  if (settings?.preferBuiltinMicrophone) return mics.find((m) => m.isBuiltin)?.deviceId ?? '';
  return '';
}

function MicSelect({ value }: { value: string }) {
  const m = useModel();
  const { t, microphones } = m;
  const role = microphoneRole(m.settings);
  const device = value === '' ? defaultMicrophone(microphones, role) : microphones.find((x) => x.deviceId === value);
  const builtin = microphones.find((x) => x.isBuiltin && !x.isBluetooth);
  const keptKey = value || 'default';
  // The HFP warning is for a headset in hands-free mode; Bluetooth LE Audio keeps the headphones' quality (D77).
  const showBt = device?.isHandsFree === true && m.btKept !== keptKey;
  const remote = remoteSessionHint(t, m.caps);
  const banner = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (showBt) banner.current?.scrollIntoView({ block: 'nearest' });
  }, [showBt]);
  return (
    <div>
      <p className="sec-title">{t.mic.title}</p>
      <select id="micSel" aria-label={t.mic.title} value={value} onChange={(e) => m.setSelectedMic(e.target.value)}>
        {micOptions(t, microphones, role).map((option) => (
          <option key={option.value || 'default'} value={option.value}>
            {option.label}
          </option>
        ))}
      </select>
      {remote && (
        <p className="muted hint" id="remoteHint">
          {remote}
        </p>
      )}
      {showBt && (
        <div style={{ marginTop: 8 }} ref={banner}>
          <Banner
            kind="warn"
            actions={[
              ...(builtin ? [{ label: t.mic.useBuiltin, onClick: () => m.setSelectedMic(builtin.deviceId) }] : []),
              {
                label: t.mic.keepHeadset,
                onClick: () => {
                  m.setBtKept(keptKey);
                  m.notify(t.mic.keptToast);
                },
              },
            ]}
          >
            {t.mic.btWarning}
          </Banner>
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Credits
// ---------------------------------------------------------------------------------------------

function CreditsLine() {
  const m = useModel();
  const { t, account } = m;
  if (!account?.signedIn) return <p className="muted">{t.credits.local}</p>;
  // The free allowance and the wallet both pay for processing (credits lift the free cap, D45): show both when known.
  const free = account.freeCapSeconds !== null ? <p className="muted">{t.credits.free(Math.round(account.freeCapSeconds / 60))}</p> : null;
  if (account.creditsBalance === null) return free ?? <p className="muted">{t.credits.unknown}</p>;
  const topUp = (
    <button type="button" className="link" onClick={() => void call('open_link', { target: { kind: 'pricing' } }).catch(m.fail)}>
      {t.credits.topUp}
    </button>
  );
  // D138: without the server's price nothing is worked out (no guessed 1 credit per minute).
  const perMinute = knownCreditsPerMinute(account);
  if (perMinute === null) {
    return (
      <>
        {free}
        <p className="muted" data-credits="price-unknown">
          {t.credits.priceUnknown(account.creditsBalance)} {topUp}
        </p>
      </>
    );
  }
  const minutes = Math.floor(account.creditsBalance / perMinute);
  if (minutes < 60) {
    return (
      <>
        {free}
        <p className="muted">
          {t.credits.low(Math.max(0, minutes))} {topUp}
        </p>
      </>
    );
  }
  return (
    <>
      {free}
      <p className="muted">{t.credits.perMinute(perMinute, Math.floor(minutes / 60))}</p>
    </>
  );
}

function LiveCredits() {
  const m = useModel();
  const elapsed = useElapsed(m.status, m.statusAt);
  if (!m.account?.signedIn) return <p className="muted">{m.t.credits.liveLocal}</p>;
  const perMinute = knownCreditsPerMinute(m.account);
  if (perMinute === null) return <p className="muted">{m.t.credits.livePriceUnknown}</p>;
  const minutes = Math.floor(elapsed / 60_000) + 1;
  return <p className="muted">{m.t.credits.live(Math.max(1, Math.ceil(minutes * perMinute)))}</p>;
}

// ---------------------------------------------------------------------------------------------
// Consent notice
// ---------------------------------------------------------------------------------------------

export function noticeText(m: Model): string {
  // The English notice always goes first: participants may not read Russian.
  return m.lang === 'ru' ? [en.notice.chat, m.t.notice.chat].join('\n') : en.notice.chat;
}

async function copyNotice(m: Model) {
  try {
    await call('copy_consent_notice', { text: noticeText(m) });
    m.markNoticeCopied();
    m.notify(m.t.consent.copied);
  } catch (err) {
    m.fail(err);
  }
}

function linkKey(action: () => void) {
  return (e: KeyboardEvent) => {
    if (e.key === 'Enter' || e.key === ' ') {
      e.preventDefault();
      action();
    }
  };
}

// ---------------------------------------------------------------------------------------------
// Before the start
// ---------------------------------------------------------------------------------------------

function persistentBanner(m: Model): Warning | null {
  // The build note under the source list already explains missing single-app capture.
  const buildNote = m.caps?.processCapture === 'unavailable';
  // While the sign-in has expired its own banner says why uploads stop (founder answer 30 А), not "upload failed".
  const expired = sessionExpired(m.account);
  return (
    m.warnings.find(
      (w) =>
        w.code === 'offline' || (w.code === 'uploadFailed' && !expired) || (w.code === 'processCaptureUnavailable' && !buildNote),
    ) ?? null
  );
}

export async function retryQueued(m: Model) {
  const list = m.recordings ?? [];
  // A recording without audio has nothing to upload (D103).
  const pending = list.filter((r) => (r.state === 'queued' || r.state === 'failed') && r.durationMs > 0);
  m.notify(m.t.history.retrying);
  for (const r of pending) {
    try {
      await call('upload_recording', { id: r.id });
    } catch (err) {
      m.fail(err);
      return;
    }
  }
  m.refreshRecordings();
}

function Setup({ rows, source, mic }: { rows: SourceRow[]; source: SourceRow; mic: string }) {
  const m = useModel();
  const { t } = m;
  const persistent = persistentBanner(m);
  if (m.engineMissing) {
    return (
      <>
        <SessionExpiredBanner />
        <Banner kind="info">{t.engine.missing}</Banner>
        <VuMeters />
        <CreditsLine />
      </>
    );
  }
  const apps = m.caps?.processCapture;
  return (
    <>
      <SessionExpiredBanner />
      {persistent && (
        <WarningBanner
          warning={persistent}
          actions={
            persistent.code === 'processCaptureUnavailable'
              ? []
              : [{ label: t.warnings.retryNow, onClick: () => void retryQueued(m) }]
          }
        />
      )}
      <div>
        <p className="sec-title">{t.sources.title}</p>
        <SourceList rows={rows} selected={source} />
        {apps === 'unavailable' && <p className="muted">{t.sources.buildUnavailable}</p>}
        {apps === 'experimental' && !appsAllowed(m.caps, m.settings) && <p className="muted">{t.sources.buildExperimental}</p>}
      </div>
      <MicSelect value={mic} />
      <VuMeters />
      <CreditsLine />
    </>
  );
}

export function ConsentFooter({ source, mic }: { source: SourceRow; mic: string }) {
  const m = useModel();
  const { t } = m;
  const [busy, setBusy] = useState(false);
  const hotkey = m.settings?.hotkeys.startStop ?? 'Ctrl+Alt+Shift+R';
  const disabled = !m.consent || m.engineMissing || busy;
  const start = async () => {
    if (disabled) return;
    setBusy(true);
    const request: StartRequest = {
      source: source.spec,
      microphoneId: mic === '' ? null : mic,
      // The shell replaces it with the saved setting (revision 2, question 20).
      microphoneRole: microphoneRole(m.settings),
      recordMicrophone: true,
      consentConfirmed: m.consent,
      noticeCopied: m.noticeCopied,
      title: null,
    };
    try {
      await call('start_recording', { request });
      m.applyStatus(await call('get_status'));
    } catch (err) {
      m.fail(err);
    } finally {
      setBusy(false);
    }
  };
  const hint = m.engineMissing ? t.engine.recordDisabled : m.consent ? hotkey : t.consent.needConsent;
  return (
    <div className="footer on" aria-label={t.consent.label}>
      <div className="consentrow">
        <div className="cbox">
          <label>
            <input type="checkbox" id="consent" checked={m.consent} onChange={(e) => m.setConsent(e.target.checked)} />
            {t.consent.label}
          </label>
          <div className="links">
            <a id="copyNotice" role="button" tabIndex={0} title={t.consent.copyNoticeFull} onClick={() => void copyNotice(m)} onKeyDown={linkKey(() => void copyNotice(m))}>
              {t.consent.copyNotice}
            </a>
            <a
              id="phoneScript"
              role="button"
              tabIndex={0}
              onClick={() => m.notify(t.consent.phoneToast(t.notice.phone), 7000)}
              onKeyDown={linkKey(() => m.notify(t.consent.phoneToast(t.notice.phone), 7000))}
            >
              {t.consent.phone}
            </a>
          </div>
          <span className="muted">
            {t.consent.law} {hint}
          </span>
        </div>
        <button
          type="button"
          className="recbtn"
          id="recBtn"
          aria-label={busy ? t.record.starting : t.record.start}
          title={`${t.record.start} (${hotkey})`}
          disabled={disabled}
          onClick={() => void start()}
        >
          {busy ? t.record.starting : t.record.start}
        </button>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Warnings during the recording (docs/05 3.2 and 7)
// ---------------------------------------------------------------------------------------------

function WarningBanner({ warning, actions }: { warning: Warning; actions: BannerAction[] }) {
  const m = useModel();
  const app = m.status.sourceLabel ?? m.t.sources.wholePc;
  return (
    <Banner kind={warningKind(warning.code)} actions={actions} testId={`warning-${warning.code}`}>
      {warningText(m.t, warning, app, m.status.sourceKind, creditsUnknown(m.account))}
    </Banner>
  );
}

async function switchToWholePc(m: Model) {
  try {
    m.applyStatus(await call('switch_source', { source: wholePcSpec(m.t) }));
    m.notify(m.t.recording.switched(m.t.sources.wholePc));
  } catch (err) {
    m.fail(err);
  }
}

/** «Весь звук ПК» records silence while `app` plays: record the app itself (founder answer 19). */
async function switchToApp(m: Model, app: AppSource) {
  try {
    m.applyStatus(
      await call('switch_source', {
        source: { kind: 'processTree', rootPid: app.rootPid, rootStartedAtMs: app.rootStartedAtMs, exeName: app.exeName, label: app.label },
      }),
    );
    m.notify(m.t.recording.switched(app.label));
  } catch (err) {
    m.fail(err);
  }
}

async function continueWithNewWindow(m: Model) {
  const label = m.status.sourceLabel ?? '';
  try {
    const apps = await call('list_sources');
    const next = apps.find((a) => a.label === label);
    if (!next) {
      m.notify(m.t.recording.noNewWindow(label), 5000);
      return;
    }
    m.applyStatus(
      await call('switch_source', {
        source: { kind: 'processTree', rootPid: next.rootPid, rootStartedAtMs: next.rootStartedAtMs, exeName: next.exeName, label: next.label },
      }),
    );
    m.notify(m.t.recording.continuedWith(label));
  } catch (err) {
    m.fail(err);
  }
}

async function stopRecording(m: Model) {
  try {
    const info = await call('stop_recording');
    m.recordingStopped(info);
    m.applyStatus(await call('get_status'));
  } catch (err) {
    m.fail(err);
  }
}

function recordingActions(m: Model, w: Warning): BannerAction[] {
  const { t } = m;
  const hide = { label: t.common.hide, onClick: () => m.dismissWarning(w) };
  if (offersMicrophonePrivacy(w.code)) {
    // The microphone cannot be opened or gives no sound: Windows may keep it from desktop apps (founder answer 10).
    return [
      { label: t.mic.privacySettings, onClick: () => void openMicrophonePrivacy(call).catch(m.fail) },
      { label: t.warnings.howToFix, onClick: () => m.notify(t.warnings.microphoneHelp, 16000) },
      hide,
    ];
  }
  switch (w.code) {
    case 'silenceFromSource':
    case 'sourceSilentWhilePlaying':
      if (m.status.sourceKind === 'systemOutput') {
        // Already «Весь звук ПК»: the sound plays on another output, so record the app that plays it (answer 19).
        const apps = appsAllowed(m.caps, m.settings) ? wholePcAlternatives(m.sources) : [];
        return [...apps.map((app) => ({ label: t.warnings.recordApp(app.label), onClick: () => void switchToApp(m, app) })), hide];
      }
      return [{ label: t.warnings.switchToWholePc, onClick: () => void switchToWholePc(m) }, hide];
    case 'sourceExited':
      if (m.status.sourceKind === 'systemOutput') {
        return [{ label: t.recording.stop, onClick: () => void stopRecording(m) }, hide];
      }
      return [
        { label: t.common.yes, onClick: () => void continueWithNewWindow(m) },
        { label: t.recording.stop, onClick: () => void stopRecording(m) },
      ];
    case 'exclusiveMode':
      return [{ label: t.warnings.howToFix, onClick: () => m.notify(t.warnings.exclusiveHelp, 9000) }, hide];
    case 'lowCredits':
      return [{ label: t.credits.topUp, onClick: () => void call('open_link', { target: { kind: 'pricing' } }).catch(m.fail) }, hide];
    default:
      return [hide];
  }
}

// ---------------------------------------------------------------------------------------------
// During the recording
// ---------------------------------------------------------------------------------------------

function Recording() {
  const m = useModel();
  const { t, status } = m;
  const [busy, setBusy] = useState(false);
  const live = status.phase === 'recording' || status.phase === 'paused';
  const top = m.warnings.find((w) => w.code !== 'offline' && w.code !== 'uploadFailed') ?? null;
  const run = async (work: () => Promise<void>) => {
    setBusy(true);
    try {
      await work();
    } catch (err) {
      m.fail(err);
    } finally {
      setBusy(false);
    }
  };
  const phaseText =
    status.phase === 'paused'
      ? t.recording.paused
      : status.phase === 'starting'
        ? t.record.starting
        : status.phase === 'stopping'
          ? t.record.stopping
          : t.recording.recording;
  const sourceLabel = status.sourceLabel ?? t.sources.wholePc;
  return (
    <>
      {top && <WarningBanner warning={top} actions={recordingActions(m, top)} />}
      <Timer className="timer" status={status} statusAt={m.statusAt} />
      <p className="muted center" id="recStatus">
        {phaseText} · {sourceLabel} · {status.micMuted ? t.recording.micOff : t.recording.micOn}
      </p>
      <VuMeters />
      <div className="ctrls">
        <button
          type="button"
          className="btn"
          id="pauseBtn"
          disabled={!live || busy}
          onClick={() =>
            void run(async () => m.applyStatus(await call(status.phase === 'paused' ? 'resume_recording' : 'pause_recording')))
          }
        >
          {status.phase === 'paused' ? t.recording.resume : t.recording.pause}
        </button>
        <button type="button" className="btn danger" id="stopBtn" disabled={!live || busy} onClick={() => void run(() => stopRecording(m))}>
          {t.recording.stop}
        </button>
        <button
          type="button"
          className="btn"
          id="bmBtn"
          title={m.settings?.hotkeys.bookmark}
          disabled={!live || busy}
          onClick={() =>
            void run(async () => {
              const b = await call('add_bookmark', { label: null });
              m.notify(t.recording.bookmarkToast(hms(b.atMs)));
              m.applyStatus(await call('get_status'));
            })
          }
        >
          {t.recording.bookmark}
          {status.bookmarkCount > 0 ? ` (${status.bookmarkCount})` : ''}
        </button>
        <button
          type="button"
          className="btn"
          id="micBtn"
          aria-pressed={!status.micMuted}
          disabled={!live || busy}
          onClick={() => void run(async () => m.applyStatus(await call('set_mic_muted', { muted: !status.micMuted })))}
        >
          {status.micMuted ? t.recording.micButtonOff : t.recording.micButtonOn}
        </button>
      </div>
      <LiveCredits />
      <div className="links">
        <a id="copyNotice" role="button" tabIndex={0} onClick={() => void copyNotice(m)} onKeyDown={linkKey(() => void copyNotice(m))}>
          {t.consent.copyNoticeFull}
        </a>
      </div>
    </>
  );
}

// ---------------------------------------------------------------------------------------------
// After Stop
// ---------------------------------------------------------------------------------------------

export function statusPill(t: Dict, r: RecordingInfo, percent: number | null): { cls: string; text: string } {
  switch (r.state) {
    case 'uploaded':
      return { cls: 'ok', text: t.status.uploaded };
    case 'queued':
      return { cls: 'gray', text: t.status.queued };
    case 'uploading':
      return { cls: 'blue', text: t.status.uploading(percent ?? 0) };
    case 'failed':
      return { cls: 'err', text: t.status.failed };
    case 'interrupted':
      return { cls: 'warn', text: interruptedText(t, r) };
    case 'recording':
      return { cls: 'blue', text: t.status.recording };
    case 'paused':
      return { cls: 'blue', text: t.status.paused };
    case 'savedLocal':
      return { cls: 'gray', text: t.status.savedLocal };
  }
}

export function uploadPercent(m: Model, id: string): number | null {
  const p = m.uploads[id];
  if (!p || p.totalBytes <= 0) return null;
  return Math.min(100, Math.round((p.sentBytes / p.totalBytes) * 100));
}

export async function exportRecording(m: Model, id: string, format: ExportFormat) {
  try {
    const result = await call('export_recording', { request: { recordingId: id, format } });
    m.notify(m.t.saved.exported(fileName(result.path)), 4000);
  } catch (err) {
    m.fail(err);
  }
}

export async function uploadRecording(m: Model, id: string): Promise<RecordingInfo | null> {
  try {
    return await call('upload_recording', { id });
  } catch (err) {
    m.fail(err);
    return null;
  }
}

function Saved({ info }: { info: RecordingInfo }) {
  const m = useModel();
  const { t } = m;
  const [title, setTitle] = useState(info.title);
  const [confirmLowSpeech, setConfirmLowSpeech] = useState(false);
  // While an export IPC is in flight the three export buttons are disabled: a second click would
  // otherwise race with the first and write two copies of the same recording. The ref guards
  // against double-clicks faster than a re-render.
  const [exporting, setExporting] = useState(false);
  const exportingRef = useRef(false);
  const doExport = async (format: ExportFormat) => {
    if (exportingRef.current) return;
    exportingRef.current = true;
    setExporting(true);
    try {
      await exportRecording(m, info.id, format);
    } finally {
      exportingRef.current = false;
      setExporting(false);
    }
  };
  const pill = statusPill(t, info, uploadPercent(m, info.id));
  // Stopped by an engine error: the cause in a banner; a recording without audio has nothing to upload or export (D103).
  const error = stopError(info);
  const errorText = error && stopErrorText(t, error);
  const uploadable = info.durationMs > 0;
  const canUpload = info.state === 'savedLocal' || info.state === 'failed' || info.state === 'interrupted';
  // Why the upload failed: a sign-in change in the window's words (the session expired, founder answer 30 А).
  const uploadError = info.state === 'failed' && !error ? uploadErrorText(t, info.lastError) : null;

  const rename = async () => {
    const next = title.trim();
    if (!next || next === info.title) {
      setTitle(info.title);
      return;
    }
    try {
      m.setSaved(await call('rename_recording', { id: info.id, title: next }));
      m.notify(t.saved.renamed);
    } catch (err) {
      setTitle(info.title);
      m.fail(err);
    }
  };
  const upload = async (force: boolean) => {
    if (!force && info.speechMs !== null && info.speechMs < 10_000) {
      setConfirmLowSpeech(true);
      return;
    }
    setConfirmLowSpeech(false);
    const next = await uploadRecording(m, info.id);
    if (next) m.setSaved(next);
  };

  return (
    <>
      <div className="card" data-testid="saved-card">
        <div className="top">
          <b>{error ? t.saved.titleStopped : t.saved.title}</b>
          {info.state !== 'savedLocal' && !error && <span className={`pill ${pill.cls}`}>{pill.text}</span>}
        </div>
        <span className="muted">
          {hms(info.durationMs)} · {t.saved.bookmarks(info.bookmarks.length)} · {megabytes(info.bytes, m.lang)} · {info.sourceLabel}
        </span>
        {error && (
          <Banner kind="err">
            <span data-testid="stop-error" title={errorText !== error ? error : undefined}>
              {errorText}
            </span>
          </Banner>
        )}
        <label className="field">
          <span className="muted">{t.saved.titleLabel}</span>
          <div className="title-field">
            <svg
              className="title-icon"
              width="16"
              height="16"
              viewBox="0 0 24 24"
              fill="none"
              aria-hidden="true"
            >
              <path
                d="M12 20h9M16.5 3.5a2.121 2.121 0 013 3L7 19l-4 1 1-4 12.5-12.5z"
                stroke="currentColor"
                strokeWidth="2"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </svg>
            <input
              id="titleInput"
              className="input title-input"
              value={title}
              placeholder={t.saved.titlePlaceholder}
              maxLength={200}
              onChange={(e) => setTitle(e.target.value)}
              onBlur={() => void rename()}
              onKeyDown={(e) => {
                if (e.key === 'Enter') (e.target as HTMLInputElement).blur();
                if (e.key === 'Escape') setTitle(info.title);
              }}
            />
          </div>
        </label>
        {confirmLowSpeech && (
          <Banner
            kind="warn"
            actions={[
              { label: t.saved.sendAnyway, onClick: () => void upload(true) },
              { label: t.common.cancel, onClick: () => setConfirmLowSpeech(false) },
            ]}
          >
            {t.saved.lowSpeech}
          </Banner>
        )}
        {uploadError && (
          <p className="err-text" id="savedUploadError">
            {uploadError}
          </p>
        )}
        {!uploadable ? null : !m.account?.signedIn ? (
          <>
            {!uploadError && (
              <span className="muted" id="savedSignInText">
                {sessionExpired(m.account) ? t.session.expired : t.saved.signInToUpload}
              </span>
            )}
            {canSignIn(m.account) && (
              <button type="button" className="btn primary" id="savedSignIn" onClick={m.openSignIn}>
                {t.saved.signIn}
              </button>
            )}
          </>
        ) : canUpload && !confirmLowSpeech ? (
          <button type="button" className="btn primary" id="uploadBtn" onClick={() => void upload(false)}>
            {t.saved.upload}
          </button>
        ) : info.state === 'uploaded' && info.remoteId ? (
          <button
            type="button"
            className="btn primary"
            onClick={() => void call('open_link', { target: { kind: 'recording', remoteId: info.remoteId ?? '' } }).catch(m.fail)}
          >
            {t.saved.openInWeb}
          </button>
        ) : null}
        {uploadable && (
          <div className="export-row">
            <button
              type="button"
              className="btn primary export-mp3"
              id="expMp3"
              disabled={exporting}
              onClick={() => void doExport('mp3')}
            >
              {exporting ? (
                <span className="export-mp3-title">{t.saved.exporting}</span>
              ) : (
                <>
                  <span className="export-mp3-title">{t.saved.exportMp3}</span>
                  <span className="export-mp3-hint">{t.saved.exportMp3Hint}</span>
                </>
              )}
            </button>
            <details className="other-formats">
              <summary className="btn other-formats-summary">{t.saved.otherFormats}</summary>
              <div className="other-formats-body">
                <button type="button" className="btn" id="expOpus" disabled={exporting} onClick={() => void doExport('opus')}>
                  {exporting ? t.saved.exporting : t.saved.exportOpus}
                </button>
                <button type="button" className="btn" id="expWav" disabled={exporting} onClick={() => void doExport('wav')}>
                  {exporting ? t.saved.exporting : t.saved.exportWav}
                </button>
              </div>
            </details>
          </div>
        )}
        <button type="button" className="btn" id="openDir" onClick={() => void call('open_recordings_folder', { id: info.id }).catch(m.fail)}>
          {t.saved.openFolder}
        </button>
      </div>
      <button type="button" className="btn" id="newRec" onClick={() => m.setSaved(null)}>
        {t.saved.newRecording}
      </button>
    </>
  );
}

// ---------------------------------------------------------------------------------------------

export function RecordTab() {
  const m = useModel();
  const rows = sourceRows(m.t, m.sources, m.caps, m.settings);
  const source = effectiveSource(rows, m.selectedSource);
  const mic = m.selectedMic ?? initialMic(m.settings, m.microphones);
  const active = isActive(m.status.phase);
  const setup = !active && !m.saved;
  return (
    <>
      <main className="content" id="view">
        {active ? <Recording /> : m.saved ? <Saved key={m.saved.id} info={m.saved} /> : <Setup rows={rows} source={source} mic={mic} />}
      </main>
      {setup && <ConsentFooter source={source} mic={mic} />}
    </>
  );
}

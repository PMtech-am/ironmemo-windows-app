// IRONMEMO_DEV_MOCK — development mock of the backend for the click-through test.
// Loaded only by `vite build --mode mock` (dynamic import behind import.meta.env.MODE === 'mock'); the production
// bundle never contains this module. It stands in for the 31 commands and scripts `app-event`s (status, levels at
// ~15 Hz, warnings, upload progress) so every screen can be walked without the Rust shell. The levels here are
// synthetic test data; the real app shows only measured audio.
import { emit } from '@tauri-apps/api/event';
import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import type {
  Account,
  AppEvent,
  AppSource,
  Bookmark,
  CommandName,
  IpcError,
  Levels,
  MicrophoneInfo,
  Phase,
  PlatformCapabilities,
  RecorderStatus,
  RecordingInfo,
  SelfTestKind,
  Settings,
  SettingsPatch,
  SourceSpec,
  StartRequest,
  Warning,
  WarningCode,
} from '../contract/ipc';
import { EVENT_APP } from '../contract/ipc';

export const MOCK_MARKER = 'IRONMEMO_DEV_MOCK';

const ENGINE_NOT_LINKED: IpcError = { code: 'unsupported', message: 'audio engine not linked in this build' };
const LEVELS_MS = 66;
const MINUTE = 60_000;

type Scenario = 'default' | 'first-run' | 'recording' | 'no-engine';

interface MockControls {
  marker: string;
  scenario: Scenario;
  calls: string[];
  raise(code: WarningCode): void;
  clear(code: WarningCode): void;
  /** The engine stops the running recording after an error (D103): kept as `interrupted` with `keptMs` of audio. */
  failRecording(message: string, keptMs: number): void;
}

declare global {
  interface Window {
    __IRONMEMO_MOCK__?: MockControls;
  }
}

// Deterministic pseudo-random numbers so screenshots are comparable between runs.
function prng(seed: number) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function dayAt(daysAgo: number, hour: number, minute: number): number {
  const d = new Date();
  d.setDate(d.getDate() - daysAgo);
  d.setHours(hour, minute, 0, 0);
  return d.getTime();
}

const SIGNED_IN: Account = {
  signedIn: true,
  localMode: false,
  loginAvailable: true,
  loginMethods: ['browser', 'emailCode', 'oauth'],
  sessionExpired: false,
  email: 'alex@example.com',
  plan: 'Pro',
  creditsBalance: 1240,
  freeCapSeconds: null,
  creditsPerMinute: 1,
  checkedAtMs: null,
};

const SIGNED_OUT: Account = {
  signedIn: false,
  localMode: false,
  loginAvailable: true,
  loginMethods: ['browser', 'emailCode', 'oauth'],
  sessionExpired: false,
  email: null,
  plan: null,
  creditsBalance: null,
  freeCapSeconds: null,
  creditsPerMinute: null,
  checkedAtMs: null,
};

function defaultSettings(): Settings {
  return {
    language: 'auto',
    recordingsDir: 'D:\\IronMemo Recordings',
    maxDurationMinutes: 240,
    segmentSeconds: 30,
    vadCompaction: true,
    autoUploadAfterStop: false,
    launchAtLogin: false,
    indicatorPosition: null,
    hotkeys: { startStop: 'Ctrl+Alt+Shift+R', bookmark: 'Ctrl+Alt+Shift+B', pauseResume: 'Ctrl+Alt+Shift+P' },
    microphoneId: '',
    defaultMicrophoneRole: 'communications',
    preferBuiltinMicrophone: true,
    localMode: false,
    apiBaseUrl: 'https://app.ironmemo.com',
    onboardingCompleted: true,
    processCaptureSelfTest: null,
    recordingsDirShared: false,
  };
}

const CAPABILITIES: PlatformCapabilities = { osBuild: 26300, processCapture: 'official', systemOutputCapture: true, remoteSession: false };

function app(rootPid: number, exeName: string, label: string, knownApp: AppSource['knownApp'], processCount: number, playing: boolean, notes: AppSource['notes'] = []): AppSource {
  return { rootPid, rootStartedAtMs: dayAt(0, 8, 30), exeName, label, knownApp, processCount, hasAudioSession: playing || notes.length === 0, playing, notes };
}

const SOURCES: AppSource[] = [
  app(4120, 'Zoom.exe', 'Zoom', 'zoom', 1, true),
  app(8840, 'ms-teams.exe', 'Microsoft Teams', 'teams', 5, false, ['callAudioNeedsSystemOutput']),
  app(2216, 'chrome.exe', 'Google Chrome', 'chrome', 9, true, ['allBrowserTabs']),
  app(6604, 'Telegram.exe', 'Telegram', 'telegram', 1, false),
  app(7012, 'WhatsApp.exe', 'WhatsApp', 'whatsapp', 2, false),
  app(9150, 'Discord.exe', 'Discord', 'discord', 4, false),
  app(9932, 'slack.exe', 'Slack', 'slack', 3, false),
];

const MICROPHONES: MicrophoneInfo[] = [
  { deviceId: 'mic-realtek', name: 'Микрофон (Realtek Audio)', isDefault: false, isCommunicationsDefault: true, isBuiltin: true, isBluetooth: false, isHandsFree: false, sampleRate: 48000, channels: 2 },
  { deviceId: 'mic-airpods', name: 'Гарнитура AirPods Pro', isDefault: true, isCommunicationsDefault: false, isBuiltin: false, isBluetooth: true, isHandsFree: true, sampleRate: 16000, channels: 1 },
  { deviceId: 'mic-usb', name: 'USB-микрофон', isDefault: false, isCommunicationsDefault: false, isBuiltin: false, isBluetooth: false, isHandsFree: false, sampleRate: 48000, channels: 1 },
  // Bluetooth LE Audio: Bluetooth, not hands-free (no HFP warning, D77).
  { deviceId: 'mic-le-audio', name: 'Наушники LE Audio', isDefault: false, isCommunicationsDefault: false, isBuiltin: false, isBluetooth: true, isHandsFree: false, sampleRate: 32000, channels: 1 },
];

function rec(id: string, title: string, createdAtMs: number, durationMs: number, sourceLabel: string, state: RecordingInfo['state'], extra: Partial<RecordingInfo> = {}): RecordingInfo {
  return {
    id,
    title,
    createdAtMs,
    durationMs,
    bytes: Math.round((durationMs / 1000) * 6000),
    speechMs: Math.round(durationMs * 0.7),
    sourceLabel,
    sourceKind: sourceLabel.includes('звук ПК') ? 'systemOutput' : 'processTree',
    state,
    remoteId: null,
    lastError: null,
    consentConfirmed: true,
    noticeCopied: true,
    segmentCount: Math.ceil(durationMs / 30_000),
    bookmarks: [],
    ...extra,
  };
}

function initialRecordings(): RecordingInfo[] {
  return [
    rec('rec-1002', 'Планёрка с командой', dayAt(0, 10, 2), 2_530_000, 'Zoom', 'uploaded', {
      remoteId: 'r7f3k2',
      bookmarks: [
        { atMs: 432_000, label: 'бюджет', createdAtMs: dayAt(0, 10, 9) },
        { atMs: 1_900_000, label: 'сроки', createdAtMs: dayAt(0, 10, 34) },
      ],
    }),
    rec('rec-1630', 'Звонок поставщику', dayAt(1, 16, 30), 1_083_000, 'Telegram', 'queued'),
    rec('rec-1115', 'Демо для клиента', dayAt(1, 11, 15), 3_944_000, 'Microsoft Teams · весь звук ПК', 'failed', {
      lastError: 'network error: connection reset',
    }),
    rec('rec-0900', 'Интервью с кандидатом', dayAt(2, 9, 0), 598_000, 'Весь звук ПК', 'savedLocal'),
  ];
}

function fail(err: IpcError): never {
  throw err;
}

class MockBackend {
  scenario: Scenario;
  settings: Settings;
  account: Account;
  recordings: RecordingInfo[];
  calls: string[] = [];
  phase: Phase = 'idle';
  current: RecordingInfo | null = null;
  source: SourceSpec | null = null;
  micMuted = false;
  elapsedBase = 0;
  runningSince = 0;
  bookmarks: Bookmark[] = [];
  warnings = new Map<WarningCode, Warning>();
  levelTimer: ReturnType<typeof setInterval> | undefined;
  statusTimer: ReturnType<typeof setInterval> | undefined;
  random = prng(20261223);
  tick = 0;

  constructor(scenario: Scenario) {
    this.scenario = scenario;
    this.settings = defaultSettings();
    this.account = { ...SIGNED_IN, checkedAtMs: Date.now() };
    this.recordings = initialRecordings();
    if (scenario === 'first-run') {
      this.settings.onboardingCompleted = false;
      this.account = { ...SIGNED_OUT };
      this.recordings = [];
    }
    if (scenario === 'no-engine') {
      this.account = { ...SIGNED_OUT, loginAvailable: false };
    }
    if (scenario === 'recording') {
      this.begin({ kind: 'processTree', rootPid: 4120, rootStartedAtMs: null, exeName: 'Zoom.exe', label: 'Zoom' }, 754_000);
    }
  }

  get engine(): boolean {
    return this.scenario !== 'no-engine';
  }

  requireEngine() {
    if (!this.engine) fail(ENGINE_NOT_LINKED);
  }

  send(event: AppEvent) {
    void emit(EVENT_APP, event);
  }

  elapsed(): number {
    return this.phase === 'recording' ? this.elapsedBase + (Date.now() - this.runningSince) : this.elapsedBase;
  }

  status(): RecorderStatus {
    const active = this.phase !== 'idle';
    return {
      phase: this.phase,
      recordingId: active ? (this.current?.id ?? null) : null,
      title: active ? (this.current?.title ?? null) : null,
      sourceLabel: active ? (this.source?.label ?? null) : null,
      sourceKind: active ? (this.source?.kind ?? null) : null,
      microphoneName: active ? MICROPHONES[0].name : null,
      startedAtMs: active ? (this.current?.createdAtMs ?? null) : null,
      elapsedMs: active ? this.elapsed() : 0,
      maxDurationMs: this.settings.maxDurationMinutes * MINUTE,
      micMuted: this.micMuted,
      bookmarkCount: this.bookmarks.length,
      warnings: [...this.warnings.values()],
    };
  }

  pushStatus() {
    this.send({ type: 'status', data: this.status() });
  }

  levels(): Levels {
    this.tick += 1;
    const speaking = (Math.sin(this.tick / 9) + 1) / 2;
    const silent = this.warnings.has('sourceSilentWhilePlaying') || this.warnings.has('silenceFromSource');
    const me = this.micMuted ? -120 : -48 + 34 * speaking * (0.55 + 0.45 * this.random());
    const them = silent ? -120 : -46 + 32 * (1 - speaking) * (0.55 + 0.45 * this.random()) + 6;
    return { meRmsDb: me, mePeakDb: Math.min(0, me + 9), themRmsDb: them, themPeakDb: Math.min(0, them + 8) };
  }

  begin(source: SourceSpec, alreadyElapsed = 0) {
    const id = `rec-${Date.now()}`;
    this.source = source;
    this.current = rec(id, `${source.label} ${new Date().toLocaleDateString('ru-RU')}`, Date.now() - alreadyElapsed, 0, source.label, 'recording', {
      sourceKind: source.kind,
    });
    this.phase = 'recording';
    this.elapsedBase = alreadyElapsed;
    this.runningSince = Date.now();
    this.bookmarks = [];
    this.micMuted = false;
    this.warnings.clear();
    clearInterval(this.levelTimer);
    clearInterval(this.statusTimer);
    this.levelTimer = setInterval(() => {
      if (this.phase === 'recording') this.send({ type: 'levels', data: this.levels() });
    }, LEVELS_MS);
    this.statusTimer = setInterval(() => this.pushStatus(), 1000);
  }

  start(request: StartRequest): RecordingInfo {
    if (!request.consentConfirmed) fail({ code: 'consentRequired', message: 'consent confirmation required before recording' });
    this.requireEngine();
    if (this.phase !== 'idle') fail({ code: 'invalidState', message: 'a recording is already in progress' });
    if (request.source.kind === 'microphone') fail({ code: 'invalidArgument', message: 'the remote side must be an application or the system output' });
    this.begin(request.source);
    this.pushStatus();
    return { ...(this.current as RecordingInfo) };
  }

  requireLive() {
    this.requireEngine();
    if (this.phase !== 'recording' && this.phase !== 'paused') fail({ code: 'invalidState', message: 'nothing is being recorded' });
  }

  pause(): RecorderStatus {
    this.requireLive();
    if (this.phase === 'recording') {
      this.elapsedBase = this.elapsed();
      this.phase = 'paused';
    }
    this.pushStatus();
    return this.status();
  }

  resume(): RecorderStatus {
    this.requireLive();
    if (this.phase === 'paused') {
      this.runningSince = Date.now();
      this.phase = 'recording';
    }
    this.pushStatus();
    return this.status();
  }

  stop(): RecordingInfo {
    this.requireLive();
    const durationMs = this.elapsed();
    clearInterval(this.levelTimer);
    clearInterval(this.statusTimer);
    const base = this.current as RecordingInfo;
    const autoUpload = this.settings.autoUploadAfterStop && this.account.signedIn;
    const info = rec(base.id, base.title, base.createdAtMs, durationMs, this.source?.label ?? base.sourceLabel, autoUpload ? 'queued' : 'savedLocal', {
      sourceKind: this.source?.kind ?? base.sourceKind,
      bookmarks: [...this.bookmarks],
      noticeCopied: this.calls.includes('copy_consent_notice'),
    });
    this.phase = 'idle';
    this.current = null;
    this.elapsedBase = 0;
    for (const code of [...this.warnings.keys()]) this.warnings.delete(code);
    if (durationMs >= 5000) this.recordings.unshift(info);
    this.pushStatus();
    this.send({ type: 'recordingsChanged' });
    if (autoUpload) this.runUpload(info.id);
    return info;
  }

  /** Like the engine on a write error: the recording stays `interrupted` with the cause, whatever its length. */
  failRecording(message: string, keptMs: number) {
    const base = this.current;
    if (this.phase === 'idle' || !base) return;
    clearInterval(this.levelTimer);
    clearInterval(this.statusTimer);
    this.recordings.unshift(
      rec(base.id, base.title, base.createdAtMs, keptMs, this.source?.label ?? base.sourceLabel, 'interrupted', {
        sourceKind: this.source?.kind ?? base.sourceKind,
        bookmarks: [...this.bookmarks],
        speechMs: null,
        lastError: message,
      }),
    );
    this.phase = 'idle';
    this.current = null;
    this.elapsedBase = 0;
    this.warnings.clear();
    this.pushStatus();
    this.send({ type: 'recordingsChanged' });
  }

  find(id: string): RecordingInfo {
    const r = this.recordings.find((x) => x.id === id);
    return r ?? fail({ code: 'notFound', message: 'recording not found' });
  }

  setState(id: string, state: RecordingInfo['state'], sent: number, total: number, extra: Partial<RecordingInfo> = {}) {
    const r = this.recordings.find((x) => x.id === id);
    if (r) Object.assign(r, { state }, extra);
    this.send({ type: 'uploadProgress', data: { recordingId: id, sentBytes: sent, totalBytes: total, state, message: null } });
  }

  runUpload(id: string) {
    const total = this.find(id).bytes;
    this.setState(id, 'queued', 0, total);
    let step = 0;
    const steps = 8;
    const timer = setInterval(() => {
      step += 1;
      if (step <= steps) {
        this.setState(id, 'uploading', Math.round((total * step) / (steps + 1)), total);
        return;
      }
      clearInterval(timer);
      this.setState(id, 'uploaded', total, total, { remoteId: `r${id.slice(-6)}` });
      this.send({ type: 'recordingsChanged' });
    }, 250);
  }

  upload(id: string): RecordingInfo {
    this.requireEngine();
    if (!this.account.signedIn) fail({ code: 'authRequired', message: 'sign in to upload recordings' });
    const r = this.find(id);
    if (r.state === 'uploaded' || r.state === 'uploading') return { ...r };
    this.runUpload(id);
    return { ...this.find(id) };
  }

  raise(code: WarningCode, active: boolean) {
    const warning: Warning = { code, message: code, atMs: Date.now(), active };
    if (active) this.warnings.set(code, warning);
    else this.warnings.delete(code);
    this.send({ type: 'warning', data: warning });
  }

  selfTest(kind: SelfTestKind): Promise<unknown> {
    this.requireEngine();
    if (this.phase !== 'idle') fail({ code: 'invalidState', message: 'self-tests cannot run during a recording' });
    const mic = kind === 'microphone';
    const duration = mic ? 5000 : 2500;
    const started = Date.now();
    return new Promise((resolve) => {
      const timer = setInterval(() => {
        const l = this.levels();
        this.send({
          type: 'levels',
          data: mic
            ? { meRmsDb: l.meRmsDb, mePeakDb: l.mePeakDb, themRmsDb: -120, themPeakDb: -120 }
            : { meRmsDb: -120, mePeakDb: -120, themRmsDb: -14 - 4 * this.random(), themPeakDb: -10.5 },
        });
        if (Date.now() - started >= duration) {
          clearInterval(timer);
          resolve({
            kind,
            ok: true,
            rmsDb: mic ? -27.5 : -13.1,
            peakDb: mic ? -8.9 : -10.5,
            peakHz: mic ? null : 1000,
            durationMs: duration,
            clipPath: mic ? 'D:\\IronMemo Data\\self-test\\microphone-test.wav' : null,
            message: mic ? 'microphone works' : 'application audio capture works',
          });
        }
      }, LEVELS_MS);
    });
  }

  updateSettings(patch: SettingsPatch): Settings {
    if (patch.maxDurationMinutes !== undefined && (patch.maxDurationMinutes < 60 || patch.maxDurationMinutes > 480)) {
      fail({ code: 'invalidArgument', message: 'maximum duration must be 60..480 minutes' });
    }
    if (patch.recordingsDir !== undefined && !/^[A-Za-z]:\\/.test(patch.recordingsDir)) {
      fail({ code: 'invalidArgument', message: 'the recordings folder must be an absolute path' });
    }
    const next: Settings = { ...this.settings };
    for (const [key, value] of Object.entries(patch) as [keyof Settings, never][]) {
      if (value !== undefined) next[key] = value;
    }
    if (patch.localMode === true) this.account = { ...this.account, localMode: true };
    this.settings = next;
    return { ...next };
  }

  handle(command: CommandName, args: Record<string, unknown>): unknown {
    switch (command) {
      case 'get_app_info':
        return { appVersion: '0.1.0', ipcVersion: 1, osBuild: 26300, distribution: 'dev' };
      case 'get_capabilities':
        this.requireEngine();
        return CAPABILITIES;
      case 'get_status':
        return this.status();
      case 'list_sources':
        this.requireEngine();
        return SOURCES;
      case 'list_microphones':
        this.requireEngine();
        return MICROPHONES;
      case 'start_recording':
        return this.start(args.request as StartRequest);
      case 'pause_recording':
        return this.pause();
      case 'resume_recording':
        return this.resume();
      case 'stop_recording':
        return this.stop();
      case 'switch_source': {
        this.requireLive();
        this.source = args.source as SourceSpec;
        this.warnings.delete('sourceSilentWhilePlaying');
        this.warnings.delete('silenceFromSource');
        this.raise('sourceSilentWhilePlaying', false);
        this.pushStatus();
        return this.status();
      }
      case 'add_bookmark': {
        this.requireLive();
        const bookmark: Bookmark = { atMs: this.elapsed(), label: (args.label as string | null) ?? null, createdAtMs: Date.now() };
        this.bookmarks.push(bookmark);
        return bookmark;
      }
      case 'set_mic_muted':
        this.requireLive();
        this.micMuted = args.muted === true;
        this.pushStatus();
        return this.status();
      case 'list_recordings':
        this.requireEngine();
        return this.recordings.map((r) => ({ ...r }));
      case 'rename_recording': {
        this.requireEngine();
        const r = this.find(args.id as string);
        r.title = String(args.title).trim();
        this.send({ type: 'recordingsChanged' });
        return { ...r };
      }
      case 'upload_recording':
        return this.upload(args.id as string);
      case 'cancel_upload': {
        this.requireEngine();
        const r = this.find(args.id as string);
        r.state = 'savedLocal';
        return { ...r };
      }
      case 'export_recording': {
        this.requireEngine();
        const request = args.request as { recordingId: string; format: 'opus' | 'wav' };
        const r = this.find(request.recordingId);
        const name = r.title.replace(/[\\/:*?"<>|]/g, '_');
        return {
          recordingId: r.id,
          path: `${this.settings.recordingsDir}\\exports\\${name}.${request.format}`,
          bytes: request.format === 'wav' ? Math.round(r.durationMs * 192) : r.bytes,
          format: request.format,
        };
      }
      case 'delete_local_recording':
        this.requireEngine();
        this.recordings = this.recordings.filter((r) => r.id !== args.id);
        this.send({ type: 'recordingsChanged' });
        return null;
      case 'open_recordings_folder':
        if (args.id !== null) this.requireEngine();
        return null;
      case 'get_settings':
        return { ...this.settings };
      case 'update_settings':
        return this.updateSettings(args.patch as SettingsPatch);
      case 'get_account':
        return { ...this.account };
      case 'login':
        if (!this.account.loginAvailable) fail({ code: 'unsupported', message: 'sign-in is not configured in this build' });
        setTimeout(() => {
          this.account = { ...SIGNED_IN, checkedAtMs: Date.now() };
          this.settings.localMode = false;
          this.send({ type: 'account', data: { ...this.account } });
        }, 1200);
        return null;
      case 'logout':
        this.account = { ...SIGNED_OUT };
        this.send({ type: 'account', data: { ...this.account } });
        return { ...this.account };
      case 'copy_consent_notice':
        if (typeof args.text !== 'string' || !args.text.trim()) fail({ code: 'invalidArgument', message: 'the notice text must have 1 to 2000 characters' });
        return null;
      case 'run_self_test':
        return this.selfTest(args.kind as SelfTestKind);
      case 'show_main_window':
      case 'hide_main_window':
      case 'open_link':
      case 'quit_app':
        return null;
      case 'export_diagnostics':
        return { path: `${this.settings.recordingsDir}\\ironmemo-diagnostics-20261223-153000-1a2b3c4d.zip`, bytes: 18_432 };
    }
  }
}

function scenarioFromUrl(label: 'main' | 'indicator'): Scenario {
  const value = new URLSearchParams(window.location.search).get('scenario');
  if (value === 'first-run' || value === 'recording' || value === 'no-engine' || value === 'default') return value;
  return label === 'indicator' ? 'recording' : 'default';
}

/** Install the mock before the app renders. */
export function install(label: 'main' | 'indicator') {
  document.documentElement.setAttribute('data-ironmemo-mock', MOCK_MARKER);
  mockWindows(label, label === 'main' ? 'indicator' : 'main');
  const scenario = scenarioFromUrl(label);
  const backend = new MockBackend(scenario);
  mockIPC(
    (command, payload) => {
      if (command.startsWith('plugin:window|')) return null;
      backend.calls.push(command);
      return backend.handle(command as CommandName, (payload ?? {}) as Record<string, unknown>);
    },
    { shouldMockEvents: true },
  );
  window.__IRONMEMO_MOCK__ = {
    marker: MOCK_MARKER,
    scenario,
    calls: backend.calls,
    raise: (code) => {
      backend.raise(code, true);
      backend.pushStatus();
    },
    clear: (code) => {
      backend.raise(code, false);
      backend.pushStatus();
    },
    failRecording: (message, keptMs) => backend.failRecording(message, keptMs),
  };
}

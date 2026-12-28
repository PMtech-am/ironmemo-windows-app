// IRONMEMO_DEV_MOCK — development mock of the backend for the click-through tests.
// Loaded only by `vite build --mode mock` (dynamic import behind import.meta.env.MODE === 'mock'); the production
// bundle never contains this module. It stands in for the commands and scripts `app-event`s (status, levels at
// ~15 Hz, warnings, upload progress, sign-in progress) so every screen can be walked without the Rust shell. The
// levels here are synthetic test data; the real app shows only measured audio.
//
// URL: ?scenario=default|first-run|recording|no-engine|signed-out, and the flags expired=1 (the stored sign-in
// expired; an upload it parked), remote=1 (a remote desktop session), shared=1 (a recordings folder other users of
// the PC can read), methods=browser,emailCode,oauth (the sign-in methods offered, in order; empty: none) and
// lang=ru|en.
//
// Sign-in with an e-mail code, by the part of the test address before "@": busy (too many code requests), closed
// (no new accounts), off (the method is off), offline (no connection), odd (a reason this build does not know),
// disabled (the account is disabled), web (finish a step on the website), totp (asks for the second factor); any
// other address gets a code. Codes: 123456 is right, 000000 locks the step at once, 999999 has expired, any other is
// wrong (5 tries). Second factor: 654321 or the backup code ABCD-1234 (999999: the challenge expired). These are
// test values of this mock only.
import { emit } from '@tauri-apps/api/event';
import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import type {
  Account,
  AppEvent,
  AppSource,
  Bookmark,
  CommandName,
  IpcError,
  Language,
  Levels,
  LoginError,
  LoginMethod,
  LoginPhase,
  LoginState,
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

type Scenario = 'default' | 'first-run' | 'recording' | 'no-engine' | 'signed-out';

/** What the browser does after start_login (browser confirmation or OAuth). */
type BrowserOutcome = 'confirm' | 'declined' | 'deviceMismatch' | 'guestAccount' | 'expire' | 'network' | 'wait';

interface MockOptions {
  scenario: Scenario;
  expired: boolean;
  remote: boolean;
  shared: boolean;
  methods: LoginMethod[] | null;
  lang: Language | null;
}

interface LogEntry {
  command: string;
  args: Record<string, unknown>;
}

interface MockControls {
  marker: string;
  scenario: Scenario;
  calls: string[];
  /** Every command with its arguments, in order (test data only). */
  log: LogEntry[];
  raise(code: WarningCode): void;
  clear(code: WarningCode): void;
  /** The engine stops the running recording after an error (D103): kept as `interrupted` with `keptMs` of audio. */
  failRecording(message: string, keptMs: number): void;
  /** The server refuses the stored sign-in: signed out with `sessionExpired`, running uploads parked (answer 30 А). */
  expireSession(): void;
  /** What the browser does after the next start_login. */
  browserOutcome: BrowserOutcome;
  /** How long after a code is sent a new one may be requested (ms). */
  resendCooldown: number;
  /** The microphone self-test hears nothing. */
  failMicTest: boolean;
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

const DEFAULT_METHODS: LoginMethod[] = ['browser', 'emailCode'];
const SIGN_IN_EMAIL = 'alex@example.com';

const SIGNED_IN: Account = {
  signedIn: true,
  localMode: false,
  loginAvailable: true,
  loginMethods: DEFAULT_METHODS,
  sessionExpired: false,
  email: SIGN_IN_EMAIL,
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
  loginMethods: DEFAULT_METHODS,
  sessionExpired: false,
  email: null,
  plan: null,
  creditsBalance: null,
  freeCapSeconds: null,
  creditsPerMinute: null,
  checkedAtMs: null,
};

// The sign-in test values (see the top of the file).
const CODE_LENGTH = 6;
const CODE_TRIES = 5;
const RIGHT_CODE = '123456';
const LOCKING_CODE = '000000';
const EXPIRED_CODE = '999999';
const SECOND_FACTOR_CODES = ['654321', 'ABCD-1234'];
const BROWSER_MS = 5 * MINUTE;
const CODE_MS = 10 * MINUTE;
const LOCK_MS = 5 * MINUTE;
const RATE_LIMIT_MS = 2 * MINUTE;
// The upload engine's text for an upload parked by an expired sign-in (uploader.rs SESSION_EXPIRED_MESSAGE).
const SESSION_EXPIRED_UPLOAD = 'Your session has expired. Sign in and press Upload to send this recording.';
// A folder other users of the PC can read, as the shell's access-list check would find it (founder answer 33).
const SHARED_DIR = 'C:\\Users\\Public\\IronMemo';

function loginState(method: LoginMethod, phase: LoginPhase, extra: Partial<LoginState> = {}): LoginState {
  return {
    method,
    phase,
    expiresAtMs: null,
    email: null,
    retryAfterMs: null,
    message: null,
    error: null,
    attemptsRemaining: null,
    codeLength: null,
    ...extra,
  };
}

/** The address as the server shows it back: the first letter and the domain. */
function maskEmail(email: string): string {
  const at = email.indexOf('@');
  return at > 1 ? `${email[0]}***${email.slice(at)}` : email;
}

function localPart(email: string): string {
  return email.slice(0, Math.max(0, email.indexOf('@'))).toLowerCase();
}

function sharedFolder(dir: string): boolean {
  return /^c:\\users\\public(?:\\|$)/i.test(dir);
}

function defaultSettings(): Settings {
  return {
    language: 'auto',
    recordingsDir: 'D:\\IronMemo Recordings',
    maxDurationMinutes: 240,
    segmentSeconds: 30,
    vadCompaction: false,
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

// Both Windows default microphones are marked (founder answer 20): the built-in one is the communications default,
// the headset the console default.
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
  caps: PlatformCapabilities;
  account: Account;
  recordings: RecordingInfo[];
  calls: string[] = [];
  log: LogEntry[] = [];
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
  uploadTimers = new Map<string, ReturnType<typeof setInterval>>();
  random = prng(20261223);
  tick = 0;
  // Sign-in: the attempt the shell holds open, the full address of an e-mail attempt, tries left for its code.
  login: LoginState | null = null;
  loginEmail = '';
  triesLeft = CODE_TRIES;
  loginTimers: ReturnType<typeof setTimeout>[] = [];
  browserOutcome: BrowserOutcome = 'confirm';
  resendCooldownMs = 30_000;
  failMicTest = false;

  constructor(options: MockOptions) {
    const scenario = options.scenario;
    this.scenario = scenario;
    this.settings = defaultSettings();
    this.caps = { ...CAPABILITIES, remoteSession: options.remote };
    this.account = { ...SIGNED_IN, checkedAtMs: Date.now() };
    this.recordings = initialRecordings();
    if (scenario === 'first-run') {
      this.settings.onboardingCompleted = false;
      this.account = { ...SIGNED_OUT };
      this.recordings = [];
    }
    if (scenario === 'signed-out') {
      this.account = { ...SIGNED_OUT };
    }
    if (scenario === 'no-engine') {
      this.account = { ...SIGNED_OUT, loginAvailable: false, loginMethods: [] };
    }
    if (options.methods) {
      this.account = { ...this.account, loginMethods: options.methods, loginAvailable: options.methods.length > 0 };
    }
    if (options.expired) {
      // The refresh token was refused: signed out, and the upload that was running is parked with the engine's text.
      this.account = { ...this.signedOut(), sessionExpired: true };
      this.recordings.unshift(rec('rec-expired', 'Созвон с юристом', dayAt(0, 9, 40), 1_212_000, 'Zoom', 'failed', { lastError: SESSION_EXPIRED_UPLOAD }));
      this.warnings.set('uploadFailed', { code: 'uploadFailed', message: SESSION_EXPIRED_UPLOAD, atMs: Date.now(), active: true });
    }
    if (options.shared) this.settings.recordingsDir = SHARED_DIR;
    this.settings.recordingsDirShared = sharedFolder(this.settings.recordingsDir);
    if (options.lang) this.settings.language = options.lang;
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
    this.stopUpload(id);
    const total = this.find(id).bytes;
    this.setState(id, 'queued', 0, total, { lastError: null });
    let step = 0;
    const steps = 8;
    const timer = setInterval(() => {
      step += 1;
      if (step <= steps) {
        this.setState(id, 'uploading', Math.round((total * step) / (steps + 1)), total);
        return;
      }
      this.stopUpload(id);
      this.setState(id, 'uploaded', total, total, { remoteId: `r${id.slice(-6)}` });
      this.send({ type: 'recordingsChanged' });
    }, 250);
    this.uploadTimers.set(id, timer);
  }

  stopUpload(id: string) {
    clearInterval(this.uploadTimers.get(id));
    this.uploadTimers.delete(id);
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
    const deaf = mic && this.failMicTest;
    const duration = deaf ? 1500 : mic ? 5000 : 2500;
    const started = Date.now();
    return new Promise((resolve) => {
      const timer = setInterval(() => {
        const l = this.levels();
        this.send({
          type: 'levels',
          data: deaf
            ? { meRmsDb: -120, mePeakDb: -120, themRmsDb: -120, themPeakDb: -120 }
            : mic
              ? { meRmsDb: l.meRmsDb, mePeakDb: l.mePeakDb, themRmsDb: -120, themPeakDb: -120 }
              : { meRmsDb: -120, mePeakDb: -120, themRmsDb: -14 - 4 * this.random(), themPeakDb: -10.5 },
        });
        if (Date.now() - started >= duration) {
          clearInterval(timer);
          resolve({
            kind,
            ok: !deaf,
            rmsDb: deaf ? -120 : mic ? -27.5 : -13.1,
            peakDb: deaf ? -120 : mic ? -8.9 : -10.5,
            peakHz: mic ? null : 1000,
            durationMs: duration,
            clipPath: mic ? 'D:\\IronMemo Data\\self-test\\microphone-test.wav' : null,
            message: deaf ? 'no sound from the microphone' : mic ? 'microphone works' : 'application audio capture works',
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
    // The shell reads the folder's access list on every read (founder answer 33).
    next.recordingsDirShared = sharedFolder(next.recordingsDir);
    if (patch.localMode === true) this.account = { ...this.account, localMode: true };
    this.settings = next;
    return { ...next };
  }

  // ---- sign-in (founder answer 13) ----

  signedOut(): Account {
    return { ...SIGNED_OUT, loginMethods: this.account.loginMethods, loginAvailable: this.account.loginAvailable };
  }

  sendLogin(state: LoginState) {
    this.send({ type: 'login', data: { ...state } });
  }

  later(ms: number, run: () => void) {
    this.loginTimers.push(setTimeout(run, Math.max(0, ms)));
  }

  clearLoginTimers() {
    for (const id of this.loginTimers) clearTimeout(id);
    this.loginTimers = [];
  }

  /** The attempt stays open in a new state; every change is announced (AppEvent::Login) and answered. */
  update(state: LoginState): LoginState {
    this.login = state;
    this.sendLogin(state);
    return { ...state };
  }

  /** The attempt ends in a state the person reads (failed or expired). */
  end(state: LoginState): LoginState {
    this.clearLoginTimers();
    this.login = null;
    this.sendLogin(state);
    return { ...state };
  }

  /** A new sign-in, cancel_login or sign-out stops the attempt in progress (LoginPhase::Cancelled). */
  cancelLogin() {
    this.clearLoginTimers();
    const open = this.login;
    this.login = null;
    if (open) this.sendLogin({ ...open, phase: 'cancelled', error: null });
  }

  /** Signed in: the state, then the account (LoginPhase::Succeeded: an AppEvent::Account follows). */
  succeed(method: LoginMethod, email: string): LoginState {
    const state = this.end(loginState(method, 'succeeded', { email }));
    this.account = { ...SIGNED_IN, loginMethods: this.account.loginMethods, loginAvailable: this.account.loginAvailable, email, checkedAtMs: Date.now() };
    this.settings.localMode = false;
    this.send({ type: 'account', data: { ...this.account } });
    if (this.warnings.has('uploadFailed')) {
      this.raise('uploadFailed', false);
      this.pushStatus();
    }
    return state;
  }

  requireMethod(method: LoginMethod) {
    if (!this.account.loginMethods.includes(method)) fail({ code: 'unsupported', message: 'this sign-in method is not available in this build' });
  }

  startLogin(method: LoginMethod): LoginState {
    if (method === 'emailCode') fail({ code: 'invalidArgument', message: 'an e-mail code is requested with request_login_code' });
    this.requireMethod(method);
    this.cancelLogin();
    const outcome = this.browserOutcome;
    const waiting = loginState(method, 'waitingForBrowser', { expiresAtMs: Date.now() + (outcome === 'expire' ? 4000 : BROWSER_MS) });
    const state = this.update(waiting);
    switch (outcome) {
      case 'confirm':
        this.later(1500, () => this.succeed(method, SIGN_IN_EMAIL));
        break;
      case 'declined':
      case 'deviceMismatch':
      case 'guestAccount':
        this.later(1500, () => this.end({ ...waiting, phase: 'failed', error: outcome }));
        break;
      case 'network':
        // The connection drops for a while; the request keeps waiting, then the confirmation arrives.
        this.later(800, () => this.update({ ...waiting, error: 'network' }));
        this.later(4000, () => this.succeed(method, SIGN_IN_EMAIL));
        break;
      case 'expire':
      case 'wait':
        break;
    }
    // The confirmation stops working at its deadline.
    this.later((waiting.expiresAtMs ?? 0) - Date.now(), () => this.end({ ...waiting, phase: 'expired', error: 'linkExpired' }));
    return state;
  }

  requestCode(raw: string): LoginState {
    this.requireMethod('emailCode');
    const email = raw.trim();
    if (!email) fail({ code: 'invalidArgument', message: 'email is empty' });
    const now = Date.now();
    const open = this.login;
    // The same address again before the wait is over: refused, the code sent before still works.
    if (
      open?.method === 'emailCode' &&
      open.phase === 'codeSent' &&
      email.toLowerCase() === this.loginEmail.toLowerCase() &&
      open.retryAfterMs !== null &&
      open.retryAfterMs > now
    ) {
      return this.update({ ...open, error: open.error === 'tooManyAttempts' ? open.error : 'rateLimited' });
    }
    this.cancelLogin();
    const refused = (error: LoginError, extra: Partial<LoginState> = {}) => this.end(loginState('emailCode', 'failed', { error, ...extra }));
    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(email)) return refused('invalidEmail');
    switch (localPart(email)) {
      case 'busy':
        return refused('rateLimited', { retryAfterMs: now + RATE_LIMIT_MS });
      case 'closed':
        return refused('registrationClosed');
      case 'off':
        return refused('unavailable');
      case 'offline':
        return refused('network');
      case 'disabled':
        return refused('accountDisabled');
      case 'odd':
        // A reason added to the contract after this build: the window shows the English fallback.
        return refused('serverMaintenance' as unknown as LoginError, { message: 'Sign-in is paused for maintenance. Try again in an hour.' });
    }
    this.loginEmail = email;
    this.triesLeft = CODE_TRIES;
    return this.update(
      loginState('emailCode', 'codeSent', {
        email: maskEmail(email),
        expiresAtMs: now + CODE_MS,
        retryAfterMs: now + this.resendCooldownMs,
        attemptsRemaining: CODE_TRIES,
        codeLength: CODE_LENGTH,
      }),
    );
  }

  lock(open: LoginState): LoginState {
    this.triesLeft = 0;
    return this.update({ ...open, error: 'tooManyAttempts', attemptsRemaining: 0, retryAfterMs: Date.now() + LOCK_MS });
  }

  wrongCode(open: LoginState): LoginState {
    this.triesLeft -= 1;
    if (this.triesLeft > 0) return this.update({ ...open, error: 'invalidCode', attemptsRemaining: this.triesLeft });
    // The second factor ends the attempt; an e-mail code locks the step for a while.
    if (open.phase === 'twoFactorRequired') {
      return this.end({ ...open, phase: 'failed', error: 'tooManyAttempts', attemptsRemaining: 0, retryAfterMs: Date.now() + LOCK_MS });
    }
    return this.lock(open);
  }

  submitCode(raw: string): LoginState {
    const code = raw.trim();
    if (!code) fail({ code: 'invalidArgument', message: 'code is empty' });
    const open = this.login;
    if (!open || open.method !== 'emailCode' || (open.phase !== 'codeSent' && open.phase !== 'twoFactorRequired')) {
      return fail({ code: 'invalidState', message: 'no sign-in code was requested' });
    }
    const now = Date.now();
    if (open.error === 'tooManyAttempts') {
      if (open.retryAfterMs !== null && open.retryAfterMs > now) return this.update({ ...open });
      this.triesLeft = CODE_TRIES;
    }
    if (open.phase === 'twoFactorRequired') {
      // An expired challenge ends the attempt: the person starts again (research F.5 point 4).
      if (code === EXPIRED_CODE) return this.end({ ...open, phase: 'expired', error: 'codeExpired', attemptsRemaining: null });
      return SECOND_FACTOR_CODES.includes(code.toUpperCase()) ? this.succeed('emailCode', this.loginEmail) : this.wrongCode(open);
    }
    // An expired e-mail code: the step stays and a new code may be requested at once (F.5 point 3).
    if (code === EXPIRED_CODE) return this.update({ ...open, error: 'codeExpired', retryAfterMs: now });
    if (code === LOCKING_CODE) return this.lock(open);
    if (code !== RIGHT_CODE) return this.wrongCode(open);
    switch (localPart(this.loginEmail)) {
      case 'totp':
        this.triesLeft = CODE_TRIES;
        return this.update(
          loginState('emailCode', 'twoFactorRequired', { email: open.email, codeLength: CODE_LENGTH, attemptsRemaining: CODE_TRIES }),
        );
      case 'web':
        return this.end(loginState('emailCode', 'failed', { email: open.email, error: 'finishOnWeb' }));
      default:
        return this.succeed('emailCode', this.loginEmail);
    }
  }

  /** The server refuses the stored sign-in: signed out, the uploads in progress parked with the engine's text. */
  expireSession() {
    this.cancelLogin();
    this.account = { ...this.signedOut(), sessionExpired: true };
    this.send({ type: 'account', data: { ...this.account } });
    for (const r of this.recordings) {
      if (r.state === 'queued' || r.state === 'uploading') {
        this.stopUpload(r.id);
        this.setState(r.id, 'failed', 0, r.bytes, { lastError: SESSION_EXPIRED_UPLOAD });
      }
    }
    this.raise('uploadFailed', true);
    this.pushStatus();
    this.send({ type: 'recordingsChanged' });
  }

  handle(command: CommandName, args: Record<string, unknown>): unknown {
    switch (command) {
      case 'get_app_info':
        return { appVersion: '0.1.0', ipcVersion: 1, osBuild: 26300, distribution: 'dev' };
      case 'get_capabilities':
        this.requireEngine();
        return { ...this.caps };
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
        // The new source starts without the old one's silence.
        this.raise('sourceSilentWhilePlaying', false);
        this.raise('silenceFromSource', false);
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
        this.stopUpload(args.id as string);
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
        // The earlier command (browser sign-in, the account follows as an event); the window now uses start_login.
        if (!this.account.loginAvailable) fail({ code: 'unsupported', message: 'sign-in is not configured in this build' });
        this.later(1200, () => this.succeed('oauth', SIGN_IN_EMAIL));
        return null;
      case 'start_login':
        return this.startLogin(args.method as LoginMethod);
      case 'request_login_code':
        return this.requestCode(String(args.email ?? ''));
      case 'submit_login_code':
        return this.submitCode(String(args.code ?? ''));
      case 'cancel_login':
        this.cancelLogin();
        return null;
      case 'logout':
        this.cancelLogin();
        this.account = this.signedOut();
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

const SCENARIOS: readonly Scenario[] = ['default', 'first-run', 'recording', 'no-engine', 'signed-out'];
const METHODS: readonly LoginMethod[] = ['browser', 'emailCode', 'oauth'];

function optionsFromUrl(label: 'main' | 'indicator'): MockOptions {
  const query = new URLSearchParams(window.location.search);
  const value = query.get('scenario');
  const scenario = SCENARIOS.find((s) => s === value) ?? (label === 'indicator' ? 'recording' : 'default');
  const flag = (name: string) => query.get(name) === '1';
  const methods = query.get('methods');
  const lang = query.get('lang');
  return {
    scenario,
    expired: flag('expired'),
    remote: flag('remote'),
    shared: flag('shared'),
    methods: methods === null ? null : methods.split(',').flatMap((m) => METHODS.filter((known) => known === m.trim())),
    lang: lang === 'ru' || lang === 'en' ? lang : null,
  };
}

/** Install the mock before the app renders. */
export function install(label: 'main' | 'indicator') {
  document.documentElement.setAttribute('data-ironmemo-mock', MOCK_MARKER);
  mockWindows(label, label === 'main' ? 'indicator' : 'main');
  const options = optionsFromUrl(label);
  const backend = new MockBackend(options);
  mockIPC(
    (command, payload) => {
      if (command.startsWith('plugin:window|')) return null;
      const args = (payload ?? {}) as Record<string, unknown>;
      backend.calls.push(command);
      backend.log.push({ command, args });
      return backend.handle(command as CommandName, args);
    },
    { shouldMockEvents: true },
  );
  window.__IRONMEMO_MOCK__ = {
    marker: MOCK_MARKER,
    scenario: options.scenario,
    calls: backend.calls,
    log: backend.log,
    raise: (code) => {
      backend.raise(code, true);
      backend.pushStatus();
    },
    clear: (code) => {
      backend.raise(code, false);
      backend.pushStatus();
    },
    failRecording: (message, keptMs) => backend.failRecording(message, keptMs),
    expireSession: () => backend.expireSession(),
    get browserOutcome() {
      return backend.browserOutcome;
    },
    set browserOutcome(value: BrowserOutcome) {
      backend.browserOutcome = value;
    },
    get resendCooldown() {
      return backend.resendCooldownMs;
    },
    set resendCooldown(value: number) {
      backend.resendCooldownMs = value;
    },
    get failMicTest() {
      return backend.failMicTest;
    },
    set failMicTest(value: boolean) {
      backend.failMicTest = value;
    },
  };
}

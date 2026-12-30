// IPC contract — TypeScript mirror of crates/audio-pipeline/src/ipc.rs.
// FROZEN (stage 6.5, docs/06.5-contract-freeze.md; revisions 2 and 3 of 2026-12-26). Verified by
// scripts/gates/check-ipc-sync.mjs. Layout rule for the checker: one field or variant per line; `T | null` for
// Rust Option<T> (`field?: T` only in SettingsPatch). Types only — no runtime dependency on @tauri-apps/api here.

export const IPC_VERSION = 2;

export const EVENT_APP = 'app-event';

export const EVENTS = [
  'app-event',
] as const;

export const COMMANDS = [
  'get_app_info',
  'get_capabilities',
  'get_status',
  'list_sources',
  'list_microphones',
  'start_recording',
  'pause_recording',
  'resume_recording',
  'stop_recording',
  'switch_source',
  'add_bookmark',
  'set_mic_muted',
  'list_recordings',
  'rename_recording',
  'upload_recording',
  'cancel_upload',
  'export_recording',
  'delete_local_recording',
  'open_recordings_folder',
  'get_settings',
  'update_settings',
  'get_account',
  'login',
  'start_login',
  'request_login_code',
  'submit_login_code',
  'cancel_login',
  'logout',
  'copy_consent_notice',
  'run_self_test',
  'show_main_window',
  'hide_main_window',
  'open_link',
  'export_diagnostics',
  'quit_app',
] as const;

export type CommandName = (typeof COMMANDS)[number];

// ----------------------------------------------------------------------------------------------
// Sources
// ----------------------------------------------------------------------------------------------

export type SourceKind =
  | 'processTree'
  | 'systemOutput'
  | 'microphone';

export type SourceSpec =
  | {
      kind: 'processTree';
      rootPid: number;
      rootStartedAtMs: number | null;
      exeName: string;
      label: string;
    }
  | {
      kind: 'systemOutput';
      deviceId: string | null;
      label: string;
    }
  | {
      kind: 'microphone';
      deviceId: string | null;
      label: string;
      defaultRole: MicrophoneRole;
    };

export type MicrophoneRole =
  | 'console'
  | 'communications';

export type KnownApp =
  | 'zoom'
  | 'teams'
  | 'chrome'
  | 'edge'
  | 'telegram'
  | 'whatsapp'
  | 'discord'
  | 'slack';

export type SourceNote =
  | 'allBrowserTabs'
  | 'noAudioSession'
  | 'callAudioNeedsSystemOutput'
  | 'accessLimited';

export interface AppSource {
  rootPid: number;
  rootStartedAtMs: number | null;
  exeName: string;
  label: string;
  knownApp: KnownApp | null;
  processCount: number;
  hasAudioSession: boolean;
  playing: boolean;
  notes: SourceNote[];
}

export interface MicrophoneInfo {
  deviceId: string;
  name: string;
  isDefault: boolean;
  isCommunicationsDefault: boolean;
  isBuiltin: boolean;
  isBluetooth: boolean;
  isHandsFree: boolean;
  sampleRate: number;
  channels: number;
}

export type ProcessCaptureSupport =
  | 'official'
  | 'experimental'
  | 'unavailable';

export interface PlatformCapabilities {
  osBuild: number;
  processCapture: ProcessCaptureSupport;
  systemOutputCapture: boolean;
  remoteSession: boolean;
}

// ----------------------------------------------------------------------------------------------
// Recording
// ----------------------------------------------------------------------------------------------

export interface StartRequest {
  source: SourceSpec;
  microphoneId: string | null;
  microphoneRole: MicrophoneRole;
  recordMicrophone: boolean;
  consentConfirmed: boolean;
  noticeCopied: boolean;
  title: string | null;
}

export type Phase =
  | 'idle'
  | 'starting'
  | 'recording'
  | 'paused'
  | 'stopping';

export type WarningCode =
  | 'silenceFromSource'
  | 'sourceSilentWhilePlaying'
  | 'sourceExited'
  | 'deviceChanged'
  | 'microphoneLost'
  | 'microphoneSilent'
  | 'lowDisk'
  | 'lowCredits'
  | 'exclusiveMode'
  | 'bluetoothMic'
  | 'durationLimitSoon'
  | 'durationLimitReached'
  | 'speakerEcho'
  | 'offline'
  | 'uploadFailed'
  | 'processCaptureUnavailable'
  | 'outputMuted'
  | 'lowOutputVolume'
  | 'microphoneClipping'
  | 'diskNotResponding';

export interface Warning {
  code: WarningCode;
  message: string;
  atMs: number;
  active: boolean;
}

export interface RecorderStatus {
  phase: Phase;
  recordingId: string | null;
  title: string | null;
  sourceLabel: string | null;
  sourceKind: SourceKind | null;
  microphoneName: string | null;
  startedAtMs: number | null;
  elapsedMs: number;
  maxDurationMs: number;
  micMuted: boolean;
  bookmarkCount: number;
  warnings: Warning[];
}

export interface Bookmark {
  atMs: number;
  label: string | null;
  createdAtMs: number;
}

export type RecordingState =
  | 'recording'
  | 'paused'
  | 'interrupted'
  | 'savedLocal'
  | 'queued'
  | 'uploading'
  | 'uploaded'
  | 'failed';

export interface RecordingInfo {
  id: string;
  title: string;
  createdAtMs: number;
  durationMs: number;
  bytes: number;
  speechMs: number | null;
  sourceLabel: string;
  sourceKind: SourceKind;
  state: RecordingState;
  remoteId: string | null;
  lastError: string | null;
  consentConfirmed: boolean;
  noticeCopied: boolean;
  segmentCount: number;
  bookmarks: Bookmark[];
}

export interface Levels {
  meRmsDb: number;
  mePeakDb: number;
  themRmsDb: number;
  themPeakDb: number;
}

export interface UploadProgress {
  recordingId: string;
  sentBytes: number;
  totalBytes: number;
  state: RecordingState;
  message: string | null;
}

export type ExportFormat =
  | 'opus'
  | 'wav'
  | 'mp3';

export interface ExportRequest {
  recordingId: string;
  format: ExportFormat;
}

export interface ExportResult {
  recordingId: string;
  path: string;
  bytes: number;
  format: ExportFormat;
}

// ----------------------------------------------------------------------------------------------
// Settings, account, self-test, misc
// ----------------------------------------------------------------------------------------------

export type Language =
  | 'auto'
  | 'en'
  | 'ru';

export interface Hotkeys {
  startStop: string;
  bookmark: string;
  pauseResume: string;
}

export interface IndicatorPosition {
  x: number;
  y: number;
}

export interface Settings {
  language: Language;
  recordingsDir: string;
  maxDurationMinutes: number;
  segmentSeconds: number;
  vadCompaction: boolean;
  autoUploadAfterStop: boolean;
  launchAtLogin: boolean;
  indicatorPosition: IndicatorPosition | null;
  hotkeys: Hotkeys;
  microphoneId: string;
  defaultMicrophoneRole: MicrophoneRole;
  preferBuiltinMicrophone: boolean;
  localMode: boolean;
  apiBaseUrl: string;
  onboardingCompleted: boolean;
  processCaptureSelfTest: boolean | null;
  recordingsDirShared: boolean;
}

export interface SettingsPatch {
  language?: Language;
  recordingsDir?: string;
  maxDurationMinutes?: number;
  segmentSeconds?: number;
  vadCompaction?: boolean;
  autoUploadAfterStop?: boolean;
  launchAtLogin?: boolean;
  indicatorPosition?: IndicatorPosition;
  hotkeys?: Hotkeys;
  microphoneId?: string;
  defaultMicrophoneRole?: MicrophoneRole;
  preferBuiltinMicrophone?: boolean;
  localMode?: boolean;
  apiBaseUrl?: string;
  onboardingCompleted?: boolean;
  processCaptureSelfTest?: boolean;
}

export interface Account {
  signedIn: boolean;
  localMode: boolean;
  loginAvailable: boolean;
  loginMethods: LoginMethod[];
  sessionExpired: boolean;
  email: string | null;
  plan: string | null;
  creditsBalance: number | null;
  freeCapSeconds: number | null;
  creditsPerMinute: number | null;
  checkedAtMs: number | null;
}

export type LoginMethod =
  | 'browser'
  | 'emailCode'
  | 'oauth';

export type LoginPhase =
  | 'waitingForBrowser'
  | 'codeSent'
  | 'twoFactorRequired'
  | 'succeeded'
  | 'failed'
  | 'expired'
  | 'cancelled';

export type LoginError =
  | 'invalidEmail'
  | 'invalidCode'
  | 'codeExpired'
  | 'tooManyAttempts'
  | 'rateLimited'
  | 'declined'
  | 'linkExpired'
  | 'deviceMismatch'
  | 'guestAccount'
  | 'accountDisabled'
  | 'registrationClosed'
  | 'finishOnWeb'
  | 'unavailable'
  | 'network'
  | 'unexpected';

export interface LoginState {
  method: LoginMethod;
  phase: LoginPhase;
  expiresAtMs: number | null;
  email: string | null;
  retryAfterMs: number | null;
  message: string | null;
  error: LoginError | null;
  attemptsRemaining: number | null;
  codeLength: number | null;
}

export type SelfTestKind =
  | 'microphone'
  | 'processLoopback'
  | 'systemLoopback';

export interface SelfTestResult {
  kind: SelfTestKind;
  ok: boolean;
  rmsDb: number;
  peakDb: number;
  peakHz: number | null;
  durationMs: number;
  clipPath: string | null;
  message: string;
}

export type View =
  | 'home'
  | 'history'
  | 'settings'
  | 'onboarding';

export type LinkTarget =
  | { kind: 'webApp' }
  | {
      kind: 'recording';
      remoteId: string;
    }
  | { kind: 'pricing' }
  | { kind: 'privacy' }
  | { kind: 'terms' }
  | { kind: 'help' }
  | { kind: 'microphonePrivacySettings' };

export type TrayState =
  | 'idle'
  | 'recording'
  | 'paused'
  | 'uploading'
  | 'offline'
  | 'error';

export interface AppInfo {
  appVersion: string;
  ipcVersion: number;
  osBuild: number;
  distribution: string;
}

export interface DiagnosticsResult {
  path: string;
  bytes: number;
}

export type AppEvent =
  | { type: 'levels'; data: Levels }
  | { type: 'status'; data: RecorderStatus }
  | { type: 'warning'; data: Warning }
  | { type: 'uploadProgress'; data: UploadProgress }
  | { type: 'recordingsChanged' }
  | { type: 'sourcesChanged' }
  | { type: 'microphonesChanged' }
  | { type: 'tray'; data: TrayState }
  | { type: 'account'; data: Account }
  | { type: 'navigate'; data: View }
  | { type: 'login'; data: LoginState };

// ----------------------------------------------------------------------------------------------
// Errors
// ----------------------------------------------------------------------------------------------

export type IpcErrorCode =
  | 'invalidState'
  | 'consentRequired'
  | 'sourceUnavailable'
  | 'targetExited'
  | 'deviceInvalidated'
  | 'exclusiveMode'
  | 'protectedAudio'
  | 'unsupported'
  | 'format'
  | 'codec'
  | 'storage'
  | 'network'
  | 'uploadRejected'
  | 'authRequired'
  | 'notFound'
  | 'invalidArgument'
  | 'io'
  | 'internal';

export interface IpcError {
  code: IpcErrorCode;
  message: string;
}

export function isIpcError(value: unknown): value is IpcError {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as { code?: unknown }).code === 'string' &&
    typeof (value as { message?: unknown }).message === 'string'
  );
}

// ----------------------------------------------------------------------------------------------
// Commands: argument names (camelCase, as Tauri expects from JS) and result types
// ----------------------------------------------------------------------------------------------

export type NoArgs = Record<string, never>;

export interface CommandMap {
  get_app_info: { args: NoArgs; result: AppInfo };
  get_capabilities: { args: NoArgs; result: PlatformCapabilities };
  get_status: { args: NoArgs; result: RecorderStatus };
  list_sources: { args: NoArgs; result: AppSource[] };
  list_microphones: { args: NoArgs; result: MicrophoneInfo[] };
  start_recording: { args: { request: StartRequest }; result: RecordingInfo };
  pause_recording: { args: NoArgs; result: RecorderStatus };
  resume_recording: { args: NoArgs; result: RecorderStatus };
  stop_recording: { args: NoArgs; result: RecordingInfo };
  switch_source: { args: { source: SourceSpec }; result: RecorderStatus };
  add_bookmark: { args: { label: string | null }; result: Bookmark };
  set_mic_muted: { args: { muted: boolean }; result: RecorderStatus };
  list_recordings: { args: NoArgs; result: RecordingInfo[] };
  rename_recording: { args: { id: string; title: string }; result: RecordingInfo };
  upload_recording: { args: { id: string }; result: RecordingInfo };
  cancel_upload: { args: { id: string }; result: RecordingInfo };
  export_recording: { args: { request: ExportRequest }; result: ExportResult };
  delete_local_recording: { args: { id: string }; result: null };
  open_recordings_folder: { args: { id: string | null }; result: null };
  get_settings: { args: NoArgs; result: Settings };
  update_settings: { args: { patch: SettingsPatch }; result: Settings };
  get_account: { args: { refresh: boolean }; result: Account };
  login: { args: NoArgs; result: null };
  start_login: { args: { method: LoginMethod }; result: LoginState };
  request_login_code: { args: { email: string }; result: LoginState };
  submit_login_code: { args: { code: string }; result: LoginState };
  cancel_login: { args: NoArgs; result: null };
  logout: { args: NoArgs; result: Account };
  copy_consent_notice: { args: { text: string }; result: null };
  run_self_test: { args: { kind: SelfTestKind; deviceId: string | null }; result: SelfTestResult };
  show_main_window: { args: { view: View | null }; result: null };
  hide_main_window: { args: NoArgs; result: null };
  open_link: { args: { target: LinkTarget }; result: null };
  export_diagnostics: { args: NoArgs; result: DiagnosticsResult };
  quit_app: { args: NoArgs; result: null };
}

export type CommandArgs<K extends CommandName> = CommandMap[K]['args'];

export type CommandResult<K extends CommandName> = CommandMap[K]['result'];

// Main-window state: everything loaded from the backend plus the app events, shared through one context.
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import type {
  Account,
  AppEvent,
  AppInfo,
  AppSource,
  IpcError,
  Levels,
  LoginState,
  MicrophoneInfo,
  Phase,
  PlatformCapabilities,
  RecorderStatus,
  RecordingInfo,
  Settings,
  SettingsPatch,
  UploadProgress,
  View,
  Warning,
} from '../contract/ipc';
import { dictionary, I18nContext, resolveLang, type Dict, type Lang } from '../i18n';
import { commandErrorText } from './displayRules';
import { endOfRecordingNotice } from './endOfRecording';
import { call, initialView, isEngineMissing, onAppEvent, toIpcError } from './ipc';
import { mergeStatusWarnings, warningRank } from './warnings';

export type Tab = 'record' | 'history' | 'settings';

const IDLE: RecorderStatus = {
  phase: 'idle',
  recordingId: null,
  title: null,
  sourceLabel: null,
  sourceKind: null,
  microphoneName: null,
  startedAtMs: null,
  elapsedMs: 0,
  maxDurationMs: 240 * 60_000,
  micMuted: false,
  bookmarkCount: 0,
  warnings: [],
};

export function isActive(phase: Phase): boolean {
  return phase !== 'idle';
}

// ---------------------------------------------------------------------------------------------
// Levels arrive ~15 times a second: kept outside React state so only the meters re-render.
// ---------------------------------------------------------------------------------------------

type Listener = () => void;

function createLevelsStore() {
  let value: Levels | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const listeners = new Set<Listener>();
  const set = (next: Levels | null) => {
    value = next;
    clearTimeout(timer);
    // No event for a while (stop, end of a self-test): the meters fall back to silence.
    if (next) timer = setTimeout(() => set(null), 600);
    listeners.forEach((l) => l());
  };
  return {
    get: (): Levels | null => value,
    set,
    subscribe(listener: Listener): () => void {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

export const levelsStore = createLevelsStore();

// ---------------------------------------------------------------------------------------------

export interface ToastState {
  id: number;
  text: string;
}

export interface Model {
  t: Dict;
  lang: Lang;
  ready: boolean;
  engineMissing: boolean;
  appInfo: AppInfo | null;
  caps: PlatformCapabilities | null;
  settings: Settings | null;
  account: Account | null;
  /** The latest sign-in progress from AppEvent::Login (the sign-in flow follows the states that arrive after it opens). */
  login: LoginState | null;
  /** The sign-in sheet is open (Settings, the saved card, the session-expired banner open it). */
  signInOpen: boolean;
  status: RecorderStatus;
  /** performance.now() when `status` arrived (timer interpolation). */
  statusAt: number;
  sources: AppSource[];
  microphones: MicrophoneInfo[];
  recordings: RecordingInfo[] | null;
  recordingsError: IpcError | null;
  uploads: Record<string, UploadProgress>;
  /** Active warnings, most important first, without the ones the user hid. */
  warnings: Warning[];
  saved: RecordingInfo | null;
  tab: Tab;
  onboarding: boolean;
  toast: ToastState | null;
  consent: boolean;
  noticeCopied: boolean;
  /** Record tab choices, kept across tab switches: source key ('all' or 'pid:exe'), microphone id ('' = default). */
  selectedSource: string | null;
  selectedMic: string | null;
  btKept: string | null;
  setSelectedSource(key: string): void;
  setSelectedMic(id: string): void;
  setBtKept(id: string | null): void;
  setTab(tab: Tab): void;
  notify(text: string, ms?: number): void;
  fail(err: unknown): void;
  errorText(err: unknown): string;
  updateSettings(patch: SettingsPatch): Promise<Settings | null>;
  reloadSettings(): void;
  /** `quiet`: a background refresh that only logs a failure instead of showing it. */
  refreshSources(quiet?: boolean): void;
  refreshMicrophones(quiet?: boolean): void;
  refreshRecordings(): void;
  refreshAccount(refresh: boolean): void;
  applyStatus(status: RecorderStatus): void;
  setAccount(account: Account): void;
  setSaved(info: RecordingInfo | null): void;
  /** Stop in this window returned `info`: the end is announced once, like an end from anywhere else. */
  recordingStopped(info: RecordingInfo): void;
  dismissWarning(warning: Warning): void;
  setConsent(value: boolean): void;
  markNoticeCopied(): void;
  showOnboarding(): void;
  finishOnboarding(): void;
  openSignIn(): void;
  closeSignIn(): void;
}

const ModelContext = createContext<Model | null>(null);

export function useModel(): Model {
  const model = useContext(ModelContext);
  if (!model) throw new Error('useModel outside ModelProvider');
  return model;
}

function warningKey(w: Warning): string {
  return `${w.code}@${w.atMs}`;
}

export function ModelProvider({ children }: { children: ReactNode }) {
  const [ready, setReady] = useState(false);
  const [engineMissing, setEngineMissing] = useState(false);
  const [appInfo, setAppInfo] = useState<AppInfo | null>(null);
  const [caps, setCaps] = useState<PlatformCapabilities | null>(null);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [account, setAccount] = useState<Account | null>(null);
  const [login, setLogin] = useState<LoginState | null>(null);
  const [signInOpen, setSignInOpen] = useState(false);
  const [status, setStatus] = useState<RecorderStatus>(IDLE);
  const [statusAt, setStatusAt] = useState(() => performance.now());
  const [sources, setSources] = useState<AppSource[]>([]);
  const [microphones, setMicrophones] = useState<MicrophoneInfo[]>([]);
  const [recordings, setRecordings] = useState<RecordingInfo[] | null>(null);
  const [recordingsError, setRecordingsError] = useState<IpcError | null>(null);
  const [uploads, setUploads] = useState<Record<string, UploadProgress>>({});
  const [warningMap, setWarningMap] = useState<Record<string, Warning>>({});
  const [hidden, setHidden] = useState<Set<string>>(() => new Set());
  const [saved, setSavedState] = useState<RecordingInfo | null>(null);
  const [tab, setTab] = useState<Tab>('record');
  const [onboarding, setOnboarding] = useState(false);
  const [toast, setToast] = useState<ToastState | null>(null);
  const [consent, setConsent] = useState(false);
  const [noticeCopied, setNoticeCopied] = useState(false);
  const [selectedSource, setSelectedSource] = useState<string | null>(null);
  const [selectedMic, setSelectedMic] = useState<string | null>(null);
  const [btKept, setBtKept] = useState<string | null>(null);

  const lang = resolveLang(settings?.language);
  const t = dictionary(lang);
  const tRef = useRef(t);
  tRef.current = t;
  useEffect(() => {
    document.documentElement.lang = lang;
  }, [lang]);

  const toastTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const notify = useCallback((text: string, ms = 2600) => {
    clearTimeout(toastTimer.current);
    setToast({ id: Date.now(), text });
    toastTimer.current = setTimeout(() => setToast(null), ms);
  }, []);

  const errorText = useCallback((err: unknown) => {
    const e = toIpcError(err);
    if (isEngineMissing(e)) return tRef.current.engine.recordDisabled;
    return commandErrorText(tRef.current, e);
  }, []);

  const fail = useCallback((err: unknown) => notify(errorText(err), 4000), [errorText, notify]);

  // ---- refreshers (coalesced: one request in flight, one trailing) ----
  const inflight = useRef<Record<string, 'idle' | 'busy' | 'again'>>({});
  const coalesce = useCallback((key: string, run: () => Promise<void>) => {
    const state = inflight.current[key] ?? 'idle';
    if (state !== 'idle') {
      inflight.current[key] = 'again';
      return;
    }
    const read = () => inflight.current[key];
    inflight.current[key] = 'busy';
    const loop = async () => {
      do {
        inflight.current[key] = 'busy';
        await run();
      } while (read() === 'again');
      inflight.current[key] = 'idle';
    };
    void loop();
  }, []);

  const refreshSources = useCallback(
    (quiet = false) => {
      coalesce('sources', async () => {
        try {
          setSources(await call('list_sources'));
        } catch (err) {
          const e = toIpcError(err);
          if (isEngineMissing(e)) setEngineMissing(true);
          else if (quiet) console.warn('list_sources failed', e);
          else fail(e);
        }
      });
    },
    [coalesce, fail],
  );

  const refreshMicrophones = useCallback(
    (quiet = false) => {
      coalesce('microphones', async () => {
        try {
          setMicrophones(await call('list_microphones'));
        } catch (err) {
          const e = toIpcError(err);
          if (isEngineMissing(e)) setEngineMissing(true);
          else if (quiet) console.warn('list_microphones failed', e);
          else fail(e);
        }
      });
    },
    [coalesce, fail],
  );

  const savedRef = useRef<RecordingInfo | null>(null);
  const setSaved = useCallback((info: RecordingInfo | null) => {
    savedRef.current = info;
    setSavedState(info);
  }, []);

  const refreshRecordings = useCallback(() => {
    coalesce('recordings', async () => {
      try {
        const list = await call('list_recordings');
        setRecordings(list);
        setRecordingsError(null);
        const current = savedRef.current;
        if (current) {
          const fresh = list.find((r) => r.id === current.id);
          if (fresh) setSaved(fresh);
        }
      } catch (err) {
        const e = toIpcError(err);
        setRecordingsError(e);
        if (isEngineMissing(e)) setEngineMissing(true);
      }
    });
  }, [coalesce, setSaved]);

  const refreshAccount = useCallback(
    (refresh: boolean) => {
      coalesce(refresh ? 'account-refresh' : 'account', async () => {
        try {
          setAccount(await call('get_account', { refresh }));
        } catch (err) {
          fail(err);
        }
      });
    },
    [coalesce, fail],
  );

  const updateSettings = useCallback(
    async (patch: SettingsPatch) => {
      try {
        const next = await call('update_settings', { patch });
        setSettings(next);
        return next;
      } catch (err) {
        fail(err);
        return null;
      }
    },
    [fail],
  );

  const reloadSettings = useCallback(() => {
    void call('get_settings')
      .then(setSettings)
      .catch(() => undefined);
  }, []);

  // ---- recorder status and the end of a recording ----
  const phaseRef = useRef<Phase>('idle');
  const lastRecordingId = useRef<string | null>(null);
  const handledStop = useRef<string | null>(null);

  /** Announce the end of recording `id` once, from the list read after the end (D103). */
  const announceEnd = useCallback(
    (id: string) => {
      if (handledStop.current === id) return;
      handledStop.current = id;
      void call('list_recordings')
        .then((list) => {
          setRecordings(list);
          setRecordingsError(null);
          const notice = endOfRecordingNotice(list.find((r) => r.id === id));
          if (notice.kind === 'tooShort') {
            setSaved(null);
            notify(tRef.current.saved.tooShort, 4000);
          } else {
            setSaved(notice.info);
          }
        })
        .catch(() => undefined);
    },
    [notify, setSaved],
  );

  // The stop result is not used to decide: for a discarded recording it still describes a row that is gone (D103).
  const recordingStopped = useCallback((info: RecordingInfo) => announceEnd(info.id), [announceEnd]);

  const applyStatus = useCallback(
    (next: RecorderStatus) => {
      const prev = phaseRef.current;
      phaseRef.current = next.phase;
      setStatus(next);
      setStatusAt(performance.now());
      setWarningMap((map) => mergeStatusWarnings(map, prev, next));
      if (isActive(next.phase)) {
        if (next.recordingId) lastRecordingId.current = next.recordingId;
        if (!isActive(prev)) {
          setSaved(null);
          setHidden(new Set());
        }
        return;
      }
      if (!isActive(prev)) return;
      // A recording just ended (UI Stop, tray, hotkey, indicator, duration limit, an engine error).
      levelsStore.set(null);
      setConsent(false);
      setNoticeCopied(false);
      const id = lastRecordingId.current;
      if (id) announceEnd(id);
    },
    [announceEnd, setSaved],
  );

  const openSignIn = useCallback(() => setSignInOpen(true), []);
  const closeSignIn = useCallback(() => setSignInOpen(false), []);

  const navigate = useCallback((view: View) => {
    if (view === 'onboarding') {
      // The first-run dialog has its own sign-in step: one sign-in flow at a time.
      setSignInOpen(false);
      setOnboarding(true);
      return;
    }
    setOnboarding(false);
    setTab(view === 'history' ? 'history' : view === 'settings' ? 'settings' : 'record');
  }, []);

  const handleEvent = useCallback(
    (event: AppEvent) => {
      switch (event.type) {
        case 'levels':
          levelsStore.set(event.data);
          break;
        case 'status':
          applyStatus(event.data);
          break;
        case 'warning':
          setWarningMap((map) => {
            const out = { ...map };
            if (event.data.active) out[event.data.code] = event.data;
            else delete out[event.data.code];
            return out;
          });
          break;
        case 'uploadProgress': {
          const p = event.data;
          setUploads((u) => ({ ...u, [p.recordingId]: p }));
          setRecordings((list) => list?.map((r) => (r.id === p.recordingId ? { ...r, state: p.state } : r)) ?? list);
          const current = savedRef.current;
          if (current && current.id === p.recordingId && current.state !== p.state) {
            setSaved({ ...current, state: p.state });
            if (p.state === 'uploaded') {
              notify(tRef.current.saved.uploadedToast);
              refreshRecordings();
            }
          }
          break;
        }
        case 'recordingsChanged':
          refreshRecordings();
          break;
        case 'sourcesChanged':
          refreshSources();
          break;
        case 'microphonesChanged':
          refreshMicrophones();
          break;
        case 'account':
          setAccount(event.data);
          break;
        case 'login':
          setLogin(event.data);
          break;
        case 'navigate':
          navigate(event.data);
          break;
        case 'tray':
          break;
      }
    },
    [applyStatus, navigate, notify, refreshMicrophones, refreshRecordings, refreshSources, setSaved],
  );

  // ---- initial load ----
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | null = null;
    const boot = async () => {
      unlisten = await onAppEvent(handleEvent);
      if (!alive) {
        unlisten();
        return;
      }
      const [s, a, info, st] = await Promise.all([
        call('get_settings').catch((e: unknown) => (fail(e), null)),
        call('get_account', { refresh: false }).catch((e: unknown) => (fail(e), null)),
        call('get_app_info').catch(() => null),
        call('get_status').catch(() => null),
      ]);
      if (!alive) return;
      if (s) setSettings(s);
      if (a) setAccount(a);
      setAppInfo(info);
      if (st) applyStatus(st);
      const view = initialView() ?? (s && !s.onboardingCompleted ? 'onboarding' : 'home');
      navigate(view);
      try {
        setCaps(await call('get_capabilities'));
        refreshSources();
        refreshMicrophones();
      } catch (err) {
        const e = toIpcError(err);
        if (isEngineMissing(e)) setEngineMissing(true);
        else fail(e);
      }
      refreshRecordings();
      if (a?.signedIn) refreshAccount(true);
      setReady(true);
    };
    void boot();
    return () => {
      alive = false;
      unlisten?.();
    };
    // Runs once on mount: every callback it uses is stable (state setters and memoised helpers).
  }, []);

  // ---- the app and microphone lists stay current ----
  // The window lives for hours next to the tray and nothing pushes list changes, so an app started later
  // (or a headset plugged in later) appears when the window comes back into view and every 10 s while
  // it is visible.
  useEffect(() => {
    if (!ready || engineMissing) return;
    const refresh = () => {
      if (document.visibilityState !== 'visible') return;
      refreshSources(true);
      refreshMicrophones(true);
    };
    window.addEventListener('focus', refresh);
    document.addEventListener('visibilitychange', refresh);
    const timer = setInterval(refresh, 10_000);
    return () => {
      window.removeEventListener('focus', refresh);
      document.removeEventListener('visibilitychange', refresh);
      clearInterval(timer);
    };
  }, [ready, engineMissing, refreshSources, refreshMicrophones]);

  const warnings = useMemo(
    () =>
      Object.values(warningMap)
        .filter((w) => w.active && !hidden.has(warningKey(w)))
        .sort((x, y) => warningRank(x.code) - warningRank(y.code)),
    [warningMap, hidden],
  );

  const model: Model = {
    t,
    lang,
    ready,
    engineMissing,
    appInfo,
    caps,
    settings,
    account,
    login,
    signInOpen,
    status,
    statusAt,
    sources,
    microphones,
    recordings,
    recordingsError,
    uploads,
    warnings,
    saved,
    tab,
    onboarding,
    toast,
    consent,
    noticeCopied,
    selectedSource,
    selectedMic,
    btKept,
    setSelectedSource,
    setSelectedMic,
    setBtKept,
    setTab,
    notify,
    fail,
    errorText,
    updateSettings,
    reloadSettings,
    refreshSources,
    refreshMicrophones,
    refreshRecordings,
    refreshAccount,
    applyStatus,
    setAccount,
    setSaved,
    recordingStopped,
    dismissWarning: (w) => setHidden((h) => new Set(h).add(warningKey(w))),
    setConsent,
    markNoticeCopied: () => setNoticeCopied(true),
    showOnboarding: () => {
      setSignInOpen(false);
      setOnboarding(true);
    },
    finishOnboarding: () => {
      setOnboarding(false);
      setTab('record');
    },
    openSignIn,
    closeSignIn,
  };

  return (
    <I18nContext.Provider value={t}>
      <ModelContext.Provider value={model}>{children}</ModelContext.Provider>
    </I18nContext.Provider>
  );
}

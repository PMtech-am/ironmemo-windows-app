// Floating recording indicator (docs/05 section 4): a 180x36 pill, shrinkable to a dot, never hidden.
// The window has no resize permission: the dot mode is signalled to the shell through the document title.
import { getCurrentWindow } from '@tauri-apps/api/window';
import { useCallback, useEffect, useRef, useState, type MouseEvent } from 'react';
import type { RecorderStatus } from '../../contract/ipc';
import { dictionary, resolveLang } from '../../i18n';
import { useElapsed } from '../components';
import { hms } from '../format';
import { call, onAppEvent } from '../ipc';

export const FULL_TITLE = 'IronMemo indicator';
export const DOT_TITLE = 'IronMemo indicator dot';
const DRAG_THRESHOLD_PX = 3;

// The shell passes the language the user chose (the page may not read settings); `auto` otherwise.
const shellLang = typeof window !== 'undefined' ? window.__IRONMEMO_LANG__ : undefined;
const t = dictionary(resolveLang(shellLang === 'ru' || shellLang === 'en' ? shellLang : 'auto'));

function isControl(target: EventTarget | null): boolean {
  return target instanceof Element && target.closest('button') !== null;
}

function PauseGlyph() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <rect x="2" y="1.5" width="3" height="9" rx="1" />
      <rect x="7" y="1.5" width="3" height="9" rx="1" />
    </svg>
  );
}

function ResumeGlyph() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <path d="M3 1.5v9l7.5-4.5z" />
    </svg>
  );
}

function BookmarkGlyph() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <path d="M2.5 1h7v10L6 8.4 2.5 11z" />
    </svg>
  );
}

function StopGlyph() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <rect x="2" y="2" width="8" height="8" rx="1.2" />
    </svg>
  );
}

function ShrinkGlyph() {
  return (
    <svg width="12" height="12" viewBox="0 0 12 12" aria-hidden="true">
      <circle cx="6" cy="6" r="2.2" />
    </svg>
  );
}

export function Indicator() {
  const [status, setStatusState] = useState<RecorderStatus | null>(null);
  const [statusAt, setStatusAt] = useState(() => performance.now());
  const [dot, setDot] = useState(false);
  const [flash, setFlash] = useState(false);
  const down = useRef<{ x: number; y: number } | null>(null);

  const setStatus = useCallback((next: RecorderStatus) => {
    setStatusState(next);
    setStatusAt(performance.now());
  }, []);

  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | null = null;
    void onAppEvent((event) => {
      if (event.type === 'status') setStatus(event.data);
    }).then((fn) => {
      if (alive) unlisten = fn;
      else fn();
    });
    void call('get_status')
      .then((s) => alive && setStatus(s))
      .catch(() => undefined);
    return () => {
      alive = false;
      unlisten?.();
    };
  }, [setStatus]);

  useEffect(() => {
    document.title = dot ? DOT_TITLE : FULL_TITLE;
  }, [dot]);

  const idle: RecorderStatus = status ?? {
    phase: 'idle',
    recordingId: null,
    title: null,
    sourceLabel: null,
    sourceKind: null,
    microphoneName: null,
    startedAtMs: null,
    elapsedMs: 0,
    maxDurationMs: 0,
    micMuted: false,
    bookmarkCount: 0,
    warnings: [],
  };
  const elapsed = useElapsed(idle, statusAt);
  const paused = idle.phase === 'paused';
  const live = idle.phase === 'recording' || idle.phase === 'paused';

  const act = async (work: () => Promise<void>) => {
    try {
      await work();
    } catch {
      // The main window shows engine errors; the indicator only reflects the status.
    }
  };

  const onMouseDown = (e: MouseEvent) => {
    if (e.button !== 0 || isControl(e.target)) return;
    down.current = { x: e.screenX, y: e.screenY };
  };
  const onMouseMove = (e: MouseEvent) => {
    const start = down.current;
    if (!start || (e.buttons & 1) === 0) return;
    if (Math.abs(e.screenX - start.x) + Math.abs(e.screenY - start.y) < DRAG_THRESHOLD_PX) return;
    down.current = null;
    void getCurrentWindow()
      .startDragging()
      .catch(() => undefined);
  };
  const onMouseUp = () => {
    down.current = null;
  };
  // A second click in a row (event.detail === 2) opens the main window.
  const onClick = (e: MouseEvent) => {
    if (e.detail !== 2 || isControl(e.target)) return;
    void act(async () => {
      await call('show_main_window', { view: 'home' });
    });
  };

  if (dot) {
    return (
      <button
        type="button"
        className="dotonly"
        aria-label={t.indicator.restore}
        title={t.indicator.restore}
        onClick={() => setDot(false)}
        onMouseDown={onMouseDown}
        onMouseMove={onMouseMove}
        onMouseUp={onMouseUp}
      >
        <span className={`dot${paused ? ' paused' : ' pulse'}`} />
      </button>
    );
  }

  return (
    <div
      className={`pill${flash ? ' flash' : ''}`}
      role="status"
      aria-label={t.indicator.label}
      onMouseDown={onMouseDown}
      onMouseMove={onMouseMove}
      onMouseUp={onMouseUp}
      onClick={onClick}
    >
      <span className={`dot${paused ? ' paused' : ' pulse'}`} aria-hidden="true" />
      <b className="rec">{t.indicator.rec}</b>
      <span className="t" id="indT">
        {hms(elapsed)}
      </span>
      <span className="s" id="indS">
        {idle.sourceLabel ?? ''}
      </span>
      <span className="acts">
        <button
          type="button"
          className="ib"
          id="indPause"
          disabled={!live}
          aria-label={paused ? t.indicator.resume : t.indicator.pause}
          title={paused ? t.indicator.resume : t.indicator.pause}
          onClick={() => void act(async () => setStatus(await call(paused ? 'resume_recording' : 'pause_recording')))}
        >
          {paused ? <ResumeGlyph /> : <PauseGlyph />}
        </button>
        <button
          type="button"
          className="ib"
          id="indBm"
          disabled={!live}
          aria-label={t.indicator.bookmark}
          title={t.indicator.bookmark}
          onClick={() =>
            void act(async () => {
              await call('add_bookmark', { label: null });
              setFlash(true);
              setTimeout(() => setFlash(false), 600);
            })
          }
        >
          <BookmarkGlyph />
        </button>
        <button
          type="button"
          className="ib stop"
          id="indStop"
          disabled={!live}
          aria-label={t.indicator.stop}
          title={t.indicator.stop}
          onClick={() => void act(async () => void (await call('stop_recording')))}
        >
          <StopGlyph />
        </button>
        <button type="button" className="ib" id="indMin" aria-label={t.indicator.minimize} title={t.indicator.minimize} onClick={() => setDot(true)}>
          <ShrinkGlyph />
        </button>
      </span>
    </div>
  );
}

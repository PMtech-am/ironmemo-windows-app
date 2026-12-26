// Small shared pieces: icons, VU meters, banners, switches, the live timer.
import { useEffect, useState, useSyncExternalStore, type ReactNode } from 'react';
import type { Levels, RecorderStatus } from '../contract/ipc';
import { useT } from '../i18n';
import { dbToFraction, hms, SILENCE_DB } from './format';
import { levelsStore } from './model';

// ---- icons (inline SVG, no icon fonts) ----

export function GearIcon() {
  return (
    <svg width="18" height="18" viewBox="0 0 24 24" aria-hidden="true" fill="none" stroke="currentColor" strokeWidth="1.8">
      <circle cx="12" cy="12" r="3.2" />
      <path d="M19.4 13.5a7.6 7.6 0 0 0 0-3l2-1.6-2-3.4-2.4 1a7.5 7.5 0 0 0-2.6-1.5L14 2.5h-4l-.4 2.5A7.5 7.5 0 0 0 7 6.5l-2.4-1-2 3.4 2 1.6a7.6 7.6 0 0 0 0 3l-2 1.6 2 3.4 2.4-1a7.5 7.5 0 0 0 2.6 1.5l.4 2.5h4l.4-2.5a7.5 7.5 0 0 0 2.6-1.5l2.4 1 2-3.4z" />
    </svg>
  );
}

export function PlayingIcon({ label }: { label: string }) {
  return (
    <span className="playing" role="img" aria-label={label} title={label}>
      <svg width="16" height="12" viewBox="0 0 16 12" aria-hidden="true">
        <rect x="1" y="5" width="2.5" height="6" rx="1" />
        <rect x="6.5" y="2" width="2.5" height="9" rx="1" />
        <rect x="12" y="4" width="2.5" height="7" rx="1" />
      </svg>
    </span>
  );
}

export function MoreIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" fill="currentColor">
      <circle cx="3" cy="8" r="1.5" />
      <circle cx="8" cy="8" r="1.5" />
      <circle cx="13" cy="8" r="1.5" />
    </svg>
  );
}

// ---- VU meters ----

function useLevels(): Levels | null {
  return useSyncExternalStore(levelsStore.subscribe, levelsStore.get, levelsStore.get);
}

const FLOOR = -120;

function Meter({ label, aria, rmsDb, peakDb, tone }: { label: string; aria: string; rmsDb: number; peakDb: number; tone: 'me' | 'them' }) {
  const t = useT();
  const value = Math.max(-60, Math.min(0, rmsDb));
  return (
    <div className="vu">
      <span>{label}</span>
      <div
        className="bar"
        role="meter"
        aria-label={aria}
        aria-valuemin={-60}
        aria-valuemax={0}
        aria-valuenow={Math.round(value)}
        aria-valuetext={t.vu.db(rmsDb)}
        data-testid={`vu-${tone}`}
      >
        <i className={tone} style={{ width: `${Math.round(dbToFraction(rmsDb) * 100)}%` }} />
        <b className="peak" style={{ left: `${Math.round(dbToFraction(peakDb) * 100)}%`, opacity: peakDb > -60 ? 1 : 0 }} />
        <s className="silence" style={{ left: `${Math.round(dbToFraction(SILENCE_DB) * 100)}%` }} title={t.vu.silenceMark} />
      </div>
      <span className="muted db">{t.vu.db(rmsDb)}</span>
    </div>
  );
}

export function VuMeters() {
  const t = useT();
  const levels = useLevels();
  return (
    <div>
      <p className="sec-title">{t.vu.title}</p>
      <Meter label={t.vu.me} aria={t.vu.meterMe} rmsDb={levels?.meRmsDb ?? FLOOR} peakDb={levels?.mePeakDb ?? FLOOR} tone="me" />
      <div style={{ height: 6 }} />
      <Meter
        label={t.vu.them}
        aria={t.vu.meterThem}
        rmsDb={levels?.themRmsDb ?? FLOOR}
        peakDb={levels?.themPeakDb ?? FLOOR}
        tone="them"
      />
    </div>
  );
}

// ---- banners ----

export interface BannerAction {
  label: string;
  onClick: () => void;
}

export function Banner({
  kind,
  children,
  actions = [],
  testId,
}: {
  kind: 'warn' | 'err' | 'info';
  children: ReactNode;
  actions?: BannerAction[];
  testId?: string;
}) {
  return (
    <div className={`banner ${kind}`} role="alert" data-testid={testId}>
      <div>{children}</div>
      {actions.length > 0 && (
        <div className="acts">
          {actions.map((a, i) => (
            <button key={`${i}:${a.label}`} type="button" className={`btn${i === 0 ? ' primary' : ''}`} onClick={a.onClick}>
              {a.label}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}

// ---- switch ----

export function Switch({ label, checked, onChange, disabled }: { label: string; checked: boolean; onChange: (v: boolean) => void; disabled?: boolean }) {
  return (
    <label className="set">
      <span>{label}</span>
      <input
        type="checkbox"
        role="switch"
        className="switch"
        checked={checked}
        disabled={disabled}
        aria-checked={checked}
        onChange={(e) => onChange(e.target.checked)}
      />
    </label>
  );
}

// ---- time ----

/** Re-render every `ms` while `active`. */
export function useNow(ms: number, active: boolean): number {
  const [now, setNow] = useState(() => performance.now());
  useEffect(() => {
    if (!active) return undefined;
    const id = setInterval(() => setNow(performance.now()), ms);
    return () => clearInterval(id);
  }, [ms, active]);
  return now;
}

/**
 * Wall-clock time (Unix ms) for countdowns to deadlines the shell gives in Unix ms: read at every render, and the
 * component re-renders every `ms` while `active`.
 */
export function useClock(active: boolean, ms = 500): number {
  const [, setTick] = useState(0);
  useEffect(() => {
    if (!active) return undefined;
    const id = setInterval(() => setTick((n) => n + 1), ms);
    return () => clearInterval(id);
  }, [ms, active]);
  return Date.now();
}

/** Elapsed recording time, interpolated between status snapshots while recording. */
export function useElapsed(status: RecorderStatus, statusAt: number): number {
  const recording = status.phase === 'recording';
  const now = useNow(250, recording);
  return status.elapsedMs + (recording ? Math.max(0, now - statusAt) : 0);
}

export function Timer({ status, statusAt, className }: { status: RecorderStatus; statusAt: number; className?: string }) {
  const elapsed = useElapsed(status, statusAt);
  return (
    <div className={className} role="timer" aria-live="off">
      {hms(elapsed)}
    </div>
  );
}

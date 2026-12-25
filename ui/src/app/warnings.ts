// The window's active warnings across recordings (D107). Plain TypeScript with type-only imports, so
// `node --test ui/tests/warnings.test.ts` runs it without a build.
import type { Phase, RecorderStatus, Warning, WarningCode } from '../contract/ipc';

/** Warnings that outlive a recording. */
export const PERSISTENT_WARNINGS: ReadonlySet<WarningCode> = new Set<WarningCode>(['offline', 'uploadFailed', 'processCaptureUnavailable']);

function dropRecordingWarnings(map: Record<string, Warning>): void {
  for (const code of Object.keys(map) as WarningCode[]) if (!PERSISTENT_WARNINGS.has(code)) delete map[code];
}

/** The warnings by code after status `next` arrives; `prev` is the phase before it. */
export function mergeStatusWarnings(map: Record<string, Warning>, prev: Phase, next: RecorderStatus): Record<string, Warning> {
  const out = { ...map };
  const wasActive = prev !== 'idle';
  const active = next.phase !== 'idle';
  // A recording's warnings end with it, at both edges: a late one (LowCredits from a credits check that outlived its
  // recording) must not show in the next recording (D107). The new recording's own warnings are in `next.warnings`.
  if (active && !wasActive) dropRecordingWarnings(out);
  for (const w of next.warnings) {
    if (w.active) out[w.code] = w;
    else delete out[w.code];
  }
  if (!active && wasActive) dropRecordingWarnings(out);
  return out;
}

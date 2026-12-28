// The window's warnings: which ones stay across recordings (D107), which one is shown first, and their words. Plain
// TypeScript with type-only imports, so `node --test ui/tests/warnings.test.ts` runs it without a build.
import type { Account, AppSource, Phase, RecorderStatus, SourceKind, Warning, WarningCode } from '../contract/ipc';
import type { Dict } from '../i18n';

/** The server's price per minute, or null when it did not give a usable one (D138: nothing is computed from a guess). */
export function knownCreditsPerMinute(account: Pick<Account, 'creditsPerMinute'> | null): number | null {
  const price = account?.creditsPerMinute;
  return typeof price === 'number' && Number.isFinite(price) && price > 0 ? price : null;
}

/**
 * The credits check could not judge the account (D138): signed in, but the balance or the price is unknown. A wallet
 * that is empty with no free minutes left is certainly short, not unknown.
 */
export function creditsUnknown(account: Pick<Account, 'signedIn' | 'creditsBalance' | 'creditsPerMinute' | 'freeCapSeconds'> | null): boolean {
  if (!account?.signedIn) return false;
  const balance = account.creditsBalance;
  const known = typeof balance === 'number' && Number.isFinite(balance);
  if (known && balance <= 0) return false;
  if (!known && account.freeCapSeconds === 0) return false;
  return !known || knownCreditsPerMinute(account) === null;
}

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

/**
 * Most important first (docs/05 3.2: one banner at a time, the most important on top). Losing the other side or the
 * disk comes first; a muted output (the cause) before the silence it produces (the symptom).
 */
export const WARNING_ORDER: readonly WarningCode[] = [
  'sourceExited',
  'diskNotResponding',
  'outputMuted',
  'silenceFromSource',
  'sourceSilentWhilePlaying',
  'exclusiveMode',
  'microphoneLost',
  'durationLimitReached',
  'lowDisk',
  'durationLimitSoon',
  'lowOutputVolume',
  'lowCredits',
  'deviceChanged',
  'microphoneSilent',
  'microphoneClipping',
  'speakerEcho',
  'bluetoothMic',
  'offline',
  'uploadFailed',
  'processCaptureUnavailable',
];

/** Position in WARNING_ORDER; a code this build does not know goes last instead of jumping to the top. */
export function warningRank(code: WarningCode): number {
  const index = WARNING_ORDER.indexOf(code);
  return index < 0 ? WARNING_ORDER.length : index;
}

/**
 * The words of a warning. `app` is the recorded source's label; `kind` its kind: for «Весь звук ПК» (systemOutput) the
 * silence warnings speak of output devices, because the sound may play on another output (founder answer 19).
 * `unknownCredits` ([`creditsUnknown`]): the low-credits warning then says that the check was impossible (D138).
 */
export function warningText(t: Dict, w: Warning, app: string, kind: SourceKind | null, unknownCredits = false): string {
  const x = t.warnings;
  const wholePc = kind === 'systemOutput';
  switch (w.code) {
    case 'silenceFromSource':
      return wholePc ? x.silenceFromSourcePc : x.silenceFromSource(app);
    case 'sourceSilentWhilePlaying':
      return wholePc ? x.sourceSilentWhilePlayingPc : x.sourceSilentWhilePlaying(app);
    case 'sourceExited':
      // For "All PC audio" the engine raises it while the output device is gone and being retried.
      return wholePc ? x.outputLost : x.sourceExited(app);
    case 'deviceChanged':
      return x.deviceChanged;
    case 'microphoneLost':
      return x.microphoneLost;
    case 'microphoneSilent':
      return x.microphoneSilent;
    case 'lowDisk':
      return x.lowDisk;
    case 'lowCredits':
      return unknownCredits ? x.lowCreditsUnknown : x.lowCredits;
    case 'exclusiveMode':
      return x.exclusiveMode;
    case 'bluetoothMic':
      return x.bluetoothMic;
    case 'durationLimitSoon':
      return x.durationLimitSoon;
    case 'durationLimitReached':
      return x.durationLimitReached;
    case 'speakerEcho':
      return x.speakerEcho;
    case 'offline':
      return x.offline;
    case 'uploadFailed':
      return x.uploadFailed;
    case 'processCaptureUnavailable':
      return x.processCaptureUnavailable;
    case 'outputMuted':
      return x.outputMuted;
    case 'lowOutputVolume':
      return x.lowOutputVolume;
    case 'microphoneClipping':
      return x.microphoneClipping;
    case 'diskNotResponding':
      return x.diskNotResponding;
  }
  // A code added to the contract after this build: the engine's English text.
  return w.message;
}

/**
 * The apps a silence banner of «Весь звук ПК» offers to record instead (founder answer 19): the sound plays on another
 * output, so recording the call app itself gets it. Only apps playing sound now, without those whose call audio needs
 * «Весь звук ПК» anyway (Teams), and at most `limit` (the banner has room for two of them and «Скрыть»).
 */
export function wholePcAlternatives(apps: readonly AppSource[], limit = 2): AppSource[] {
  return apps.filter((a) => a.playing && a.knownApp !== 'teams' && !a.notes.includes('callAudioNeedsSystemOutput')).slice(0, limit);
}

/** The banner colour of a warning. */
export function warningKind(code: WarningCode): 'warn' | 'err' | 'info' {
  switch (code) {
    case 'sourceExited':
    case 'exclusiveMode':
    case 'microphoneLost':
    case 'durationLimitReached':
    case 'uploadFailed':
    case 'diskNotResponding':
      return 'err';
    case 'deviceChanged':
    case 'offline':
    case 'processCaptureUnavailable':
      return 'info';
    default:
      return 'warn';
  }
}

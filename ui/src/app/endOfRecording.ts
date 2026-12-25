// The end of a recording (D103): what the window announces, and the text of the error that stopped a recording.
// Plain TypeScript with type-only imports, so `node --test ui/tests/endOfRecording.test.ts` runs it without a build.
import type { RecordingInfo } from '../contract/ipc';
import type { Dict } from '../i18n';

export type EndNotice =
  /** Gone from the list: the engine discarded a recording shorter than 5 s (a toast). */
  | { kind: 'tooShort' }
  /** Kept: the saved card. */
  | { kind: 'saved'; info: RecordingInfo }
  /** Kept, but the engine stopped it with an error: the saved card with an error banner. */
  | { kind: 'error'; info: RecordingInfo; error: string };

/** Why the engine stopped this recording: the `lastError` of an `interrupted` recording, else null. */
export function stopError(r: RecordingInfo): string | null {
  return r.state === 'interrupted' && r.lastError ? r.lastError : null;
}

/**
 * The notice for a recording that just ended, from its entry in the list read after the end (undefined: absent).
 * The engine deletes only a recording shorter than 5 s that ended normally; one it stopped with an error stays
 * `interrupted` with a `lastError`, whatever its length (0 ms when no audio was sealed).
 */
export function endOfRecordingNotice(entry: RecordingInfo | undefined): EndNotice {
  if (!entry) return { kind: 'tooShort' };
  const error = stopError(entry);
  return error ? { kind: 'error', info: entry, error } : { kind: 'saved', info: entry };
}

// The engine's disk-write failures (mixer.rs): the encoder's failure flag ("... to disk"), and an encoder that could
// not finish because of an i/o or storage error ("...: i/o error: ...", "...: storage error: ...").
const DISK_WRITE_FAILURE = /^could not write the recording(?: to disk$|: (?:i\/o|storage) error)/;

/** A stop error for display: the localized storage text for a disk-write failure, else the engine's text (English, D47). */
export function stopErrorText(t: Dict, error: string): string {
  return DISK_WRITE_FAILURE.test(error) ? t.errors.storage : error;
}

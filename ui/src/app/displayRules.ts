// The words for a recording's state, for upload and command errors (WP2a2, founder answers 30, 33, 17). Plain
// TypeScript with type-only imports, so `node --test ui/tests/displayRules.test.ts` runs it without a build.
import type { IpcError, PlatformCapabilities, RecordingInfo, Settings } from '../contract/ipc';
import type { Dict } from '../i18n';

// The `lastError` texts of the start-up repair of recordings a crash left open (recover.rs): repaired, or not.
const RECOVERED_MESSAGE = 'The app stopped unexpectedly; the recording was repaired up to the last saved second.';
const REPAIR_FAILED_PREFIX = 'repair failed:';

/**
 * An `interrupted` recording the engine stopped with an error while the app ran: its `lastError` is the engine's reason
 * (mixer.rs). A recording repaired after a crash carries one of the repair texts instead, and a row without a reason
 * counts as a crash recovery as well.
 */
export function stoppedByError(r: RecordingInfo): boolean {
  const reason = r.state === 'interrupted' ? r.lastError?.trim() : '';
  return !!reason && reason !== RECOVERED_MESSAGE && !reason.startsWith(REPAIR_FAILED_PREFIX);
}

/** The pill text of an `interrupted` recording. */
export function interruptedText(t: Dict, r: RecordingInfo): string {
  return stoppedByError(r) ? t.status.stoppedByError : t.status.interrupted;
}

// Storage errors that get their own words (D118, D105): the exact texts of the engine (engine/mod.rs: a command it
// could not deliver, a stop that stopped waiting for the disk) and of the settings store (settings.rs). The engine's
// arrive as "storage error: <text>" (`PipelineError::Storage`), the shell's as the text alone.
const STORAGE_PREFIX = 'storage error: ';
const STORAGE_TEXTS: ReadonlyArray<readonly [string, keyof Dict['storageErrors']]> = [
  ['the recording is not responding: the disk or the recordings folder is busy; try again in a moment', 'notResponding'],
  ['the disk is not answering; the recording is closed as soon as it answers', 'stopPending'],
  [
    'settings cannot be saved in this session: settings.json could not be read when IronMemo Recorder started (another ' +
      'program may be using it); restart IronMemo Recorder to try again',
    'settingsReadOnly',
  ],
];

// A recordings folder the shell refuses (D98) arrives as invalidArgument "recordingsDir is not accepted: <rule>"
// (settings.rs, `check_folder_path`); each rule gets its own words, an unknown one a folder-specific text (D123).
const FOLDER_PREFIX = 'recordingsDir is not accepted: ';
const FOLDER_TEXTS: ReadonlyArray<readonly [string, keyof Dict['folderErrors']]> = [
  ['the folder must be an absolute path', 'absolute'],
  [String.raw`the folder must be an absolute path (C:\... or \\server\share\...)`, 'absolute'],
  [String.raw`device paths and \\?\ paths are not accepted`, 'devicePath'],
  [String.raw`a network folder needs a server and a share (\\server\share)`, 'network'],
  ['a network folder is accepted only as the default Documents folder', 'network'],
  ['a folder name must not contain < > : " | ? or *', 'badCharacter'],
  ['a folder name must not be a reserved device name (CON, NUL, COM1 ...)', 'reservedName'],
  ['a folder name must not end with a dot or a space', 'trailingDot'],
];

// invalidState refusals of the shell that get their own words (D123): start with Windows in an elevated run and an
// entry for every user (shell.rs, D114), a self-test already running or repeated too soon (self_test.rs, D102).
const STATE_TEXTS: ReadonlyArray<readonly [string, keyof Dict['refusals']]> = [
  [
    'start with Windows cannot be turned on while IronMemo Recorder runs as administrator: the entry would start it for ' +
      'every user of this PC. Start IronMemo Recorder normally and turn it on again',
    'elevatedAutostart',
  ],
  [
    'start with Windows stays on for every user of this PC: the entry was made while IronMemo Recorder ran as ' +
      'administrator, and only an administrator can remove it',
    'machineAutostart',
  ],
  ['a self-test is already running', 'selfTestRunning'],
  ['this self-test ran a moment ago; try again in a few seconds', 'selfTestCooldown'],
];

/**
 * The localized text of a command error: the precise one of a storage error, a refused recordings folder or a shell
 * refusal above, else the text of its code.
 */
export function commandErrorText(t: Dict, e: IpcError): string {
  if (e.code === 'storage') {
    const text = e.message.startsWith(STORAGE_PREFIX) ? e.message.slice(STORAGE_PREFIX.length) : e.message;
    const known = STORAGE_TEXTS.find(([message]) => message === text);
    if (known) return t.storageErrors[known[1]];
  }
  if (e.code === 'invalidArgument' && e.message.startsWith(FOLDER_PREFIX)) {
    const rule = e.message.slice(FOLDER_PREFIX.length);
    const known = FOLDER_TEXTS.find(([message]) => message === rule);
    return t.folderErrors[known ? known[1] : 'other'];
  }
  if (e.code === 'invalidState') {
    const known = STATE_TEXTS.find(([message]) => message === e.message);
    if (known) return t.refusals[known[1]];
  }
  return t.errors[e.code] ?? e.message;
}

/**
 * `lastError` of an upload parked because the sign-in expired (founder answer 30 А): the exact text of the upload
 * engine's `SESSION_EXPIRED_MESSAGE` (crates/audio-pipeline/src/impls/uploader.rs, added in this round).
 */
export const SESSION_EXPIRED_UPLOAD = 'Your session has expired. Sign in and press Upload to send this recording.';

// The texts an upload parked by a sign-in change carries in `lastError` (D122 pattern: matched exactly): the expired
// session above, the account-changed text (uploader.rs ACCOUNT_CHANGED_MESSAGE) and the sign-out and sign-in texts
// (src-tauri/src/services.rs SIGNED_OUT_MESSAGE, SIGNED_IN_MESSAGE). Each gets the window's words.
const UPLOAD_TEXTS: ReadonlyArray<readonly [string, keyof Dict['uploadErrors']]> = [
  [SESSION_EXPIRED_UPLOAD, 'sessionExpired'],
  ['The sign-in changed during the upload. Check which account is signed in and press Upload to send this recording.', 'accountChanged'],
  ['Signed out. Sign in and press Upload to send this recording.', 'signedOut'],
  ['You signed in. Press Upload to send this recording to the account that is signed in now.', 'signedIn'],
];

/**
 * The error of a failed upload (`lastError`) in the window's words: the precise text of a sign-in change above, any
 * other text as the engine wrote it (English, D47); null when there is none.
 */
export function uploadErrorText(t: Dict, lastError: string | null): string | null {
  if (!lastError || !lastError.trim()) return null;
  const known = UPLOAD_TEXTS.find(([message]) => message === lastError);
  return known ? t.uploadErrors[known[1]] : lastError;
}

/**
 * The warning next to the recordings folder when other users of this PC can read it (founder answer 33): the shell
 * computes `recordingsDirShared` from the folder's access list on every read.
 */
export function sharedFolderWarning(t: Dict, settings: Pick<Settings, 'recordingsDirShared'> | null): string | null {
  return settings?.recordingsDirShared === true ? t.settings.folderShared : null;
}

/**
 * The hint near the microphone choice in a remote desktop session (founder answer 17 Б): the microphone may not be
 * passed through, so the connection's microphone redirection is worth checking.
 */
export function remoteSessionHint(t: Dict, caps: Pick<PlatformCapabilities, 'remoteSession'> | null): string | null {
  return caps?.remoteSession === true ? t.mic.remoteHint : null;
}

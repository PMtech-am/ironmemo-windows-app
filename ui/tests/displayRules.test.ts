// The pill of an interrupted recording and the texts of command errors (WP2a2: 11b, 13).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/displayRules.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import type { IpcError, PlatformCapabilities, RecordingInfo, Settings } from '../src/contract/ipc.ts';
import {
  commandErrorText,
  interruptedText,
  remoteSessionHint,
  SESSION_EXPIRED_UPLOAD,
  sharedFolderWarning,
  stoppedByError,
  uploadErrorText,
} from '../src/app/displayRules.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

function rustSource(file: string): string {
  return readFileSync(new URL(`../../${file}`, import.meta.url), 'utf8');
}

// A `&str` constant as the Rust side writes it, read from its source so that a changed text fails here. A backslash
// at the end of a line continues the string without the line break and the next line's indentation.
function rustText(file: string, name: string): string {
  const found = new RegExp(String.raw`const ${name}: &str =\s*"((?:[^"\\]|\\[\s\S])*)";`).exec(rustSource(file));
  assert.ok(found, `${name} is declared in ${file}`);
  return found[1].replace(/\\\r?\n\s*/g, '');
}

const RECOVER_RS = 'crates/audio-pipeline/src/impls/engine/recover.rs';
const ENGINE_RS = 'crates/audio-pipeline/src/impls/engine/mod.rs';
const RECOVERED = rustText(RECOVER_RS, 'RECOVERED_MESSAGE');
const NOT_RESPONDING = rustText(ENGINE_RS, 'NOT_RESPONDING');
const STOP_PENDING = rustText(ENGINE_RS, 'STOP_PENDING');
const SETTINGS_READ_ONLY = rustText('src-tauri/src/settings.rs', 'SETTINGS_READ_ONLY');

function recording(extra: Partial<RecordingInfo>): RecordingInfo {
  return {
    id: 'rec-1766653200000',
    title: 'Zoom 25.12.2026',
    createdAtMs: Date.UTC(2026, 11, 25, 9, 0),
    durationMs: 600_000,
    bytes: 3_600_000,
    speechMs: 420_000,
    sourceLabel: 'Zoom',
    sourceKind: 'processTree',
    state: 'interrupted',
    remoteId: null,
    lastError: null,
    consentConfirmed: true,
    noticeCopied: false,
    segmentCount: 20,
    bookmarks: [],
    ...extra,
  };
}

function error(code: IpcError['code'], message: string): IpcError {
  return { code, message };
}

test('the Rust texts the rules match are where the test reads them', () => {
  assert.ok(RECOVERED.startsWith('The app stopped unexpectedly'), RECOVERED);
  assert.ok(rustSource(RECOVER_RS).includes('format!("repair failed: {e}")'), 'recover.rs writes "repair failed: <reason>"');
  assert.ok(rustSource('crates/audio-pipeline/src/lib.rs').includes('#[error("storage error: {0}")]'), 'the engine prefixes storage errors');
  assert.ok(NOT_RESPONDING.startsWith('the recording is not responding'), NOT_RESPONDING);
  assert.ok(STOP_PENDING.startsWith('the disk is not answering'), STOP_PENDING);
  assert.ok(SETTINGS_READ_ONLY.includes('settings.json could not be read') && !SETTINGS_READ_ONLY.includes('\\'), SETTINGS_READ_ONLY);
});

test('a recording repaired after a crash keeps the crash pill', () => {
  const repaired = recording({ lastError: RECOVERED });
  assert.equal(stoppedByError(repaired), false);
  assert.equal(interruptedText(ru, repaired), 'Восстановлена после сбоя');
  assert.equal(interruptedText(en, repaired), 'Recovered after a crash');
});

test('a crash recovery whose repair failed, or an old row without a reason, keeps the crash pill', () => {
  for (const lastError of ['repair failed: storage error: database is locked', null, '', '   ']) {
    const row = recording({ lastError });
    assert.equal(stoppedByError(row), false, String(lastError));
    assert.equal(interruptedText(ru, row), ru.status.interrupted, String(lastError));
  }
});

test('a recording the engine stopped with an error while the app ran gets its own pill', () => {
  const reasons = [
    'could not write the recording to disk',
    'internal error while mixing',
    'could not write the recording: storage error: the disk is full',
  ];
  for (const lastError of reasons) {
    const stopped = recording({ lastError, durationMs: 0, bytes: 0, speechMs: null, segmentCount: 0 });
    assert.equal(stoppedByError(stopped), true, lastError);
    assert.equal(interruptedText(ru, stopped), 'Остановлена из-за ошибки', lastError);
    assert.equal(interruptedText(en, stopped), 'Stopped by an error', lastError);
  }
  assert.notEqual(ru.status.stoppedByError, ru.status.interrupted);
  assert.notEqual(en.status.stoppedByError, en.status.interrupted);
});

test('only an interrupted recording counts as stopped by an error', () => {
  assert.equal(stoppedByError(recording({ state: 'failed', lastError: 'network error: connection reset' })), false);
  assert.equal(stoppedByError(recording({ state: 'savedLocal', lastError: 'Upload cancelled.' })), false);
});

test('a command the engine could not deliver gets the precise text, with or without the engine prefix', () => {
  for (const message of [`storage error: ${NOT_RESPONDING}`, NOT_RESPONDING]) {
    assert.equal(commandErrorText(ru, error('storage', message)), ru.storageErrors.notResponding, message);
    assert.equal(commandErrorText(en, error('storage', message)), en.storageErrors.notResponding, message);
  }
  assert.ok(ru.storageErrors.notResponding.startsWith('Запись не отвечает'));
  assert.ok(en.storageErrors.notResponding.startsWith('The recording is not responding'));
});

test('a stop that stopped waiting for the disk gets the precise text', () => {
  const stop = error('storage', `storage error: ${STOP_PENDING}`);
  assert.equal(commandErrorText(ru, stop), ru.storageErrors.stopPending);
  assert.equal(commandErrorText(en, stop), en.storageErrors.stopPending);
  assert.ok(ru.storageErrors.stopPending.startsWith('Диск не отвечает'));
  assert.ok(en.storageErrors.stopPending.startsWith('The disk is not responding'));
});

test('a settings change refused because settings.json was unreadable gets the precise text', () => {
  const refused = error('storage', SETTINGS_READ_ONLY);
  assert.equal(commandErrorText(ru, refused), ru.storageErrors.settingsReadOnly);
  assert.equal(commandErrorText(en, refused), en.storageErrors.settingsReadOnly);
  assert.ok(ru.storageErrors.settingsReadOnly.includes('Перезапустите IronMemo Recorder'));
  assert.ok(en.storageErrors.settingsReadOnly.includes('Restart IronMemo Recorder'));
});

test('every other storage error keeps the generic storage text', () => {
  for (const message of [
    'storage error: database is locked',
    'could not write the recording to disk',
    `storage error: ${NOT_RESPONDING} (2)`,
    `storage error: ${STOP_PENDING.toUpperCase()}`,
    '',
  ]) {
    assert.equal(commandErrorText(ru, error('storage', message)), 'Не удалось сохранить данные на диск.', message);
    assert.equal(commandErrorText(en, error('storage', message)), en.errors.storage, message);
  }
});

test('other codes keep their own text, even with one of the storage messages', () => {
  assert.equal(commandErrorText(ru, error('invalidState', NOT_RESPONDING)), ru.errors.invalidState);
  assert.equal(commandErrorText(en, error('network', 'network error: timed out')), en.errors.network);
  const unknown = { code: 'futureCode', message: 'a code this build does not know' } as unknown as IpcError;
  assert.equal(commandErrorText(ru, unknown), 'a code this build does not know');
});

// D123: the rules of `check_folder_path` (settings.rs), read from the source: a changed or added rule fails here until
// the window has words for it.
function folderRules(): string[] {
  const source = rustSource('src-tauri/src/settings.rs').replace(/\r\n/g, '\n');
  const start = source.indexOf('pub fn check_folder_path(');
  assert.ok(start >= 0, 'check_folder_path is declared in settings.rs');
  const body = source.slice(start, source.indexOf('\n}\n', start));
  const rules: string[] = [];
  const literal = /Err\((?:r#"(.*?)"#|r"([^"]*)"|"((?:[^"\\]|\\.)*)")\.to_string\(\)\)/g;
  for (let m = literal.exec(body); m; m = literal.exec(body)) rules.push(m[1] ?? m[2] ?? m[3].replace(/\\(.)/g, '$1'));
  return rules;
}
const FOLDER_REFUSED = 'recordingsDir is not accepted: ';

test('the folder rules and the refusal prefix are where the test reads them', () => {
  assert.equal(folderRules().length, 8, folderRules().join(' | '));
  const settings = rustSource('src-tauri/src/settings.rs');
  assert.equal(settings.split('invalid_argument(format!("recordingsDir is not accepted: {problem}"))').length - 1, 2, 'the window and the stored value');
});

test('every folder rule of the shell gets its own words in both languages', () => {
  for (const rule of folderRules()) {
    for (const t of [ru, en]) {
      const text = commandErrorText(t, error('invalidArgument', FOLDER_REFUSED + rule));
      assert.notEqual(text, t.errors.invalidArgument, rule);
      assert.notEqual(text, t.folderErrors.other, rule);
    }
  }
  const network = error('invalidArgument', `${FOLDER_REFUSED}a network folder is accepted only as the default Documents folder`);
  assert.equal(commandErrorText(ru, network), 'Сетевые папки не принимаются. Выберите папку на диске этого компьютера.');
  assert.equal(commandErrorText(en, network), en.folderErrors.network);
  const device = error('invalidArgument', String.raw`recordingsDir is not accepted: device paths and \\?\ paths are not accepted`);
  assert.ok(commandErrorText(ru, device).includes(String.raw`\\?\ `), commandErrorText(ru, device));
});

test('an unknown folder rule gets the folder text, other invalid values keep the generic one', () => {
  assert.equal(commandErrorText(ru, error('invalidArgument', `${FOLDER_REFUSED}a rule added later`)), ru.folderErrors.other);
  assert.equal(commandErrorText(en, error('invalidArgument', `${FOLDER_REFUSED}a rule added later`)), en.folderErrors.other);
  assert.equal(commandErrorText(ru, error('invalidArgument', 'source label is not valid')), 'Неверное значение.');
  assert.equal(commandErrorText(ru, error('invalidState', `${FOLDER_REFUSED}a folder name must not end with a dot or a space`)), ru.errors.invalidState);
});

test('start with Windows and self-test refusals get their own words', () => {
  const selfTest = rustSource('src-tauri/src/self_test.rs');
  const running = 'a self-test is already running';
  const cooldown = 'this self-test ran a moment ago; try again in a few seconds';
  assert.ok(selfTest.includes(`invalid_state("${running}")`), 'self_test.rs refuses a second test with this text');
  assert.ok(selfTest.includes(`invalid_state("${cooldown}")`), 'self_test.rs refuses a repeat with this text');
  const cases: Array<[string, keyof typeof ru.refusals]> = [
    [rustText('src-tauri/src/shell.rs', 'ELEVATED_AUTOSTART'), 'elevatedAutostart'],
    [rustText('src-tauri/src/shell.rs', 'MACHINE_AUTOSTART'), 'machineAutostart'],
    [running, 'selfTestRunning'],
    [cooldown, 'selfTestCooldown'],
  ];
  for (const [message, key] of cases) {
    assert.equal(commandErrorText(ru, error('invalidState', message)), ru.refusals[key], message);
    assert.equal(commandErrorText(en, error('invalidState', message)), en.refusals[key], message);
    assert.equal(commandErrorText(ru, error('internal', message)), ru.errors.internal, `${message} under another code`);
  }
  assert.ok(ru.refusals.elevatedAutostart.startsWith('Автозапуск нельзя включить'));
  assert.equal(commandErrorText(ru, error('invalidState', 'a recording is already in progress')), ru.errors.invalidState);
});

// Founder answer 30 А: an upload parked because the sign-in expired. The upload engine's text is a Rust constant the
// upload leaf adds in this round (uploader.rs SESSION_EXPIRED_MESSAGE); once it is there, the window's copy must match it.
const UPLOADER_RS = 'crates/audio-pipeline/src/impls/uploader.rs';
const SESSION_EXPIRED_TEXT = 'Your session has expired. Sign in and press Upload to send this recording.';

test("the session-expired upload text is shown in the window's words", () => {
  assert.equal(SESSION_EXPIRED_UPLOAD, SESSION_EXPIRED_TEXT);
  if (rustSource(UPLOADER_RS).includes('SESSION_EXPIRED_MESSAGE')) {
    assert.equal(rustText(UPLOADER_RS, 'SESSION_EXPIRED_MESSAGE'), SESSION_EXPIRED_UPLOAD);
  }
  assert.equal(uploadErrorText(ru, SESSION_EXPIRED_TEXT), 'Сессия истекла. Войдите и нажмите «Отправить в IronMemo», чтобы отправить эту запись.');
  assert.equal(
    uploadErrorText(en, SESSION_EXPIRED_TEXT),
    'Your session has expired. Sign in and press “Upload to IronMemo” to send this recording.',
  );
  // The text names the button the saved card shows.
  assert.ok(uploadErrorText(ru, SESSION_EXPIRED_TEXT)?.includes(`«${ru.saved.upload}»`));
  assert.ok(uploadErrorText(en, SESSION_EXPIRED_TEXT)?.includes(`“${en.saved.upload}”`));
  // Matched exactly (D122): a changed text stays as the engine wrote it.
  assert.equal(uploadErrorText(ru, `${SESSION_EXPIRED_TEXT} `), `${SESSION_EXPIRED_TEXT} `);
  assert.equal(uploadErrorText(ru, SESSION_EXPIRED_TEXT.toLowerCase()), SESSION_EXPIRED_TEXT.toLowerCase());
});

test("the other sign-in upload texts are shown in the window's words", () => {
  const cases: Array<[string, keyof typeof ru.uploadErrors]> = [
    [rustText(UPLOADER_RS, 'ACCOUNT_CHANGED_MESSAGE'), 'accountChanged'],
    [rustText('src-tauri/src/services.rs', 'SIGNED_OUT_MESSAGE'), 'signedOut'],
    [rustText('src-tauri/src/services.rs', 'SIGNED_IN_MESSAGE'), 'signedIn'],
  ];
  for (const [message, key] of cases) {
    assert.equal(uploadErrorText(ru, message), ru.uploadErrors[key], message);
    assert.equal(uploadErrorText(en, message), en.uploadErrors[key], message);
    assert.match(ru.uploadErrors[key], /«Отправить в IronMemo»/, key);
  }
});

test('an upload error without a known text stays as the engine wrote it', () => {
  assert.equal(uploadErrorText(ru, 'network error: connection reset'), 'network error: connection reset');
  assert.equal(uploadErrorText(ru, null), null);
  assert.equal(uploadErrorText(en, ''), null);
  assert.equal(uploadErrorText(en, '   '), null);
});

function settings(extra: Partial<Settings>): Pick<Settings, 'recordingsDirShared'> {
  return { recordingsDirShared: false, ...extra };
}

test('the shared-folder warning shows only for a shared recordings folder', () => {
  assert.equal(
    sharedFolderWarning(ru, settings({ recordingsDirShared: true })),
    'Записи в этой папке могут читать другие пользователи этого ПК. Лучше выбрать личную папку, например в «Документах».',
  );
  assert.equal(sharedFolderWarning(en, settings({ recordingsDirShared: true })), en.settings.folderShared);
  assert.match(en.settings.folderShared, /other users of this PC/i);
  assert.match(en.settings.folderShared, /private folder/);
  assert.equal(sharedFolderWarning(ru, settings({ recordingsDirShared: false })), null);
  assert.equal(sharedFolderWarning(ru, null), null, 'before the settings arrive');
});

function caps(remoteSession: boolean): PlatformCapabilities {
  return { osBuild: 26100, processCapture: 'official', systemOutputCapture: true, remoteSession };
}

test('the remote-session hint shows only in a remote session', () => {
  assert.equal(
    remoteSessionHint(ru, caps(true)),
    'Это сеанс удалённого рабочего стола: микрофон в нём может не передаваться. Проверьте перенаправление микрофона в настройках подключения.',
  );
  assert.equal(remoteSessionHint(en, caps(true)), en.mic.remoteHint);
  assert.match(en.mic.remoteHint, /remote desktop session/);
  assert.match(en.mic.remoteHint, /microphone redirection/);
  assert.equal(remoteSessionHint(ru, caps(false)), null);
  assert.equal(remoteSessionHint(en, null), null, 'before the capabilities arrive');
});

test('the ducking help names the Windows setting that turns it off', () => {
  assert.match(ru.settings.duckingText, /Панель управления → Звук → вкладка «Связь» → «Действие не требуется»/);
  assert.match(en.settings.duckingText, /Control Panel → Sound → Communications tab → “Do nothing”/);
  assert.match(ru.settings.duckingText, /приглушает/);
  assert.match(en.settings.duckingText, /lowering them for calls/);
  // Founder answer 18: the measurement (D131) showed the recorder's own capture lowers nothing (0.00 dB) and a call's
  // communications stream does, so the help speaks of a call, never of a recording that starts.
  assert.match(ru.settings.duckingTitle, /во время звонка/);
  assert.match(en.settings.duckingTitle, /during a call/);
  assert.doesNotMatch(ru.settings.duckingText, /при начале записи/);
  assert.doesNotMatch(en.settings.duckingText, /recording starts/);
});

// End of a recording: which notice the window shows (LB3, D103).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/endOfRecording.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { RecordingInfo } from '../src/contract/ipc.ts';
import { endOfRecordingNotice, stopError, stopErrorText } from '../src/app/endOfRecording.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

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
    state: 'savedLocal',
    remoteId: null,
    lastError: null,
    consentConfirmed: true,
    noticeCopied: false,
    segmentCount: 20,
    bookmarks: [],
    ...extra,
  };
}

test('missing from the list: the engine discarded it, so the "too short" toast', () => {
  assert.deepEqual(endOfRecordingNotice(undefined), { kind: 'tooShort' });
});

test('interrupted with 0 ms and a lastError: an error notice, not the "deleted" toast', () => {
  const entry = recording({
    state: 'interrupted',
    durationMs: 0,
    bytes: 0,
    speechMs: null,
    segmentCount: 0,
    lastError: 'could not write the recording to disk',
  });
  const notice = endOfRecordingNotice(entry);
  assert.notEqual(notice.kind, 'tooShort');
  assert.deepEqual(notice, { kind: 'error', info: entry, error: 'could not write the recording to disk' });
});

test('interrupted late in a long recording: an error notice too', () => {
  const entry = recording({ state: 'interrupted', durationMs: 2_700_000, lastError: 'the encoder stopped unexpectedly' });
  assert.deepEqual(endOfRecordingNotice(entry), { kind: 'error', info: entry, error: 'the encoder stopped unexpectedly' });
});

test('a normal recording of 5 s or more: the saved card', () => {
  for (const durationMs of [5_000, 600_000]) {
    const entry = recording({ durationMs });
    assert.deepEqual(endOfRecordingNotice(entry), { kind: 'saved', info: entry });
  }
});

test('present in the list means kept: never the toast, whatever the state', () => {
  const kept = [
    recording({ state: 'queued' }), // "upload automatically after Stop" queued it already
    recording({ state: 'savedLocal', lastError: 'The recording is silent on both channels.' }),
    recording({ state: 'interrupted', lastError: null }),
    recording({ state: 'savedLocal', durationMs: 4_999 }),
  ];
  for (const entry of kept) assert.deepEqual(endOfRecordingNotice(entry), { kind: 'saved', info: entry });
});

test('stopError: only the lastError of an interrupted recording', () => {
  assert.equal(stopError(recording({ state: 'interrupted', lastError: 'internal error while mixing' })), 'internal error while mixing');
  assert.equal(stopError(recording({ state: 'interrupted', lastError: null })), null);
  assert.equal(stopError(recording({ state: 'interrupted', lastError: '' })), null);
  assert.equal(stopError(recording({ state: 'failed', lastError: 'Sign in to upload this recording.' })), null);
});

test('stopErrorText: the localized storage text for the engine disk-write failures', () => {
  const disk = [
    'could not write the recording to disk',
    'could not write the recording: i/o error: Access is denied. (os error 5)',
    'could not write the recording: storage error: database or disk is full',
  ];
  for (const error of disk) {
    assert.equal(stopErrorText(ru, error), ru.errors.storage);
    assert.equal(stopErrorText(en, error), en.errors.storage);
  }
  assert.equal(stopErrorText(ru, 'could not write the recording to disk'), 'Не удалось сохранить данные на диск.');
});

test('stopErrorText: any other cause verbatim (English, D47)', () => {
  const other = [
    'the encoder stopped unexpectedly',
    'internal error while mixing',
    'could not write the recording: codec error: encoder thread panicked',
    'The app stopped unexpectedly; the recording was repaired up to the last saved second.',
  ];
  for (const error of other) assert.equal(stopErrorText(ru, error), error);
});

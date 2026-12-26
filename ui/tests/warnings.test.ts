// A recording's warnings end with it (LB11 window part, D107); which one shows first, and their words (founder
// answers 15, 16 В, 19, 21, 32).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/warnings.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import type { AppSource, Phase, RecorderStatus, Warning, WarningCode } from '../src/contract/ipc.ts';
import {
  mergeStatusWarnings,
  WARNING_ORDER,
  warningKind,
  warningRank,
  warningText,
  wholePcAlternatives,
} from '../src/app/warnings.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

function status(phase: Phase, warnings: Warning[] = []): RecorderStatus {
  return {
    phase,
    recordingId: phase === 'idle' ? null : 'rec-2',
    title: null,
    sourceLabel: null,
    sourceKind: null,
    microphoneName: null,
    startedAtMs: null,
    elapsedMs: 0,
    maxDurationMs: 240 * 60_000,
    micMuted: false,
    bookmarkCount: 0,
    warnings,
  };
}

function warning(code: WarningCode, atMs = 0, active = true): Warning {
  return { code, message: code, atMs, active };
}

test('a LowCredits that arrived after the stop does not show in the next recording', () => {
  // The credits check of the previous recording answered after its idle status (a Warning event while idle).
  const idle = { lowCredits: warning('lowCredits', 300_000) };
  assert.deepEqual(mergeStatusWarnings(idle, 'idle', status('starting')), {});
  assert.deepEqual(mergeStatusWarnings(idle, 'idle', status('recording')), {});
});

test('the new recording keeps the warnings of its first status', () => {
  const idle = { lowCredits: warning('lowCredits', 300_000) };
  const bluetooth = warning('bluetoothMic', 0);
  assert.deepEqual(mergeStatusWarnings(idle, 'idle', status('recording', [bluetooth])), { bluetoothMic: bluetooth });
});

test('warnings that outlive a recording survive its start and its stop', () => {
  const persistent = {
    offline: warning('offline', 1),
    uploadFailed: warning('uploadFailed', 2),
    processCaptureUnavailable: warning('processCaptureUnavailable', 3),
  };
  assert.deepEqual(mergeStatusWarnings({ ...persistent, lowCredits: warning('lowCredits') }, 'idle', status('starting')), persistent);
  assert.deepEqual(mergeStatusWarnings({ ...persistent, lowDisk: warning('lowDisk') }, 'recording', status('idle')), persistent);
});

test('during a recording the map follows the status and keeps Warning events', () => {
  const credits = warning('lowCredits', 0);
  const lowDisk = warning('lowDisk', 5_000);
  const map = { lowCredits: credits, lowDisk };
  assert.deepEqual(mergeStatusWarnings(map, 'recording', status('paused')), map);
  assert.deepEqual(mergeStatusWarnings(map, 'paused', status('recording', [warning('lowDisk', 9_000, false)])), { lowCredits: credits });
});

// The warning codes of the frozen contract, read from its source: a code added there fails here until the window
// orders it and has words for it.
function contractCodes(): WarningCode[] {
  const source = readFileSync(new URL('../src/contract/ipc.ts', import.meta.url), 'utf8');
  const union = /export type WarningCode =([^;]*);/.exec(source);
  assert.ok(union, 'WarningCode is declared in ipc.ts');
  return [...union[1].matchAll(/'([A-Za-z]+)'/g)].map((m) => m[1] as WarningCode);
}

const NEW_WARNINGS: WarningCode[] = ['outputMuted', 'lowOutputVolume', 'microphoneClipping', 'diskNotResponding'];

test('the four new warnings have texts in both languages', () => {
  for (const code of NEW_WARNINGS) {
    for (const kind of ['systemOutput', 'processTree'] as const) {
      const russian = warningText(ru, warning(code), 'Zoom', kind);
      const english = warningText(en, warning(code), 'Zoom', kind);
      assert.notEqual(russian, code, `${code} has Russian words`);
      assert.notEqual(english, code, `${code} has English words`);
      assert.match(russian, /[а-яё]{4}/i, `${code}: ${russian}`);
      assert.doesNotMatch(english, /[а-яё]/i, `${code}: ${english}`);
      assert.ok(russian.endsWith('.') && english.endsWith('.'), `${code} reads as sentences`);
    }
    assert.ok(WARNING_ORDER.includes(code), `${code} has a place in the order`);
  }
  // What each one asks the person to do.
  assert.match(warningText(ru, warning('outputMuted'), 'Весь звук ПК', 'systemOutput'), /Включите звук\.$/);
  assert.match(warningText(en, warning('lowOutputVolume'), 'All PC audio', 'systemOutput'), /Turn the volume up\.$/);
  assert.match(warningText(ru, warning('microphoneClipping'), 'Zoom', 'processTree'), /Уменьшите уровень микрофона/);
  assert.match(warningText(en, warning('diskNotResponding'), 'Zoom', 'processTree'), /some sound may be lost/);
  assert.match(warningText(ru, warning('diskNotResponding'), 'Zoom', 'processTree'), /часть звука может не сохраниться/);
  // A disk that does not answer can lose sound: an error, not a hint.
  assert.equal(warningKind('diskNotResponding'), 'err');
  assert.equal(warningKind('outputMuted'), 'warn');
  assert.equal(warningKind('lowOutputVolume'), 'warn');
  assert.equal(warningKind('microphoneClipping'), 'warn');
});

test('every warning code has a place in the order and words in both languages', () => {
  const codes = contractCodes();
  assert.equal(codes.length, 20, codes.join(' | '));
  assert.deepEqual([...WARNING_ORDER].sort(), [...codes].sort(), 'each code once');
  for (const code of codes) {
    for (const t of [ru, en]) {
      for (const kind of ['systemOutput', 'processTree', null] as const) {
        const text = warningText(t, warning(code), 'Zoom', kind);
        assert.ok(text.length > 15 && text !== code, `${code} (${kind}): ${text}`);
      }
    }
  }
  // The cause before the silence it makes; losing the other side or the disk first of all.
  assert.ok(warningRank('outputMuted') < warningRank('silenceFromSource'));
  assert.ok(warningRank('diskNotResponding') < warningRank('lowDisk'));
  assert.ok(warningRank('microphoneClipping') < warningRank('offline'));
  assert.equal(warningRank('sourceExited'), 0);
});

test('a warning this build does not know goes last and keeps the engine text', () => {
  const future = { code: 'futureWarning', message: 'the engine says something new', atMs: 0, active: true } as unknown as Warning;
  assert.equal(warningRank(future.code), WARNING_ORDER.length);
  assert.ok(warningRank(future.code) > warningRank('processCaptureUnavailable'));
  assert.equal(warningText(ru, future, 'Zoom', 'processTree'), 'the engine says something new');
  assert.equal(warningKind(future.code), 'warn');
});

test('silence on «Весь звук ПК» speaks of another output and suggests that output or the call app', () => {
  for (const code of ['sourceSilentWhilePlaying', 'silenceFromSource'] as const) {
    const wholePc = warningText(ru, warning(code), 'Весь звук ПК', 'systemOutput');
    assert.match(wholePc, /другом устройстве вывода/, wholePc);
    assert.ok(!wholePc.includes('Выберите другое приложение или «Весь звук ПК»'), 'no advice to pick what is already recorded');
    assert.match(warningText(en, warning(code), 'All PC audio', 'systemOutput'), /another output( device)?/);
  }
  const playing = warningText(ru, warning('sourceSilentWhilePlaying'), 'Весь звук ПК', 'systemOutput');
  assert.match(playing, /Выберите это устройство вывода/);
  assert.match(playing, /приложение звонка/);
  const playingEn = warningText(en, warning('sourceSilentWhilePlaying'), 'All PC audio', 'systemOutput');
  assert.match(playingEn, /choose that output/i);
  assert.match(playingEn, /call app/);
  // A single app keeps naming the app.
  assert.match(warningText(ru, warning('sourceSilentWhilePlaying'), 'Zoom', 'processTree'), /^Zoom играет звук/);
  assert.match(warningText(en, warning('silenceFromSource'), 'Zoom', 'processTree'), /No sound from Zoom/);
});

function source(label: string, playing: boolean, extra: Partial<AppSource> = {}): AppSource {
  return {
    rootPid: label.length * 100,
    rootStartedAtMs: null,
    exeName: `${label}.exe`,
    label,
    knownApp: null,
    processCount: 1,
    hasAudioSession: true,
    playing,
    notes: [],
    ...extra,
  };
}

test('the whole-PC silence banner offers to record the apps that play sound', () => {
  const zoom = source('Zoom', true, { knownApp: 'zoom' });
  const teams = source('Microsoft Teams', true, { knownApp: 'teams', notes: ['callAudioNeedsSystemOutput'] });
  const chrome = source('Google Chrome', true, { knownApp: 'chrome', notes: ['allBrowserTabs'] });
  const telegram = source('Telegram', false, { knownApp: 'telegram' });
  const discord = source('Discord', true, { knownApp: 'discord' });
  const viaOutput = source('Softphone', true, { notes: ['callAudioNeedsSystemOutput'] });
  assert.deepEqual(wholePcAlternatives([teams, zoom, telegram, viaOutput, chrome, discord]), [zoom, chrome], 'playing, not via the output, two at most');
  assert.deepEqual(wholePcAlternatives([telegram, teams]), []);
  assert.deepEqual(wholePcAlternatives([zoom, chrome, discord], 3), [zoom, chrome, discord]);
  assert.equal(ru.warnings.recordApp('Zoom'), 'Записывать Zoom');
  assert.equal(en.warnings.recordApp('Zoom'), 'Record Zoom');
});

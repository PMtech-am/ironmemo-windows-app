// A recording's warnings end with it (LB11 window part, D107).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/warnings.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { Phase, RecorderStatus, Warning, WarningCode } from '../src/contract/ipc.ts';
import { mergeStatusWarnings } from '../src/app/warnings.ts';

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

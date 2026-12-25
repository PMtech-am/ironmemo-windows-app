// "Today" / "Yesterday" by calendar day (LB12, D108).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/format.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { when } from '../src/app/format.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

// The test process runs in Los Angeles time, set before any date is made: DST ends there on 2026-11-01 (a 25-hour
// day) and starts on 2026-03-08 (a 23-hour day).
process.env.TZ = 'America/Los_Angeles';

const at = (y: number, m: number, d: number, h = 0, min = 0) => new Date(y, m - 1, d, h, min).getTime();

test('the time zone is in effect', () => {
  assert.equal(new Date(at(2026, 10, 31, 12)).getTimezoneOffset(), 420, 'PDT before the change');
  assert.equal(new Date(at(2026, 11, 2, 12)).getTimezoneOffset(), 480, 'PST after the change');
});

test('day after DST ended: 00:00-01:00 of the 25-hour day is still "yesterday"', () => {
  const now = new Date(at(2026, 11, 2, 10, 0));
  assert.equal(when(at(2026, 11, 1, 0, 30), ru, now), 'Вчера 00:30');
  assert.equal(when(at(2026, 11, 1, 0, 30), en, now), 'Yesterday 00:30');
  assert.equal(when(at(2026, 11, 1, 0, 0), ru, now), 'Вчера 00:00', 'the first minute of yesterday');
  assert.equal(when(at(2026, 11, 1, 0, 0) - 60_000, ru, now), '31.10 23:59', 'the day before yesterday');
});

test('day after DST started: 23:00-24:00 two days ago is not "yesterday"', () => {
  const now = new Date(at(2026, 3, 9, 10, 0));
  assert.equal(when(at(2026, 3, 7, 23, 30), ru, now), '07.03 23:30');
  assert.equal(when(at(2026, 3, 8, 0, 0), ru, now), 'Вчера 00:00');
});

test('today, and yesterday across a year boundary', () => {
  const now = new Date(at(2027, 1, 1, 9, 0));
  assert.equal(when(at(2027, 1, 1, 0, 0), ru, now), 'Сегодня 00:00');
  assert.equal(when(at(2026, 12, 31, 23, 59), ru, now), 'Вчера 23:59');
  assert.equal(when(at(2026, 12, 30, 12, 0), ru, now), '30.12.2026 12:00');
});

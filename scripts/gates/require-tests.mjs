#!/usr/bin/env node
// Gate oracle: run a test command (cargo test ...) and require named tests to pass.
// Usage: node scripts/gates/require-tests.mjs [--require a,b,c] [--min N] [--no-skip] -- <command> <args...>
// Passes only if the command exits 0, no "test result" line reports failures, every required test name appears
// as "test <path>::<name> ... ok", at least N tests passed, and (with --no-skip) no output line mentions SKIP.
import { spawnSync } from 'node:child_process';

const argv = process.argv.slice(2);
const sep = argv.indexOf('--');
if (sep < 0 || sep === argv.length - 1) {
  console.error('usage: require-tests.mjs [--require a,b] [--min N] [--no-skip] -- <command...>');
  process.exit(2);
}
const opts = argv.slice(0, sep);
const cmd = argv.slice(sep + 1);
const reqAt = opts.indexOf('--require');
const required = reqAt >= 0 ? opts[reqAt + 1].split(',').map((s) => s.trim()).filter(Boolean) : [];
const minAt = opts.indexOf('--min');
const min = minAt >= 0 ? Number(opts[minAt + 1]) : 1;
const noSkip = opts.includes('--no-skip');

const r = spawnSync(cmd[0], cmd.slice(1), { encoding: 'utf8', shell: process.platform === 'win32', maxBuffer: 64 * 1024 * 1024 });
const out = `${r.stdout || ''}\n${r.stderr || ''}`;
const problems = [];
if (r.status !== 0) problems.push(`command exited ${r.status}`);
let passed = 0;
let failed = 0;
for (const m of out.matchAll(/test result: (\w+)\. (\d+) passed; (\d+) failed/g)) {
  passed += Number(m[2]);
  failed += Number(m[3]);
  if (m[1] !== 'ok') problems.push(`a test binary reported "${m[1]}"`);
}
if (failed) problems.push(`${failed} test(s) failed`);
if (passed < min) problems.push(`only ${passed} tests passed (need >= ${min})`);
const okNames = new Set([...out.matchAll(/^test (\S+) \.\.\. ok\s*$/gm)].map((m) => m[1].split('::').pop()));
const missing = required.filter((n) => !okNames.has(n));
if (missing.length) problems.push(`required tests not passing: ${missing.join(', ')}`);
if (noSkip) {
  const skips = out.split(/\r?\n/).filter((l) => /\bSKIP/i.test(l));
  if (skips.length) problems.push(`skipped tests reported:\n  ${skips.slice(0, 10).join('\n  ')}`);
}
if (problems.length) {
  console.error(`FAIL:\n - ${problems.join('\n - ')}\n--- last output ---\n${out.split(/\r?\n/).slice(-40).join('\n')}`);
  process.exit(1);
}
console.log(`TESTS VERIFIED (${passed} passed, ${required.length} required present)`);

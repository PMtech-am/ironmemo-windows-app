#!/usr/bin/env node
// Gate oracle (CI checks job, decision D49): `cargo fmt --all -- --check` with the repository's rustfmt.toml finds
// nothing outside the frozen contract files. The frozen files (the FROZEN list of check-freeze.mjs, docs/06.5) keep
// the layout they were frozen with: reformatting them would break the freeze gate.
// Prints "FMT VERIFIED (...)" and exits 0 only on success; any rustfmt error fails the gate.
// Positive control: misformat one line of a non-frozen .rs file (for example `fn  x( ){}`): the gate must FAIL.
import { readFileSync } from 'node:fs';
import { execFileSync, spawnSync } from 'node:child_process';
import { isAbsolute, relative, resolve } from 'node:path';

const fail = (m) => { console.error('FAIL: ' + m); process.exit(1); };
let root;
try { root = execFileSync('git', ['rev-parse', '--show-toplevel'], { encoding: 'utf8' }).trim(); } catch { fail('not inside a git checkout'); }
let freezeSrc;
try { freezeSrc = readFileSync(resolve(root, 'scripts/gates/check-freeze.mjs'), 'utf8'); } catch { fail('scripts/gates/check-freeze.mjs missing'); }
const list = freezeSrc.match(/const FROZEN = \[([^\]]*)\]/);
if (!list) fail('no FROZEN list in scripts/gates/check-freeze.mjs');
const FROZEN = [...list[1].matchAll(/'([^']+)'/g)].map((m) => m[1]);
if (!FROZEN.length) fail('the FROZEN list in scripts/gates/check-freeze.mjs is empty');
const isFrozen = (rel) => FROZEN.some((f) => rel === f || rel.startsWith(f + '/'));

const run = spawnSync('cargo', ['fmt', '--all', '--', '--check'], { cwd: root, encoding: 'utf8', maxBuffer: 256 * 1024 * 1024 });
if (run.error) fail(`cannot run cargo fmt: ${run.error.message}`);
const stderr = run.stderr || '';
const errors = stderr.split(/\r?\n/).filter((l) => /^\s*error\b/i.test(l));
if (errors.length) fail(`rustfmt reported errors:\n${stderr.trim()}`);
const diffs = new Set();
for (const line of (run.stdout || '').split(/\r?\n/)) {
  const m = line.match(/^Diff in (.+?)(?::\d+:| at line \d+:)\s*$/);
  if (!m) continue;
  let p = m[1].replace(/^\\\\\?\\/, '');
  if (!isAbsolute(p)) p = resolve(root, p);
  diffs.add(relative(root, p).split('\\').join('/'));
}
if (run.status !== 0 && !diffs.size) fail(`cargo fmt exited ${run.status} without a diff:\n${`${run.stdout || ''}${stderr}`.trim()}`);
if (run.status === 0 && diffs.size) fail(`cargo fmt exited 0 but printed diffs in: ${[...diffs].join(', ')}`);
const outside = [...diffs].filter((f) => !isFrozen(f)).sort();
if (outside.length) fail(`not formatted (run \`cargo fmt --all\`, then restore the frozen files with git):\n${outside.join('\n')}`);
const kept = [...diffs].sort();
console.log(`FMT VERIFIED (rustfmt check clean outside ${FROZEN.length} frozen paths; frozen files keeping their own layout: ${kept.join(', ') || 'none'})`);

#!/usr/bin/env node
// Gate oracle: the delivered artifacts in <dir> are exactly the ones a report lists, byte for byte.
// Usage: node scripts/gates/verify-artifact-hashes.mjs <report.md> <dir> [--require <regex>]...
// The report lists each file in a markdown table row "| `<file name>` | <bytes> | `<SHA256 hex>` |" (extra columns
// after the hash are allowed). Every file in <dir> must be listed, every listed file must exist in <dir>, and its
// size and SHA256 (computed here) must equal the row; each --require regex must match at least one listed name.
// Prints "ARTIFACT HASHES VERIFIED (<n> files)" and exits 0; otherwise prints each mismatch and exits 1.
// Positive control: scripts/gates/fixtures/artifact-hashes-wrong.md.
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { createHash } from 'node:crypto';
import { join } from 'node:path';

const args = process.argv.slice(2);
const required = [];
for (let i = args.indexOf('--require'); i >= 0; i = args.indexOf('--require')) {
  if (!args[i + 1]) { console.error('--require needs a regex'); process.exit(2); }
  required.push(new RegExp(args[i + 1], 'i'));
  args.splice(i, 2);
}
const [report, dir] = args;
if (!report || !dir) { console.error('usage: verify-artifact-hashes.mjs <report.md> <dir> [--require <regex>]...'); process.exit(2); }
if (!existsSync(report)) { console.error(`missing report: ${report}`); process.exit(2); }
if (!existsSync(dir) || !statSync(dir).isDirectory()) { console.error(`missing artifact folder: ${dir}`); process.exit(2); }

const row = /^\|\s*`([^`|]+)`\s*\|\s*([\d\s]+?)\s*\|\s*`([0-9A-Fa-f]{64})`\s*\|/;
const listed = new Map();
for (const line of readFileSync(report, 'utf8').split(/\r?\n/)) {
  const m = line.match(row);
  if (!m) continue;
  const name = m[1].trim();
  if (listed.has(name)) { console.log(`FAIL: ${name} is listed twice`); process.exit(1); }
  listed.set(name, { bytes: Number(m[2].replace(/\s/g, '')), sha: m[3].toUpperCase() });
}
// Dot files (the collector's marker) are bookkeeping, not artifacts.
const files = readdirSync(dir).filter((f) => !f.startsWith('.') && statSync(join(dir, f)).isFile());
const problems = [];
if (!files.length) problems.push(`${dir} holds no files`);
for (const f of files) if (!listed.has(f)) problems.push(`${f} is in ${dir} but not in ${report}`);
for (const re of required) if (![...listed.keys()].some((n) => re.test(n))) problems.push(`no listed artifact matches ${re}`);
for (const [name, want] of listed) {
  const p = join(dir, name);
  if (!existsSync(p)) { problems.push(`${name} is listed but missing from ${dir}`); continue; }
  const size = statSync(p).size;
  const sha = createHash('sha256').update(readFileSync(p)).digest('hex').toUpperCase();
  if (size !== want.bytes) problems.push(`${name}: ${size} bytes on disk, ${want.bytes} in the report`);
  if (sha !== want.sha) problems.push(`${name}: SHA256 ${sha} on disk, ${want.sha} in the report`);
}
if (problems.length) {
  console.log(`FAIL (${problems.length}):`);
  problems.forEach((p) => console.log('  ' + p));
  process.exit(1);
}
console.log(`ARTIFACT HASHES VERIFIED (${listed.size} files)`);

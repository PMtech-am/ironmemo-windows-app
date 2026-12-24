#!/usr/bin/env node
// Gate oracle (root R1): the project lives at an ASCII-only path and has the expected layout.
// Usage: node scripts/gates/verify-layout.mjs [--root <dir>]
// Prints "LAYOUT VERIFIED" and exits 0 only when every required path exists and the root path is ASCII.
import { existsSync, statSync } from 'node:fs';
import { resolve, join } from 'node:path';

const args = process.argv.slice(2);
const ri = args.indexOf('--root');
const root = resolve(ri >= 0 ? args[ri + 1] : process.cwd());

const REQUIRED_FILES = [
  'Cargo.toml',
  'crates/audio-pipeline/Cargo.toml',
  'crates/audio-pipeline/src/lib.rs',
  'crates/audio-pipeline/src/ipc.rs',
  'crates/capture-win/Cargo.toml',
  'src-tauri/Cargo.toml',
  'src-tauri/tauri.conf.json',
  'ui/package.json',
  'ui/src/contract/ipc.ts',
  '.github/workflows/release-windows.yml',
  'docs/01-local-audit.md',
  'docs/02-site-and-api-audit.md',
  'docs/03-product-requirements.md',
  'docs/04-windows-tech-architecture.md',
  'docs/05-design-spec.md',
  'docs/05-prototype.html',
  'docs/06-toolchain.md',
  'docs/06.5-contract-freeze.md',
  'docs/ms-store-submission-pack.md',
  'docs/it-edr-allowlist.md',
  'docs/manual-test-checklist.md',
  'PROTOCOL.md',
  'PACKAGING.md',
  'AUDIO-POLICY.md',
  'KILL-CRITERIA.md',
  'TEST.md',
  'CLAUDE.md',
  'QUESTIONS.md',
  '.gitignore',
];
const REQUIRED_DIRS = ['packaging', 'src-tauri/capabilities', 'scripts/gates'];

const problems = [];
// eslint-disable-next-line no-control-regex
if (!/^[\x00-\x7F]*$/.test(root)) problems.push(`root path is not ASCII: ${root}`);
for (const f of REQUIRED_FILES) {
  const p = join(root, f);
  if (!existsSync(p)) problems.push(`missing file: ${f}`);
  else if (!statSync(p).isFile()) problems.push(`not a file: ${f}`);
  else if (statSync(p).size === 0) problems.push(`empty file: ${f}`);
}
for (const d of REQUIRED_DIRS) {
  const p = join(root, d);
  if (!existsSync(p) || !statSync(p).isDirectory()) problems.push(`missing dir: ${d}`);
}
if (problems.length) {
  console.error(`FAIL: layout problems (${problems.length}):\n` + problems.join('\n'));
  process.exit(1);
}
console.log(`LAYOUT VERIFIED (${REQUIRED_FILES.length} files, ${REQUIRED_DIRS.length} dirs, root ${root})`);

#!/usr/bin/env node
// Gate oracle (leaf-1.2.2:G6 and every coding leaf): frozen contract files are unchanged since the freeze SHA.
// Reads "Freeze SHA: <sha>" from docs/06.5-contract-freeze.md. Prints "FREEZE VERIFIED" on success.
import { readFileSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
const FROZEN = ['crates/audio-pipeline/src/lib.rs', 'crates/audio-pipeline/src/ipc.rs', 'src-tauri/capabilities', 'ui/src/contract'];
const fail = (m) => { console.error('FAIL: ' + m); process.exit(1); };
const git = (...a) => execFileSync('git', a, { encoding: 'utf8' }).trim();
let doc;
try { doc = readFileSync('docs/06.5-contract-freeze.md', 'utf8'); } catch { fail('docs/06.5-contract-freeze.md missing'); }
const m = doc.match(/Freeze SHA:\s*`?([0-9a-f]{7,40})`?/);
if (!m) fail('no "Freeze SHA: <sha>" line in docs/06.5-contract-freeze.md');
const sha = m[1];
try { git('cat-file', '-e', `${sha}^{commit}`); } catch { fail(`freeze SHA ${sha} is not a commit in this repository`); }
try { execFileSync('git', ['merge-base', '--is-ancestor', sha, 'HEAD']); } catch { fail(`freeze SHA ${sha} is not an ancestor of HEAD`); }
const changed = git('diff', '--name-only', sha, '--', ...FROZEN);
const untracked = git('ls-files', '--others', '--exclude-standard', '--', ...FROZEN);
const all = [changed, untracked].filter(Boolean).join('\n');
if (all) fail(`frozen files changed since ${sha}:\n${all}`);
for (const f of FROZEN) { if (!git('ls-tree', '-r', '--name-only', sha, '--', f)) fail(`frozen path not present at ${sha}: ${f}`); }
console.log(`FREEZE VERIFIED (sha ${sha}, ${FROZEN.length} frozen paths unchanged)`);

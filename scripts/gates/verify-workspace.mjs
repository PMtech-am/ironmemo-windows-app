#!/usr/bin/env node
// Gate oracle (leaf-1.2.2:G1): Cargo workspace members and path dependencies are wired as frozen.
// Prints "WORKSPACE VERIFIED" and exits 0 only when every assertion passes.
import { execFileSync } from 'node:child_process';
const fail = (m) => { console.error('FAIL: ' + m); process.exit(1); };
let meta;
try {
  meta = JSON.parse(execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], { encoding: 'utf8', maxBuffer: 64 << 20 }));
} catch (e) { fail('cargo metadata failed: ' + e.message.split('\n')[0]); }
const byName = new Map(meta.packages.map((p) => [p.name, p]));
const members = new Set(meta.workspace_members.map((id) => meta.packages.find((p) => p.id === id)?.name));
for (const n of ['audio-pipeline', 'capture-win', 'ironmemo-recorder']) if (!members.has(n)) fail(`workspace member missing: ${n}`);
const deps = (n) => new Set(byName.get(n).dependencies.filter((d) => d.path).map((d) => d.name));
if (!deps('capture-win').has('audio-pipeline')) fail('capture-win must depend on audio-pipeline (implements its traits)');
for (const d of ['audio-pipeline', 'capture-win']) if (!deps('ironmemo-recorder').has(d)) fail(`ironmemo-recorder must depend on ${d}`);
if (deps('audio-pipeline').size) fail('audio-pipeline must not depend on other workspace crates: ' + [...deps('audio-pipeline')].join(','));
console.log(`WORKSPACE VERIFIED (${members.size} members: ${[...members].sort().join(', ')})`);

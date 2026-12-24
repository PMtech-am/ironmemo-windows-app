#!/usr/bin/env node
// Positive control for check-ipc-sync.mjs: copies the contract files into a scratch root, injects eight known
// mismatches and requires the checker to FAIL and name every one of them.
// Usage: node scripts/gates/control-ipc-sync.mjs <scratch-dir>   (scratch dir is created/overwritten)
import { mkdirSync, readFileSync, writeFileSync, readdirSync, rmSync, existsSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { spawnSync } from 'node:child_process';

const scratch = process.argv[2];
if (!scratch) { console.error('usage: control-ipc-sync.mjs <scratch-dir>'); process.exit(2); }
if (existsSync(scratch)) rmSync(scratch, { recursive: true, force: true });
const files = ['crates/audio-pipeline/src/ipc.rs', 'ui/src/contract/ipc.ts', 'src-tauri/build.rs', 'src-tauri/tauri.conf.json'];
for (const f of readdirSync('src-tauri/capabilities')) files.push(`src-tauri/capabilities/${f}`);
for (const f of files) {
  mkdirSync(dirname(join(scratch, f)), { recursive: true });
  writeFileSync(join(scratch, f), readFileSync(f));
}
const edit = (f, from, to) => {
  const p = join(scratch, f);
  const s = readFileSync(p, 'utf8');
  if (!s.includes(from)) { console.error(`control setup failed: "${from}" not in ${f}`); process.exit(2); }
  writeFileSync(p, s.replace(from, to));
};
edit('ui/src/contract/ipc.ts', '  title: string | null;\n  sourceLabel: string | null;', '  sourceLabel: string | null;');
edit('ui/src/contract/ipc.ts', '  rootPid: number;\n  rootStartedAtMs: number | null;\n  exeName: string;\n  label: string;\n  knownApp', '  rootPid: number;\n  rootStartedAtMs: number;\n  exeName: string;\n  label: string;\n  knownApp');
edit('ui/src/contract/ipc.ts', "  | 'whatsapp'", "  | 'whatsApp'");
edit('ui/src/contract/ipc.ts', "{ type: 'tray'; data: TrayState }", "{ type: 'tray'; data: string }");
edit('ui/src/contract/ipc.ts', 'deviceId: string | null }; result: SelfTestResult', 'device: string | null }; result: SelfTestResult');
edit('src-tauri/build.rs', '    "quit_app",\n', '');
edit('src-tauri/capabilities/indicator.json', '"core:event:allow-listen",', '"core:default",\n    "core:event:allow-listen",');
edit('src-tauri/capabilities/default.json', '"windows": [', '"remote": { "urls": ["https://example.invalid"] },\n  "windows": [');

const r = spawnSync(process.execPath, ['scripts/gates/check-ipc-sync.mjs', '--root', scratch], { encoding: 'utf8' });
const out = `${r.stdout}\n${r.stderr}`;
const expected = [
  'RecorderStatus fields',
  'AppSource.rootStartedAtMs: Option-ness differs',
  'KnownApp variants',
  'AppEvent.Tray: ipc.ts must have exactly data: TrayState',
  'arguments of run_self_test',
  'COMMANDS (ipc.rs vs build.rs)',
  'permission "core:default" is not in the allowlist',
  '"remote" origins are forbidden',
];
const missing = expected.filter((e) => !out.includes(e));
if (r.status === 0 || missing.length) {
  console.error(`CONTROL FAILED: exit=${r.status}; not reported: ${missing.join(' | ') || '-'}\n${out}`);
  process.exit(1);
}
console.log(`IPC CONTROL OK (checker exit ${r.status}, all ${expected.length} injected mismatches reported)`);

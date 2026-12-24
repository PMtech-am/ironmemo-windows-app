#!/usr/bin/env node
// Gate oracle: built installers exist and are plausible. Prints real file sizes (measured, not copied).
// Usage: node scripts/gates/verify-artifacts.mjs [--msix <path-to.msix>] [--root <repo>]
import { readdirSync, statSync, existsSync } from 'node:fs';
import { join } from 'node:path';

const argv = process.argv.slice(2);
const rootAt = argv.indexOf('--root');
const root = rootAt >= 0 ? argv[rootAt + 1] : process.cwd();
const msixAt = argv.indexOf('--msix');
const msix = msixAt >= 0 ? argv[msixAt + 1] : null;
const problems = [];
const found = [];
function pick(dir, re, label, minBytes) {
  const d = join(root, dir);
  if (!existsSync(d)) { problems.push(`${label}: ${dir} does not exist`); return; }
  const files = readdirSync(d).filter((f) => re.test(f)).map((f) => ({ f, st: statSync(join(d, f)) })).sort((a, b) => b.st.mtimeMs - a.st.mtimeMs);
  if (!files.length) { problems.push(`${label}: no file matching ${re} in ${dir}`); return; }
  const { f, st } = files[0];
  if (st.size < minBytes) problems.push(`${label}: ${f} is only ${st.size} bytes`);
  found.push(`${label} ${f} ${st.size} bytes`);
}
pick('target/release/bundle/nsis', /-setup\.exe$/i, 'NSIS', 1_000_000);
pick('target/release/bundle/msi', /\.msi$/i, 'MSI', 1_000_000);
const exe = join(root, 'target/release/ironmemo-recorder.exe');
if (existsSync(exe)) found.push(`EXE ironmemo-recorder.exe ${statSync(exe).size} bytes`); else problems.push('release exe missing: target/release/ironmemo-recorder.exe');
if (msix) {
  if (!existsSync(msix)) problems.push(`MSIX: ${msix} missing`);
  else { const s = statSync(msix).size; if (s < 1_000_000) problems.push(`MSIX: only ${s} bytes`); found.push(`MSIX ${msix} ${s} bytes`); }
}
if (problems.length) { console.error('FAIL:\n - ' + problems.join('\n - ')); process.exit(1); }
console.log(`ARTIFACTS VERIFIED (${found.join('; ')})`);

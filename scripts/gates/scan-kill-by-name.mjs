#!/usr/bin/env node
// Gate oracle (K11): test and packaging code never stops processes by image name.
// Usage: node scripts/gates/scan-kill-by-name.mjs <path>...   (skips node_modules, target, dist, .git)
// Flags taskkill, pkill/killall, Stop-Process -Name/-ProcessName, Get-Process -Name piped into Stop-Process or
// .Kill(), and WMIC process ... delete/terminate. Comments that only mention a pattern still count: rephrase them.
// Prints "NO KILL BY NAME (<n> files)" and exits 0 when nothing matches; otherwise lists file:line and exits 1.
// The fixture scripts/gates/fixtures/kill-by-name-sample.ps1 is the positive control (it must fail).
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const roots = process.argv.slice(2);
if (!roots.length) { console.error('usage: scan-kill-by-name.mjs <path>...'); process.exit(2); }
const EXT = new Set(['.rs', '.ps1', '.psm1', '.py', '.mjs', '.js', '.ts', '.cmd', '.bat', '.sh', '.cs', '.yml', '.yaml']);
const SKIP = new Set(['node_modules', 'target', 'dist', '.git']);
const PATTERNS = [
  /\btaskkill(\.exe)?\b/i,
  /\b(pkill|killall)\b/i,
  /Stop-Process\b[^\n]*-(Process)?Name\b/i,
  /Get-Process\b[^\n]*-(Process)?Name\b[^\n]*\|\s*(Stop-Process|ForEach-Object\s*\{[^}]*\.Kill\(\))/i,
  /\bwmic\b[^\n]*\bprocess\b[^\n]*\b(delete|terminate)\b/i,
];

const files = [];
function walk(p) {
  if (!existsSync(p)) { console.error(`missing path: ${p}`); process.exit(2); }
  const st = statSync(p);
  if (st.isDirectory()) {
    for (const name of readdirSync(p)) if (!SKIP.has(name)) walk(join(p, name));
  } else if (EXT.has(extname(p).toLowerCase())) {
    files.push(p);
  }
}
roots.forEach(walk);

const hits = [];
for (const f of files) {
  const lines = readFileSync(f, 'utf8').split(/\r?\n/);
  lines.forEach((line, i) => {
    if (PATTERNS.some((re) => re.test(line))) hits.push(`${f}:${i + 1}: ${line.trim().slice(0, 160)}`);
  });
}
if (hits.length) {
  console.log(`KILL BY NAME FOUND (${hits.length}):`);
  hits.forEach((h) => console.log('  ' + h));
  process.exit(1);
}
console.log(`NO KILL BY NAME (${files.length} files)`);

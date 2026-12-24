#!/usr/bin/env node
// Gate oracle: no placeholders / unfinished code in product sources.
// Usage: node scripts/gates/scan-placeholders.mjs <path>...   (skips node_modules, target, dist, fixtures, gen)
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const roots = process.argv.slice(2);
if (!roots.length) { console.error('usage: scan-placeholders.mjs <path>...'); process.exit(2); }
const EXT = new Set(['.rs', '.ts', '.tsx', '.js', '.mjs', '.css', '.html', '.json', '.toml', '.ps1', '.py', '.xml', '.nsi', '.wxs', '.yml', '.yaml']);
const SKIP = new Set(['node_modules', 'target', 'dist', 'fixtures', 'gen', '.git']);
const PATTERNS = [
  /\btodo!\s*\(/,
  /\bunimplemented!\s*\(/,
  /\bTODO\b/,
  /\bFIXME\b/,
  /\bXXX\b/,
  /not (yet )?implemented/i,
  /\bPLACEHOLDER\b/,
  /lorem ipsum/i,
  /\bstub(bed)? (out|for now)\b/i,
];
const hits = [];
let files = 0;
function walk(p) {
  if (!existsSync(p)) { hits.push(`${p}: path missing`); return; }
  const st = statSync(p);
  if (st.isDirectory()) { for (const e of readdirSync(p)) if (!SKIP.has(e)) walk(join(p, e)); return; }
  if (!EXT.has(extname(p))) return;
  files++;
  readFileSync(p, 'utf8').split(/\r?\n/).forEach((line, i) => {
    for (const re of PATTERNS) if (re.test(line)) { hits.push(`${p}:${i + 1}: ${line.trim().slice(0, 120)}`); break; }
  });
}
roots.forEach(walk);
if (!files && !hits.length) hits.push('no source files found');
if (hits.length) { console.error(`FAIL (${hits.length}):\n` + hits.join('\n')); process.exit(1); }
console.log(`NO PLACEHOLDERS (${files} files)`);

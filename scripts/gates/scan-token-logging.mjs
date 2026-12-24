#!/usr/bin/env node
// Gate oracle (heuristic): no logging/printing statement mentions tokens, OAuth codes, auth headers or presigned URLs.
// Usage: node scripts/gates/scan-token-logging.mjs <path>...
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const roots = process.argv.slice(2);
if (!roots.length) { console.error('usage: scan-token-logging.mjs <path>...'); process.exit(2); }
const SKIP = new Set(['node_modules', 'target', 'dist', 'gen', '.git', 'fixtures']);
const LOG_RS = /\b(?:tracing::|log::)?(?:trace|debug|info|warn|error|println|eprintln|print|eprint|dbg)!\s*\(/g;
const LOG_TS = /\bconsole\.(?:log|info|warn|error|debug|trace)\s*\(/g;
const SECRET = /access_token|refresh_token|id_token|code_verifier|authorization|bearer|presigned_url|client_secret|password|\bcode\s*=|\btoken\b/i;
const hits = [];
let files = 0;
let statements = 0;
function scan(p, code, re) {
  for (const m of code.matchAll(re)) {
    statements++;
    let depth = 0;
    const open = m.index + m[0].length - 1;
    let end = open;
    for (; end < code.length && end < open + 600; end++) {
      if (code[end] === '(') depth++;
      else if (code[end] === ')') { depth--; if (!depth) break; }
    }
    const stmt = code.slice(m.index, end + 1);
    if (SECRET.test(stmt)) hits.push(`${p}:${code.slice(0, m.index).split('\n').length}: ${stmt.replace(/\s+/g, ' ').slice(0, 160)}`);
  }
}
function walk(p) {
  if (!existsSync(p)) { hits.push(`${p}: path missing`); return; }
  if (statSync(p).isDirectory()) { for (const e of readdirSync(p)) if (!SKIP.has(e)) walk(join(p, e)); return; }
  const ext = extname(p);
  if (ext === '.rs') { files++; scan(p, readFileSync(p, 'utf8'), LOG_RS); }
  else if (['.ts', '.tsx', '.js'].includes(ext)) { files++; scan(p, readFileSync(p, 'utf8'), LOG_TS); }
}
roots.forEach(walk);
if (hits.length) { console.error(`FAIL (${hits.length}):\n` + hits.join('\n')); process.exit(1); }
console.log(`NO TOKEN LOGGING (${files} files, ${statements} log statements checked)`);

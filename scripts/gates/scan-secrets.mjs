#!/usr/bin/env node
// Gate oracle: no credentials, auth headers, cookies, OAuth codes or JWT-like
// tokens leaked into the given files/directories.
// Usage: node scripts/gates/scan-secrets.mjs <path> [<path> ...]
// Prints "NO SECRETS FOUND" and exits 0 only when nothing matches.
// Positive control: node scripts/gates/scan-secrets.mjs scripts/gates/fixtures/leak-sample.txt must FAIL.
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join, extname } from 'node:path';

const PATTERNS = [
  { name: 'jwt', re: /eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}/ },
  { name: 'bearer-value', re: /Bearer\s+[A-Za-z0-9._~+\/-]{16,}/ },
  { name: 'set-cookie-value', re: /Set-Cookie:\s*[A-Za-z0-9_.-]+=[^;\s]{8,}/i },
  { name: 'cookie-header-value', re: /^\s*Cookie:\s*[A-Za-z0-9_.-]+=[^;\s]{8,}/im },
  { name: 'oauth-code-value', re: /[?&]code=[A-Za-z0-9._~-]{12,}/ },
  { name: 'stripe-live', re: /\b(sk|rk)_live_[A-Za-z0-9]{10,}/ },
  { name: 'aws-key', re: /\bAKIA[0-9A-Z]{16}\b/ },
  { name: 'private-key-block', re: /-----BEGIN (RSA |EC |OPENSSH |ENCRYPTED )?PRIVATE KEY-----/ },
  { name: 'google-api-key', re: /\bAIza[0-9A-Za-z_-]{35}\b/ },
  { name: 'github-token', re: /\bgh[pousr]_[A-Za-z0-9]{30,}\b/ },
  { name: 'supabase-service-role', re: /service_role["']?\s*[:=]\s*["']eyJ/ },
];
const SKIP_DIRS = new Set(['node_modules', 'target', '.git', 'dist', 'fixtures', '.unlazy']);
const TEXT_EXT = new Set(['.md', '.txt', '.json', '.ts', '.tsx', '.js', '.mjs', '.cjs', '.py', '.rs', '.toml', '.yml', '.yaml', '.html', '.css', '.ps1', '.psm1', '.bat', '.cmd', '.nsi', '.nsh', '.wxs', '.xml', '.log', '.conf', '.ini', '.env', '']);

const roots = process.argv.slice(2);
if (!roots.length) { console.error('usage: scan-secrets.mjs <path>...'); process.exit(2); }
const hits = [];
let scanned = 0;
function scan(p) {
  let st;
  try { st = statSync(p); } catch { console.error(`FAIL: missing path ${p}`); process.exitCode = 1; return; }
  if (st.isDirectory()) {
    for (const e of readdirSync(p)) { if (!SKIP_DIRS.has(e)) scan(join(p, e)); }
    return;
  }
  if (!TEXT_EXT.has(extname(p).toLowerCase()) || st.size > 5_000_000) return;
  scanned++;
  const text = readFileSync(p, 'utf8');
  for (const { name, re } of PATTERNS) {
    const m = text.match(re);
    if (m) hits.push(`${p}: ${name} (match length ${m[0].length})`);
  }
}
roots.forEach(scan);
if (process.exitCode === 1) process.exit(1);
if (hits.length) { console.error('FAIL: possible secrets:\n' + hits.join('\n')); process.exit(1); }
console.log(`NO SECRETS FOUND (${scanned} files scanned)`);

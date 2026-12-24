#!/usr/bin/env node
// Gate oracle: zero analytics, trackers, crash reporters or remote scripts/fonts in the app sources.
// Usage: node scripts/gates/scan-trackers.mjs <path>...
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const roots = process.argv.slice(2);
if (!roots.length) { console.error('usage: scan-trackers.mjs <path>...'); process.exit(2); }
const SKIP = new Set(['node_modules', 'target', 'dist', 'gen', '.git']);
const EXT = new Set(['.rs', '.ts', '.tsx', '.js', '.mjs', '.html', '.json', '.css', '.toml']);
const BAD = [
  /google-analytics|googletagmanager|gtag\s*\(/i,
  /mc\.yandex|metrika|webvisor/i,
  /segment\.(io|com)|mixpanel|amplitude|hotjar|posthog|fullstory|logrocket/i,
  /sentry\.io|sentry-cdn|bugsnag|datadoghq|newrelic/i,
  /connect\.facebook\.net|fbq\s*\(|clarity\.ms|doubleclick|adservice/i,
  /<script[^>]+src=["']https?:/i,
  /fonts\.googleapis|cdn\.jsdelivr|unpkg\.com|cdnjs/i,
];
const hits = [];
let files = 0;
function walk(p) {
  if (!existsSync(p)) { hits.push(`${p}: path missing`); return; }
  if (statSync(p).isDirectory()) { for (const e of readdirSync(p)) if (!SKIP.has(e)) walk(join(p, e)); return; }
  if (!EXT.has(extname(p))) return;
  files++;
  readFileSync(p, 'utf8').split(/\r?\n/).forEach((l, i) => {
    for (const re of BAD) if (re.test(l)) { hits.push(`${p}:${i + 1}: ${l.trim().slice(0, 120)}`); break; }
  });
}
roots.forEach(walk);
if (hits.length) { console.error(`FAIL (${hits.length}):\n` + hits.join('\n')); process.exit(1); }
console.log(`NO TRACKERS (${files} files)`);

#!/usr/bin/env node
// Gate oracle: a document exists, is non-trivial, contains every required token
// and none of the forbidden placeholder tokens.
// Usage: node scripts/gates/verify-doc.mjs <file> [--min-bytes N] [--forbid tok,...] tok1 tok2 ...
// Prints "DOC VERIFIED: <file>" and exits 0 only when every assertion passes.
import { readFileSync, statSync } from 'node:fs';

const args = process.argv.slice(2);
if (args.length < 1) {
  console.error('usage: verify-doc.mjs <file> [--min-bytes N] [--forbid a,b] tokens...');
  process.exit(2);
}
const file = args.shift();
let minBytes = 2000;
let forbid = ['TODO:', 'TBD', 'lorem ipsum', '<<<', 'PLACEHOLDER'];
const tokens = [];
while (args.length) {
  const a = args.shift();
  if (a === '--min-bytes') minBytes = Number(args.shift());
  else if (a === '--forbid') forbid = args.shift().split(',').filter(Boolean);
  else tokens.push(a);
}

let text;
try {
  const st = statSync(file);
  if (st.size < minBytes) {
    console.error(`FAIL: ${file} is ${st.size} bytes, expected >= ${minBytes}`);
    process.exit(1);
  }
  text = readFileSync(file, 'utf8');
} catch (e) {
  console.error(`FAIL: cannot read ${file}: ${e.message}`);
  process.exit(1);
}

const missing = tokens.filter((t) => !text.includes(t));
const present = forbid.filter((t) => text.toLowerCase().includes(t.toLowerCase()));
if (missing.length) console.error(`FAIL: missing tokens: ${missing.join(' | ')}`);
if (present.length) console.error(`FAIL: forbidden tokens present: ${present.join(' | ')}`);
if (missing.length || present.length) process.exit(1);
console.log(`DOC VERIFIED: ${file} (${text.length} chars, ${tokens.length} tokens)`);

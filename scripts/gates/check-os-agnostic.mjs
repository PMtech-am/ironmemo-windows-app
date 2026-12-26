#!/usr/bin/env node
// Gate oracle (leaf-1.2.2:G2 and coding leaves): an OS-agnostic crate has no Windows/WASAPI/OS-audio crates or types.
// Usage: node scripts/gates/check-os-agnostic.mjs <crate-dir>
// Positive controls (must FAIL): scripts/gates/fixtures/os-agnostic-leak (the windows crate) and
// scripts/gates/fixtures/os-agnostic-std-ungated (std::os::windows without a cfg(windows) gate in the file).
// Negative control (must PASS): scripts/gates/fixtures/os-agnostic-std-gated (std::os::windows behind cfg(windows)).
// std::os::windows is part of the standard library, not an OS crate: it is allowed in a file that gates it with
// cfg(windows) or cfg(target_os = "windows") (2026-12-26, the upload copy's share mode).
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const dir = process.argv[2];
if (!dir) { console.error('usage: check-os-agnostic.mjs <crate-dir>'); process.exit(2); }
const problems = [];
const cargo = join(dir, 'Cargo.toml');
if (!existsSync(cargo)) { console.error(`FAIL: missing ${cargo}`); process.exit(1); }

const FORBIDDEN_CRATES = ['windows', 'windows-sys', 'windows-core', 'winapi', 'wasapi', 'cpal', 'coreaudio-rs', 'coreaudio-sys', 'objc2-core-audio', 'alsa', 'libpulse-binding'];
const toml = readFileSync(cargo, 'utf8');
const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&').replace(/-/g, '[-_]');
for (const c of FORBIDDEN_CRATES) {
  const name = esc(c);
  const inline = new RegExp(String.raw`^\s*` + name + String.raw`\s*=`, 'm');
  const table = new RegExp(String.raw`^\s*\[(target\.[^\]]*\.)?(dev-|build-)?dependencies\.` + name + String.raw`\]`, 'm');
  if (inline.test(toml) || table.test(toml)) problems.push(`Cargo.toml depends on OS audio/system crate: ${c}`);
}

const CODE_PATTERNS = [/(?<!\bos::)\bwindows(_sys|_core)?::/, /\bwinapi::/, /\bwasapi::/, /\bcpal::/, /\bHRESULT\b/, /\bIAudio[A-Z]\w*/, /\bIMMDevice\w*/, /\bCoInitialize\w*/, /\bAudioObjectID\b/];
const strip = (s) => s.replace(/\/\*[\s\S]*?\*\//g, '').replace(/\/\/[^\n]*/g, '');
let files = 0;
(function walk(d) {
  for (const e of readdirSync(d)) {
    if (e === 'target' || e === 'node_modules') continue;
    const p = join(d, e);
    if (statSync(p).isDirectory()) walk(p);
    else if (extname(p) === '.rs') {
      files++;
      const code = strip(readFileSync(p, 'utf8'));
      for (const re of CODE_PATTERNS) {
        const m = code.match(re);
        if (m) problems.push(`${p}: forbidden OS API token "${m[0]}"`);
      }
      if (/\bstd::os::windows\b/.test(code) && !/cfg\(\s*(windows|target_os\s*=\s*"windows")\s*\)/.test(code)) {
        problems.push(`${p}: std::os::windows without a cfg(windows) gate in the file`);
      }
    }
  }
})(dir);
if (!files) problems.push('no .rs files found');
if (problems.length) { console.error('FAIL:\n' + problems.join('\n')); process.exit(1); }
console.log(`OS-AGNOSTIC VERIFIED (${files} .rs files, Cargo.toml clean)`);

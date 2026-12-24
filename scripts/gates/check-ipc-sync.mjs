#!/usr/bin/env node
// Gate oracle (leaf-1.2.2:G3 and later leaves): the IPC contract agrees across
//   crates/audio-pipeline/src/ipc.rs   (source of truth: DTOs, COMMANDS, COMMAND_ARGS, EVENTS, IPC_VERSION)
//   ui/src/contract/ipc.ts             (TypeScript mirror + CommandMap with argument names)
//   src-tauri/build.rs                 (permission manifest command list)
//   src-tauri/capabilities/*.json      (per-window permissions; no remote origins, no broad permissions)
//   src-tauri/tauri.conf.json          (CSP present, withGlobalTauri off, no remote IPC, deep-link scheme)
// Usage: node scripts/gates/check-ipc-sync.mjs [--root <dir>] [--handlers]
//   --handlers  also require one #[tauri::command] fn per command under src-tauri/src with matching argument
//               names, and every command registered in tauri::generate_handler!.
// Prints "IPC CONTRACT VERIFIED (...)" and exits 0 only when everything agrees.
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { join, extname } from 'node:path';

const argv = process.argv.slice(2);
const rootAt = argv.indexOf('--root');
const ROOT = rootAt >= 0 ? argv[rootAt + 1] : process.cwd();
const HANDLERS = argv.includes('--handlers');
const problems = [];
const fail = (m) => problems.push(m);
const P = (rel) => join(ROOT, rel);
const read = (rel) => {
  const p = P(rel);
  if (!existsSync(p)) { fail(`missing ${rel}`); return ''; }
  return readFileSync(p, 'utf8').replace(/\r\n/g, '\n');
};
const stripComments = (s) => s.replace(/\/\*[\s\S]*?\*\//g, '').replace(/(^|[^:"'])\/\/[^\n]*/g, '$1');
const camel = (s) => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
const lowerFirst = (s) => s.charAt(0).toLowerCase() + s.slice(1);
const kebab = (s) => s.replace(/_/g, '-');
const dq = (s) => [...s.matchAll(/"([^"\\]*)"/g)].map((m) => m[1]);
const sq = (s) => [...s.matchAll(/'([^'\\]*)'/g)].map((m) => m[1]);

function setEq(a, b, what) {
  const A = new Set(a), B = new Set(b);
  if (a.length !== A.size) fail(`${what}: duplicate entries in first list`);
  if (b.length !== B.size) fail(`${what}: duplicate entries in second list`);
  const onlyA = [...A].filter((x) => !B.has(x));
  const onlyB = [...B].filter((x) => !A.has(x));
  if (onlyA.length || onlyB.length) fail(`${what}: only in first [${onlyA.join(', ')}], only in second [${onlyB.join(', ')}]`);
}

// ------------------------------------------------------------------------------------------------ Rust
const rsRaw = read('crates/audio-pipeline/src/ipc.rs');
const rs = stripComments(rsRaw);
const rsStrConsts = Object.fromEntries([...rs.matchAll(/pub const (\w+): &str = "([^"]*)";/g)].map((m) => [m[1], m[2]]));
function rsArray(name) {
  const m = rs.match(new RegExp(`pub const ${name}: &\\[&str\\] = &\\[([\\s\\S]*?)\\];`));
  if (!m) { fail(`ipc.rs: const ${name} not found`); return []; }
  return m[1].split(',').map((x) => x.trim()).filter(Boolean).map((x) => {
    const q = x.match(/^"([^"]*)"$/);
    if (q) return q[1];
    if (x in rsStrConsts) return rsStrConsts[x];
    fail(`ipc.rs: ${name} item ${x} is neither a string nor a known &str const`);
    return x;
  });
}
const rsCommands = rsArray('COMMANDS');
const rsEvents = rsArray('EVENTS');
const rsVersion = (rs.match(/pub const IPC_VERSION: u32 = (\d+);/) || [])[1];
const rsArgsBlock = (rs.match(/pub const COMMAND_ARGS: &\[\(&str, &\[&str\]\)\] = &\[([\s\S]*?)\n\];/) || [])[1];
if (!rsArgsBlock) fail('ipc.rs: COMMAND_ARGS not found');
const rsArgs = new Map([...(rsArgsBlock || '').matchAll(/\(\s*"(\w+)"\s*,\s*&\[([^\]]*)\]\s*\)/g)].map((m) => [m[1], dq(m[2])]));

function attrsOf(block) {
  const a = block || '';
  return {
    serde: /#\[derive\([^\]]*\b(Serialize|Deserialize)\b/.test(a),
    camel: /rename_all\s*=\s*"camelCase"/.test(a),
    camelFields: /rename_all_fields\s*=\s*"camelCase"/.test(a),
    tag: (a.match(/tag\s*=\s*"(\w+)"/) || [])[1] || null,
    content: (a.match(/content\s*=\s*"(\w+)"/) || [])[1] || null,
  };
}
const rsStructs = new Map();
for (const m of rs.matchAll(/((?:[ \t]*#\[[^\n]*\]\n)*)pub struct (\w+) \{\n([\s\S]*?)\n\}/g)) {
  const at = attrsOf(m[1]);
  if (!at.serde) continue;
  const fields = [...m[3].matchAll(/^\s*pub (\w+): (.+),\s*$/gm)].map((f) => ({ name: f[1], type: f[2].trim() }));
  rsStructs.set(m[2], { ...at, fields });
}
const rsEnums = new Map();
for (const m of rs.matchAll(/((?:[ \t]*#\[[^\n]*\]\n)*)pub enum (\w+) \{\n([\s\S]*?)\n\}/g)) {
  const at = attrsOf(m[1]);
  if (!at.serde) continue;
  const variants = [];
  let cur = null;
  for (const line of m[3].split('\n')) {
    if (!line.trim() || line.trim().startsWith('#[')) continue;
    let v;
    if (cur) {
      if (/^\s{4}\},?\s*$/.test(line)) { variants.push(cur); cur = null; continue; }
      const f = line.match(/^\s+(\w+): (.+),\s*$/);
      if (f) cur.fields.push({ name: f[1], type: f[2].trim() });
      else fail(`ipc.rs: enum ${m[2]}: cannot parse struct-variant line "${line.trim()}"`);
    } else if ((v = line.match(/^\s{4}(\w+) \{\s*$/))) {
      cur = { name: v[1], kind: 'struct', fields: [] };
    } else if ((v = line.match(/^\s{4}(\w+)\((\w+)\),\s*$/))) {
      variants.push({ name: v[1], kind: 'tuple', payload: v[2] });
    } else if ((v = line.match(/^\s{4}(\w+),\s*$/))) {
      variants.push({ name: v[1], kind: 'unit' });
    } else {
      fail(`ipc.rs: enum ${m[2]}: cannot parse variant line "${line.trim()}"`);
    }
  }
  rsEnums.set(m[2], { ...at, variants });
}

// ------------------------------------------------------------------------------------------------ TypeScript
const tsRaw = read('ui/src/contract/ipc.ts');
const ts = stripComments(tsRaw);
const tsArray = (name) => {
  const m = ts.match(new RegExp(`export const ${name} = \\[([\\s\\S]*?)\\] as const;`));
  if (!m) { fail(`ipc.ts: const ${name} not found`); return []; }
  return sq(m[1]);
};
const tsCommands = tsArray('COMMANDS');
const tsEvents = tsArray('EVENTS');
const tsVersion = (ts.match(/export const IPC_VERSION = (\d+);/) || [])[1];
const tsEventApp = (ts.match(/export const EVENT_APP = '([^']*)';/) || [])[1];

function splitTop(s, sep) {
  const out = [];
  let depth = 0, cur = '';
  for (const ch of s) {
    if ('{[(<'.includes(ch)) depth++;
    if ('}])>'.includes(ch)) depth--;
    if (ch === sep && depth === 0) { out.push(cur); cur = ''; } else cur += ch;
  }
  out.push(cur);
  return out.map((x) => x.trim()).filter(Boolean);
}
const tsInterfaces = new Map();
for (const m of ts.matchAll(/export interface (\w+) \{\n([\s\S]*?)\n\}/g)) {
  const fields = [...m[2].matchAll(/^\s+(\w+)(\?)?: (.+);\s*$/gm)].map((f) => ({ name: f[1], optional: !!f[2], type: f[3].trim() }));
  tsInterfaces.set(m[1], fields);
}
const tsTypes = new Map();
for (const m of ts.matchAll(/export type (\w+) =/g)) {
  let i = m.index + m[0].length, depth = 0, body = '';
  for (; i < ts.length; i++) {
    const ch = ts[i];
    if ('{[(<'.includes(ch)) depth++;
    if ('}])>'.includes(ch)) depth--;
    if (ch === ';' && depth === 0) break;
    body += ch;
  }
  tsTypes.set(m[1], body.trim());
}
function tsObjMembers(obj) {
  const inner = obj.trim().replace(/^\{/, '').replace(/\}$/, '');
  return splitTop(inner.replace(/\n/g, ';'), ';').map((x) => x.match(/^(\w+)(\?)?:\s*(.+)$/)).filter(Boolean)
    .map((x) => ({ name: x[1], optional: !!x[2], type: x[3].trim() }));
}

// ------------------------------------------------------------------------------------------------ type mapping
function mapRust(t) {
  t = t.trim();
  let m;
  if ((m = t.match(/^Option<(.+)>$/))) return { ...mapRust(m[1]), nullable: true };
  if ((m = t.match(/^Vec<(.+)>$/))) return { base: `${mapRust(m[1]).base}[]`, nullable: false };
  if (t === 'String') return { base: 'string', nullable: false };
  if (t === 'bool') return { base: 'boolean', nullable: false };
  if (/^([ui](8|16|32|64|128|size)|f32|f64)$/.test(t)) return { base: 'number', nullable: false };
  return { base: t, nullable: false };
}
function mapTs(t, optional) {
  let s = t.replace(/\s+/g, '');
  let nullable = optional;
  if (s.endsWith('|null')) { nullable = true; s = s.slice(0, -5); }
  if (s.startsWith('null|')) { nullable = true; s = s.slice(5); }
  return { base: s, nullable };
}
function compareFields(owner, rFields, tFields, opts = {}) {
  const tByName = new Map(tFields.map((f) => [f.name, f]));
  setEq(rFields.map((f) => camel(f.name)), tFields.map((f) => f.name), `${owner} fields (ipc.rs vs ipc.ts)`);
  for (const rf of rFields) {
    const tf = tByName.get(camel(rf.name));
    if (!tf) continue;
    if (tf.optional && !opts.allowOptional) fail(`${owner}.${tf.name}: "?:" is only allowed in SettingsPatch (use "| null")`);
    const r = mapRust(rf.type), t = mapTs(tf.type, tf.optional);
    if (r.base !== t.base) fail(`${owner}.${tf.name}: type ${rf.type} maps to ${r.base}, ipc.ts has ${tf.type}`);
    if (r.nullable !== t.nullable) fail(`${owner}.${tf.name}: Option-ness differs (Rust ${rf.type}, TS ${tf.optional ? '?: ' : ''}${tf.type})`);
  }
}

// ------------------------------------------------------------------------------------------------ compare DTOs
if (rsVersion !== tsVersion) fail(`IPC_VERSION differs: ipc.rs ${rsVersion}, ipc.ts ${tsVersion}`);
if (rsStrConsts.EVENT_APP !== tsEventApp) fail(`EVENT_APP differs: ipc.rs ${rsStrConsts.EVENT_APP}, ipc.ts ${tsEventApp}`);
setEq(rsEvents, tsEvents, 'EVENTS');

for (const [name, s] of rsStructs) {
  if (!s.camel) fail(`ipc.rs: struct ${name} lacks #[serde(rename_all = "camelCase")]`);
  const t = tsInterfaces.get(name);
  if (!t) { fail(`ipc.ts: interface ${name} missing`); continue; }
  compareFields(name, s.fields, t, { allowOptional: name === 'SettingsPatch' });
}
const HELPER_TYPES = new Set(['CommandName', 'NoArgs', 'CommandArgs', 'CommandResult']);
for (const [name, e] of rsEnums) {
  if (!e.camel) fail(`ipc.rs: enum ${name} lacks rename_all = "camelCase"`);
  const body = tsTypes.get(name);
  if (body === undefined) { fail(`ipc.ts: type ${name} missing`); continue; }
  if (!e.tag) {
    if (e.variants.some((v) => v.kind !== 'unit')) { fail(`ipc.rs: enum ${name} has data variants but no serde tag`); continue; }
    setEq(e.variants.map((v) => lowerFirst(v.name)), sq(body), `${name} variants (ipc.rs vs ipc.ts)`);
    continue;
  }
  if (e.variants.some((v) => v.kind === 'struct') && !e.camelFields) fail(`ipc.rs: enum ${name} has struct variants but no rename_all_fields = "camelCase"`);
  const parts = splitTop(body, '|').map((p) => tsObjMembers(p));
  const tagOf = (members) => { const t = members.find((x) => x.name === e.tag); return t ? (sq(t.type)[0] || null) : null; };
  const tsByTag = new Map(parts.map((members) => [tagOf(members), members]));
  setEq(e.variants.map((v) => lowerFirst(v.name)), [...tsByTag.keys()].filter(Boolean), `${name} tags (ipc.rs vs ipc.ts)`);
  for (const v of e.variants) {
    const members = tsByTag.get(lowerFirst(v.name));
    if (!members) continue;
    const rest = members.filter((x) => x.name !== e.tag);
    if (e.content) {
      const data = rest.find((x) => x.name === e.content);
      if (v.kind === 'unit' && rest.length) fail(`${name}.${v.name}: unit variant must not carry members in ipc.ts`);
      if (v.kind === 'tuple' && (!data || data.type !== v.payload || rest.length !== 1)) fail(`${name}.${v.name}: ipc.ts must have exactly ${e.content}: ${v.payload}`);
      if (v.kind === 'struct') fail(`${name}.${v.name}: struct variants are not supported with adjacent tagging`);
    } else {
      if (v.kind === 'tuple') fail(`${name}.${v.name}: tuple variants are not supported with internal tagging`);
      compareFields(`${name}.${v.name}`, v.kind === 'struct' ? v.fields : [], rest);
    }
  }
}
for (const [name, fields] of tsInterfaces) {
  if (name === 'CommandMap') continue;
  if (!rsStructs.has(name)) fail(`ipc.ts: interface ${name} has no counterpart struct in ipc.rs`);
  void fields;
}
for (const [name, body] of tsTypes) {
  if (HELPER_TYPES.has(name)) continue;
  if (!/['{]/.test(body)) continue;
  if (!rsEnums.has(name)) fail(`ipc.ts: type ${name} has no counterpart enum in ipc.rs`);
}

// ------------------------------------------------------------------------------------------------ commands
const buildRs = stripComments(read('src-tauri/build.rs'));
const buildBlock = (buildRs.match(/const COMMANDS: &\[&str\] = &\[([\s\S]*?)\];/) || [])[1];
if (!buildBlock) fail('build.rs: const COMMANDS not found');
const buildCommands = dq(buildBlock || '');
if (!/AppManifest::new\(\)\s*\.commands\(\s*COMMANDS\s*\)/.test(buildRs)) fail('build.rs: AppManifest::new().commands(COMMANDS) not found');
setEq(rsCommands, tsCommands, 'COMMANDS (ipc.rs vs ipc.ts)');
setEq(rsCommands, buildCommands, 'COMMANDS (ipc.rs vs build.rs)');
setEq(rsCommands, [...rsArgs.keys()], 'COMMANDS vs COMMAND_ARGS (ipc.rs)');
const cmdMapBody = (ts.match(/export interface CommandMap \{\n([\s\S]*?)\n\}/) || [])[1];
if (!cmdMapBody) fail('ipc.ts: interface CommandMap not found');
const tsCmdArgs = new Map();
for (const line of (cmdMapBody || '').split('\n')) {
  const m = line.match(/^\s+(\w+): \{ args: (NoArgs|\{(.*?)\}); result: (.+) \};\s*$/);
  if (!line.trim()) continue;
  if (!m) { fail(`ipc.ts: cannot parse CommandMap line "${line.trim()}"`); continue; }
  const keys = m[2] === 'NoArgs' ? [] : splitTop(m[3], ';').map((x) => (x.match(/^(\w+)\??:/) || [])[1]).filter(Boolean);
  tsCmdArgs.set(m[1], keys);
}
setEq(rsCommands, [...tsCmdArgs.keys()], 'COMMANDS vs CommandMap keys');
for (const [cmd, args] of rsArgs) {
  const t = tsCmdArgs.get(cmd);
  if (t) setEq(args.map(camel), t, `arguments of ${cmd} (COMMAND_ARGS camelCased vs CommandMap)`);
}

// ------------------------------------------------------------------------------------------------ capabilities
const ALLOWED_WINDOWS = new Set(['main', 'indicator']);
const CORE_ALLOWED = new Set(['core:event:allow-listen', 'core:event:allow-unlisten', 'core:window:allow-start-dragging']);
const appPerm = new Map(rsCommands.map((c) => [`allow-${kebab(c)}`, c]));
function deepKeys(o, out = []) {
  if (o && typeof o === 'object') for (const [k, v] of Object.entries(o)) { out.push(k); deepKeys(v, out); }
  return out;
}
const capDir = P('src-tauri/capabilities');
const capIds = [];
const granted = new Set();
let mainGrants = new Set();
if (!existsSync(capDir)) fail('missing src-tauri/capabilities');
else {
  const files = readdirSync(capDir).filter((f) => f.endsWith('.json'));
  if (!files.length) fail('no capability files');
  for (const f of files) {
    let cap;
    try { cap = JSON.parse(readFileSync(join(capDir, f), 'utf8')); } catch (e) { fail(`capabilities/${f}: invalid JSON (${e.message})`); continue; }
    capIds.push(cap.identifier);
    if (deepKeys(cap).includes('remote')) fail(`capabilities/${f}: "remote" origins are forbidden`);
    if (!Array.isArray(cap.windows) || !cap.windows.length) fail(`capabilities/${f}: "windows" must list window labels`);
    for (const w of cap.windows || []) if (!ALLOWED_WINDOWS.has(w)) fail(`capabilities/${f}: unknown window "${w}"`);
    if (cap.webviews) fail(`capabilities/${f}: "webviews" not allowed`);
    const grants = new Set();
    for (const p of cap.permissions || []) {
      if (typeof p !== 'string') { fail(`capabilities/${f}: scoped/object permission not allowed (${JSON.stringify(p)})`); continue; }
      if (CORE_ALLOWED.has(p)) continue;
      if (appPerm.has(p)) { grants.add(appPerm.get(p)); granted.add(appPerm.get(p)); continue; }
      fail(`capabilities/${f}: permission "${p}" is not in the allowlist (only our allow-<command> + ${[...CORE_ALLOWED].join(', ')})`);
    }
    if ((cap.windows || []).includes('main')) mainGrants = new Set([...mainGrants, ...grants]);
  }
}
const ungranted = rsCommands.filter((c) => !granted.has(c));
if (ungranted.length) fail(`commands granted to no window: ${ungranted.join(', ')}`);
const notInMain = rsCommands.filter((c) => !mainGrants.has(c));
if (notInMain.length) fail(`main window lacks: ${notInMain.join(', ')}`);

// ------------------------------------------------------------------------------------------------ tauri.conf.json
let conf = {};
try { conf = JSON.parse(read('src-tauri/tauri.conf.json') || '{}'); } catch (e) { fail(`tauri.conf.json: invalid JSON (${e.message})`); }
const sec = conf.app?.security || {};
if (conf.app?.withGlobalTauri === true) fail('tauri.conf.json: app.withGlobalTauri must be false');
if (typeof sec.csp !== 'string' || !sec.csp.includes("default-src 'self'")) fail("tauri.conf.json: app.security.csp must be a string with default-src 'self'");
if (typeof sec.csp === 'string' && /unsafe-eval|https?:\/\/(?!ipc\.localhost)/.test(sec.csp)) fail('tauri.conf.json: CSP must not allow unsafe-eval or remote http(s) origins');
if (typeof sec.csp === 'string' && !/connect-src[^;]*\bipc:/.test(sec.csp)) fail('tauri.conf.json: CSP connect-src must include ipc:');
if (sec.dangerousDisableAssetCspModification === true) fail('tauri.conf.json: dangerousDisableAssetCspModification must not be true');
if (sec.capabilities !== undefined) {
  if (!Array.isArray(sec.capabilities) || sec.capabilities.some((c) => typeof c !== 'string')) fail('tauri.conf.json: app.security.capabilities must reference capability files by identifier (no inline capabilities)');
  else setEq(sec.capabilities, capIds, 'tauri.conf.json capabilities vs capability files');
}
const confKeys = deepKeys(conf);
if (confKeys.includes('remote')) fail('tauri.conf.json: "remote" is forbidden');
if (confKeys.includes('dangerousRemoteDomainIpcAccess')) fail('tauri.conf.json: dangerousRemoteDomainIpcAccess (Tauri v1) is forbidden');
const schemes = conf.plugins?.['deep-link']?.desktop?.schemes || [];
if (!schemes.includes('ironmemo')) fail('tauri.conf.json: plugins.deep-link.desktop.schemes must include "ironmemo"');

// ------------------------------------------------------------------------------------------------ handlers (optional)
let handlerNote = 'handlers not checked';
if (HANDLERS) {
  const files = [];
  (function walk(d) {
    if (!existsSync(d)) return;
    for (const e of readdirSync(d)) {
      const p = join(d, e);
      if (statSync(p).isDirectory()) walk(p);
      else if (extname(p) === '.rs') files.push(p);
    }
  })(P('src-tauri/src'));
  const fns = new Map();
  let registered = [];
  const INJECTED = /\b(State|AppHandle|Window|WebviewWindow|Webview|Channel)\b|tauri::ipc::/;
  for (const f of files) {
    const code = stripComments(readFileSync(f, 'utf8').replace(/\r\n/g, '\n'));
    for (const m of code.matchAll(/#\[tauri::command(\([^\]]*\))?\]\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\s*(?:<[^>]*>)?\s*\(([^)]*)\)/g)) {
      if (m[1]) fail(`${f}: #[tauri::command${m[1]}] options change the wire contract; use plain #[tauri::command]`);
      const params = splitTop(m[3], ',').map((p) => p.replace(/^mut\s+/, '')).map((p) => p.match(/^(\w+)\s*:\s*(.+)$/)).filter(Boolean)
        .filter((p) => !INJECTED.test(p[2])).map((p) => p[1]);
      if (fns.has(m[2])) fail(`duplicate #[tauri::command] fn ${m[2]}`);
      fns.set(m[2], params);
    }
    for (const g of code.matchAll(/generate_handler!\s*\[([\s\S]*?)\]/g)) {
      registered = registered.concat(g[1].split(',').map((x) => x.trim()).filter(Boolean).map((x) => x.split('::').pop()));
    }
  }
  setEq(rsCommands, [...fns.keys()], 'COMMANDS vs #[tauri::command] fns');
  setEq(rsCommands, registered, 'COMMANDS vs generate_handler!');
  for (const [cmd, args] of rsArgs) {
    const have = fns.get(cmd);
    if (have) setEq(args, have.map((a) => a.replace(/^_/, '')), `parameters of fn ${cmd} (COMMAND_ARGS vs src-tauri)`);
  }
  handlerNote = `${fns.size} handlers`;
}

if (problems.length) {
  console.error(`FAIL (${problems.length}):\n` + problems.map((p) => ` - ${p}`).join('\n'));
  process.exit(1);
}
console.log(`IPC CONTRACT VERIFIED (${rsCommands.length} commands, ${rsStructs.size} structs, ${rsEnums.size} enums, capabilities: ${capIds.join(', ')}; ${handlerNote})`);

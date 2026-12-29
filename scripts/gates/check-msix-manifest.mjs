#!/usr/bin/env node
// Gate oracle: AppxManifest.xml for the Store/test MSIX follows the packaging rules.
// Usage: node scripts/gates/check-msix-manifest.mjs [path]   (default packaging/msix/AppxManifest.xml)
import { readFileSync, existsSync } from 'node:fs';

const path = process.argv[2] || 'packaging/msix/AppxManifest.xml';
if (!existsSync(path)) { console.error(`FAIL: missing ${path}`); process.exit(1); }
const raw = readFileSync(path, 'utf8');
// Structural checks read live markup only: a commented-out element must not count as present.
const x = raw.replace(/<!--[\s\S]*?-->/g, '');
const problems = [];
const need = (re, why) => { if (!re.test(x)) problems.push(why); };
need(/<Package\b[^>]*xmlns="http:\/\/schemas\.microsoft\.com\/appx\/manifest\/foundation\/windows10"/, 'Package must use the windows10 foundation namespace');
need(/xmlns:rescap="http:\/\/schemas\.microsoft\.com\/appx\/manifest\/foundation\/windows10\/restrictedcapabilities"/, 'rescap namespace missing');
need(/<Identity\b[^>]*Version="\d+\.\d+\.\d+\.0"/, 'Identity Version must have four parts ending in .0');
need(/<Identity\b[^>]*Publisher="CN=[^"]+"/, 'Identity Publisher must be a CN= distinguished name');
need(/<Identity\b[^>]*ProcessorArchitecture="x64"/, 'Identity ProcessorArchitecture x64 missing');
need(/<TargetDeviceFamily\b[^>]*Name="Windows\.Desktop"/, 'TargetDeviceFamily Windows.Desktop missing');
need(/EntryPoint="Windows\.FullTrustApplication"/, 'Application EntryPoint must be Windows.FullTrustApplication');
need(/<uap:Protocol\b[^>]*Name="ironmemo"/, 'uap:Protocol Name="ironmemo" (deep link) missing');
need(/<PublisherDisplayName>[^<]+<\/PublisherDisplayName>/, 'PublisherDisplayName missing');
const caps = (x.match(/<Capabilities>([\s\S]*?)<\/Capabilities>/) || [])[1] || '';
const iTrust = caps.search(/<rescap:Capability\s+Name="runFullTrust"\s*\/>/);
const iMic = caps.search(/<DeviceCapability\s+Name="microphone"\s*\/>/);
if (iTrust < 0) problems.push('rescap:Capability runFullTrust missing');
if (iMic < 0) problems.push('DeviceCapability microphone missing');
if (iTrust >= 0 && iMic >= 0 && iTrust > iMic) problems.push('runFullTrust must come BEFORE DeviceCapability microphone');
const startup = x.match(/<desktop:StartupTask\b[^>]*>/);
if (startup && !/Enabled="false"/.test(startup[0])) problems.push('desktop:StartupTask must be Enabled="false" (autostart OFF by default)');

// D143: a Store update must not close a running recorder. Windows 11 24H2+ honours
// <uap17:UpdateWhileInUse>defer</uap17:UpdateWhileInUse>; older Windows must ignore it, not refuse the package.
const pkg = (x.match(/<Package\b[^>]*>/) || [''])[0];
if (!/\sxmlns:uap17="http:\/\/schemas\.microsoft\.com\/appx\/manifest\/uap\/windows10\/17"/.test(pkg)) {
  problems.push('Package must declare xmlns:uap17="http://schemas.microsoft.com/appx/manifest/uap/windows10/17"');
}
const ignorable = ((pkg.match(/\sIgnorableNamespaces="([^"]*)"/) || [])[1] || '').trim().split(/\s+/);
if (!ignorable.includes('uap17')) problems.push('uap17 must be listed in IgnorableNamespaces (Windows older than 24H2 ignores the element instead of refusing the package)');
const propsBlocks = x.match(/<Properties>[\s\S]*?<\/Properties>/g) || [];
if (propsBlocks.length !== 1) problems.push(`exactly one <Properties> block expected, found ${propsBlocks.length}`);
const props = propsBlocks[0] || '';
const deferAll = [...x.matchAll(/<uap17:UpdateWhileInUse\b/g)].length;
const deferInProps = [...props.matchAll(/<uap17:UpdateWhileInUse>([^<]*)<\/uap17:UpdateWhileInUse>/g)];
if (deferAll !== 1 || deferInProps.length !== 1) {
  problems.push(`exactly one <uap17:UpdateWhileInUse> is required and it must sit inside <Properties> (found ${deferAll} in the file, ${deferInProps.length} in Properties)`);
} else if (deferInProps[0][1] !== 'defer') {
  // The SDK type ST_UpdateWhileInUse allows "allow" | "defer" (case-sensitive); only "defer" protects a recording.
  problems.push(`uap17:UpdateWhileInUse must be "defer", got "${deferInProps[0][1]}"`);
}
// Order inside <Properties> is free: CT_Properties is an xs:all in the Windows SDK 26100 FoundationManifestSchema.xsd.
// Windows treats a namespace newer than MaxVersionTested as inapplicable and ignores it (AppxPackagingOM event 216),
// so the element works only when every TargetDeviceFamily declares MaxVersionTested 10.0.26100.0 or higher.
const families = [...x.matchAll(/<TargetDeviceFamily\b[^>]*>/g)].map((m) => m[0]);
const atLeast = [10, 0, 26100, 0];
for (const family of families) {
  const v = (family.match(/\sMaxVersionTested="(\d+)\.(\d+)\.(\d+)\.(\d+)"/) || []).slice(1).map(Number);
  if (v.length !== 4) { problems.push(`TargetDeviceFamily needs MaxVersionTested as a.b.c.d: ${family}`); continue; }
  const d = v.map((n, i) => n - atLeast[i]).find((n) => n !== 0) || 0;
  if (d < 0) problems.push(`MaxVersionTested must be 10.0.26100.0 or higher for uap17 to apply, got ${v.join('.')}`);
}

if (/updater|update\.json|latest\.json/i.test(raw)) problems.push('MSIX manifest must not reference the app updater');
if (problems.length) { console.error('FAIL:\n - ' + problems.join('\n - ')); process.exit(1); }
console.log('MSIX MANIFEST VERIFIED (runFullTrust before microphone, ironmemo protocol, 4-part version, uap17 UpdateWhileInUse=defer, MaxVersionTested >= 10.0.26100.0)');

#!/usr/bin/env node
// Gate oracle: AppxManifest.xml for the Store/test MSIX follows the packaging rules.
// Usage: node scripts/gates/check-msix-manifest.mjs [path]   (default packaging/msix/AppxManifest.xml)
import { readFileSync, existsSync } from 'node:fs';

const path = process.argv[2] || 'packaging/msix/AppxManifest.xml';
if (!existsSync(path)) { console.error(`FAIL: missing ${path}`); process.exit(1); }
const x = readFileSync(path, 'utf8');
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
if (/updater|update\.json|latest\.json/i.test(x)) problems.push('MSIX manifest must not reference the app updater');
if (problems.length) { console.error('FAIL:\n - ' + problems.join('\n - ')); process.exit(1); }
console.log('MSIX MANIFEST VERIFIED (runFullTrust before microphone, ironmemo protocol, 4-part version)');

// The microphone list (founder answer 20: both Windows default microphones, the role "Windows default" follows) and
// the button to the Windows microphone privacy page (founder answer 10).
// Run from the repository root (Node 24 strips the types itself): node --test ui/tests/microphones.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import type { MicrophoneInfo, WarningCode } from '../src/contract/ipc.ts';
import {
  defaultMicrophone,
  micLabel,
  micOptions,
  microphoneRole,
  offersMicrophonePrivacy,
  openMicrophonePrivacy,
} from '../src/app/microphones.ts';
import { en } from '../src/i18n/en.ts';
import { ru } from '../src/i18n/ru.ts';

function mic(deviceId: string, name: string, extra: Partial<MicrophoneInfo> = {}): MicrophoneInfo {
  return {
    deviceId,
    name,
    isDefault: false,
    isCommunicationsDefault: false,
    isBuiltin: false,
    isBluetooth: false,
    isHandsFree: false,
    sampleRate: 48_000,
    channels: 1,
    ...extra,
  };
}

// The console default is the headset, the communications default the built-in microphone.
const BUILTIN = mic('mic-builtin', 'Микрофон (Realtek Audio)', { isCommunicationsDefault: true, isBuiltin: true, channels: 2 });
const HEADSET = mic('mic-headset', 'AirPods Pro', { isDefault: true, isBluetooth: true, isHandsFree: true, sampleRate: 16_000 });
const USB = mic('mic-usb', 'USB-микрофон');
const MICS = [BUILTIN, HEADSET, USB];

function readSource(file: string): string {
  return readFileSync(new URL(`../../${file}`, import.meta.url), 'utf8');
}

test('the microphone list shows both Windows defaults', () => {
  assert.equal(micLabel(ru, BUILTIN), 'Микрофон (Realtek Audio) · для связи');
  assert.equal(micLabel(ru, HEADSET), 'AirPods Pro (Bluetooth) · по умолчанию');
  assert.equal(micLabel(en, BUILTIN), 'Микрофон (Realtek Audio) · for calls');
  assert.equal(micLabel(en, HEADSET), 'AirPods Pro (Bluetooth) · default');
  assert.equal(micLabel(ru, USB), 'USB-микрофон', 'no mark for the others');
  // One microphone can be both defaults.
  const both = mic('mic-both', 'Headset', { isDefault: true, isCommunicationsDefault: true });
  assert.equal(micLabel(ru, both), 'Headset · по умолчанию · для связи');
  assert.equal(micLabel(en, both), 'Headset · default · for calls');
  // The "Windows default" item says which of the two it follows; then every microphone with its marks.
  assert.deepEqual(micOptions(ru, MICS, 'communications'), [
    { value: '', label: 'Микрофон Windows по умолчанию (для связи)' },
    { value: 'mic-builtin', label: 'Микрофон (Realtek Audio) · для связи' },
    { value: 'mic-headset', label: 'AirPods Pro (Bluetooth) · по умолчанию' },
    { value: 'mic-usb', label: 'USB-микрофон' },
  ]);
  assert.equal(micOptions(ru, MICS, 'console')[0].label, 'Микрофон Windows по умолчанию (основной)');
  assert.equal(micOptions(en, MICS, 'communications')[0].label, 'Windows default microphone (for calls)');
  assert.equal(micOptions(en, [], 'console')[0].label, 'Windows default microphone (main)');
  assert.equal(micOptions(en, [], 'console').length, 1);
});

test('the default microphone follows the role chosen in Settings', () => {
  assert.equal(defaultMicrophone(MICS, 'communications'), BUILTIN);
  assert.equal(defaultMicrophone(MICS, 'console'), HEADSET);
  // No communications mark (an older driver): the console default.
  assert.equal(defaultMicrophone([HEADSET, USB], 'communications'), HEADSET);
  assert.equal(defaultMicrophone([USB], 'console'), undefined);
  assert.equal(defaultMicrophone([], 'communications'), undefined);
  // The role before the settings arrive is the shell's default (settings.rs).
  assert.equal(microphoneRole(null), 'communications');
  assert.equal(microphoneRole({ defaultMicrophoneRole: 'console' }), 'console');
  assert.ok(readSource('src-tauri/src/settings.rs').includes('default_microphone_role: MicrophoneRole::Communications'));
  // Settings: "Микрофон по умолчанию: для связи / основной".
  assert.equal(ru.settings.micRole, 'Микрофон по умолчанию');
  assert.deepEqual(ru.mic.roles, { communications: 'для связи', console: 'основной' });
  assert.equal(en.settings.micRole, 'Default microphone');
  assert.deepEqual(en.mic.roles, { communications: 'for calls', console: 'main' });
});

test('the microphone privacy button opens only the Windows privacy page', async () => {
  const calls: Array<[string, unknown]> = [];
  const result = await openMicrophonePrivacy(async (command, args) => {
    calls.push([command, args]);
    return null;
  });
  assert.equal(result, null);
  assert.deepEqual(calls, [['open_link', { target: { kind: 'microphonePrivacySettings' } }]]);
  // The shell's allowlist opens exactly the microphone page of Windows Settings for that target.
  const links = readSource('src-tauri/src/links.rs');
  assert.ok(links.includes('pub const MICROPHONE_PRIVACY_SETTINGS_URI: &str = "ms-settings:privacy-microphone";'));
  assert.ok(links.includes('LinkTarget::MicrophonePrivacySettings => Ok(MICROPHONE_PRIVACY_SETTINGS_URI)'));
  // Offered where the window says the microphone cannot be opened or gives no sound, nowhere else.
  const source = readSource('ui/src/contract/ipc.ts');
  const union = /export type WarningCode =([^;]*);/.exec(source);
  assert.ok(union, 'WarningCode is declared in ipc.ts');
  const codes = [...union[1].matchAll(/'([A-Za-z]+)'/g)].map((m) => m[1] as WarningCode);
  assert.equal(codes.length, 20);
  assert.deepEqual(
    codes.filter((code) => offersMicrophonePrivacy(code)),
    ['microphoneLost', 'microphoneSilent'],
  );
  assert.equal(ru.mic.privacySettings, 'Открыть настройки микрофона Windows');
  assert.equal(en.mic.privacySettings, 'Open Windows microphone settings');
});

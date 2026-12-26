// The microphone list (founder answer 20: both Windows default microphones are marked and the person chooses which one
// "Windows default" follows) and the button to the Windows microphone privacy page (founder answer 10). Plain
// TypeScript with type-only imports, so `node --test ui/tests/microphones.test.ts` runs it without a build.
import type { CommandMap, MicrophoneInfo, MicrophoneRole, Settings, WarningCode } from '../contract/ipc';
import type { Dict } from '../i18n';

/**
 * The role "Windows default" follows (Settings.defaultMicrophoneRole); until the settings arrive, the shell's own
 * default (settings.rs: the communications default, question 20).
 */
export function microphoneRole(settings: Pick<Settings, 'defaultMicrophoneRole'> | null): MicrophoneRole {
  return settings?.defaultMicrophoneRole ?? 'communications';
}

/** One microphone in a list: its name with the Bluetooth note and both Windows default marks. */
export function micLabel(t: Dict, mic: MicrophoneInfo): string {
  return (
    mic.name +
    (mic.isBluetooth ? t.mic.bluetoothSuffix : '') +
    (mic.isDefault ? t.mic.defaultSuffix : '') +
    (mic.isCommunicationsDefault ? t.mic.communicationsSuffix : '')
  );
}

export interface MicOption {
  /** '' is "Windows default" (Settings.microphoneId and StartRequest.microphoneId null). */
  value: string;
  label: string;
}

/** The choices of a microphone list: Windows' default, named by the role it follows, then every microphone. */
export function micOptions(t: Dict, mics: MicrophoneInfo[], role: MicrophoneRole): MicOption[] {
  return [{ value: '', label: t.mic.systemDefault(role) }, ...mics.map((mic) => ({ value: mic.deviceId, label: micLabel(t, mic) }))];
}

/**
 * The microphone "Windows default" opens: the communications default or the console default, as the setting says
 * (the shell resolves the same role at the start). A list without that mark falls back to the console default.
 */
export function defaultMicrophone(mics: MicrophoneInfo[], role: MicrophoneRole): MicrophoneInfo | undefined {
  const marked = mics.find((mic) => (role === 'communications' ? mic.isCommunicationsDefault : mic.isDefault));
  return marked ?? mics.find((mic) => mic.isDefault);
}

/** Warnings that say the microphone cannot be opened (microphoneLost, also raised at a start) or gives no sound. */
export const MICROPHONE_TROUBLE: ReadonlySet<WarningCode> = new Set<WarningCode>(['microphoneLost', 'microphoneSilent']);

/** Whether a warning gets the button to the Windows microphone privacy page. */
export function offersMicrophonePrivacy(code: WarningCode): boolean {
  return MICROPHONE_TROUBLE.has(code);
}

type OpenLink = (command: 'open_link', args: CommandMap['open_link']['args']) => Promise<CommandMap['open_link']['result']>;

/**
 * The privacy button: asks the shell to open Windows Settings > Privacy & security > Microphone (its fixed allowlist
 * maps the target to `ms-settings:privacy-microphone`) and does nothing else.
 */
export function openMicrophonePrivacy(call: OpenLink): Promise<null> {
  return call('open_link', { target: { kind: 'microphonePrivacySettings' } });
}

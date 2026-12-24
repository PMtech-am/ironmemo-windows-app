// Typed access to the 31 backend commands and the single `app-event` channel (contract: ../contract/ipc.ts).
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import {
  EVENT_APP,
  isIpcError,
  type AppEvent,
  type CommandArgs,
  type CommandName,
  type CommandResult,
  type IpcError,
  type NoArgs,
  type View,
} from '../contract/ipc';

/** Message of the error every engine-backed command returns in a build without the audio engine. */
export const ENGINE_NOT_LINKED = 'audio engine not linked in this build';

type ArgsOf<K extends CommandName> = CommandArgs<K> extends NoArgs ? [] : [CommandArgs<K>];

/** Invoke a command; rejects with an `IpcError`. */
export async function call<K extends CommandName>(command: K, ...args: ArgsOf<K>): Promise<CommandResult<K>> {
  try {
    return await invoke<CommandResult<K>>(command, (args[0] ?? {}) as Record<string, unknown>);
  } catch (err) {
    throw toIpcError(err);
  }
}

/** Normalise anything `invoke` rejects with (IpcError payload, permission error string, exception). */
export function toIpcError(err: unknown): IpcError {
  if (isIpcError(err)) return err;
  if (err instanceof Error) return { code: 'internal', message: err.message };
  return { code: 'internal', message: String(err) };
}

/** The build has no audio engine (feature `integrated` off): honest "engine not linked" state. */
export function isEngineMissing(err: IpcError): boolean {
  return err.code === 'unsupported' && err.message === ENGINE_NOT_LINKED;
}

/** Subscribe to `app-event`. */
export function onAppEvent(handler: (event: AppEvent) => void): Promise<UnlistenFn> {
  return listen<AppEvent>(EVENT_APP, (event) => handler(event.payload));
}

declare global {
  interface Window {
    /** Set by the shell's initialization script when it creates the main window. */
    __IRONMEMO_INITIAL_VIEW__?: View;
    /** UI language resolved by the shell, set when it creates the indicator (which may not read settings). */
    __IRONMEMO_LANG__?: string;
  }
}

/** First screen requested by the shell, if any. */
export function initialView(): View | null {
  const view = window.__IRONMEMO_INITIAL_VIEW__;
  return view === 'home' || view === 'history' || view === 'settings' || view === 'onboarding' ? view : null;
}

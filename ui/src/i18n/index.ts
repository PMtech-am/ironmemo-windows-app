// UI language: Settings.language ("auto" follows the Windows display language through the WebView).
import { createContext, useContext } from 'react';
import type { Language } from '../contract/ipc';
import { en } from './en';
import { ru, type Dict } from './ru';

export type Lang = 'ru' | 'en';
export type { Dict };

const dictionaries: Record<Lang, Dict> = { ru, en };

export function resolveLang(setting: Language | null | undefined): Lang {
  if (setting === 'ru' || setting === 'en') return setting;
  const preferred = typeof navigator !== 'undefined' ? navigator.language : 'en';
  return preferred.toLowerCase().startsWith('ru') ? 'ru' : 'en';
}

export function dictionary(lang: Lang): Dict {
  return dictionaries[lang];
}

export const I18nContext = createContext<Dict>(ru);

export function useT(): Dict {
  return useContext(I18nContext);
}

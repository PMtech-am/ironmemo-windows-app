// Formatting helpers shared by the main window and the indicator.
import type { Dict } from '../i18n';

/** 00:12:34 */
export function hms(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return [h, m, s].map((v) => String(v).padStart(2, '0')).join(':');
}

/** 48 МБ / 48 MB (binary megabytes, at least 1 for non-empty files). */
export function megabytes(bytes: number, lang: 'ru' | 'en'): string {
  const mb = bytes <= 0 ? 0 : Math.max(1, Math.round(bytes / (1024 * 1024)));
  return lang === 'ru' ? `${mb} МБ` : `${mb} MB`;
}

/** "Сегодня 10:02", "Вчера 16:30", "21.12 09:00", "21.12.2025 09:00". */
export function when(ms: number, t: Dict, now: Date = new Date()): string {
  const d = new Date(ms);
  const time = d.toLocaleTimeString(t.locale, { hour: '2-digit', minute: '2-digit', hour12: false });
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  // The calendar day before, not 24 h: around a DST change yesterday has 23 or 25 hours (D108).
  const startOfYesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1).getTime();
  if (ms >= startOfToday) return t.history.today(time);
  if (ms >= startOfYesterday) return t.history.yesterday(time);
  const day = String(d.getDate()).padStart(2, '0');
  const month = String(d.getMonth() + 1).padStart(2, '0');
  const year = d.getFullYear() === now.getFullYear() ? '' : `.${d.getFullYear()}`;
  return `${day}.${month}${year} ${time}`;
}

/** VU scale: −60 dB → 0 %, 0 dB → 100 %. */
export const VU_FLOOR_DB = -60;
export const SILENCE_DB = -40;

export function dbToFraction(db: number): number {
  if (!Number.isFinite(db)) return 0;
  return Math.min(1, Math.max(0, (db - VU_FLOOR_DB) / -VU_FLOOR_DB));
}

/** File name of a Windows or POSIX path. */
export function fileName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

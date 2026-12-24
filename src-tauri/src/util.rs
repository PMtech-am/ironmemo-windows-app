//! Small helpers shared by the shell modules.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Lock a mutex, recovering the data when a panicking thread poisoned it: the shell keeps serving the UI
/// instead of cascading the panic into every later command.
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wall-clock time in Unix milliseconds (0 when the clock reads before 1970).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// `hh:mm:ss` for a duration in milliseconds (hours are not wrapped).
pub fn format_hms(ms: u64) -> String {
    let total = ms / 1000;
    format!("{:02}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60)
}

/// UTC civil time `(year, month, day, hour, minute, second)` of a Unix timestamp in seconds
/// (H. Hinnant's days-from-civil inverse; valid for the whole `i64` day range we use).
pub fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    // The ranges are guaranteed by the algorithm: day 1..=31, month 1..=12, rem < 86400.
    let as_u32 = |v: i64| u32::try_from(v).unwrap_or(0);
    (year, as_u32(month), as_u32(day), as_u32(rem / 3600), as_u32((rem % 3600) / 60), as_u32(rem % 60))
}

/// Compact UTC stamp `YYYYMMDD-HHMMSS` for file names.
pub fn file_stamp(unix_ms: i64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_unix(unix_ms.div_euclid(1000));
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hms_formatting() {
        assert_eq!(format_hms(0), "00:00:00");
        assert_eq!(format_hms(754_999), "00:12:34");
        assert_eq!(format_hms(36_000_000), "10:00:00");
    }

    #[test]
    fn civil_dates_match_known_timestamps() {
        assert_eq!(civil_from_unix(0), (1970, 1, 1, 0, 0, 0));
        // 2026-12-23T20:15:30Z
        assert_eq!(civil_from_unix(1_798_056_930), (2026, 12, 23, 20, 15, 30));
        // 2024-02-29T23:59:59Z (leap day)
        assert_eq!(civil_from_unix(1_709_251_199), (2024, 2, 29, 23, 59, 59));
        assert_eq!(file_stamp(1_798_056_930_123), "20261223-201530");
    }

    #[test]
    fn poisoned_mutex_is_recovered() {
        let m = std::sync::Arc::new(Mutex::new(5));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _guard = m2.lock().unwrap();
            panic!("poison the mutex on purpose");
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(*lock(&m), 5);
    }
}

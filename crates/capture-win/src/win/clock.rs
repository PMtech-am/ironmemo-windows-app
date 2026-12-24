//! The monotonic clock shared by all sources: QueryPerformanceCounter in nanoseconds.
//!
//! `IAudioCaptureClient::GetBuffer` reports the QPC value of each packet's first frame converted to
//! 100-ns units, so `timestamp_ns = qpc_100ns * 100` is on the same clock as [`qpc_now_ns`].

use std::sync::OnceLock;

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

fn frequency() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut f = 0_i64;
        // SAFETY: writes one i64 owned by this frame. The call cannot fail on Windows XP or later; the
        // fallback keeps the division below well defined anyway.
        let ok = unsafe { QueryPerformanceFrequency(&mut f) }.is_ok();
        if ok && f > 0 {
            f as u64
        } else {
            10_000_000
        }
    })
}

/// Convert QPC ticks to nanoseconds without overflow.
pub(crate) fn ticks_to_ns(ticks: u64, frequency: u64) -> u64 {
    let ns = u128::from(ticks) * 1_000_000_000 / u128::from(frequency.max(1));
    u64::try_from(ns).unwrap_or(u64::MAX)
}

/// Current QPC time in nanoseconds.
pub(crate) fn qpc_now_ns() -> u64 {
    let mut ticks = 0_i64;
    // SAFETY: writes one i64 owned by this frame; cannot fail on Windows XP or later.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    ticks_to_ns(u64::try_from(ticks).unwrap_or(0), frequency())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_convert_exactly_and_the_clock_moves_forward() {
        assert_eq!(ticks_to_ns(10_000_000, 10_000_000), 1_000_000_000);
        assert_eq!(ticks_to_ns(3, 3_000_000_000), 1);
        assert_eq!(ticks_to_ns(u64::MAX, 1), u64::MAX, "saturates instead of overflowing");
        let a = qpc_now_ns();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = qpc_now_ns();
        assert!(b > a && b - a >= 4_000_000, "a={a} b={b}");
    }
}

//! The system clock, and a clock that tests move by hand.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static MONO_EPOCH: OnceLock<Instant> = OnceLock::new();

fn system_monotonic_ms() -> u64 {
    let epoch = MONO_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_millis() as u64
}

/// Code that waits or compares times takes a clock, so its tests need no real waiting.
pub trait Clock: Send + Sync + 'static {
    /// Wall clock in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// Milliseconds that never go back, for timeouts and durations.
    fn monotonic_ms(&self) -> u64 {
        self.now_ms().max(0) as u64
    }

    /// True for the test clock that is moved by hand. Production code then sleeps natively.
    fn is_manual(&self) -> bool {
        false
    }

    /// Calls the waker whenever a manual clock moves. Other clocks return None.
    fn register_waker(&self, _waker: Arc<dyn Fn() + Send + Sync>) -> Option<u64> {
        None
    }

    /// Removes a waker of a manual clock.
    fn unregister_waker(&self, _id: u64) {}
}

/// Milliseconds since the Unix epoch by the system clock. Code whose tests need a controlled time takes a [`Clock`].
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_millis() as i64).unwrap_or(0)
}

/// Year, month and day of a number of days since 1970-01-01.
pub fn civil_date(days: i64) -> (i64, i64, i64) {
    // The calendar repeats every 400 years of 146,097 days. Years start in March here, so a leap day is the last day.
    let days = days + 719_468;
    let (era, day_of_era) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// The number of days from 1970-01-01 to a date, the inverse of [`civil_date`].
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let (era, year_of_era) = (year.div_euclid(400), year.rem_euclid(400));
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The UTC second of a Unix time in milliseconds, as `2026-12-24T22:54:48Z`.
pub fn utc_iso(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let (year, month, day) = civil_date(seconds.div_euclid(86_400));
    let time = seconds.rem_euclid(86_400);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", time / 3600, time % 3600 / 60, time % 60)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        now_ms()
    }

    fn monotonic_ms(&self) -> u64 {
        system_monotonic_ms()
    }
}

struct ManualInner {
    next_id: u64,
    wakers: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
}

/// Stands still until a test moves it.
pub struct ManualClock {
    now_ms: AtomicI64,
    mono_ms: AtomicU64,
    wakers: Mutex<ManualInner>,
}

impl std::fmt::Debug for ManualClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManualClock")
            .field("now_ms", &self.now_ms.load(Ordering::SeqCst))
            .field("mono_ms", &self.mono_ms.load(Ordering::SeqCst))
            .finish()
    }
}

impl ManualClock {
    pub fn new(now_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(now_ms),
            mono_ms: AtomicU64::new(0),
            wakers: Mutex::new(ManualInner { next_id: 1, wakers: Vec::new() }),
        }
    }

    fn notify_all(&self) {
        let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let guard = self.wakers.lock().expect("manual clock wakers");
            guard.wakers.iter().map(|(_, w)| Arc::clone(w)).collect()
        };
        for cb in callbacks {
            cb();
        }
    }

    pub fn set_ms(&self, now_ms: i64) {
        let prev = self.now_ms.swap(now_ms, Ordering::SeqCst);
        let delta = now_ms.saturating_sub(prev);
        if delta > 0 {
            self.mono_ms.fetch_add(delta as u64, Ordering::SeqCst);
        }
        self.notify_all();
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
        if delta_ms > 0 {
            self.mono_ms.fetch_add(delta_ms as u64, Ordering::SeqCst);
        }
        self.notify_all();
    }

    pub fn advance_days(&self, days: i64) {
        self.advance_ms(days * 24 * 60 * 60 * 1000);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    fn monotonic_ms(&self) -> u64 {
        self.mono_ms.load(Ordering::SeqCst)
    }

    fn is_manual(&self) -> bool {
        true
    }

    fn register_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) -> Option<u64> {
        let mut guard = self.wakers.lock().expect("manual clock wakers");
        let id = guard.next_id;
        guard.next_id += 1;
        guard.wakers.push((id, waker));
        Some(id)
    }

    fn unregister_waker(&self, id: u64) {
        let mut guard = self.wakers.lock().expect("manual clock wakers");
        guard.wakers.retain(|(wid, _)| *wid != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn unix_times_become_utc_dates() {
        for (ms, expected) in [
            (0, "1970-01-01T00:00:00Z"),
            (-1, "1969-12-31T23:59:59Z"),
            (951_782_400_000, "2000-02-29T00:00:00Z"),
            (4_107_542_399_999, "2100-02-28T23:59:59Z"),
            (4_107_542_400_000, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc_iso(ms), expected);
        }
    }

    #[test]
    fn manual_clock_advances_and_notifies_wakers() {
        let clock = ManualClock::new(1_000);
        assert!(clock.is_manual());
        assert_eq!(clock.now_ms(), 1_000);
        assert_eq!(clock.monotonic_ms(), 0);
        let hits = Arc::new(AtomicUsize::new(0));
        let h2 = Arc::clone(&hits);
        let id = clock
            .register_waker(Arc::new(move || {
                h2.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        clock.advance_ms(250);
        assert_eq!(clock.now_ms(), 1_250);
        assert_eq!(clock.monotonic_ms(), 250);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        clock.unregister_waker(id);
        clock.advance_ms(50);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(clock.monotonic_ms(), 300);
    }

    #[test]
    fn a_date_and_its_day_number_convert_both_ways() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        for days in (-800_000..800_000).step_by(97) {
            let (year, month, day) = civil_date(days);
            assert_eq!(days_from_civil(year, month, day), days, "{year}-{month}-{day}");
        }
    }
}

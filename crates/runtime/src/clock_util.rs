//! Tokio timers in production, and timers driven by the injected clock in tests.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use harness_types::Clock;
use tokio::time::Instant;

// Use Tokio's instant type for both paths so timer consumers can share their state
// machines. Synthetic instants must only be compared within the same clock.
fn manual_origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(|| Instant::from_std(std::time::Instant::now()))
}

pub fn now(clock: &dyn Clock) -> Instant {
    if clock.is_manual() {
        manual_origin() + Duration::from_millis(clock.monotonic_ms())
    } else {
        Instant::now()
    }
}

pub fn elapsed(clock: &dyn Clock, since: Instant) -> Duration {
    now(clock).saturating_duration_since(since)
}

struct WakeRegistration<'a> {
    clock: &'a dyn Clock,
    id: Option<u64>,
}

impl Drop for WakeRegistration<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.clock.unregister_waker(id);
        }
    }
}

pub async fn sleep_until(clock: &dyn Clock, deadline: Instant) {
    if !clock.is_manual() {
        tokio::time::sleep_until(deadline).await;
        return;
    }
    let notify = Arc::new(tokio::sync::Notify::new());
    let wake = Arc::clone(&notify);
    let _registration = WakeRegistration { clock, id: clock.register_waker(Arc::new(move || wake.notify_one())) };
    while now(clock) < deadline {
        notify.notified().await;
    }
}

pub fn sleep_for(clock: &dyn Clock, duration: Duration) -> impl Future<Output = ()> + '_ {
    sleep_until(clock, now(clock) + duration)
}

/// The deadline passed before the work was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimedOut;

pub async fn timeout_at<F: Future>(clock: &dyn Clock, deadline: Instant, work: F) -> Result<F::Output, TimedOut> {
    if !clock.is_manual() {
        return tokio::time::timeout_at(deadline, work).await.map_err(|_| TimedOut);
    }
    // Match Tokio's preference for a ready result when both branches are ready.
    tokio::select! {
        biased;
        result = work => Ok(result),
        _ = sleep_until(clock, deadline) => Err(TimedOut),
    }
}

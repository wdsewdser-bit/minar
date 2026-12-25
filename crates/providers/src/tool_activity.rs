//! Tracks host work independently of native subprocess stdout.
use std::time::Duration;
use tokio::{sync::watch, time::Instant};

#[derive(Clone, Debug)]
pub struct ToolActivity(watch::Sender<State>);

#[derive(Clone, Copy, Debug, Default)]
struct State {
    active: usize,
    generation: u64,
    last_finished: Option<Instant>,
}

impl Default for ToolActivity {
    fn default() -> Self {
        Self(watch::channel(State::default()).0)
    }
}

impl ToolActivity {
    pub fn start(&self) -> ToolActivityGuard {
        self.0.send_modify(|state| {
            state.active += 1;
            state.generation = state.generation.wrapping_add(1);
        });
        ToolActivityGuard(self.clone())
    }

    #[doc(hidden)]
    pub fn is_active(&self) -> bool {
        self.0.borrow().active != 0
    }

    pub(crate) fn generation(&self) -> u64 {
        self.0.borrow().generation
    }

    pub fn touch(&self) {
        self.0.send_modify(|state| {
            state.generation = state.generation.wrapping_add(1);
            state.last_finished = Some(Instant::now());
        });
    }

    pub async fn wait_inactive(&self) {
        let mut rx = self.0.subscribe();
        let _ = rx.wait_for(|state| state.active == 0).await;
    }

    /// Waits until no tool runs, and none has begun or ended for `quiet`.
    pub async fn wait_quiet(&self, quiet: Duration) {
        let mut state = self.0.subscribe();
        loop {
            let _ = state.wait_for(|state| state.active == 0).await;
            if tokio::time::timeout(quiet, state.changed()).await.is_err() {
                return;
            }
        }
    }

    /// Active host work pauses the idle clock. A fresh bridge attachment must not grant
    /// an idle child a second full timeout; subsequent genuine progress resets it normally.
    pub fn idle_elapsed(&self) -> Option<Duration> {
        let state = *self.0.borrow();
        if state.active != 0 {
            Some(Duration::ZERO)
        } else {
            state.last_finished.map(|t| t.elapsed())
        }
    }

    pub async fn wait_idle_timeout(&self, timeout: Duration) {
        self.wait_idle_timeout_initial(timeout, timeout).await
    }

    pub async fn wait_idle_timeout_initial(&self, timeout: Duration, first: Duration) {
        let mut rx = self.0.subscribe();
        let start = Instant::now();
        loop {
            let state = *rx.borrow_and_update();
            if state.active != 0 {
                let _ = rx.changed().await;
                continue;
            }
            // The tracker outlives a run; earlier activity must not count as idle time.
            let base = state.last_finished.map_or(start, |end| end.max(start));
            let deadline = if base > start { base + timeout } else { start + first };
            tokio::select! {
                biased;
                _ = rx.changed() => {},
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }

    pub(crate) async fn idle_until(&self, output_deadline: Instant, timeout: Duration) {
        let mut rx = self.0.subscribe();
        loop {
            let state = *rx.borrow_and_update();
            if state.active != 0 {
                let _ = rx.changed().await;
                continue;
            }
            let deadline = state.last_finished.map_or(output_deadline, |end| output_deadline.max(end + timeout));
            tokio::select! {
                biased;
                _ = rx.changed() => {},
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }
}

pub struct ToolActivityGuard(ToolActivity);

impl Drop for ToolActivityGuard {
    fn drop(&mut self) {
        self.0 .0.send_modify(|state| {
            state.active -= 1;
            if state.active == 0 {
                state.last_finished = Some(Instant::now());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A resumed run gets its full idle window.
    #[tokio::test(start_paused = true)]
    async fn earlier_activity_does_not_expire_a_new_wait() {
        let activity = ToolActivity::default();
        drop(activity.start());
        tokio::time::advance(Duration::from_secs(700)).await;
        let begun = Instant::now();
        activity.wait_idle_timeout(Duration::from_secs(600)).await;
        assert!(begun.elapsed() >= Duration::from_secs(600), "{:?}", begun.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_begins_again_with_every_tool_and_never_while_one_runs() {
        let (activity, begun) = (ToolActivity::default(), Instant::now());
        let long = activity.start();
        let tools = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(long);
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(activity.start());
        };
        tokio::join!(tools, activity.wait_quiet(Duration::from_millis(400)));
        let waited = begun.elapsed().as_millis();
        assert!((5_700..5_710).contains(&waited), "{waited} ms");
    }
}

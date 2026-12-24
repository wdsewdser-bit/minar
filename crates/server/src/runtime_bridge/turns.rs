//! Turns of a session: an input is accepted, prepared, given to the actor, and the end of its run is stored.

use super::*;

mod accept;
mod auto_handoff;
mod finalize;
mod interrupt;
mod prepare;
mod supervisor;

pub(super) use auto_handoff::consider_auto_handoff;
pub(super) use finalize::finalize_turn_outcome;
#[cfg(test)]
pub(super) use interrupt::cancel_with_agy_fallback;
pub(super) use supervisor::{HotUserEpilogue, TrackedUserTurn, UserEpilogue};

/// Comes when the turn is over.
pub(super) type TurnReply = oneshot::Receiver<std::result::Result<harness_runtime::TurnOutcome, RuntimeError>>;

/// The input will never run. Clients show it with the reason.
pub(super) fn cancel_input(dispatcher: &Dispatcher, sid: &str, input_id: &str, reason: &dyn std::fmt::Display) {
    let payload = json!({"input_id":input_id,"reason":reason.to_string()});
    append_observed_event(dispatcher, sid, "input.cancelled", None, payload, None, auth::now_ms());
}

// Accepted inputs awaiting prefetch also block rewinds; Drop releases every failure path.
pub(super) struct PendingSubmission {
    counts: Arc<Mutex<HashMap<String, usize>>>,
    sid: String,
}
impl PendingSubmission {
    pub(super) fn new(counts: Arc<Mutex<HashMap<String, usize>>>, sid: String) -> Self {
        *counts.lock().expect("pending").entry(sid.clone()).or_default() += 1;
        Self { counts, sid }
    }
}

impl Drop for PendingSubmission {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().expect("pending");
        if let Some(n) = counts.get_mut(&self.sid) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.sid);
            }
        }
    }
}

impl RuntimeService {
    /// Wait (bounded, no polling) for an in-progress hot drain to end. Never call while holding
    /// update_gate. Err means the drain outlasted the bound or the switch is still pending.
    pub(crate) async fn wait_hot_drain(&self) -> Result<()> {
        // Under an ingress permit, waiting would stall `HotWriteGate::close()` (the drain waits for
        // this very permit). Fail fast; the client retries after the drain.
        if self.hot_drain.load(Ordering::Acquire) && crate::HOLDS_HOT_PERMIT.try_with(|held| *held).unwrap_or(false) {
            return Err(Error::rpc(-32006, "HOT_DEPLOY_DRAINING"));
        }
        let limit = Duration::from_millis(self.hot_drain_wait_ms.load(Ordering::Relaxed));
        let wait = async {
            loop {
                let notified = self.hot_drain_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.hot_drain.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(limit, wait).await.map_err(|_| Error::rpc(-32006, "HOT_DEPLOY_DRAINING"))
    }

    /// Return the per-session serialization mutex.
    pub(crate) fn session_gate(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.session_gates.lock().expect("session_gates").entry(session_id.to_owned()).or_default())
    }

    /// Take the per-session gate only when no hot drain is active; waits outside the lock and re-checks after.
    pub(crate) async fn lock_session_gate_undrained(
        &self,
        session_id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        let gate = self.session_gate(session_id);
        loop {
            self.wait_hot_drain().await?;
            let guard = gate.clone().lock_owned().await;
            if !self.hot_drain.load(Ordering::Acquire) {
                return Ok(guard);
            }
            drop(guard);
        }
    }
}

#[cfg(test)]
mod observation_tests;

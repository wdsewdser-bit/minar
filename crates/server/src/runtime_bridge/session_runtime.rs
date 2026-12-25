//! What runs for a session: how it is brought to rest before the session goes away, and how it is taken down.

use super::*;
use tokio::sync::{MutexGuard, OwnedMutexGuard};

fn busy() -> Error {
    Error::rpc(-32006, "SESSION_BUSY")
}

/// Keeps new input and the wake-ups of its own jobs away from a session, also while no gate is held. Dropping it opens
/// the session again.
pub(super) struct SessionSeal<'a> {
    service: &'a RuntimeService,
    sid: &'a str,
}

impl Drop for SessionSeal<'_> {
    fn drop(&mut self) {
        self.service.rewinding.lock().unwrap().remove(self.sid);
        self.service.registry.bridge_mcp.wake_jobs(self.sid);
    }
}

/// The right to change a session. Nobody else changes its settings while it is held.
pub(super) struct SessionHold<'a> {
    /// The revision that the caller of the change has seen. None once work was stopped: the revision was right before,
    /// and only the end of that work was let in since then.
    pub(super) expected_seq: Option<u64>,
    _input: Option<OwnedMutexGuard<()>>,
    _settings: MutexGuard<'a, ()>,
    _seal: Option<SessionSeal<'a>>,
}

impl RuntimeService {
    /// Take the gate of the session first: input that is on its way is then either stored before or meets the seal.
    pub(super) fn seal_session<'a>(&'a self, sid: &'a str) -> Result<SessionSeal<'a>> {
        if !self.rewinding.lock().unwrap().insert(sid.to_owned()) {
            return Err(busy());
        }
        Ok(SessionSeal { service: self, sid })
    }

    /// Refuses a session that runs a turn or has one waiting.
    pub(super) async fn require_idle(&self, sid: &str) -> Result<()> {
        if self.pending_submissions.lock().expect("pending").contains_key(sid) {
            return Err(busy());
        }
        if let Some(handle) = self.live_handle(sid) {
            let now = handle.snapshot().await.map_err(runtime_rpc_error)?;
            if now.state != harness_runtime::SessionActorState::Idle || now.pending_turns > 0 {
                return Err(busy());
            }
        }
        Ok(())
    }

    /// The hold for a change that lets the work of the session go on.
    pub(super) async fn hold_settings(&self, sid: &str, expected_seq: u64) -> Result<SessionHold<'_>> {
        let settings = self.update_gate.lock().await;
        self.reject_while_rewinding(sid)?;
        Ok(SessionHold { expected_seq: Some(expected_seq), _input: None, _settings: settings, _seal: None })
    }

    /// The hold for the end of a session: it is idle, and its jobs and children have stopped.
    ///
    /// They may take long to stop. The gates are free meanwhile, because the settings of all sessions, their wake-ups
    /// and a hot switch wait for the same one.
    pub(super) async fn bring_to_rest<'a>(
        &'a self,
        sid: &'a str,
        expected_seq: Option<u64>,
    ) -> Result<SessionHold<'a>> {
        let (input, settings) = self.lock_session(sid).await;
        self.reject_while_rewinding(sid)?;
        self.require_idle(sid).await?;
        if expected_seq.is_some() {
            let seq = self.store.get_stream_last_seq(sid)?.ok_or_else(Error::not_found)?;
            if expected_seq != Some(seq) {
                return Err(Error::rpc(-32005, "REVISION_CONFLICT"));
            }
        }
        if !self.works_in_background(sid) {
            return Ok(SessionHold { expected_seq, _input: Some(input), _settings: settings, _seal: None });
        }

        let seal = self.seal_session(sid)?;
        drop((input, settings));
        let (jobs, children) = (self.registry.bridge_mcp(), &self.registry);
        tokio::try_join!(jobs.cancel_background(sid, None), children.cancel_subagents(Some(sid), None))?;

        let (input, settings) = self.lock_session(sid).await;
        self.require_idle(sid).await?;
        if self.works_in_background(sid) {
            return Err(busy());
        }
        Ok(SessionHold { expected_seq: None, _input: Some(input), _settings: settings, _seal: Some(seal) })
    }

    /// The gate of the session comes first, so that nobody waits at the common gate for a slow session.
    async fn lock_session(&self, sid: &str) -> (OwnedMutexGuard<()>, MutexGuard<'_, ()>) {
        let input = self.session_gate(sid).lock_owned().await;
        (input, self.update_gate.lock().await)
    }

    fn works_in_background(&self, sid: &str) -> bool {
        self.registry.bridge_mcp().has_background_jobs(sid) || self.registry.has_live_subagents(sid)
    }

    /// Stops the actor of a session together with its job worker. The next use builds them again from the store.
    pub(super) async fn stop_actor(&self, sid: &str) {
        let removed = self.sessions.lock().expect("sessions").remove(sid);
        if let Some(state) = removed {
            state._job_notifications.shutdown().await;
            let _ = state.handle.shutdown().await;
        }
    }

    /// Ends everything that can act for an archived session. What unarchiving needs stays.
    pub(super) async fn retire_session_runtime(&self, sid: &str) {
        self.stop_actor(sid).await;
        let (registry, child) = (Arc::clone(&self.registry), sid.to_owned());
        off_worker(move || registry.end_waiting_daemons(&child)).await;
        self.registry.bridge_mcp().unregister_session(sid);
        if let Some(agy) = self.registry.agy_bridge() {
            agy.close_session(sid);
        }
        if let Some(claude) = self.registry.claude_bridge() {
            claude.close_session(sid);
        }
        self.registry.clear_child_cache(sid);
        self.dispatcher.remove_session_live(sid);
    }

    /// Ends the runtime of a deleted session. Nothing of it stays in memory.
    pub(super) async fn forget_session_runtime(&self, sid: &str) {
        self.retire_session_runtime(sid).await;
        self.delete_background_session(sid);
        self.permissions.forget_deleted_session(sid);
        self.session_init_locks.lock().expect("init locks").remove(sid);
        self.session_gates.lock().expect("session_gates").remove(sid);
        self.usage_projections.lock().expect("usage projections").remove(sid);
        self.registry.subagent_projections.lock().expect("subagent projections").remove(sid);
        self.registry.safety_window_switch.lock().expect("safety_window_switch").remove(sid);
    }
}

#[cfg(test)]
mod tests;

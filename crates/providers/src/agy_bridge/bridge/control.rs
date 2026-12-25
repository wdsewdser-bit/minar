//! Signals to a running turn: who runs, and how others stop it.

use harness_types::{BackendAck, BackendCommand, ProviderError};

use super::AgyBridge;
use crate::{BackendControl, BoxFuture};

impl AgyBridge {
    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(std::sync::atomic::Ordering::Acquire))
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Sends a steer or cancel to the active turn. The first cancel lets a tool finish within its grace period, the second
    /// kills at once.
    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        let ctrl = self.active_turns.lock().expect("active_turns").get(session_id).cloned();
        if let Some(c) = ctrl {
            let _ = c.cancel_tx.send(());
            true
        } else {
            false
        }
    }

    /// Signal a resident step without waiting for a session settings/actor RPC.
    /// This is the same token the actor will cancel, so the two paths do not
    /// accidentally count as a second (force-kill) stop.
    pub fn cancel_resident_run_now(&self, session_id: &str, run_id: &str) -> bool {
        self.cancel_resident_run_now_with(session_id, run_id, || {})
    }

    /// Run a first-stop fence before the matching resident can finish and release queued work.
    pub fn cancel_resident_run_now_with(&self, session_id: &str, run_id: &str, before_cancel: impl FnOnce()) -> bool {
        let turns = self.active_turns.lock().expect("active_turns");
        let token = turns
            .get(session_id)
            .filter(|turn| turn.run_id == run_id && !turn.finished.load(std::sync::atomic::Ordering::Acquire))
            .and_then(|turn| turn.resident_cancel.as_ref());
        if let Some(token) = token {
            if !token.is_cancelled() {
                before_cancel();
            }
            token.cancel();
        }
        token.is_some()
    }

    /// Atomically bind cancellation to the expected run, never a replacement turn.
    pub fn signal_run_cancel(&self, session_id: &str, expected_run_id: &str) -> bool {
        let tx = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| c.run_id == expected_run_id && !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.cancel_tx.clone());
        if let Some(tx) = tx {
            tx.send(()).is_ok()
        } else {
            false
        }
    }

    /// Run id of the active turn, if any.
    /// Run id of the currently active turn for this session, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(std::sync::atomic::Ordering::Acquire))
            .map(|c| c.run_id.clone())
    }
}

impl BackendControl for AgyBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        let run_id = match cmd {
            // AGY cannot read more input in a running turn: both end the turn, and the caller starts the next one.
            BackendCommand::CancelStep { run_id, .. } | BackendCommand::Steer { run_id, .. } => run_id,
            BackendCommand::RewindTo { .. } => {
                return Box::pin(async {
                    Err(ProviderError::CapabilityUnsupported { capability: "rewind_to".to_owned() })
                })
            }
        };
        let session = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.iter().find(|(_, turn)| turn.run_id == run_id.as_str()).map(|(session, _)| session.clone())
        };
        let accepted = session.is_some_and(|session| self.signal_run_cancel(&session, run_id.as_str()));
        Box::pin(async move { Ok(BackendAck { accepted, ack_ref: None, detail: None }) })
    }
}

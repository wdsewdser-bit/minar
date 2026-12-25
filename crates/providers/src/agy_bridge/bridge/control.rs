//! Signals to a running turn: who runs, and how others stop it.

use harness_types::{BackendAck, BackendCommand, ProviderError};

use super::AgyBridge;
use crate::bridge_turn::TurnControl;
use crate::{BackendControl, BoxFuture};

impl AgyBridge {
    fn active_control(&self, session_id: &str) -> Option<TurnControl> {
        self.active_turns.lock().expect("active_turns").get(session_id).map(|turn| turn.control.clone())
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_control(session_id).is_some_and(|turn| turn.is_stopping())
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_control(session_id).is_some_and(|turn| !turn.is_over())
    }

    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_control(session_id).filter(|turn| !turn.is_over()).map(|turn| turn.run_id().to_owned())
    }

    /// Asks the active turn to stop. After the first request a running tool may finish within its grace period, the
    /// second one kills at once.
    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        self.active_control(session_id).is_some_and(|turn| turn.stop())
    }

    /// The same, but only for this run and never for the turn that has replaced it.
    pub fn signal_run_cancel(&self, session_id: &str, expected_run_id: &str) -> bool {
        self.active_control(session_id)
            .is_some_and(|turn| turn.run_id() == expected_run_id && !turn.is_over() && turn.stop())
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
            .filter(|turn| turn.control.run_id() == run_id && !turn.control.is_over())
            .and_then(|turn| turn.resident.as_ref())
            .map(|resident| &resident.cancel);
        if let Some(token) = token {
            if !token.is_cancelled() {
                before_cancel();
            }
            token.cancel();
        }
        token.is_some()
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
            turns.iter().find(|(_, turn)| turn.control.run_id() == run_id.as_str()).map(|(session, _)| session.clone())
        };
        let accepted = session.is_some_and(|session| self.signal_run_cancel(&session, run_id.as_str()));
        Box::pin(async move { Ok(BackendAck { accepted, ack_ref: None, detail: None }) })
    }
}

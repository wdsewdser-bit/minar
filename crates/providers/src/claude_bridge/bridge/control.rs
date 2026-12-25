//! Signals to a running turn: cancel and steer.

use harness_types::{BackendAck, BackendCommand, ProviderError};
use serde_json::{json, Value};

use super::super::ActiveClaudeTurn;
use super::ClaudeBridge;
use crate::{BackendControl, BoxFuture};

impl ClaudeBridge {
    /// The turn of this session, unless it is over. A turn whose task panicked stays in the map.
    fn running_turn(&self, session_id: &str) -> Option<ActiveClaudeTurn> {
        let turns = self.active_turns.lock().expect("active_turns");
        turns.get(session_id).filter(|turn| !turn.control.is_over()).cloned()
    }

    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.running_turn(session_id).is_some()
    }

    /// Run id of the active turn, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.running_turn(session_id).map(|turn| turn.control.run_id().to_owned())
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.running_turn(session_id).is_some_and(|turn| turn.control.is_stopping())
    }

    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        self.running_turn(session_id).is_some_and(|turn| turn.control.stop())
    }

    /// Stops the turn of this run. A run that is over, or another run of the same session, is left alone.
    pub fn signal_run_cancel(&self, run_id: &str) -> bool {
        let turns = self.active_turns.lock().expect("active_turns");
        turns.values().find(|turn| turn.control.run_id() == run_id).is_some_and(|turn| turn.control.stop())
    }

    /// Hands a message to the running turn. The answer says whether the turn took it.
    pub fn signal_session_steer(
        &self,
        session_id: &str,
        text: impl Into<String>,
    ) -> BoxFuture<Result<bool, ProviderError>> {
        let text = text.into();
        let process = self.running_turn(session_id).map(|turn| turn.process);
        let rpc_timeout = self.config.rpc_timeout;
        Box::pin(async move {
            let Some(process) = process else {
                return Ok(false);
            };
            let res = process.call_rpc("steer", json!({ "content": text }), rpc_timeout).await?;
            Ok(res.get("queued").or_else(|| res.get("steered")).and_then(Value::as_bool).unwrap_or(false))
        })
    }
}

impl BackendControl for ClaudeBridge {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>> {
        let BackendCommand::CancelStep { run_id, .. } = cmd else {
            return Box::pin(async {
                Err(ProviderError::CapabilityUnsupported { capability: "backend command".to_owned() })
            });
        };
        let accepted = self.signal_run_cancel(run_id.as_str());
        Box::pin(async move { Ok(BackendAck { accepted, ack_ref: None, detail: None }) })
    }
}

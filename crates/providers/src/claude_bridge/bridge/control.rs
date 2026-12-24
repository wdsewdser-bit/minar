//! Signals to a running turn: cancel and steer.

use std::sync::atomic::Ordering;

use harness_types::{BackendAck, BackendCommand, ProviderError};
use serde_json::{json, Value};

use super::ClaudeBridge;
use crate::{BackendControl, BoxFuture};

impl ClaudeBridge {
    pub fn has_active_turn(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| !c.finished.load(Ordering::Acquire))
    }

    pub fn is_turn_cancelling(&self, session_id: &str) -> bool {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .is_some_and(|c| c.cancel_started.load(Ordering::Acquire))
    }

    pub fn signal_session_cancel(&self, session_id: &str) -> bool {
        let ctrl = self.active_turns.lock().expect("active_turns").get(session_id).cloned();
        if let Some(c) = ctrl {
            let _ = c.cancel_tx.send(());
            true
        } else {
            false
        }
    }

    /// Stops the turn of this run. A run that is over, or another run of the same session, is left alone.
    pub fn signal_run_cancel(&self, run_id: &str) -> bool {
        let turns = self.active_turns.lock().expect("active_turns");
        turns.values().find(|turn| turn.run_id == run_id).is_some_and(|turn| turn.cancel_tx.send(()).is_ok())
    }

    /// Hands a message to the running turn. The answer says whether the turn took it.
    pub fn signal_session_steer(
        &self,
        session_id: &str,
        text: impl Into<String>,
    ) -> BoxFuture<Result<bool, ProviderError>> {
        let text = text.into();
        let proc_client = {
            let turns = self.active_turns.lock().expect("active_turns");
            turns.get(session_id).filter(|c| !c.finished.load(Ordering::Acquire)).and_then(|c| c.process.clone())
        };
        let rpc_timeout = self.config.rpc_timeout;
        Box::pin(async move {
            let Some(client) = proc_client else {
                return Ok(false);
            };
            let res = client.call_rpc("steer", json!({ "content": text }), rpc_timeout).await?;
            Ok(res.get("queued").or_else(|| res.get("steered")).and_then(Value::as_bool).unwrap_or(false))
        })
    }

    /// Run id of the active turn, if any.
    pub fn active_turn_run_id(&self, session_id: &str) -> Option<String> {
        self.active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|c| !c.finished.load(Ordering::Acquire))
            .map(|c| c.run_id.clone())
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

//! What the CLI channels (Claude, AGY) share: the native conversation they go on with, and the events they give back.

use super::*;

/// How this turn goes on with the native conversation.
pub(super) struct Conversation {
    pub(super) prompt: String,
    /// The stored id of the native conversation. It outlives a restart of the service.
    pub(super) resume_ref: Option<String>,
    /// The accepted change of the context (rewind, squash, window) that this turn hands to the CLI: its event number.
    pub(super) activation: Option<u64>,
}

impl Step {
    pub(super) fn load_resume_ref(&self) -> StepResult<Option<String>> {
        let Some(store) = self.store() else { return Ok(None) };
        load_backend_resume(store, &self.plan.entry.kind, &self.ids.session).map_err(checkpoints::store_error)
    }

    /// The last change of the context that the CLI was not told about yet.
    pub(super) fn load_activation(&self) -> StepResult<Option<(u64, harness_runtime::ContextSpecPayload)>> {
        let Some(store) = self.store() else { return Ok(None) };
        pending_backend_context(store, &self.ids.session, &self.plan.entry.kind)
    }

    /// The events of a CLI as model events. Its conversation id and its checkpoints are stored on the way.
    /// `resumed` is the conversation this turn goes on with: another one in the events means that it was lost.
    pub(super) fn cli_events(
        &self,
        events: BackendStream,
        resumed: Option<String>,
        resume_ref_of: backend_streams::ResumeRefOf,
        activation: Option<u64>,
    ) -> ModelStream {
        let checkpoint_sink = self.store().map(|store| BackendCheckpointSink {
            store: store.clone(),
            session_id: self.ids.session.clone(),
            backend_kind: self.plan.entry.kind.clone(),
        });
        BackendStreamAdapter {
            inner: ready_deltas::backend(events),
            dispatcher: self.plan.dispatcher.clone(),
            session_id: self.ids.session.clone(),
            run_id: self.ids.run.clone(),
            expected_resume_ref: resumed,
            resume_ref_of,
            checkpoint_sink,
            persisted_ref: None,
            warned_divergence: false,
            checkpoints_committed: true,
            pending_context_ack: activation,
        }
        .into_stream()
    }
}

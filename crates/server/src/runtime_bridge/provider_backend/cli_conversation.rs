//! What the CLI channels (Claude, AGY) share: the native conversation they go on with, and the events they give back.

use super::*;
use harness_providers::tool_activity::ToolActivity;

/// How this turn goes on with the native conversation.
pub(super) struct Conversation {
    pub(super) prompt: String,
    /// The stored id of the native conversation. It outlives a restart of the service.
    pub(super) resume_ref: Option<String>,
    /// The accepted change of the context (rewind, squash, window) that this turn hands to the CLI: its event number.
    pub(super) activation: Option<u64>,
    /// What the prompt says about the rule of the session.
    pub(super) rule: rule::RuleNews,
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

/// Ends the turn of the tool between two tool calls when the next step has an input for the model: the tool reads its
/// prompt only once, at the start. Calls `begins` when the model begins to answer: until then, the conversation may not
/// hold the prompt.
pub(super) fn end_for_input(
    events: BackendStream,
    input_control: Arc<harness_runtime::TurnInputControl>,
    activity: ToolActivity,
    cancel: CancellationToken,
    begins: impl FnOnce() + Send + 'static,
) -> BackendStream {
    let state = (events, input_control, activity, cancel, Some(begins));
    Box::pin(futures_util::stream::unfold(state, |(mut events, control, activity, cancel, mut begins)| async move {
        loop {
            let between_tools = async {
                control.step_has_to_end().await;
                activity.wait_inactive().await;
            };
            tokio::select! {
                event = events.next() => {
                    let event = event?;
                    if let Some(begins) = begins.take_if(|_| model_answers(&event)) {
                        begins();
                    }
                    return Some((event, (events, control, activity, cancel, begins)));
                }
                () = between_tools, if begins.is_none() && !cancel.is_cancelled() => cancel.cancel(),
            }
        }
    }))
}

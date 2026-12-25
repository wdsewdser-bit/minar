//! Live turn updates and native backend stream adapters.
//!
//! Both wrappers write to the database while they pass events on. A write enters the queue of the database writer
//! at once, so the writes of a turn keep their order even when its stream is dropped. Where an event may only go on
//! after a commit, the wait happens off the worker thread.

use super::*;
use harness_types::clock::now_ms;

type StreamItem = std::result::Result<ModelEvent, ProviderError>;

/// The live message of a turn. All steps of the turn append to it, and the final message replaces it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct TurnLiveState {
    pub session_id: String,
    /// The AGY route is read once and stays the same for the whole turn.
    pub agy_gateway_route: Option<bool>,
    pub message_id: String,
    pub last_step_id: String,
    pub step_has_emitted: bool,
    pub run_started_emitted: bool,
    #[serde(default)]
    pub hot_persist_failed: bool,
    pub rev: u64,
    pub text: String,
    pub reasoning: String,
    #[serde(default)]
    pub thinking_tokens: Option<u64>,
    /// The last message that the model of a command line client has begun to work on. The conversation of the client has
    /// it, and every message before it.
    #[serde(default)]
    pub read: Option<harness_types::MessageId>,
}

impl TurnLiveState {
    pub(super) fn new(session_id: &str, message_id: String) -> Self {
        Self {
            session_id: session_id.to_owned(),
            agy_gateway_route: None,
            message_id,
            last_step_id: String::new(),
            step_has_emitted: false,
            run_started_emitted: false,
            hot_persist_failed: false,
            rev: 0,
            text: String::new(),
            reasoning: String::new(),
            thinking_tokens: None,
            read: None,
        }
    }

    fn enter_step(&mut self, step: &str) {
        if self.last_step_id != step {
            self.last_step_id = step.to_owned();
            self.step_has_emitted = false;
        }
    }

    fn append_text(&mut self, step: &str, text: &str) {
        self.enter_step(step);
        self.thinking_tokens = None;
        // The text of a later step starts on its own line.
        if !std::mem::replace(&mut self.step_has_emitted, true) && !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(text);
    }

    /// Show the current text to the subscribers.
    fn publish(&mut self, dispatcher: &Dispatcher) {
        self.rev += 1;
        let _ = dispatcher.append_live(
            &self.session_id,
            &self.message_id,
            self.rev,
            &self.text,
            &self.reasoning,
            self.thinking_tokens,
            Some(now_ms()),
        );
    }
}

#[derive(Clone)]
pub(super) struct StepIds {
    pub session: String,
    pub run: String,
    pub step: String,
}

/// The context window a step may fill, and where the number comes from.
#[derive(Clone, Default, serde::Serialize)]
pub(super) struct StepWindow {
    #[serde(rename = "context_window")]
    pub tokens: Option<u64>,
    #[serde(rename = "context_window_source")]
    pub source: Option<String>,
    #[serde(rename = "physical_window")]
    pub physical: Option<u64>,
    pub clamped: bool,
}

/// What answers a step. It is stored with the message as its `request_backend` item; the usage meter reads it.
#[derive(Clone, serde::Serialize)]
pub(super) struct StepIdentity {
    pub provider_id: String,
    pub kind: String,
    pub ttl_secs: u64,
    pub model_id: String,
    /// The id on the wire, which can carry the thinking level.
    pub effective_model_id: String,
    pub quota_bucket_id: QuotaBucketId,
    #[serde(flatten)]
    pub window: StepWindow,
    pub thinking: ThinkingLevel,
    pub route: String,
    pub billing_profile: harness_types::UsageBillingProfile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_constraint_revision: Option<String>,
}

/// The first queued write of a stream that failed: its event type and the error.
type FailedWrite = Arc<Mutex<Option<(&'static str, String)>>>;

/// Shows the model stream as one growing live message and stores its parts.
pub(super) struct LiveBridgeStream {
    inner: ModelStream,
    dispatcher: Dispatcher,
    ids: StepIds,
    live_state: Arc<Mutex<TurnLiveState>>,
    provider_id: String,
    model_id: String,
    window: StepWindow,
    has_context_snapshot: bool,
    /// False after a failed write: a hot switch must not park this step.
    hot_durable: bool,
    /// Set while queued writes are not yet known to be committed.
    unsettled: Option<FailedWrite>,
}

/// Turns the events of a native CLI backend (Claude, AGY) into model events and saves its conversation reference.
pub(super) struct BackendStreamAdapter {
    pub inner: BackendStream,
    pub dispatcher: Dispatcher,
    pub session_id: String,
    pub run_id: String,
    /// The native reference this step resumes. Another one in its events means that the backend lost the history.
    pub expected_resume_ref: Option<String>,
    /// From the reference in a checkpoint event to the one a later turn can resume.
    pub resume_ref_of: ResumeRefOf,
    pub checkpoint_sink: Option<BackendCheckpointSink>,
    pub persisted_ref: Option<String>,
    pub warned_divergence: bool,
    pub checkpoints_committed: bool,
    pub pending_context_ack: Option<u64>,
}

pub(super) type ResumeRefOf = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// `backend["live"]` of a parked step: what the next brain needs to go on writing the same live message.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct LiveHandoff {
    pub state: TurnLiveState,
    step: String,
    session: String,
    run: String,
    provider: String,
    model: String,
    window: Option<u64>,
    source: Option<String>,
    physical: Option<u64>,
    clamped: bool,
    sampled: bool,
}

impl LiveHandoff {
    pub(super) fn route(&self) -> (&str, &str) {
        (&self.provider, &self.model)
    }

    /// The wrapper of the parked step around the stream that carries on with it.
    pub(super) fn resume(self, inner: ModelStream, dispatcher: Dispatcher) -> LiveBridgeStream {
        LiveBridgeStream {
            inner,
            dispatcher,
            ids: StepIds { session: self.session, run: self.run, step: self.step },
            live_state: Arc::new(Mutex::new(self.state)),
            provider_id: self.provider,
            model_id: self.model,
            window: StepWindow {
                tokens: self.window,
                source: self.source,
                physical: self.physical,
                clamped: self.clamped,
            },
            has_context_snapshot: self.sampled,
            hot_durable: true,
            unsettled: None,
        }
    }
}

/// `backend["adapter"]` of a parked Claude step: the state of its native conversation reference.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct AdapterHandoff {
    pub expected: Option<String>,
    pub persisted: Option<String>,
    pub warned: bool,
    pub ack: Option<u64>,
    /// Always set for a step that can be parked; reading a manifest without it fails.
    pub kind: Option<String>,
}

/// A bridge puts the code in front of the text: `[CODE] text`, or `CODE: text`. The text stays as it is, because
/// events of older versions carry the code only there.
fn warning_payload(message: &str) -> Value {
    let head = match message.strip_prefix('[') {
        Some(rest) => rest.split_once(']'),
        None => message.split_once(':'),
    };
    let is_code = |code: &&str| !code.is_empty() && code.bytes().all(|b| matches!(b, b'A'..=b'Z' | b'0'..=b'9' | b'_'));
    match head.map(|(code, _)| code).filter(is_code) {
        Some(code) => json!({"code": code, "message": message}),
        None => json!({"message": message}),
    }
}

pub(super) fn is_claude_item(item: &harness_types::NativeItem, kind: &str) -> bool {
    item.backend == "claude-bridge" && item.kind == kind
}

impl LiveBridgeStream {
    pub(super) fn new(
        inner: ModelStream,
        dispatcher: Dispatcher,
        ids: StepIds,
        live_state: Arc<Mutex<TurnLiveState>>,
        identity: &StepIdentity,
    ) -> Self {
        Self {
            inner,
            dispatcher,
            ids,
            live_state,
            provider_id: identity.provider_id.clone(),
            model_id: identity.model_id.clone(),
            window: identity.window.clone(),
            has_context_snapshot: false,
            hot_durable: true,
            unsettled: None,
        }
    }

    pub(super) fn into_stream(self) -> ModelStream {
        let events =
            futures_util::stream::unfold(self, |mut this| async move { Some((this.next_event().await?, this)) });
        Box::pin(events.fuse())
    }

    /// The run of this stream and its live message.
    pub(super) fn live(&self) -> (String, Arc<Mutex<TurnLiveState>>) {
        (self.ids.run.clone(), Arc::clone(&self.live_state))
    }

    async fn next_event(&mut self) -> Option<StreamItem> {
        loop {
            let next = self.inner.next().await;
            if matches!(next, None | Some(Err(_) | Ok(ModelEvent::Finished { .. }))) {
                self.settle().await;
            }
            let mut event = match next {
                Some(Ok(event)) => event,
                end => return end,
            };
            match &mut event {
                ModelEvent::NativeItemCaptured { item }
                    if is_claude_item(item, "keeper_fence")
                        || (item.backend == "native-keeper" && item.kind == "keeper_fence") =>
                {
                    self.settle().await;
                    // A failed commit invalidates this cut, never the running turn.
                    if !self.hot_durable {
                        continue;
                    }
                    item.payload["live"] = json!(self.handoff());
                }
                ModelEvent::ThinkingProgress { estimated_tokens } => {
                    let mut live = self.live_state.lock().expect("live_state");
                    live.enter_step(&self.ids.step);
                    live.thinking_tokens = (*estimated_tokens > 0).then_some(*estimated_tokens);
                    live.publish(&self.dispatcher);
                }
                ModelEvent::ToolCall { .. } | ModelEvent::Finished { .. } => {
                    let mut live = self.live_state.lock().expect("live_state");
                    if live.thinking_tokens.take().is_some() {
                        live.publish(&self.dispatcher);
                    }
                }
                ModelEvent::TextDelta { text } => self.show("text", text),
                ModelEvent::ReasoningDelta { text } if !text.is_empty() => self.show("reasoning", text),
                ModelEvent::ContextSnapshot { input_tokens } if *input_tokens > 0 => {
                    self.has_context_snapshot = true;
                    self.report_context(*input_tokens).await;
                }
                // Native bridges can report cumulative turn usage after per-request snapshots.
                ModelEvent::Usage { usage } if !self.has_context_snapshot => {
                    let tokens = harness_runtime::compute_handoff_input_usage(usage).total_input_tokens;
                    if tokens > 0 {
                        self.report_context(tokens).await;
                    }
                }
                _ => {}
            }
            return Some(Ok(event));
        }
    }

    /// Show a piece of the answer at once. Its commit does not hold it up.
    fn show(&mut self, kind: &str, text: &str) {
        let message_id = {
            let mut live = self.live_state.lock().expect("live_state");
            if kind == "text" {
                live.append_text(&self.ids.step, text);
            } else {
                live.enter_step(&self.ids.step);
                live.reasoning.push_str(text);
            }
            live.publish(&self.dispatcher);
            live.message_id.clone()
        };
        let part = json!({"message_id": message_id, "step_id": self.ids.step, "kind": kind, "text": text});
        self.queue("message.part", part);
    }

    /// The window handoff reads this event at the next tool call, so it is committed before the stream goes on.
    async fn report_context(&mut self, tokens: u64) {
        let (provider, model) = (&self.provider_id, &self.model_id);
        let sample = context_usage::usage_sample(provider, model, &self.window, Some(tokens), "reported_canonical");
        self.queue("context.usage", sample);
        self.settle().await;
    }

    fn queue(&mut self, kind: &'static str, payload: Value) {
        let failed = self.unsettled.get_or_insert_with(Default::default).clone();
        let note = move |failed: &FailedWrite, error: String| {
            failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert((kind, error));
        };
        let done = failed.clone();
        let queued = persistence::queue_event(
            &self.dispatcher,
            &self.ids.session,
            kind,
            &self.ids.run,
            payload,
            move |result| {
                if let Err(error) = result {
                    note(&done, error.to_string());
                }
            },
        );
        if let Err(error) = queued {
            note(&failed, error.to_string());
        }
    }

    /// Wait until the queued writes are committed, and record a failed one.
    async fn settle(&mut self) {
        if self.unsettled.is_none() {
            return;
        }
        let flushed = persistence::flush_queued_events(&self.dispatcher).await;
        if let Some((kind, error)) = self.take_failed_write(flushed) {
            persistence::record_stream_error(&self.dispatcher, &self.ids.session, &self.ids.run, kind, error).await;
        }
    }

    fn take_failed_write(&mut self, flushed: Result<()>) -> Option<(&'static str, String)> {
        let failed = self.unsettled.take()?.lock().unwrap_or_else(|e| e.into_inner()).take();
        let failed = failed.or_else(|| flushed.err().map(|error| ("message.part", error.to_string())))?;
        self.hot_durable = false;
        self.live_state.lock().expect("live state").hot_persist_failed = true;
        Some(failed)
    }

    fn handoff(&self) -> LiveHandoff {
        LiveHandoff {
            state: self.live_state.lock().unwrap().clone(),
            step: self.ids.step.clone(),
            session: self.ids.session.clone(),
            run: self.ids.run.clone(),
            provider: self.provider_id.clone(),
            model: self.model_id.clone(),
            window: self.window.tokens,
            source: self.window.source.clone(),
            physical: self.window.physical,
            clamped: self.window.clamped,
            sampled: self.has_context_snapshot,
        }
    }
}

/// A cancelled turn drops its stream. What it already showed is committed before the turn writes its end.
impl Drop for LiveBridgeStream {
    fn drop(&mut self) {
        if self.unsettled.is_none() {
            return;
        }
        let flushed = self.dispatcher.flush_stream_parts();
        if let Some((kind, error)) = self.take_failed_write(flushed) {
            record_runtime_error(&self.dispatcher, &self.ids.session, Some(&self.ids.run), kind, &error);
        }
    }
}

impl BackendStreamAdapter {
    pub(super) fn into_stream(self) -> ModelStream {
        let events =
            futures_util::stream::unfold(self, |mut this| async move { Some((this.next_event().await?, this)) });
        Box::pin(events.fuse())
    }

    async fn next_event(&mut self) -> Option<StreamItem> {
        loop {
            let event = match self.inner.next().await {
                Some(Ok(event)) => event,
                Some(Err(error)) => return Some(Err(error)),
                None => {
                    // Claude can report its session id only in the last event of a turn.
                    if let Some(native_ref) = (self.resume_ref_of)("") {
                        self.save_native_ref(native_ref).await;
                    }
                    return None;
                }
            };
            match event {
                // The CLI already ran its MCP tools through SessionToolRunner. The actor must not run them again.
                BackendEvent::Model(ModelEvent::ToolCall { .. }) | BackendEvent::StateChanged { .. } => {}
                BackendEvent::Model(event) => {
                    if let Some(item) = self.on_model_event(event).await {
                        return Some(item);
                    }
                }
                BackendEvent::Warning { message } => self.warn(warning_payload(&message)).await,
                BackendEvent::CheckpointCaptured { backend_checkpoint_ref } => {
                    self.on_checkpoint(&backend_checkpoint_ref).await;
                }
            }
        }
    }

    /// The event for the actor, or none for a fence that a failed write makes useless.
    async fn on_model_event(&mut self, mut event: ModelEvent) -> Option<StreamItem> {
        match &mut event {
            ModelEvent::NativeItemCaptured { item } if is_claude_item(item, "keeper_fence") => {
                if !self.checkpoints_committed {
                    return None;
                }
                item.payload["adapter"] = json!(AdapterHandoff {
                    expected: self.expected_resume_ref.clone(),
                    persisted: self.persisted_ref.clone(),
                    warned: self.warned_divergence,
                    ack: self.pending_context_ack,
                    kind: self.checkpoint_sink.as_ref().map(|s| s.backend_kind.clone()),
                });
            }
            ModelEvent::NativeItemCaptured { item } if is_claude_item(item, "window_handoff") => {
                self.expected_resume_ref = item.payload["session_id"].as_str().map(str::to_owned);
                self.persisted_ref = self.expected_resume_ref.clone();
                // The transaction that opened the new window already acknowledged the context.
                self.pending_context_ack = None;
            }
            ModelEvent::Finished { .. } => {
                if let (Some(seq), Some(sink)) = (self.pending_context_ack.take(), &self.checkpoint_sink) {
                    if let Err(error) = sink.acknowledge_context(seq).await {
                        return Some(Err(checkpoints::store_error(error)));
                    }
                }
            }
            _ => {}
        }
        Some(Ok(event))
    }

    /// Save the native reference, and say so when the backend opened a new conversation on its own.
    async fn on_checkpoint(&mut self, raw_ref: &str) {
        if let Some(sink) = &self.checkpoint_sink {
            if let Err(error) = sink.save_anchor(raw_ref, &self.run_id).await {
                self.checkpoints_committed = false;
                eprintln!("anchor persistence failed: {error}");
            }
        }
        let Some(native_ref) = (self.resume_ref_of)(raw_ref) else { return };
        let lost =
            self.expected_resume_ref.clone().filter(|expected| !self.warned_divergence && *expected != native_ref);
        if let Some(expected) = lost {
            self.warned_divergence = true;
            self.warn(json!({
                "code": "BACKEND_CONTEXT_RESET",
                "message": format!(
                    "BACKEND_CONTEXT_RESET: the native session {expected} was expected, but the backend uses {native_ref}; it cannot see the earlier conversation (this was not taken for a new session)."
                ),
                "expected_session_ref": expected,
                "observed_session_ref": native_ref,
            }))
            .await;
        }
        self.save_native_ref(native_ref).await;
    }

    async fn save_native_ref(&mut self, native_ref: String) {
        if self.persisted_ref.as_deref() == Some(native_ref.as_str()) {
            return;
        }
        if let Some(sink) = &self.checkpoint_sink {
            if !sink.save_native_ref(&native_ref, &self.run_id).await {
                self.checkpoints_committed = false;
                return;
            }
        }
        self.persisted_ref = Some(native_ref);
    }

    async fn warn(&mut self, payload: Value) {
        persistence::observe_stream_event(
            &self.dispatcher,
            &self.session_id,
            "provider.warning",
            &self.run_id,
            payload,
        )
        .await;
    }
}

#[cfg(test)]
pub(super) mod tests;

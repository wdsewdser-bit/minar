//! Live turn updates and native backend stream adapters.

use super::*;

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
        }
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
    hot_durable: bool,
    part_failure: Option<Arc<Mutex<Option<String>>>>,
    pending_event: Option<tokio::task::JoinHandle<(ModelEvent, bool)>>,
    stream_open: Arc<AtomicBool>,
}

/// Turns the events of a native CLI backend (Claude, AGY) into model events.
pub(super) struct AgyModelStreamAdapter {
    pub inner: BackendStream,
    pub dispatcher: Dispatcher,
    pub session_id: String,
    pub run_id: String,
    /// The native reference this step resumes. Another one in its events means that the backend lost the history.
    pub expected_resume_ref: Option<String>,
    /// From the reference in a checkpoint event to the one a later turn can resume.
    pub resume_ref_of: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    pub checkpoint_sink: Option<BackendCheckpointSink>,
    pub persisted_ref: Option<String>,
    pub warned_divergence: bool,
    pub checkpoints_committed: bool,
    pub pending_context_ack: Option<u64>,
}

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
            part_failure: None,
            pending_event: None,
            stream_open: Arc::new(AtomicBool::new(true)),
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

impl Stream for LiveBridgeStream {
    type Item = std::result::Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.pending_event.is_some() {
            return self.poll_persisted(cx);
        }
        let poll = Pin::new(&mut self.inner).poll_next(cx);
        if matches!(poll, Poll::Ready(None | Some(Err(_) | Ok(ModelEvent::Finished { .. })))) {
            self.flush_parts();
        }
        if let Poll::Ready(Some(Ok(mut event))) = poll {
            if let ModelEvent::NativeItemCaptured { item } = &mut event {
                if matches!(item.backend.as_str(), "claude-bridge" | "native-keeper") && item.kind == "keeper_fence" {
                    // A failed commit invalidates this cut, never the running turn.
                    self.flush_parts();
                    if !self.hot_durable {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                    item.payload["live"] = json!(self.handoff());
                }
            }
            let context_tokens = match &event {
                ModelEvent::ContextSnapshot { input_tokens } if *input_tokens > 0 => {
                    self.has_context_snapshot = true;
                    Some(*input_tokens)
                }
                // Native bridges can report cumulative turn usage after per-request snapshots.
                ModelEvent::Usage { usage } if !self.has_context_snapshot => {
                    Some(harness_runtime::compute_handoff_input_usage(usage).total_input_tokens)
                }
                _ => None,
            };
            let usage = context_tokens.filter(|tokens| *tokens > 0).map(|tokens|
                json!({"provider_id":self.provider_id,"model_id":self.model_id,"context_tokens":tokens,"context_window":self.window.tokens,"context_window_source":self.window.source,"physical_window":self.window.physical,"clamped":self.window.clamped,"used_percent":self.window.tokens.filter(|w|*w>0).map(|w|tokens as f64/w as f64*100.0),"source":"reported_canonical","observed_at_ms":auth::now_ms()})
            );
            if let ModelEvent::ThinkingProgress { estimated_tokens } = &event {
                let mut st = self.live_state.lock().expect("live_state");
                if st.last_step_id != self.ids.step {
                    st.last_step_id = self.ids.step.clone();
                    st.step_has_emitted = false;
                }
                st.thinking_tokens = (*estimated_tokens > 0).then_some(*estimated_tokens);
                st.rev += 1;
                let _ = self.dispatcher.append_live_with_meta(
                    &self.ids.session,
                    &st.message_id,
                    st.rev,
                    &st.text,
                    &st.reasoning,
                    st.thinking_tokens,
                    Some(auth::now_ms()),
                );
                return Poll::Ready(Some(Ok(event)));
            }
            if matches!(event, ModelEvent::ToolCall { .. } | ModelEvent::Finished { .. }) {
                let mut st = self.live_state.lock().expect("live_state");
                if st.thinking_tokens.take().is_some() {
                    st.rev += 1;
                    let _ = self.dispatcher.append_live_with_meta(
                        &self.ids.session,
                        &st.message_id,
                        st.rev,
                        &st.text,
                        &st.reasoning,
                        None,
                        Some(auth::now_ms()),
                    );
                }
            }
            let chunk = match &event {
                ModelEvent::TextDelta { text } => Some((text, false)),
                ModelEvent::ReasoningDelta { text } if !text.is_empty() => Some((text, true)),
                _ => None,
            };
            if let Some((text, reasoning)) = chunk {
                let payload = {
                    let mut st = self.live_state.lock().expect("live_state");
                    if st.last_step_id != self.ids.step {
                        st.last_step_id = self.ids.step.clone();
                        st.step_has_emitted = false;
                    }
                    if reasoning {
                        st.reasoning.push_str(text);
                    } else {
                        st.thinking_tokens = None;
                        if !st.step_has_emitted {
                            st.step_has_emitted = true;
                            if !st.text.is_empty() {
                                st.text.push('\n');
                            }
                        }
                        st.text.push_str(text);
                    }
                    st.rev += 1;
                    let _ = self.dispatcher.append_live_with_meta(
                        &self.ids.session,
                        &st.message_id,
                        st.rev,
                        &st.text,
                        &st.reasoning,
                        st.thinking_tokens,
                        Some(auth::now_ms()),
                    );
                    json!({"message_id":st.message_id,"step_id":self.ids.step,"kind":if reasoning{"reasoning"}else{"text"},"text":text})
                };
                // Admit synchronously to the same FIFO as tools and terminals,
                // but do not wait for a commit to deliver this delta.
                let failure = self.part_failure.get_or_insert_with(Default::default).clone();
                if let Err(error) = persistence::queue_message_part(
                    &self.dispatcher,
                    &self.ids.session,
                    &self.ids.run,
                    payload,
                    failure.clone(),
                ) {
                    *failure.lock().unwrap() = Some(error.to_string());
                }
                return Poll::Ready(Some(Ok(event)));
            }
            if usage.is_none() {
                return Poll::Ready(Some(Ok(event)));
            }
            let dispatcher = self.dispatcher.clone();
            let sid = self.ids.session.clone();
            let run = self.ids.run.clone();
            let stream_open = self.stream_open.clone();
            let at = auth::now_ms();
            self.pending_event = Some(tokio::task::spawn_blocking(move || {
                let mut committed = true;
                if let Some(usage) = usage {
                    committed &= persistence::append_stream_event(
                        &dispatcher,
                        &sid,
                        "context.usage",
                        &run,
                        usage,
                        at,
                        &stream_open,
                    );
                }
                (event, committed)
            }));
            return self.poll_persisted(cx);
        }
        poll
    }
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
            part_failure: None,
            pending_event: None,
            stream_open: Arc::new(AtomicBool::new(true)),
        }
    }

    /// The run of this stream and its live message.
    pub(super) fn live(&self) -> (String, Arc<Mutex<TurnLiveState>>) {
        (self.ids.run.clone(), Arc::clone(&self.live_state))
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

    fn flush_parts(&mut self) {
        let Some(failure) = self.part_failure.take() else { return };
        let flush = self.dispatcher.flush_stream_parts();
        let error =
            failure.lock().unwrap_or_else(|e| e.into_inner()).take().or_else(|| flush.err().map(|e| e.to_string()));
        if let Some(error) = error {
            self.hot_durable = false;
            self.live_state.lock().expect("live state").hot_persist_failed = true;
            record_runtime_error(&self.dispatcher, &self.ids.session, Some(&self.ids.run), "message.part", &error);
        }
    }

    fn poll_persisted(&mut self, cx: &mut Context<'_>) -> Poll<Option<std::result::Result<ModelEvent, ProviderError>>> {
        use std::future::Future;
        let job = self.pending_event.as_mut().expect("pending stream event");
        let event = std::task::ready!(Pin::new(job).poll(cx));
        self.pending_event = None;
        Poll::Ready(Some(
            event
                .map(|(e, committed)| {
                    self.hot_durable &= committed;
                    if !committed {
                        self.live_state.lock().expect("live state").hot_persist_failed = true;
                    }
                    e
                })
                .map_err(|error| ProviderError::Transport {
                    message: format!("live persistence task failed: {error}"),
                    retryable: false,
                }),
        ))
    }
}

impl Drop for LiveBridgeStream {
    fn drop(&mut self) {
        self.stream_open.store(false, Ordering::Release);
        self.flush_parts();
        if let Some(job) = &self.pending_event {
            job.abort();
        }
    }
}

impl AgyModelStreamAdapter {
    fn persist_native_ref(&mut self, native_ref: String) {
        if self.persisted_ref.as_deref() == Some(native_ref.as_str()) {
            return;
        }
        if let Some(ref sink) = self.checkpoint_sink {
            if !sink.persist(&native_ref, &self.run_id) {
                self.checkpoints_committed = false;
                return;
            }
        }
        self.persisted_ref = Some(native_ref);
    }

    /// 处理 CheckpointCaptured：持久化续接引用，并在后端另起新会话时明确告警。
    /// Handle CheckpointCaptured: persist the resume ref and warn on silent conversation resets.
    fn on_checkpoint(&mut self, raw_ref: &str) {
        if self.checkpoint_sink.as_ref().is_some_and(|s| s.backend_kind.starts_with("claude")) {
            if let Some(sink) = &self.checkpoint_sink {
                let key = format!("backend_anchor:{}:{}", self.session_id, self.run_id);
                let value = json!({"anchor": raw_ref}).to_string();
                if let Err(e) = sink.store.write_with(move |tx, _| {
                    tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (key,value))?; Ok(())
                }) { self.checkpoints_committed = false; eprintln!("anchor persistence failed: {e}"); }
            }
        }
        let Some(native_ref) = (self.resume_ref_of)(raw_ref) else {
            return;
        };
        if !self.warned_divergence {
            if let Some(expected) = self.expected_resume_ref.clone() {
                if expected != native_ref {
                    self.warned_divergence = true;
                    append_observed_event(
                        &self.dispatcher,
                        &self.session_id,
                        "provider.warning",
                        Some(&self.run_id),
                        json!({
                            "message": format!(
                                "BACKEND_CONTEXT_RESET: 期望续接的原生会话为 {expected}，后端实际使用 {native_ref}；此前对话历史对该后端不可见（未静默当作新会话）。"
                            ),
                            "expected_session_ref": expected,
                            "observed_session_ref": native_ref,
                        }),
                        None,
                        auth::now_ms(),
                    );
                }
            }
        }
        self.persist_native_ref(native_ref);
    }
}

impl Stream for AgyModelStreamAdapter {
    type Item = std::result::Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(ev))) => match ev {
                    // MCP 工具已在 agy CLI 回合内经 SessionToolRunner 执行；绝不再交给 SessionActor 重复执行。
                    BackendEvent::Model(ModelEvent::ToolCall { .. }) => continue,
                    BackendEvent::Model(mut m) => {
                        if let ModelEvent::NativeItemCaptured { item } = &mut m {
                            if item.backend == "claude-bridge" && item.kind == "keeper_fence" {
                                if !self.checkpoints_committed {
                                    continue;
                                }
                                item.payload["adapter"] = json!(AdapterHandoff {
                                    expected: self.expected_resume_ref.clone(),
                                    persisted: self.persisted_ref.clone(),
                                    warned: self.warned_divergence,
                                    ack: self.pending_context_ack,
                                    kind: self.checkpoint_sink.as_ref().map(|s| s.backend_kind.clone()),
                                });
                            }
                        }
                        if let ModelEvent::NativeItemCaptured { item } = &m {
                            if item.backend == "claude-bridge" && item.kind == "window_handoff" {
                                self.expected_resume_ref = item.payload["session_id"].as_str().map(str::to_owned);
                                self.persisted_ref = self.expected_resume_ref.clone();
                                self.pending_context_ack = None; // The candidate's transaction ACKed it.
                            }
                        }
                        if matches!(m, ModelEvent::Finished { .. }) {
                            if let (Some(seq), Some(sink)) =
                                (self.pending_context_ack.take(), self.checkpoint_sink.as_ref())
                            {
                                if let Err(error) =
                                    acknowledge_backend_context(&sink.store, &self.session_id, &sink.backend_kind, seq)
                                {
                                    return Poll::Ready(Some(Err(error)));
                                }
                            }
                        }
                        return Poll::Ready(Some(Ok(m)));
                    }
                    BackendEvent::Warning { message } => {
                        // 已明确携带 Squash 重建，不能再误报历史丢失 / An explicit Squash rebuild must not also report lost history.
                        if message.contains("REWIND_RECOVERED") {
                            self.expected_resume_ref = None;
                        }
                        append_observed_event(
                            &self.dispatcher,
                            &self.session_id,
                            "provider.warning",
                            Some(&self.run_id),
                            json!({ "message": message }),
                            None,
                            auth::now_ms(),
                        );
                        continue;
                    }
                    BackendEvent::StateChanged { .. } | BackendEvent::AgyUsage { .. } => continue,
                    BackendEvent::CheckpointCaptured { backend_checkpoint_ref } => {
                        self.on_checkpoint(&backend_checkpoint_ref);
                        continue;
                    }
                },
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(None) => {
                    // 流结束时补一次：claude 的会话 id 可能只在 turn_completed 事件里出现。
                    let tail_ref = (self.resume_ref_of)("");
                    if let Some(native_ref) = tail_ref {
                        self.persist_native_ref(native_ref);
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

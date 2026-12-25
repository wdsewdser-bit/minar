use super::*;

pub(crate) struct QueuedTurn {
    pub(super) input_id: InputId,
    pub(super) device_id: DeviceId,
    pub(super) request: TurnRequest,
    pub(super) deferred: Option<DeferredInput>,
    pub(super) reply: Reply<TurnOutcome>,
}

impl QueuedTurn {
    pub(super) fn steers(&self) -> bool {
        self.deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Steer)
    }

    /// Tells the host what became of its input, which starts no turn of its own.
    pub(crate) fn settle(self, disposition: InputDisposition) {
        if let Some(input) = self.deferred {
            let _ = input.disposition.send(disposition);
        }
    }
}

pub(super) struct StepFailure {
    pub(super) error: ProviderError,
    pub(super) text: String,
    pub(super) reasoning_text: String,
    pub(super) native_items: Vec<harness_types::NativeItem>,
    pub(super) had_calls: bool,
}

impl From<ProviderError> for StepFailure {
    fn from(error: ProviderError) -> Self {
        Self { error, text: String::new(), reasoning_text: String::new(), native_items: Vec::new(), had_calls: false }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct StepModelOutput {
    pub(super) native_items: Vec<harness_types::NativeItem>,
    pub(super) text: String,
    pub(super) final_window_text_start: usize,
    pub(super) reasoning_text: String,
    pub(super) tool_calls: Vec<CollectedToolCall>,
    pub(super) last_usage: Option<TokenUsage>,
    pub(super) observed_request_usage: bool,
    /// Cache reads of the first and the latest request, when the provider reports each request.
    #[serde(default)]
    pub(super) request_cache_reads: Option<(u64, u64)>,
    pub(super) finished_normally: bool,
    pub(super) batch_boundary_end: bool,
    /// Set when the provider stopped because it hit an output limit (max_tokens / length).
    #[serde(default)]
    pub(super) truncated: Option<String>,
    /// Set when the provider's safety classifier stopped the reply (refusal / content_filter).
    #[serde(default)]
    pub(super) safety_blocked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct CollectedToolCall {
    pub(super) call_id: CallId,
    pub(super) name: String,
    pub(super) input: Value,
}

pub(super) const TOOL_LOOP_FAILURE_LIMIT: usize = 8;
pub(super) const TOOL_LOOP_NUDGE_AT: usize = 3;
pub(super) const TOOL_LOOP_MAX_DIAGNOSES: usize = 3;
pub(super) const TOOL_LOOP_RECENT_FAILURES: usize = 5;
pub(super) const TOOL_LOOP_NUDGE: &str = "This tool call keeps failing with the same result. Do not retry it unchanged: change the arguments or switch to a different approach.";
pub(super) const TOOL_LOOP_DEFAULT_HINT: &str = "Repeated tool failures: read the error text carefully and change the arguments or approach instead of retrying unchanged.";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct FailedCallRecord {
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ToolFailureStreak {
    pub(super) name: String,
    pub(super) input: Value,
    pub(super) output: String,
    pub(super) same_call: usize,
    pub(super) same_error: usize,
    /// Diagnoses already spent on this streak.
    #[serde(default)]
    pub(super) diagnoses: usize,
    #[serde(default)]
    pub(super) recent: Vec<FailedCallRecord>,
}

pub(super) enum StreakAction {
    Continue,
    Nudge,
    Diagnose,
    Stop(String),
}

impl ToolFailureStreak {
    pub(super) fn observe(
        streak: &mut Option<Self>,
        call: &CollectedToolCall,
        result: &ToolExecResult,
    ) -> StreakAction {
        if !result.is_error {
            *streak = None;
            return StreakAction::Continue;
        }
        let mut same_call = 1;
        let mut same_error = 1;
        let (mut diagnoses, mut recent) = (0, Vec::new());
        if let Some(previous) = streak.take() {
            if previous.name == call.name && previous.input == call.input {
                same_call += previous.same_call;
            }
            if previous.output == result.output && !result.output.trim().is_empty() {
                same_error += previous.same_error;
            }
            diagnoses = previous.diagnoses;
            recent = previous.recent;
        }
        recent.push(FailedCallRecord {
            name: call.name.clone(),
            input: call.input.clone(),
            error: result.output.chars().take(600).collect(),
        });
        if recent.len() > TOOL_LOOP_RECENT_FAILURES {
            recent.remove(0);
        }
        let summary: String = result
            .output
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("(empty tool error)")
            .chars()
            .take(200)
            .collect();
        let at_limit = same_call >= TOOL_LOOP_FAILURE_LIMIT || same_error >= TOOL_LOOP_FAILURE_LIMIT;
        let mut action = StreakAction::Continue;
        if at_limit {
            if diagnoses >= TOOL_LOOP_MAX_DIAGNOSES {
                let cause =
                    if same_call >= TOOL_LOOP_FAILURE_LIMIT { "same call failed" } else { "same error repeated" };
                return StreakAction::Stop(format!(
                    "tool loop: {cause} {TOOL_LOOP_FAILURE_LIMIT} times after {diagnoses} diagnoses: {summary}"
                ));
            }
            diagnoses += 1;
            action = StreakAction::Diagnose;
        } else if same_call == TOOL_LOOP_NUDGE_AT || same_error == TOOL_LOOP_NUDGE_AT {
            action = StreakAction::Nudge;
        }
        *streak = Some(Self {
            name: call.name.clone(),
            input: call.input.clone(),
            output: result.output.clone(),
            same_call,
            same_error,
            diagnoses,
            recent,
        });
        action
    }

    /// After a "progressing" verdict: restart the repeat counters, keep the ceiling counters.
    pub(super) fn reset_after_diagnosis(&mut self) {
        self.same_call = 0;
        self.same_error = 0;
        self.output.clear();
    }

    pub(super) fn diagnosis_prompt(&self) -> String {
        let mut prompt = String::from("The same tool call or error keeps repeating. Failed calls, oldest first:\n");
        for (index, failure) in self.recent.iter().enumerate() {
            prompt.push_str(&format!(
                "\n#{} tool={} input={}\nerror: {}\n",
                index + 1,
                failure.name,
                failure.input,
                failure.error
            ));
        }
        prompt
    }
}

/// (is_loop, one-sentence hint/reason). Unparseable text counts as "progressing".
pub(super) fn parse_tool_loop_diagnosis(text: &str) -> (bool, String) {
    let mut is_loop = false;
    let mut hint = String::new();
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("verdict:") {
            is_loop = rest.trim().starts_with("loop");
        } else if lower.starts_with("hint:") {
            hint = line["hint:".len()..].trim().to_owned();
        }
    }
    if hint.is_empty() {
        hint = TOOL_LOOP_DEFAULT_HINT.to_owned();
    }
    (is_loop, hint.chars().take(500).collect())
}

pub(super) struct CacheRequestObservation {
    pub(super) at: tokio::time::Instant,
    pub(super) read: u64,
    pub(super) write: u64,
    pub(super) input_tokens: u64,
    pub(super) from_step_usage: bool,
    pub(super) identity: Option<harness_types::NativeItem>,
}

pub(super) enum InFlightPhase {
    BeforeNextStep(CancellationToken),
    ShadowConsult(ResolvedModelTarget, JoinHandle<Result<String, ProviderError>>),
    DecidingEarlyStop(JoinHandle<(EarlyStopContext, EarlyStopDecision)>),
    DiagnosingToolLoop(JoinHandle<Result<String, ProviderError>>),
    RunningStep(JoinHandle<Result<StepModelOutput, StepFailure>>),
    RunningTools(JoinHandle<ToolBatch>),
}

pub(super) const DEFERRED_JOB_BATCH_BYTES: usize = 8 * 1024;
pub(super) const DEFERRED_JOB_NOTE_BYTES: usize = DEFERRED_JOB_BATCH_BYTES / 2;
pub(super) const DEFERRED_JOB_BATCH_ROWS: u32 = 32;
pub(super) const DEFERRED_JOB_NOTE_OVERHEAD: usize = 64;

pub(super) fn render_deferred_job(kind: &str, receipt: &str, payload: &Value) -> String {
    let id = payload["job_id"].as_str().unwrap_or(receipt);
    let status = payload["status"].as_str().unwrap_or("unknown");
    let mut text = format!("后台作业 {id} ({kind}) · {status}");
    for key in ["command", "summary", "error", "output"] {
        if let Some(value) = payload[key].as_str() {
            text.push_str(&format!("\n{key}: {value}"));
        }
    }
    for key in ["exit_code", "port"] {
        if let Some(value) = payload[key].as_i64() {
            text.push_str(&format!("\n{key}: {value}"));
        }
    }
    let output_access = (kind == "job.bridge"
        && payload["output_refs"].as_array().is_some_and(|refs| !refs.is_empty()))
    .then(|| format!("\njob(action: wait, job_id: {id}) returns full output"));
    if text.len() + DEFERRED_JOB_NOTE_OVERHEAD + output_access.as_ref().map_or(0, String::len) > DEFERRED_JOB_NOTE_BYTES
    {
        let original = match (kind, output_access) {
            (_, Some(access)) => access,
            ("job.subagent", None) => format!("可在子代理 {id} 的会话记录中查看原结果"),
            _ => format!("可查作业 {id} 的原始通知记录（回执 {receipt}）"),
        };
        let truncated = format!("\n[结果已截断；{}]", original.trim());
        let mut end =
            DEFERRED_JOB_NOTE_BYTES.saturating_sub(DEFERRED_JOB_NOTE_OVERHEAD + truncated.len()).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(&truncated);
    } else if let Some(access) = output_access {
        text.push_str(&access);
    }
    text
}

// The two structs deliberately share a field list: adding live progress to ActiveTurn
// must not silently omit it from a same-step handoff. Channels/handles stay process local.
macro_rules! active_turn {
    ($($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)?) => {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        pub(super) struct ActiveProgress { $( $(#[$attr])* pub(super) $field: $ty, )* }

        pub(super) struct ActiveTurn {
            $( pub(super) $field: $ty, )*
            pub(super) fence: FenceSlot,
            pub(super) native_arm: Option<u64>,
            /// The turn has asked for a deployment. The step of its command line client ends, so that the next one can say
            /// what became of it.
            pub(super) step_ends_for_deployment: bool,
            pub(super) pending_verdict: Option<String>,
            pub(super) input_control: Arc<crate::TurnInputControl>,
            pub(super) cancel_deadline: Option<tokio::time::Instant>,
            pub(super) interrupted_text: String,
            pub(super) dispatching: Option<(Arc<crate::StepDispatch>, Vec<RejectionError>)>,
            pub(super) reply: Option<Reply<TurnOutcome>>,
            pub(super) cancel: CancellationToken,
            pub(super) phase: InFlightPhase,
            pub(super) cache_observations: Option<mpsc::Receiver<CacheRequestObservation>>,
            pub(super) context_sample: Arc<std::sync::atomic::AtomicU64>,
            /// Last non-zero per-request provider sample of an earlier step this window (survives the per-step reset).
            pub(super) last_reported_sample: u64,
        }
        impl ActiveTurn {
            pub(super) fn progress(&self) -> ActiveProgress {
                ActiveProgress { $( $field: self.$field.clone(), )* }
            }

            /// The turn goes on in another window. A later failed step would report the sizes measured in the old one.
            pub(super) fn forget_window_samples(&mut self) {
                self.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
                self.last_reported_sample = 0;
                self.last_assembled = None;
                self.prepared_input_estimate = None;
            }

            pub(super) fn estimated_prepared_input_tokens(&self) -> Option<u64> {
                self.prepared_input_estimate.or_else(|| {
                    self.last_assembled.as_ref().map(|ctx| ctx.budget.total_tokens)
                })
            }
        }
        impl ActiveProgress {
            pub(super) fn attach(self, phase: InFlightPhase, fence: FenceSlot, input_control: Arc<crate::TurnInputControl>,
                cancel: CancellationToken, context_sample: Arc<std::sync::atomic::AtomicU64>,
                observations: mpsc::Receiver<CacheRequestObservation>,
                reply: Reply<TurnOutcome>) -> ActiveTurn {
                ActiveTurn { $( $field: self.$field, )* phase, fence, native_arm: None, step_ends_for_deployment: false, pending_verdict: None, input_control, cancel, context_sample, last_reported_sample: 0,
                    cache_observations: Some(observations), reply: Some(reply), dispatching: None, cancel_deadline: None, interrupted_text: String::new() }
            }
        }
    }
}
active_turn! {
    run_id: RunId,
    request: TurnRequest,
    deferred_job_receipts: Option<(MessageId, Vec<String>)>,
    tool_boundary: bool,
    closed_for_steer: bool,
    provider_failed: bool,
    /// The provider failed for a reason that can pass, like a lost connection.
    #[serde(default)]
    failure_can_pass: bool,
    quota_recovery_scheduled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    truncation: Option<String>,
    #[serde(default)]
    auto_continues: u32,
    #[serde(default)]
    safety_retries: u32,
    messages: Vec<Message>,
    assistant_text: String,
    final_assistant_text: String,
    reasoning_text: String,
    last_usage: Option<TokenUsage>,
    rollovers: u64,
    stalled_windows: u64,
    window_start_changes: usize,
    window_start_notes: u64,
    note_only_without_rollover: bool,
    last_assembled: Option<AssembledContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared_input_estimate: Option<u64>,
    pre_request_handoff_decision: Option<HandoffDecision>,
    steps_executed: usize,
    applied_file_changes: usize,
    explicit_squash_requested: bool,
    preflight_status: Option<PreflightCompileStatus>,
    step_provider_id: ProviderId,
    step_model_id: String,
    step_ran_with_once: bool,
    step_routing_mode: RoutingMode,
    reverted_in_turn: bool,
    reverted_tier_name: Option<String>,
    #[serde(default)]
    shadowed_target: Option<ResolvedModelTarget>,
    last_executed_target: Option<ResolvedModelTarget>,
    override_outcomes: Vec<OverrideOutcome>,
    slump_escalations: Vec<SlumpEscalation>,
    cache_downgrades: Vec<CacheDowngradeEvent>,
    warnings: Vec<EphemeralNotification>,
    rejections: Vec<RejectionError>,
    tool_outputs: Vec<ToolOutputRecord>,
    tool_failure_streak: Option<ToolFailureStreak>,
    events: Vec<PersistentEvent>,
    slump_borrowed: bool,
    slump_fallback_used: bool,
    early_stop_resumed: bool,
}

pub(super) struct CacheProbe {
    pub(super) started: tokio::time::Instant,
    pub(super) claude: bool,
    pub(super) invalidated: bool,
    pub(super) cancel: CancellationToken,
    pub(super) result: BoxFuture<Result<crate::cache_keepalive::Probe, ProviderError>>,
}

pub(super) struct SessionActor<B, T> {
    pub(super) session_id: SessionId,
    pub(super) state: SessionActorState,
    pub(super) features: HarnessFeatures,
    pub(super) behavior_gate: Option<Arc<std::sync::Mutex<crate::behavior_gate::BehaviorGate>>>,
    pub(super) tier_router: TierRouter,
    pub(super) slump_guard: SlumpGuard,
    pub(super) estimated_window_tokens: u64,
    pub(super) last_canonical_input_usage: Option<HandoffInputUsage>,
    pub(super) window_usage_source: WindowUsageSource,
    pub(super) max_steps_per_turn: usize,
    pub(super) auto_continue_on_truncation: bool,
    pub(super) auto_retry_safety_block: bool,
    pub(super) in_turn_rollover_limit: Option<u64>,
    pub(super) max_pending_turns: usize,
    pub(super) backend: Arc<B>,
    pub(super) tools: Arc<T>,
    pub(super) store: Arc<Store>,
    pub(super) workspace_id: Option<WorkspaceId>,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) tower_engine: Option<TowerEngine>,
    pub(super) window_messages: Vec<Message>,
    pub(super) checkpoints: Vec<CheckpointEntry>,
    pub(super) active_checkpoint: Option<CheckpointEntry>,
    pub(super) tx_start_checkpoint: Option<CheckpointEntry>,
    pub(super) exploration_basis_checkpoint: Option<CheckpointEntry>,
    pub(super) cumulative_tx_exploration_tokens: u64,
    pub(super) cumulative_tx_thinking_tokens: u64,
    pub(super) last_assembled: Option<AssembledContext>,
    pub(super) last_file_change_cut: u64,
    pub(super) last_cache_activity_ms: Option<i64>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) shutdown_status: watch::Sender<Option<Result<(), RuntimeError>>>,
    pub(super) pending_turns: VecDeque<QueuedTurn>,
    /// Session-level count of consecutive safety-block retries; reset by each user (non-notification) turn.
    pub(super) safety_retry_count: u32,
    /// A window switch was armed after a bridge safety block and has not committed yet.
    pub(super) safety_switch_pending: bool,
    /// This user message already moved to a new native window once because of a safety block.
    pub(super) safety_window_switched: bool,
    pub(super) preparing: Option<(QueuedTurn, oneshot::Receiver<TurnRequest>)>,
    pub(super) active_turn: Option<ActiveTurn>,
    pub(super) hot_cache_preserved: bool,
    pub(super) completed_turns: u64,
    pub(super) next_run_seq: u64,
    pub(super) next_input_seq: u64,
    pub(super) next_msg_seq: u64,
    pub(super) next_step_routing_mode: RoutingMode,
    pub(super) pending_once_override: Option<ModelSelector>,
    pub(super) tier_history: harness_types::auto_tier::TierHistory,
    pub(super) auto_slump_protection: u8,
    pub(super) pending_slump: bool,
    pub(super) cache_keeper: crate::cache_keepalive::Keeper,
    /// Shared with the running step, because a prompt can be megabytes.
    pub(super) cache_request: Option<(Arc<PreparedRequest>, tokio::time::Instant)>,
    pub(super) pending_cache_request:
        Option<(Arc<PreparedRequest>, tokio::time::Instant, Option<crate::cache_keepalive::Policy>)>,
    pub(super) cache_policy: Option<crate::cache_keepalive::Policy>,
    pub(super) cache_probe: Option<CacheProbe>,
    pub(super) job_wake: Arc<Notify>,
    pub(super) idle_wake_tx: Option<mpsc::Sender<()>>,
    pub(super) busy_wake_tx: Option<mpsc::Sender<()>>,
    /// A wake was consumed while a turn ran; repeat it once the turn ends.
    pub(super) job_wake_deferred: bool,
}

impl ActiveTurn {
    /// A turn that has done nothing yet.
    pub(super) fn new(
        run_id: RunId,
        request: TurnRequest,
        reply: Reply<TurnOutcome>,
        target: ResolvedModelTarget,
    ) -> Self {
        let cancel = CancellationToken::new();
        Self {
            run_id,
            explicit_squash_requested: request.explicit_squash_requested,
            request,
            reply: Some(reply),
            phase: InFlightPhase::BeforeNextStep(cancel.clone()),
            cancel,
            step_provider_id: target.provider_id,
            step_model_id: target.model_id,
            step_routing_mode: RoutingMode::InPlace,
            step_ran_with_once: false,
            steps_executed: 0,
            deferred_job_receipts: None,
            messages: Vec::new(),
            events: Vec::new(),
            override_outcomes: Vec::new(),
            slump_borrowed: false,
            safety_retries: 0,
            applied_file_changes: 0,
            window_start_changes: 0,
            window_start_notes: 0,
            fence: FenceSlot::default(),
            native_arm: None,
            step_ends_for_deployment: false,
            pending_verdict: None,
            tool_boundary: false,
            input_control: Default::default(),
            end_reason: None,
            truncation: None,
            auto_continues: 0,
            cancel_deadline: None,
            interrupted_text: String::new(),
            closed_for_steer: false,
            dispatching: None,
            provider_failed: false,
            failure_can_pass: false,
            quota_recovery_scheduled: false,
            cache_observations: None,
            assistant_text: String::new(),
            final_assistant_text: String::new(),
            reasoning_text: String::new(),
            last_usage: None,
            context_sample: Default::default(),
            last_reported_sample: 0,
            rollovers: 0,
            stalled_windows: 0,
            note_only_without_rollover: false,
            last_assembled: None,
            prepared_input_estimate: None,
            pre_request_handoff_decision: None,
            preflight_status: None,
            reverted_in_turn: false,
            reverted_tier_name: None,
            shadowed_target: None,
            last_executed_target: None,
            slump_escalations: Vec::new(),
            cache_downgrades: Vec::new(),
            warnings: Vec::new(),
            rejections: Vec::new(),
            tool_outputs: Vec::new(),
            tool_failure_streak: None,
            slump_fallback_used: false,
            early_stop_resumed: false,
        }
    }

    /// The next request goes to `target`. The record of the start names the model of the first request.
    pub(super) fn route_to(&mut self, target: &ResolvedModelTarget) {
        self.last_executed_target = Some(target.clone());
        self.step_provider_id = target.provider_id.clone();
        self.step_model_id = target.model_id.clone();
        if self.steps_executed > 0 {
            return;
        }
        let started = self.events.iter_mut().find(|event| matches!(event, PersistentEvent::RunStarted { .. }));
        if let Some(PersistentEvent::RunStarted { tier, backend, model, thinking, .. }) = started {
            *tier = target.tier;
            *backend = target.provider_id.0.clone();
            *model = target.model_id.clone();
            *thinking = target.thinking;
        }
    }

    /// Books a change of the model for the rest of the turn.
    pub(super) fn note_override(&mut self, outcome: OverrideOutcome) {
        if outcome.previous != outcome.active {
            self.events.push(outcome.event.clone());
        }
        self.shadowed_target = None;
        self.override_outcomes.push(outcome);
    }

    /// Tells the user now and keeps it in the history of the session.
    pub(super) fn warn(&mut self, code: &str, message: String) {
        self.events.push(PersistentEvent::ProviderWarning { code: code.to_owned(), message: message.clone() });
        self.notify(code, message);
    }

    /// Tells the user now, and only now.
    pub(super) fn notify(&mut self, code: &str, message: String) {
        self.warnings.push(EphemeralNotification::ServerWarning { code: code.to_owned(), message });
    }

    /// Reports events that a transaction has already stored.
    pub(super) fn add_stored_events(&mut self, events: Vec<(u64, PersistentEvent)>) {
        self.events.extend(events.into_iter().map(|(_, event)| event));
    }

    /// The size of the window as a single request measured it, 0 without a measurement. A step that failed may have
    /// ended before its request was counted. Then the step before it counts.
    pub(super) fn window_sample(&self, status: RunStatus) -> u64 {
        match self.context_sample.load(std::sync::atomic::Ordering::Relaxed) {
            0 if status != RunStatus::Succeeded => self.last_reported_sample,
            sample => sample,
        }
    }

    /// Books the end of a temporary override.
    pub(super) fn note_tier_revert(&mut self, revert: TierRevertOutcome) {
        if revert.reverted {
            self.reverted_in_turn = true;
            self.reverted_tier_name = Some(format!("{:?}", revert.to.tier).to_lowercase());
        }
        self.events.extend(revert.event);
    }
}

/// Aborts the wrapped task when dropped, so cancelling a batch also stops its in-flight call.
pub(super) struct AbortOnDrop<T>(pub(super) JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) enum InFlightDone {
    ParkedCancelled,
    EarlyStop(EarlyStopContext, EarlyStopDecision),
    EarlyStopPanicked,
    ShadowConsult(ResolvedModelTarget, Result<String, ProviderError>),
    ToolLoopDiagnosis(Result<String, ProviderError>),
    Step(Result<StepModelOutput, StepFailure>),
    Tools(ToolBatch),
    ToolsPanicked(String),
}

pub(super) fn reply_closed_to_command(cmd: ActorCommand) {
    reply_error_to_command(cmd, RuntimeError::ActorClosed);
}

pub(super) fn reply_error_to_command(cmd: ActorCommand, error: RuntimeError) {
    match cmd {
        ActorCommand::SubmitTurn { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::SetEffort { reply, .. } | ActorCommand::UpdateBaseline { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::UpdateFeatures { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::CancelActiveTurn { reply }
        | ActorCommand::CancelRun { reply, .. }
        | ActorCommand::WithdrawQueuedInput { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::RefreshTierBindings { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Revert { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::CompactRewindCutoff { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Compact { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::TogglePin { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::BridgeHandoff { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::RecordNote { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::DeleteNote { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::ContextSnapshot { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Snapshot { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::DropReadReports { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::ReadyForJobWake { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Hot(command) => command.closed(),
        // Shutdown observes the shared convergence status, not this acknowledgement.
        ActorCommand::Shutdown { reply } => {
            drop(reply);
        }
    }
}

//! Attach a fenced Claude stream or a native API turn between steps; never replay a request.
use super::*;
use std::sync::{atomic::Ordering, Mutex};

/// Return true only if the canonical schema needs re-hashing. deploy_hot is a
/// host capability; a retained epoch cannot grant it to an unmanaged brain.
pub(super) fn apply_deploy_catalog(schema: &mut Value, target: Option<&Value>) -> bool {
    let Some(tools) = schema["tools"].as_array_mut() else {
        return false;
    };
    let at = tools.iter().position(|v| v["name"] == "deploy_hot");
    match (at, target) {
        (Some(at), Some(tool)) if &tools[at] != tool => tools[at] = tool.clone(),
        (None, Some(tool)) => tools.push(tool.clone()),
        (Some(at), None) => {
            tools.remove(at);
        }
        _ => return false,
    }
    true
}

/// Surface the outcome of the native meter's ordinary final WAL write to the
/// handoff fence. A failed write disallows a switch, not the user's turn.
pub(super) struct StepMeter {
    pub meter: harness_store::metering::RequestMeter,
    pub native_fence: Option<FenceSlot>,
}
impl std::ops::Deref for StepMeter {
    type Target = harness_store::metering::RequestMeter;
    fn deref(&self) -> &Self::Target {
        &self.meter
    }
}
impl std::ops::DerefMut for StepMeter {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.meter
    }
}
impl Drop for StepMeter {
    fn drop(&mut self) {
        if let Some(fence) = &self.native_fence {
            if self.meter.pause_at_fence().is_err() {
                fence.0.lock().expect("step fence").native_meter_failed = true;
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct FencedStep {
    pub identity: PreparedRequest,
    pub backend: Value,
    pub output: StepModelOutput,
    pub meter_usage: Option<TokenUsage>,
    pub partial: bool,
    pub actual_model: Option<String>,
    pub has_usage_checkpoints: bool,
}

pub(super) enum Disposition {
    Resume,
    Detach,
}

#[derive(Default)]
struct FenceState {
    native_meter_failed: bool,
    parked: Option<(u64, FencedStep, oneshot::Sender<Disposition>)>,
    released_through: Option<u64>,
}

#[derive(Clone, Default)]
pub(super) struct FenceSlot(Arc<Mutex<FenceState>>);
impl FenceSlot {
    pub fn park(&self, id: u64, step: FencedStep) -> oneshot::Receiver<Disposition> {
        let (tx, rx) = oneshot::channel();
        let mut state = self.0.lock().expect("step fence");
        if state.released_through.is_some_and(|seen| seen >= id) {
            let _ = tx.send(Disposition::Resume);
        } else {
            state.parked = Some((id, step, tx));
        }
        rx
    }

    fn snapshot(&self, id: u64) -> Option<FencedStep> {
        self.0
            .lock()
            .expect("step fence")
            .parked
            .as_ref()
            .filter(|(seq, _, _)| *seq == id)
            .map(|(_, snapshot, _)| snapshot.clone())
    }

    fn finish(&self, id: u64, outcome: Disposition) -> bool {
        let mut state = self.0.lock().expect("step fence");
        state.released_through = Some(state.released_through.map_or(id, |n| n.max(id)));
        if state.parked.as_ref().is_some_and(|(seq, _, _)| *seq == id) {
            let (_, _, tx) = state.parked.take().unwrap();
            tx.send(outcome).is_ok()
        } else {
            false
        }
    }
}

// Keep the existing Claude manifest wire shape. The native variant has no
// stream, request meter, request payload, or parser suffix.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum HandoffStep {
    Claude(FencedStep),
    BeforeNextStep { previous_step: StepId },
    // A distinct field deliberately fails decoding on releases that cannot
    // safely restore a native Persistent run.
    PersistentBoundary { persistent_previous_step: StepId },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActorHandoff {
    pub session_id: SessionId,
    pub backend: Value,
    progress: ActiveProgress,
    step: HandoffStep,
    // TurnRequest intentionally omits trusted notification fields in its wire form.
    notification_ids: Vec<String>,
    notification_route: Option<(String, String, String)>,
    input_state: crate::TurnInputState,
    sample: u64,
    baseline: ResolvedModelTarget,
    active: ResolvedModelTarget,
    override_duration: Option<OverrideDuration>,
    next_mode: RoutingMode,
    pending_once: Option<ModelSelector>,
    tier_history: harness_types::auto_tier::TierHistory,
    slump: SlumpGuard,
    auto_slump_protection: u8,
    pending_slump: bool,
    next_run_seq: u64,
    next_input_seq: u64,
    next_msg_seq: u64,
    job_wake_deferred: bool,
    tx_exploration: u64,
    tx_thinking: u64,
    exploration_basis: Option<CheckpointEntry>,
    behavior_gate: Option<crate::behavior_gate::HotGateState>,
    #[serde(default)]
    safety_retry_count: u32,
    #[serde(default)]
    safety_switch_pending: bool,
    #[serde(default)]
    safety_window_switched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_request: Option<(PreparedRequest, i64)>,
    #[serde(default)]
    explicit_model: bool,
    #[serde(default)]
    explicit_thinking: bool,
}

impl ActorHandoff {
    pub fn run_id(&self) -> &RunId {
        &self.progress.run_id
    }
    pub fn input_id(&self) -> Option<&str> {
        self.progress.request.input_id.as_deref()
    }
    /// The job notices this run was started for; empty for a user's own turn.
    pub fn notification_ids(&self) -> &[String] {
        &self.notification_ids
    }
    pub fn step_id(&self) -> &StepId {
        match &self.step {
            HandoffStep::Claude(step) => &step.identity.step_id,
            HandoffStep::BeforeNextStep { previous_step } => previous_step,
            HandoffStep::PersistentBoundary { persistent_previous_step } => persistent_previous_step,
        }
    }
    pub fn is_native_boundary(&self) -> bool {
        matches!(self.step, HandoffStep::BeforeNextStep { .. } | HandoffStep::PersistentBoundary { .. })
    }
    pub fn is_native_stream_fence(&self) -> bool {
        matches!(self.step, HandoffStep::Claude(_)) && self.backend.get("native").is_some()
    }
    pub fn mark_hot_persistent(&mut self) {
        if let HandoffStep::BeforeNextStep { previous_step } = &self.step {
            self.step = HandoffStep::PersistentBoundary { persistent_previous_step: previous_step.clone() };
        }
    }
    pub fn is_hot_persistent(&self) -> bool {
        matches!(self.step, HandoffStep::PersistentBoundary { .. })
    }
    pub fn new_input_control(&self) -> Arc<crate::TurnInputControl> {
        Arc::new(crate::TurnInputControl::from_fence(self.input_state))
    }
}

pub(super) enum HotCommand {
    Snapshot(
        u64,
        oneshot::Sender<Result<Option<ActorHandoff>, RuntimeError>>,
    ),
    ArmNative(u64, oneshot::Sender<Result<Option<RunId>, RuntimeError>>),
    NativeParked(u64, oneshot::Sender<Result<Option<RunId>, RuntimeError>>),
    Release(
        u64,
        Option<String>,
        oneshot::Sender<Result<(), RuntimeError>>,
    ),
    Detach(u64, oneshot::Sender<Result<(), RuntimeError>>),
    FinishForHotContinue(u64, oneshot::Sender<Result<(), RuntimeError>>),
    Attach(
        ActorHandoff,
        AttachPoint,
        CancellationToken,
        Arc<crate::TurnInputControl>,
        oneshot::Sender<Result<TurnReply, RuntimeError>>,
    ),
}

pub(super) enum AttachPoint {
    Claude(ModelStream),
    Native(u64),
}

impl HotCommand {
    pub(super) fn closed(self) {
        match self {
            Self::Snapshot(_, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
            Self::ArmNative(_, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
            Self::NativeParked(_, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
            Self::Release(_, _, tx) | Self::Detach(_, tx) | Self::FinishForHotContinue(_, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
            Self::Attach(_, _, _, _, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
        }
    }
}

impl SessionActorHandle {
    async fn hot_cmd<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, RuntimeError>>) -> HotCommand,
    ) -> Result<T, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Hot(Box::new(build(tx))))
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    pub async fn hot_snapshot(&self, deploy_id: u64) -> Result<Option<ActorHandoff>, RuntimeError> {
        self.hot_cmd(|tx| HotCommand::Snapshot(deploy_id, tx)).await
    }

    pub async fn hot_arm_native(&self, deploy_id: u64) -> Result<Option<RunId>, RuntimeError> {
        self.hot_cmd(|tx| HotCommand::ArmNative(deploy_id, tx))
            .await
    }

    pub async fn hot_native_parked(&self, deploy_id: u64) -> Result<bool, RuntimeError> {
        Ok(self.hot_native_parked_run(deploy_id).await?.is_some())
    }

    pub async fn hot_native_parked_run(&self, deploy_id: u64) -> Result<Option<RunId>, RuntimeError> {
        self.hot_cmd(|tx| HotCommand::NativeParked(deploy_id, tx)).await
    }

    pub async fn hot_release_with_verdict(
        &self,
        deploy_id: u64,
        verdict: Option<String>,
    ) -> Result<(), RuntimeError> {
        self.hot_cmd(|tx| HotCommand::Release(deploy_id, verdict, tx))
            .await
    }

    pub async fn hot_release(&self, deploy_id: u64) -> Result<(), RuntimeError> {
        self.hot_release_with_verdict(deploy_id, None).await
    }

    pub async fn hot_finish_for_continue(&self, deploy_id: u64) -> Result<(), RuntimeError> {
        self.hot_cmd(|tx| HotCommand::FinishForHotContinue(deploy_id, tx)).await
    }

    pub async fn hot_detach(&self, deploy_id: u64) -> Result<(), RuntimeError> {
        self.hot_cmd(|tx| HotCommand::Detach(deploy_id, tx)).await
    }

    pub async fn hot_attach(
        &self,
        state: ActorHandoff,
        stream: ModelStream,
        cancel: CancellationToken,
        control: Arc<crate::TurnInputControl>,
    ) -> Result<TurnReply, RuntimeError> {
        self.hot_cmd(|tx| {
            HotCommand::Attach(state, AttachPoint::Claude(stream), cancel, control, tx)
        })
        .await
    }
}

impl SessionActorHandle {
    /// Installs but does not launch the next step. GO/readiness, not the
    /// construction of a replacement actor, releases the first SSE request.
    pub async fn hot_attach_native(
        &self,
        deploy_id: u64,
        state: ActorHandoff,
        cancel: CancellationToken,
        control: Arc<crate::TurnInputControl>,
    ) -> Result<TurnReply, RuntimeError> {
        self.hot_cmd(|tx| {
            HotCommand::Attach(state, AttachPoint::Native(deploy_id), cancel, control, tx)
        })
        .await
    }
}

impl<B: RuntimeBackend, T: ToolRunner> SessionActor<B, T> {
    fn fenced_snapshot(&mut self, id: u64) -> Result<Option<ActorHandoff>, RuntimeError> {
        if self.preparing.is_some() || !self.pending_turns.is_empty() || self.cache_probe.is_some()
        {
            return Err(RuntimeError::SessionBusy);
        }
        let Some(turn) = self.active_turn.as_mut() else {
            return Ok(None);
        };
        let (step, backend) = if turn.native_arm == Some(id)
            && matches!(turn.phase, InFlightPhase::BeforeNextStep(_))
        {
            if turn.fence.0.lock().expect("step fence").native_meter_failed {
                return Err(RuntimeError::InvalidArgument(
                    "native usage was not persisted".into(),
                ));
            }
            (
                HandoffStep::BeforeNextStep {
                    previous_step: StepId(format!(
                        "{}-step-{}",
                        turn.run_id.0, turn.steps_executed
                    )),
                },
                Value::Null,
            )
        } else if let Some(mut step) = turn.fence.snapshot(id) {
            let backend = std::mem::take(&mut step.backend);
            (HandoffStep::Claude(step), backend)
        } else {
            return Err(RuntimeError::SessionBusy);
        };
        if turn.cancel.is_cancelled() || turn.end_reason.is_some() || turn.dispatching.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        let input_state = turn
            .input_control
            .fenced_state()
            .ok_or(RuntimeError::SessionBusy)?;
        if input_state.waiting || input_state.steer || input_state.hard_stopped {
            return Err(RuntimeError::SessionBusy);
        }
        Ok(Some(ActorHandoff {
            session_id: self.session_id.clone(),
            backend,
            notification_ids: turn.request.job_notification_ids.clone(),
            notification_route: turn.request.job_notification_route.clone(),
            progress: turn.progress(),
            step,
            input_state,
            sample: turn.context_sample.load(Ordering::Relaxed),
            baseline: self.tier_router.baseline().clone(),
            active: self.tier_router.active().clone(),
            override_duration: self.tier_router.active_override_duration(),
            next_mode: self.next_step_routing_mode,
            pending_once: self.pending_once_override.clone(),
            tier_history: self.tier_history.clone(),
            slump: self.slump_guard.clone(),
            auto_slump_protection: self.auto_slump_protection,
            pending_slump: self.pending_slump,
            next_run_seq: self.next_run_seq,
            next_input_seq: self.next_input_seq,
            next_msg_seq: self.next_msg_seq,
            job_wake_deferred: self.job_wake_deferred,
            tx_exploration: self.cumulative_tx_exploration_tokens,
            tx_thinking: self.cumulative_tx_thinking_tokens,
            exploration_basis: self.exploration_basis_checkpoint.clone(),
            behavior_gate: self
                .behavior_gate
                .as_ref()
                .map(|gate| gate.lock().expect("behavior gate").hot_state()),
            safety_retry_count: self.safety_retry_count,
            safety_switch_pending: self.safety_switch_pending,
            safety_window_switched: self.safety_window_switched,
            cache_request: self.cache_request.as_ref().map(|(req, started)| {
                let elapsed_ms = crate::clock_util::elapsed(self.clock.as_ref(), *started)
                    .as_millis() as i64;
                (req.clone(), self.clock.now_ms().saturating_sub(elapsed_ms))
            }),
            explicit_model: self.tier_router.has_explicit_model(),
            explicit_thinking: self.tier_router.has_explicit_thinking(),
        }))
    }

    fn attach_running(
        &mut self,
        mut state: ActorHandoff,
        point: AttachPoint,
        cancel: CancellationToken,
        input: Arc<crate::TurnInputControl>,
    ) -> Result<TurnReply, RuntimeError> {
        if self.active_turn.is_some()
            || self.preparing.is_some()
            || !self.pending_turns.is_empty()
            || self.cache_probe.is_some()
        {
            return Err(RuntimeError::SessionBusy);
        }
        if state.session_id != self.session_id
            || !match (&state.step, &point) {
                (HandoffStep::Claude(s), AttachPoint::Claude(_)) => {
                    s.identity.session_id == self.session_id
                        && s.identity.run_id == state.progress.run_id
                }
                (HandoffStep::BeforeNextStep { previous_step }
                | HandoffStep::PersistentBoundary { persistent_previous_step: previous_step }, AttachPoint::Native(_)) => {
                    previous_step.0
                        == format!(
                            "{}-step-{}",
                            state.progress.run_id.0, state.progress.steps_executed
                        )
                }
                _ => false,
            }
        {
            return Err(RuntimeError::InvalidArgument(
                "actor handoff identifiers disagree".into(),
            ));
        }
        self.tier_router.restore_hot_route(
            state.baseline,
            state.active,
            state.override_duration,
            state.explicit_model,
            state.explicit_thinking,
        );
        self.safety_retry_count = state.safety_retry_count;
        self.safety_switch_pending = state.safety_switch_pending;
        self.safety_window_switched = state.safety_window_switched;
        if let Some((req, started_ms)) = state.cache_request {
            let now = crate::clock_util::now(self.clock.as_ref());
            let age_ms = self.clock.now_ms().saturating_sub(started_ms).max(0) as u64;
            let started = now
                .checked_sub(Duration::from_millis(age_ms))
                .unwrap_or(now);
            self.cache_policy = self.backend.cache_keepalive_policy(&req);
            self.cache_request = Some((req, started));
        }
        self.next_step_routing_mode = state.next_mode;
        self.pending_once_override = state.pending_once;
        self.tier_history = state.tier_history;
        self.slump_guard = state.slump;
        self.pending_slump = state.pending_slump;
        self.auto_slump_protection = state.auto_slump_protection;
        self.next_run_seq = state.next_run_seq;
        self.next_input_seq = state.next_input_seq;
        self.next_msg_seq = state.next_msg_seq;
        self.job_wake_deferred = state.job_wake_deferred;
        self.cumulative_tx_exploration_tokens = state.tx_exploration;
        self.cumulative_tx_thinking_tokens = state.tx_thinking;
        self.exploration_basis_checkpoint = state.exploration_basis;
        if let (Some(gate), Some(saved)) = (&self.behavior_gate, state.behavior_gate) {
            gate.lock().expect("behavior gate").restore_hot(saved);
        }
        state.progress.request.job_notification_ids = state.notification_ids;
        state.progress.request.job_notification_route = state.notification_route;
        let sample = Arc::new(std::sync::atomic::AtomicU64::new(state.sample));
        let (observations, receiver) = mpsc::channel(8);
        let fence = FenceSlot::default();
        let (phase, native_arm) = match (state.step, point) {
            (HandoffStep::BeforeNextStep { .. } | HandoffStep::PersistentBoundary { .. }, AttachPoint::Native(id)) => {
                (InFlightPhase::BeforeNextStep(cancel.clone()), Some(id))
            }
            (HandoffStep::Claude(step), AttachPoint::Claude(stream)) => {
                let store = self
                    .store
                    .clone()
                    .filter(|_| self.in_turn_rollover_limit.is_none());
                let meter = harness_store::metering::RequestMeter::attach_existing(
                    store.clone(),
                    step.identity.clone(),
                    step.meter_usage,
                    step.partial,
                    step.actual_model,
                );
                let sink = self
                    .features
                    .soft_gate
                    .then(|| self.tools.behavior_gate_context_sink())
                    .flatten();
                // Intentionally no on_turn_start, dispatch.begin, cache probe, or backend.run_step.
                let phase = InFlightPhase::RunningStep(tokio::spawn(collect_step(
                    stream,
                    cancel.child_token(),
                    StepMeter {
                        meter,
                        native_fence: None,
                    },
                    store,
                    sink,
                    sample.clone(),
                    self.clock.clone(),
                    observations,
                    fence.clone(),
                    step.output,
                    step.has_usage_checkpoints,
                )));
                (phase, None)
            }
            _ => unreachable!("validated above"),
        };
        let (tx, rx) = oneshot::channel();
        self.last_assembled = state.progress.last_assembled.clone();
        self.active_turn = Some(
            state
                .progress
                .attach(phase, fence, input, cancel, sample, receiver, tx),
        );
        self.active_turn.as_mut().expect("just attached").native_arm = native_arm;
        self.state = SessionActorState::Running;
        Ok(rx)
    }

    pub(super) async fn handle_hot(
        &mut self,
        cmd: HotCommand,
    ) -> Option<Option<oneshot::Sender<()>>> {
        match cmd {
            HotCommand::Snapshot(id, reply) => {
                let _ = reply.send(self.fenced_snapshot(id));
            }
            HotCommand::ArmNative(id, reply) => {
                let run = self
                    .active_turn
                    .as_mut()
                    .filter(|turn| {
                        // Every API-boundary provider (Anthropic-compatible, Responses, Chat
                        // Completions, Gemini, ChatGPT) owns its history in the actor. The open
                        // request and its tools settle normally (nothing is replayed); only
                        // before_next_step may park this run.
                        self.backend.input_boundary(
                            &self.session_id,
                            &turn.step_provider_id,
                            &turn.run_id,
                        ) == InputBoundary::Api
                    })
                    .map(|turn| {
                        turn.native_arm = Some(id);
                        turn.run_id.clone()
                    });
                let _ = reply.send(Ok(run));
            }
            HotCommand::NativeParked(id, reply) => {
                let parked = self
                    .active_turn
                    .as_ref()
                    .filter(|t| {
                        (t.native_arm == Some(id)
                            && matches!(t.phase, InFlightPhase::BeforeNextStep(_)))
                            || t.fence.snapshot(id).is_some()
                    })
                    .map(|t| t.run_id.clone());
                let _ = reply.send(Ok(parked));
            }
            HotCommand::Release(id, verdict, reply) => {
                if let Some(mut turn) = self.active_turn.take() {
                    if turn.native_arm == Some(id) {
                        turn.native_arm = None;
                        turn.pending_verdict = verdict;
                        if matches!(turn.phase, InFlightPhase::BeforeNextStep(_))
                            && !turn.cancel.is_cancelled()
                        {
                            self.before_next_step(&mut turn);
                        }
                    }
                    turn.fence.finish(id, Disposition::Resume);
                    self.active_turn = Some(turn);
                }
                let _ = reply.send(Ok(()));
            }
            HotCommand::FinishForHotContinue(id, reply) => {
                let eligible = self.pending_turns.is_empty() && self.active_turn.as_ref().is_some_and(|turn|
                    turn.native_arm == Some(id) && !turn.cancel.is_cancelled()
                    && matches!(turn.phase, InFlightPhase::BeforeNextStep(_)));
                if eligible {
                    let mut turn = self.active_turn.take().expect("checked");
                    turn.end_reason = Some("hot_deploy_continued".to_string());
                    self.finish_turn(turn, RunStatus::Succeeded, None).await;
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(RuntimeError::SessionBusy));
                }
            }
            HotCommand::Detach(id, reply) => {
                if self.active_turn.as_ref().is_some_and(|t| {
                    (t.native_arm == Some(id)
                        && matches!(t.phase, InFlightPhase::BeforeNextStep(_)))
                        || t.fence.finish(id, Disposition::Detach)
                }) {
                    let turn = self.active_turn.take().expect("checked active turn");
                    if let InFlightPhase::RunningStep(h) = turn.phase {
                        let _ = h.await;
                    }
                    // Do not cancel the provider token or run finish_turn/cold shutdown on this turn.
                    let _ = reply.send(Ok(()));
                    return Some(None);
                } else {
                    let _ = reply.send(Err(RuntimeError::SessionBusy));
                }
            }
            HotCommand::Attach(state, stream, cancel, input, reply) => {
                let _ = reply.send(self.attach_running(state, stream, cancel, input));
            }
        }
        None
    }
}

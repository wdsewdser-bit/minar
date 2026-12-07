//! Continuation of a *running* Claude step, not a new turn or a replay of provider input.
use super::*;
use std::sync::{atomic::Ordering, Mutex};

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActorHandoff {
    pub session_id: SessionId,
    pub backend: Value,
    progress: ActiveProgress,
    step: FencedStep,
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
}

impl ActorHandoff {
    pub fn run_id(&self) -> &RunId {
        &self.progress.run_id
    }
    pub fn input_id(&self) -> Option<&str> {
        self.progress.request.input_id.as_deref()
    }
    pub fn step_id(&self) -> &StepId {
        &self.step.identity.step_id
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
    Release(u64, oneshot::Sender<Result<(), RuntimeError>>),
    Detach(u64, oneshot::Sender<Result<(), RuntimeError>>),
    Attach(
        ActorHandoff,
        ModelStream,
        CancellationToken,
        Arc<crate::TurnInputControl>,
        oneshot::Sender<Result<TurnReply, RuntimeError>>,
    ),
}

impl HotCommand {
    pub(super) fn closed(self) {
        match self {
            Self::Snapshot(_, tx) => {
                let _ = tx.send(Err(RuntimeError::ActorClosed));
            }
            Self::Release(_, tx) | Self::Detach(_, tx) => {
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

    pub async fn hot_release(&self, deploy_id: u64) -> Result<(), RuntimeError> {
        self.hot_cmd(|tx| HotCommand::Release(deploy_id, tx)).await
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
        self.hot_cmd(|tx| HotCommand::Attach(state, stream, cancel, control, tx))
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
        let Some(mut step) = turn.fence.snapshot(id) else {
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
            backend: std::mem::take(&mut step.backend),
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
        }))
    }

    fn attach_running(
        &mut self,
        mut state: ActorHandoff,
        stream: ModelStream,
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
            || state.step.identity.session_id != self.session_id
            || state.step.identity.run_id != state.progress.run_id
        {
            return Err(RuntimeError::InvalidArgument(
                "actor handoff identifiers disagree".into(),
            ));
        }
        self.tier_router
            .restore_hot_route(state.baseline, state.active, state.override_duration);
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
        let store = self
            .store
            .clone()
            .filter(|_| self.in_turn_rollover_limit.is_none());
        let step = state.step;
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
        let (observations, receiver) = mpsc::channel(8);
        let fence = FenceSlot::default();
        // Intentionally no on_turn_start, dispatch.begin, cache probe, or backend.run_step.
        let phase = InFlightPhase::RunningStep(tokio::spawn(collect_step(
            stream,
            cancel.child_token(),
            step.identity.provider_id.as_str().to_owned(),
            meter,
            store,
            sink,
            sample.clone(),
            self.clock.clone(),
            observations,
            fence.clone(),
            step.output,
            step.has_usage_checkpoints,
        )));
        let (tx, rx) = oneshot::channel();
        self.last_assembled = state.progress.last_assembled.clone();
        self.active_turn = Some(
            state
                .progress
                .attach(phase, fence, input, cancel, sample, receiver, tx),
        );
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
            HotCommand::Release(id, reply) => {
                if let Some(turn) = &self.active_turn {
                    turn.fence.finish(id, Disposition::Resume);
                }
                let _ = reply.send(Ok(()));
            }
            HotCommand::Detach(id, reply) => {
                if self
                    .active_turn
                    .as_ref()
                    .is_some_and(|t| t.fence.finish(id, Disposition::Detach))
                {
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

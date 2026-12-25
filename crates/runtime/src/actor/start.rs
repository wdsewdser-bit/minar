//! Builds a session actor from its settings and from what the store knows about the session.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// An actor that is ready to run. Everything is read here, so a session that cannot be loaded does not start
    /// instead of failing in its first turn.
    pub(super) fn new(
        mut config: SessionActorConfig,
        backend: Arc<B>,
        tools: Arc<T>,
        shutdown_status: watch::Sender<Option<Result<(), RuntimeError>>>,
    ) -> Result<Self, RuntimeError> {
        let store = config
            .store
            .take()
            .ok_or_else(|| RuntimeError::InvalidArgument("a session actor needs the store of its session".into()))?;
        let downgrades = load_downgrades(&store, CAPABILITY_TABLE_VERSION, config.clock.now_ms())?;
        let guard = CacheInvalidationGuard::with_downgrades(downgrades);
        let mut tier_router = TierRouter::new_with_guard(config.router_config.clone(), guard)?;
        if let Some(selector) = config.initial_baseline.take() {
            tier_router.update_baseline(selector).map_err(RuntimeError::Rejected)?;
        }
        let (pending_slump, auto_slump_protection) = read_slump_state(&store, &config.session_id)?;
        let mut saved = config.reconstructed_context.take();
        let tower_state = saved.as_mut().map(|saved| std::mem::take(&mut saved.tower_state)).unwrap_or_default();
        let tower_engine = build_tower_engine(&mut config, tower_state);
        let behavior_gate = config.features.soft_gate.then(|| {
            let gate = Arc::new(std::sync::Mutex::new(crate::behavior_gate::BehaviorGate::new()));
            tools.attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&config.clock)));
            gate
        });
        let mut actor = Self {
            session_id: config.session_id,
            state: SessionActorState::Idle,
            features: config.features,
            behavior_gate,
            tier_router,
            slump_guard: SlumpGuard::new(),
            estimated_window_tokens: config.estimated_window_tokens,
            last_canonical_input_usage: None,
            window_usage_source: WindowUsageSource::LocalEstimated,
            max_steps_per_turn: config.max_steps_per_turn,
            auto_continue_on_truncation: config.auto_continue_on_truncation,
            auto_retry_safety_block: config.auto_retry_safety_block,
            in_turn_rollover_limit: config.in_turn_rollover_limit,
            max_pending_turns: config.max_pending_turns,
            backend,
            tools,
            store,
            workspace_id: config.workspace_id,
            workspace_root: config.workspace_root,
            tower_engine,
            window_messages: Vec::new(),
            checkpoints: Vec::new(),
            active_checkpoint: None,
            tx_start_checkpoint: None,
            exploration_basis_checkpoint: None,
            cumulative_tx_exploration_tokens: 0,
            cumulative_tx_thinking_tokens: 0,
            last_assembled: None,
            last_file_change_cut: 0,
            last_cache_activity_ms: None,
            clock: config.clock,
            shutdown_status,
            pending_turns: VecDeque::new(),
            safety_retry_count: 0,
            safety_switch_pending: false,
            safety_window_switched: false,
            preparing: None,
            active_turn: None,
            hot_cache_preserved: true,
            completed_turns: 0,
            next_run_seq: config.initial_run_seq.max(1),
            next_input_seq: 1,
            next_msg_seq: 1,
            next_step_routing_mode: RoutingMode::InPlace,
            pending_once_override: None,
            tier_history: Default::default(),
            auto_slump_protection,
            pending_slump,
            cache_keeper: Default::default(),
            cache_request: None,
            pending_cache_request: None,
            cache_policy: None,
            cache_probe: None,
            job_wake: config.job_wake,
            idle_wake_tx: config.idle_wake_tx,
            busy_wake_tx: config.busy_wake_tx,
            job_wake_deferred: false,
        };
        if let Some(saved) = saved {
            actor.restore_window(saved);
        }
        actor.restore_cache_keeper();
        Ok(actor)
    }

    /// Continues the window that the events of the session describe.
    fn restore_window(&mut self, saved: ReconstructedSessionContext) {
        let find = |id: Option<CheckpointId>| saved.checkpoints.iter().find(|c| Some(&c.checkpoint_id) == id.as_ref());
        self.active_checkpoint = find(saved.active_checkpoint_id).cloned();
        self.tx_start_checkpoint = find(saved.tx_start_checkpoint_id).cloned();
        self.last_file_change_cut =
            self.active_checkpoint.as_ref().or(saved.checkpoints.last()).map_or(0, |c| c.file_change_cut);
        self.checkpoints = saved.checkpoints;
        self.next_msg_seq = saved.window_messages.iter().map(|m| m.seq).max().unwrap_or(0) + 1;
        self.window_messages = saved.window_messages;
        self.completed_turns = saved.completed_turns;
        self.last_cache_activity_ms = saved.last_cache_activity_ms;
        if let Some(usage) = saved.last_canonical_input_usage.filter(|usage| usage.total_input_tokens > 0) {
            self.estimated_window_tokens = usage.total_input_tokens;
            self.last_canonical_input_usage = Some(usage);
            self.window_usage_source = WindowUsageSource::ReportedCanonical;
        } else if self.estimated_window_tokens == 0 {
            self.estimated_window_tokens =
                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
        }
    }

    /// Keeps a prompt cache warm that the process before this one was already keeping.
    fn restore_cache_keeper(&mut self) {
        let Some((request, saved)) = self.backend.cache_keepalive_restore(&self.session_id) else { return };
        let Some(policy) = self.backend.cache_keepalive_policy(&request) else { return };
        let now = crate::clock_util::now(self.clock.as_ref());
        let started_ms = saved.started_ms;
        self.cache_keeper = crate::cache_keepalive::Keeper::restore(saved, self.clock.as_ref(), policy.ttl_secs);
        if self.cache_keeper.paused.is_none() {
            self.last_cache_activity_ms = Some(started_ms);
        }
        self.cache_keeper.set_quota_wake(self.backend.cache_keepalive_quota_wake(&request));
        self.cache_policy = Some(policy);
        self.cache_request = Some((Arc::new(request), now));
        self.publish_cache_status(false);
    }
}

fn read_slump_state(store: &Store, session_id: &SessionId) -> Result<(bool, u8), RuntimeError> {
    let session_id = session_id.as_str();
    let state = store.read_with(|conn| {
        let pending = harness_store::meta::get_raw(conn, &format!("pending_slump:{session_id}"))?;
        // An unreadable counter only shortens the protection; it must not keep the session closed.
        let protection = harness_store::meta::get(conn, &format!("auto_slump_protection:{session_id}"));
        Ok((pending.is_some(), protection.ok().flatten().unwrap_or(0)))
    })?;
    Ok(state)
}

/// The tower with what the features of the session, and its parent session, ask for.
fn build_tower_engine(config: &mut SessionActorConfig, state: TowerStateSnapshot) -> Option<TowerEngine> {
    let mut engine = TowerEngine::from_snapshot(config.context_config.take()?, state);
    engine.set_feature_handoff_thresholds(
        config.features.handoff_soft_remind_percent,
        config.features.handoff_force_percent,
    );
    if let Some(schema) = config.delegation_tools_schema.take() {
        engine.configure_delegation(schema);
    }
    // After a hot switch the fork may be in a later window, which began with a prompt of its own.
    let first_window = engine.state().epoch_no == TowerStateSnapshot::default().epoch_no;
    if let Some((layers, schema)) = config.initial_prompt_prefix.take().filter(|_| first_window) {
        let state = engine.state_mut();
        state.inherited_prompt_prefix = Some((state.epoch_no, layers, schema));
    }
    Some(engine)
}

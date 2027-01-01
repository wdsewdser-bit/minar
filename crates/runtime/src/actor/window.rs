//! Stores a part of a running turn, and moves to a new context window when the model or its window demands it.

use super::turn_finish::TurnEnd;
use super::*;

/// The answer to the question whether the session needs a new window.
pub(super) struct WindowCheck {
    pub(super) decision: HandoffDecision,
    /// Why the window has to change now. `None` for hints, and while a change is not allowed.
    pub(super) forced: Option<HandoffReason>,
    usage_tokens: u64,
    usage_source: WindowUsageSource,
    idle_secs: Option<u64>,
}

impl WindowCheck {
    /// What `context.activated` records about a change that this check asked for.
    pub(super) fn trigger(&self, reason: HandoffReason) -> HandoffTrigger {
        let usage_source = match self.usage_source {
            WindowUsageSource::ReportedCanonical => "reported_canonical",
            WindowUsageSource::LocalEstimated => "local_estimated",
        };
        HandoffTrigger {
            handoff_reason: handoff_reason_label(reason).to_string(),
            usage_tokens: Some(self.usage_tokens),
            usage_source: Some(usage_source.to_string()),
            effective_limit: Some(self.decision.effective_limit),
            idle_secs: self.idle_secs,
        }
    }
}

/// The window of a running turn between two steps.
struct StepBoundary {
    input_tokens: u64,
    effective_limit: u64,
    /// Space kept free for the answer.
    reserve: u64,
    /// Why the window has to change now.
    reason: Option<HandoffReason>,
}

/// What the budget of a delegated turn says about another window.
struct RolloverBudget {
    notes: u64,
    /// Windows in a row without progress, including this one.
    stalled: u64,
    spent: bool,
}

/// Where a running turn may change its window.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Boundary {
    /// A batch of tools is done.
    Tools,
    /// The step was an answer with notes.
    Notes,
    /// The step of a native run was ended, maybe because its model asked for a new window.
    NativeStep,
    /// The provider refused the step of a native run, and its conversation keeps what was refused.
    Refused,
}

impl Boundary {
    /// A client ran the step. It is over, so the next one can begin with a new conversation.
    fn of_native_run(self) -> bool {
        matches!(self, Self::NativeStep | Self::Refused)
    }
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Judges by the size of the window, and by how long the provider's cache has been idle.
    pub(super) fn check_window(&self, target: &ResolvedModelTarget, caps: &RequestCapabilities) -> Option<WindowCheck> {
        let engine = self.tower_engine.as_ref()?;
        let provider = &target.provider_id;
        // Provider capabilities describe a channel default. The keeper and
        // cache meter resolve the model-specific TTL; window decisions must
        // use the same lifetime, even before assembling the next request.
        let mut caps = caps.clone();
        if let Some(ttl) = self.backend.cache_ttl_for(provider, &target.model_id) {
            caps.cache_ttl_secs = ttl;
        }
        let idle_secs = self.last_cache_activity_ms.map(|last| ((self.clock.now_ms() - last).max(0) / 1000) as u64);
        let (usage_tokens, usage_source) = self.effective_window_input_tokens();
        let mut decision = engine.evaluate_handoff(usage_tokens, &self.features, &caps, idle_secs);
        if self.model_managed_window(provider) {
            decision = engine.soften_for_model_managed(decision, &self.features, &caps, idle_secs);
        }
        let forced = match decision.action {
            HandoffAction::ForceHandoff { reason } => Some(reason),
            HandoffAction::MicroWindowRebuild => Some(HandoffReason::AgyMicroWindow),
            _ => None,
        }
        .filter(|_| engine.config().auto_handoff_on_force && !self.handoff_blocked_by_background(provider));
        Some(WindowCheck { decision, forced, usage_tokens, usage_source, idle_secs })
    }

    /// Moves the session to a new window and stores it, on a blocking thread. If that fails, the window stays as it
    /// is and the turn gets a warning.
    pub(super) async fn change_window(
        &mut self,
        turn: &mut ActiveTurn,
        reason: HandoffReason,
        trigger: Option<HandoffTrigger>,
    ) -> bool {
        let Some(mut engine) = self.tower_engine.clone() else {
            return false;
        };
        // The first message of the window that a turn asked for carries the task ledger.
        engine.set_ledger_in_handoff(turn.request.new_window.is_some());
        let store = Arc::clone(&self.store);
        let session_id = self.session_id.clone();
        let features = self.features.clone();
        let messages = self.window_messages.clone();
        let file_change_cut = self.last_file_change_cut;
        let result = tokio::task::spawn_blocking(move || {
            let outcome = crate::rewind::execute_store_skeletal_handoff_with_trigger(
                &store,
                &session_id,
                &mut engine,
                &features,
                &messages,
                reason,
                file_change_cut,
                trigger,
            );
            (engine, outcome)
        })
        .await;
        let error = match result {
            Ok((mut engine, Ok(outcome))) => {
                engine.set_ledger_in_handoff(false);
                self.tower_engine = Some(engine);
                turn.add_stored_events(outcome.persisted_events);
                self.adopt_checkpoint(outcome.sealed_checkpoint);
                self.invalidate_cache("context_changed");
                self.adopt_window(outcome.handoff.retained_messages, 0);
                return true;
            }
            Ok((_, Err(err))) => err.to_string(),
            Err(err) => err.to_string(),
        };
        turn.notify("HANDOFF_PERSIST_ERROR", error);
        false
    }

    /// Tells the tower how large the window of a model is and how much data the session has outside the token count.
    /// Returns the window.
    pub(super) fn update_routed_window(&mut self, target: &ResolvedModelTarget) -> Option<u64> {
        let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
        let native_bytes = self.backend.session_data_bytes(&self.session_id);
        let serialized_bytes =
            if window.is_some() { estimate_serialized_window_bytes(&self.window_messages) } else { 0 };
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.update_routed_context(window, native_bytes.max(serialized_bytes));
        }
        window
    }

    /// Changes a full window at the end of a turn, so that the next one does not start with it. Returns the last thing
    /// the turn was told about its window.
    pub(super) async fn check_idle_window(&mut self, turn: &mut ActiveTurn, end: &TurnEnd) -> Option<HandoffDecision> {
        self.update_routed_window(&end.target);
        if self.in_turn_rollover_limit.is_some() || turn.end_reason.is_some() {
            return None;
        }
        let check = self.check_window(&end.target, &end.caps)?;
        if let Some(reason) = check.forced {
            self.change_window(turn, reason, None).await;
        }
        let nothing_new = check.decision.action == HandoffAction::None;
        turn.pre_request_handoff_decision.take().filter(|_| nothing_new).or(Some(check.decision))
    }

    pub(super) fn adopt_checkpoint(&mut self, sealed: CheckpointEntry) {
        apply_checkpoint_sealed(
            &mut self.checkpoints,
            &mut self.active_checkpoint,
            &mut self.tx_start_checkpoint,
            sealed,
        );
    }

    /// Continues with another window: what the actor knew about the old one no longer applies. `estimated_tokens` is
    /// the size of the new one, 0 while nobody has counted it. The provider's cache is left to the caller, because a
    /// native run that goes on keeps the request it started with.
    pub(super) fn adopt_window(&mut self, messages: Vec<Message>, estimated_tokens: u64) {
        self.window_messages = messages;
        self.tx_start_checkpoint = None;
        self.exploration_basis_checkpoint = None;
        self.cumulative_tx_exploration_tokens = 0;
        self.cumulative_tx_thinking_tokens = 0;
        self.last_cache_activity_ms = None;
        self.last_canonical_input_usage = None;
        self.estimated_window_tokens = estimated_tokens;
        self.window_usage_source = WindowUsageSource::LocalEstimated;
        self.last_assembled = None;
        self.hot_cache_preserved = false;
        self.tier_router.cache_guard_mut().on_all_context_compacted();
    }

    /// The window after a squash. The provider has not counted it yet, and after a restart nothing would be known
    /// about its size either, so both use the local estimate.
    pub(super) fn adopt_squashed_window(&mut self, messages: Vec<Message>) {
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.invalidate_epoch_prefix();
        }
        let estimated_tokens = estimate_local_window_tokens(self.tower_engine.as_ref(), &messages);
        self.invalidate_cache("context_changed");
        self.adopt_window(messages, estimated_tokens);
    }

    // Seal completed exchanges before changing epochs so both history and the ledger
    // are available to the shared skeletal handoff and to recovery.
    pub(super) async fn persist_delegation_segment(&mut self, turn: &mut ActiveTurn) -> Result<(), RuntimeError> {
        self.persist_turn_segment(turn, "ckpt-delegation", None).await
    }

    pub(super) async fn persist_turn_segment(
        &mut self,
        turn: &mut ActiveTurn,
        checkpoint_prefix: &str,
        last_canonical_input_usage: Option<HandoffInputUsage>,
    ) -> Result<(), RuntimeError> {
        if turn.messages.is_empty() {
            return Ok(());
        }
        let store = Arc::clone(&self.store);
        let mut messages = turn.messages.clone();
        let stored_seqs = self.stored_note_evidence(&messages).await;
        let extracted_notes = self.extract_turn_notes_with_stored(&mut messages, &mut turn.rejections, stored_seqs);
        let engine = self.tower_engine.as_ref().expect("turn segment requires a context tower");
        let mut request = StoreTurnCommitRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            messages,
            prior_window_messages: self.window_messages.clone(),
            extracted_notes,
            checkpoint_id: CheckpointId(next_uid(checkpoint_prefix)),
            is_tx_start: false,
            has_applied_writes: turn.applied_file_changes > 0,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: self.last_cache_activity_ms,
            last_canonical_input_usage,
            tower_state: engine.state().clone(),
            context_hash: engine.snapshot_blob().blake3,
            at_ms: clock::now_ms(),
        };
        let (outcome, request) = tokio::task::spawn_blocking(move || {
            crate::rewind::persist_turn_commit(&store, &mut request).map(|outcome| (outcome, request))
        })
        .await
        .map_err(|err| RuntimeError::Store(format!("persist_turn_segment task failed: {err}")))??;
        self.next_msg_seq = self.next_msg_seq.max(outcome.final_seq + 1);
        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
        self.adopt_checkpoint(outcome.checkpoint);
        if let Some(engine) = self.tower_engine.as_mut() {
            for note in request.extracted_notes {
                engine.upsert_note(note);
            }
        }
        self.window_messages.extend(request.messages);
        turn.messages.clear();
        turn.add_stored_events(outcome.persisted_events);
        Ok(())
    }

    /// Moves a running turn to a new window between two steps if the window is full or the window controller asks for
    /// it. Returns whether the window changed. A native run also goes on when its model was told why it did not, so
    /// there the answer is whether the model asked.
    pub(super) async fn maybe_roll_over(&mut self, turn: &mut ActiveTurn, at: Boundary) -> Result<bool, RuntimeError> {
        let Some(boundary) = self.measure_boundary(turn, at) else {
            return Ok(false);
        };
        let verdict = match self.question_for_controller(turn, &boundary, at).filter(|_| at != Boundary::Notes) {
            Some(question) => self.tools.window_boundary(&turn.run_id, question).await,
            None => None,
        };
        let managed = match verdict {
            Some(WindowVerdict::Stay(notice)) => {
                let told = notice.is_some();
                if let Some(text) = notice {
                    self.push_note(turn, "context_window", text);
                }
                return Ok(told && at == Boundary::NativeStep);
            }
            Some(WindowVerdict::Switch) => true,
            None => false,
        };
        let reason = match boundary.reason {
            Some(reason) => reason,
            None if managed => HandoffReason::UrgeThreshold,
            None => return Ok(false),
        };
        match self.in_turn_rollover_limit {
            Some(limit) => {
                self.persist_delegation_segment(turn).await?;
                if !self.charge_rollover(turn, limit, reason)? {
                    return Ok(false);
                }
            }
            None => self.persist_turn_segment(turn, "ckpt-api-step", None).await?,
        }
        self.roll_over(turn, reason, managed)?;
        if managed {
            self.open_managed_window(turn).await;
        }
        Ok(true)
    }

    /// `None` where the window of a running turn cannot change.
    fn measure_boundary(&self, turn: &ActiveTurn, at: Boundary) -> Option<StepBoundary> {
        let limit = self.in_turn_rollover_limit;
        // The completed step owns the usage sample, even when an effort tool has already changed the router's target
        // for the next step.
        let provider = &turn.step_provider_id;
        let engine = self.tower_engine.as_ref()?;
        let cancelled = turn.cancel.is_cancelled();
        let can_change = match at {
            Boundary::NativeStep => !cancelled,
            Boundary::Refused => !cancelled && self.features.enable_skeletal_handoff,
            Boundary::Tools | Boundary::Notes if self.is_claude_window(provider) => false,
            Boundary::Tools => limit.is_some() || (!cancelled && self.owns_tool_loop(turn)),
            // The answer of a native run has the text of many requests, so its notes ask for nothing: its model has a
            // tool for that.
            Boundary::Notes => limit.is_some() && self.owns_tool_loop(turn),
        };
        if !can_change {
            return None;
        }
        let input_tokens = match turn.context_sample.load(std::sync::atomic::Ordering::Relaxed) {
            0 => turn
                .last_usage
                .as_ref()
                .map(|usage| compute_handoff_input_usage(usage).total_input_tokens)
                .or_else(|| turn.estimated_prepared_input_tokens())
                .unwrap_or(0),
            sample => sample,
        };
        let caps = self.backend.capabilities_for(provider);
        let decision = engine.evaluate_handoff(input_tokens, &self.features, &caps, None);
        let auto_force = limit.is_some() || engine.config().auto_handoff_on_force;
        let reason = match decision.action {
            _ if at == Boundary::Refused => Some(HandoffReason::SafetyBlock),
            // The step did not end for a full window, so only a request of the model counts.
            _ if at == Boundary::NativeStep => None,
            HandoffAction::ForceHandoff { reason } if auto_force => Some(reason),
            HandoffAction::MicroWindowRebuild if auto_force => Some(HandoffReason::AgyMicroWindow),
            HandoffAction::Urge if at == Boundary::Notes && limit.is_some_and(|n| turn.rollovers < n) => {
                Some(HandoffReason::UrgeThreshold)
            }
            _ => None,
        };
        let effective_limit = decision.effective_limit;
        let reserve = engine.config().max_output_reserve.min(effective_limit / 20);
        Some(StepBoundary { input_tokens, effective_limit, reserve, reason })
    }

    /// A turn can only be cut where the actor itself calls the tools, and not in a native run.
    pub(super) fn owns_tool_loop(&self, turn: &ActiveTurn) -> bool {
        self.backend.input_boundary(&self.session_id, &turn.step_provider_id) == InputBoundary::Api
    }

    /// What to ask the window controller after a batch of tools, or after a native run was cut.
    fn question_for_controller(
        &self,
        turn: &ActiveTurn,
        boundary: &StepBoundary,
        at: Boundary,
    ) -> Option<WindowBoundary> {
        let can_change = at.of_native_run() || self.owns_tool_loop(turn);
        if !self.features.enable_skeletal_handoff || !can_change {
            return None;
        }
        let limit = self.in_turn_rollover_limit;
        let spent = limit.is_some_and(|limit| self.rollover_budget(turn, limit).spent);
        let forced = boundary.reason.is_some();
        if forced && spent {
            // Not a question any more: `charge_rollover` interrupts the turn.
            return None;
        }
        // What the finished batch adds to the next request.
        let batch: u64 = turn
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role == Role::Tool)
            .map(|m| serde_json::to_string(m).map_or(0, |s| (s.len() as u64).div_ceil(4)))
            .sum();
        let next_request = boundary.input_tokens.saturating_add(batch).saturating_add(boundary.reserve);
        let hard = forced
            && (limit.is_some()
                || !matches!(boundary.reason, Some(HandoffReason::ForceThreshold | HandoffReason::AgyMicroWindow))
                || next_request >= boundary.effective_limit);
        Some(WindowBoundary {
            input_tokens: boundary.input_tokens,
            forced,
            hard,
            blocked: spent.then(|| "the rollover budget is used up or recent windows recorded no progress".into()),
        })
    }

    fn rollover_budget(&self, turn: &ActiveTurn, limit: u64) -> RolloverBudget {
        let notes = self.distinct_note_count();
        let progressed = turn.applied_file_changes > turn.window_start_changes || notes > turn.window_start_notes;
        let stalled = if progressed { 0 } else { turn.stalled_windows + 1 };
        let spent = turn.rollovers >= limit || stalled >= crate::rollover::ROLLOVER_STALL_WINDOWS;
        RolloverBudget { notes, stalled, spent }
    }

    /// Books the new window of a delegated turn. `false`: nothing is left for it, and the old window still has room.
    fn charge_rollover(&self, turn: &mut ActiveTurn, limit: u64, reason: HandoffReason) -> Result<bool, RuntimeError> {
        let budget = self.rollover_budget(turn, limit);
        if budget.spent {
            if matches!(reason, HandoffReason::UrgeThreshold) {
                return Ok(false);
            }
            let message = crate::rollover::rollover_pause_message(turn.rollovers, limit);
            return Err(RuntimeError::InvalidArgument(message));
        }
        turn.stalled_windows = budget.stalled;
        turn.window_start_changes = turn.applied_file_changes;
        turn.window_start_notes = budget.notes;
        Ok(true)
    }

    /// Stores the change of window, and the turn goes on in the new one.
    fn roll_over(&mut self, turn: &mut ActiveTurn, reason: HandoffReason, managed: bool) -> Result<(), RuntimeError> {
        let engine = self.tower_engine.as_mut().expect("measure_boundary found an engine");
        // The first message of a managed window carries the task ledger.
        engine.set_ledger_in_handoff(managed);
        let outcome = crate::rewind::execute_store_api_delegation_handoff(
            &self.store,
            &self.session_id,
            engine,
            &self.features,
            &self.window_messages,
            reason,
            self.last_file_change_cut,
        );
        engine.set_ledger_in_handoff(false);
        let outcome = outcome?;
        turn.add_stored_events(outcome.persisted_events);
        self.adopt_checkpoint(outcome.sealed_checkpoint);
        turn.rollovers += 1;
        turn.note_only_without_rollover = false;
        self.invalidate_cache("context_changed");
        self.adopt_window(outcome.handoff.retained_messages, 0);
        turn.forget_window_samples();
        turn.last_usage = None;
        Ok(())
    }

    /// Tells the window controller which calls the new window still shows. Its answer is the first message there.
    async fn open_managed_window(&mut self, turn: &mut ActiveTurn) {
        let blocks = self.window_messages.iter().flat_map(|message| &message.blocks);
        let retained = blocks
            .filter_map(|block| match block {
                Block::ToolUse { name, input, .. } => Some((name.clone(), input.clone())),
                _ => None,
            })
            .collect();
        if let Some(text) = self.tools.window_switched(&turn.run_id, retained).await {
            self.push_note(turn, "context_window", text);
        }
    }
}

pub(super) fn handoff_reason_label(reason: HandoffReason) -> &'static str {
    match reason {
        HandoffReason::HintThreshold => "hint_threshold",
        HandoffReason::UrgeThreshold => "urge_threshold",
        HandoffReason::ForceThreshold => "force_threshold",
        HandoffReason::CacheExpired => "cache_expired",
        HandoffReason::AgyMicroWindow => "agy_micro_window",
        HandoffReason::SafetyBlock => "safety_block",
    }
}

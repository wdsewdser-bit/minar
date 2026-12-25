use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) fn plan_step_input(
        &mut self,
        turn: &mut ActiveTurn,
        wire_messages: &mut Vec<Message>,
        target: &ResolvedModelTarget,
        step: &StepId,
        window: Option<u64>,
        base_estimate: u64,
    ) -> Option<Arc<crate::StepDispatch>> {
        if self.pending_turns.is_empty() {
            return None;
        }
        let budget = self.input_budget(turn, target, window, base_estimate);
        let mut selected = Vec::new();
        let mut records = Vec::new();
        let mut messages = turn.messages.clone();
        let mut used = 0;
        while selected.len() < MAX_STEP_INPUTS {
            let Some(head) = self.pending_turns.front() else {
                break;
            };
            let Some(size) = can_join_next_step(
                head,
                turn,
                target,
                turn.step_routing_mode,
                budget.saturating_sub(used),
                self.tower_engine.is_some(),
            ) else {
                break;
            };
            let head = self.pending_turns.pop_front().expect("queue front");
            let blocks = if head.request.user_content.is_empty() {
                vec![Block::Text { text: head.request.user_input.clone() }]
            } else {
                head.request.user_content.clone()
            };
            let mut message = self.make_message_with_id(
                Role::User,
                blocks,
                Provenance::User { device_id: head.device_id.clone() },
                head.request.accepted_message_id.clone(),
            );
            message.native_items.push(harness_types::NativeItem {
                backend: "harness".into(),
                kind: "step_input".into(),
                payload: serde_json::json!({"input_id":head.input_id,"step_id":step}),
            });
            records.push((head.input_id.clone(), message.id.clone()));
            wire_messages.push(message.clone());
            messages.push(message);
            selected.push(head);
            used += size;
        }
        if selected.is_empty() {
            return None;
        }
        // Extract <note>s on segment messages before StepDispatch clears turn.messages on commit.
        // Hold rejections until DispatchState::Delivered so a rolled-back dispatch causes no side effects.
        let mut segment_rejections = Vec::new();
        let _ = self.extract_turn_notes(&mut messages, &mut segment_rejections);
        let segment_notes: Vec<harness_types::NoteTag> =
            messages.iter().flat_map(|m| m.extracted_notes.iter().cloned()).collect();
        let plan = Arc::new(crate::StepDispatch {
            state: std::sync::Mutex::new(crate::input_dispatch::DispatchState::Prepared(selected)),
            store: Arc::clone(&self.store),
            session: self.session_id.clone(),
            run: turn.run_id.clone(),
            step: step.clone(),
            records,
            segment: messages,
            extracted_notes: segment_notes,
        });
        turn.dispatching = Some((plan.clone(), segment_rejections));
        // These inputs do not wait any more, unless the request does not go out.
        if self.pending_turns.is_empty() {
            turn.input_control.clear_queue_waiting();
        }
        self.ask_for_next_step(turn);
        Some(plan)
    }

    /// Whether an input that arrives during a turn can go out with its next step: the actor makes every request itself,
    /// or the turn is delegated and does not end for an input.
    pub(super) fn steps_take_input(&self, provider: &ProviderId) -> bool {
        match self.backend.input_boundary(&self.session_id, provider) {
            InputBoundary::Api => true,
            InputBoundary::NextTurn => self.in_turn_rollover_limit.is_some(),
            InputBoundary::ClaudeSdk => false,
        }
    }

    /// Whether a command line client makes the requests of the turn: it reads its prompt only when its step starts.
    pub(super) fn runs_in_client(&self, turn: &ActiveTurn) -> bool {
        self.backend.input_boundary(&self.session_id, &turn.step_provider_id) == InputBoundary::NextTurn
    }

    /// Tells a command line client whether its step has to end, because only the next one can take what waits.
    pub(super) fn ask_for_next_step(&self, turn: &ActiveTurn) {
        let ends = self.runs_in_client(turn) && (turn.step_ends_for_deployment || self.next_input_joins(turn));
        turn.input_control.end_step(ends);
    }

    /// Whether the input at the front of the queue can go out with the next step of the turn.
    pub(super) fn next_input_joins(&self, turn: &ActiveTurn) -> bool {
        let Some(head) = self.pending_turns.front() else { return false };
        let (target, mode) = self.live_next_step_route(turn);
        let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
        let base_estimate = turn.estimated_prepared_input_tokens().unwrap_or(0);
        let budget = self.input_budget(turn, &target, window, base_estimate);
        self.steps_take_input(&target.provider_id)
            && can_join_next_step(head, turn, &target, mode, budget, self.tower_engine.is_some()).is_some()
    }

    /// How many bytes the inputs may add to a request. A command line client keeps its window by itself.
    fn input_budget(
        &self,
        turn: &ActiveTurn,
        target: &ResolvedModelTarget,
        window: Option<u64>,
        base_estimate: u64,
    ) -> usize {
        match self.backend.input_boundary(&self.session_id, &target.provider_id) {
            InputBoundary::Api => step_input_byte_budget(turn, window, base_estimate),
            InputBoundary::ClaudeSdk | InputBoundary::NextTurn => usize::MAX,
        }
    }

    /// Compute the live target and routing mode that `launch_next_step` will actually use next,
    /// accounting for any queued `pending_once_override`, `shadowed_target`, and `next_step_routing_mode`.
    pub(super) fn live_next_step_route(&self, turn: &ActiveTurn) -> (ResolvedModelTarget, RoutingMode) {
        if let Some(pending_once) = &self.pending_once_override {
            let caps = self.switch_capabilities(pending_once);
            if let Ok(preview) = self.tier_router.preview_override(pending_once, &caps, self.estimated_window_tokens) {
                let mode = preview.routing_mode;
                let target = if mode == RoutingMode::ShadowConsultAndInject {
                    self.tier_router.baseline().clone()
                } else {
                    preview.active
                };
                return (target, mode);
            }
        }
        if let Some(shadowed) = &turn.shadowed_target {
            if self.tier_router.active() == shadowed {
                return (self.tier_router.baseline().clone(), RoutingMode::InPlace);
            }
        }
        let target = self.tier_router.active().clone();
        (target, self.next_step_routing_mode)
    }

    /// wait/list or a resume can settle a child while a tool batch is in flight. Drop queued
    /// notices that are now stale, so a run never ends for an input that will not start the next one.
    pub(super) fn drop_read_reports(&mut self, control: &crate::TurnInputControl) {
        while let Some(head) = self.pending_turns.front() {
            let request = &head.request;
            if !request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "job.subagent") {
                break;
            }
            let pending = self.pending_turns.front_mut().is_some_and(|head| {
                let request = &mut head.request;
                prune_read_reports(&self.store, self.session_id.as_str(), request).is_ok()
                    && self
                        .store
                        .read_with(|db| {
                            harness_store::job_notifications::job_wake_allowed(
                                db,
                                self.session_id.as_str(),
                                &request.job_notification_ids,
                                None,
                                false,
                                clock::now_ms(),
                            )
                        })
                        .unwrap_or(true)
            });
            if pending {
                break;
            }
            let stale = self.pending_turns.pop_front().expect("checked front");
            let _ = stale.reply.send(Err(RuntimeError::JobWakeDeferred));
            if self.pending_turns.is_empty() {
                control.clear_queue_waiting();
            }
            self.job_wake_deferred = true;
        }
    }

    /// At a completed tool batch: whether the next queued input cannot join this run's next step
    /// (a job notice, an input with attachments or its own model, one accepted before this run,
    /// or one that exceeds the byte budget or misses the live next-step route).
    /// Such an input must not wait for the whole run, so the run ends here and it starts the next one.
    pub(super) fn queued_input_needs_its_own_run(&mut self, turn: &ActiveTurn) -> bool {
        self.drop_read_reports(&turn.input_control);
        let ends_for_input = !self.pending_turns.is_empty()
            && !turn.cancel.is_cancelled()
            && self.in_turn_rollover_limit.is_none()
            && self.owns_tool_loop(turn);
        ends_for_input && !self.next_input_joins(turn)
    }

    pub(super) fn settle_step_input(&mut self, turn: &mut ActiveTurn) {
        use crate::input_dispatch::DispatchState;
        let Some((plan, segment_rejections)) = turn.dispatching.take() else {
            return;
        };
        let mut state = plan.state.lock().expect("step dispatch state");
        match std::mem::replace(&mut *state, DispatchState::Prepared(Vec::new())) {
            DispatchState::Prepared(inputs) => {
                self.pending_cache_request = None;
                turn.input_control.enqueue(false);
                if inputs.iter().any(|input| input.request.job_notification_meta.is_none()) {
                    turn.input_control.mark_user_waiting();
                }
                for mut input in inputs.into_iter().rev() {
                    if let Some(deferred) = &mut input.deferred {
                        deferred.policy = InputPolicy::NextTurn;
                    }
                    self.pending_turns.push_front(input);
                }
            }
            DispatchState::Delivered((messages, events, seq, notes)) => {
                self.next_msg_seq = self.next_msg_seq.max(seq + 1);
                turn.events.extend(events);
                turn.rejections.extend(segment_rejections);
                // Preserve exploration tokens and extracted notes from messages committed before turn.messages.clear().
                if self.features.enable_rewind_squash {
                    let seg_exploration = compute_exploration_tokens(&messages);
                    self.cumulative_tx_exploration_tokens =
                        self.cumulative_tx_exploration_tokens.saturating_add(seg_exploration);
                }
                if let Some(engine) = self.tower_engine.as_mut() {
                    for (idx, tag) in notes.into_iter().enumerate() {
                        engine.upsert_note(LedgerNoteEntry {
                            id: format!("note-{}-{}", plan.step.0, idx + 1),
                            kind: tag.kind,
                            task_key: tag.task_key,
                            status: tag.status,
                            content: tag.content,
                            evidence_seq: tag.evidence_seq,
                            is_pinned: false,
                        });
                    }
                }
                if self.tower_engine.is_some() {
                    self.window_messages.extend(messages);
                    turn.messages.clear();
                } else {
                    turn.messages = messages;
                }
            }
            DispatchState::Dispatching(inputs) => {
                self.pending_cache_request = None;
                match plan.uncertain() {
                    Ok((_, events, _, _)) => turn.events.extend(events),
                    Err(error) => eprintln!("could not settle uncertain input; recovery will use claim: {error}"),
                }
                for input in inputs {
                    input.settle(InputDisposition::Uncertain);
                }
            }
        }
    }
}

pub(super) const MAX_STEP_INPUTS: usize = 8;
pub(super) const MAX_STEP_INPUT_BYTES: usize = 16 * 1024;

pub(super) fn step_input_byte_budget(turn: &ActiveTurn, window: Option<u64>, base_estimate: u64) -> usize {
    let usage = turn.last_usage.as_ref().map(compute_handoff_input_usage).map_or(0, |u| u.total_input_tokens);
    window.map_or(MAX_STEP_INPUT_BYTES, |limit| {
        // Reserve at most half the window for output so a 128k default cannot starve small windows.
        limit
            .saturating_sub(base_estimate.max(usage))
            .saturating_sub(turn.request.max_output_tokens.min(limit / 2))
            .min(MAX_STEP_INPUT_BYTES as u64) as usize
    })
}

pub(super) fn step_input_size(request: &TurnRequest, budget: usize) -> Option<usize> {
    if request.user_input.trim().is_empty() {
        return None;
    }
    let mut content_len = 0usize;
    for block in &request.user_content {
        match block {
            Block::Text { text } => content_len = content_len.saturating_add(text.len()),
            // Non-text blocks (e.g. images) cannot join an in-flight API step inline.
            _ => return None,
        }
    }
    let size = content_len.max(request.user_input.len()).saturating_add(32);
    (size <= budget).then_some(size)
}

/// Shared predicate used by both `plan_step_input` and `next_input_joins` so
/// non-text blocks (images), byte budget, and live target/routing mode agree 100%.
pub(super) fn can_join_next_step(
    head: &QueuedTurn,
    turn: &ActiveTurn,
    next_target: &ResolvedModelTarget,
    next_routing_mode: RoutingMode,
    remaining_budget: usize,
    has_tower: bool,
) -> Option<usize> {
    if next_routing_mode != RoutingMode::InPlace {
        return None;
    }
    if turn.request.job_notification_meta.is_some()
        || turn.deferred_job_receipts.as_ref().is_some_and(|(_, ids)| !ids.is_empty())
        || !has_tower
    {
        return None;
    }
    let input = head.deferred.as_ref()?;
    if input.policy != InputPolicy::Queue
        || input.origin_run.as_ref() != Some(&turn.run_id)
        || input.route.as_ref() != Some(next_target)
        || head.request.override_selector.is_some()
    {
        return None;
    }
    step_input_size(&head.request, remaining_budget)
}

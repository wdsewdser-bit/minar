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
        let budget = step_input_byte_budget(turn, window, base_estimate);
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
                self.store.is_some(),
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
            state: std::sync::Mutex::new(crate::input_dispatch::DispatchState::Prepared),
            store: self.store.clone(),
            session: self.session_id.clone(),
            run: turn.run_id.clone(),
            step: step.clone(),
            records,
            segment: messages,
            extracted_notes: segment_notes,
        });
        turn.dispatching = Some((plan.clone(), selected, segment_rejections));
        Some(plan)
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
        while let (Some(store), Some(head)) = (&self.store, self.pending_turns.front()) {
            let request = &head.request;
            if !request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "job.subagent") {
                break;
            }
            let pending = self.pending_turns.front_mut().is_some_and(|head| {
                let request = &mut head.request;
                prune_read_reports(store, self.session_id.as_str(), request).is_ok()
                    && store
                        .read_with(|db| {
                            harness_store::job_notifications::job_wake_allowed(
                                db,
                                self.session_id.as_str(),
                                &request.job_notification_ids,
                                None,
                                false,
                                now_unix_ms_actor(),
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
        let Some(head) = self.pending_turns.front() else {
            return false;
        };
        if turn.cancel.is_cancelled()
            || self.in_turn_rollover_limit.is_some()
            || self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) != InputBoundary::Api
        {
            return false;
        }
        let (next_target, next_routing_mode) = self.live_next_step_route(turn);
        let window = self.backend.context_window_for(&next_target.provider_id, &next_target.model_id);
        let base_estimate = turn.estimated_prepared_input_tokens().unwrap_or(0);
        let budget = step_input_byte_budget(turn, window, base_estimate);
        let joins_next_step = can_join_next_step(
            head,
            turn,
            &next_target,
            next_routing_mode,
            budget,
            self.store.is_some(),
            self.tower_engine.is_some(),
        )
        .is_some();
        !joins_next_step
    }

    pub(super) fn settle_step_input(&mut self, turn: &mut ActiveTurn) {
        use crate::input_dispatch::DispatchState;
        let Some((plan, selected, segment_rejections)) = turn.dispatching.take() else {
            return;
        };
        let mut state = plan.state.lock().expect("step dispatch state");
        let disposition = match std::mem::replace(&mut *state, DispatchState::Prepared) {
            DispatchState::Prepared => {
                self.pending_cache_request = None;
                for mut input in selected.into_iter().rev() {
                    if let Some(deferred) = &mut input.deferred {
                        deferred.policy = InputPolicy::NextTurn;
                    }
                    self.pending_turns.push_front(input);
                }
                return;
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
                InputDisposition::Injected
            }
            DispatchState::Dispatching => {
                self.pending_cache_request = None;
                match plan.uncertain() {
                    Ok((_, events, _, _)) => turn.events.extend(events),
                    Err(error) => eprintln!("could not settle uncertain input; recovery will use claim: {error}"),
                }
                InputDisposition::Uncertain
            }
        };
        drop(state);
        for input in selected {
            if let Some(deferred) = input.deferred {
                let _ = deferred.disposition.send(disposition);
            }
        }
    }
}

pub(super) const MAX_STEP_INPUTS: usize = 8;
pub(super) const MAX_STEP_INPUT_BYTES: usize = 16 * 1024;

pub(super) fn step_input_byte_budget(turn: &ActiveTurn, window: Option<u64>, base_estimate: u64) -> usize {
    let usage = turn.last_usage.as_ref().map(compute_handoff_input_usage).map_or(0, |u| u.total_input_tokens);
    window.map_or(MAX_STEP_INPUT_BYTES, |limit| {
        // 输出预留最多占窗口一半：默认输出上限 128k 时，256k 窗口仍有余量，小窗口不会被预留吃光。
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

/// Shared predicate used by both `plan_step_input` and `queued_input_needs_its_own_run` so
/// non-text blocks (images), byte budget, and live target/routing mode agree 100%.
pub(super) fn can_join_next_step(
    head: &QueuedTurn,
    turn: &ActiveTurn,
    next_target: &ResolvedModelTarget,
    next_routing_mode: RoutingMode,
    remaining_budget: usize,
    has_store: bool,
    has_tower: bool,
) -> Option<usize> {
    if next_routing_mode != RoutingMode::InPlace {
        return None;
    }
    if turn.request.job_notification_meta.is_some()
        || turn.deferred_job_receipts.as_ref().is_some_and(|(_, ids)| !ids.is_empty())
        || (has_store && !has_tower)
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

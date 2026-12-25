//! Starts a turn: checks that it may run, chooses its model and builds its first messages.

use super::tier_choice::TierChoice;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Returns whether the session is busy with this turn now. If not, its caller has been told why.
    pub(super) async fn try_start_turn(&mut self, mut queued: QueuedTurn) -> bool {
        if !queued.request.job_notification_ids.is_empty() {
            match self.check_job_wake(queued.request).await {
                Ok(request) => queued.request = request,
                Err(error) => {
                    let _ = queued.reply.send(Err(error));
                    return false;
                }
            }
        }
        let request = &queued.request;
        let has_image = request.user_content.iter().any(|block| matches!(block, Block::Image { .. }));
        if request.user_input.trim().is_empty() && !has_image {
            self.refuse_turn(queued.reply, RuntimeError::EmptyTurnInput);
            return false;
        }
        let choice = match self.choose_tier(request) {
            Ok(choice) => choice,
            Err(rejection) => {
                self.refuse_turn(queued.reply, RuntimeError::Rejected(rejection));
                return false;
            }
        };
        let turn = self.new_turn(queued, choice);
        self.begin_turn(turn).await;
        true
    }

    /// Drops the notices that the model has read in the meantime and asks the store whether the rest may still wake
    /// the session.
    async fn check_job_wake(&mut self, mut request: TurnRequest) -> Result<TurnRequest, RuntimeError> {
        let store = Arc::clone(&self.store);
        let sid = self.session_id.to_string();
        let now = clock::now_ms();
        let checked = tokio::task::spawn_blocking(move || {
            prune_read_reports(&store, &sid, &mut request)?;
            let is_resume = request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "quota.resume");
            let route = request.job_notification_route.as_ref().map(|(a, p, m)| (a.as_str(), p.as_str(), m.as_str()));
            let allowed = store.read_with(|c| {
                harness_store::job_notifications::job_wake_allowed(
                    c,
                    &sid,
                    &request.job_notification_ids,
                    route,
                    is_resume,
                    now,
                )
            })?;
            if allowed {
                Ok(request)
            } else {
                Err(RuntimeError::JobWakeDeferred)
            }
        });
        checked.await.unwrap_or_else(|error| Err(RuntimeError::Store(format!("job wake check task failed: {error}"))))
    }

    /// Gives back a model that was borrowed for this turn, so that it does not leak into the next one.
    fn refuse_turn(&mut self, reply: Reply<TurnOutcome>, error: RuntimeError) {
        let _ = self.tier_router.on_turn_finished();
        self.next_step_routing_mode = RoutingMode::InPlace;
        self.state = SessionActorState::Idle;
        let _ = reply.send(Err(error));
    }

    fn new_turn(&mut self, queued: QueuedTurn, mut choice: TierChoice) -> ActiveTurn {
        let run_id = RunId(format!("{}-run-{}", self.session_id.0, self.next_run_seq));
        self.next_run_seq += 1;
        let active = self.tier_router.active().clone();
        if let Some(decision) = &mut choice.decision {
            decision.selected = active.tier;
            decision.selected_effort = Some(active.thinking);
            let message_id = queued.request.accepted_message_id.as_ref();
            self.backend.record_tier_decision(&self.session_id, &run_id, message_id, &active, decision);
        }
        self.tools.on_turn_start();
        self.tools.on_turn_context(queued.request.user_input.clone(), active.tier);

        let mut events = choice.events;
        events.push(PersistentEvent::RunStarted {
            run_id: run_id.clone(),
            input_ids: vec![queued.input_id.clone()],
            epoch_id: self.current_epoch_id(),
            tier: active.tier,
            backend: active.provider_id.0.clone(),
            model: active.model_id.clone(),
            thinking: active.thinking,
            budget_ref: BlobRef::from_bytes(b"{}", "application/json"),
            authorization_ref: "local".to_string(),
        });
        let (messages, deferred_job_receipts) = self.first_messages(&queued);
        let QueuedTurn { request, reply, .. } = queued;
        let changes_so_far = match &request.job_notification_meta {
            Some(notice) => notice["applied_file_changes"].as_u64().unwrap_or(0) as usize,
            None => {
                self.safety_retry_count = 0;
                self.safety_window_switched = false;
                self.safety_switch_pending = false;
                0
            }
        };
        ActiveTurn {
            messages,
            deferred_job_receipts,
            safety_retries: self.safety_retry_count,
            window_start_changes: changes_so_far,
            window_start_notes: self.distinct_note_count(),
            applied_file_changes: changes_so_far,
            override_outcomes: choice.overrides,
            slump_borrowed: choice.slump_borrowed,
            events,
            ..ActiveTurn::new(run_id, request, reply, active)
        }
    }

    /// The input as the model sees it, and the receipts of the job results that go with it.
    fn first_messages(&mut self, queued: &QueuedTurn) -> (Vec<Message>, Option<(MessageId, Vec<String>)>) {
        let request = &queued.request;
        let is_delegation = self.in_turn_rollover_limit.is_some();
        let source = match request.job_notification_meta {
            Some(_) => Provenance::CoreSynthetic,
            None => Provenance::User { device_id: queued.device_id.clone() },
        };
        let accepted_id = request.accepted_message_id.clone();
        let mut input = self.make_message_with_id(Role::User, request.content_blocks(), source, accepted_id);
        let mut tag = |kind: &str, payload: Value| {
            input.native_items.push(harness_types::NativeItem {
                backend: "harness".into(),
                kind: kind.into(),
                payload,
            });
        };
        if request.accepted_message_id.is_some() {
            tag("ingress_input", json!(queued.input_id));
        }
        if let Some(notice) = &request.job_notification_meta {
            tag("job_notification", notice.clone());
        }
        let is_user_message = request.job_notification_meta.is_none() && request.accepted_message_id.is_some();
        let receipts = (is_user_message && !is_delegation).then(|| self.attach_deferred_job_results(&mut input));
        input.is_pinned = is_delegation;

        let mut messages = vec![input];
        let notes: Vec<Block> = request
            .harness_notes
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(source, text)| Block::HarnessNote { source: source.clone(), text: text.clone() })
            .collect();
        if !notes.is_empty() {
            messages.push(self.make_message(Role::User, notes, Provenance::CoreSynthetic));
        }
        (messages, receipts)
    }

    /// Adds the job results that waited for the next user message to it, as many as fit, and returns their receipts.
    fn attach_deferred_job_results(&self, message: &mut Message) -> (MessageId, Vec<String>) {
        let mut receipts = Vec::new();
        let mut remaining = DEFERRED_JOB_BATCH_BYTES;
        match self.store.deferred_job_notifications(self.session_id.as_str(), DEFERRED_JOB_BATCH_ROWS, clock::now_ms())
        {
            Ok(results) => {
                for row in results {
                    let text = match serde_json::from_str::<Value>(&row.payload) {
                        Ok(payload) => render_deferred_job(&row.kind, &row.id, &payload),
                        Err(error) => {
                            eprintln!("invalid job notification {}: {error}", row.id);
                            continue;
                        }
                    };
                    let cost = text.len() + DEFERRED_JOB_NOTE_OVERHEAD;
                    if cost > remaining {
                        break;
                    }
                    remaining -= cost;
                    message.blocks.push(Block::HarnessNote { source: "background_job".into(), text });
                    receipts.push(row.id);
                }
            }
            Err(error) => eprintln!("could not offer deferred job results for {}: {error}", self.session_id),
        }
        (message.id.clone(), receipts)
    }

    /// Records the start of the turn and sends its first request.
    async fn begin_turn(&mut self, mut turn: ActiveTurn) {
        // Inputs accepted before this run started must not wait for its natural end either.
        if !self.pending_turns.is_empty()
            && self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id)
                != InputBoundary::NextTurn
        {
            turn.input_control.enqueue(false);
            if self.pending_turns.iter().any(|queued| queued.request.job_notification_meta.is_none()) {
                turn.input_control.mark_user_waiting();
            }
        }
        let from_user = turn.request.job_notification_meta.is_none();
        if let Err(error) = self.backend.on_turn_start(&self.session_id, &turn.run_id, &turn.events, from_user) {
            self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
            return;
        }
        // The accepted member notice already has an inbox record. Don't put it into
        // the delegation checkpoint before the lead processes it successfully.
        if self.in_turn_rollover_limit.is_some() && !self.is_lead_member_wake(&turn.request) {
            if let Err(error) = self.persist_delegation_segment(&mut turn).await {
                self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                return;
            }
        }
        self.launch_next_step(&mut turn).await;
        self.state = SessionActorState::Running;
        self.active_turn = Some(turn);
    }
}

//! Ends a turn: gives back what the run held, stores its messages and reports the result.

use super::tool_batch::unanswered_call;
use super::*;
use harness_store::job_notifications::{self, WakePause};

/// How a turn ended.
pub(super) struct TurnEnd {
    pub(super) status: RunStatus,
    /// The model that ran last. The router is back at the baseline when this is read.
    pub(super) target: ResolvedModelTarget,
    pub(super) caps: RequestCapabilities,
    /// The turn reported results of background jobs. It is stored in one transaction with the receipt for them.
    pub(super) notification: bool,
    /// The turn was a wake and failed: how long no job notice may wake the session.
    pub(super) wake_pause: Option<WakePause>,
    /// The model gave up and said what blocks it.
    pub(super) reported_blocker: bool,
    /// The `run.finished` event, still without the usage.
    pub(super) finished: PersistentEvent,
    error: Option<String>,
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn finish_turn(&mut self, mut turn: ActiveTurn, status: RunStatus, error: Option<String>) {
        let succeeded = status == RunStatus::Succeeded;
        if !succeeded {
            // For example over the step limit: the calls are in the history, but no tool has run.
            self.close_open_tool_calls(&mut turn, Vec::new(), "turn ended before tool results");
        }
        self.release_run(&turn);
        let target = turn.last_executed_target.take().unwrap_or_else(|| self.tier_router.active().clone());
        turn.note_tier_revert(self.tier_router.on_turn_finished());
        self.next_step_routing_mode = RoutingMode::InPlace;
        // From here on only a new window changes it.
        self.hot_cache_preserved = true;
        self.completed_turns += 1;
        let end = self.judge_end(&mut turn, status, error, target);
        self.strip_notes(&mut turn);

        if !succeeded && self.in_turn_rollover_limit.is_some() && !self.is_lead_member_wake(&turn.request) {
            if let Err(error) = self.persist_delegation_segment(&mut turn).await {
                turn.notify("TURN_PERSIST_SKIPPED", error.to_string());
            }
        }
        if end.notification && self.tower_engine.is_none() {
            let error = RuntimeError::Store("notification checkpoint requires a context tower".into());
            return self.close_after_turn(turn, error);
        }
        let seals = succeeded
            || end.notification
            || turn.closed_for_steer
            || (end.reported_blocker && self.in_turn_rollover_limit.is_none());
        if seals && self.tower_engine.is_some() {
            if let Err(error) = self.seal_turn(&mut turn, &end).await {
                return self.close_after_turn(turn, error);
            }
        }
        if matches!(end.wake_pause, Some(WakePause::Until(_))) {
            // The worker sets the timer.
            self.job_wake.notify_one();
        }

        // The checkpoint of this turn can be the start of the transaction that is squashed now.
        let squash_decision = self.judge_idle_squash(&turn, &end);
        let rejection = match &squash_decision {
            SquashDecision::Skip { rejection, .. } => rejection.clone(),
            SquashDecision::ExecuteSquash { .. } => None,
        };
        turn.rejections.extend(rejection.clone());
        let mut squash_outcome = None;
        let mut handoff_decision = None;
        if succeeded && self.tower_engine.is_some() {
            squash_outcome = if squash_decision.should_squash() {
                Some(self.squash_idle_window(&mut turn, &end).await)
            } else {
                rejection.map(SquashOutcome::Rejected)
            };
            handoff_decision = self.check_idle_window(&mut turn, &end).await;
        }
        if !succeeded && !end.notification {
            self.keep_unfinished_turn(&mut turn, &end).await;
        }

        self.report_turn(turn, end, squash_decision, squash_outcome, handoff_decision).await;
        Box::pin(self.start_next_queued_turn()).await;
    }

    /// Gives back what the run held and passes on what the next turn needs.
    fn release_run(&mut self, turn: &ActiveTurn) {
        if let Some(gate) = &self.behavior_gate {
            gate.lock().expect("behavior gate").finish_model_turn(self.session_id.as_str());
        }
        // Retires the lease of a native run even if the next run uses another provider.
        turn.input_control.hard_stop();
        if std::mem::take(&mut self.job_wake_deferred) {
            self.job_wake.notify_one();
        }
        self.pending_cache_request = None;
        // A job notice that directly follows this run continues its work, so it keeps the tier or model the user chose
        // for this turn only.
        let chosen = turn.request.override_selector.as_ref().filter(|chosen| chosen.duration == OverrideDuration::Turn);
        let next = self.pending_turns.front_mut().filter(|next| {
            next.request.job_notification_meta.is_some() && !next.steers() && next.request.override_selector.is_none()
        });
        if let (Some(chosen), Some(next)) = (chosen, next) {
            next.request.override_selector = Some(chosen.clone());
        }
    }

    fn judge_end(
        &mut self,
        turn: &mut ActiveTurn,
        status: RunStatus,
        error: Option<String>,
        target: ResolvedModelTarget,
    ) -> TurnEnd {
        let reason = error.as_deref().unwrap_or_default();
        let safety_block = reason.starts_with(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX);
        if safety_block {
            // The model confirmed the block, so no later turn may retry on its own.
            self.safety_retry_count = MAX_SAFETY_RETRIES;
        }
        let failed = status == RunStatus::Failed;
        let reported_blocker = failed && (safety_block || reason.starts_with(RUN_FINISHED_REASON_BLOCKER_PREFIX));
        let notification = !turn.request.job_notification_ids.is_empty();
        let wake_failed = notification
            && (status == RunStatus::Uncertain
                || (failed && turn.provider_failed && !turn.quota_recovery_scheduled)
                || (status != RunStatus::Succeeded && self.is_lead_member_wake(&turn.request)));
        let wake_pause = wake_failed.then(|| self.wake_pause(turn, failed));
        let finished = PersistentEvent::RunFinished {
            run_id: turn.run_id.clone(),
            status,
            reason: self.finish_reason(turn, status, error.as_deref(), &target),
            pending_input_ids: self.pending_turns.iter().map(|queued| queued.input_id.clone()).collect(),
            reverted_to_baseline_tier: turn.reverted_tier_name.take(),
            usage: None,
            truncation: if status == RunStatus::Succeeded { turn.truncation.clone() } else { None },
            retry_at_ms: match wake_pause {
                Some(WakePause::Until(at_ms)) => Some(at_ms),
                Some(WakePause::UntilUser) | None => None,
            },
        };
        let caps = self.backend.capabilities_for(&target.provider_id);
        TurnEnd { status, target, caps, notification, wake_pause, reported_blocker, finished, error }
    }

    /// Trouble that can pass by itself, like a lost connection or a machine too busy to start the model process, is
    /// tried again without the user.
    fn wake_pause(&self, turn: &ActiveTurn, failed: bool) -> WakePause {
        if !failed || !turn.failure_can_pass || self.is_lead_member_wake(&turn.request) {
            return WakePause::UntilUser;
        }
        let (sid, now) = (self.session_id.as_str(), clock::now_ms());
        let next = self.store.read_with(|conn| job_notifications::next_wake_pause(conn, sid, now));
        next.unwrap_or(WakePause::UntilUser)
    }

    fn finish_reason(
        &self,
        turn: &ActiveTurn,
        status: RunStatus,
        error: Option<&str>,
        target: &ResolvedModelTarget,
    ) -> String {
        if self.paused_for_quota(turn, status, target) {
            return RUN_FINISHED_REASON_QUOTA_PAUSED.to_string();
        }
        if let Some(reason) = &turn.end_reason {
            return reason.clone();
        }
        let nothing_said = turn.assistant_text.trim().is_empty() && turn.tool_outputs.is_empty();
        let reason = match status {
            RunStatus::Succeeded if nothing_said => RUN_FINISHED_REASON_EMPTY_RESPONSE,
            RunStatus::Succeeded if turn.truncation.is_some() => RUN_FINISHED_REASON_TRUNCATED,
            RunStatus::Succeeded => RUN_FINISHED_REASON_SUCCEEDED,
            RunStatus::Cancelled => error.unwrap_or(RUN_FINISHED_REASON_CANCELLED),
            RunStatus::Failed | RunStatus::Uncertain => error.unwrap_or(RUN_FINISHED_REASON_FAILED),
        };
        reason.to_string()
    }

    /// Whether the run ended to wait for its quota. Only a wrap notice that the backend confirms counts, not what the
    /// model wrote, a warning about a percentage, a weekly reminder or an older wait.
    fn paused_for_quota(&self, turn: &ActiveTurn, status: RunStatus, target: &ResolvedModelTarget) -> bool {
        fn wrap_notice(request: &TurnRequest) -> Option<&Value> {
            let meta = request.job_notification_meta.as_ref().filter(|meta| meta["kind"] == "quota.wrap");
            meta.filter(|_| !request.job_notification_ids.is_empty())
        }
        // A wrap is a run of its own, or it closes the native run before it at the next boundary.
        let steered = turn.end_reason.as_deref() == Some("user_steered");
        let at_boundary = steered || turn.end_reason.as_deref() == Some("batch_boundary");
        let next = self.pending_turns.front().filter(|_| at_boundary).and_then(|next| wrap_notice(&next.request));
        let cut_by_wrap = status == RunStatus::Cancelled && steered && next.is_some();
        (status == RunStatus::Succeeded || cut_by_wrap)
            && self.backend.quota_pause_confirmed(
                &self.session_id,
                &turn.run_id,
                target,
                next.or_else(|| wrap_notice(&turn.request)),
            )
    }

    /// The user reads the answer without the notes in it.
    fn strip_notes(&self, turn: &mut ActiveTurn) {
        if !self.features.enable_inline_notes || self.tower_engine.is_none() {
            return;
        }
        for text in [&mut turn.assistant_text, &mut turn.final_assistant_text] {
            if text.contains("<note") {
                *text = harness_context::extract_notes(text, &self.features).cleaned_text;
            }
        }
    }

    /// No queued turn may start ahead of a job notice whose result is not stored. The notice stays pending in the
    /// store, and the next start of the session picks it up.
    fn close_after_turn(&mut self, mut turn: ActiveTurn, error: RuntimeError) {
        self.state = SessionActorState::Closed;
        if let Some(reply) = turn.reply.take() {
            let _ = reply.send(Err(error));
        }
    }

    /// Keeps the measured size of the window and the messages of a turn that did not succeed.
    async fn keep_unfinished_turn(&mut self, turn: &mut ActiveTurn, end: &TurnEnd) {
        let sample = turn.window_sample(end.status);
        if sample > 0 {
            if self.can_keep_interrupted_sample(sample) {
                self.apply_context_sample(sample);
            }
            self.last_cache_activity_ms = Some(self.clock.now_ms());
        }
        if turn.closed_for_steer || self.in_turn_rollover_limit.is_some() || self.tower_engine.is_none() {
            return;
        }
        let failed = end.status == RunStatus::Failed;
        let stored = if failed && turn.quota_recovery_scheduled && end.target.thinking == ThinkingLevel::Persistent {
            // The provider cannot continue a step of this kind. The user's input and the completed exchanges are kept,
            // but not a reply that broke off.
            self.persist_turn_segment(turn, "ckpt-persistent-quota", None).await
        } else if !end.reported_blocker && (failed || end.status == RunStatus::Cancelled) {
            self.keep_interrupted_input(turn, end.status).await
        } else {
            Ok(())
        };
        if let Err(error) = stored {
            turn.notify("TURN_PERSIST_SKIPPED", error.to_string());
        }
    }

    // API tools are paired by close_open_tool_calls before this point. A bridge owns
    // its transcript and prompts with the trailing user run, so keep its old boundary.
    pub(super) async fn keep_interrupted_input(
        &mut self,
        turn: &mut ActiveTurn,
        status: RunStatus,
    ) -> Result<(), RuntimeError> {
        let api = self.owns_tool_loop(turn);
        if !api {
            if status != RunStatus::Cancelled {
                return Ok(());
            }
            turn.messages.retain(|m| m.role == Role::User && matches!(m.source, Provenance::User { .. }));
            if turn.messages.is_empty() {
                return Ok(());
            }
        }
        if turn.deferred_job_receipts.is_some() {
            for message in &mut turn.messages {
                message
                    .blocks
                    .retain(|block| !matches!(block, Block::HarnessNote { source, .. } if source == "background_job"));
            }
        }
        let failed = status == RunStatus::Failed;
        let mut text = if api {
            // Earlier steps already have their own assistant messages. Only close
            // with the interrupted attempt's text, never its reasoning or tool calls.
            std::mem::take(&mut turn.interrupted_text)
        } else {
            self.backend.streamed_assistant_text(&turn.run_id).unwrap_or_else(|| turn.assistant_text.clone())
        };
        if text.is_empty() {
            text = if failed {
                "(The last turn failed and is not finished.)"
            } else {
                "(The last turn was cancelled and is not finished.)"
            }
            .into();
        } else if api {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&text);
        }
        let mut closing = self.make_message_with_id(
            Role::Assistant,
            vec![Block::Text { text }],
            Provenance::CoreSynthetic,
            Some(MessageId::new(format!("msg_{}", turn.run_id.as_str()))),
        );
        closing.complete = false;
        turn.messages.push(closing);
        let prefix = if failed { "ckpt-failed" } else { "ckpt-cancelled" };
        self.persist_turn_segment(turn, prefix, self.last_canonical_input_usage).await
    }

    /// Meters the run, goes idle and answers the caller.
    async fn report_turn(
        &mut self,
        mut turn: ActiveTurn,
        end: TurnEnd,
        squash_decision: SquashDecision,
        squash_outcome: Option<SquashOutcome>,
        handoff_decision: Option<HandoffDecision>,
    ) {
        // A turn with a job notice was metered in the transaction that stored it, together with its last event.
        if !end.notification {
            let mut finished = end.finished;
            if let PersistentEvent::RunFinished { usage, .. } = &mut finished {
                *usage = meter_run(Arc::clone(&self.store), &self.session_id, &turn.run_id, end.status).await;
            }
            turn.events.push(finished);
        }

        self.state = SessionActorState::Idle;
        self.cache_keeper.background(self.tools.has_background_work());
        if let Some((request, _)) = &self.cache_request {
            self.cache_keeper.set_quota_wake(self.backend.cache_keepalive_quota_wake(request));
        }
        if end.status == RunStatus::Succeeded && self.hot_cache_preserved {
            self.save_cache(true);
        }
        self.publish_cache_status(false);

        let Some(reply) = turn.reply.take() else { return };
        let assembled = turn.last_assembled.as_ref();
        let _ = reply.send(Ok(TurnOutcome {
            run_id: turn.run_id,
            status: end.status,
            assistant_text: turn.assistant_text,
            final_assistant_text: turn.final_assistant_text,
            steps_executed: turn.steps_executed,
            effective_target: end.target,
            post_turn_target: self.tier_router.active().clone(),
            baseline_target: self.tier_router.baseline().clone(),
            reverted_to_baseline: turn.reverted_in_turn,
            squash_triggered: squash_decision.should_squash(),
            squash_decision,
            hot_cache_preserved: self.hot_cache_preserved,
            applied_file_changes: turn.applied_file_changes,
            override_outcomes: turn.override_outcomes,
            slump_escalations: turn.slump_escalations,
            cache_downgrades: turn.cache_downgrades,
            warnings: turn.warnings,
            rejections: turn.rejections,
            tool_outputs: turn.tool_outputs,
            events: turn.events,
            error: end.error,
            epoch_no: self.current_epoch_no(),
            prefix_blake3: assembled.map(|context| context.prefix_blob.blake3.clone()),
            canonical_blake3: assembled.map(|context| context.canonical_blob.blake3.clone()),
            squash_outcome,
            handoff_decision,
        }));
    }

    /// Gives every open call of the last assistant message a cancelled result, together with `results`. Providers refuse
    /// a history with an open call.
    pub(super) fn close_open_tool_calls(&mut self, turn: &mut ActiveTurn, mut results: Vec<Block>, reason: &str) {
        let Some(pos) = turn.messages.iter().rposition(|m| m.role == Role::Assistant) else {
            return;
        };
        let answered: Vec<CallId> = turn.messages[pos + 1..]
            .iter()
            .flat_map(|m| m.blocks.iter())
            .chain(results.iter())
            .filter_map(|block| match block {
                Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        let open: Vec<CallId> = turn.messages[pos]
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { call_id, .. } if !answered.contains(call_id) => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        results.extend(open.into_iter().map(|call_id| unanswered_call(call_id, format!("CANCELLED: {reason}"))));
        if results.is_empty() {
            return;
        }
        let message = self.make_message(Role::Tool, results, Provenance::CoreSynthetic);
        turn.messages.push(message);
    }
}

/// Books the end of the run in the usage tables and returns what the run used. A failure only costs the numbers.
async fn meter_run(
    store: Arc<Store>,
    session_id: &SessionId,
    run_id: &RunId,
    status: RunStatus,
) -> Option<harness_types::TurnUsageSummary> {
    let (session, run) = (session_id.to_string(), run_id.to_string());
    let metered = tokio::task::spawn_blocking(move || {
        let payload = json!({"status": status});
        let finished_at = clock::now_ms();
        store.write_with(move |tx, _| {
            harness_store::metering::project_event_in_tx(
                tx,
                &session,
                "run.finished",
                Some(&run),
                &payload,
                finished_at,
            )?;
            harness_store::metering::summarize_run_usage_in_tx(tx, &run)
        })
    })
    .await;
    match metered {
        Ok(Ok(summary)) => return summary,
        Ok(Err(error)) => eprintln!("metering run finish failed for {}: {error}", run_id.as_str()),
        Err(error) => eprintln!("metering run finish task failed for {}: {error}", run_id.as_str()),
    }
    None
}

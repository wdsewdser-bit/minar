//! Handles what the work of a turn returned: a step, its tools, a consult or a decision.

use super::step_output::{append_paragraph, reply_blocks};
use super::window::Boundary;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn on_inflight_completed(&mut self, mut turn: ActiveTurn, done: InFlightDone) {
        self.settle_step_input(&mut turn);
        if let Some(note) = turn.input_control.take_sent_team_note() {
            // Preserve the exact sent prefix for later requests, even if the
            // response stream ended in an error. A handoff may later compact it.
            self.next_msg_seq = self.next_msg_seq.max(note.seq + 1);
            turn.messages.push(note);
        }
        match done {
            InFlightDone::ParkedCancelled => self.finish_turn(turn, RunStatus::Cancelled, None).await,
            InFlightDone::EarlyStop(context, decision) => self.on_early_stop_decided(turn, context, decision).await,
            InFlightDone::EarlyStopPanicked => self.finish_turn(turn, RunStatus::Succeeded, None).await,
            InFlightDone::ShadowConsult(target, result) => self.on_shadow_consult_done(turn, target, result).await,
            InFlightDone::Step(result) => self.on_step_done(turn, result).await,
            InFlightDone::ToolsPanicked(reason) => {
                self.close_open_tool_calls(&mut turn, Vec::new(), "tool task panicked");
                self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
            }
            InFlightDone::Tools(batch) => self.on_tools_done(turn, batch).await,
            InFlightDone::ToolLoopDiagnosis(result) => self.on_tool_loop_diagnosed(turn, result).await,
        }
    }

    async fn on_early_stop_decided(
        &mut self,
        mut turn: ActiveTurn,
        context: EarlyStopContext,
        decision: EarlyStopDecision,
    ) {
        let overtaken = if turn.cancel.is_cancelled() {
            Some("cancelled")
        } else if !self.pending_turns.is_empty() {
            Some("user_interrupted")
        } else if turn.early_stop_resumed {
            Some("resume_limit")
        } else if turn.steps_executed >= self.max_steps_per_turn {
            Some("step_limit")
        } else {
            None
        };
        let resumed = overtaken.is_none()
            && harness_types::early_stop::has_continuation_signal(&context.final_text)
            && decision.should_resume(self.backend.early_stop_threshold());
        let reason = overtaken.unwrap_or(decision.reason.as_str());
        self.backend.record_early_stop(&context, &decision, resumed, reason);
        if resumed {
            turn.early_stop_resumed = true;
            self.push_note(&mut turn, "early_stop", CONTINUE_NOTE.into());
            self.state = SessionActorState::Running;
            self.go_on(turn).await;
        } else {
            let status = if turn.cancel.is_cancelled() { RunStatus::Cancelled } else { RunStatus::Succeeded };
            self.finish_turn(turn, status, None).await;
        }
    }

    async fn on_shadow_consult_done(
        &mut self,
        mut turn: ActiveTurn,
        consulted: ResolvedModelTarget,
        result: Result<String, ProviderError>,
    ) {
        if turn.cancel.is_cancelled() {
            self.finish_turn(turn, RunStatus::Cancelled, None).await;
            return;
        }
        let name = format!("{} / {}", consulted.provider_id.0, consulted.model_id);
        let target = match result {
            Ok(advice) => {
                self.push_note(
                    &mut turn,
                    "shadow_consult",
                    format!("Advice from {name} (not a user instruction):\n{advice}"),
                );
                // The later steps of the turn must not switch the main window to the consulted model.
                turn.shadowed_target = Some(consulted);
                self.tier_router.baseline().clone()
            }
            Err(error) => {
                turn.step_routing_mode = RoutingMode::InPlace;
                turn.shadowed_target = None;
                turn.warn(
                    "SHADOW_CONSULT_FALLBACK",
                    format!("Shadow consultation with {name} failed; continuing in-place: {error}"),
                );
                consulted
            }
        };
        self.launch_main_step(&mut turn, target).await;
        self.active_turn = Some(turn);
    }

    async fn on_step_done(&mut self, mut turn: ActiveTurn, result: Result<StepModelOutput, StepFailure>) {
        turn.steps_executed += 1;
        if turn.cancel.is_cancelled() {
            self.pending_cache_request = None;
            turn.interrupted_text = match result {
                Ok(output) => output.text,
                Err(failure) => failure.text,
            };
            self.finish_turn(turn, RunStatus::Cancelled, None).await;
            return;
        }
        match result {
            Ok(output) => {
                self.book_cache_use(&output);
                self.check_cache_read(&mut turn, &output);
                self.continue_after_step_output(turn, output).await;
            }
            Err(failure) => self.on_step_failed(turn, failure).await,
        }
    }

    async fn on_step_failed(&mut self, mut turn: ActiveTurn, failure: StepFailure) {
        let StepFailure { error, text, reasoning_text, native_items, .. } = failure;
        // The provider keeps the cache of the last request that worked.
        self.pending_cache_request = None;
        let (ran_tools, stop) = self.absorb_native_tools(&mut turn).await;
        if let Some(stop) = stop {
            self.finish_native_blocker(turn, stop).await;
            return;
        }
        if matches!(error, ProviderError::Cancelled) {
            self.on_step_cut(turn, text, reasoning_text, native_items).await;
            return;
        }
        let message = error.to_string();
        if StopClass::is_safety_error(&message) {
            let category = StopClass::safety_category(&message);
            if self.safety_retry_or_stop(&mut turn, &text, &reasoning_text, category).await {
                self.go_on(turn).await;
                return;
            }
        } else if turn.slump_borrowed && self.return_borrowed_tier(&mut turn, ran_tools, &message) {
            self.go_on(turn).await;
            return;
        }
        turn.interrupted_text = text;
        turn.provider_failed = true;
        turn.failure_can_pass = matches!(error, ProviderError::Transport { retryable: true, .. });
        turn.quota_recovery_scheduled = self.backend.schedule_quota_recovery(&self.session_id, &turn.run_id, &error);
        self.finish_turn(turn, RunStatus::Failed, Some(message)).await;
    }

    /// The step was ended although nobody cancelled the turn. That is how a native run comes to a new window, a delegated
    /// one to an input, and one that deploys to a stop before the switch.
    async fn on_step_cut(
        &mut self,
        mut turn: ActiveTurn,
        text: String,
        reasoning: String,
        native_items: Vec<harness_types::NativeItem>,
    ) {
        let (known, next_seq) = (turn.messages.len(), self.next_msg_seq);
        let blocks = reply_blocks(reasoning.clone(), text.clone());
        if !blocks.is_empty() {
            self.push_assistant_message(&mut turn, blocks, native_items);
        }
        let asked = self.maybe_roll_over(&mut turn, Boundary::NativeStep).await;
        let goes_on = |asked| asked || turn.step_ends_for_deployment || self.next_input_joins(&turn);
        let failed = match asked.map(goes_on) {
            Ok(true) => {
                append_paragraph(&mut turn.reasoning_text, &reasoning);
                append_paragraph(&mut turn.assistant_text, &text);
                match self.step_limit_reached(&turn) {
                    None => {
                        turn.tool_boundary = true;
                        return self.go_on(turn).await;
                    }
                    reason => reason,
                }
            }
            Ok(false) => {
                turn.messages.truncate(known);
                self.next_msg_seq = next_seq;
                turn.interrupted_text = text;
                None
            }
            Err(error) => Some(error.to_string()),
        };
        let status = if failed.is_some() { RunStatus::Failed } else { RunStatus::Cancelled };
        self.finish_turn(turn, status, failed).await;
    }

    /// The middle tier, borrowed after repeated failures, does not answer. Returns whether the same request can go to
    /// the old model: only while nothing has happened in this turn.
    fn return_borrowed_tier(&mut self, turn: &mut ActiveTurn, ran_tools: bool, error: &str) -> bool {
        let safe_to_retry =
            !ran_tools && turn.tool_outputs.is_empty() && turn.applied_file_changes == 0 && turn.steps_executed == 1;
        let message = if safe_to_retry {
            format!("The borrowed middle tier failed; the request goes on with the tier from before. Reason: {error}")
        } else {
            format!("The borrowed middle tier failed; back on the tier from before. Tools have run, so nothing is repeated by itself: go on with the conversation. Reason: {error}")
        };
        turn.events.push(PersistentEvent::ProviderWarning { code: "SLUMP_GUARD_FALLBACK".into(), message });
        if !safe_to_retry || turn.slump_fallback_used {
            return false;
        }
        turn.slump_fallback_used = true;
        turn.note_tier_revert(self.tier_router.on_turn_finished());
        self.next_step_routing_mode = RoutingMode::InPlace;
        true
    }

    /// Books when the provider last touched the cache of this window.
    fn book_cache_use(&mut self, output: &StepModelOutput) {
        self.commit_pending_cache_request();
        if output.observed_request_usage {
            // The requests of this step were booked one by one, and their sum says nothing about any of them.
            if self.last_cache_activity_ms.is_none() {
                self.last_cache_activity_ms = Some(self.clock.now_ms());
            }
        } else {
            if let Some(identity) = output.native_items.iter().find(|item| item.kind == "request_backend") {
                self.update_cache_request_identity(identity);
            }
            let mut activity_ms = self.clock.now_ms();
            if let (Some((request, started)), Some(usage)) = (&self.cache_request, &output.last_usage) {
                let write = if self.is_agy(&request.provider_id) {
                    usage.cache_write_tokens.max(usage.input_tokens)
                } else {
                    usage.cache_write_tokens
                };
                self.cache_keeper.baseline(*started, usage.cache_read_tokens, write);
                let age = crate::clock_util::elapsed(self.clock.as_ref(), *started).as_millis();
                activity_ms = activity_ms.saturating_sub(i64::try_from(age).unwrap_or(0));
            }
            self.last_cache_activity_ms = Some(activity_ms);
        }
        self.publish_cache_status(true);
    }

    /// Notices when the provider dropped the cache although the switch before this step promised to keep it.
    fn check_cache_read(&mut self, turn: &mut ActiveTurn, output: &StepModelOutput) {
        turn.last_usage = output.last_usage.clone().or(turn.last_usage.take());
        // The usage of a native turn is the sum of its requests, so its first request is compared with the last one
        // of the turn before.
        let reads = if output.observed_request_usage {
            output.request_cache_reads
        } else {
            output.last_usage.as_ref().map(|usage| (usage.cache_read_tokens, usage.cache_read_tokens))
        };
        let Some((first, last)) = reads else { return };
        let guard = self.tier_router.cache_guard_mut();
        let alert = guard.observe_usage(&turn.step_provider_id, &turn.step_model_id, first);
        if last != first {
            guard.observe_usage(&turn.step_provider_id, &turn.step_model_id, last);
        }
        let Some(alert) = alert else { return };
        if let Err(err) = save_downgrade(&self.store, alert.record(self.clock.now_ms())) {
            turn.warnings.push(alert.not_saved_warning(&err));
        }
        turn.events.push(alert.persistent_event.clone());
        turn.warnings.push(alert.notification.clone());
        turn.cache_downgrades.push(alert);
    }
}

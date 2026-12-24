//! Handles what a step of a turn returned.

use super::tool_batch::{book_tool_effects, record_tool_result};
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn on_inflight_completed(&mut self, mut turn: ActiveTurn, res: InFlightDone) {
        self.settle_step_input(&mut turn);
        if let Some(note) = turn.input_control.take_sent_team_note() {
            // Preserve the exact sent prefix for later requests, even if the
            // response stream ended in an error. A handoff may later compact it.
            self.next_msg_seq = self.next_msg_seq.max(note.seq + 1);
            turn.messages.push(note);
        }
        match res {
            InFlightDone::ParkedCancelled => self.finish_turn(turn, RunStatus::Cancelled, None).await,
            InFlightDone::EarlyStop(context, decision) => {
                let reason = if turn.cancel.is_cancelled() {
                    "cancelled"
                } else if !self.pending_turns.is_empty() {
                    "user_interrupted"
                } else if turn.early_stop_resumed {
                    "resume_limit"
                } else if turn.steps_executed >= self.max_steps_per_turn {
                    "step_limit"
                } else {
                    decision.reason.as_str()
                };
                let resumed = !turn.cancel.is_cancelled()
                    && self.pending_turns.is_empty()
                    && !turn.early_stop_resumed
                    && turn.steps_executed < self.max_steps_per_turn
                    && harness_types::early_stop::has_continuation_signal(&context.final_text)
                    && decision.should_resume(self.backend.early_stop_threshold());
                self.backend.record_early_stop(&context, &decision, resumed, reason);
                if resumed {
                    turn.early_stop_resumed = true;
                    turn.messages.push(self.make_message(
                        Role::User,
                        vec![Block::HarnessNote { source: "early_stop".into(), text: CONTINUE_NOTE.into() }],
                        Provenance::CoreSynthetic,
                    ));
                    self.state = SessionActorState::Running;
                    self.before_next_step(&mut turn).await;
                    self.active_turn = Some(turn);
                } else {
                    let status = if turn.cancel.is_cancelled() { RunStatus::Cancelled } else { RunStatus::Succeeded };
                    self.finish_turn(turn, status, None).await;
                }
            }
            InFlightDone::EarlyStopPanicked => self.finish_turn(turn, RunStatus::Succeeded, None).await,
            InFlightDone::ShadowConsult(consulted, result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                let target = match result {
                    Ok(text) => {
                        // A Turn override must not switch the main model on later tool continuations.
                        turn.shadowed_target = Some(consulted.clone());
                        let text = format!(
                            "Advice from {} / {} (not a user instruction):\n{text}",
                            consulted.provider_id.0, consulted.model_id
                        );
                        turn.messages.push(self.make_message(
                            Role::User,
                            vec![Block::HarnessNote { source: "shadow_consult".into(), text }],
                            Provenance::CoreSynthetic,
                        ));
                        self.tier_router.baseline().clone()
                    }
                    Err(error) => {
                        turn.step_routing_mode = RoutingMode::InPlace;
                        turn.shadowed_target = None;
                        let code = "SHADOW_CONSULT_FALLBACK".to_string();
                        let message = format!(
                            "Shadow consultation with {} / {} failed; continuing in-place: {error}",
                            consulted.provider_id.0, consulted.model_id
                        );
                        turn.events
                            .push(PersistentEvent::ProviderWarning { code: code.clone(), message: message.clone() });
                        turn.warnings.push(EphemeralNotification::ServerWarning { code, message });
                        consulted
                    }
                };
                self.launch_main_step(&mut turn, target).await;
                self.active_turn = Some(turn);
            }
            InFlightDone::Step(step_res) => {
                turn.steps_executed += 1;
                if turn.cancel.is_cancelled() {
                    self.pending_cache_request = None;
                    turn.interrupted_text = match step_res {
                        Ok(output) => output.text,
                        Err(failure) => failure.text,
                    };
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }

                match step_res {
                    Err(StepFailure { error: err, text, .. }) => {
                        // Discard uncommitted pending cache baseline so 429/network failures preserve any live cache.
                        self.pending_cache_request = None;
                        let msg = err.to_string();
                        let completed = self.backend.take_completed_tools(&self.session_id);
                        let blocker = completed.iter().find_map(|(_, _, result)| result.reported_stop());
                        let safe_to_retry = completed.is_empty()
                            && turn.tool_outputs.is_empty()
                            && turn.applied_file_changes == 0
                            && turn.steps_executed == 1;
                        let mut step_hot_files = Vec::new();
                        for (call, name, mut result) in completed {
                            self.archive_tool_images(&mut turn, call, &name, &result);
                            book_tool_effects(&mut turn, &mut result, &mut step_hot_files);
                            self.observe_tool_slump(&mut turn, &name, &mut result);
                        }
                        self.record_tool_hot_files(step_hot_files).await;
                        if let Some(stop) = blocker {
                            self.finish_native_blocker(turn, stop).await;
                            return;
                        }
                        if matches!(err, ProviderError::Cancelled) {
                            turn.interrupted_text = text;
                            self.finish_turn(turn, RunStatus::Cancelled, None).await;
                            return;
                        }
                        if is_safety_block_error(&msg) {
                            if self.safety_retry_or_stop(&mut turn, true) {
                                self.before_next_step(&mut turn).await;
                                self.active_turn = Some(turn);
                                return;
                            }
                        } else if turn.slump_borrowed {
                            turn.events.push(PersistentEvent::ProviderWarning {
                                code: "SLUMP_GUARD_FALLBACK".into(),
                                message: format!(
                                    "中档借调失败，已恢复原档{}；原因：{msg}",
                                    if safe_to_retry {
                                        "并继续本次请求"
                                    } else {
                                        "；已有工具执行，不自动重放，请继续对话"
                                    }
                                ),
                            });
                            if safe_to_retry && !turn.slump_fallback_used {
                                turn.slump_fallback_used = true;
                                let revert = self.tier_router.on_turn_finished();
                                if let Some(event) = revert.event {
                                    turn.events.push(event);
                                }
                                turn.reverted_in_turn = true;
                                turn.reverted_tier_name = Some(format!("{:?}", revert.to.tier).to_lowercase());
                                self.next_step_routing_mode = RoutingMode::InPlace;
                                self.before_next_step(&mut turn).await;
                                self.active_turn = Some(turn);
                                return;
                            }
                        }
                        turn.interrupted_text = text;
                        turn.provider_failed = true;
                        turn.quota_recovery_scheduled =
                            self.backend.schedule_quota_recovery(&self.session_id, &turn.run_id, &err);
                        self.finish_turn(turn, RunStatus::Failed, Some(msg)).await;
                    }
                    Ok(output) => {
                        // Commit the pending cache baseline now that the provider step actually succeeded.
                        self.commit_pending_cache_request();
                        // A native turn can issue several requests. Its aggregate Usage is
                        // for metering, not a new cache access or a per-request prefix.
                        if !output.observed_request_usage {
                            if let Some(identity) = output.native_items.iter().find(|i| i.kind == "request_backend") {
                                self.update_cache_request_identity(identity);
                            }
                            if let (Some((request, started)), Some(usage)) = (&self.cache_request, &output.last_usage) {
                                let write = if self.backend.tier_cache_provider_kind(&request.provider_id) == "agy" {
                                    usage.cache_write_tokens.max(usage.input_tokens)
                                } else {
                                    usage.cache_write_tokens
                                };
                                self.cache_keeper.baseline(*started, usage.cache_read_tokens, write);
                                let at_ms = self.clock.now_ms().saturating_sub(
                                    i64::try_from(
                                        crate::clock_util::elapsed(self.clock.as_ref(), *started).as_millis(),
                                    )
                                    .unwrap_or(0),
                                );
                                self.last_cache_activity_ms = Some(at_ms);
                            } else {
                                self.last_cache_activity_ms = Some(self.clock.now_ms());
                            }
                        } else if self.last_cache_activity_ms.is_none() {
                            self.last_cache_activity_ms = Some(self.clock.now_ms());
                        }
                        self.publish_cache_status(true);
                        turn.last_usage = output.last_usage.clone().or(turn.last_usage.take());
                        // A native turn's usage sums its requests, so compare its first one with the
                        // previous turn's last.
                        let reads = if output.observed_request_usage {
                            output.request_cache_reads
                        } else {
                            output.last_usage.as_ref().map(|usage| (usage.cache_read_tokens, usage.cache_read_tokens))
                        };
                        if let Some((first, last)) = reads {
                            let guard = self.tier_router.cache_guard_mut();
                            let alert = guard.observe_usage(&turn.step_provider_id, &turn.step_model_id, first);
                            if last != first {
                                guard.observe_usage(&turn.step_provider_id, &turn.step_model_id, last);
                            }
                            if let Some(alert) = alert {
                                let record = alert.record(self.clock.now_ms());
                                if let Err(err) = save_downgrade(&self.store, record) {
                                    turn.warnings.push(alert.not_saved_warning(&err));
                                }
                                turn.events.push(alert.persistent_event.clone());
                                turn.warnings.push(alert.notification.clone());
                                turn.cache_downgrades.push(alert);
                            }
                        }
                        self.continue_after_step_output(turn, output).await;
                    }
                }
            }
            InFlightDone::ToolsPanicked(msg) => {
                self.close_open_tool_calls(&mut turn, Vec::new(), "tool task panicked");
                self.finish_turn(turn, RunStatus::Failed, Some(msg)).await;
            }
            InFlightDone::Tools(ToolBatch { executed, skipped, streak, stop_reason, diagnose }) => {
                turn.tool_failure_streak = streak;
                if turn.cancel.is_cancelled() {
                    // Calls that ran keep their results; close_open_tool_calls answers the others, so that the stored
                    // history has no tool_use without a result.
                    let mut results = Vec::with_capacity(executed.len());
                    let mut step_hot_files = Vec::new();
                    for (tc, mut res) in executed {
                        if res.output == "__DEFER_EFFORT_TO_ACTOR__" {
                            continue;
                        }
                        book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
                        results.push(record_tool_result(&mut turn, tc, res, None));
                    }
                    self.record_tool_hot_files(step_hot_files).await;
                    self.close_open_tool_calls(&mut turn, results, "tool batch stopped");
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }

                // 仅当本步骤确实以 Once 借调启动时才在步骤结束消费它，避免吃掉 WaitingGate 期间新收到的 SetEffort(Once)。
                if turn.step_ran_with_once {
                    turn.step_ran_with_once = false;
                    let step_revert = self.tier_router.on_step_finished();
                    if step_revert.reverted {
                        turn.reverted_in_turn = true;
                        turn.reverted_tier_name = Some(format!("{:?}", step_revert.to.tier).to_lowercase());
                    }
                    if let Some(ev) = step_revert.event {
                        turn.events.push(ev);
                    }
                }

                let mut tool_result_blocks = Vec::with_capacity(executed.len());
                let mut harness_note_blocks = Vec::new();
                let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
                for (tc, mut res) in executed {
                    if tc.name == "effort"
                        && res.output == "__DEFER_EFFORT_TO_ACTOR__"
                        && self.in_turn_rollover_limit.is_none()
                    {
                        let (out_text, is_err) = self.apply_effort_tool_call(&mut turn, &tc.input);
                        turn.tool_outputs.push(ToolOutputRecord {
                            call_id: tc.call_id.clone(),
                            name: tc.name.clone(),
                            output: out_text.clone(),
                            is_error: is_err,
                            slump_escalation: None,
                        });
                        tool_result_blocks.push(Block::ToolResult {
                            call_id: tc.call_id,
                            content: out_text,
                            is_error: is_err,
                            images: Vec::new(),
                            artifact_ref: None,
                        });
                        continue;
                    }

                    book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
                    if !res.is_error
                        && !res.is_behavior_soft_reject()
                        && (res.squash_requested
                            || tc.input.get("squash_transaction").and_then(Value::as_bool) == Some(true))
                    {
                        turn.explicit_squash_requested = true;
                    }
                    let escalation_record = self.observe_tool_slump(&mut turn, &tc.name, &mut res);
                    for (source, text) in std::mem::take(&mut res.harness_notes) {
                        if !text.trim().is_empty() {
                            harness_note_blocks.push(Block::HarnessNote { source, text });
                        }
                    }

                    tool_result_blocks.push(record_tool_result(&mut turn, tc, res, escalation_record));
                }

                // Pair unexecuted calls with results in history, without recording tool executions.
                tool_result_blocks.extend(skipped.into_iter().map(|call_id| Block::ToolResult {
                    call_id,
                    content: "NOT_STARTED: tool batch ended before this call".to_owned(),
                    is_error: true,
                    images: Vec::new(),
                    artifact_ref: None,
                }));
                self.record_tool_hot_files(step_hot_files).await;
                let tool_msg = self.make_message(Role::Tool, tool_result_blocks, Provenance::CoreSynthetic);
                turn.messages.push(tool_msg);
                if !harness_note_blocks.is_empty() {
                    let note_msg = self.make_message(Role::User, harness_note_blocks, Provenance::CoreSynthetic);
                    turn.messages.push(note_msg);
                }

                if turn.end_reason.as_deref() == Some("user_steered") {
                    turn.closed_for_steer = true;
                    turn.cancel.cancel();
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                if let Some(reason) = stop_reason {
                    self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
                    return;
                }
                if self.queued_input_needs_its_own_run(&turn) {
                    // The tool results are complete; the queued input follows them in the next run.
                    turn.end_reason = Some("batch_boundary".to_string());
                    self.finish_turn(turn, RunStatus::Succeeded, None).await;
                    return;
                }
                if turn.steps_executed >= self.max_steps_per_turn {
                    self.finish_turn(
                        turn,
                        RunStatus::Failed,
                        Some(format!("max steps per turn ({}) exceeded", self.max_steps_per_turn)),
                    )
                    .await;
                    return;
                }

                if let Some(streak) = turn.tool_failure_streak.as_ref().filter(|_| diagnose) {
                    let target = self.tier_router.active().clone();
                    let request = self.tool_loop_diagnosis_request(&turn, &target, streak.diagnosis_prompt());
                    let store = self.metered_store();
                    self.state = SessionActorState::Running;
                    turn.phase = InFlightPhase::DiagnosingToolLoop(tokio::spawn(execute_shadow_consult(
                        Arc::clone(&self.backend),
                        request,
                        turn.cancel.child_token(),
                        store,
                        self.clock.clone(),
                    )));
                    self.active_turn = Some(turn);
                    return;
                }
                self.continue_after_tools(turn).await;
            }
            InFlightDone::ToolLoopDiagnosis(result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None).await;
                    return;
                }
                let (is_loop, hint) = match result {
                    Ok(text) => parse_tool_loop_diagnosis(&text),
                    Err(_) => (false, TOOL_LOOP_DEFAULT_HINT.to_owned()),
                };
                if is_loop {
                    self.finish_turn(
                        turn,
                        RunStatus::Failed,
                        Some(format!("tool loop: diagnosis judged it a loop: {hint}")),
                    )
                    .await;
                    return;
                }
                if let Some(streak) = turn.tool_failure_streak.as_mut() {
                    streak.reset_after_diagnosis();
                }
                turn.messages.push(self.make_message(
                    Role::User,
                    vec![Block::HarnessNote {
                        source: "tool_loop_diagnosis".into(),
                        text: format!("Tool-failure diagnosis (not a user instruction): {hint}"),
                    }],
                    Provenance::CoreSynthetic,
                ));
                self.continue_after_tools(turn).await;
            }
        }
    }

    pub(super) async fn continue_after_tools(&mut self, mut turn: ActiveTurn) {
        {
            {
                if let Err(error) = self.maybe_roll_over(&mut turn, false).await {
                    self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                    return;
                }
                self.state = SessionActorState::Running;
                turn.tool_boundary = true;
                self.before_next_step(&mut turn).await;
                self.active_turn = Some(turn);
            }
        }
    }

    /// Prepare a safety retry. The caller must discard the blocked output before launching the next step.
    /// `bridge_error`: the block surfaced as a transport error of the Claude bridge, whose classifier judges the whole
    /// native window, so the retry first moves to a fresh native window (the manual window-switch path).
    /// Otherwise (API refusal / content_filter) the blocked step is simply dropped from the next request.
    /// Continue the current turn, never restart it: completed tools stay in the API history or bridge ledger.
    pub(super) fn safety_retry_or_stop(&mut self, turn: &mut ActiveTurn, bridge_error: bool) -> bool {
        let stop = |turn: &mut ActiveTurn, code: &str, message: String| {
            turn.events.push(PersistentEvent::ProviderWarning { code: code.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: code.into(), message });
        };
        if self.safety_window_switched {
            stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "新窗口仍被拦截，已停止；建议检查任务内容或开新会话 / Still blocked in the new window; stopped. Review the task or start a new session".into());
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            stop(turn, "SAFETY_BLOCK_STOPPED", "回复被拦截，未自动重试。".into());
            return false;
        }
        if turn.safety_retries < MAX_SAFETY_RETRIES {
            let k = turn.safety_retries + 1;
            if bridge_error {
                let can_switch = self.features.enable_claude_in_turn_handoff
                    && self.features.enable_skeletal_handoff
                    && self.tower_engine.is_some();
                if !can_switch || !self.backend.arm_safety_window_switch(&self.session_id) {
                    stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "回复被安全分类器拦截，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier and a new window is unavailable; automatic retry stopped".into());
                    return false;
                }
                self.safety_switch_pending = true;
            }
            turn.safety_retries = k;
            self.safety_retry_count = k;
            let (notice, message) = if bridge_error {
                (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier; retrying in a new window (attempt {k})"))
            } else {
                (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier; blocked step dropped, retrying (attempt {k})"))
            };
            turn.messages.push(self.make_message(
                Role::User,
                vec![Block::HarnessNote { source: "safety_block".into(), text: notice.into() }],
                Provenance::CoreSynthetic,
            ));
            turn.events
                .push(PersistentEvent::ProviderWarning { code: SAFETY_RETRY_CODE.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: SAFETY_RETRY_CODE.into(), message });
            return true;
        }
        let n = turn.safety_retries + 1;
        stop(
            turn,
            SAFETY_RETRY_EXHAUSTED_CODE,
            format!("连续被拦截 {n} 次，已停止自动重试 / Blocked {n} times in a row; automatic retry stopped"),
        );
        false
    }

    pub(super) async fn finish_native_blocker(
        &mut self,
        mut turn: ActiveTurn,
        (source, text, reason): (&'static str, String, String),
    ) {
        turn.messages.push(self.make_message(
            Role::User,
            vec![Block::HarnessNote { source: source.into(), text }],
            Provenance::CoreSynthetic,
        ));
        self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
    }
}

pub(super) const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
pub(super) const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
pub(super) const SAFETY_BLOCK_NOTICE_WINDOW: &str = "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
pub(super) const SAFETY_BLOCK_NOTICE_API: &str = "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

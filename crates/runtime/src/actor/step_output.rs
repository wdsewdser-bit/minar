//! Goes on with a turn after the model answered: run its tools, ask again, or finish.

use super::tool_batch::{book_tool_effects, ToolBatchRunner};
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn continue_after_step_output(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        let mut blocker = None;
        let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
        let completed = self.backend.take_completed_tools(&self.session_id);
        for (call, name, mut res) in completed {
            if blocker.is_none() {
                blocker = res.reported_stop();
            }
            self.archive_tool_images(&mut turn, call, &name, &res);
            book_tool_effects(&mut turn, &mut res, &mut step_hot_files);
            if !res.is_error && !res.is_behavior_soft_reject() && res.squash_requested {
                turn.explicit_squash_requested = true;
            }
            self.observe_tool_slump(&mut turn, &name, &mut res);
        }
        self.record_tool_hot_files(step_hot_files).await;
        let (assistant_len_before, reasoning_len_before) = (turn.assistant_text.len(), turn.reasoning_text.len());
        if !output.reasoning_text.is_empty() {
            if !turn.reasoning_text.is_empty() {
                turn.reasoning_text.push('\n');
            }
            turn.reasoning_text.push_str(&output.reasoning_text);
        }
        if !output.text.is_empty() {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&output.text);
        }

        if let Some(stop) = blocker {
            self.finish_native_blocker(turn, stop).await;
            return;
        }

        if output.safety_blocked {
            // Never dispatch this step's calls, even when retrying is disabled or exhausted.
            if self.safety_retry_or_stop(&mut turn, false) {
                turn.assistant_text.truncate(assistant_len_before);
                turn.reasoning_text.truncate(reasoning_len_before);
                self.backend.discard_step_output(&turn.run_id, &output.text, &output.reasoning_text);
                self.before_next_step(&mut turn).await;
                self.active_turn = Some(turn);
                return;
            }
            self.finish_turn(turn, RunStatus::Failed, Some("safety_block: 回复被拦截".into())).await;
            return;
        }
        if output.tool_calls.is_empty() {
            if let Some(reason) = output.truncated.clone() {
                if self.auto_continue_on_truncation
                    && turn.auto_continues < MAX_AUTO_CONTINUES
                    && !output.text.is_empty()
                    && !turn.cancel.is_cancelled()
                    && self.pending_turns.is_empty()
                {
                    turn.auto_continues += 1;
                    let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                    let mut assistant_msg = self.make_message(
                        Role::Assistant,
                        vec![Block::Text { text: output.text.clone() }],
                        Provenance::Model {
                            provider_id: active.provider_id,
                            model_id: active.model_id,
                            tier: active.tier,
                        },
                    );
                    assistant_msg.native_items = output.native_items.clone();
                    turn.messages.push(assistant_msg);
                    turn.messages.push(self.make_message(
                        Role::User,
                        vec![Block::Text {
                            text: "上一条回复因输出长度上限被截断，请从中断处继续，不要重复已写内容。".into(),
                        }],
                        Provenance::CoreSynthetic,
                    ));
                    self.before_next_step(&mut turn).await;
                    self.active_turn = Some(turn);
                    return;
                }
                turn.truncation = Some(reason);
            } else {
                turn.truncation = None;
            }
            if output.batch_boundary_end {
                turn.end_reason = Some("batch_boundary".to_string());
            }
            let (has_notes, note_only) = if self.in_turn_rollover_limit.is_some() {
                let notes = extract_notes_with_seqs(&output.text, &self.features, &BTreeSet::new());
                let has_notes = !notes.notes.is_empty();
                (has_notes, has_notes && notes.cleaned_text.trim().is_empty())
            } else {
                (false, false)
            };
            let early_stop = !output.batch_boundary_end
                && self.in_turn_rollover_limit.is_none()
                && self.backend.early_stop_enabled();
            let context = EarlyStopContext {
                session_id: self.session_id.clone(),
                run_id: turn.run_id.clone(),
                step_id: StepId(format!("{}-step-{}", turn.run_id.0, turn.steps_executed)),
                user_input: turn.request.user_input.clone(),
                final_text: output.text.clone(),
            };
            if (self.tower_engine.is_some() || early_stop)
                && (!output.text.is_empty() || !output.reasoning_text.is_empty())
            {
                let mut blocks = Vec::new();
                if !output.reasoning_text.is_empty() {
                    blocks.push(Block::Reasoning { text: output.reasoning_text, signature: None });
                }
                if !output.text.is_empty() {
                    blocks.push(Block::Text { text: output.text });
                }
                let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                let mut assistant_msg = self.make_message(
                    Role::Assistant,
                    blocks,
                    Provenance::Model { provider_id: active.provider_id, model_id: active.model_id, tier: active.tier },
                );
                assistant_msg.native_items = output.native_items;
                turn.messages.push(assistant_msg);
            }
            // Notes on a no-tool response can mark a rollover even when the model also wrote prose.
            // A report without notes is terminal regardless of context usage.
            if has_notes {
                let rolled_over = match self.maybe_roll_over(&mut turn, true).await {
                    Ok(rolled_over) => rolled_over,
                    Err(error) => {
                        self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                        return;
                    }
                };
                if rolled_over || note_only {
                    if !rolled_over && turn.note_only_without_rollover {
                        self.finish_turn(
                            turn,
                            RunStatus::Failed,
                            Some("子代理连续两次只记录笔记，任务未完成，已交回主代理".into()),
                        )
                        .await;
                        return;
                    }
                    turn.note_only_without_rollover = !rolled_over;
                    // End on a user message, including in the newly activated window.
                    turn.messages.push(self.make_message(Role::User, vec![Block::Text {
                        text: "请继续原任务；任务未完成时继续用工具执行，不要写交接稿。完成后给出不含笔记的公开报告。".into(),
                    }], Provenance::CoreSynthetic));
                    self.before_next_step(&mut turn).await;
                    self.active_turn = Some(turn);
                    return;
                }
            }
            turn.final_assistant_text = context.final_text[output.final_window_text_start..].to_owned();
            if early_stop {
                let blocked = if turn.early_stop_resumed {
                    Some("resume_limit")
                } else if !output.finished_normally {
                    Some("non_normal_finish")
                } else if context.final_text.trim().is_empty() {
                    Some("empty_text")
                } else if !harness_types::early_stop::has_continuation_signal(&context.final_text) {
                    Some("no_continuation_structure")
                } else if !self.pending_turns.is_empty() {
                    Some("user_interrupted")
                } else if turn.steps_executed >= self.max_steps_per_turn {
                    Some("step_limit")
                } else {
                    None
                };
                if let Some(reason) = blocked {
                    self.backend.record_early_stop(&context, &EarlyStopDecision::unavailable(reason), false, reason);
                } else {
                    let backend = Arc::clone(&self.backend);
                    let cancel = turn.cancel.child_token();
                    turn.phase = InFlightPhase::DecidingEarlyStop(tokio::spawn(async move {
                        let started = std::time::Instant::now();
                        let mut decision = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => EarlyStopDecision::unavailable("cancelled"),
                            result = tokio::time::timeout(Duration::from_secs(10), backend.decide_early_stop(context.clone())) =>
                                result.unwrap_or_else(|_| EarlyStopDecision::unavailable("decision_timeout")),
                        };
                        decision.duration_ms = started.elapsed().as_millis() as u64;
                        (context, decision)
                    }));
                    self.active_turn = Some(turn);
                    return;
                }
            }
            self.finish_turn(turn, RunStatus::Succeeded, None).await;
            return;
        }

        turn.note_only_without_rollover = false;
        let mut blocks = Vec::new();
        if !output.reasoning_text.is_empty() {
            blocks.push(Block::Reasoning { text: output.reasoning_text, signature: None });
        }
        if !output.text.is_empty() {
            blocks.push(Block::Text { text: output.text });
        }
        for tc in &output.tool_calls {
            let rationale = tc
                .input
                .get("rationale")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            blocks.push(Block::ToolUse {
                call_id: tc.call_id.clone(),
                name: tc.name.clone(),
                input: tc.input.clone(),
                rationale,
            });
        }
        let active = turn.last_executed_target.as_ref().expect("executed target").clone();
        let mut assistant_msg = self.make_message(
            Role::Assistant,
            blocks,
            Provenance::Model { provider_id: active.provider_id, model_id: active.model_id, tier: active.tier },
        );
        assistant_msg.native_items = output.native_items;
        turn.messages.push(assistant_msg);

        if turn.steps_executed >= self.max_steps_per_turn {
            self.finish_turn(
                turn,
                RunStatus::Failed,
                Some(format!("max steps per turn ({}) exceeded", self.max_steps_per_turn)),
            )
            .await;
            return;
        }

        self.state = SessionActorState::WaitingGate;
        let runner = ToolBatchRunner {
            tools: Arc::clone(&self.tools),
            run_id: turn.run_id.clone(),
            cancel: turn.cancel.child_token(),
            control: Arc::clone(&turn.input_control),
            effort_is_a_tool: self.in_turn_rollover_limit.is_some(),
        };
        let streak = turn.tool_failure_streak.take();
        turn.phase = InFlightPhase::RunningTools(tokio::spawn(runner.run(output.tool_calls, streak)));
        self.active_turn = Some(turn);
    }
}

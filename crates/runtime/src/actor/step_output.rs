//! Goes on with a turn after the model answered: run its tools, ask again, or finish.

use super::tool_batch::{book_tool_effects, ToolBatchRunner};
use super::window::Boundary;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) async fn continue_after_step_output(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        let (_, stop) = self.absorb_native_tools(&mut turn).await;
        // The calls of a blocked step never run, also when it is not tried again.
        if output.safety_blocked
            && stop.is_none()
            && self.safety_retry_or_stop(&mut turn, &output.text, &output.reasoning_text, None).await
        {
            self.go_on(turn).await;
            return;
        }
        append_paragraph(&mut turn.reasoning_text, &output.reasoning_text);
        append_paragraph(&mut turn.assistant_text, &output.text);
        if let Some(stop) = stop {
            self.finish_native_blocker(turn, stop).await;
            return;
        }
        if output.safety_blocked {
            self.finish_turn(turn, RunStatus::Failed, Some("safety_block: the reply was blocked".into())).await;
            return;
        }
        if output.tool_calls.is_empty() {
            self.finish_without_tools(turn, output).await;
        } else {
            self.run_tools(turn, output).await;
        }
    }

    /// Books the tools that a bridge ran by itself during the step. Returns whether there were any, and the stop
    /// that the first of them reported.
    pub(super) async fn absorb_native_tools(&mut self, turn: &mut ActiveTurn) -> (bool, Option<ReportedStop>) {
        let completed = self.backend.take_completed_tools(&self.session_id);
        let ran_any = !completed.is_empty();
        let mut stop = None;
        let mut hot_files = Vec::new();
        for (call, name, mut result) in completed {
            stop = stop.or_else(|| result.reported_stop());
            self.archive_tool_images(turn, call, &name, &result);
            book_tool_effects(turn, &mut result, &mut hot_files);
            if !result.is_error && !result.is_behavior_soft_reject() && result.squash_requested {
                turn.explicit_squash_requested = true;
            }
            self.observe_tool_slump(turn, &name, &mut result);
        }
        self.record_tool_hot_files(hot_files).await;
        (ran_any, stop)
    }

    pub(super) async fn finish_native_blocker(&mut self, mut turn: ActiveTurn, (source, text, reason): ReportedStop) {
        self.push_note(&mut turn, source, text);
        self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
    }

    async fn finish_without_tools(&mut self, mut turn: ActiveTurn, mut output: StepModelOutput) {
        if output.truncated.is_some()
            && self.auto_continue_on_truncation
            && turn.auto_continues < MAX_AUTO_CONTINUES
            && !output.text.is_empty()
            && !turn.cancel.is_cancelled()
            && self.pending_turns.is_empty()
        {
            turn.auto_continues += 1;
            self.push_assistant_message(&mut turn, vec![Block::Text { text: output.text }], output.native_items);
            self.push_synthetic(
                &mut turn,
                Block::Text {
                    text: "The last reply was cut off at the output limit. Continue from there and do not repeat what is written.".into()
                },
            );
            self.go_on(turn).await;
            return;
        }
        turn.truncation = output.truncated.take();
        if output.batch_boundary_end {
            turn.end_reason = Some("batch_boundary".to_string());
        }
        let early_stop =
            !output.batch_boundary_end && self.in_turn_rollover_limit.is_none() && self.backend.early_stop_enabled();
        let context = EarlyStopContext {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            step_id: StepId(format!("{}-step-{}", turn.run_id.0, turn.steps_executed)),
            user_input: turn.request.user_input.clone(),
            final_text: output.text.clone(),
        };
        let blocks = reply_blocks(output.reasoning_text, output.text);
        if (self.tower_engine.is_some() || early_stop) && !blocks.is_empty() {
            self.push_assistant_message(&mut turn, blocks, output.native_items);
        }
        let Some(mut turn) = self.roll_over_after_notes(turn, &context.final_text).await else { return };
        turn.final_assistant_text = context.final_text[output.final_window_text_start..].to_owned();
        if early_stop {
            let Some(reason) = self.early_stop_blocker(&turn, &context, output.finished_normally) else {
                self.start_early_stop_decision(turn, context);
                return;
            };
            self.backend.record_early_stop(&context, &EarlyStopDecision::unavailable(reason), false, reason);
        }
        self.finish_turn(turn, RunStatus::Succeeded, None).await;
    }

    /// In a delegated window an answer with notes can ask for a new window, also when it contains other text. An
    /// answer without notes is the report, however full the window is. `None`: the turn went on or ended here.
    async fn roll_over_after_notes(&mut self, mut turn: ActiveTurn, text: &str) -> Option<ActiveTurn> {
        if self.in_turn_rollover_limit.is_none() {
            return Some(turn);
        }
        let notes = extract_notes_with_seqs(text, &self.features, &BTreeSet::new());
        if notes.notes.is_empty() {
            return Some(turn);
        }
        let rolled_over = match self.maybe_roll_over(&mut turn, Boundary::Notes).await {
            Ok(rolled_over) => rolled_over,
            Err(error) => {
                self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                return None;
            }
        };
        if !rolled_over && !notes.cleaned_text.trim().is_empty() {
            return Some(turn);
        }
        if !rolled_over && turn.note_only_without_rollover {
            let reason = "The subagent only wrote notes twice in a row; its task is not finished and goes back to the main agent";
            self.finish_turn(turn, RunStatus::Failed, Some(reason.into())).await;
            return None;
        }
        turn.note_only_without_rollover = !rolled_over;
        // The next request must end on a user message, in a new window as well.
        self.push_synthetic(
            &mut turn,
            Block::Text {
                text: "Continue the original task. While it is not finished, keep working with tools and do not write a handoff. When it is done, give a public report without notes.".into(),
            },
        );
        self.go_on(turn).await;
        None
    }

    /// Why the turn ends without asking whether the model stopped too early.
    fn early_stop_blocker(
        &self,
        turn: &ActiveTurn,
        context: &EarlyStopContext,
        finished_normally: bool,
    ) -> Option<&'static str> {
        if turn.early_stop_resumed {
            Some("resume_limit")
        } else if !finished_normally {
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
        }
    }

    fn start_early_stop_decision(&mut self, mut turn: ActiveTurn, context: EarlyStopContext) {
        let backend = Arc::clone(&self.backend);
        let cancel = turn.cancel.child_token();
        turn.phase = InFlightPhase::DecidingEarlyStop(tokio::spawn(async move {
            let started = std::time::Instant::now();
            let decide = tokio::time::timeout(Duration::from_secs(10), backend.decide_early_stop(context.clone()));
            let mut decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => EarlyStopDecision::unavailable("cancelled"),
                result = decide => result.unwrap_or_else(|_| EarlyStopDecision::unavailable("decision_timeout")),
            };
            decision.duration_ms = started.elapsed().as_millis() as u64;
            (context, decision)
        }));
        self.active_turn = Some(turn);
    }

    async fn run_tools(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        turn.note_only_without_rollover = false;
        let mut blocks = reply_blocks(output.reasoning_text, output.text);
        blocks.extend(output.tool_calls.iter().map(tool_use_block));
        self.push_assistant_message(&mut turn, blocks, output.native_items);
        if let Some(reason) = self.step_limit_reached(&turn) {
            self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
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

    pub(super) fn step_limit_reached(&self, turn: &ActiveTurn) -> Option<String> {
        (turn.steps_executed >= self.max_steps_per_turn)
            .then(|| format!("max steps per turn ({}) exceeded", self.max_steps_per_turn))
    }

    pub(super) fn push_assistant_message(
        &mut self,
        turn: &mut ActiveTurn,
        blocks: Vec<Block>,
        native_items: Vec<harness_types::NativeItem>,
    ) {
        let target = turn.last_executed_target.as_ref().expect("executed target");
        let source = Provenance::Model {
            provider_id: target.provider_id.clone(),
            model_id: target.model_id.clone(),
            tier: target.tier,
        };
        let mut message = self.make_message(Role::Assistant, blocks, source);
        message.native_items = native_items;
        turn.messages.push(message);
    }
}

pub(super) fn append_paragraph(text: &mut String, more: &str) {
    if !text.is_empty() && !more.is_empty() {
        text.push('\n');
    }
    text.push_str(more);
}

pub(super) fn reply_blocks(reasoning: String, text: String) -> Vec<Block> {
    let mut blocks = Vec::new();
    if !reasoning.is_empty() {
        blocks.push(Block::Reasoning { text: reasoning, signature: None });
    }
    if !text.is_empty() {
        blocks.push(Block::Text { text });
    }
    blocks
}

fn tool_use_block(call: &CollectedToolCall) -> Block {
    let rationale = call.input.get("rationale").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty());
    Block::ToolUse {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        input: call.input.clone(),
        rationale: rationale.map(str::to_owned),
    }
}

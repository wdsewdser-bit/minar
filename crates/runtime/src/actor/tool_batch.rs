//! Runs the tool calls of a step and books their results.

use super::window::Boundary;
use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Merge tool-produced hot-file entries into online state and persist in one tx without rebuilding Layer 3.
    pub(super) async fn record_tool_hot_files(&mut self, files: Vec<HotFileEntry>) {
        if files.is_empty() {
            return;
        }
        let Some(engine) = self.tower_engine.as_mut() else {
            return;
        };
        let touch_seq = self.next_msg_seq.max(1);
        let mut hot_files = engine.state().hot_files.clone();
        let mut merged_batch: Vec<HotFileEntry> = Vec::new();
        for mut file in files {
            if file.last_touched_seq == 0 {
                file.last_touched_seq = touch_seq;
            }
            let merged = TowerEngine::merge_hot_file_entry(&mut hot_files, file);
            TowerEngine::apply_hot_file_event(&mut merged_batch, merged);
        }
        let store = Arc::clone(&self.store);
        let session = self.session_id.clone();
        let stored =
            tokio::task::spawn_blocking(move || execute_store_upsert_hot_files(&store, &session, &merged_batch))
                .await
                .unwrap_or_else(|err| Err(RuntimeError::Store(err.to_string())));
        if let Err(err) = stored {
            eprintln!("persist tool hot files failed: {err}");
            return;
        }
        engine.state_mut().hot_files = hot_files;
    }

    pub(super) async fn on_tools_done(&mut self, mut turn: ActiveTurn, batch: ToolBatch) {
        let ToolBatch { executed, skipped, streak, end } = batch;
        turn.tool_failure_streak = streak;
        if turn.cancel.is_cancelled() {
            self.keep_results_of_cancelled_batch(&mut turn, executed).await;
            self.finish_turn(turn, RunStatus::Cancelled, None).await;
            return;
        }
        // An override that the user set for one step while the tools ran belongs to the next step.
        if std::mem::take(&mut turn.step_ran_with_once) {
            turn.note_tier_revert(self.tier_router.on_step_finished());
        }
        self.settle_tool_results(&mut turn, executed, skipped).await;

        if turn.end_reason.as_deref() == Some("user_steered") {
            let Some(mut turn) = self.decide_window(turn).await else { return };
            turn.closed_for_steer = true;
            turn.cancel.cancel();
            self.finish_turn(turn, RunStatus::Cancelled, None).await;
            return;
        }
        let diagnose = matches!(end, Some(BatchEnd::Diagnose));
        if let Some(BatchEnd::Stop(reason)) = end {
            self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
            return;
        }
        if self.queued_input_needs_its_own_run(&turn) {
            // The tool results are complete; the queued input follows them in the next run.
            let Some(mut turn) = self.decide_window(turn).await else { return };
            turn.end_reason = Some("batch_boundary".to_string());
            self.finish_turn(turn, RunStatus::Succeeded, None).await;
            return;
        }
        if let Some(reason) = self.step_limit_reached(&turn) {
            self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
            return;
        }
        match turn.tool_failure_streak.as_ref().filter(|_| diagnose).map(ToolFailureStreak::diagnosis_prompt) {
            Some(prompt) => self.start_tool_loop_diagnosis(turn, prompt),
            None => self.continue_after_tools(turn).await,
        }
    }

    /// Calls that ran keep their results and the others get one that says so, because the stored history must not
    /// have a call without a result.
    async fn keep_results_of_cancelled_batch(
        &mut self,
        turn: &mut ActiveTurn,
        executed: Vec<(CollectedToolCall, CallOutcome)>,
    ) {
        let mut results = Vec::with_capacity(executed.len());
        let mut hot_files = Vec::new();
        for (call, outcome) in executed {
            let CallOutcome::Ran(mut result) = outcome else { continue };
            book_tool_effects(turn, &mut result, &mut hot_files);
            results.push(record_tool_result(turn, call, result, None));
        }
        self.record_tool_hot_files(hot_files).await;
        self.close_open_tool_calls(turn, results, "tool batch stopped");
    }

    /// Adds the message with all results of the step, and one with the notes that came along.
    async fn settle_tool_results(
        &mut self,
        turn: &mut ActiveTurn,
        executed: Vec<(CollectedToolCall, CallOutcome)>,
        skipped: Vec<CallId>,
    ) {
        let mut results = Vec::with_capacity(executed.len() + skipped.len());
        let mut notes = Vec::new();
        let mut hot_files = Vec::new();
        for (call, outcome) in executed {
            let mut result = match outcome {
                CallOutcome::Ran(result) => result,
                CallOutcome::Effort => {
                    let result = self.apply_effort_tool_call(turn, &call.input);
                    results.push(record_tool_result(turn, call, result, None));
                    continue;
                }
            };
            book_tool_effects(turn, &mut result, &mut hot_files);
            let asks_for_squash =
                result.squash_requested || call.input.get("squash_transaction").and_then(Value::as_bool) == Some(true);
            if asks_for_squash && !result.is_error && !result.is_behavior_soft_reject() {
                turn.explicit_squash_requested = true;
            }
            let escalation = self.observe_tool_slump(turn, &call.name, &mut result);
            for (source, text) in std::mem::take(&mut result.harness_notes) {
                if !text.trim().is_empty() {
                    notes.push(Block::HarnessNote { source, text });
                }
            }
            results.push(record_tool_result(turn, call, result, escalation));
        }
        results.extend(
            skipped
                .into_iter()
                .map(|call_id| unanswered_call(call_id, "NOT_STARTED: tool batch ended before this call".to_owned())),
        );
        self.record_tool_hot_files(hot_files).await;
        let message = self.make_message(Role::Tool, results, Provenance::CoreSynthetic);
        turn.messages.push(message);
        if !notes.is_empty() {
            let message = self.make_message(Role::User, notes, Provenance::CoreSynthetic);
            turn.messages.push(message);
        }
    }

    fn start_tool_loop_diagnosis(&mut self, mut turn: ActiveTurn, prompt: String) {
        let target = self.tier_router.active().clone();
        let request = self.tool_loop_diagnosis_request(&turn, &target, prompt);
        self.state = SessionActorState::Running;
        turn.phase = InFlightPhase::DiagnosingToolLoop(tokio::spawn(execute_shadow_consult(
            Arc::clone(&self.backend),
            request,
            turn.cancel.child_token(),
            self.metered_store(),
            self.clock.clone(),
        )));
        self.active_turn = Some(turn);
    }

    pub(super) async fn on_tool_loop_diagnosed(&mut self, mut turn: ActiveTurn, result: Result<String, ProviderError>) {
        if turn.cancel.is_cancelled() {
            self.finish_turn(turn, RunStatus::Cancelled, None).await;
            return;
        }
        let (is_loop, hint) = match result {
            Ok(text) => parse_tool_loop_diagnosis(&text),
            Err(_) => (false, TOOL_LOOP_DEFAULT_HINT.to_owned()),
        };
        if is_loop {
            let reason = format!("tool loop: diagnosis judged it a loop: {hint}");
            self.finish_turn(turn, RunStatus::Failed, Some(reason)).await;
            return;
        }
        if let Some(streak) = turn.tool_failure_streak.as_mut() {
            streak.reset_after_diagnosis();
        }
        self.push_note(&mut turn, "tool_loop_diagnosis", diagnosis_note(&hint));
        self.continue_after_tools(turn).await;
    }

    async fn continue_after_tools(&mut self, turn: ActiveTurn) {
        let Some(mut turn) = self.decide_window(turn).await else { return };
        self.state = SessionActorState::Running;
        turn.tool_boundary = true;
        self.go_on(turn).await;
    }

    /// After a complete batch: opens the new window if the model has asked for it or the old one is full. A run that
    /// ends here does it too, because the next run knows nothing of the request. `None`: the turn has failed.
    async fn decide_window(&mut self, mut turn: ActiveTurn) -> Option<ActiveTurn> {
        match self.maybe_roll_over(&mut turn, Boundary::Tools).await {
            Ok(_) => Some(turn),
            Err(error) => {
                self.finish_turn(turn, RunStatus::Failed, Some(error.to_string())).await;
                None
            }
        }
    }
}

/// What a batch did.
pub(super) struct ToolBatch {
    pub(super) executed: Vec<(CollectedToolCall, CallOutcome)>,
    /// The calls after the one that ended the batch.
    pub(super) skipped: Vec<CallId>,
    pub(super) streak: Option<ToolFailureStreak>,
    pub(super) end: Option<BatchEnd>,
}

pub(super) enum CallOutcome {
    Ran(ToolExecResult),
    /// An `effort` call changes the routing of the actor, so the actor applies it once the batch is done.
    Effort,
}

/// Why no further call of the batch may run.
pub(super) enum BatchEnd {
    /// The turn fails with this reason.
    Stop(String),
    /// The same failure keeps coming back, so a model looks at it before the turn goes on.
    Diagnose,
}

/// Runs the calls of one step in a task of its own, so that the actor keeps answering commands.
pub(super) struct ToolBatchRunner<T> {
    pub(super) tools: Arc<T>,
    pub(super) run_id: RunId,
    pub(super) cancel: CancellationToken,
    pub(super) control: Arc<crate::TurnInputControl>,
    /// In a delegated window `effort` is a call like any other.
    pub(super) effort_is_a_tool: bool,
}

enum StartedCall {
    Refused,
    Effort,
    Running(AbortOnDrop<ToolExecResult>),
}

impl<T: ToolRunner> ToolBatchRunner<T> {
    /// Neighbouring read-only calls run at the same time. Any other call starts after the calls before it have ended
    /// and ends before the next one starts. The results keep the order of the calls.
    pub(super) async fn run(self, calls: Vec<CollectedToolCall>, mut streak: Option<ToolFailureStreak>) -> ToolBatch {
        let mut executed = Vec::with_capacity(calls.len());
        let mut waiting = VecDeque::from(calls);
        while !waiting.is_empty() && !self.cancel.is_cancelled() {
            let group_len = self.group_len(&waiting);
            let group: Vec<_> = waiting.drain(..group_len).map(|call| (self.start(&call), call)).collect();
            let mut end = None;
            for (started, call) in group {
                let outcome = match started {
                    StartedCall::Refused => {
                        CallOutcome::Ran(ToolExecResult::failed("NOT_STARTED: user steered before admission"))
                    }
                    StartedCall::Effort => {
                        streak = None;
                        CallOutcome::Effort
                    }
                    StartedCall::Running(task) => {
                        let (mut result, panic) = finish_call(task, &call.name).await;
                        if end.is_none() {
                            end = judge(&mut streak, &call, &mut result, panic);
                        }
                        CallOutcome::Ran(result)
                    }
                };
                executed.push((call, outcome));
            }
            if end.is_some() {
                let skipped = waiting.into_iter().map(|call| call.call_id).collect();
                return ToolBatch { executed, skipped, streak, end };
            }
        }
        ToolBatch { executed, skipped: Vec::new(), streak, end: None }
    }

    /// How many calls from the front run at the same time.
    fn group_len(&self, waiting: &VecDeque<CollectedToolCall>) -> usize {
        let parallel = |call: &&CollectedToolCall| {
            !self.is_actor_effort(call) && self.tools.is_read_only_tool(&call.name, &call.input)
        };
        waiting.iter().take_while(parallel).count().max(1)
    }

    fn is_actor_effort(&self, call: &CollectedToolCall) -> bool {
        call.name == "effort" && !self.effort_is_a_tool
    }

    fn start(&self, call: &CollectedToolCall) -> StartedCall {
        if self.control.admit(|| ()).is_none() {
            return StartedCall::Refused;
        }
        if self.is_actor_effort(call) {
            return StartedCall::Effort;
        }
        let (tools, run_id, control) = (Arc::clone(&self.tools), self.run_id.clone(), Arc::clone(&self.control));
        let (call_id, name, input) = (call.call_id.clone(), call.name.clone(), call.input.clone());
        let token = self.cancel.child_token();
        // Its own task, so that a panic ends this call only.
        StartedCall::Running(AbortOnDrop(tokio::spawn(async move {
            if let Some(error) = harness_types::invalid_tool_arguments(&input) {
                return ToolExecResult::failed(error);
            }
            tools.execute_in_turn_controlled(&run_id, call_id, name, input, token, control).await
        })))
    }
}

/// The result of a call, and the reason to fail the turn if the tool panicked.
async fn finish_call(mut task: AbortOnDrop<ToolExecResult>, tool: &str) -> (ToolExecResult, Option<String>) {
    match (&mut task.0).await {
        Ok(result) => (result, None),
        Err(error) if error.is_panic() => {
            let detail = harness_types::text::panic_message(error.into_panic());
            let message = format!("tool {tool} panicked: {detail}");
            (
                ToolExecResult::failed(format!("TOOL_PANICKED: {message}")),
                Some(format!("tool task panicked: {message}")),
            )
        }
        Err(error) => (ToolExecResult::failed(format!("TOOL_ABORTED: {error}")), None),
    }
}

/// Whether the batch ends with this result.
fn judge(
    streak: &mut Option<ToolFailureStreak>,
    call: &CollectedToolCall,
    result: &mut ToolExecResult,
    panic: Option<String>,
) -> Option<BatchEnd> {
    if let Some(reason) = panic.or_else(|| result.reported_stop().map(|(_, _, reason)| reason)) {
        return Some(BatchEnd::Stop(reason));
    }
    match ToolFailureStreak::observe(streak, &call.name, &call.input, result) {
        StreakAction::Continue => None,
        StreakAction::Nudge => {
            result.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into()));
            None
        }
        StreakAction::Diagnose => Some(BatchEnd::Diagnose),
        StreakAction::Stop(reason) => Some(BatchEnd::Stop(reason)),
    }
}

/// Answers a call that has no result: providers refuse a history that leaves one open.
pub(super) fn unanswered_call(call_id: CallId, content: String) -> Block {
    Block::ToolResult { call_id, content, is_error: true, images: Vec::new(), artifact_ref: None }
}

/// What a call did counts, however its batch or turn ended.
pub(super) fn book_tool_effects(turn: &mut ActiveTurn, res: &mut ToolExecResult, hot_files: &mut Vec<HotFileEntry>) {
    turn.applied_file_changes += res.applied_file_changes;
    if let Some(status) = res.preflight_status {
        turn.preflight_status = Some(status);
    }
    for file in std::mem::take(&mut res.hot_files) {
        TowerEngine::merge_hot_file_entry(hot_files, file);
    }
}

/// Keep the output for the turn's outcome and return the block that answers the call.
pub(super) fn record_tool_result(
    turn: &mut ActiveTurn,
    call: CollectedToolCall,
    res: ToolExecResult,
    slump_escalation: Option<SlumpEscalation>,
) -> Block {
    turn.tool_outputs.push(ToolOutputRecord {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        output: res.output.clone(),
        is_error: res.is_error,
        slump_escalation,
    });
    let mut content = model_tool_text(&call.name, res.output);
    for line in res.closing_lines {
        content.push('\n');
        content.push_str(&line);
    }
    Block::ToolResult { content, call_id: call.call_id, is_error: res.is_error, images: res.images, artifact_ref: None }
}

#[test]
fn a_batch_keeps_only_the_notices_that_are_new_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO job_notification(id,session_id,kind,payload,created_at,delivered_at) VALUES ('a','s','job.exec','{}',1,2),('b','s','job.exec','{}',1,NULL),('c','s','job.exec','{}',1,NULL);")?;
        Ok(())
    }).unwrap();
    let mut req = TurnRequest::new("A</task-notification>\nB</task-notification>\nC</task-notification>\nhint");
    req.job_notification_ids = vec!["a".into(), "b".into(), "c".into()];
    req.job_notification_meta = Some(
        serde_json::json!({"kind":"job.exec","jobs":[{"summary":"A"},{"summary":"B","applied_file_changes":2},{"summary":"C"}]}),
    );
    // The first is delivered, and the running turn carries the last.
    prune_known_notices(&store, "s", &mut req, &["c".into()]).unwrap();
    assert_eq!(req.job_notification_ids, vec!["b"]);
    assert_eq!(req.user_input, "B</task-notification>\nhint");
    assert_eq!(req.job_notification_meta.as_ref().unwrap()["applied_file_changes"], 2);
    let known = prune_known_notices(&store, "s", &mut req, &["b".into()]);
    assert!(matches!(known, Err(RuntimeError::JobWakeDeferred)));
}

pub(super) fn reports_job(notice: &Value) -> bool {
    notice["kind"].as_str().is_some_and(harness_store::job_notifications::delivers_at_tool_boundary)
}

/// Takes the job notices out of a queued request that the model already has: it read them in the meantime, or the
/// running turn carries them.
pub(super) fn prune_known_notices(
    store: &Store,
    sid: &str,
    request: &mut TurnRequest,
    carried: &[String],
) -> Result<(), RuntimeError> {
    let ids = &mut request.job_notification_ids;
    let Some(meta) = request.job_notification_meta.as_mut().filter(|meta| reports_job(meta)) else { return Ok(()) };
    let mut keep = store.read_with(|c| harness_store::job_notifications::pending_receipt_indices(c, sid, ids))?;
    keep.retain(|&i| !carried.contains(&ids[i]));
    if keep.len() == ids.len() {
        return Ok(());
    }
    if keep.is_empty() {
        return Err(RuntimeError::JobWakeDeferred);
    }
    // Field bodies are escaped; only the renderer emits the closing delimiter.
    let parts: Vec<_> = request.user_input.split_inclusive("</task-notification>\n").collect();
    let jobs = meta["jobs"]
        .as_array()
        .filter(|jobs| jobs.len() == ids.len() && parts.len() >= ids.len())
        .ok_or(RuntimeError::JobWakeDeferred)?;
    let mut prompt: String = keep.iter().map(|&i| parts[i]).collect();
    prompt.push_str(&parts[ids.len()..].concat());
    let kept: Vec<_> = keep.iter().map(|&i| jobs[i].clone()).collect();
    *ids = keep.iter().map(|&i| ids[i].clone()).collect();
    let mut next = kept[0].clone();
    next["kind"] = meta["kind"].clone();
    next["created_at"] = meta["created_at"].clone();
    next["id"] = serde_json::json!(ids[0]);
    next["summary"] =
        serde_json::json!(kept.iter().filter_map(|j| j["summary"].as_str()).collect::<Vec<_>>().join(" · "));
    next["applied_file_changes"] = serde_json::json!(kept
        .iter()
        .fold(0u64, |n, j| n.saturating_add(j["applied_file_changes"].as_u64().unwrap_or_default())));
    if kept.len() > 1 {
        next["jobs"] = Value::Array(kept);
    }
    *meta = next;
    request.user_content = vec![Block::Text { text: prompt.clone() }];
    request.user_input = prompt;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeToolRunner;
    use crate::tool_loop::TOOL_LOOP_FAILURE_LIMIT;

    #[tokio::test]
    async fn calls_refused_after_a_steer_do_not_count_as_repeated_failures() {
        let control = Arc::new(crate::TurnInputControl::default());
        control.enqueue(true);
        let runner = ToolBatchRunner {
            tools: Arc::new(FakeToolRunner::new()),
            run_id: RunId("run".into()),
            cancel: CancellationToken::new(),
            control,
            effort_is_a_tool: false,
        };
        let call = |n| CollectedToolCall {
            call_id: CallId(format!("call-{n}")),
            name: "read".into(),
            input: json!({"path": "a.rs"}),
        };

        let batch = runner.run((0..TOOL_LOOP_FAILURE_LIMIT).map(call).collect(), None).await;

        assert!(batch.end.is_none() && batch.streak.is_none());
        assert_eq!(batch.executed.len(), TOOL_LOOP_FAILURE_LIMIT);
        for (_, outcome) in batch.executed {
            let CallOutcome::Ran(result) = outcome else { panic!("a refused call needs a result") };
            assert!(result.is_error && result.harness_notes.is_empty());
        }
    }
}

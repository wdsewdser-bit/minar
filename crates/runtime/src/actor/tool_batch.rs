//! Runs the tool calls of a step and books their results.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// 将工具执行产生的热文件变更合并到在线工作集并单事务落盘（不触发 Layer 3 重建，保持回合内前缀稳定）。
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

        // 分离 effort 控制调用与普通工具调用；将整批交给工具执行任务。
        self.state = SessionActorState::WaitingGate;
        let tools_runner = Arc::clone(&self.tools);
        let cancel = turn.cancel.child_token();
        let calls = output.tool_calls;
        let is_delegation = self.in_turn_rollover_limit.is_some();
        let run_id = turn.run_id.clone();
        let control = turn.input_control.clone();
        let mut streak = turn.tool_failure_streak.take();
        let handle = tokio::spawn(async move {
            let mut executed = Vec::with_capacity(calls.len());
            let mut idx = 0usize;
            while idx < calls.len() {
                if cancel.is_cancelled() {
                    break;
                }
                let is_effort = calls[idx].name == "effort" && !is_delegation;
                if !is_effort && tools_runner.is_read_only_tool(&calls[idx].name, &calls[idx].input) {
                    // Find maximal consecutive run of read-only tool calls to execute in parallel
                    // while strictly preserving deterministic result ordering and mutating barriers.
                    let mut run_end = idx + 1;
                    while run_end < calls.len()
                        && !(calls[run_end].name == "effort" && !is_delegation)
                        && tools_runner.is_read_only_tool(&calls[run_end].name, &calls[run_end].input)
                    {
                        run_end += 1;
                    }
                    if run_end - idx >= 2 {
                        let batch = calls[idx..run_end].to_vec();
                        let mut handles = Vec::with_capacity(batch.len());
                        for tc in batch {
                            if control.admit(|| ()).is_none() {
                                handles.push((tc, None));
                                continue;
                            }
                            let inner = AbortOnDrop(tokio::spawn({
                                let runner = Arc::clone(&tools_runner);
                                let (run_id, call_id, name, input) =
                                    (run_id.clone(), tc.call_id.clone(), tc.name.clone(), tc.input.clone());
                                let (token, control) = (cancel.child_token(), control.clone());
                                async move { run_tool_call(runner, &run_id, call_id, name, input, token, control).await }
                            }));
                            handles.push((tc, Some(inner)));
                        }
                        // Await all spawned read-only calls in original index order for deterministic results.
                        let mut ordered_results = Vec::with_capacity(handles.len());
                        for (tc, maybe_inner) in handles {
                            let (res, panicked) = match maybe_inner {
                                None => (
                                    ToolExecResult {
                                        is_error: true,
                                        ..ToolExecResult::ok_readonly("NOT_STARTED: user steered before admission")
                                    },
                                    None,
                                ),
                                Some(mut inner) => match (&mut inner.0).await {
                                    Ok(res) => (res, None),
                                    Err(error) if error.is_panic() => {
                                        let panic = error.into_panic();
                                        let detail = panic
                                            .downcast_ref::<&str>()
                                            .map(|s| (*s).to_owned())
                                            .or_else(|| panic.downcast_ref::<String>().cloned())
                                            .unwrap_or_else(|| "non-string panic payload".into());
                                        let message = format!("tool {} panicked: {detail}", tc.name);
                                        (
                                            ToolExecResult {
                                                is_error: true,
                                                ..ToolExecResult::ok_readonly(format!("TOOL_PANICKED: {message}"))
                                            },
                                            Some(format!("tool task panicked: {message}")),
                                        )
                                    }
                                    Err(error) => (
                                        ToolExecResult {
                                            is_error: true,
                                            ..ToolExecResult::ok_readonly(format!("TOOL_ABORTED: {error}"))
                                        },
                                        None,
                                    ),
                                },
                            };
                            ordered_results.push((tc, res, panicked));
                        }
                        let mut batch_stop_reason = None;
                        let mut batch_diagnose = false;
                        for (tc, mut res, panicked) in ordered_results {
                            if batch_stop_reason.is_none() && !batch_diagnose {
                                let mut stop_reason =
                                    panicked.or_else(|| res.reported_stop().map(|(_, _, reason)| reason));
                                if stop_reason.is_none() {
                                    match ToolFailureStreak::observe(&mut streak, &tc, &res) {
                                        StreakAction::Continue => {}
                                        StreakAction::Nudge => {
                                            res.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into()))
                                        }
                                        StreakAction::Diagnose => batch_diagnose = true,
                                        StreakAction::Stop(reason) => stop_reason = Some(reason),
                                    }
                                }
                                if stop_reason.is_some() {
                                    batch_stop_reason = stop_reason;
                                }
                            }
                            executed.push((tc, res));
                        }
                        idx = run_end;
                        if batch_stop_reason.is_some() || batch_diagnose {
                            return ToolBatch {
                                executed,
                                skipped: calls[idx..].iter().map(|tc| tc.call_id.clone()).collect(),
                                streak,
                                stop_reason: batch_stop_reason,
                                diagnose: batch_diagnose,
                            };
                        }
                        continue;
                    }
                }

                let tc = calls[idx].clone();
                idx += 1;
                if control.admit(|| ()).is_none() {
                    let result = ToolExecResult {
                        is_error: true,
                        ..ToolExecResult::ok_readonly("NOT_STARTED: user steered before admission")
                    };
                    executed.push((tc, result));
                    continue;
                }
                if tc.name == "effort" && !is_delegation {
                    // A routing command is applied by the actor, not by this tool loop.
                    streak = None;
                    executed.push((tc, ToolExecResult::ok_readonly("__DEFER_EFFORT_TO_ACTOR__")));
                } else {
                    // Each call runs in its own task so a panic is attributed to that call only.
                    let mut inner = AbortOnDrop(tokio::spawn({
                        let runner = Arc::clone(&tools_runner);
                        let (run_id, call_id, name, input) =
                            (run_id.clone(), tc.call_id.clone(), tc.name.clone(), tc.input.clone());
                        let (token, control) = (cancel.child_token(), control.clone());
                        async move { run_tool_call(runner, &run_id, call_id, name, input, token, control).await }
                    }));
                    let mut panicked = None;
                    let mut res = match (&mut inner.0).await {
                        Ok(res) => res,
                        Err(error) if error.is_panic() => {
                            let panic = error.into_panic();
                            let detail = panic
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_owned())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "non-string panic payload".into());
                            let message = format!("tool {} panicked: {detail}", tc.name);
                            panicked = Some(format!("tool task panicked: {message}"));
                            ToolExecResult {
                                is_error: true,
                                ..ToolExecResult::ok_readonly(format!("TOOL_PANICKED: {message}"))
                            }
                        }
                        Err(error) => ToolExecResult {
                            is_error: true,
                            ..ToolExecResult::ok_readonly(format!("TOOL_ABORTED: {error}"))
                        },
                    };
                    let mut stop_reason = panicked.or_else(|| res.reported_stop().map(|(_, _, reason)| reason));
                    let mut diagnose = false;
                    if stop_reason.is_none() {
                        match ToolFailureStreak::observe(&mut streak, &tc, &res) {
                            StreakAction::Continue => {}
                            StreakAction::Nudge => {
                                res.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into()))
                            }
                            StreakAction::Diagnose => diagnose = true,
                            StreakAction::Stop(reason) => stop_reason = Some(reason),
                        }
                    }
                    executed.push((tc, res));
                    if stop_reason.is_some() || diagnose {
                        return ToolBatch {
                            executed,
                            skipped: calls[idx..].iter().map(|tc| tc.call_id.clone()).collect(),
                            streak,
                            stop_reason,
                            diagnose,
                        };
                    }
                }
            }
            ToolBatch { executed, skipped: Vec::new(), streak, stop_reason: None, diagnose: false }
        });
        turn.phase = InFlightPhase::RunningTools(handle);
        self.active_turn = Some(turn);
    }
}

async fn run_tool_call<T: ToolRunner>(
    runner: Arc<T>,
    run_id: &RunId,
    call_id: CallId,
    name: String,
    input: Value,
    token: CancellationToken,
    control: Arc<crate::TurnInputControl>,
) -> ToolExecResult {
    if let Some(error) = harness_types::invalid_tool_arguments(&input) {
        return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error) };
    }
    runner.execute_in_turn_controlled(run_id, call_id, name, input, token, control).await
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
    Block::ToolResult {
        content: model_tool_text(&call.name, res.output),
        call_id: call.call_id,
        is_error: res.is_error,
        images: res.images,
        artifact_ref: None,
    }
}

#[test]
fn partial_receipt_prunes_only_delivered_child() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO job_notification(id,session_id,kind,payload,created_at,delivered_at) VALUES ('a','s','job.subagent','{}',1,2),('b','s','job.subagent','{}',1,NULL);")?;
        Ok(())
    }).unwrap();
    let mut req = TurnRequest::new("A</task-notification>\nB</task-notification>\nhint");
    req.job_notification_ids = vec!["a".into(), "b".into()];
    req.job_notification_meta = Some(
        serde_json::json!({"kind":"job.subagent","jobs":[{"summary":"A"},{"summary":"B","applied_file_changes":2}]}),
    );
    prune_read_reports(&store, "s", &mut req).unwrap();
    assert_eq!(req.job_notification_ids, vec!["b"]);
    assert_eq!(req.user_input, "B</task-notification>\nhint");
    assert_eq!(req.job_notification_meta.unwrap()["applied_file_changes"], 2);
}

pub(super) fn prune_read_reports(store: &Store, sid: &str, request: &mut TurnRequest) -> Result<(), RuntimeError> {
    let ids = &mut request.job_notification_ids;
    let Some(meta) = request.job_notification_meta.as_mut().filter(|m| m["kind"] == "job.subagent" && ids.len() > 1)
    else {
        return Ok(());
    };
    let keep = store.read_with(|c| harness_store::job_notifications::pending_receipt_indices(c, sid, ids))?;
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

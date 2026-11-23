//! Session tool dispatch, policy checks, and tool observations.

use super::*;

fn cancelled_queued_tool(dispatcher: &Dispatcher, sid: &str, call: &CallId, name: &str) -> ToolExecResult {
    let output = "CANCELLED: tool cancelled while waiting for the execution slot";
    append_observed_event(dispatcher,sid,"tool.state",None,json!({"call_id":call,"name":name,"state":"cancelled","error":output}),None,auth::now_ms());
    ToolExecResult {is_error:true,..ToolExecResult::ok_readonly(output)}
}

impl SessionToolRunner {
    async fn acquire_execution_slot(&self, cancel: &CancellationToken) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        tokio::select! { biased; _ = cancel.cancelled() => None, slot = self.execution_slot.clone().lock_owned() => Some(slot) }
    }

    pub fn new(
        session_id: String,
        workspace_id: String,
        workspace_root: PathBuf,
        store: Store,
        features: Arc<Mutex<HarnessFeatures>>,
        policy_id: Arc<Mutex<String>>,
        dispatcher: Dispatcher,
        permissions: Arc<PermissionManager>,
    ) -> Self {
        let initial_features = features.lock().expect("features").clone();
        let mut gateway = ToolGateway::new(workspace_root.clone(), store.clone(), initial_features);
        gateway.attach_session(WorkspaceId::new(&workspace_id), SessionId::new(&session_id));
        Self {
            session_id,
            workspace_id,
            features,
            policy_id,
            dispatcher,
            permissions,
            browser: gateway.browser(),
            jobs: gateway.jobs().clone(),
            execution_slot: Arc::new(tokio::sync::Mutex::new(())),
            gateway: Arc::new(Mutex::new(gateway)),
            run_code_runner: Arc::new(Mutex::new(RunCodeRunner::new(RunCodeConfig::default()))),
            readonly_tool_access: None,
            rationale_repairs: Arc::new(Mutex::new(HashMap::new())),
            subagent_registry: None,
            mcp_host: None,
            workspace_root,
            store,
            slump_context: Default::default(),
            observations: Default::default(),
            touched_files: Default::default(),
            delta_read: Default::default(),
            #[cfg(test)]
            subagent_timeout_override_ms: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn set_job_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        self.gateway
            .lock()
            .expect("gateway")
            .set_job_wake_notify(notify);
    }

    /// 挂接共享的观察缓冲；测试构造的运行器默认持有一份独立缓冲。
    /// Attach shared observation buffers; runners built by tests keep a private pair by default.
    pub(crate) fn attach_mcp_host(&mut self, host: Arc<harness_tools::mcp::McpHost>) {
        self.mcp_host = Some(host);
    }

    pub(crate) fn attach_observations(
        &mut self,
        observations: crate::prefetch_outcome::TurnObservations,
    ) {
        self.observations = observations;
    }

    pub(crate) fn record_touched_file(&self, path: &str) {
        let norm = normalize_candidate_path(path);
        if norm.is_empty() {
            return;
        }
        let mut list = self.touched_files.lock().expect("touched_files");
        if let Some(pos) = list.iter().position(|p| p == &norm) {
            list.remove(pos);
        }
        list.insert(0, norm);
        if list.len() > 64 {
            list.truncate(64);
        }
    }

    pub(crate) fn touched_files_snapshot(&self) -> Vec<String> {
        self.touched_files.lock().expect("touched_files").clone()
    }
}

pub(super) fn is_supported_gateway_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "h.read"
            | "grep"
            | "h.grep"
            | "glob"
            | "h.glob"
            | "edit"
            | "h.edit"
            | "write"
            | "h.write"
            | "bash"
            | "h.bash"
            | "daemon_start"
            | "h.daemon_start"
            | "daemon_logs"
            | "h.daemon_logs"
            | "daemon_stop"
            | "h.daemon_stop"
            | "session_logs"
            | "h.session_logs"
            | "evidence_slice"
            | "h.evidence_slice"
            | "verify_targets"
            | "h.verify_targets"
            | "patch_proof"
            | "h.patch_proof"
            | "browser"
            | "h.browser"
    )
}

pub(super) fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "edit"
            | "h.edit"
            | "write"
            | "h.write"
            | "bash"
            | "h.bash"
            | "daemon_start"
            | "h.daemon_start"
            | "daemon_stop"
            | "h.daemon_stop"
            | "verify_targets"
            | "h.verify_targets"
    )
}

pub(super) fn is_file_write_tool(name: &str) -> bool {
    matches!(name, "edit" | "h.edit" | "write" | "h.write")
}

fn tool_effect_class(name: &str) -> &'static str {
    match name {
        "read" | "h.read" | "grep" | "h.grep" | "glob" | "h.glob" | "daemon_logs"
        | "h.daemon_logs" | "session_logs" | "h.session_logs" | "evidence_slice"
        | "h.evidence_slice" | "patch_proof" | "h.patch_proof" => "read",
        "edit" | "h.edit" | "write" | "h.write" => "mutate",
        _ => "exec",
    }
}

pub(super) fn canonical_permission_action(name: &str) -> &str {
    name.strip_prefix("h.").unwrap_or(name)
}

/// 有界批准预览，不要求用户盲批 / Bounded permission preview prevents blind approval.
pub(super) fn tool_permission_preview(input: &Value) -> Value {
    json!(input
        .get("content")
        .or_else(|| input.get("new_string"))
        .or_else(|| input.get("cmd"))
        .or_else(|| input.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .take(600)
        .collect::<String>())
}

/// 只采集已定义的修订/锚点拒绝与真实 Bash 非零退出，不把权限拒绝计作滑坡。/ Track defined revision/anchor rejections and real nonzero exits, never permission denial.
pub(super) fn gateway_slump_signal(
    tool: &str,
    result: std::result::Result<&Value, &ToolsError>,
) -> Option<harness_runtime::SlumpSignal> {
    match result {
        Err(err) => err
            .rejection_code()
            .and_then(harness_runtime::SlumpSignal::from_rejection_code),
        Ok(value) if matches!(tool, "bash" | "h.bash") && value["status"] == "failed" => value
            ["exit_code"]
            .as_i64()
            .filter(|c| *c != 0)
            .and_then(|c| i32::try_from(c).ok())
            .map(|exit_code| harness_runtime::SlumpSignal::BashNonZeroExit { exit_code }),
        _ => None,
    }
}

fn map_preflight_status(status: PreflightStatus) -> PreflightCompileStatus {
    match status {
        PreflightStatus::Passed => PreflightCompileStatus::Passed,
        PreflightStatus::Failed => PreflightCompileStatus::Failed,
        PreflightStatus::Skipped | PreflightStatus::NotRun => PreflightCompileStatus::Skipped,
    }
}

fn rationale_retry_result(retryable: bool) -> ToolExecResult {
    ToolExecResult {
        images: Vec::new(),
        output: json!({
            "code":"MISSING_RATIONALE", "executed":false, "retryable":retryable,
            "message":if retryable {
                "工具尚未执行；保留原参数，补充至少 15 个非空白字符、说明目的及必要性的 rationale 后重试；同一次调用仅可补参一次。"
            } else {
                "工具尚未执行；本次调用的 rationale 补参机会已用完，请停止重试并向用户说明。"
            }
        }).to_string(),
        is_error:true, applied_file_changes:0, squash_requested:false,
        tracked_op_succeeded:false, preflight_status:None, slump_signal:None, slump_outcomes:Vec::new(), harness_notes:Vec::new(),
    }
}

impl ToolRunner for SessionToolRunner {
    fn has_background_work(&self) -> bool {
        if self.jobs.list().iter().any(|j| !j.state.is_terminal()) { return true; }
        let Ok(gateway) = self.gateway.try_lock() else { return true; };
        gateway
                .daemon_list()
                .iter()
                .any(|d| matches!(d.state, harness_types::events::DaemonState::Running))
            || self
                .subagent_registry
                .as_ref()
                .and_then(|r| r.upgrade())
                .is_some_and(|r| {
                    r.cache_keepalive
                        .subagents
                        .lock()
                        .expect("subagents")
                        .get(&self.session_id)
                        .copied()
                        .unwrap_or(0)
                        > 0
                })
    }
    fn on_turn_start(&self) {
        self.rationale_repairs
            .lock()
            .expect("rationale repairs")
            .clear();
        self.slump_context.lock().expect("slump context").consulted = false;
        self.delta_read.lock().expect("delta_read").on_turn_start();
    }
    fn on_turn_session_state(&self, epoch_no: u64, model_id: &str) {
        self.delta_read
            .lock()
            .expect("delta_read")
            .sync_session_state(epoch_no, model_id);
    }
    fn on_context_invalidated(&self, reason: &str) {
        self.delta_read
            .lock()
            .expect("delta_read")
            .invalidate(reason);
    }
    fn on_turn_context(&self, user_input: String, tier: Tier) {
        let mut context = self.slump_context.lock().expect("slump context");
        context.user_input = user_input;
        context.tier = tier;
        if tier != Tier::Low {
            context.failures.clear();
        }
    }
    fn readonly_tool_access(&self) -> Option<bool> { self.readonly_tool_access }

    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
        self.readonly_tool_access.is_none().then(|| self.jobs.clone())
    }

    fn bridge_rationale_required(&self) -> bool {
        self.features.lock().expect("features").enable_rationale
    }

    fn mcp_tools_schema(&self) -> Vec<Value> {
        self.mcp_host
            .as_ref()
            .map(|h| h.tools_schema_values())
            .unwrap_or_default()
    }
    fn mcp_skills_entries(&self) -> Vec<String> {
        self.mcp_host
            .as_ref()
            .map(|h| h.skills_entries())
            .unwrap_or_default()
    }
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        if name == "job" && self.readonly_tool_access.is_none() {
            let (store, sid, jobs) = (self.store.clone(), self.session_id.clone(), self.jobs.clone());
            return Box::pin(async move { crate::agy_mcp::jobs::control(Some(&store), &sid, &jobs, &input, cancel).await });
        }
        let enabled = self.features.lock().expect("features").enable_rationale;
        if !enabled || harness_tools::mcp::is_mcp_tool_name(&name) {
            return self.execute_observed(call_id, name, input, cancel);
        }
        let mut arguments = input.clone();
        if let Some(object) = arguments.as_object_mut() {
            object.remove("rationale");
        }
        // New transport call IDs still refer to the same logical argument repair.
        let key = format!("{}:{}", name.trim_start_matches("h."), arguments);
        let invalid = validate_rationale(
            input.get("rationale").and_then(Value::as_str),
            &self.features.lock().expect("features"),
        )
        .is_err();
        let mut repairs = self.rationale_repairs.lock().expect("rationale repairs");
        if let Some(state) = repairs.get_mut(&key) {
            if let Some(result) = state {
                let mut result = result.clone();
                // Reused results must not account writes/slump/preflight effects twice.
                result.applied_file_changes = 0;
                result.squash_requested = false;
                result.tracked_op_succeeded = false;
                result.preflight_status = None;
                result.slump_signal = None;
                result.slump_outcomes.clear();
                result.harness_notes.clear();
                return Box::pin(async move { result });
            }
            // Reserve the one repair before awaiting. Concurrent/late repeats never execute twice.
            *state = Some(rationale_retry_result(false));
            drop(repairs);
            if invalid {
                return Box::pin(async { rationale_retry_result(false) });
            }
            let future = self.execute_observed(call_id, name, input, cancel);
            let repairs = self.rationale_repairs.clone();
            return Box::pin(async move {
                let result = future.await;
                repairs
                    .lock()
                    .expect("rationale repairs")
                    .insert(key, Some(result.clone()));
                result
            });
        }
        if invalid {
            repairs.insert(key, None);
        }
        drop(repairs);
        self.execute_observed(call_id, name, input, cancel)
    }
}

impl SessionToolRunner {
    pub(super) fn execute_once(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let session_id = self.session_id.clone();
        let workspace_id = self.workspace_id.clone();
        let features_lock = Arc::clone(&self.features);
        let policy_lock = Arc::clone(&self.policy_id);
        let dispatcher = self.dispatcher.clone();
        let permissions = Arc::clone(&self.permissions);
        let gateway = Arc::clone(&self.gateway);
        let run_code_runner = Arc::clone(&self.run_code_runner);
        let observations = self.observations.clone();
        let self_subagent = self.clone();
        let mcp_host = self.mcp_host.clone();

        Box::pin(async move {
            let running_job = crate::agy_mcp::jobs::RUNNING_JOB.try_with(Clone::clone).ok();
            let features = features_lock.lock().expect("features").clone();
            let policy = policy_lock.lock().expect("policy").clone();
            let is_mcp = harness_tools::mcp::is_mcp_tool_name(&name);
            let mcp_info = if is_mcp {
                mcp_host.as_ref().and_then(|h| h.tool_info(&name))
            } else {
                None
            };
            let effect_class = if is_mcp {
                if mcp_info.as_ref().and_then(|t| t.read_only_hint) == Some(true)
                    && mcp_info.as_ref().map(|t| t.name.as_str()) != Some("host_real_input")
                {
                    "read"
                } else {
                    "exec"
                }
            } else {
                tool_effect_class(&name)
            };
            // 工具入参在本回合留档，供“预取已够用”的标识符命中判定。
            // Keep this turn's tool arguments for the coverage identifier check.
            observations.record_tool_input(&input);
            let rationale_opt = input
                .get("rationale")
                .and_then(Value::as_str)
                .map(str::to_owned);

            let rationale_valid =
                is_mcp || validate_rationale(rationale_opt.as_deref(), &features).is_ok();
            if name != "subagent" || !rationale_valid {
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "running",
                        "name": name,
                        "rationale": rationale_opt,
                        "effect_class": effect_class,
                        "started_at_ms": auth::now_ms(),
                        "command_summary": crate::agy_mcp::command_summary(&name, &input),
                    }),
                    None,
                    auth::now_ms(),
                );
            }

            // 1. 校验 rationale（SPEC 1.8 MISSING_RATIONALE）
            // 1. Validate rationale when enable_rationale is true (SPEC 1.8 MISSING_RATIONALE).
            if !rationale_valid {
                let msg = rationale_retry_result(true).output;
                let display = super::tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "failed",
                        "name": name,
                        "error": msg,
                        "display": display,
                        "effect_class": effect_class,
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: msg,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                };
            }

            if name == "subagent" {
                return self_subagent.execute_subagent(call_id, input, cancel).await;
            }

            if matches!(name.as_str(), "session_logs" | "h.session_logs") {
                let out_val = super::run_code_host::session_logs_result(&self_subagent.store, &session_id, &input);
                let out_str = serde_json::to_string_pretty(&out_val)
                    .unwrap_or_else(|_| "{}".to_owned());
                let display = super::tool_display::build_tool_display(&name, &out_val);
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "completed",
                        "name": name,
                        "effect_class": effect_class,
                        "output": out_str.chars().take(16000).collect::<String>(),
                        "output_truncated": out_str.chars().count() > 16000,
                        "display": display,
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: out_str,
                    is_error: false,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                };
            }

            // 2. W12 常驻 Node run_code 执行器（独立 vm.createContext + h.* 回调网关与权限门禁）
            if name == "run_code" {
                let Some(_slot) = self_subagent.acquire_execution_slot(&cancel).await else {
                    return cancelled_queued_tool(&dispatcher, &session_id, &call_id, &name);
                };
                let Some(code) = input.get("code").and_then(Value::as_str).map(str::to_owned)
                else {
                    let msg = "INVALID_ARGUMENT: run_code requires a 'code' string".to_owned();
                    let display = super::tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "tool.state",
                        None,
                        json!({
                            "call_id": call_id.as_str(),
                            "state": "failed",
                            "name": name,
                            "error": msg,
                            "display": display,
                            "effect_class": effect_class,
                        }),
                        None,
                        auth::now_ms(),
                    );
                    return ToolExecResult {
                        images: Vec::new(),
                        output: msg,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    };
                };
                let readonly_tool_access = self_subagent.readonly_tool_access;
                let squash_transaction = readonly_tool_access.is_none()
                    && input["squash_transaction"].as_bool().unwrap_or(false);
                let timeout_ms = input.get("timeout_ms").and_then(Value::as_u64);

                let tool_cancel = match &running_job {
                    Some(job) => CancelToken::new().with_job_output(job.progress.clone(), None),
                    None => CancelToken::new(),
                };
                if cancel.is_cancelled() {
                    tool_cancel.cancel();
                }
                let worker_cancel = tool_cancel.clone();
                let tokio_handle = tokio::runtime::Handle::current();
                let async_cancel = cancel.clone();
                let call_id_str = call_id.as_str().to_owned();
                let session_id_clone = session_id.clone();
                let gateway_clone = Arc::clone(&gateway);
                let permissions_clone = Arc::clone(&permissions);
                let observations_clone = observations.clone();
                let managed_id = running_job.as_ref().map(|job| job.id.clone());

                let mut worker = tokio::task::spawn_blocking(move || {
                    // Serialize the entire batch, not just the Node exchange. Never
                    // hold the gateway lock while waiting for the runner or a host callback.
                    let mut runner = run_code_runner.lock().expect("run_code_runner");
                    {
                        let mut gw = gateway_clone.lock().expect("gateway");
                        gw.set_features(features);
                        let mut b_opts = BatchOptions::with_two_tier();
                        b_opts.squash_transaction = squash_transaction;
                        gw.begin_batch(b_opts)?;
                    }
                    let mut host = SessionRunCodeHost {
                        readonly_tool_access,
                        images: Vec::new(),
                        session_id: session_id_clone,
                        call_id: call_id_str.clone(),
                        policy: policy_lock,
                        permissions: permissions_clone,
                        gateway: Arc::clone(&gateway_clone),
                        browser: self_subagent.browser.clone(),
                        store: self_subagent.store.clone(),
                        tokio_handle,
                        async_cancel,
                        tracked_op_succeeded: false,
                        slump_outcomes: Vec::new(),
                        observations: observations_clone,
                        h_summary: Default::default(),
                        delta_read: Arc::clone(&self_subagent.delta_read),
                    };
                    let exec_res = runner.exec(
                        &call_id_str,
                        &code,
                        timeout_ms,
                        Some(worker_cancel),
                        &mut host,
                    );
                    let batch_res = {
                        let mut gw = gateway_clone.lock().expect("gateway");
                        gw.commit_batch()
                    };
                    let report = match batch_res {
                        Ok(r) => r,
                        Err(e) => {
                            let mut gw = gateway_clone.lock().expect("gateway");
                            let _ = gw.rollback_batch();
                            return Err(e);
                        }
                    };
                    if let Some(id) = managed_id {
                        let ids: Vec<_> = report.changes.iter().map(|change| change.change_id.clone()).collect();
                        if !ids.is_empty() {
                            host.store.write_with(move |tx, _| {
                                for change in ids { tx.execute("UPDATE file_change SET metadata_json=json_set(metadata_json,'$.bridge_job_id',?2) WHERE id=?1", (change, id.as_str()))?; }
                                Ok(())
                            })?;
                        }
                    }
                    Ok((
                        exec_res,
                        report,
                        host.tracked_op_succeeded,
                        host.slump_outcomes,
                        host.images,
                        host.h_summary,
                    ))
                });

                let joined = tokio::select! {
                    res = &mut worker => res,
                    _ = cancel.cancelled() => {
                        tool_cancel.cancel();
                        worker.await
                    }
                };
                let joined_res = joined
                    .unwrap_or_else(|e| Err(ToolsError::Io(std::io::Error::other(e.to_string()))));

                return match joined_res {
                    Ok((exec_res, report, tracked_op_succeeded, slump_outcomes, images, h_summary)) => {
                        let pf_status = report
                            .preflight
                            .as_ref()
                            .map(|pf| map_preflight_status(pf.status));
                        if let Some(pf) = &report.preflight {
                            let t2 = match pf.tier2_status {
                                PreflightStatus::Passed => "passed",
                                PreflightStatus::Failed => "failed",
                                PreflightStatus::Skipped | PreflightStatus::NotRun => "skipped",
                            };
                            append_observed_event(
                                &dispatcher,
                                &session_id,
                                "preflight.checked",
                                None,
                                json!({
                                    "call_id": call_id.as_str(),
                                    "workspace_id": workspace_id,
                                    "tier1_syntax_passed": pf.tier1_status == PreflightStatus::Passed,
                                    "tier2_compile_status": t2,
                                    "diagnostics_summary": pf.diagnostics.first().map(|d| d.message.clone()),
                                    "duration_ms": pf.elapsed_ms,
                                }),
                                None,
                                auth::now_ms(),
                            );
                        }
                        match exec_res {
                            Ok(outcome) if outcome.ok => {
                                let summary = h_summary.finish(&outcome.logs, Some(&outcome.value));
                                let mut out_obj = serde_json::Map::new();
                                out_obj.insert("ok".to_owned(), Value::Bool(true));
                                out_obj.insert("value".to_owned(), outcome.value);
                                if !outcome.logs.is_empty() {
                                    out_obj.insert("logs".to_owned(), json!(outcome.logs));
                                }
                                if !report.changes.is_empty() {
                                    out_obj.insert(
                                        "applied_changes".to_owned(),
                                        json!(report.changes),
                                    );
                                }
                                if let Some(pf) = &report.preflight {
                                    out_obj.insert("preflight".to_owned(), json!(pf));
                                }
                                if !report.diagnostics.is_empty() {
                                    out_obj.insert(
                                        "diagnostics".to_owned(),
                                        json!(report.diagnostics),
                                    );
                                }
                                if let Some(rej) = report.rejection_code {
                                    if rej == harness_types::RejectionCode::PreflightFailedNoSquash
                                    {
                                        out_obj.insert(
                                            "rejection_code".to_owned(),
                                            json!(rej.code_name()),
                                        );
                                    }
                                }
                                let out_val = Value::Object(out_obj);
                                let out_str = serde_json::to_string(&out_val)
                                    .unwrap_or_else(|_| "{}".to_owned());
                                let display = super::tool_display::build_tool_display(&name, &out_val);
                                append_observed_event(
                                    &dispatcher,
                                    &session_id,
                                    "tool.state",
                                    None,
                                    json!({
                                        "call_id": call_id.as_str(),
                                        "state": "completed",
                                        "name": name,
                                        "effect_class": effect_class,
                                        "output": out_str.chars().take(16000).collect::<String>(),
                                        "output_truncated": out_str.chars().count() > 16000,
                                        "display": display,
                                        "h_summary": summary,
                                    }),
                                    None,
                                    auth::now_ms(),
                                );
                                ToolExecResult {
                                    images: images.clone(),
                                    output: out_str,
                                    is_error: false,
                                    applied_file_changes: report.changes.len(),
                                    squash_requested: squash_transaction && report.squash_allowed,
                                    tracked_op_succeeded,
                                    preflight_status: pf_status,
                                    slump_signal: None,
                                    slump_outcomes: slump_outcomes.clone(),
                                    harness_notes: Vec::new(),
                                }
                            }
                            Ok(outcome) => {
                                let summary = h_summary.finish(&outcome.logs, Some(&outcome.value));
                                let err = outcome.error.unwrap_or(RunCodeErrorInfo {
                                    code: "EXEC_ERROR".to_owned(),
                                    message: "run_code execution failed".to_owned(),
                                    stack: None,
                                    detail: None,
                                });
                                let err_summary = format!("{}: {}", err.code, err.message);
                                let out_str = format_run_code_failure_json(
                                    &err,
                                    &outcome.logs,
                                    Some(&report),
                                );
                                append_observed_event(
                                    &dispatcher,
                                    &session_id,
                                    "tool.state",
                                    None,
                                    json!({
                                        "call_id": call_id.as_str(),
                                        "state": "failed",
                                        "name": name,
                                        "error": err_summary,
                                        "effect_class": effect_class,
                                        "h_summary": summary,
                                    }),
                                    None,
                                    auth::now_ms(),
                                );
                                ToolExecResult {
                                    images: images.clone(),
                                    output: out_str,
                                    is_error: true,
                                    applied_file_changes: report.changes.len(),
                                    squash_requested: false,
                                    tracked_op_succeeded: false,
                                    preflight_status: pf_status,
                                    slump_signal: None,
                                    slump_outcomes: slump_outcomes.clone(),
                                    harness_notes: Vec::new(),
                                }
                            }
                            Err(err) => {
                                let summary = h_summary.finish(&[], None);
                                let err_info = encode_tools_error_info(&err);
                                let err_summary =
                                    format!("{}: {}", err_info.code, err_info.message);
                                let out_str =
                                    format_run_code_failure_json(&err_info, &[], Some(&report));
                                append_observed_event(
                                    &dispatcher,
                                    &session_id,
                                    "tool.state",
                                    None,
                                    json!({
                                        "call_id": call_id.as_str(),
                                        "state": "failed",
                                        "name": name,
                                        "error": err_summary,
                                        "effect_class": effect_class,
                                        "h_summary": summary,
                                    }),
                                    None,
                                    auth::now_ms(),
                                );
                                ToolExecResult {
                                    images: images.clone(),
                                    output: out_str,
                                    is_error: true,
                                    applied_file_changes: report.changes.len(),
                                    squash_requested: false,
                                    tracked_op_succeeded: false,
                                    preflight_status: pf_status,
                                    slump_signal: None,
                                    slump_outcomes: slump_outcomes.clone(),
                                    harness_notes: Vec::new(),
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let err_info = encode_tools_error_info(&err);
                        let err_summary = format!("{}: {}", err_info.code, err_info.message);
                        let out_str = format_run_code_failure_json(&err_info, &[], None);
                        append_observed_event(
                            &dispatcher,
                            &session_id,
                            "tool.state",
                            None,
                            json!({
                                "call_id": call_id.as_str(),
                                "state": "failed",
                                "name": name,
                                "error": err_summary,
                                "effect_class": effect_class,
                            }),
                            None,
                            auth::now_ms(),
                        );
                        ToolExecResult {
                            images: Vec::new(),
                            output: out_str,
                            is_error: true,
                            applied_file_changes: 0,
                            squash_requested: false,
                            tracked_op_succeeded: false,
                            preflight_status: None,
                            slump_signal: None,
                            slump_outcomes: Vec::new(),
                            harness_notes: Vec::new(),
                        }
                    }
                };
            }

            if is_mcp {
                return execute_mcp_tool(
                    &self_subagent,
                    mcp_host.as_deref(),
                    mcp_info.as_ref(),
                    &call_id,
                    &name,
                    &policy,
                    effect_class,
                    input,
                    cancel,
                )
                .await;
            }

            // 3. 未装配的未知工具必须明确拒绝，绝不伪造成功
            // 3. Unwired or unknown tools must fail explicitly.
            if !is_supported_gateway_tool(&name) {
                let msg = format!("CAPABILITY_UNSUPPORTED: tool '{name}' is not wired in W11");
                let display = super::tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "failed",
                        "name": name,
                        "error": msg,
                        "display": display,
                        "effect_class": effect_class,
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: msg,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                };
            }

            if matches!(name.as_str(), "browser" | "h.browser") {
                return browser::execute(&self_subagent, &call_id, &name, input, cancel).await;
            }

            if matches!(name.as_str(), "patch_proof" | "h.patch_proof")
                && !features.proof_carrying_patch
            {
                let msg = "CAPABILITY_UNSUPPORTED: tool 'patch_proof' is disabled (HarnessFeatures::proof_carrying_patch = false)".to_owned();
                let display = super::tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "failed",
                        "name": name,
                        "error": msg,
                        "display": display,
                        "effect_class": effect_class,
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: msg,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                };
            }

            if matches!(name.as_str(), "verify_targets" | "h.verify_targets")
                && !features.targeted_verify
            {
                let msg = "CAPABILITY_UNSUPPORTED: tool 'verify_targets' is disabled (HarnessFeatures::targeted_verify = false)".to_owned();
                let display = super::tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &session_id,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "failed",
                        "name": name,
                        "error": msg,
                        "display": display,
                        "effect_class": effect_class,
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: msg,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                };
            }

            // 3. 写入/执行工具经权限门禁审批（除非 auto_approve 或已授 always 规则）
            // 3. Mutating/exec tools go through permission gate unless auto_approve or always-rule exists.
            if is_mutating_tool(&name)
                && policy != "auto_approve"
                && !(policy == "auto_edits" && is_file_write_tool(&name))
                && !permissions.has_always_rule(&session_id, &name)
            {
                if policy == "deny_unapproved" {
                    let msg =
                        format!("PERMISSION_DENIED: policy '{policy}' forbids unapproved '{name}'");
                    let display = super::tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "tool.state",
                        None,
                        json!({
                            "call_id": call_id.as_str(),
                            "state": "failed",
                            "name": name,
                            "error": msg,
                            "display": display,
                            "effect_class": effect_class,
                        }),
                        None,
                        auth::now_ms(),
                    );
                    return ToolExecResult {
                        images: Vec::new(),
                        output: msg,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    };
                }

                let resources = input
                    .get("path")
                    .or_else(|| input.get("cmd"))
                    .or_else(|| input.get("targets"))
                    .cloned()
                    .map(|v| if v.is_array() { v } else { json!([v]) })
                    .unwrap_or_else(|| json!([]));
                let Ok((perm_id, rx, deadline)) = permissions.request_permission_details(
                    &session_id,
                    call_id.as_str(),
                    &name,
                    resources,
                    tool_permission_preview(&input),
                ) else {
                    return ToolExecResult {
                        images: Vec::new(),
                        output: "PERMISSION_DENIED: failed to open permission request".to_owned(),
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    };
                };

                let decision = tokio::select! {
                    _ = cancel.cancelled() => {
                        permissions.resolve_cancelled(&perm_id);
                        return ToolExecResult {
                            images: Vec::new(),
                            output: "CANCELLED: tool call cancelled while awaiting permission".to_owned(),
                            is_error: true,
                            applied_file_changes: 0,
                            squash_requested: false,
                            tracked_op_succeeded: false,
                            preflight_status: None,
                            slump_signal: None,
                            slump_outcomes: Vec::new(),
                            harness_notes: Vec::new(),
                        };
                    }
                    _ = permissions.wait_until_deadline(deadline) => {
                        permissions.resolve_timeout(&perm_id);
                        PermissionDecisionKind::Reject
                    }
                    res = rx => res.unwrap_or(PermissionDecisionKind::Reject),
                };

                if decision == PermissionDecisionKind::Reject {
                    let msg = format!("PERMISSION_DENIED: '{name}' was not approved");
                    let display = super::tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "tool.state",
                        None,
                        json!({
                            "call_id": call_id.as_str(),
                            "state": "failed",
                            "name": name,
                            "error": msg,
                            "display": display,
                            "effect_class": effect_class,
                        }),
                        None,
                        auth::now_ms(),
                    );
                    return ToolExecResult {
                        images: Vec::new(),
                        output: msg,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: None,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    };
                }
            }

            // 4. 调用真实 ToolGateway（含沙箱边界校验与批次双层静默预检）
            // 4. Execute through real ToolGateway (workspace sandbox + two-tier silent preflight).
            let exec_name = name.clone();
            let exec_input = input.clone();
            let tool_cancel = match &running_job {
                Some(job) => CancelToken::new().with_job_output(job.progress.clone(), Some(job.id.clone())),
                None => CancelToken::new(),
            };
            if cancel.is_cancelled() {
                tool_cancel.cancel();
            }
            let worker_cancel = tool_cancel.clone();
            let worker_features = features.clone();
            let _slot = if is_file_write_tool(&name) || matches!(name.as_str(), "bash" | "h.bash") {
                let Some(slot) = self_subagent.acquire_execution_slot(&cancel).await else {
                    return cancelled_queued_tool(&dispatcher, &session_id, &call_id, &name);
                };
                Some(slot)
            } else { None };
            if cancel.is_cancelled() { tool_cancel.cancel(); }
            let terminal = running_job.as_ref().map(|job| job.exec_status.clone());
            let mut worker = tokio::task::spawn_blocking(move || {
                if matches!(exec_name.as_str(), "bash" | "h.bash") {
                    let execute = {
                        let mut gw = gateway.lock().expect("gateway");
                        gw.set_features(worker_features);
                        gw.prepare_bash_call(exec_input, Some(worker_cancel))?
                    };
                    let mut result = execute()?;
                    if let Some(terminal) = terminal { *terminal.lock().unwrap() = Some((result.status, result.exit_code)); }
                    gateway.lock().expect("gateway").finish_bash(&mut result);
                    return Ok((serde_json::to_value(result)?, 0usize, None, Vec::new()));
                }
                let is_write = is_file_write_tool(&exec_name);
                // A direct file mutation must own the same batch boundary as run_code.
                let _batch_guard = is_write.then(|| run_code_runner.lock().expect("run_code_runner"));
                let mut gw = gateway.lock().expect("gateway");
                gw.set_features(worker_features);
                if is_write {
                    gw.begin_batch(BatchOptions::with_two_tier())?;
                    match gw.call_tool(&exec_name, exec_input) {
                        Ok(val) => {
                            let report = gw.commit_batch()?;
                            Ok((val, report.changes.len(), report.preflight, Vec::new()))
                        }
                        Err(e) => {
                            let _ = gw.rollback_batch();
                            Err(e)
                        }
                    }
                } else {
                    let (val, images) =
                        gw.call_tool_with_images(&exec_name, exec_input, Some(worker_cancel))?;
                    Ok((val, 0usize, None, images))
                }
            });
            let joined = tokio::select! {
                res = &mut worker => res,
                _ = cancel.cancelled() => {
                    tool_cancel.cancel();
                    // The process runner bounds tree termination and pipe draining to two seconds.
                    worker.await
                }
            };
            let exec_res = joined.unwrap_or_else(|e| {
                Err(harness_tools::ToolsError::Io(std::io::Error::other(
                    e.to_string(),
                )))
            });

            match exec_res {
                Ok((val, applied_changes, preflight, images)) => {
                    observations.record_read_tool_call(&name, &input);
                    if matches!(
                        name.as_str(),
                        "read" | "h.read" | "write" | "h.write" | "edit" | "h.edit"
                    ) {
                        if let Some(p) = input.get("path").and_then(Value::as_str) {
                            self_subagent.record_touched_file(p);
                        }
                    }
                    let pf_status = preflight.as_ref().map(|pf| map_preflight_status(pf.status));
                    if let Some(pf) = &preflight {
                        let t2 = match pf.tier2_status {
                            PreflightStatus::Passed => "passed",
                            PreflightStatus::Failed => "failed",
                            PreflightStatus::Skipped | PreflightStatus::NotRun => "skipped",
                        };
                        append_observed_event(
                            &dispatcher,
                            &session_id,
                            "preflight.checked",
                            None,
                            json!({
                                "call_id": call_id.as_str(),
                                "workspace_id": workspace_id,
                                "tier1_syntax_passed": pf.tier1_status == PreflightStatus::Passed,
                                "tier2_compile_status": t2,
                                "diagnostics_summary": pf.diagnostics.first().map(|d| d.message.clone()),
                                "duration_ms": pf.elapsed_ms,
                            }),
                            None,
                            auth::now_ms(),
                        );
                    }
                    let out_str = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
                    let display = super::tool_display::build_tool_display(&name, &val);
                    let mut completed_payload = json!({
                        "call_id": call_id.as_str(),
                        "state": "completed",
                        "name": name,
                        "effect_class": effect_class,
                        "output": out_str.chars().take(16000).collect::<String>(),
                        "output_truncated": out_str.chars().count() > 16000,
                        "display": display,
                    });
                    if let Some(meta) = build_tool_state_meta(&name, &input, Ok(&val)) {
                        completed_payload["meta"] = meta;
                    }
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "tool.state",
                        None,
                        completed_payload,
                        None,
                        auth::now_ms(),
                    );
                    let slump_signal = gateway_slump_signal(&name, Ok(&val));
                    // The raw value/string above feeds display and audit. New model text is
                    // stored in the tool message as sent, so replay never reprojects history.
                    if let Some(job) = &running_job { *job.full_output.lock().unwrap() = Some(out_str.clone()); }
                    let projected_val = harness_tools::project_tool_result_with_context(&name, &val, &features, Some(&self_subagent.workspace_root));
                    let output = if features.delta_read && matches!(name.as_str(), "read" | "h.read") {
                        match self_subagent
                            .delta_read
                            .lock()
                            .expect("delta_read")
                            .project_read(&input, projected_val.as_ref())
                        {
                            std::borrow::Cow::Borrowed(_) => match projected_val {
                                std::borrow::Cow::Borrowed(_) => out_str,
                                std::borrow::Cow::Owned(projected) => {
                                    serde_json::to_string(&projected).unwrap_or(out_str)
                                }
                            },
                            std::borrow::Cow::Owned(delta_proj) => {
                                serde_json::to_string(&delta_proj).unwrap_or(out_str)
                            }
                        }
                    } else {
                        match projected_val {
                            std::borrow::Cow::Borrowed(_) => out_str,
                            std::borrow::Cow::Owned(projected) => {
                                serde_json::to_string(&projected).unwrap_or(out_str)
                            }
                        }
                    };
                    ToolExecResult {
                        images,
                        output,
                        is_error: slump_signal.is_some(),
                        applied_file_changes: applied_changes,
                        squash_requested: false,
                        tracked_op_succeeded: is_mutating_tool(&name)
                            && slump_signal.is_none()
                            && (!matches!(name.as_str(), "bash" | "h.bash")
                                || val["status"] == "succeeded"),
                        preflight_status: pf_status,
                        slump_signal,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    }
                }
                Err(err) => {
                    let code_prefix = err
                        .rejection_code()
                        .map(|c| format!("{}: ", c.code_name()))
                        .unwrap_or_default();
                    let msg = if matches!(err, ToolsError::Store(_)) {
                        eprintln!("tool storage diagnostic: {err:?}");
                        "文件操作未完成：本地存储暂时出错，请重试；若仍失败请保留会话并查看服务诊断 / File operation incomplete: retry, or retain the session and inspect server diagnostics".to_owned()
                    } else {
                        format!("{code_prefix}{err}")
                    };
                    let display = super::tool_display::build_tool_error_display(&name, &msg);
                    let mut failed_payload = json!({
                        "call_id": call_id.as_str(),
                        "state": "failed",
                        "name": name,
                        "error": msg,
                        "display": display,
                        "effect_class": effect_class,
                    });
                    if let Some(meta) = build_tool_state_meta(&name, &input, Err(&err)) {
                        failed_payload["meta"] = meta;
                    }
                    append_observed_event(
                        &dispatcher,
                        &session_id,
                        "tool.state",
                        None,
                        failed_payload,
                        None,
                        auth::now_ms(),
                    );
                    ToolExecResult {
                        images: Vec::new(),
                        output: msg,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: err
                            .rejection_code()
                            .and_then(harness_runtime::SlumpSignal::from_rejection_code),
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                    }
                }
            }
        })
    }
}

async fn execute_mcp_tool(
    runner: &SessionToolRunner,
    mcp_host: Option<&harness_tools::mcp::McpHost>,
    tool_info: Option<&harness_tools::mcp::McpToolInfo>,
    call_id: &CallId,
    qualified_name: &str,
    policy: &str,
    effect_class: &str,
    input: Value,
    cancel: CancellationToken,
) -> ToolExecResult {
    let fail = |msg: String| {
        append_observed_event(
            &runner.dispatcher,
            &runner.session_id,
            "tool.state",
            None,
            json!({
                "call_id": call_id.as_str(),
                "state": "failed",
                "name": qualified_name,
                "error": msg,
                "effect_class": effect_class,
            }),
            None,
            auth::now_ms(),
        );
        ToolExecResult {
            images: Vec::new(),
            output: msg,
            is_error: true,
            applied_file_changes: 0,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
        }
    };

    let Some(host) = mcp_host else {
        return fail(format!("CAPABILITY_UNSUPPORTED: MCP host not attached for '{qualified_name}'"));
    };
    let Some((server_name, remote_tool)) = harness_tools::mcp::parse_mcp_tool_name(qualified_name) else {
        return fail(format!("INVALID_ARGUMENT: malformed MCP tool name '{qualified_name}'"));
    };

    let info_owned;
    let info = match tool_info {
        Some(i) => Some(i),
        None => {
            info_owned = host.tool_info(qualified_name);
            info_owned.as_ref()
        }
    };

    let always_confirm = remote_tool == "host_real_input";
    let read_only = !always_confirm
        && info.and_then(|t| t.read_only_hint) == Some(true);

    if !read_only {
        let need_prompt = always_confirm
            || (policy != "auto_approve"
                && !runner
                    .permissions
                    .has_always_rule(&runner.session_id, qualified_name));
        if need_prompt {
            if policy == "deny_unapproved" {
                return fail(format!(
                    "PERMISSION_DENIED: policy '{policy}' forbids unapproved '{qualified_name}'"
                ));
            }
            let Ok((perm_id, rx, deadline)) = runner.permissions.request_permission_details(
                &runner.session_id,
                call_id.as_str(),
                qualified_name,
                json!([server_name, remote_tool]),
                input.clone(),
            ) else {
                return fail("PERMISSION_DENIED: failed to open permission request".to_owned());
            };
            let decision = tokio::select! {
                _ = cancel.cancelled() => {
                    runner.permissions.resolve_cancelled(&perm_id);
                    return fail("CANCELLED: MCP tool call cancelled while awaiting permission".to_owned());
                }
                _ = tokio::time::sleep_until(deadline) => {
                    runner.permissions.resolve_timeout(&perm_id);
                    PermissionDecisionKind::Reject
                }
                res = rx => res.unwrap_or(PermissionDecisionKind::Reject),
            };
            if decision == PermissionDecisionKind::Reject {
                return fail(format!("PERMISSION_DENIED: '{qualified_name}' was not approved"));
            }
        }
    }

    let mcp_cancel = harness_tools::jobs::CancelToken::new();
    let mcp_cancel_trigger = mcp_cancel.clone();
    let call_fut = host.call_tool(
        server_name,
        remote_tool,
        input,
        Some(&runner.store),
        mcp_cancel,
    );
    let call_res = tokio::select! {
        _ = cancel.cancelled() => {
            mcp_cancel_trigger.cancel();
            Err("CANCELLED: MCP tool call cancelled".to_owned())
        }
        r = call_fut => r,
    };

    match call_res {
        Ok(out) => {
            append_observed_event(
                &runner.dispatcher,
                &runner.session_id,
                "tool.state",
                None,
                json!({
                    "call_id": call_id.as_str(),
                    "state": if out.is_error { "failed" } else { "completed" },
                    "name": qualified_name,
                    "effect_class": effect_class,
                    "output": out.output.chars().take(16000).collect::<String>(),
                    "output_truncated": out.output.chars().count() > 16000,
                }),
                None,
                auth::now_ms(),
            );
            ToolExecResult {
                images: out.images,
                output: out.output,
                is_error: out.is_error,
                applied_file_changes: 0,
                squash_requested: false,
                tracked_op_succeeded: false,
                preflight_status: None,
                slump_signal: None,
                slump_outcomes: Vec::new(),
                harness_notes: Vec::new(),
            }
        }
        Err(err) => fail(err),
    }
}

fn tool_error_code(err: &harness_tools::ToolsError) -> String {
    if let Some(code) = err.rejection_code() {
        return code.code_name().to_owned();
    }
    match err {
        harness_tools::ToolsError::NotFound { .. } => "NOT_FOUND",
        harness_tools::ToolsError::InvalidArgument(_) => "INVALID_ARGUMENT",
        harness_tools::ToolsError::PathEscape { .. } => "PATH_ESCAPE",
        harness_tools::ToolsError::Io(_) => "IO_ERROR",
        harness_tools::ToolsError::Json(_) => "JSON_ERROR",
        harness_tools::ToolsError::Store(_) => "STORE_ERROR",
        _ => "TOOL_ERROR",
    }
    .to_owned()
}

fn edit_new_text_chars(input: &Value) -> usize {
    input
        .get("edits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("new_text").and_then(Value::as_str))
                .map(|s| s.chars().count())
                .sum()
        })
        .unwrap_or(0)
}

fn build_tool_state_meta(
    name: &str,
    input: &Value,
    result: std::result::Result<&Value, &harness_tools::ToolsError>,
) -> Option<Value> {
    match name {
        "read" | "h.read" => match result {
            Ok(val) => {
                let path = val
                    .get("path")
                    .and_then(Value::as_str)
                    .or_else(|| input.get("path").and_then(Value::as_str))?;
                let returned_bytes = val
                    .get("numbered_content")
                    .and_then(Value::as_str)
                    .map(|s| s.len() as u64)
                    .or_else(|| val.get("content").and_then(Value::as_str).map(|s| s.len() as u64))
                    .unwrap_or(0);
                Some(json!({
                    "path": path,
                    "start_line": val.get("start_line").and_then(Value::as_u64),
                    "end_line": val.get("end_line").and_then(Value::as_u64),
                    "total_lines": val.get("total_lines").and_then(Value::as_u64),
                    "source_bytes": val.get("bytes").and_then(Value::as_u64),
                    "returned_bytes": returned_bytes,
                    "rev_short": val.get("rev_short").and_then(Value::as_str),
                    "blake3": val.get("blake3").and_then(Value::as_str),
                }))
            }
            Err(err) => Some(json!({
                "path": input.get("path").and_then(Value::as_str),
                "start_line": input.get("start").and_then(Value::as_u64),
                "end_line": input.get("end").and_then(Value::as_u64),
                "ok": false,
                "error_code": tool_error_code(err),
            })),
        },
        "edit" | "h.edit" => {
            let new_text_chars = edit_new_text_chars(input);
            match result {
                Ok(val) => Some(json!({
                    "path": val
                        .get("path")
                        .and_then(Value::as_str)
                        .or_else(|| input.get("path").and_then(Value::as_str)),
                    "ok": true,
                    "error_code": Value::Null,
                    "new_text_chars": new_text_chars,
                    "before_rev_short": val.get("before_rev_short").and_then(Value::as_str),
                    "rev_short": val.get("after_rev_short").and_then(Value::as_str),
                    "blake3": val.get("after_blake3").and_then(Value::as_str),
                })),
                Err(err) => {
                    let detail = match err {
                        harness_tools::ToolsError::Rejection(r) => r.detail.as_ref(),
                        _ => None,
                    };
                    Some(json!({
                        "path": input.get("path").and_then(Value::as_str),
                        "ok": false,
                        "error_code": tool_error_code(err),
                        "new_text_chars": new_text_chars,
                        "expected_rev": input.get("expected_rev").and_then(Value::as_str),
                        "actual_rev_short": detail.and_then(|d| d.get("actual_rev_short")).and_then(Value::as_str),
                        "actual_blake3": detail.and_then(|d| d.get("actual_blake3")).and_then(Value::as_str),
                    }))
                }
            }
        }
        _ => None,
    }
}


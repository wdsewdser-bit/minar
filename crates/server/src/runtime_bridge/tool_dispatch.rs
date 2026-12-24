//! Session tool dispatch, policy checks, and tool observations.

use super::*;

// Immutable origin carried by this invocation, not inferred from the run projection.
tokio::task_local! { static SUBAGENT_ORIGIN: RunId; }

fn cancelled_queued_tool(dispatcher: &Dispatcher, sid: &str, call: &CallId, name: &str) -> ToolExecResult {
    let output = "CANCELLED: tool cancelled while waiting for the execution slot";
    append_observed_event(
        dispatcher,
        sid,
        "tool.state",
        None,
        json!({"call_id":call,"name":name,"state":"cancelled","error":output}),
        None,
        auth::now_ms(),
    );
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(output) }
}

/// Closes a call that never started: the card shows the message the model gets.
fn fail_call(
    dispatcher: &Dispatcher,
    sid: &str,
    call: &CallId,
    name: &str,
    effect_class: &str,
    msg: String,
) -> ToolExecResult {
    append_observed_event(
        dispatcher,
        sid,
        "tool.state",
        None,
        json!({
            "call_id": call.as_str(),
            "state": "failed",
            "name": name,
            "error": msg,
            "display": tool_display::build_tool_error_display(name, &msg),
            "effect_class": effect_class,
        }),
        None,
        auth::now_ms(),
    );
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(msg) }
}

/// Runs work that waits for the disk or the database, which would hold up every session that shares the async worker.
pub(super) async fn off_worker<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // The runtime is shutting down, and whoever waits here goes with it.
        Err(_) => std::future::pending().await,
    }
}

#[derive(Clone, Default)]
pub(super) struct ToolLane {
    gate: Arc<tokio::sync::Mutex<()>>,
    owner: crate::agy_mcp::jobs::LaneOwner,
}

impl ToolLane {
    pub(super) async fn lock(
        &self,
        owner: &str,
        queue: Option<&crate::agy_mcp::jobs::QueueWait>,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let guard = match self.gate.clone().try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                if let Some(queue) = queue {
                    *queue.waiting_on.lock().unwrap() = Some(self.owner.clone());
                }
                let guard = self.gate.clone().lock_owned().await;
                if let Some(queue) = queue {
                    *queue.waiting_on.lock().unwrap() = None;
                }
                guard
            }
        };
        *self.owner.lock().unwrap() = owner.to_owned();
        guard
    }
}

fn lane_owner(job: Option<&crate::agy_mcp::jobs::RunningJob>, call: &CallId) -> String {
    job.map_or_else(|| format!("call_id={call}"), |job| format!("job_id={}", job.id))
}

impl SessionToolRunner {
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
            execution_slot: Default::default(),
            background_shell: Arc::new(tokio::sync::Mutex::new(())),
            keeper_bash_enabled: Arc::new(AtomicBool::new(false)),
            script_lane: Default::default(),
            keeper_run_code: Default::default(),
            gateway: Arc::new(Mutex::new(gateway)),
            run_code_runner: Arc::new(Mutex::new(RunCodeRunner::new(RunCodeConfig::default()))),
            readonly_tool_access: None,
            is_subagent: false,
            api_parent_id: None,
            team_job: None,
            api_child: None,
            child_event_session_id: None,
            window_server: Default::default(),
            subagent_registry: None,
            child_slots: None,
            child_override: None,
            hot_child_replies: Default::default(),
            mcp_host: None,
            workspace_root,
            store,
            slump_context: Default::default(),
            observations: Default::default(),
            touched_files: Default::default(),
            behavior_gate: Default::default(),
            behavior_gate_clock: Default::default(),
            behavior_gate_context_tokens: Default::default(),
            behavior_gate_subagent_exposed: Default::default(),
            behavior_gate_forbids_delegation: Default::default(),
            behavior_gate_readonly_intent: Default::default(),
            #[cfg(test)]
            subagent_timeout_override_ms: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn set_job_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        self.gateway.lock().expect("gateway").set_job_wake_notify(notify);
    }

    /// 挂接共享的观察缓冲；测试构造的运行器默认持有一份独立缓冲。
    /// Attach shared observation buffers; runners built by tests keep a private pair by default.
    pub(crate) fn attach_mcp_host(&mut self, host: Arc<harness_tools::mcp::McpHost>) {
        self.mcp_host = Some(host);
    }

    pub(crate) fn attach_observations(&mut self, observations: crate::prefetch_outcome::TurnObservations) {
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

    pub(super) fn chatgpt_accounts(&self) -> Option<Arc<harness_providers::chatgpt::session::ChatGptSession>> {
        Some(self.subagent_registry.as_ref()?.upgrade()?.chatgpt.clone())
    }

    pub(super) fn tool_event_session_id(&self) -> &str {
        self.child_event_session_id.as_deref().unwrap_or(&self.session_id)
    }
}

pub(super) fn is_supported_gateway_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "h.read"
            | "h.apply_patch"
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
            | "makefun_deliver"
            | "h.makefun_deliver"
            | "image_gen"
            | "h.image_gen"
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
            | "h.apply_patch"
            | "bash"
            | "h.bash"
            | "daemon_start"
            | "h.daemon_start"
            | "daemon_stop"
            | "h.daemon_stop"
            | "verify_targets"
            | "h.verify_targets"
            | "makefun_deliver"
            | "h.makefun_deliver"
            | "image_gen"
            | "h.image_gen"
    )
}

pub(super) fn is_file_write_tool(name: &str) -> bool {
    matches!(name, "edit" | "h.edit" | "write" | "h.write" | "h.apply_patch")
}

fn tool_effect_class(name: &str) -> &'static str {
    match name {
        "read" | "h.read" | "grep" | "h.grep" | "glob" | "h.glob" | "daemon_logs" | "h.daemon_logs"
        | "session_logs" | "h.session_logs" | "evidence_slice" | "h.evidence_slice" | "patch_proof"
        | "h.patch_proof" => "read",
        "edit" | "h.edit" | "write" | "h.write" | "h.apply_patch" => "mutate",
        _ => "exec",
    }
}

pub(super) fn canonical_permission_action(name: &str) -> &str {
    name.strip_prefix("h.").unwrap_or(name)
}

/// Preview cap; a cut preview says so at its end.
const PERMISSION_PREVIEW_CHARS: usize = 12_000;

/// What the approval card shows, so that nobody approves blind: the real diff of a file change, the command, the
/// patch, else all arguments. As in `approval_resources`, a field the tool ignores is never shown in their place.
pub(super) fn tool_permission_preview(workspace: &Path, tool: &str, input: &Value) -> Value {
    let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let path = text("path").unwrap_or_default();
    let shown = match canonical_permission_action(tool) {
        "edit" => edit_preview(workspace, &path, input),
        "write" => text("content").map(|content| {
            let opts = harness_tools::files::WriteOptions { expected_rev: None, force: true };
            harness_tools::files::prepare_write(workspace, &path, &content, opts)
                .ok()
                .filter(|plan| plan.before_bytes.is_some() && !plan.unified_diff.is_empty())
                .map_or(content, |plan| plan.unified_diff)
        }),
        "bash" | "daemon_start" => text("cmd").map(|cmd| {
            // Where and how it runs, when that is not the default shell in the workspace root.
            let place: Vec<String> =
                ["cwd", "shell"].into_iter().filter_map(|key| Some(format!("{key}: {}", text(key)?))).collect();
            if place.is_empty() {
                cmd
            } else {
                format!("{cmd}\n[{}]", place.join(", "))
            }
        }),
        "apply_patch" => text("patch"),
        _ => None,
    };
    let shown = shown
        .filter(|shown| !shown.is_empty())
        .or_else(|| {
            input.as_object().filter(|args| !args.is_empty()).and_then(|_| serde_json::to_string_pretty(input).ok())
        })
        .unwrap_or_default();
    let total = shown.chars().count();
    if total <= PERMISSION_PREVIEW_CHARS {
        return json!(shown);
    }
    let head: String = shown.chars().take(PERMISSION_PREVIEW_CHARS).collect();
    json!(format!("{head}\n…（预览已截断：共 {total} 字，只显示前 {PERMISSION_PREVIEW_CHARS} 字）"))
}

/// 算不出差异（版本过期、锚点对不上）时批准后也会被拒绝，但仍把模型想改的内容列出来。
/// A stale or mismatched edit is rejected after approval anyway; still list what the model asked for.
fn edit_preview(workspace: &Path, path: &str, input: &Value) -> Option<String> {
    let edits = input.get("edits")?;
    let rev = input.get("expected_rev").and_then(Value::as_str).map(str::to_owned);
    let plan = harness_tools::files::resolve_edit_args(workspace, path, edits.clone(), rev, true)
        .and_then(|(hunks, rev)| harness_tools::files::prepare_edit(workspace, path, hunks, &rev));
    if let Ok(plan) = plan {
        return Some(plan.unified_diff);
    }
    let one = std::slice::from_ref(edits);
    let lines = |sign: char, text: Option<&Value>| -> String {
        text.and_then(Value::as_str).unwrap_or_default().lines().map(|line| format!("{sign}{line}\n")).collect()
    };
    Some(
        edits
            .as_array()
            .map_or(one, Vec::as_slice)
            .iter()
            .map(|hunk| {
                let at = hunk
                    .get("start")
                    .map(|start| format!("@@ {start}-{} @@\n", hunk.get("end").unwrap_or(start)))
                    .unwrap_or_default();
                format!(
                    "{at}{}{}",
                    lines('-', hunk.get("old_anchor").or_else(|| hunk.get("old"))),
                    lines('+', hunk.get("new_text").or_else(|| hunk.get("new")))
                )
            })
            .collect(),
    )
}

/// 只采集已定义的修订/锚点拒绝与真实 Bash 非零退出，不把权限拒绝计作滑坡。/ Track defined revision/anchor rejections and real nonzero exits, never permission denial.
pub(super) fn gateway_slump_signal(
    tool: &str,
    result: std::result::Result<&Value, &ToolsError>,
) -> Option<harness_runtime::SlumpSignal> {
    match result {
        Err(err) => err.rejection_code().and_then(harness_runtime::SlumpSignal::from_rejection_code),
        Ok(value) if matches!(tool, "bash" | "h.bash") && value["status"] == "failed" => value["exit_code"]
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

impl ToolRunner for SessionToolRunner {
    fn hot_wait_ref(&self, call: &CallId) -> Option<Value> {
        self.hot_child_wait_ref(call)
            .or_else(|| self.jobs.hot_keeper_wait(call).map(|wait| json!({"kind":"keeper_job","wait":wait})))
            .or_else(|| (!self.is_subagent).then(|| self.permissions.hot_wait_ref(&self.session_id, call)).flatten())
    }
    fn restore_hot_wait(&self, call: &CallId, wait: &Value) -> std::result::Result<(), String> {
        match wait["kind"].as_str() {
            Some("child") => self.restore_hot_child_wait(call, wait),
            Some("keeper_job") => {
                let saved = serde_json::from_value(wait["wait"].clone())
                    .map_err(|e| format!("invalid keeper job wait: {e}"))?;
                self.jobs.restore_keeper_wait(call, saved);
                Ok(())
            }
            _ => self.permissions.restore_hot_wait(&self.session_id, call, wait),
        }
    }
    fn has_background_work(&self) -> bool {
        self.jobs.list().iter().any(|j| !j.state.is_terminal())
            || self.blocks_window_handoff()
            || self.gateway.try_lock().map_or(true, |gw| {
                gw.daemon_list().iter().any(|d| d.state == harness_types::events::DaemonState::Running)
            })
            || self.subagent_registry.as_ref().and_then(|r| r.upgrade()).is_some_and(|r| {
                r.cache_keepalive.subagents.lock().expect("subagents").get(&self.session_id).copied().unwrap_or(0) > 0
            })
    }
    fn blocks_window_handoff(&self) -> bool {
        // Session daemons (owned by ToolGateway/Keeper) and detached background subagents
        // (independent child sessions reporting via durable job_notification) outlive
        // Claude native windows cleanly and must not trap a session past its context limit.
        // Foreground tools and foreground subagents are already gated by ToolActivity.
        self.jobs.blocks_handoff()
    }
    fn window_handoff_block_reason(&self) -> Option<String> {
        self.jobs.handoff_block_reason()
    }
    fn on_turn_start(&self) {
        self.slump_context.lock().expect("slump context").consulted = false;
    }
    fn on_turn_context(&self, user_input: String, tier: Tier) {
        if self.features.lock().expect("features").soft_gate {
            self.behavior_gate_forbids_delegation.store(text_forbids_delegation(&user_input), Ordering::Relaxed);
            self.behavior_gate_readonly_intent.store(text_is_readonly_intent(&user_input), Ordering::Relaxed);
        }
        let mut context = self.slump_context.lock().expect("slump context");
        context.user_input = user_input;
        context.tier = tier;
        if tier != Tier::Low {
            context.failures.clear();
        }
    }
    fn attach_behavior_gate(
        &self,
        gate: Option<Arc<Mutex<harness_runtime::BehaviorGate>>>,
        clock: Option<Arc<dyn harness_runtime::Clock>>,
    ) {
        *self.behavior_gate.lock().expect("behavior_gate") = gate;
        *self.behavior_gate_clock.lock().expect("behavior_gate_clock") = clock;
    }
    fn on_behavior_gate_context(&self, context_tokens: u64, subagent_exposed: bool) {
        self.behavior_gate_context_tokens.store(context_tokens, Ordering::Relaxed);
        self.behavior_gate_subagent_exposed.store(subagent_exposed, Ordering::Relaxed);
    }
    fn on_behavior_gate_sdk_batch(&self, batch: &(String, String)) {
        if let Some(gate) = self.behavior_gate.lock().expect("behavior_gate").as_ref() {
            gate.lock().expect("behavior_gate lock").observe_sdk_batch(&self.session_id, batch);
        }
    }
    fn behavior_gate_context_sink(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        Some(Arc::clone(&self.behavior_gate_context_tokens))
    }
    fn readonly_tool_access(&self) -> Option<bool> {
        self.readonly_tool_access
    }

    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
        (self.readonly_tool_access.is_none() && !self.is_subagent && self.api_child.is_none())
            .then(|| self.jobs.clone())
    }

    fn hot_deploy_tool_schema(&self) -> Option<Value> {
        self.hot_native_deployer()?;
        Some(json!({
            "name": "deploy_hot",
            "description": "Queue an already staged Minar release. Queued is not switched; this turn receives the verdict before its next request.",
            "parameters": {"type":"object","properties":{"release_dir":{"type":"string"}},
                "required":["release_dir"],"additionalProperties":false}
        }))
    }
    fn mcp_tools_schema(&self) -> Vec<Value> {
        self.mcp_host.as_ref().map(|h| h.tools_schema_values()).unwrap_or_default()
    }
    fn mcp_skills_entries(&self) -> Vec<String> {
        self.mcp_host.as_ref().map(|h| h.skills_entries()).unwrap_or_default()
    }
    fn execute_in_turn(
        &self,
        run: &RunId,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        self.execute_owned_turn(run, call_id, name, input, cancel, None)
    }

    fn window_boundary(
        &self,
        run: &RunId,
        boundary: harness_runtime::WindowBoundary,
    ) -> BoxFuture<Option<harness_runtime::WindowVerdict>> {
        match self.window_server.upgrade() {
            Some(server) => server.api_boundary(&self.session_id, run.as_str(), boundary),
            None => Box::pin(async { None }),
        }
    }

    fn window_switched(&self, run: &RunId, retained: Vec<(String, Value)>) -> BoxFuture<Option<String>> {
        match self.window_server.upgrade() {
            Some(server) => server.api_switched(&self.session_id, run.as_str(), retained),
            None => Box::pin(async { None }),
        }
    }

    fn execute_in_turn_controlled(
        &self,
        run: &RunId,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
        control: Arc<harness_runtime::TurnInputControl>,
    ) -> BoxFuture<ToolExecResult> {
        let Some(server) = self.window_server.upgrade() else {
            return self.execute_owned_turn(run, call_id, name, input, cancel, Some(control));
        };
        let ordinary = (!crate::agy_mcp::window::tool(&name))
            .then(|| self.execute_owned_turn(run, call_id, name.clone(), input.clone(), cancel.clone(), Some(control)));
        server.api_tool(&self.session_id, run.as_str(), name, input, cancel, ordinary)
    }

    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        if name == "report_blocker" {
            let result = report_blocker(&input);
            return Box::pin(async move { result });
        }
        if name == "report_safety_block" {
            let result = report_safety_block(&input);
            return Box::pin(async move { result });
        }
        let evidence = self
            .api_child
            .as_ref()
            .filter(|child| child.claude.is_some() && name != "report")
            .map(|child| (Arc::clone(child), name.clone(), input.clone()));
        let execution = self.execute_checked(call_id, name, input, cancel);
        let Some((child, name, input)) = evidence else {
            return execution;
        };
        Box::pin(async move {
            let result = execution.await;
            child.tool_finding(&name, &input, &result);
            result
        })
    }
}

impl SessionToolRunner {
    fn hot_native_deployer(&self) -> Option<crate::agy_mcp::hot::Deployer> {
        if self.is_subagent || self.api_child.is_some() || self.readonly_tool_access.is_some() {
            return None;
        }
        self.subagent_registry.as_ref()?.upgrade()?.agy_mcp().hot_native_deployer()
    }

    fn execute_owned_turn(
        &self,
        run: &RunId,
        call_id: CallId,
        name: String,
        mut input: Value,
        cancel: CancellationToken,
        control: Option<Arc<harness_runtime::TurnInputControl>>,
    ) -> BoxFuture<ToolExecResult> {
        use crate::agy_mcp::jobs;
        if matches!(name.as_str(), "report_blocker" | "report_safety_block") {
            return self.execute(call_id, name, input, cancel);
        }
        if matches!(name.as_str(), "subagent" | "team") && !self.features.lock().expect("features").enable_subagents {
            let message = format!("Tool '{name}' is disabled for this session (enable_subagents=false)");
            return Box::pin(async move { jobs::failure(&message) });
        }
        if name == "deploy_hot" {
            let deploy = self.hot_native_deployer();
            let sid = self.session_id.clone();
            return Box::pin(async move {
                match deploy {
                    Some(deploy) => crate::agy_mcp::hot::enqueue_deploy(deploy, &sid, &input).await,
                    None => jobs::failure("deploy_hot is only available in a managed root session"),
                }
            });
        }
        if name == "team" {
            let allowed = if self.is_subagent {
                self.team_job.is_some()
            } else {
                crate::agy_mcp::team::ultra_enabled(&self.store, &self.session_id)
            };
            let result = if allowed {
                crate::agy_mcp::team::execute_for_actor(
                    &self.store,
                    &self.dispatcher,
                    &self.session_id,
                    run.as_str(),
                    input,
                )
            } else {
                jobs::failure("Team tools require an Ultra root or a child with a team card")
            };
            return Box::pin(async move { result });
        }
        if name == "subagent" {
            if self.is_subagent && !self.api_child.as_ref().is_some_and(|child| child.team_lead) {
                return Box::pin(async {
                    jobs::failure("Only an active Ultra lead can dispatch from a child session")
                });
            }
            let execution = self.execute(call_id, name, input, cancel);
            return Box::pin(SUBAGENT_ORIGIN.scope(run.clone(), execution));
        }
        if let Some(child) = self.api_child.clone() {
            let allowed = !matches!(name.as_str(), "subagent" | "effort")
                && (is_supported_gateway_tool(&name)
                    || name == "run_code"
                    || name == "report"
                    || (self.readonly_tool_access.is_none() && harness_tools::mcp::is_mcp_tool_name(&name)))
                && (self.readonly_tool_access.is_none()
                    || name == "run_code"
                    || name == "report"
                    || harness_types::features::readonly_tool_allowed(name.strip_prefix("h.").unwrap_or(&name), true));
            if !allowed {
                return Box::pin(async {
                    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("subagent tool not allowed") }
                });
            }
            let artifact = (name == "read" && child.claude.is_none()).then(|| self.receipt_job()).flatten();
            let original_call = call_id.clone();
            let future = self.execute(call_id, name.clone(), input.clone(), cancel);
            return Box::pin(async move {
                let _active = child.activity.start();
                let mut result = future.await;
                if let Some(job) = artifact.filter(|_| !result.is_error) {
                    if let Some(handle) = crate::agy_mcp::team::evidence_for_actor(
                        &job.store,
                        &job.child,
                        &job.job,
                        original_call.as_str(),
                    ) {
                        result.output.push('\n');
                        result.output.push_str(&handle);
                    }
                }
                if name != "report" {
                    child.tool_finding(&name, &input, &result);
                }
                result
            });
        }
        if name == "job" && self.bridge_job_registry().is_some() {
            // Same as the checked path, but a wait can see this turn's steer.
            let (store, sid, jobs_registry) = (self.store.clone(), self.session_id.clone(), self.jobs.clone());
            return Box::pin(async move {
                jobs::control_keyed_in_turn(
                    Some(&store),
                    &sid,
                    &jobs_registry,
                    &input,
                    cancel,
                    control.as_deref(),
                    Some(&call_id),
                )
                .await
            });
        }
        if !matches!(name.as_str(), "bash" | "run_code") || self.readonly_tool_access.is_some() {
            return self.execute(call_id, name, input, cancel);
        }
        let runner: Arc<dyn ToolRunner> = Arc::new(self.clone());
        let turn = jobs::TurnJobs::new(run.to_string(), &cancel)
            .with_input_control(control)
            .with_keeper_bash(self.keeper_bash_enabled.load(Ordering::Acquire));
        Box::pin(async move {
            match jobs::dispatch(
                runner.clone(),
                Some(&turn),
                &call_id,
                &name,
                &mut input,
                cancel.clone(),
                jobs::auto_background_after(),
            )
            .await
            {
                Some((result, _)) => result,
                None => runner.execute(call_id, name, input, cancel).await,
            }
        })
    }

    fn execute_checked(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        if matches!(name.as_str(), "run_code" | "bash" | "h.bash")
            && (input.get("foreground_wait_ms").is_some() || input.get("background").is_some_and(|v| v != false))
        {
            return Box::pin(async {
                crate::agy_mcp::jobs::failure("Background jobs are unavailable on this execution path")
            });
        }
        if name == "job" {
            if self.bridge_job_registry().is_none() {
                return Box::pin(async {
                    crate::agy_mcp::jobs::failure("Background jobs are unavailable on this execution path")
                });
            }
            let (store, sid, jobs) = (self.store.clone(), self.session_id.clone(), self.jobs.clone());
            return Box::pin(async move {
                crate::agy_mcp::jobs::control_keyed_in_turn(
                    Some(&store),
                    &sid,
                    &jobs,
                    &input,
                    cancel,
                    None,
                    Some(&call_id),
                )
                .await
            });
        }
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
        let workspace_root = self.workspace_root.clone();
        let features_lock = Arc::clone(&self.features);
        let policy_lock = Arc::clone(&self.policy_id);
        let dispatcher = self.dispatcher.clone();
        let tool_event_session = self.tool_event_session_id().to_owned();
        let permissions = Arc::clone(&self.permissions);
        let gateway = Arc::clone(&self.gateway);
        let run_code_runner = Arc::clone(&self.run_code_runner);
        let observations = self.observations.clone();
        let permission_session = self.api_parent_id.clone().unwrap_or_else(|| session_id.clone());
        let self_subagent = self.clone();
        let mcp_host = self.mcp_host.clone();
        let report_workspace = self.workspace_root.clone();
        let report_store = self.store.clone();

        Box::pin(async move {
            let running_job = crate::agy_mcp::jobs::RUNNING_JOB.try_with(Clone::clone).ok();
            let features = features_lock.lock().expect("features").clone();
            let policy = policy_lock.lock().expect("policy").clone();
            let is_mcp = harness_tools::mcp::is_mcp_tool_name(&name);
            let mcp_info = if is_mcp { mcp_host.as_ref().and_then(|h| h.tool_info(&name)) } else { None };
            let effect_class = if is_mcp {
                if mcp_info.as_ref().and_then(|t| t.read_only_hint) == Some(true)
                    && mcp_info.as_ref().map(|t| t.name.as_str()) != Some("host_real_input")
                {
                    "read"
                } else {
                    "exec"
                }
            } else if name == "subagent" && matches!(input["action"].as_str(), Some("list" | "wait")) {
                "read"
            } else {
                tool_effect_class(&name)
            };
            // 工具入参在本回合留档，供“预取已够用”的标识符命中判定。
            // Keep this turn's tool arguments for the coverage identifier check.
            let old_approval = permissions.take_hot_wait(&permission_session, &call_id, &name);
            if old_approval.is_none() {
                observations.record_tool_input(&input);
            }
            let rationale_opt = input.get("rationale").and_then(Value::as_str).map(str::to_owned);

            if self_subagent.is_subagent
                && name == "subagent"
                && !self_subagent.api_child.as_ref().is_some_and(|child| child.team_lead)
            {
                return ToolExecResult {
                    images: Vec::new(),
                    output: format!("subagent tool '{name}' suppressed"),
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                    hot_files: Vec::new(),
                };
            }
            // report 附图先校验并复制进 blob；失败时不出汇报行，错误交还模型重试。
            // Validate and copy report images first; on failure no report row is shown and the model gets the error.
            let report_images: Vec<Value> = if name == "report" {
                let (session, listed) = (tool_event_session.clone(), input.get("images").cloned());
                let published = off_worker(move || {
                    use harness_tools::report_images::{load_report_images, parse_report_image_paths};
                    let paths = parse_report_image_paths(listed.as_ref())?;
                    let images = load_report_images(&report_workspace, &report_store, &paths)?;
                    tool_images::publish_report_images(&report_store, &session, &images)
                });
                match published.await {
                    Ok(previews) => previews,
                    Err(error) => {
                        let msg =
                            format!("{error}\nThe report was not shown. Fix or drop images and call report again.");
                        return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(msg.as_str()) };
                    }
                }
            } else {
                Vec::new()
            };
            if name != "subagent" && old_approval.is_none() {
                let mut running_payload = json!({
                    "call_id": call_id.as_str(),
                    "state": "running",
                    "name": name,
                    "rationale": rationale_opt,
                    "effect_class": effect_class,
                    "started_at_ms": auth::now_ms(),
                    "command_summary": crate::agy_mcp::command_summary(&name, &input),
                });
                if name == "report" {
                    let text = input.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    running_payload["arguments"] = json!({ "text": text });
                }
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
                    "tool.state",
                    None,
                    running_payload,
                    None,
                    auth::now_ms(),
                );
            }

            if name == "report" {
                let text = input.get("text").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": "completed",
                        "name": name,
                        "effect_class": effect_class,
                        "arguments": { "text": text, "images": input.get("images").cloned().unwrap_or(Value::Null) },
                        "images": report_images,
                        "output": "ok",
                    }),
                    None,
                    auth::now_ms(),
                );
                return ToolExecResult {
                    images: Vec::new(),
                    output: "ok".to_owned(),
                    is_error: false,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                    hot_files: Vec::new(),
                };
            }

            if name == "subagent" {
                if features.soft_gate && input.get("action").is_none() {
                    self_subagent.behavior_gate_record_subagent_adoption();
                }
                return Box::pin(self_subagent.dispatch_subagent(
                    call_id,
                    input,
                    cancel,
                    SUBAGENT_ORIGIN.try_with(Clone::clone).ok(),
                ))
                .await;
            }

            if matches!(name.as_str(), "session_logs" | "h.session_logs") {
                let bg_hint = if features.soft_gate {
                    match self_subagent.behavior_gate_precheck(&features, &call_id, &name, &input, effect_class, true) {
                        Ok(hint) => hint,
                        Err(soft_reject) => return soft_reject,
                    }
                } else {
                    None
                };
                let (store, sid, query) = (self_subagent.store.clone(), session_id.clone(), input.clone());
                let logs = off_worker(move || run_code_host::session_logs_result(&store, &sid, &query)).await;
                let is_error = logs.is_err();
                let out_val = logs.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
                let out_str = serde_json::to_string_pretty(&out_val).unwrap_or_else(|_| "{}".to_owned());
                let display = tool_display::build_tool_display(&name, &out_val);
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
                    "tool.state",
                    None,
                    json!({
                        "call_id": call_id.as_str(),
                        "state": if is_error { "failed" } else { "completed" },
                        "name": name,
                        "effect_class": effect_class,
                        "output": out_str.chars().take(16000).collect::<String>(),
                        "output_truncated": out_str.chars().count() > 16000,
                        "display": display,
                    }),
                    None,
                    auth::now_ms(),
                );
                let model_output = if features.soft_gate {
                    self_subagent.behavior_gate_postprocess_classic(&features, 0, bg_hint.as_ref(), None, out_str)
                } else {
                    out_str
                };
                return ToolExecResult {
                    images: Vec::new(),
                    output: model_output,
                    is_error,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                    hot_files: Vec::new(),
                };
            }

            // 2. W12 常驻 Node run_code 执行器（独立 vm.createContext + h.* 回调网关与权限门禁）
            if name == "run_code" {
                let Some(code) = input.get("code").and_then(Value::as_str).map(str::to_owned) else {
                    let msg = "INVALID_ARGUMENT: run_code requires a 'code' string".to_owned();
                    let display = tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &tool_event_session,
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
                        hot_files: Vec::new(),
                    };
                };
                let run_code_macro_hint = if features.soft_gate {
                    match self_subagent.behavior_gate_precheck(&features, &call_id, &name, &input, effect_class, true) {
                        Ok(hint) => hint,
                        Err(soft_reject) => return soft_reject,
                    }
                } else {
                    None
                };
                let readonly_tool_access = self_subagent.readonly_tool_access;
                let squash_transaction =
                    readonly_tool_access.is_none() && input["squash_transaction"].as_bool().unwrap_or(false);
                let timeout_ms = input.get("timeout_ms").and_then(Value::as_u64);
                let output_cap = run_code_host::output_cap(&input);

                if let Some(job) = running_job.as_ref() {
                    if let Some(keeper) = self_subagent.jobs.keeper_for_run_code(&job.id) {
                        return self_subagent
                            .start_keeper_run_code(
                                keeper,
                                job,
                                call_id,
                                code,
                                timeout_ms,
                                cancel,
                                features,
                                policy,
                                output_cap,
                                squash_transaction,
                                run_code_macro_hint,
                            )
                            .await;
                    }
                }
                // Only the resident Node runner shares the session's active batch.
                // Both waits consume one budget; never take the write slot first.
                let owner = lane_owner(running_job.as_ref(), &call_id);
                let queue = running_job.as_ref().map(|job| job.queue.clone()).unwrap_or_default();
                let budget = timeout_ms
                    .filter(|ms| *ms > 0)
                    .map(Duration::from_millis)
                    .unwrap_or_else(|| RunCodeConfig::default().default_timeout);
                let acquire = async {
                    let script = self_subagent.script_lane.lock(&owner, Some(&queue)).await;
                    let slot = self_subagent.execution_slot.lock(&owner, Some(&queue)).await;
                    (script, slot)
                };
                let guards = tokio::select! { biased;
                    _ = cancel.cancelled() => return cancelled_queued_tool(&dispatcher, &tool_event_session, &call_id, &name),
                    guards = tokio::time::timeout(budget, acquire) => guards.ok(),
                    _ = queue.promotion_failed.cancelled() => None,
                };
                let Some((_script, slot)) = guards else {
                    let blocker = queue.blocker().unwrap_or_else(|| "unknown owner".to_owned());
                    let output =
                        format!("TIMEOUT: run_code waiting for script lane or execution slot; blocked by {blocker}");
                    if let Some(job) = &running_job {
                        *job.exec_status.lock().unwrap() = Some((harness_tools::ExecStatus::TimedOut, None));
                    }
                    append_observed_event(
                        &dispatcher,
                        &tool_event_session,
                        "tool.state",
                        None,
                        json!({"call_id":call_id,"name":name,"state":"failed","error":output}),
                        None,
                        auth::now_ms(),
                    );
                    return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(output) };
                };
                let mut slot = Some(slot);
                let _foreground = running_job.as_ref().map(|job| job.execution.hold_slot(slot.take().unwrap()));
                if let Some(job) = &running_job {
                    if let Some(keeper) = self_subagent.jobs.keeper_for_promotable_run_code(&job.id) {
                        // Keep the foreground slot until promotion or completion. This
                        // VM has its own batch and never needs the resident script lane.
                        drop(_script);
                        return self_subagent
                            .start_keeper_run_code(
                                keeper,
                                job,
                                call_id,
                                code,
                                timeout_ms,
                                cancel,
                                features,
                                policy,
                                output_cap,
                                squash_transaction,
                                run_code_macro_hint,
                            )
                            .await;
                    }
                }
                let tool_cancel = match &running_job {
                    Some(job) => CancelToken::new()
                        .with_job_output(job.progress.clone(), None)
                        .with_job_execution(job.execution.clone()),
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
                let permission_session_clone = permission_session.clone();
                let gateway_clone = Arc::clone(&gateway);
                let permissions_clone = Arc::clone(&permissions);
                let observations_clone = observations.clone();
                let bridge_origin = running_job.as_ref().map(|job| (job.id.clone(), job.origin.clone()));
                let managed_timeout_ms = bridge_origin.as_ref().and(timeout_ms);
                let terminal = running_job.as_ref().map(|job| job.exec_status.clone());
                let job_execution = running_job.as_ref().map(|job| job.execution.clone());
                let pinned_policy = job_execution.as_ref().map(|_| policy.clone());

                let worker_features = features.clone();
                let worker_browser = self_subagent.browser.clone();
                let worker_store = self_subagent.store.clone();
                let child_runner = self_subagent.child_wait_runner(features.enable_subagents);
                let chatgpt = self_subagent.chatgpt_accounts();
                let receipt_job = self_subagent.receipt_job();
                let mut worker = tokio::task::spawn_blocking(move || {
                    // Serialize the entire batch, not just the Node exchange. Never
                    // hold the gateway lock while waiting for the runner or a host callback.
                    let mut runner = run_code_runner.lock().expect("run_code_runner");
                    {
                        let mut gw = gateway_clone.lock().expect("gateway");
                        gw.set_features(worker_features);
                        let mut b_opts = BatchOptions::with_two_tier();
                        b_opts.squash_transaction = squash_transaction;
                        gw.begin_batch_with_origin(b_opts, bridge_origin)?;
                    }
                    let mut host = SessionRunCodeHost {
                        child_runner,
                        chatgpt,
                        readonly_tool_access,
                        managed_timeout_ms,
                        images: Vec::new(),
                        session_id: session_id_clone,
                        permission_session: permission_session_clone,
                        call_id: call_id_str.clone(),
                        policy: policy_lock,
                        job_execution,
                        pinned_policy,
                        permissions: permissions_clone,
                        gateway: Arc::clone(&gateway_clone),
                        browser: worker_browser,
                        store: worker_store,
                        tokio_handle,
                        async_cancel,
                        tracked_op_succeeded: false,
                        slump_outcomes: Vec::new(),
                        observations: observations_clone,
                        h_summary: run_code_host::HSummaryTracker::with_team_job(receipt_job),
                    };
                    let exec_res = runner.exec(&call_id_str, &code, timeout_ms, Some(worker_cancel), &mut host);
                    if let Some(terminal) = terminal {
                        let timed_out = match &exec_res {
                            Ok(outcome) => outcome.error.as_ref().is_some_and(|err| err.code == "TIMEOUT"),
                            Err(ToolsError::RunCode { code, .. }) => code == "TIMEOUT",
                            _ => false,
                        };
                        if timed_out {
                            *terminal.lock().unwrap() = Some((harness_tools::ExecStatus::TimedOut, None));
                        }
                    }
                    let batch_res = {
                        let mut gw = gateway_clone.lock().expect("gateway");
                        gw.commit_batch()
                    };
                    let mut report = match batch_res {
                        Ok(r) => r,
                        Err(e) => {
                            let mut gw = gateway_clone.lock().expect("gateway");
                            let _ = gw.rollback_batch();
                            return Err(e);
                        }
                    };
                    let root = gateway_clone.lock().expect("gateway").workspace_root().to_owned();
                    host.h_summary.add_shell_json_diagnostics(&root, &mut report);
                    let mut hot_files = host.h_summary.take_hot_files();
                    for change in &report.changes {
                        if !change.is_unchanged() {
                            run_code_host::upsert_hot_file_in_batch(
                                &mut hot_files,
                                &change.path,
                                &change.after_rev_short,
                            );
                        }
                    }
                    Ok((
                        exec_res,
                        report,
                        host.tracked_op_succeeded,
                        host.slump_outcomes,
                        host.images,
                        host.h_summary,
                        hot_files,
                    ))
                });

                let joined = tokio::select! {
                    res = &mut worker => res,
                    _ = cancel.cancelled() => {
                        tool_cancel.cancel();
                        worker.await
                    }
                };
                let joined_res = joined.unwrap_or_else(|e| Err(ToolsError::Io(std::io::Error::other(e.to_string()))));

                return self_subagent.finish_run_code_tool(
                    call_id,
                    output_cap,
                    squash_transaction,
                    features,
                    run_code_macro_hint,
                    joined_res,
                );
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
                let display = tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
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
                    hot_files: Vec::new(),
                };
            }

            if matches!(name.as_str(), "browser" | "h.browser") {
                return browser::execute(&self_subagent, &call_id, &name, input, cancel).await;
            }

            if matches!(name.as_str(), "patch_proof" | "h.patch_proof") && !features.proof_carrying_patch {
                let msg = "CAPABILITY_UNSUPPORTED: tool 'patch_proof' is disabled (HarnessFeatures::proof_carrying_patch = false)".to_owned();
                let display = tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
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
                    hot_files: Vec::new(),
                };
            }

            if matches!(name.as_str(), "verify_targets" | "h.verify_targets") && !features.targeted_verify {
                let msg = "CAPABILITY_UNSUPPORTED: tool 'verify_targets' is disabled (HarnessFeatures::targeted_verify = false)".to_owned();
                let display = tool_display::build_tool_error_display(&name, &msg);
                append_observed_event(
                    &dispatcher,
                    &tool_event_session,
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
                    hot_files: Vec::new(),
                };
            }

            // Refused here with the parser that execution uses, so nobody is asked about a call that cannot run.
            if canonical_permission_action(&name) == "bash" {
                if let Err(error) = harness_tools::BashCall::parse(&input) {
                    let msg = error.to_string();
                    return fail_call(&dispatcher, &tool_event_session, &call_id, &name, effect_class, msg);
                }
            }

            // 3. 写入/执行工具经权限门禁审批（除非 auto_approve 或已授 always 规则）
            // 3. Mutating/exec tools go through permission gate unless auto_approve or always-rule exists.
            let may_ask = is_mutating_tool(&name)
                && policy != "auto_approve"
                && !(policy == "auto_edits" && is_file_write_tool(&name));
            // Matching a rule for a directory resolves links on the disk.
            let unruled = old_approval.is_none() && may_ask && {
                let (permissions, session) = (permissions.clone(), permission_session.clone());
                let (tool, input, root) = (name.clone(), input.clone(), workspace_root.clone());
                off_worker(move || {
                    let resources = permissions::approval_resources(&tool, &input, Some(&root));
                    !permissions.always_allows(&session, &[&tool], &resources)
                })
                .await
            };
            if old_approval.is_some() || unruled {
                if old_approval.is_none() && policy == "deny_unapproved" {
                    let msg = format!("PERMISSION_DENIED: policy '{policy}' forbids unapproved '{name}'");
                    let display = tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &tool_event_session,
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
                        hot_files: Vec::new(),
                    };
                }

                let opened = match old_approval {
                    Some(approval) => Ok(approval),
                    None => {
                        let resources = permissions::approval_resources(&name, &input, Some(&workspace_root));
                        // The preview reads the file and compares it with the new text.
                        let (root, tool, args) = (workspace_root.clone(), name.clone(), input.clone());
                        let preview = off_worker(move || tool_permission_preview(&root, &tool, &args)).await;
                        permissions.open_request(&permission_session, call_id.as_str(), &name, resources, preview).await
                    }
                };
                let Ok((perm_id, rx, deadline)) = opened else {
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
                        hot_files: Vec::new(),
                    };
                };

                let decision = match permissions.await_decision(&perm_id, rx, deadline, &cancel, None).await {
                    Ok(decision) => decision,
                    Err(_) => {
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
                            hot_files: Vec::new(),
                        };
                    }
                };

                if decision == PermissionDecisionKind::Reject {
                    let msg = format!("PERMISSION_DENIED: '{name}' was not approved");
                    let display = tool_display::build_tool_error_display(&name, &msg);
                    append_observed_event(
                        &dispatcher,
                        &tool_event_session,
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
                        hot_files: Vec::new(),
                    };
                }
            }

            // 3.5 D4 BehaviorGate（严格位于权限/路径校验及参数/rationale 校验之后、真实执行之前）
            let classic_bg_hint = if features.soft_gate {
                let path_safe =
                    if matches!(canonical_permission_action(&name), "read" | "write" | "edit" | "grep" | "glob") {
                        input.get("path").and_then(Value::as_str).is_none_or(|p| {
                            harness_tools::files::resolve_workspace_path(&self_subagent.workspace_root, p).is_ok()
                        })
                    } else {
                        true
                    };
                match self_subagent.behavior_gate_precheck(&features, &call_id, &name, &input, effect_class, path_safe)
                {
                    Ok(hint) => hint,
                    Err(soft_reject) => return soft_reject,
                }
            } else {
                None
            };

            // 4. 调用真实 ToolGateway（含沙箱边界校验与批次双层静默预检）
            // 4. Execute through real ToolGateway (workspace sandbox + two-tier silent preflight).
            let exec_name = name.clone();
            let exec_input = input.clone();
            let tool_cancel = match &running_job {
                Some(job) => CancelToken::new()
                    .with_job_output(job.progress.clone(), Some(job.id.clone()))
                    .with_job_execution(job.execution.clone()),
                None => CancelToken::new(),
            };
            if cancel.is_cancelled() {
                tool_cancel.cancel();
            }
            let worker_cancel = tool_cancel.clone();
            let worker_features = features.clone();
            // Explicit background shells have their own cancellable queue. They
            // must never wait for one another with the foreground slot held.
            let detached = running_job.as_ref().is_some_and(|job| self_subagent.jobs.is_bridge_background(&job.id));
            let _shell = if detached {
                Some(tokio::select! { biased;
                    _ = cancel.cancelled() => return cancelled_queued_tool(&dispatcher, &tool_event_session, &call_id, &name),
                    guard = self_subagent.background_shell.clone().lock_owned() => guard,
                })
            } else {
                None
            };
            let mut slot = if detached {
                None
            } else if is_file_write_tool(&name) || matches!(name.as_str(), "bash" | "h.bash") {
                let owner = lane_owner(running_job.as_ref(), &call_id);
                tokio::select! { biased;
                    _ = cancel.cancelled() => return cancelled_queued_tool(&dispatcher, &tool_event_session, &call_id, &name),
                    slot = self_subagent.execution_slot.lock(&owner, None) => Some(slot),
                }
            } else {
                None
            };
            let _foreground = running_job.as_ref().and_then(|job| slot.take().map(|s| job.execution.hold_slot(s)));
            if cancel.is_cancelled() {
                tool_cancel.cancel();
            }
            let terminal = running_job.as_ref().map(|job| job.exec_status.clone());
            let receipt_job = self_subagent.receipt_job();
            let mut worker = tokio::task::spawn_blocking(move || {
                if matches!(exec_name.as_str(), "bash" | "h.bash") {
                    let (root, execute) = {
                        let mut gw = gateway.lock().expect("gateway");
                        gw.set_features(worker_features);
                        (gw.workspace_root().to_owned(), gw.prepare_bash_call(exec_input.clone(), Some(worker_cancel))?)
                    };
                    let mut result = team_receipts::bash(receipt_job.as_ref(), &root, &exec_input, execute)?;
                    if let Some(terminal) = terminal {
                        *terminal.lock().unwrap() = Some((result.status, result.exit_code));
                    }
                    gateway.lock().expect("gateway").finish_bash(&mut result);
                    return Ok((serde_json::to_value(result)?, (0usize, 0usize), None, Vec::new(), Vec::new()));
                }
                if matches!(exec_name.as_str(), "verify_targets" | "h.verify_targets") {
                    let root = {
                        let mut gw = gateway.lock().expect("gateway");
                        gw.set_features(worker_features);
                        gw.workspace_root().to_owned()
                    };
                    let (value, ()) = team_receipts::exact_verify(receipt_job.as_ref(), &root, &exec_input, || {
                        let res = ToolGateway::verify_targets_shared(&gateway, &exec_input, Some(worker_cancel))?;
                        Ok((serde_json::to_value(res)?, ()))
                    })?;
                    return Ok((value, (0, 0), None, Vec::new(), Vec::new()));
                }
                if matches!(
                    canonical_permission_action(&exec_name),
                    "grep" | "glob" | "daemon_start" | "daemon_stop" | "daemon_logs"
                ) {
                    let execute =
                        gateway.lock().expect("gateway").independent_call(&exec_name, exec_input, Some(worker_cancel));
                    return Ok((execute()?, (0, 0), None, Vec::new(), Vec::new()));
                }
                let is_write = is_file_write_tool(&exec_name);
                let mut gw = gateway.lock().expect("gateway");
                gw.set_features(worker_features);
                if is_write {
                    gw.standalone(|gw| {
                        gw.begin_batch(BatchOptions::with_two_tier())?;
                        match gw.call_tool(&exec_name, exec_input) {
                            Ok(val) => {
                                let report = gw.commit_batch()?;
                                if let Some(job) = &receipt_job {
                                    if report.changes.iter().any(|c| !c.is_unchanged()) {
                                        job.record_write()?;
                                    }
                                }
                                let mut hot_files = Vec::new();
                                for change in &report.changes {
                                    if !change.is_unchanged() {
                                        run_code_host::upsert_hot_file_in_batch(
                                            &mut hot_files,
                                            &change.path,
                                            &change.after_rev_short,
                                        );
                                    }
                                }
                                Ok((
                                    val,
                                    (report.changes.len(), report.changes.iter().filter(|c| !c.is_unchanged()).count()),
                                    report.preflight,
                                    Vec::new(),
                                    hot_files,
                                ))
                            }
                            Err(e) => {
                                let _ = gw.rollback_batch();
                                Err(e)
                            }
                        }
                    })
                } else {
                    let (val, images) = gw.call_tool_with_images(&exec_name, exec_input, Some(worker_cancel))?;
                    let mut hot_files = Vec::new();
                    if matches!(exec_name.as_str(), "read" | "h.read") {
                        if let Some((path, rev_short)) = run_code_host::extract_read_hot_file(&val) {
                            run_code_host::upsert_hot_file_in_batch(&mut hot_files, path, rev_short);
                        }
                    }
                    Ok((val, (0usize, 0usize), None, images, hot_files))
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
            let exec_res = joined.unwrap_or_else(|e| Err(ToolsError::Io(std::io::Error::other(e.to_string()))));

            match exec_res {
                Ok((val, (applied_changes, effective_changes), preflight, images, batch_hot_files)) => {
                    let hot_files = if self_subagent.is_subagent { Vec::new() } else { batch_hot_files };
                    observations.record_read_tool_call(&name, &input);
                    if matches!(name.as_str(), "read" | "h.read" | "write" | "h.write" | "edit" | "h.edit") {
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
                            "tier1_syntax_failed": pf.tier1_status == PreflightStatus::Failed,
                                "tier2_compile_status": t2,
                                "diagnostics_summary": pf.diagnostics.first().map(|d| d.message.clone()),
                                "duration_ms": pf.elapsed_ms,
                            }),
                            None,
                            auth::now_ms(),
                        );
                    }
                    let out_str = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
                    let display = tool_display::build_tool_display(&name, &val);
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
                        &tool_event_session,
                        "tool.state",
                        None,
                        completed_payload,
                        None,
                        auth::now_ms(),
                    );
                    let slump_signal = gateway_slump_signal(&name, Ok(&val));
                    // The raw value/string above feeds display and audit. New model text is
                    // stored in the tool message as sent, so replay never reprojects history.
                    if let Some(job) = &running_job {
                        *job.full_output.lock().unwrap() = Some(out_str.clone());
                    }
                    let projected_val = harness_tools::classic_read_preview(&name, &input, &val)
                        .map(std::borrow::Cow::Owned)
                        .unwrap_or_else(|| {
                            harness_tools::project_tool_result_with_context(
                                &name,
                                &val,
                                &features,
                                Some(&self_subagent.workspace_root),
                            )
                        });
                    let output = match projected_val {
                        std::borrow::Cow::Borrowed(_) => out_str,
                        std::borrow::Cow::Owned(projected) => serde_json::to_string(&projected).unwrap_or(out_str),
                    };
                    let output = if matches!(name.as_str(), "bash" | "h.bash") {
                        harness_tools::output_limit::bash_model_output(&output)
                    } else {
                        output
                    };
                    let output = if features.soft_gate {
                        self_subagent.behavior_gate_postprocess_classic(
                            &features,
                            effective_changes,
                            classic_bg_hint.as_ref(),
                            Some((name.as_str(), &input, &val)),
                            output,
                        )
                    } else {
                        output
                    };
                    ToolExecResult {
                        images,
                        output,
                        is_error: slump_signal.is_some(),
                        applied_file_changes: applied_changes,
                        squash_requested: false,
                        tracked_op_succeeded: is_mutating_tool(&name)
                            && slump_signal.is_none()
                            && (!matches!(name.as_str(), "bash" | "h.bash") || val["status"] == "succeeded"),
                        preflight_status: pf_status,
                        slump_signal,
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                        hot_files,
                    }
                }
                Err(err) => {
                    let code_prefix = err.rejection_code().map(|c| format!("{}: ", c.code_name())).unwrap_or_default();
                    let msg = if matches!(err, ToolsError::Store(_)) {
                        eprintln!("tool storage diagnostic: {err:?}");
                        // 文案按原因区分（磁盘不足不再让模型重试）/ The text names a full disk instead of asking for a retry.
                        err.to_string()
                    } else {
                        format!("{code_prefix}{err}")
                    };
                    let display = tool_display::build_tool_error_display(&name, &msg);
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
                        &tool_event_session,
                        "tool.state",
                        None,
                        failed_payload,
                        None,
                        auth::now_ms(),
                    );
                    if features.soft_gate
                        && !matches!(err, ToolsError::PermissionDenied(_) | ToolsError::PathEscape { .. })
                    {
                        self_subagent.behavior_gate_record_no_write();
                    }
                    ToolExecResult {
                        images: Vec::new(),
                        output: msg,
                        is_error: true,
                        applied_file_changes: 0,
                        squash_requested: false,
                        tracked_op_succeeded: false,
                        preflight_status: None,
                        slump_signal: err.rejection_code().and_then(harness_runtime::SlumpSignal::from_rejection_code),
                        slump_outcomes: Vec::new(),
                        harness_notes: Vec::new(),
                        hot_files: Vec::new(),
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
            runner.tool_event_session_id(),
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
            hot_files: Vec::new(),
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
    let read_only = !always_confirm && info.and_then(|t| t.read_only_hint) == Some(true);

    // 与内置工具同一口径：API 子代理的审批挂在父会话上，用户才看得到，“始终允许”也才生效 / Same as built-in tools: an API child's approval belongs to the parent session the user is watching.
    let permission_session = runner.api_parent_id.as_ref().unwrap_or(&runner.session_id);
    if !read_only {
        let need_prompt = always_confirm
            || (policy != "auto_approve" && !runner.permissions.has_always_rule(permission_session, qualified_name));
        if need_prompt {
            if policy == "deny_unapproved" {
                return fail(format!("PERMISSION_DENIED: policy '{policy}' forbids unapproved '{qualified_name}'"));
            }
            let resources = json!([server_name, remote_tool]);
            let opened = runner
                .permissions
                .open_request(permission_session, call_id.as_str(), qualified_name, resources, input.clone())
                .await;
            let Ok((perm_id, rx, deadline)) = opened else {
                return fail("PERMISSION_DENIED: failed to open permission request".to_owned());
            };
            let decision = match runner.permissions.await_decision(&perm_id, rx, deadline, &cancel, None).await {
                Ok(decision) => decision,
                Err(_) => return fail("CANCELLED: MCP tool call cancelled while awaiting permission".to_owned()),
            };
            if decision == PermissionDecisionKind::Reject {
                return fail(format!("PERMISSION_DENIED: '{qualified_name}' was not approved"));
            }
        }
    }

    let features = runner.features.lock().expect("features").clone();
    let mcp_bg_hint = if features.soft_gate {
        match runner.behavior_gate_precheck(&features, call_id, qualified_name, &input, effect_class, true) {
            Ok(hint) => hint,
            Err(soft_reject) => return soft_reject,
        }
    } else {
        None
    };

    let mcp_cancel = CancelToken::new();
    let mcp_cancel_trigger = mcp_cancel.clone();
    let call_fut = host.call_tool(server_name, remote_tool, input, Some(&runner.store), mcp_cancel);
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
                runner.tool_event_session_id(),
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
            let model_output = if features.soft_gate {
                runner.behavior_gate_postprocess_classic(&features, 0, mcp_bg_hint.as_ref(), None, out.output)
            } else {
                out.output
            };
            ToolExecResult {
                images: out.images,
                output: model_output,
                is_error: out.is_error,
                applied_file_changes: 0,
                squash_requested: false,
                tracked_op_succeeded: false,
                preflight_status: None,
                slump_signal: None,
                slump_outcomes: Vec::new(),
                harness_notes: Vec::new(),
                hot_files: Vec::new(),
            }
        }
        Err(err) => fail(err),
    }
}

fn report_safety_block(input: &Value) -> ToolExecResult {
    let invalid = |message: &str| ToolExecResult {
        is_error: true,
        ..ToolExecResult::ok_readonly(format!("INVALID_ARGUMENT: {message}"))
    };
    let Some(reason) = input["reason"].as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        return invalid("report_safety_block requires a non-empty reason");
    };
    if input.as_object().is_some_and(|fields| fields.keys().any(|key| key != "reason")) {
        return invalid("report_safety_block accepts only reason");
    }
    ToolExecResult::ok_readonly("ok").with_harness_note("report_safety_block", reason)
}

fn report_blocker(input: &Value) -> ToolExecResult {
    let invalid = |message: &str| ToolExecResult {
        is_error: true,
        ..ToolExecResult::ok_readonly(format!("INVALID_ARGUMENT: {message}"))
    };
    let Some(summary) = input["summary"].as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        return invalid("report_blocker requires a non-empty summary");
    };
    if input
        .get("kind")
        .is_some_and(|kind| !matches!(kind.as_str(), Some("missing_input" | "broken_tool" | "environment" | "other")))
    {
        return invalid("kind must be missing_input, broken_tool, environment, or other");
    }
    if input.as_object().is_some_and(|fields| fields.keys().any(|key| key != "summary" && key != "kind")) {
        return invalid("report_blocker accepts only summary and kind");
    }
    ToolExecResult::ok_readonly("ok").with_harness_note("report_blocker", summary)
}

#[cfg(test)]
#[test]
fn report_blocker_validates_summary_and_kind() {
    for input in [
        json!({}),
        json!({"summary": 42}),
        json!({"summary": "  "}),
        json!({"summary": "Blocked", "kind": "unexpected"}),
    ] {
        let result = report_blocker(&input);
        assert!(result.is_error && result.output.starts_with("INVALID_ARGUMENT:"));
        assert!(result.reported_blocker().is_none());
    }
    for input in [json!({"summary": "Blocked"}), json!({"summary": " Blocked ", "kind": "missing_input"})] {
        let result = report_blocker(&input);
        assert!(!result.is_error);
        assert_eq!(result.output, "ok");
        assert_eq!(result.reported_blocker(), Some("Blocked"));
    }
}

#[cfg(test)]
#[test]
fn report_safety_block_validates_reason() {
    for input in [json!({}), json!({"reason": 42}), json!({"reason": "  "}), json!({"reason": "x", "extra": 1})] {
        let result = report_safety_block(&input);
        assert!(result.is_error && result.output.starts_with("INVALID_ARGUMENT:"));
        assert!(result.reported_stop().is_none());
    }
    let result = report_safety_block(&json!({"reason": " Credential theft "}));
    assert!(!result.is_error);
    assert_eq!(result.output, "ok");
    let (source, text, reason) = result.reported_stop().unwrap();
    assert_eq!(
        (source, text.as_str(), reason.as_str()),
        ("report_safety_block", "Credential theft", "safety_block: Credential theft")
    );
    assert!(result.reported_blocker().is_none());
}

fn tool_error_code(err: &ToolsError) -> String {
    if let Some(code) = err.rejection_code() {
        return code.code_name().to_owned();
    }
    match err {
        ToolsError::NotFound { .. } => "NOT_FOUND",
        ToolsError::InvalidArgument(_) => "INVALID_ARGUMENT",
        ToolsError::PathEscape { .. } => "PATH_ESCAPE",
        ToolsError::Io(_) => "IO_ERROR",
        ToolsError::Json(_) => "JSON_ERROR",
        ToolsError::Store(harness_store::StoreError::StorageFull { .. }) => "STORAGE_FULL",
        ToolsError::Store(_) => "STORE_ERROR",
        _ => "TOOL_ERROR",
    }
    .to_owned()
}

fn edit_new_text_chars(input: &Value) -> usize {
    input
        .get("edits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter().filter_map(|e| e.get("new_text").and_then(Value::as_str)).map(|s| s.chars().count()).sum()
        })
        .unwrap_or(0)
}

pub(super) type RunCodeWorkerResult = std::result::Result<
    (
        std::result::Result<harness_tools::run_code::RunCodeExecOutcome, ToolsError>,
        BatchReport,
        bool,
        Vec<Option<harness_runtime::SlumpSignal>>,
        Vec<harness_types::ToolImage>,
        run_code_host::HSummaryTracker,
        Vec<harness_context::HotFileEntry>,
    ),
    ToolsError,
>;

impl SessionToolRunner {
    pub(super) fn finish_run_code_tool(
        &self,
        call_id: CallId,
        output_cap: usize,
        squash_transaction: bool,
        features: HarnessFeatures,
        run_code_macro_hint: Option<harness_runtime::SoftGateHint>,
        joined_res: RunCodeWorkerResult,
    ) -> ToolExecResult {
        let self_subagent = self;
        let session_id = self.session_id.clone();
        let tool_event_session = self.tool_event_session_id();
        let dispatcher = &self.dispatcher;
        let name = "run_code";
        let effect_class = "exec";
        match joined_res {
            Ok((exec_res, report, tracked_op_succeeded, slump_outcomes, images, mut h_summary, batch_hot_files)) => {
                h_summary.record_batch(&report);
                let applied_file_changes = report.changes.len() + h_summary.child_changes;
                let hot_files = if self_subagent.is_subagent { Vec::new() } else { batch_hot_files };
                let pf_status = report.preflight.as_ref().map(|pf| map_preflight_status(pf.status));
                if let Some(pf) = &report.preflight {
                    let t2 = match pf.tier2_status {
                        PreflightStatus::Passed => "passed",
                        PreflightStatus::Failed => "failed",
                        PreflightStatus::Skipped | PreflightStatus::NotRun => "skipped",
                    };
                    append_observed_event(
                        dispatcher,
                        &session_id,
                        "preflight.checked",
                        None,
                        json!({
                            "call_id": call_id.as_str(),
                            "workspace_id": self.workspace_id,
                            "tier1_syntax_passed": pf.tier1_status == PreflightStatus::Passed,
                        "tier1_syntax_failed": pf.tier1_status == PreflightStatus::Failed,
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
                        summary.attach_receipt(&mut out_obj);
                        out_obj.insert("value".to_owned(), outcome.value);
                        if !outcome.logs.is_empty() {
                            out_obj.insert("logs".to_owned(), json!(outcome.logs));
                        }
                        if !report.changes.is_empty() {
                            out_obj.insert("applied_changes".to_owned(), json!(report.changes));
                        }
                        if let Some(pf) = &report.preflight {
                            out_obj.insert("preflight".to_owned(), json!(pf));
                        }
                        if !report.diagnostics.is_empty() {
                            out_obj.insert("diagnostics".to_owned(), json!(report.diagnostics));
                        }
                        if let Some(rej) = report.rejection_code {
                            if rej == harness_types::RejectionCode::PreflightFailedNoSquash {
                                out_obj.insert("rejection_code".to_owned(), json!(rej.code_name()));
                            }
                        }
                        let out_val = Value::Object(out_obj);
                        let out_str = serde_json::to_string(&out_val).unwrap_or_else(|_| "{}".to_owned());
                        let display = tool_display::build_tool_display(name, &out_val);
                        let mut state_payload = json!({
                            "call_id": call_id.as_str(),
                            "state": "completed",
                            "name": name,
                            "effect_class": effect_class,
                            "output": out_str.chars().take(16000).collect::<String>(),
                            "output_truncated": out_str.chars().count() > 16000,
                            "display": display,
                            "h_summary": summary,
                        });
                        run_code_host::annotate_log_truncation(
                            &mut state_payload,
                            outcome.logs_truncated,
                            outcome.dropped_log_calls,
                            outcome.dropped_error_calls,
                        );
                        append_observed_event(
                            dispatcher,
                            tool_event_session,
                            "tool.state",
                            None,
                            state_payload,
                            None,
                            auth::now_ms(),
                        );
                        // The model sees compact applied_changes; events and UI keep full data.
                        let model_logs = run_code_host::model_view_run_code_logs(
                            &outcome.logs,
                            &features,
                            outcome.logs_truncated,
                            outcome.dropped_log_calls,
                            outcome.dropped_error_calls,
                        );
                        let need_model_view = !report.changes.is_empty()
                            || !report.diagnostics.is_empty()
                            || matches!(model_logs, std::borrow::Cow::Owned(_));
                        let out_str = if !need_model_view {
                            out_str
                        } else {
                            let mut model_val = out_val.clone();
                            if let Some(obj) = model_val.as_object_mut() {
                                run_code_host::dedup_preflight_diagnostics(obj);
                            }
                            if !report.changes.is_empty() {
                                model_val["applied_changes"] = run_code_host::model_view_applied_changes(
                                    &report.changes,
                                    features.compact_edit_ack,
                                );
                            }
                            if let std::borrow::Cow::Owned(logs) = model_logs {
                                model_val["logs"] = json!(logs);
                            }
                            serde_json::to_string(&model_val).unwrap_or(out_str)
                        };
                        let out_str =
                            run_code_host::cap_model_output(&self_subagent.store, &session_id, out_str, output_cap);
                        let model_output = if features.soft_gate {
                            self_subagent.behavior_gate_postprocess_run_code(
                                &features,
                                report.changes.iter().filter(|c| !c.is_unchanged()).count(),
                                Some(&summary),
                                run_code_macro_hint,
                                out_str,
                            )
                        } else {
                            out_str
                        };
                        ToolExecResult {
                            images: images.clone(),
                            output: model_output,
                            is_error: false,
                            applied_file_changes,
                            squash_requested: squash_transaction && report.squash_allowed,
                            tracked_op_succeeded,
                            preflight_status: pf_status,
                            slump_signal: None,
                            slump_outcomes: slump_outcomes.clone(),
                            harness_notes: Vec::new(),
                            hot_files,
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
                        let model_logs = run_code_host::model_view_run_code_logs(
                            &outcome.logs,
                            &features,
                            outcome.logs_truncated,
                            outcome.dropped_log_calls,
                            outcome.dropped_error_calls,
                        );
                        let out_str = format_run_code_failure_json(
                            &err,
                            &model_logs,
                            Some((&report, &summary)),
                            features.compact_edit_ack,
                        );
                        append_observed_event(
                            dispatcher,
                            tool_event_session,
                            "tool.state",
                            None,
                            {
                                let mut v = json!({
                                    "call_id": call_id.as_str(),
                                    "state": "failed",
                                    "name": name,
                                    "error": err_summary,
                                    "effect_class": effect_class,
                                    "h_summary": summary,
                                });
                                run_code_host::annotate_log_truncation(
                                    &mut v,
                                    outcome.logs_truncated,
                                    outcome.dropped_log_calls,
                                    outcome.dropped_error_calls,
                                );
                                v
                            },
                            None,
                            auth::now_ms(),
                        );
                        let out_str =
                            run_code_host::cap_model_output(&self_subagent.store, &session_id, out_str, output_cap);
                        let model_output = if features.soft_gate {
                            self_subagent.behavior_gate_postprocess_run_code(
                                &features,
                                report.changes.iter().filter(|c| !c.is_unchanged()).count(),
                                Some(&summary),
                                run_code_macro_hint,
                                out_str,
                            )
                        } else {
                            out_str
                        };
                        ToolExecResult {
                            images: images.clone(),
                            output: model_output,
                            is_error: true,
                            applied_file_changes,
                            squash_requested: false,
                            tracked_op_succeeded: false,
                            preflight_status: pf_status,
                            slump_signal: None,
                            slump_outcomes: slump_outcomes.clone(),
                            harness_notes: Vec::new(),
                            hot_files,
                        }
                    }
                    Err(err) => {
                        let summary = h_summary.finish(&[], None);
                        let err_info = encode_tools_error_info(&err);
                        let err_summary = format!("{}: {}", err_info.code, err_info.message);
                        let out_str = format_run_code_failure_json(
                            &err_info,
                            &[],
                            Some((&report, &summary)),
                            features.compact_edit_ack,
                        );
                        append_observed_event(
                            dispatcher,
                            tool_event_session,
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
                        let model_output = if features.soft_gate {
                            self_subagent.behavior_gate_postprocess_run_code(
                                &features,
                                report.changes.iter().filter(|c| !c.is_unchanged()).count(),
                                Some(&summary),
                                run_code_macro_hint,
                                out_str,
                            )
                        } else {
                            out_str
                        };
                        ToolExecResult {
                            images: images.clone(),
                            output: model_output,
                            is_error: true,
                            applied_file_changes,
                            squash_requested: false,
                            tracked_op_succeeded: false,
                            preflight_status: pf_status,
                            slump_signal: None,
                            slump_outcomes: slump_outcomes.clone(),
                            harness_notes: Vec::new(),
                            hot_files,
                        }
                    }
                }
            }
            Err(err) => {
                let err_info = encode_tools_error_info(&err);
                let err_summary = format!("{}: {}", err_info.code, err_info.message);
                let out_str = format_run_code_failure_json(&err_info, &[], None, features.compact_edit_ack);
                append_observed_event(
                    dispatcher,
                    tool_event_session,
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
                let model_output = if features.soft_gate {
                    self_subagent.behavior_gate_postprocess_run_code(&features, 0, None, run_code_macro_hint, out_str)
                } else {
                    out_str
                };
                ToolExecResult {
                    images: Vec::new(),
                    output: model_output,
                    is_error: true,
                    applied_file_changes: 0,
                    squash_requested: false,
                    tracked_op_succeeded: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(),
                    hot_files: Vec::new(),
                }
            }
        }
    }
}

fn build_tool_state_meta(name: &str, input: &Value, result: std::result::Result<&Value, &ToolsError>) -> Option<Value> {
    match name {
        "read" | "h.read" => match result {
            Ok(val) => {
                let path =
                    val.get("path").and_then(Value::as_str).or_else(|| input.get("path").and_then(Value::as_str))?;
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
                        ToolsError::Rejection(r) => r.detail.as_ref(),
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

impl SessionToolRunner {
    fn behavior_gate_now_ms(&self) -> u64 {
        if let Some(clock) = self.behavior_gate_clock.lock().expect("behavior_gate_clock").as_ref() {
            clock.now_ms().max(0) as u64
        } else {
            auth::now_ms().max(0) as u64
        }
    }

    fn ensure_behavior_gate(&self) -> Arc<Mutex<harness_runtime::BehaviorGate>> {
        let mut slot = self.behavior_gate.lock().expect("behavior_gate");
        if let Some(existing) = slot.as_ref() {
            return Arc::clone(existing);
        }
        let created = Arc::new(Mutex::new(harness_runtime::BehaviorGate::new()));
        *slot = Some(Arc::clone(&created));
        created
    }

    pub(super) fn behavior_gate_record_subagent_adoption(&self) {
        let gate_arc = self.ensure_behavior_gate();
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        gate.record_positive_adoption(&self.session_id, &harness_runtime::RuleId::SubagentDelegation);
    }

    fn behavior_gate_record_no_write(&self) {
        let gate_arc = self.ensure_behavior_gate();
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        gate.record_no_write_step(&self.session_id);
    }

    pub(super) fn behavior_gate_precheck(
        &self,
        features: &HarnessFeatures,
        call_id: &CallId,
        name: &str,
        input: &Value,
        effect_class: &str,
        permission_ok: bool,
    ) -> std::result::Result<Option<harness_runtime::SoftGateHint>, ToolExecResult> {
        if !features.soft_gate {
            return Ok(None);
        }
        let gate_arc = self.ensure_behavior_gate();
        let now_ms = self.behavior_gate_now_ms();
        let signature = build_action_signature(name, input);
        let repeat_key = if effect_class == "read"
            || matches!(canonical_permission_action(name), "daemon_list" | "daemon_status")
            || (name == "job" && matches!(input["action"].as_str(), Some("status" | "wait")))
        {
            None
        } else {
            build_repeat_key(name, input)
        };
        let context_tokens = self.behavior_gate_context_tokens.load(Ordering::Relaxed);
        let subagent_exposed = self.behavior_gate_subagent_exposed.load(Ordering::Relaxed);
        let forbids_delegation = self.behavior_gate_forbids_delegation.load(Ordering::Relaxed);

        let ctx = harness_runtime::PrecheckContext {
            permission_ok,
            params_and_rationale_ok: true,
            in_ptc_inner: false,
            user_forbids_delegation: forbids_delegation,
            user_readonly_intent: self.behavior_gate_readonly_intent.load(Ordering::Relaxed),
            now_ms,
        };
        if !permission_ok {
            return Ok(None);
        }

        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        if let Some(matching_rule) = gate.has_matching_pending_retry(&self.session_id, &signature, now_ms) {
            let _ = gate.evaluate_pre_exec(features, &self.session_id, matching_rule, signature, true, "", None, ctx);
            if let Some(k) = repeat_key {
                gate.record_executed_key(&self.session_id, k);
            }
            return Ok(None);
        }

        let mut hint: Option<harness_runtime::SoftGateHint> = None;

        // 1) NoStateChangeRepeat
        if let Some(ref key) = repeat_key {
            if gate.check_repeat_since_write(&self.session_id, key)
                && gate.claim_advisory(&self.session_id, &harness_runtime::RuleId::NoStateChangeRepeat, now_ms)
            {
                match gate.evaluate_pre_exec(
                    features,
                    &self.session_id,
                    harness_runtime::RuleId::NoStateChangeRepeat,
                    signature.clone(),
                    true,
                    "自上次文件写入以来重复调用了相同参数操作；建议先调整参数范围或改用更直接的工具路径。",
                    Some(canonical_permission_action(name).to_owned()),
                    ctx,
                ) {
                    harness_runtime::PreExecDecision::BehaviorSoftReject(rej) => {
                        return self.resolve_behavior_gate_hit(
                            features,
                            call_id,
                            name,
                            effect_class,
                            &mut gate,
                            rej,
                            repeat_key,
                            ctx,
                        );
                    }
                    harness_runtime::PreExecDecision::Allow { pending_hint, .. } if hint.is_none() => {
                        hint = pending_hint;
                    }
                    _ => {}
                }
            }
        }

        // 2) HighContextStall
        if !ctx.user_readonly_intent
            && hint.is_none()
            && gate.stalled(&self.session_id, context_tokens, &harness_runtime::RuleId::HighContextStall)
            && gate.claim_advisory(&self.session_id, &harness_runtime::RuleId::HighContextStall, now_ms)
        {
            // 不硬塞 h.edit：分析型任务会被诱导去改本不该改的文件
            let suggested = subagent_exposed.then(|| "subagent".to_owned());
            match gate.evaluate_pre_exec(
                features,
                &self.session_id,
                harness_runtime::RuleId::HighContextStall,
                signature.clone(),
                true,
                HIGH_CONTEXT_STALL_MESSAGE,
                suggested,
                ctx,
            ) {
                harness_runtime::PreExecDecision::BehaviorSoftReject(rej) => {
                    return self.resolve_behavior_gate_hit(
                        features,
                        call_id,
                        name,
                        effect_class,
                        &mut gate,
                        rej,
                        repeat_key,
                        ctx,
                    );
                }
                harness_runtime::PreExecDecision::Allow { pending_hint, .. } if hint.is_none() => {
                    hint = pending_hint;
                }
                _ => {}
            }
        }

        // 3) SubagentDelegation
        if subagent_exposed
            && !forbids_delegation
            && !is_mutating_tool(name)
            && name != "subagent"
            && hint.is_none()
            && gate.stalled(&self.session_id, context_tokens, &harness_runtime::RuleId::SubagentDelegation)
            && gate.claim_advisory(&self.session_id, &harness_runtime::RuleId::SubagentDelegation, now_ms)
        {
            match gate.evaluate_pre_exec(
                features,
                &self.session_id,
                harness_runtime::RuleId::SubagentDelegation,
                signature.clone(),
                true,
                "高上下文多步只读侦察可委派只读 subagent 隔离上下文。",
                Some("subagent".to_owned()),
                ctx,
            ) {
                harness_runtime::PreExecDecision::BehaviorSoftReject(rej) => {
                    return self.resolve_behavior_gate_hit(
                        features,
                        call_id,
                        name,
                        effect_class,
                        &mut gate,
                        rej,
                        repeat_key,
                        ctx,
                    );
                }
                harness_runtime::PreExecDecision::Allow { pending_hint, .. } if hint.is_none() => {
                    hint = pending_hint;
                }
                _ => {}
            }
        }

        // 4) Classic tool MicroHintOnly (non-run_code)
        if name != "run_code" && hint.is_none() {
            let micro = classic_micro_hint_spec(name, input);
            if let Some((msg, api)) = micro {
                if let harness_runtime::PreExecDecision::Allow { pending_hint, .. } = gate.evaluate_pre_exec(
                    features,
                    &self.session_id,
                    harness_runtime::RuleId::MicroHintOnly,
                    signature,
                    true,
                    msg,
                    Some(api.to_owned()),
                    ctx,
                ) {
                    hint = pending_hint;
                }
            }
        }

        if let Some(k) = repeat_key {
            gate.record_executed_key(&self.session_id, k);
        }
        Ok(hint)
    }

    fn resolve_behavior_gate_hit(
        &self,
        features: &HarnessFeatures,
        call_id: &CallId,
        name: &str,
        effect_class: &str,
        gate: &mut harness_runtime::BehaviorGate,
        reject: harness_runtime::BehaviorSoftReject,
        repeat_key: Option<String>,
        ctx: harness_runtime::PrecheckContext,
    ) -> std::result::Result<Option<harness_runtime::SoftGateHint>, ToolExecResult> {
        if name != "run_code" {
            emit_behavior_soft_reject_state(&self.dispatcher, &self.session_id, call_id, name, effect_class, &reject);
            return Err(ToolExecResult::behavior_soft_reject(&reject));
        }
        // Consume the matching grant here: preserve the rule's grace period without
        // forcing the model to spend a request replaying a call we already validated.
        let _ = gate.evaluate_pre_exec(
            features,
            &self.session_id,
            reject.rule_id.clone(),
            reject.signature,
            true,
            "",
            None,
            ctx,
        );
        if let Some(key) = repeat_key {
            gate.record_executed_key(&self.session_id, key);
        }
        Ok(Some(harness_runtime::SoftGateHint {
            suggested_api: match reject.rule_id {
                harness_runtime::RuleId::SubagentDelegation => Some("subagent".into()),
                harness_runtime::RuleId::HighContextStall
                    if self.behavior_gate_subagent_exposed.load(Ordering::Relaxed) =>
                {
                    Some("subagent".into())
                }
                harness_runtime::RuleId::NoStateChangeRepeat => Some(canonical_permission_action(name).to_owned()),
                _ => None,
            },
            rule_id: reject.rule_id,
            phase: harness_runtime::GatePhase::Grace,
            message: reject.message,
        }))
    }

    fn behavior_gate_postprocess_run_code(
        &self,
        features: &HarnessFeatures,
        applied_changes: usize,
        h_summary: Option<&run_code_host::HSummary>,
        macro_hint: Option<harness_runtime::SoftGateHint>,
        output: String,
    ) -> String {
        if !features.soft_gate {
            return output;
        }
        let gate_arc = self.ensure_behavior_gate();
        let now_ms = self.behavior_gate_now_ms();
        let forbids_delegation = self.behavior_gate_forbids_delegation.load(Ordering::Relaxed);
        let ctx = harness_runtime::PrecheckContext {
            permission_ok: true,
            params_and_rationale_ok: true,
            in_ptc_inner: false,
            user_forbids_delegation: forbids_delegation,
            user_readonly_intent: self.behavior_gate_readonly_intent.load(Ordering::Relaxed),
            now_ms,
        };
        let mut gate = gate_arc.lock().expect("behavior_gate lock");
        if applied_changes > 0 {
            gate.record_effective_write(&self.session_id);
        } else {
            if let Some(summary) = h_summary {
                for fingerprint in &summary.read_fingerprints {
                    gate.record_read_progress(&self.session_id, fingerprint);
                }
            }
            gate.record_no_write_step(&self.session_id);
        }
        let micro_hint = if let Some(summary) = h_summary {
            let spec = run_code_micro_hint_spec(summary);
            match spec {
                Some((msg, api)) => gate.evaluate_post_result(
                    features,
                    &self.session_id,
                    harness_runtime::RuleId::MicroHintOnly,
                    harness_runtime::ActionSignature::new("run_code", "micro"),
                    true,
                    msg,
                    Some(api.to_owned()),
                    ctx,
                ),
                None => gate.evaluate_post_result(
                    features,
                    &self.session_id,
                    harness_runtime::RuleId::MicroHintOnly,
                    harness_runtime::ActionSignature::new("run_code", "micro"),
                    false,
                    "",
                    None,
                    ctx,
                ),
            }
        } else {
            None
        };
        let final_hint = macro_hint.as_ref().or(micro_hint.as_ref());
        harness_runtime::apply_hint_to_output(features, &output, final_hint, false)
    }

    pub(super) fn behavior_gate_postprocess_classic(
        &self,
        features: &HarnessFeatures,
        applied_changes: usize,
        pending_hint: Option<&harness_runtime::SoftGateHint>,
        read_check: Option<(&str, &Value, &Value)>,
        output: String,
    ) -> String {
        if !features.soft_gate {
            return output;
        }
        let gate_arc = self.ensure_behavior_gate();
        let now_ms = self.behavior_gate_now_ms();
        let forbids_delegation = self.behavior_gate_forbids_delegation.load(Ordering::Relaxed);
        let ctx = harness_runtime::PrecheckContext {
            permission_ok: true,
            params_and_rationale_ok: true,
            in_ptc_inner: false,
            user_forbids_delegation: forbids_delegation,
            user_readonly_intent: self.behavior_gate_readonly_intent.load(Ordering::Relaxed),
            now_ms,
        };
        let post_hint = {
            let mut gate = gate_arc.lock().expect("behavior_gate lock");
            if applied_changes > 0 {
                gate.record_effective_write(&self.session_id);
            } else {
                if let Some((name, args, result)) = read_check {
                    let action = canonical_permission_action(name);
                    let observed = run_code_host::read_fingerprint(action, result).or_else(|| {
                        (action == "bash" && result["status"] == "succeeded")
                            .then(|| run_code_host::command_fingerprint(args))
                    });
                    if let Some(key) = observed {
                        gate.record_read_progress(&self.session_id, &key);
                    }
                }
                gate.record_no_write_step(&self.session_id);
            }
            if pending_hint.is_none() {
                if let Some((name, input, result_val)) = read_check {
                    classic_read_micro_hint_spec(name, input, result_val).and_then(|(msg, api)| {
                        gate.evaluate_post_result(
                            features,
                            &self.session_id,
                            harness_runtime::RuleId::MicroHintOnly,
                            harness_runtime::ActionSignature::new("read", "micro"),
                            true,
                            msg,
                            Some(api.to_owned()),
                            ctx,
                        )
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        let effective_hint = pending_hint.or(post_hint.as_ref());
        harness_runtime::apply_hint_to_output(features, &output, effective_hint, false)
    }
}

fn emit_behavior_soft_reject_state(
    dispatcher: &Dispatcher,
    session_id: &str,
    call_id: &CallId,
    name: &str,
    effect_class: &str,
    reject: &harness_runtime::BehaviorSoftReject,
) {
    append_observed_event(
        dispatcher,
        session_id,
        "tool.state",
        None,
        json!({
            "call_id": call_id.as_str(),
            "state": "behavior_soft_reject",
            "name": name,
            "effect_class": effect_class,
            "code": reject.code,
            "rule_id": reject.rule_id,
            "message": reject.message,
        }),
        None,
        auth::now_ms(),
    );
}

/// 用户明确要求本会话只读（只分析/只审查/不改文件）。只认明确说法，避免“不要改动已有测试”这类局部限制误判。
fn text_is_readonly_intent(user_input: &str) -> bool {
    let lower = user_input.to_ascii_lowercase();
    [
        "只读",
        "不改文件",
        "不要改文件",
        "不要修改文件",
        "不修改文件",
        "不要修改任何",
        "不改任何",
        "仅分析",
        "只分析",
        "只做分析",
        "仅审查",
        "只审查",
        "只做审查",
    ]
    .iter()
    .any(|k| user_input.contains(k))
        || [
            "read-only",
            "readonly",
            "analysis only",
            "review only",
            "do not modify any",
            "don't modify any",
            "no file changes",
            "do not edit any",
            "don't edit any",
        ]
        .iter()
        .any(|k| lower.contains(k))
}

fn text_forbids_delegation(user_input: &str) -> bool {
    let lower = user_input.to_ascii_lowercase();
    user_input.contains("不要委派")
        || user_input.contains("别委派")
        || user_input.contains("不要使用子代理")
        || user_input.contains("不用子代理")
        || user_input.contains("亲自执行")
        || lower.contains("do not delegate")
        || lower.contains("don't delegate")
        || lower.contains("no subagent")
        || lower.contains("without delegating")
}

fn build_action_signature(name: &str, input: &Value) -> harness_runtime::ActionSignature {
    let canonical = canonical_permission_action(name);
    match canonical {
        "run_code" => harness_runtime::ActionSignature::new("run_code", "main"),
        "read" => {
            harness_runtime::ActionSignature::new("read_file", input.get("path").and_then(Value::as_str).unwrap_or(""))
        }
        "grep" => harness_runtime::ActionSignature::new(
            "grep_search",
            input.get("path").or_else(|| input.get("pattern")).and_then(Value::as_str).unwrap_or(""),
        ),
        "glob" => harness_runtime::ActionSignature::new(
            "glob_search",
            input.get("pattern").and_then(Value::as_str).unwrap_or(""),
        ),
        "bash" => harness_runtime::ActionSignature::new(
            "bash_exec",
            input
                .get("cmd")
                .or_else(|| input.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or(""),
        ),
        "edit" | "write" => {
            harness_runtime::ActionSignature::new("file_write", input.get("path").and_then(Value::as_str).unwrap_or(""))
        }
        other => harness_runtime::ActionSignature::new(other, ""),
    }
}

fn build_repeat_key(name: &str, input: &Value) -> Option<String> {
    let canonical = canonical_permission_action(name);
    if canonical == "run_code" {
        let code = input.get("code").and_then(Value::as_str)?.trim();
        if code.is_empty() {
            return None;
        }
        return Some(format!("run_code:{}", blake3::hash(code.as_bytes()).to_hex()));
    }
    let mut normalized = input.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("rationale");
        obj.remove("timeout_ms");
        obj.remove("background");
        obj.remove("foreground_wait_ms");
    }
    Some(format!("{canonical}:{normalized}"))
}

/// 整文件读取触发 MicroHintOnly 的最小行数/字节数阈值。
/// 小文件（≤200 行且 ≤8000 字节）整读本身最省往返，不应误报提示分段读取。
pub(super) const WHOLE_FILE_READ_HINT_MIN_LINES: u64 = 200;
pub(super) const WHOLE_FILE_READ_HINT_MIN_BYTES: u64 = 8000;

fn is_whole_file_read_input(input: &Value) -> bool {
    let has_range = input.get("start").is_some_and(|v| !v.is_null())
        || input.get("end").is_some_and(|v| !v.is_null())
        || input.get("outline_only").and_then(Value::as_bool).unwrap_or(false);
    !has_range
}

fn classic_read_micro_hint_spec(name: &str, input: &Value, result: &Value) -> Option<(&'static str, &'static str)> {
    if canonical_permission_action(name) != "read" || !is_whole_file_read_input(input) {
        return None;
    }
    let total_lines = result.get("total_lines").and_then(Value::as_u64).unwrap_or(0);
    let bytes = result.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    (total_lines > WHOLE_FILE_READ_HINT_MIN_LINES || bytes > WHOLE_FILE_READ_HINT_MIN_BYTES).then_some((
        "整文件读取消耗较多上下文；已知目标区间时可传 start/end 分段或 outline_only: true。",
        "read({ path, start, end })",
    ))
}

fn classic_micro_hint_spec(name: &str, input: &Value) -> Option<(&'static str, &'static str)> {
    match canonical_permission_action(name) {
        "grep" => {
            let has_ctx = input.get("context_lines").and_then(Value::as_u64).is_some_and(|n| n > 0)
                || input.get("before").and_then(Value::as_u64).is_some_and(|n| n > 0)
                || input.get("after").and_then(Value::as_u64).is_some_and(|n| n > 0);
            (!has_ctx).then_some((
                "grep 未传 context_lines；传 context_lines: 3 可直接获得命中上下文与 rev_short。",
                "grep({ pattern, path, context_lines: 3 })",
            ))
        }
        _ => None,
    }
}

fn run_code_micro_hint_spec(summary: &run_code_host::HSummary) -> Option<(&'static str, &'static str)> {
    if summary.grep.calls > 0
        && summary.grep.context_lines_calls == 0
        && summary.grep.before_calls == 0
        && summary.grep.after_calls == 0
    {
        return Some((
            "h.grep 未带 context_lines；传 context_lines: 3 可直接获得命中上下文与 rev_short，省去额外 h.read 往返。",
            "h.grep(pattern, { path, context_lines: 3 })",
        ));
    }
    if summary.read.large_whole_file_calls > 0 {
        return Some((
            "h.read 读取了整文件；如已知目标区域，可用 start/end 分段或 outline_only: true 减少上下文开销。",
            "h.read(path, { start, end })",
        ));
    }
    if summary.read.overlap_calls > 0 {
        return Some((
            "本次 run_code 内存在重叠区间重复 h.read；可复用已有行号切片并合并读取范围。",
            "h.read(path, { start, end })",
        ));
    }
    if summary.total_calls == 1 && summary.error_count == 0 {
        let is_single_simple_probe = summary.by_tool.len() == 1
            && summary.by_tool.keys().next().is_some_and(|k| matches!(k.as_str(), "read" | "grep" | "glob"));
        if is_single_simple_probe {
            return Some((
                "本次 run_code 仅执行了 1 次 h.* 调用；可在同一段脚本内组合搜索、读取与校验以减少往返轮次。",
                "await h.grep(...); await h.read(...);",
            ));
        }
    }
    None
}

#[cfg(test)]
mod readonly_intent_tests {
    use super::text_is_readonly_intent;
    #[test]
    fn detects_explicit_readonly_requests_only() {
        assert!(text_is_readonly_intent("只读分析这个仓库，不要提交"));
        assert!(text_is_readonly_intent("Please do a Read-Only review"));
        assert!(text_is_readonly_intent("离线分析任务（只读，不跑任何实验）"));
        assert!(!text_is_readonly_intent("补 pytest 测试，不要改动已有的测试文件"));
        assert!(!text_is_readonly_intent("修复这个 bug 并跑测试"));
    }
}

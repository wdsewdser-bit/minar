//! Session tool dispatch, policy checks, and tool observations.

use super::*;

mod approval;
mod call;
mod gateway_call;
mod kept_call;
mod mcp;
mod names;
mod report;
mod run_code;
mod soft_gate;

pub(super) use call::{card_output, failed, CallResult, ToolCall};
pub(super) use gateway_call::gateway_slump_signal;
pub(super) use kept_call::{kept_script_lifetime, KeptCalls, KEPT_WAIT};
pub(super) use names::{
    canonical_permission_action, is_file_write_tool, is_mutating_tool, is_supported_gateway_tool, switched_off,
};
pub(super) use run_code::{default_timeout, timed_out, RunCodeWorkerResult, Script, ScriptRun};
pub(crate) use soft_gate::HIGH_CONTEXT_STALL_MESSAGE;
pub(super) use soft_gate::{WHOLE_FILE_READ_HINT_MIN_BYTES, WHOLE_FILE_READ_HINT_MIN_LINES};

// Immutable origin carried by this invocation, not inferred from the run projection.
tokio::task_local! { static SUBAGENT_ORIGIN: RunId; }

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
    owner: crate::bridge_mcp::jobs::LaneOwner,
}

impl ToolLane {
    pub(super) async fn lock(
        &self,
        owner: &str,
        queue: Option<&crate::bridge_mcp::jobs::QueueWait>,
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
            kept_calls: Default::default(),
            gateway: Arc::new(Mutex::new(gateway)),
            run_code_runner: Arc::new(Mutex::new(RunCodeRunner::new(RunCodeConfig::default()))),
            readonly_tool_access: None,
            is_subagent: false,
            api_parent_id: None,
            team_job: None,
            api_child: None,
            child_event_session_id: None,
            parent_registry: None,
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

    /// Unlike images, a child may search the web on them.
    pub(super) fn web_accounts(&self) -> Option<Arc<harness_providers::chatgpt::session::ChatGptSession>> {
        let registry = self.subagent_registry.as_ref().or(self.parent_registry.as_ref())?;
        Some(registry.upgrade()?.chatgpt.clone())
    }

    pub(super) fn tool_event_session_id(&self) -> &str {
        self.child_event_session_id.as_deref().unwrap_or(&self.session_id)
    }

    /// The session whose rules and approvals cover this one: the parent, for a child that runs over an API.
    pub(super) fn permission_session(&self) -> &str {
        self.api_parent_id.as_deref().unwrap_or(&self.session_id)
    }
}

impl ToolRunner for SessionToolRunner {
    fn hot_wait_ref(&self, call: &CallId) -> Option<Value> {
        self.hot_child_wait_ref(call)
            .or_else(|| self.hold_kept_call(call))
            .or_else(|| self.jobs.hot_keeper_wait(call).map(|wait| json!({"kind":"keeper_job","wait":wait})))
            .or_else(|| (!self.is_subagent).then(|| self.permissions.hot_wait_ref(&self.session_id, call)).flatten())
    }
    fn restore_hot_wait(&self, call: &CallId, wait: &Value) -> std::result::Result<(), String> {
        match wait["kind"].as_str() {
            Some("child") => self.restore_hot_child_wait(call, wait),
            Some(KEPT_WAIT) => {
                self.expect_kept_call(call);
                Ok(())
            }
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
            self.behavior_gate_forbids_delegation
                .store(soft_gate::text_forbids_delegation(&user_input), Ordering::Relaxed);
            self.behavior_gate_readonly_intent
                .store(soft_gate::text_is_readonly_intent(&user_input), Ordering::Relaxed);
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

    fn cancel_jobs(&self) {
        self.jobs.cancel_all();
    }

    fn hot_deploy_tool_schema(&self) -> Option<Value> {
        self.hot_native_deployer().map(|_| harness_types::features::deploy_hot_tool_schema())
    }
    fn mcp_tools_schema(&self) -> Vec<Value> {
        self.mcp_host.as_ref().map(|h| h.tools_schema_values()).unwrap_or_default()
    }
    fn mcp_model_tools_schema(&self) -> Vec<Value> {
        if self.readonly_tool_access.is_some() {
            return Vec::new();
        }
        self.mcp_host.as_ref().map(|h| h.model_tools_schema_values()).unwrap_or_default()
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
        let (name, input) = match self.resolve_mcp_model_call(name, input) {
            Ok(call) => call,
            Err(error) => return Box::pin(async move { failed(error) }),
        };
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
        let (name, input) = match self.resolve_mcp_model_call(name, input) {
            Ok(call) => call,
            Err(error) => return Box::pin(async move { failed(error) }),
        };
        let Some(server) = self.window_server.upgrade() else {
            return self.execute_owned_turn(run, call_id, name, input, cancel, Some(control));
        };
        let ordinary = (!crate::bridge_mcp::window::tool(&name))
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
        let (name, input) = match self.resolve_mcp_model_call(name, input) {
            Ok(call) => call,
            Err(error) => return Box::pin(async move { failed(error) }),
        };
        if name == harness_tools::mcp::lazy::DISCOVER {
            if self.readonly_tool_access.is_some() {
                return Box::pin(async {
                    failed("PERMISSION_DENIED: MCP tools are not exposed to this read-only session")
                });
            }
            if cancel.is_cancelled() {
                return Box::pin(async { failed("CANCELLED: MCP discovery cancelled") });
            }
            let result = match harness_tools::mcp::lazy::discover(&self.mcp_tools_schema(), input) {
                Ok(result) => ToolExecResult::ok_readonly(result.to_string()),
                Err(error) => failed(error),
            };
            self.tool_card(
                &call_id,
                &name,
                "read",
                if result.is_error { "failed" } else { "completed" },
                json!({"output": card_output(&result.output).0}),
            );
            return Box::pin(async move { result });
        }
        if name == "report_blocker" {
            let result = report::report_blocker(&input);
            return Box::pin(async move { result });
        }
        if name == "report_safety_block" {
            let result = report::report_safety_block(&input);
            return Box::pin(async move { result });
        }
        if name == "ask_parent" {
            return Box::pin(self.clone().ask_parent(call_id, input));
        }
        let evidence = self
            .api_child
            .as_ref()
            .filter(|child| child.calls_tools_itself && name != "report")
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
    fn hot_native_deployer(&self) -> Option<crate::bridge_mcp::hot::Deployer> {
        if self.is_subagent || self.api_child.is_some() || self.readonly_tool_access.is_some() {
            return None;
        }
        self.subagent_registry.as_ref()?.upgrade()?.bridge_mcp().hot_native_deployer()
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
        use crate::bridge_mcp::jobs;
        if matches!(name.as_str(), "report_blocker" | "report_safety_block" | "ask_parent") {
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
                    Some(deploy) => crate::bridge_mcp::hot::enqueue_deploy(deploy, &sid, &input).await,
                    None => jobs::failure("deploy_hot is only available in a managed root session"),
                }
            });
        }
        if name == "team" {
            let allowed = if self.is_subagent {
                self.team_job.is_some()
            } else {
                crate::bridge_mcp::team::ultra_enabled(&self.store, &self.session_id)
            };
            let result = if allowed {
                crate::bridge_mcp::team::execute_for_actor(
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
                    || (self.readonly_tool_access.is_none()
                        && (harness_tools::mcp::is_mcp_tool_name(&name)
                            || name == harness_tools::mcp::lazy::DISCOVER)))
                && (self.readonly_tool_access.is_none()
                    || name == "run_code"
                    || name == "report"
                    || harness_types::features::readonly_tool_allowed(canonical_permission_action(&name), true));
            if !allowed {
                return Box::pin(async {
                    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("subagent tool not allowed") }
                });
            }
            let artifact = (name == "read" && !child.calls_tools_itself).then(|| self.receipt_job()).flatten();
            let original_call = call_id.clone();
            let kept = self.keeps_calls_of(&name);
            let future = if kept {
                self.run_kept(run, call_id, name.clone(), input.clone(), cancel)
            } else {
                self.execute(call_id, name.clone(), input.clone(), cancel)
            };
            return Box::pin(async move {
                let _active = child.activity.start();
                let mut result = future.await;
                if let Some(job) = artifact.filter(|_| !result.is_error) {
                    if let Some(handle) = crate::bridge_mcp::team::evidence_for_actor(
                        &job.store,
                        &job.child,
                        &job.job,
                        original_call.as_str(),
                    ) {
                        result.output.push('\n');
                        result.output.push_str(&handle);
                    }
                }
                // `execute` notes the finding of a child whose program calls the tools itself.
                if name != "report" && (kept || !child.calls_tools_itself) {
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
                crate::bridge_mcp::jobs::failure("Background jobs are unavailable on this execution path")
            });
        }
        if name == "job" {
            if self.bridge_job_registry().is_none() {
                return Box::pin(async {
                    crate::bridge_mcp::jobs::failure("Background jobs are unavailable on this execution path")
                });
            }
            let (store, sid, jobs) = (self.store.clone(), self.session_id.clone(), self.jobs.clone());
            return Box::pin(async move {
                crate::bridge_mcp::jobs::control_keyed_in_turn(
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
        let runner = self.clone();
        Box::pin(async move {
            let call = Arc::new(ToolCall::start(runner, call_id, name, input, cancel));
            call.run().await.unwrap_or_else(|early| early)
        })
    }
}

impl ToolCall {
    /// Runs the call. The card says that it runs before anything happens; the gates come in a fixed order: is the tool
    /// available, may it run, does the soft gate object.
    async fn run(self: &Arc<Self>) -> CallResult {
        let (runner, name) = (&self.runner, self.name.as_str());
        // The card and the arguments of a call that a hot switch moved here are recorded already.
        let moved = runner.permissions.take_hot_wait(runner.permission_session(), &self.id);
        if moved.is_none() {
            // Kept for this turn, to see later whether the prefetched files covered what the model asked for.
            runner.observations.record_tool_input(&self.input);
        }
        match name {
            "subagent" => return self.subagent().await,
            "report" => return self.report().await,
            _ if moved.is_none() => self.card("running", self.started()),
            _ => (),
        }
        if name == "run_code" {
            return self.run_code().await;
        }
        if harness_tools::mcp::is_mcp_tool_name(name) {
            return self.run_mcp(moved).await;
        }
        if !is_supported_gateway_tool(name) {
            return Err(self.fail(format!("CAPABILITY_UNSUPPORTED: tool '{name}' is not available")));
        }
        let tool = canonical_permission_action(name);
        match tool {
            "session_logs" => return self.session_logs().await,
            "browser" => return browser::execute(self, moved).await,
            _ => (),
        }
        if let Some(message) = switched_off(name, &self.features) {
            return Err(self.fail(message));
        }
        // Refused here with the parser that execution uses, so nobody is asked about a call that cannot run.
        if tool == "bash" {
            harness_tools::BashCall::parse(&self.input).map_err(|error| self.fail(error.to_string()))?;
        }
        self.approve(moved).await?;
        let path_safe = !self.features.soft_gate
            || !matches!(tool, "read" | "write" | "edit" | "grep" | "glob")
            || self.input["path"]
                .as_str()
                .is_none_or(|path| harness_tools::files::resolve_workspace_path(&runner.workspace_root, path).is_ok());
        let hint = self.soft_gate(path_safe)?;
        self.run_gateway_tool(hint).await
    }

    async fn subagent(self: &Arc<Self>) -> CallResult {
        let runner = &self.runner;
        if runner.is_subagent && !runner.api_child.as_ref().is_some_and(|child| child.team_lead) {
            return Err(failed("subagent tool 'subagent' suppressed"));
        }
        if self.features.soft_gate && self.input.get("action").is_none() {
            runner.behavior_gate_record_subagent_adoption();
        }
        let origin = SUBAGENT_ORIGIN.try_with(Clone::clone).ok();
        Ok(Box::pin(runner.dispatch_subagent(self.id.clone(), self.input.clone(), self.cancel.clone(), origin)).await)
    }
}

#[cfg(test)]
mod tests;

//! Serves the calls that a script makes through `h.*`, under the rules of its session.

use super::*;
use harness_store::stored_values::StoredValues;
use harness_tools::jobs::JobExecution;
use keeper_run_code::KeeperCallback;
use permissions::{ApprovalPolicy, Gate};

mod abort;
mod output;
mod receipt;
mod summary;
#[cfg(test)]
mod tests;

pub(super) use abort::cancel_with;
pub(super) use output::{
    annotate_log_truncation, cap_model_output, dedup_preflight_diagnostics, format_run_code_failure_json,
    model_view_applied_changes, model_view_run_code_logs, output_cap,
};
pub(super) use summary::{
    add_changed_files, command_fingerprint, extract_read_hot_file, read_fingerprint, upsert_hot_file_in_batch,
    HSummary, HSummaryTracker,
};

type Served<T = Value> = std::result::Result<T, ToolsError>;

/// What a script has left at least when a wait of `h.job` ends, to do something with the answer.
const TIME_AFTER_WAIT: Duration = Duration::from_secs(2);

/// A script that runs, and what its calls have left behind so far.
pub(super) struct SessionRunCodeHost {
    /// Answers `h.subagent_wait`. `None` where subagents are switched off.
    pub(super) child_runner: Option<SessionToolRunner>,
    /// Accounts for `h.image_gen`.
    pub(super) chatgpt: Option<Arc<harness_providers::chatgpt::session::ChatGptSession>>,
    /// Accounts for `h.web_search` and `h.web_open`, which children may use, too.
    pub(super) web: Option<Arc<harness_providers::chatgpt::session::ChatGptSession>>,
    /// Answers `h.job`. `None` where the session has no background jobs.
    pub(super) jobs: Option<harness_tools::JobRegistry>,
    pub(super) job_execution: Option<JobExecution>,
    /// The policy at the start of a job. It still holds after the job has left the foreground.
    pub(super) pinned_policy: Option<String>,
    /// Set in a read-only session; the value says whether `session_logs` is allowed.
    pub(super) readonly_tool_access: Option<bool>,
    pub(super) managed_timeout_ms: Option<u64>,
    pub(super) images: Vec<harness_types::ToolImage>,
    pub(super) session_id: String,
    /// The session that is asked for approvals: the parent of an API child, otherwise this session.
    pub(super) permission_session: String,
    pub(super) call_id: String,
    pub(super) policy: Arc<Mutex<String>>,
    pub(super) permissions: Arc<PermissionManager>,
    pub(super) gateway: Arc<Mutex<ToolGateway>>,
    pub(super) browser: harness_tools::browser::BrowserSession,
    pub(super) store: Store,
    /// Knows the actor of this session, which holds the notes while the session runs.
    pub(super) window_server: std::sync::Weak<crate::bridge_mcp::BridgeMcpServer>,
    pub(super) tokio_handle: tokio::runtime::Handle,
    pub(super) async_cancel: CancellationToken,
    pub(super) tracked_op_succeeded: bool,
    pub(super) slump_outcomes: Vec<Option<harness_runtime::SlumpSignal>>,
    pub(super) observations: crate::prefetch_outcome::TurnObservations,
    pub(super) h_summary: HSummaryTracker,
}

pub(super) fn session_logs_result(
    store: &Store,
    session_id: &str,
    input: &Value,
) -> std::result::Result<Value, harness_store::StoreError> {
    let limit = input["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
    let only_errors = input["only_errors"].as_bool().unwrap_or(false);
    let keyword = input["keyword"].as_str().map(str::to_ascii_lowercase);
    let entries = query_session_logs(store, session_id, limit, only_errors, keyword.as_deref())?;
    Ok(json!({ "session_id": session_id, "count": entries.len(), "entries": entries }))
}

impl RunCodeHost for SessionRunCodeHost {
    fn call_tool(&mut self, tool: &str, args: Value, cancel: Option<CancelToken>) -> Served {
        self.call_tool_with_keeper(tool, args, cancel, None)
    }

    fn stored(&self) -> StoredValues {
        stored_values(&self.store, &self.session_id)
    }

    fn store(&mut self, key: &str, text: Option<&str>) {
        let (session, key, text) = (self.session_id.clone(), key.to_owned(), text.map(str::to_owned));
        let written =
            self.store.write_with(move |tx, _| harness_store::stored_values::set(tx, &session, &key, text.as_deref()));
        if let Err(error) = written {
            eprintln!("could not keep a value that a program of {} stored: {error}", self.session_id);
        }
    }
}

/// What earlier programs of the session have stored.
pub(super) fn stored_values(store: &Store, session_id: &str) -> StoredValues {
    store.read_with(|db| harness_store::stored_values::get(db, session_id)).unwrap_or_else(|error| {
        eprintln!("could not read what the programs of {session_id} have stored: {error}");
        StoredValues::new()
    })
}

impl SessionRunCodeHost {
    /// Answers one call of a script.
    pub(super) fn call_tool_with_keeper(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served {
        // A script holds the lock of the resident process until it ends.
        harness_tools::contain_panic(tool, || self.answer(tool, args, cancel, keeper))
    }

    fn answer(
        &mut self,
        tool: &str,
        mut args: Value,
        cancel: Option<CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served {
        let name = canonical_permission_action(tool);
        let meta = HSummaryTracker::extract_meta(name, &args);
        if let Some(args) = args.as_object_mut() {
            args.remove("_object_overload");
        }
        if tool == "h.read_many" {
            let batch = self.serve(tool, &args, cancel, keeper);
            let Ok(Value::Array(items)) = batch else {
                self.h_summary.record_call(name, &meta, batch.as_ref());
                return batch;
            };
            // Observations, hot files, dedup and progress stay on this serial host, in order. No read is credited when
            // the whole call failed or was cancelled.
            let mut results = Vec::with_capacity(items.len());
            for (i, value) in items.into_iter().enumerate() {
                let input = &args["reads"][i];
                let value = self.observe_callback("h.read", input, Ok(value))?;
                self.h_summary.record_call("read", &HSummaryTracker::extract_meta("read", input), Ok(&value));
                results.push(value);
            }
            return Ok(Value::Array(results));
        }
        if name == "bash" {
            self.h_summary.note_shell_json(&args);
        }
        if name == "write" {
            // Comes first: approval, journal and audit must all see the real content.
            if let Err(error) = self.resolve_kept_write(&mut args) {
                self.h_summary.record_call(name, &meta, Err(&error));
                return Err(error);
            }
        }
        let mut result = self.serve(tool, &args, cancel, keeper);
        if let ("write", Err(ToolsError::Rejection(rejection))) = (name, &mut result) {
            let written = args["path"].as_str().zip(args["content"].as_str());
            if let Some((path, content)) =
                written.filter(|_| rejection.code == harness_types::RejectionCode::StaleRevision)
            {
                self.offer_kept_write(rejection, path, content);
            }
        }
        self.h_summary.record_call(name, &meta, result.as_ref());
        result
    }

    fn resolve_kept_write(&self, args: &mut Value) -> Served<()> {
        let Some(kept) = args.as_object_mut().and_then(|o| o.remove("kept")).filter(|v| !v.is_null()) else {
            return Ok(());
        };
        let path = args["path"].as_str().unwrap_or_default();
        let content = kept.as_str()
            .and_then(|id| self.gateway.lock().expect("gateway").kept_write(path, id))
            .ok_or_else(|| ToolsError::InvalidArgument(format!(
                "no kept content {kept} for {path}: it was replaced by newer ones or the service restarted. Send the full content again")))?;
        args["content"] = json!(content);
        Ok(())
    }

    /// Saves the model from sending the content again. The write must still match the current revision.
    fn offer_kept_write(&self, rejection: &mut harness_types::RejectionError, path: &str, content: &str) {
        let Some(id) = self.gateway.lock().expect("gateway").keep_refused_write(path, content) else { return };
        let rev = rejection
            .detail
            .as_ref()
            .and_then(|d| d["actual_rev_short"].as_str())
            .map(|rev| format!(", expected_rev: \"{rev}\""))
            .unwrap_or_default();
        rejection.message.push_str(&format!(
            ". Your content is kept: if replacing the current file is right, do not resend it, call h.write({}, null, {{kept: \"{id}\"{rev}}})", json!(path)));
        if let Some(detail) = rejection.detail.as_mut() {
            detail["kept"] = json!(id);
        }
    }

    fn is_over(&self, cancel: Option<&CancelToken>) -> bool {
        self.async_cancel.is_cancelled() || cancel.is_some_and(CancelToken::is_cancelled)
    }

    fn workspace_root(&self) -> PathBuf {
        self.gateway.lock().expect("gateway").workspace_root().to_owned()
    }

    /// Checks a call and runs it. The checks come in a fixed order: may this session use the tool, does it exist, may it change
    /// something.
    fn serve(
        &mut self,
        tool: &str,
        args: &Value,
        cancel: Option<CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served {
        if self.is_over(cancel.as_ref()) {
            return Err(ToolsError::Cancelled("CANCELLED: run_code call already cancelled or timed out".to_owned()));
        }
        let name = canonical_permission_action(tool);
        let read_only = self.readonly_tool_access;
        match name {
            "history" | "context" | "ledger_append" | "ledger_read" => return self.window_tool(name, args),
            "ledger" => return self.ledger(args),
            "job" => return self.job(args, cancel.as_ref()),
            _ => (),
        }
        // Exists for scripts only, and is nothing but a number of ordinary checked reads.
        let read_many = tool == "h.read_many";
        if let Some(session_logs) = read_only {
            if !harness_types::features::readonly_tool_allowed(if read_many { "read" } else { name }, session_logs) {
                return Err(ToolsError::PermissionDenied(format!(
                    "PERMISSION_DENIED: '{tool}' is not available in a readonly session"
                )));
            }
        }
        match name {
            _ if read_many => return self.read_many(args, cancel.as_ref(), keeper),
            "subagent_wait" => return self.subagent_wait(args, cancel.as_ref(), keeper),
            "session_logs" if read_only != Some(true) => {
                return Err(ToolsError::PermissionDenied(
                    "PERMISSION_DENIED: session_logs is not enabled for this session".to_owned(),
                ));
            }
            "session_logs" => return Ok(session_logs_result(&self.store, &self.session_id, args)?),
            "evidence_slice" => {
                let gateway = self.gateway.lock().expect("gateway");
                return gateway.evidence_slice_from_args_with_caller(Some(&self.session_id), args, "ptc");
            }
            "browser" => {
                if let Some(execution) = &self.job_execution {
                    execution.block_steer();
                    if execution.was_steered() {
                        return Err(ToolsError::PermissionDenied(
                            "PERMISSION_DENIED: a steered job cannot enter the browser approval flow".into(),
                        ));
                    }
                }
                return browser::call_sync(self, args.clone(), cancel, keeper);
            }
            _ => self.check(tool, args)?,
        }
        if matches!(name, "web_search" | "web_open") {
            return self.browse_web(name, args, cancel.as_ref());
        }

        // The script stays where it is in the middle of an approval and of a change to files.
        let mutating = is_mutating_tool(tool);
        let fence = self.job_execution.as_ref().filter(|_| mutating).map(JobExecution::protect);
        // A detached script cannot ask for approval. Only where nothing needs approval does a script that has changed
        // something stay steerable; otherwise it keeps the foreground and finishes, instead of stopping halfway at a
        // later step that would have to ask.
        if mutating && name != "bash" && self.pinned_policy.as_deref() != Some("auto_approve") {
            if let Some(execution) = &self.job_execution {
                execution.block_steer();
            }
        }
        if mutating && !keeper.is_some_and(|keeper| keeper.already_launched()) {
            self.approve(tool, args, cancel.as_ref(), keeper)?;
        }
        if self.is_over(cancel.as_ref()) {
            return Err(ToolsError::Cancelled(
                "CANCELLED: run_code call expired or cancelled before gateway execution".to_owned(),
            ));
        }
        // Anything else can take minutes once it is approved, and the user does not wait for that: a steer hands the
        // script off. A hot switch can do so only during a shell command, which a keeper runs; the rest runs in here.
        let fence = fence.and_then(|fence| match name {
            "bash" => None,
            _ if is_file_write_tool(tool) => Some(fence),
            _ => Some(fence.allow_steer()),
        });
        let result = match (name, keeper) {
            ("image_gen", _) => return self.image_gen(args, cancel.as_ref()),
            ("makefun_deliver", _) => return self.makefun_deliver(args, cancel.as_ref()),
            ("bash", Some(keeper)) => keeper.run(self, self.shell_args(args), token(cancel.as_ref())),
            _ => self.run_gateway_call(tool, args, cancel, keeper).map(|(value, images)| {
                self.images.extend(images);
                self.project(tool, value)
            }),
        };
        drop(fence);
        self.observe_callback(tool, args, result)
    }

    fn ledger(&self, args: &Value) -> Served {
        let actor = self.window_server.upgrade().and_then(|server| server.session_actor(&self.session_id));
        let (dispatcher, readonly) = (self.permissions.dispatcher(), self.readonly_tool_access.is_some());
        let answer = workbench::ledger_tool(&self.store, dispatcher, &self.session_id, actor, args, readonly);
        self.until_cancelled("ledger", answer)
    }

    /// An actor that ends waits for its tools, so no tool waits for it without an end.
    fn until_cancelled(&self, tool: &str, answer: impl std::future::Future<Output = Served>) -> Served {
        self.tokio_handle.block_on(async {
            tokio::select! { biased;
                answer = answer => answer,
                () = self.async_cancel.cancelled() => {
                    Err(ToolsError::Cancelled(format!("CANCELLED: run_code call cancelled during h.{tool}")))
                }
            }
        })
    }

    /// The tools of the context window, with the arguments that they take outside of scripts.
    fn window_tool(&mut self, name: &str, args: &Value) -> Served {
        if args["action"] == "new" && self.job_execution.as_ref().is_some_and(JobExecution::is_detached) {
            return Err(ToolsError::PermissionDenied(
                "PERMISSION_DENIED: a script in the background cannot ask for a new window".to_owned(),
            ));
        }
        let answer = self
            .window_server
            .upgrade()
            .and_then(|server| server.script_tool(&self.session_id, name, args.clone(), self.async_cancel.clone()));
        let Some(answer) = answer else {
            if name == "history" {
                return workbench::history_tool_from_store(&self.store, &self.session_id, args);
            }
            return Err(ToolsError::CapabilityUnsupported(format!(
                "CAPABILITY_UNSUPPORTED: this session has no context window for h.{name}"
            )));
        };
        // An entry is written once: another process does not take the script over in between.
        let fence = self.job_execution.as_ref().filter(|_| name == "ledger_append").map(JobExecution::protect);
        let answer = self.until_cancelled(name, async { answer.await.map_err(ToolsError::InvalidArgument) })?;
        drop(fence);
        if name == "history" && args["action"] == "read" {
            self.images.extend(crate::bridge_mcp::window::images_of_record(&answer));
        }
        Ok(answer)
    }

    /// The `job` tool. A wait ends before the time of the script is over, or nobody would read the answer.
    fn job(&self, args: &Value, cancel: Option<&CancelToken>) -> Served {
        use crate::bridge_mcp::jobs;
        let Some(registry) = &self.jobs else {
            return Err(ToolsError::CapabilityUnsupported(
                "CAPABILITY_UNSUPPORTED: this session has no background jobs".to_owned(),
            ));
        };
        let mut args = args.clone();
        let left = self.job_execution.as_ref().filter(|_| args["action"] == "wait").and_then(JobExecution::time_left);
        if let Some(left) = left {
            let most = (left.saturating_sub(TIME_AFTER_WAIT).as_millis() as u64).max(1);
            let asked =
                if args["wait_ms"].is_null() { Some(jobs::DEFAULT_JOB_WAIT_MS) } else { args["wait_ms"].as_u64() };
            // The tool itself refuses what is no number.
            if asked.is_some_and(|asked| asked > most) {
                args["wait_ms"] = json!(most);
            }
        }
        let wait = self.async_cancel.child_token();
        let _hook = cancel_with(cancel, &wait);
        let (store, session) = (Some(&self.store), self.session_id.as_str());
        let answer =
            self.tokio_handle.block_on(jobs::control_keyed_in_turn(store, session, registry, &args, wait, None, None));
        if answer.is_error {
            return Err(ToolsError::InvalidArgument(answer.output));
        }
        Ok(serde_json::from_str(&answer.output)?)
    }

    /// Refuses a call that cannot run, before anybody is asked about it.
    fn check(&self, tool: &str, args: &Value) -> Served<()> {
        if canonical_permission_action(tool) == "bash" {
            if args.get("background").is_some_and(|value| value != false) || args.get("foreground_wait_ms").is_some() {
                return Err(ToolsError::InvalidArgument("Nested h.bash cannot use background or foreground_wait_ms; omit both options and split longer work into shorter foreground calls".to_owned()));
            }
            harness_tools::BashCall::parse(args)?;
        }
        let refusal = if is_supported_gateway_tool(tool) {
            tool_dispatch::switched_off(tool, self.gateway.lock().expect("gateway").features())
        } else {
            Some(format!("CAPABILITY_UNSUPPORTED: tool '{tool}' is not supported"))
        };
        refusal.map_or(Ok(()), |message| Err(ToolsError::CapabilityUnsupported(message)))
    }

    /// Returns once the call may run.
    fn approve(
        &self,
        tool: &str,
        args: &Value,
        cancel: Option<&CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served<()> {
        let refused = |message: String| Err(ToolsError::PermissionDenied(message));
        let detached = self.job_execution.as_ref().is_some_and(JobExecution::was_steered);
        let root = self.workspace_root();
        let resources = permissions::approval_resources(tool, args, Some(&root));
        let policy = if detached {
            self.pinned_policy.as_deref().map_or(ApprovalPolicy::DenyUnapproved, ApprovalPolicy::from)
        } else {
            ApprovalPolicy::from(self.policy.lock().expect("policy").as_str())
        };
        let gate = if keeper.is_some_and(|keeper| keeper.resuming_approval(tool)) {
            Gate::Ask
        } else {
            policy.gate(is_file_write_tool(tool), || {
                let names = [tool, canonical_permission_action(tool)];
                !detached && self.permissions.always_allows(&self.permission_session, &names, &resources)
            })
        };
        match gate {
            Gate::Allow => return Ok(()),
            _ if detached => {
                return refused("PERMISSION_DENIED: a steered job cannot acquire new foreground approval".into());
            }
            Gate::Deny => return refused(permissions::denied(tool)),
            Gate::Ask => (),
        }
        let preview = tool_permission_preview(&root, tool, args);
        // Not a child of the script's token: the message tells which of the two ended the wait.
        let call_over = CancellationToken::new();
        let _hook = cancel_with(cancel, &call_over);
        let decision = if let Some(keeper) = keeper {
            let answer = keeper.permission(self, tool, resources, preview, &self.async_cancel, Some(&call_over));
            self.tokio_handle.block_on(answer)?
        } else {
            let (permissions, session) = (&self.permissions, &self.permission_session);
            let request = permissions.request_permission_details(session, &self.call_id, tool, resources, preview);
            let Ok((id, answer, deadline)) = request else {
                return refused("PERMISSION_DENIED: failed to open permission request".to_owned());
            };
            let answer = permissions.await_decision(&id, answer, deadline, &self.async_cancel, Some(&call_over));
            self.tokio_handle.block_on(answer).map_err(|call_over| {
                ToolsError::Cancelled(if call_over {
                    "CANCELLED: run_code call timed out or cancelled while awaiting permission".to_owned()
                } else {
                    "CANCELLED: tool call cancelled while awaiting permission".to_owned()
                })
            })?
        };
        if decision == PermissionDecisionKind::Reject {
            return refused(format!("PERMISSION_DENIED: '{tool}' was not approved"));
        }
        Ok(())
    }

    fn read_many(&self, args: &Value, cancel: Option<&CancelToken>, keeper: Option<&KeeperCallback<'_>>) -> Served {
        let root = self.workspace_root();
        let values = match keeper {
            Some(keeper) => {
                keeper.scan(self, token(cancel), |token| harness_tools::read_many(&root, args, Some(&token)))?
            }
            None => harness_tools::read_many(&root, args, cancel)?,
        };
        if self.async_cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("CANCELLED: read_many".into()));
        }
        Ok(values)
    }

    fn subagent_wait(
        &mut self,
        args: &Value,
        cancel: Option<&CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served {
        let runner =
            self.child_runner.as_ref().ok_or_else(|| ToolsError::PermissionDenied("subagents disabled".into()))?;
        let mut input = args.clone();
        input["action"] = json!("wait");
        let wait = self.async_cancel.child_token();
        let _hook = cancel_with(cancel, &wait);
        let (value, changes) = self
            .tokio_handle
            .block_on(runner.child_results(&input, &wait, keeper.map(|keeper| (keeper, &*self))))
            .map_err(ToolsError::InvalidArgument)?;
        self.h_summary.child_changes += changes;
        Ok(value)
    }

    fn browse_web(&self, name: &str, args: &Value, cancel: Option<&CancelToken>) -> Served {
        let wait = self.async_cancel.child_token();
        let _hook = cancel_with(cancel, &wait);
        self.tokio_handle.block_on(web::call(name, self.web.as_deref(), args, &wait))
    }

    fn image_gen(&self, args: &Value, cancel: Option<&CancelToken>) -> Served {
        let root = self.workspace_root();
        let wait = self.async_cancel.child_token();
        let _hook = cancel_with(cancel, &wait);
        let result = self.tokio_handle.block_on(image_gen::generate(&root, self.chatgpt.as_deref(), args, &wait))?;
        if let Some(job) = &self.h_summary.receipt_job {
            job.record_write()?;
        }
        Ok(result)
    }

    fn makefun_deliver(&self, args: &Value, cancel: Option<&CancelToken>) -> Served {
        let repo = makefun_deliver::repo_arg(args)?;
        let mut cfg = makefun_deliver::DeliverConfig::production(&repo, crate::provider_catalog::known_secrets());
        let sid = self.session_id.clone();
        let repo_for_plan = repo.canonicalize().unwrap_or_else(|_| repo.clone());
        let repo_for_plan = PathBuf::from(repo_for_plan.to_string_lossy().trim_start_matches(r"\\?\"));
        let data_root = self.store.root_dir().to_path_buf();
        let claude_dir = harness_providers::claude_bridge::resolve_claude_config_dir(None);
        let mcp_server = harness_providers::agy_bridge::default_mcp_server_script().map(|script| {
            let node = harness_providers::claude_bridge::resolve_node_bin(None);
            let node = harness_process::path_for_node(&node);
            let script = harness_process::path_for_node(&script);
            format!("harness=stdio:{} {}", node.to_string_lossy(), script.to_string_lossy())
        });
        cfg.sessions = Some(
            self.store
                .read_with(move |c| {
                    let mut plan = makefun_deliver::plan_sessions(
                        c,
                        &data_root,
                        &sid,
                        claude_dir.as_deref(),
                        Some(repo_for_plan.as_path()),
                    );
                    plan.mcp_server = mcp_server;
                    Ok(plan)
                })
                .map_err(|e| {
                    ToolsError::InvalidArgument(format!("makefun_deliver: cannot read session family: {e}"))
                })?,
        );
        let result = makefun_deliver::deliver(args, &cfg, &|| self.is_over(cancel))?;
        if result.get("session_notice").is_some() {
            let slug = args["competition"].as_str().unwrap_or("?");
            let log = result["log"].as_str().unwrap_or("?");
            makefun_deliver::record_failure(
                &self.store,
                &format!("makefun_deliver {slug}: the check of the session records failed; the log says why: {log}"),
            );
        }
        Ok(result)
    }

    /// Runs a tool of the gateway. Shells, checks and searches run outside its lock.
    fn run_gateway_call(
        &self,
        tool: &str,
        args: &Value,
        cancel: Option<CancelToken>,
        keeper: Option<&KeeperCallback<'_>>,
    ) -> Served<(Value, Vec<harness_types::ToolImage>)> {
        let receipts = self.h_summary.receipt_job.as_ref();
        let gateway = || self.gateway.lock().expect("gateway");
        let value = match (canonical_permission_action(tool), keeper) {
            ("read" | "grep" | "glob", Some(keeper)) => {
                return keeper.scan(self, token(cancel.as_ref()), |token| {
                    gateway().call_tool_with_images(tool, args.clone(), Some(token))
                });
            }
            ("daemon_start", Some(keeper)) => keeper.daemon_start(self, args.clone(), cancel)?,
            ("bash", _) => {
                let root = self.workspace_root();
                let execute = gateway().prepare_bash_call(self.shell_args(args), cancel)?;
                let mut output = team_receipts::bash(receipts, &root, args, execute)?;
                gateway().finish_bash(&mut output);
                serde_json::to_value(output)?
            }
            ("grep" | "glob" | "daemon_start" | "daemon_stop" | "daemon_logs", _) => {
                let execute = gateway().independent_call(tool, args.clone(), cancel);
                execute()?
            }
            ("verify_targets", _) => {
                let (value, ()) = team_receipts::exact_verify(receipts, &self.workspace_root(), args, || {
                    let result = match keeper {
                        Some(keeper) => keeper.verify(self, args, token(cancel.as_ref()))?,
                        None => ToolGateway::verify_targets_shared(&self.gateway, args, cancel)?,
                    };
                    Ok((serde_json::to_value(result)?, ()))
                })?;
                value
            }
            _ => {
                let result = gateway().call_tool_with_images(tool, args.clone(), cancel);
                // Recorded at once: the value of the script and the report at its end lose the order of the calls.
                if let Some(job) = receipts.filter(|_| wrote(tool, &result)) {
                    job.record_write()?;
                }
                return result;
            }
        };
        Ok((value, Vec::new()))
    }

    /// A program of the keeper can go on after it was moved to the background, so its shells do not get the usual
    /// 30 seconds. A timeout that the script names itself stays.
    fn shell_args(&self, args: &Value) -> Value {
        let mut args = args.clone();
        if let Some(timeout_ms) = self.managed_timeout_ms.filter(|_| args["timeout_ms"].is_null()) {
            if args.is_object() {
                args["timeout_ms"] = json!(timeout_ms);
            }
        }
        args
    }

    /// The result as the script sees it.
    fn project(&self, tool: &str, value: Value) -> Value {
        let gateway = self.gateway.lock().expect("gateway");
        let (features, name) = (gateway.features(), canonical_permission_action(tool));
        if features.compact_edit_ack && is_file_write_tool(tool) {
            harness_tools::project_file_mutation_ack(tool, &value).into_owned()
        } else if (features.trace_bundling || features.receipt_facts) && matches!(name, "bash" | "verify_targets") {
            let root = Some(gateway.workspace_root());
            harness_tools::project_tool_result_js_additive(tool, &value, features, root).into_owned()
        } else {
            value
        }
    }

    /// Notes how a call ended, for the gates that watch the progress of the turn.
    fn observe_callback(&mut self, tool: &str, args: &Value, result: Served) -> Served {
        if let Some(signal) = gateway_slump_signal(tool, result.as_ref()) {
            self.slump_outcomes.push(Some(signal));
            self.tracked_op_succeeded = false;
        }
        let value = result?;
        if !self.job_execution.as_ref().is_some_and(JobExecution::was_steered) {
            self.observations.record_read_tool_call(tool, args);
        }
        let aborted = canonical_permission_action(tool) == "bash" && value["status"] != "succeeded";
        if is_mutating_tool(tool) && !aborted && gateway_slump_signal(tool, Ok(&value)).is_none() {
            self.slump_outcomes.push(None);
            self.tracked_op_succeeded = true;
        }
        Ok(value)
    }

    pub(super) fn finish_keeper_bash(&self, mut output: harness_tools::BashResult, tool: &str) -> Served {
        self.gateway.lock().expect("gateway").finish_bash(&mut output);
        Ok(self.project(tool, serde_json::to_value(output)?))
    }

    pub(super) fn observe_resumed_bash(&mut self, tool: &str, args: &Value, result: Served) -> Served {
        let result = self.observe_callback(tool, args, result);
        self.h_summary.record_call("bash", &HSummaryTracker::extract_meta("bash", args), result.as_ref());
        result
    }
}

fn token(cancel: Option<&CancelToken>) -> &CancelToken {
    cancel.expect("a call through the keeper has a token")
}

/// Whether a call has changed files. A patch that failed halfway lists those it had changed by then.
fn wrote<T>(tool: &str, result: &Served<(Value, T)>) -> bool {
    let changed = |file: &Value| file["after_blake3"] != file["before_blake3"];
    match result {
        Ok((value, _)) if tool == "h.apply_patch" => value.as_array().is_some_and(|files| files.iter().any(changed)),
        Ok((value, _)) => is_file_write_tool(tool) && changed(value),
        Err(error) if tool == "h.apply_patch" => error
            .rejection_detail()
            .and_then(|detail| detail["applied"].as_array())
            .is_some_and(|files| !files.is_empty()),
        Err(_) => false,
    }
}

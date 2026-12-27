//! Tools that the session's gateway runs: files, search, shells and daemons.

use super::*;

/// What a tool left behind.
#[derive(Default)]
struct Executed {
    value: Value,
    applied_changes: usize,
    effective_changes: usize,
    preflight: Option<harness_tools::preflight::PreflightOutcome>,
    images: Vec<harness_types::ToolImage>,
    hot_files: Vec<harness_context::HotFileEntry>,
}

impl From<Value> for Executed {
    fn from(value: Value) -> Self {
        Self { value, ..Self::default() }
    }
}

impl ToolCall {
    pub(super) async fn run_gateway_tool(self: &Arc<Self>, hint: Option<harness_runtime::SoftGateHint>) -> CallResult {
        let runner = &self.runner;
        // Shells started in the background have a queue of their own: they must never wait for one another with the
        // foreground slot held.
        let detached = self.job.as_ref().is_some_and(|job| runner.jobs.is_bridge_background(&job.id));
        let mut turn = if detached {
            Some(self.queued(runner.background_shell.clone().lock_owned()).await?)
        } else if is_file_write_tool(&self.name) || canonical_permission_action(&self.name) == "bash" {
            Some(self.queued(runner.execution_slot.lock(&self.lane_owner(), None)).await?)
        } else {
            None
        };
        let _foreground = self
            .job
            .as_ref()
            .filter(|_| !detached)
            .and_then(|job| turn.take().map(|slot| job.execution.hold_slot(slot)));

        let token = self.cancel_token(true);
        let (call, worker_token, receipt_job) = (self.clone(), token.clone(), runner.receipt_job());
        let work = tokio::task::spawn_blocking(move || call.execute(worker_token, receipt_job.as_ref()));
        match self.join(&token, work).await {
            Ok(done) => Ok(self.succeeded(done, hint)),
            Err(error) => Ok(self.errored(&error)),
        }
    }

    /// Runs the tool on a blocking thread. Shells, checks and searches run outside the gateway lock.
    fn execute(
        &self,
        cancel: CancelToken,
        receipt_job: Option<&team_receipts::ReceiptJob>,
    ) -> std::result::Result<Executed, ToolsError> {
        let gateway = &self.runner.gateway;
        let prepared = || {
            let mut gateway = gateway.lock().expect("gateway");
            gateway.set_features(self.features.clone());
            gateway
        };
        match canonical_permission_action(&self.name) {
            "bash" => {
                let (root, execute) = {
                    let gateway = prepared();
                    let root = gateway.workspace_root().to_owned();
                    (root, gateway.prepare_bash_call(self.input.clone(), Some(cancel))?)
                };
                let mut result = team_receipts::bash(receipt_job, &root, &self.input, execute)?;
                if let Some(job) = &self.job {
                    *job.exec_status.lock().unwrap() = Some((result.status, result.exit_code));
                }
                gateway.lock().expect("gateway").finish_bash(&mut result);
                Ok(serde_json::to_value(result)?.into())
            }
            "verify_targets" => {
                let root = prepared().workspace_root().to_owned();
                let (value, ()) = team_receipts::exact_verify(receipt_job, &root, &self.input, || {
                    let result = ToolGateway::verify_targets_shared(gateway, &self.input, Some(cancel))?;
                    Ok((serde_json::to_value(result)?, ()))
                })?;
                Ok(value.into())
            }
            "grep" | "glob" | "daemon_start" | "daemon_stop" | "daemon_logs" => {
                let gateway = gateway.lock().expect("gateway");
                let execute = gateway.independent_call(&self.name, self.input.clone(), Some(cancel));
                drop(gateway);
                Ok(execute()?.into())
            }
            _ if is_file_write_tool(&self.name) => prepared().standalone(|gateway| {
                gateway.begin_batch(BatchOptions::with_two_tier())?;
                let value = match gateway.call_tool(&self.name, self.input.clone()) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = gateway.rollback_batch();
                        return Err(error);
                    }
                };
                let report = gateway.commit_batch()?;
                let effective_changes = report.changes.iter().filter(|change| !change.is_unchanged()).count();
                if let Some(job) = receipt_job.filter(|_| effective_changes > 0) {
                    job.record_write()?;
                }
                let mut hot_files = Vec::new();
                run_code_host::add_changed_files(&mut hot_files, &report);
                Ok(Executed {
                    value,
                    applied_changes: report.changes.len(),
                    effective_changes,
                    preflight: report.preflight,
                    images: Vec::new(),
                    hot_files,
                })
            }),
            tool => {
                let (value, images) = prepared().call_tool_with_images(&self.name, self.input.clone(), Some(cancel))?;
                let mut hot_files = Vec::new();
                if tool == "read" {
                    if let Some((path, rev_short)) = run_code_host::extract_read_hot_file(&value) {
                        run_code_host::upsert_hot_file_in_batch(&mut hot_files, path, rev_short);
                    }
                }
                Ok(Executed { images, hot_files, ..value.into() })
            }
        }
    }

    fn succeeded(&self, done: Executed, hint: Option<harness_runtime::SoftGateHint>) -> ToolExecResult {
        let (runner, name, input) = (&self.runner, self.name.as_str(), &self.input);
        let tool = canonical_permission_action(name);
        let value = done.value;
        runner.observations.record_read_tool_call(name, input);
        if let ("read" | "write" | "edit", Some(path)) = (tool, input["path"].as_str()) {
            runner.record_touched_file(path);
        }
        let preflight_status = runner.record_preflight(&self.id, done.preflight.as_ref());
        let full = serde_json::to_string(&value).unwrap_or_else(|_| value.to_string());
        let (shown, cut) = card_output(&full);
        let display = tool_display::build_tool_display(name, &value);
        let mut details = json!({"output": shown, "output_truncated": cut, "display": display});
        if let Some(meta) = build_tool_state_meta(name, input, Ok(&value)) {
            details["meta"] = meta;
        }
        self.card("completed", details);
        let slump_signal = gateway_slump_signal(name, Ok(&value));

        // The card and the audit show the raw value. The model gets a shorter view, which is stored as it was sent, so
        // that a replay never has to project history again.
        if let Some(job) = &self.job {
            *job.full_output.lock().unwrap() = Some(full.clone());
        }
        let view = match harness_tools::classic_read_preview(name, input, &value) {
            Some(preview) => std::borrow::Cow::Owned(preview),
            None => harness_tools::project_tool_result_with_context(
                name,
                &value,
                &self.features,
                Some(&runner.workspace_root),
            ),
        };
        let mut output = match view {
            std::borrow::Cow::Borrowed(_) => full,
            std::borrow::Cow::Owned(view) => serde_json::to_string(&view).unwrap_or(full),
        };
        if tool == "bash" {
            output = harness_tools::output_limit::bash_model_output(&output);
        }
        let read = Some((name, input, &value));
        let effective = done.effective_changes;
        output = runner.behavior_gate_postprocess_classic(&self.features, effective, hint.as_ref(), read, output);
        ToolExecResult {
            images: done.images,
            is_error: slump_signal.is_some(),
            applied_file_changes: done.applied_changes,
            tracked_op_succeeded: is_mutating_tool(name)
                && slump_signal.is_none()
                && (tool != "bash" || value["status"] == "succeeded"),
            preflight_status,
            slump_signal,
            hot_files: if runner.is_subagent { Vec::new() } else { done.hot_files },
            ..ToolExecResult::ok_readonly(output)
        }
    }

    fn errored(&self, error: &ToolsError) -> ToolExecResult {
        let rejection = error.rejection_code();
        let message = match (error, &rejection) {
            (ToolsError::Store(_), _) => {
                eprintln!("tool storage diagnostic: {error:?}");
                error.to_string()
            }
            (_, Some(code)) => format!("{}: {error}", code.code_name()),
            _ => error.to_string(),
        };
        let display = tool_display::build_tool_error_display(&self.name, &message);
        let mut details = json!({"error": message, "display": display});
        if let Some(meta) = build_tool_state_meta(&self.name, &self.input, Err(error)) {
            details["meta"] = meta;
        }
        self.card("failed", details);
        if self.features.soft_gate && !matches!(error, ToolsError::PermissionDenied(_) | ToolsError::PathEscape { .. })
        {
            self.runner.behavior_gate_record_no_write();
        }
        let slump_signal = rejection.and_then(harness_runtime::SlumpSignal::from_rejection_code);
        ToolExecResult { slump_signal, ..failed(message) }
    }
}

impl SessionToolRunner {
    /// The result of a shell that an earlier process started, for the call that waits for it.
    pub(in crate::runtime_bridge) fn adopted_shell_result(
        &self,
        call: &CallId,
        command: &str,
        done: std::result::Result<Value, ToolsError>,
    ) -> ToolExecResult {
        let input = json!({"cmd": command});
        let call = ToolCall::start(self.clone(), call.clone(), "bash".into(), input, CancellationToken::new());
        match done {
            Ok(value) => call.succeeded(value.into(), None),
            Err(error) => call.errored(&error),
        }
    }

    /// Records what the checks said about a batch of changes.
    pub(super) fn record_preflight(
        &self,
        call: &CallId,
        report: Option<&harness_tools::preflight::PreflightOutcome>,
    ) -> Option<PreflightCompileStatus> {
        let report = report?;
        let compiled = map_preflight_status(report.tier2_status);
        observe_event(
            &self.dispatcher,
            &self.session_id,
            "preflight.checked",
            None,
            json!({
                "call_id": call,
                "workspace_id": self.workspace_id,
                "tier1_syntax_passed": report.tier1_status == PreflightStatus::Passed,
                "tier1_syntax_failed": report.tier1_status == PreflightStatus::Failed,
                "tier2_compile_status": compiled,
                "diagnostics_summary": report.diagnostics.first().map(|d| &d.message),
                "duration_ms": report.duration_ms,
            }),
            None,
            auth::now_ms(),
        );
        Some(map_preflight_status(report.status))
    }
}

/// A sign that the work slips: a stale revision, an anchor that does not match, a command that failed. A refused
/// permission is none.
pub(in crate::runtime_bridge) fn gateway_slump_signal(
    tool: &str,
    result: std::result::Result<&Value, &ToolsError>,
) -> Option<harness_runtime::SlumpSignal> {
    match result {
        Err(err) => err.rejection_code().and_then(harness_runtime::SlumpSignal::from_rejection_code),
        Ok(value) if canonical_permission_action(tool) == "bash" && value["status"] == "failed" => value["exit_code"]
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
            let new_text =
                |hunk: &Value| hunk.get("new_text").or_else(|| hunk.get("new"))?.as_str().map(|s| s.chars().count());
            arr.iter().filter_map(new_text).sum()
        })
        .unwrap_or(0)
}

fn build_tool_state_meta(name: &str, input: &Value, result: std::result::Result<&Value, &ToolsError>) -> Option<Value> {
    match canonical_permission_action(name) {
        "read" => match result {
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
        "edit" => {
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

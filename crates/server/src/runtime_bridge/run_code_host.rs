//! Bridge between the run_code runner and per-session tools.

use super::*;

impl Drop for RpcCancelHookGuard {
    fn drop(&mut self) {
        if let (Some(c), Some(id)) = (self.cancel.as_ref(), self.hook_id.take()) {
            c.unregister_abort_hook(id);
        }
    }
}

pub(super) fn session_logs_result(store: &Store, session_id: &str, input: &Value) -> Value {
    let limit = input["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
    let only_errors = input["only_errors"].as_bool().unwrap_or(false);
    let keyword = input["keyword"].as_str().map(str::to_ascii_lowercase);
    let entries = query_session_logs(store, session_id, limit, only_errors, keyword.as_deref());
    json!({ "session_id": session_id, "count": entries.len(), "entries": entries })
}

impl RunCodeHost for SessionRunCodeHost {
    fn call_tool(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
    ) -> std::result::Result<Value, ToolsError> {
        if self.async_cancel.is_cancelled()
            || cancel.as_ref().is_some_and(CancelToken::is_cancelled)
        {
            return Err(ToolsError::Cancelled(
                "CANCELLED: run_code call already cancelled or timed out".to_owned(),
            ));
        }

        let name = tool.strip_prefix("h.").unwrap_or(tool);
        if let Some(allow_session_logs) = self.readonly_tool_access {
            if !harness_types::features::readonly_tool_allowed(name, allow_session_logs) {
                return Err(ToolsError::PermissionDenied(format!(
                    "PERMISSION_DENIED: '{tool}' is not available in a readonly session"
                )));
            }
        }
        if name == "session_logs" {
            if self.readonly_tool_access != Some(true) {
                return Err(ToolsError::PermissionDenied("PERMISSION_DENIED: session_logs is not enabled for this session".to_owned()));
            }
            return Ok(session_logs_result(&self.store, &self.session_id, &args));
        }
        if name == "evidence_slice" {
            let gw = self.gateway.lock().expect("gateway");
            let res = gw.evidence_slice_from_args(Some(&self.session_id), &args)?;
            return Ok(serde_json::to_value(res)?);
        }
        if matches!(tool, "browser" | "h.browser") {
            return browser::call_sync(self, args, cancel);
        }
        if !is_supported_gateway_tool(tool) {
            return Err(ToolsError::CapabilityUnsupported(format!(
                "CAPABILITY_UNSUPPORTED: tool '{tool}' is not supported"
            )));
        }
        if matches!(tool, "verify_targets" | "h.verify_targets") {
            let enabled = self.gateway.lock().expect("gateway").features().targeted_verify;
            if !enabled {
                return Err(ToolsError::CapabilityUnsupported(
                    "CAPABILITY_UNSUPPORTED: tool 'verify_targets' is disabled (HarnessFeatures::targeted_verify = false)".to_owned(),
                ));
            }
        }
        if matches!(tool, "patch_proof" | "h.patch_proof") {
            let enabled = self.gateway.lock().expect("gateway").features().proof_carrying_patch;
            if !enabled {
                return Err(ToolsError::CapabilityUnsupported(
                    "CAPABILITY_UNSUPPORTED: tool 'patch_proof' is disabled (HarnessFeatures::proof_carrying_patch = false)".to_owned(),
                ));
            }
        }

        if is_mutating_tool(tool) {
            let action = canonical_permission_action(tool);
            let always = self.permissions.has_always_rule(&self.session_id, tool)
                || self.permissions.has_always_rule(&self.session_id, action);
            let policy = self.policy.lock().expect("policy").clone();
            if policy != "auto_approve"
                && !(policy == "auto_edits" && is_file_write_tool(tool))
                && !always
            {
                if policy == "deny_unapproved" {
                    return Err(ToolsError::PermissionDenied(format!(
                        "PERMISSION_DENIED: policy '{}' forbids unapproved '{tool}'",
                        policy
                    )));
                }

                let resources = args
                    .get("path")
                    .or_else(|| args.get("cmd"))
                    .cloned()
                    .map(|v| json!([v]))
                    .unwrap_or_else(|| json!([]));
                let (perm_id, rx, deadline) = self
                    .permissions
                    .request_permission_details(
                        &self.session_id,
                        &self.call_id,
                        tool,
                        resources,
                        tool_permission_preview(&args),
                    )
                    .map_err(|_| {
                        ToolsError::PermissionDenied(
                            "PERMISSION_DENIED: failed to open permission request".to_owned(),
                        )
                    })?;

                let rpc_async_cancel = CancellationToken::new();
                let hook_id = cancel.as_ref().and_then(|c| {
                    let ac = rpc_async_cancel.clone();
                    c.register_abort_hook(move || ac.cancel())
                });
                let _hook_guard = RpcCancelHookGuard {
                    cancel: cancel.clone(),
                    hook_id,
                };

                let permissions = Arc::clone(&self.permissions);
                let async_cancel = self.async_cancel.clone();
                let decision = self.tokio_handle.block_on(async move {
                    tokio::select! {
                        _ = async_cancel.cancelled() => {
                            permissions.resolve_cancelled(&perm_id);
                            Err(ToolsError::Cancelled(
                                "CANCELLED: tool call cancelled while awaiting permission".to_owned(),
                            ))
                        }
                        _ = rpc_async_cancel.cancelled() => {
                            permissions.resolve_cancelled(&perm_id);
                            Err(ToolsError::Cancelled(
                                "CANCELLED: run_code call timed out or cancelled while awaiting permission".to_owned(),
                            ))
                        }
                        _ = permissions.wait_until_deadline(deadline) => {
                            permissions.resolve_timeout(&perm_id);
                            Ok(PermissionDecisionKind::Reject)
                        }
                        res = rx => Ok(res.unwrap_or(PermissionDecisionKind::Reject)),
                    }
                })?;

                if decision == PermissionDecisionKind::Reject {
                    return Err(ToolsError::PermissionDenied(format!(
                        "PERMISSION_DENIED: '{tool}' was not approved"
                    )));
                }
            }
        }

        if self.async_cancel.is_cancelled()
            || cancel.as_ref().is_some_and(CancelToken::is_cancelled)
        {
            return Err(ToolsError::Cancelled(
                "CANCELLED: run_code call expired or cancelled before gateway execution".to_owned(),
            ));
        }

        let recorded_args = args.clone();
        let result = {
            let mut gw = self.gateway.lock().expect("gateway");
            let feat = gw.features().clone();
            gw.call_tool_with_images(tool, args, cancel)
                .map(|(value, images)| {
                    self.images.extend(images);
                    if (feat.pytest_summary || feat.trace_bundling)
                        && matches!(tool, "bash" | "h.bash" | "verify_targets" | "h.verify_targets")
                    {
                        harness_tools::project_tool_result_with_context(
                            tool,
                            &value,
                            &feat,
                            Some(gw.workspace_root()),
                        )
                        .into_owned()
                    } else {
                        value
                    }
                })
        };
        let signal = gateway_slump_signal(tool, result.as_ref());
        if let Some(signal) = signal {
            self.slump_outcomes.push(Some(signal));
            self.tracked_op_succeeded = false;
        }
        let val = result?;
        // h.read 已成功返回，才计入本回合的读取观察。
        // Count h.read only after it returned successfully.
        self.observations
            .record_read_tool_call(tool, &recorded_args);
        if is_mutating_tool(tool) {
            let bash_aborted = matches!(tool, "bash" | "h.bash") && val["status"] != "succeeded";
            if !bash_aborted && gateway_slump_signal(tool, Ok(&val)).is_none() {
                self.slump_outcomes.push(None);
                self.tracked_op_succeeded = true;
            }
        }
        Ok(val)
    }
}

pub(super) fn format_run_code_failure_json(
    err: &RunCodeErrorInfo,
    logs: &[String],
    report: Option<&BatchReport>,
) -> String {
    let mut err_obj = serde_json::Map::new();
    err_obj.insert("code".to_owned(), json!(err.code));
    err_obj.insert("message".to_owned(), json!(err.message));
    if let Some(detail) = &err.detail {
        if !detail.is_null() {
            err_obj.insert("detail".to_owned(), detail.clone());
        }
    }
    if let Some(stack) = &err.stack {
        err_obj.insert("stack".to_owned(), json!(stack));
    }

    let mut out_obj = serde_json::Map::new();
    out_obj.insert("ok".to_owned(), Value::Bool(false));
    out_obj.insert("error".to_owned(), Value::Object(err_obj));
    if !logs.is_empty() {
        out_obj.insert("logs".to_owned(), json!(logs));
    }
    if let Some(report) = report {
        if !report.changes.is_empty() {
            out_obj.insert("applied_changes".to_owned(), json!(report.changes));
            out_obj.insert("applied_writes_retained".to_owned(), Value::Bool(true));
            out_obj.insert(
                "note".to_owned(),
                json!(format!(
                    "{} file write(s) in this batch remain applied on disk and were not rolled back.",
                    report.changes.len()
                )),
            );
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
    }
    serde_json::to_string(&Value::Object(out_obj)).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": { "code": err.code, "message": err.message }
        })
        .to_string()
    })
}

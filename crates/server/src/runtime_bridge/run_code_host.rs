//! Bridge between the run_code runner and per-session tools.

use super::*;
use permissions::{ApprovalPolicy, Gate};

mod abort;
mod output;
mod receipt;
mod summary;
#[cfg(test)]
mod tests;

pub(super) use abort::AbortHook;
pub(super) use output::{
    annotate_log_truncation, cap_model_output, dedup_preflight_diagnostics, format_run_code_failure_json,
    model_view_applied_changes, model_view_run_code_logs, output_cap,
};
pub(super) use summary::{
    add_changed_files, command_fingerprint, extract_read_hot_file, read_fingerprint, upsert_hot_file_in_batch,
    HSummary, HSummaryTracker,
};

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
    fn call_tool(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
    ) -> std::result::Result<Value, ToolsError> {
        self.call_tool_with_keeper(tool, args, cancel, None)
    }
}

impl SessionRunCodeHost {
    pub(super) fn call_tool_with_keeper(
        &mut self,
        tool: &str,
        mut args: Value,
        cancel: Option<CancelToken>,
        keeper: Option<&keeper_run_code::KeeperCallback<'_>>,
    ) -> std::result::Result<Value, ToolsError> {
        let canonical = tool.strip_prefix("h.").unwrap_or(tool);
        let meta = HSummaryTracker::extract_meta(canonical, &args);
        if let Some(obj) = args.as_object_mut() {
            obj.remove("_object_overload");
        }
        if tool == "h.read_many" {
            let batch = self.call_tool_inner(tool, args.clone(), cancel, keeper);
            if let Ok(Value::Array(items)) = batch {
                // Keep observations, hot files, dedup and progress on the serial host, in order.
                // No read is credited when the whole callback failed or was cancelled.
                let mut results = Vec::with_capacity(items.len());
                for (i, value) in items.into_iter().enumerate() {
                    let input = &args["reads"][i];
                    let value = self.observe_callback("h.read", input, Ok(value))?;
                    self.h_summary.record_call("read", &HSummaryTracker::extract_meta("read", input), Ok(&value));
                    results.push(value);
                }
                return Ok(Value::Array(results));
            }
            self.h_summary.record_call(canonical, &meta, batch.as_ref());
            return batch;
        }
        if canonical == "bash" {
            self.h_summary.note_shell_json(&args);
        }
        let written = if canonical == "write" {
            // Resolve the handle first: approval, journal and audit must all see the real content.
            if let Err(err) = self.resolve_kept_write(&mut args) {
                self.h_summary.record_call(canonical, &meta, Err(&err));
                return Err(err);
            }
            args["path"].as_str().zip(args["content"].as_str()).map(|(p, c)| (p.to_owned(), c.to_owned()))
        } else {
            None
        };
        let mut res = self.call_tool_inner(tool, args, cancel, keeper);
        if let (Some((path, content)), Err(ToolsError::Rejection(rejection))) = (written, &mut res) {
            if rejection.code == harness_types::RejectionCode::StaleRevision {
                self.offer_kept_write(rejection, &path, &content);
            }
        }
        self.h_summary.record_call(canonical, &meta, res.as_ref());
        res
    }

    fn resolve_kept_write(&self, args: &mut Value) -> std::result::Result<(), ToolsError> {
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

    /// 覆盖检查不放松：只省去重发内容，写入时仍要对上当前版本。
    /// The overwrite check stays: this only saves resending; the write must still match the current revision.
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
}

impl SessionRunCodeHost {
    fn call_tool_inner(
        &mut self,
        tool: &str,
        args: Value,
        cancel: Option<CancelToken>,
        keeper: Option<&keeper_run_code::KeeperCallback<'_>>,
    ) -> std::result::Result<Value, ToolsError> {
        if self.async_cancel.is_cancelled() || cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled("CANCELLED: run_code call already cancelled or timed out".to_owned()));
        }

        // read_many is private to run_code and can only issue ordinary checked reads.
        let name = if tool == "h.read_many" { "read" } else { tool.strip_prefix("h.").unwrap_or(tool) };
        if name == "history" {
            return workbench::history_tool_from_store(&self.store, &self.session_id, &args);
        }
        if name == "ledger" {
            return workbench::ledger_tool_from_store(
                &self.store,
                self.permissions.dispatcher(),
                &self.session_id,
                &args,
                self.readonly_tool_access.is_some(),
            );
        }
        if let Some(allow_session_logs) = self.readonly_tool_access {
            if !harness_types::features::readonly_tool_allowed(name, allow_session_logs) {
                return Err(ToolsError::PermissionDenied(format!(
                    "PERMISSION_DENIED: '{tool}' is not available in a readonly session"
                )));
            }
        }
        if tool == "h.read_many" {
            let root = self.gateway.lock().expect("gateway").workspace_root().to_owned();
            let values = if let Some(k) = keeper {
                k.scan(self, cancel.as_ref().unwrap(), |token| harness_tools::read_many(&root, &args, Some(&token)))?
            } else {
                harness_tools::read_many(&root, &args, cancel.as_ref())?
            };
            if self.async_cancel.is_cancelled() {
                return Err(ToolsError::Cancelled("CANCELLED: read_many".into()));
            }
            return Ok(values);
        }
        if name == "subagent_wait" {
            let runner =
                self.child_runner.as_ref().ok_or_else(|| ToolsError::PermissionDenied("subagents disabled".into()))?;
            let mut input = args;
            input["action"] = json!("wait");
            let wait = self.async_cancel.child_token();
            let _hook = AbortHook::cancels(cancel.as_ref(), &wait);
            let (value, changes) = self
                .tokio_handle
                .block_on(runner.child_results(&input, &wait, keeper.map(|k| (k, &*self))))
                .map_err(ToolsError::InvalidArgument)?;
            self.h_summary.child_changes += changes;
            return Ok(value);
        }
        if name == "session_logs" {
            if self.readonly_tool_access != Some(true) {
                return Err(ToolsError::PermissionDenied(
                    "PERMISSION_DENIED: session_logs is not enabled for this session".to_owned(),
                ));
            }
            return Ok(session_logs_result(&self.store, &self.session_id, &args)?);
        }
        if name == "evidence_slice" {
            let gw = self.gateway.lock().expect("gateway");
            return gw.evidence_slice_from_args_with_caller(Some(&self.session_id), &args, "ptc");
        }
        if matches!(tool, "browser" | "h.browser") {
            if let Some(execution) = &self.job_execution {
                execution.block_steer();
                if execution.was_steered() {
                    return Err(ToolsError::PermissionDenied(
                        "PERMISSION_DENIED: a steered job cannot enter the browser approval flow".into(),
                    ));
                }
            }
            return browser::call_sync(self, args, cancel, keeper);
        }
        if matches!(tool, "bash" | "h.bash") {
            if args.get("background").is_some_and(|value| value != false) || args.get("foreground_wait_ms").is_some() {
                return Err(ToolsError::InvalidArgument("Nested h.bash cannot use background or foreground_wait_ms; omit both options and split longer work into shorter foreground calls".to_owned()));
            }
            harness_tools::BashCall::parse(&args)?;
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

        let execution = self.job_execution.as_ref();
        // 改动类调用进行期间，插话不能把脚本转后台。bash 只护到审批结束：命令本身正是插话要带走的。
        // A steer cannot hand the script off in the middle of a mutating call. bash is fenced
        // through its approval only, because its command is what a steer hands off.
        let mut steer_fence = if is_mutating_tool(tool) { execution.map(|e| e.protect_from_steer()) } else { None };
        if let Some(execution) = execution {
            // 转后台的脚本不能再申请审批。只有全部免审批时，改过东西的脚本才照样可转；
            // 否则它留在前台把活做完，不会因为后面某一步要审批而停在半截。
            // A detached script cannot ask for approval. Only where nothing needs approval does a
            // script that has changed something stay steerable; otherwise it keeps the foreground
            // and finishes, instead of stopping halfway at a later step that would have to ask.
            let unapproved_when_detached = self.pinned_policy.as_deref() == Some("auto_approve");
            if is_mutating_tool(tool) && name != "bash" && !unapproved_when_detached {
                execution.block_steer();
            }
        }
        if is_mutating_tool(tool) && !keeper.is_some_and(|k| k.already_launched()) {
            let detached = execution.is_some_and(|e| e.was_steered());
            let action = canonical_permission_action(tool);
            let ws_root = self.gateway.lock().expect("gateway").workspace_root().to_owned();
            let resources = permissions::approval_resources(tool, &args, Some(&ws_root));
            let policy = if detached {
                self.pinned_policy.as_deref().map_or(ApprovalPolicy::DenyUnapproved, ApprovalPolicy::from)
            } else {
                ApprovalPolicy::from(self.policy.lock().expect("policy").as_str())
            };
            let gate = if keeper.is_some_and(|k| k.resuming_approval(tool)) {
                Gate::Ask
            } else {
                policy.gate(is_file_write_tool(tool), || {
                    let names = [tool, action];
                    !detached && self.permissions.always_allows(&self.permission_session, &names, &resources)
                })
            };
            if gate != Gate::Allow {
                if detached {
                    return Err(ToolsError::PermissionDenied(
                        "PERMISSION_DENIED: a steered job cannot acquire new foreground approval".into(),
                    ));
                }
                if gate == Gate::Deny {
                    return Err(ToolsError::PermissionDenied(permissions::denied(tool)));
                }

                // Not a child of the script's token: the message tells which of the two ended the wait.
                let rpc_async_cancel = CancellationToken::new();
                let _hook = AbortHook::cancels(cancel.as_ref(), &rpc_async_cancel);

                let decision = if let Some(k) = keeper {
                    self.tokio_handle.block_on(k.permission(
                        self,
                        tool,
                        resources,
                        tool_permission_preview(&ws_root, tool, &args),
                        &self.async_cancel,
                        Some(&rpc_async_cancel),
                    ))?
                } else {
                    let (perm_id, rx, deadline) = self
                        .permissions
                        .request_permission_details(
                            &self.permission_session,
                            &self.call_id,
                            tool,
                            resources,
                            tool_permission_preview(&ws_root, tool, &args),
                        )
                        .map_err(|_| {
                            ToolsError::PermissionDenied(
                                "PERMISSION_DENIED: failed to open permission request".to_owned(),
                            )
                        })?;
                    let permissions = Arc::clone(&self.permissions);
                    let async_cancel = self.async_cancel.clone();
                    self.tokio_handle.block_on(async move {
                        permissions
                            .await_decision(&perm_id, rx, deadline, &async_cancel, Some(&rpc_async_cancel))
                            .await
                            .map_err(|extra| {
                                ToolsError::Cancelled(if extra {
                                    "CANCELLED: run_code call timed out or cancelled while awaiting permission"
                                        .to_owned()
                                } else {
                                    "CANCELLED: tool call cancelled while awaiting permission".to_owned()
                                })
                            })
                    })?
                };

                if decision == PermissionDecisionKind::Reject {
                    return Err(ToolsError::PermissionDenied(format!("PERMISSION_DENIED: '{tool}' was not approved")));
                }
            }
        }

        if self.async_cancel.is_cancelled() || cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled(
                "CANCELLED: run_code call expired or cancelled before gateway execution".to_owned(),
            ));
        }

        if name == "bash" {
            steer_fence = None;
        }
        if name == "image_gen" {
            let root = self.gateway.lock().expect("gateway").workspace_root().to_owned();
            let wait = self.async_cancel.child_token();
            let _hook = AbortHook::cancels(cancel.as_ref(), &wait);
            let result =
                self.tokio_handle.block_on(image_gen::generate(&root, self.chatgpt.as_deref(), &args, &wait))?;
            if let Some(job) = &self.h_summary.receipt_job {
                job.record_write()?;
            }
            return Ok(result);
        }
        if name == "makefun_deliver" {
            // Now gated by standard permission checks above (no P0 bypass).
            let repo = makefun_deliver::repo_arg(&args)?;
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
            let token = cancel.clone();
            let async_cancel = self.async_cancel.clone();
            let cancelled =
                move || async_cancel.is_cancelled() || token.as_ref().is_some_and(CancelToken::is_cancelled);
            let result = makefun_deliver::deliver(&args, &cfg, &cancelled)?;
            if result.get("session_notice").is_some() {
                let slug = args["competition"].as_str().unwrap_or("?");
                let log = result["log"].as_str().unwrap_or("?");
                makefun_deliver::record_failure(
                    &self.store,
                    &format!("makefun_deliver {slug}: 会话记录检查未通过，详见日志 {log}"),
                );
            }
            return Ok(result);
        }
        let recorded_args = args.clone();
        let result = {
            let (feat, root, result) = if matches!(tool, "bash" | "h.bash") {
                let mut args = args;
                // A managed program can keep running after promotion; don't give its
                // shell a separate 30-second default. Honor explicit shell timeouts.
                if let Some(timeout_ms) = self.managed_timeout_ms {
                    if args.is_object() && args["timeout_ms"].is_null() {
                        args["timeout_ms"] = json!(timeout_ms);
                    }
                }
                if let Some(bash) = keeper {
                    let result = bash.run(self, args, cancel.as_ref().unwrap());
                    return self.observe_callback(tool, &recorded_args, result);
                }
                let (feat, root, execute) = {
                    let gw = self.gateway.lock().expect("gateway");
                    (gw.features().clone(), gw.workspace_root().to_owned(), gw.prepare_bash_call(args, cancel)?)
                };
                let result = team_receipts::bash(self.h_summary.receipt_job.as_ref(), &root, &recorded_args, execute)
                    .and_then(|mut output| {
                        self.gateway.lock().expect("gateway").finish_bash(&mut output);
                        Ok((serde_json::to_value(output)?, Vec::new()))
                    });
                (feat, root, result)
            } else if let Some(k) = keeper.filter(|_| matches!(name, "read" | "grep" | "glob")) {
                let result = k.scan(self, cancel.as_ref().unwrap(), |token| {
                    self.gateway.lock().unwrap().call_tool_with_images(tool, args.clone(), Some(token))
                });
                let gw = self.gateway.lock().unwrap();
                (gw.features().clone(), gw.workspace_root().to_owned(), result)
            } else if let Some(k) = keeper.filter(|_| name == "daemon_start") {
                let result = k.daemon_start(self, args, cancel);
                return self.observe_callback(tool, &recorded_args, result);
            } else if matches!(
                tool.strip_prefix("h.").unwrap_or(tool),
                "grep" | "glob" | "daemon_start" | "daemon_stop" | "daemon_logs"
            ) {
                let (feat, root, execute) = {
                    let gw = self.gateway.lock().expect("gateway");
                    (gw.features().clone(), gw.workspace_root().to_owned(), gw.independent_call(tool, args, cancel))
                };
                (feat, root, execute().map(|val| (val, Vec::new())))
            } else if matches!(tool, "verify_targets" | "h.verify_targets") {
                let (feat, root) = {
                    let gw = self.gateway.lock().expect("gateway");
                    (gw.features().clone(), gw.workspace_root().to_owned())
                };
                let result =
                    team_receipts::exact_verify(self.h_summary.receipt_job.as_ref(), &root, &recorded_args, || {
                        let res = if let Some(k) = keeper {
                            k.verify(self, &args, cancel.as_ref().unwrap())?
                        } else {
                            ToolGateway::verify_targets_shared(&self.gateway, &args, cancel)?
                        };
                        Ok((serde_json::to_value(res)?, Vec::new()))
                    });
                (feat, root, result)
            } else {
                let mut gw = self.gateway.lock().expect("gateway");
                let result = gw.call_tool_with_images(tool, args, cancel);
                // Record the successful inner edit before allowing the next h.* call.
                // run_code's JS value and end-of-batch report lose this ordering.
                if let Some(job) = &self.h_summary.receipt_job {
                    match &result {
                        Ok((value, _)) => {
                            if is_file_write_tool(tool)
                                && value["after_blake3"].as_str().is_some()
                                && value["after_blake3"] != value["before_blake3"]
                            {
                                job.record_write()?;
                            }
                            if tool == "h.apply_patch"
                                && value
                                    .as_array()
                                    .is_some_and(|files| files.iter().any(|f| f["after_blake3"] != f["before_blake3"]))
                            {
                                job.record_write()?;
                            }
                        }
                        Err(err) if tool == "h.apply_patch" => {
                            let partial_applied = err
                                .rejection_detail()
                                .and_then(|d| d.get("applied"))
                                .and_then(Value::as_array)
                                .is_some_and(|arr| !arr.is_empty());
                            if partial_applied {
                                job.record_write()?;
                            }
                        }
                        Err(_) => {}
                    }
                }
                (gw.features().clone(), gw.workspace_root().to_owned(), result)
            };
            result.map(|(value, images)| {
                self.images.extend(images);
                if feat.compact_edit_ack && is_file_write_tool(tool) {
                    harness_tools::project_file_mutation_ack(tool, &value).into_owned()
                } else if (feat.trace_bundling || feat.receipt_facts)
                    && matches!(tool, "bash" | "h.bash" | "verify_targets" | "h.verify_targets")
                {
                    harness_tools::project_tool_result_js_additive(tool, &value, &feat, Some(&root)).into_owned()
                } else {
                    value
                }
            })
        };
        drop(steer_fence);
        self.observe_callback(tool, &recorded_args, result)
    }

    fn observe_callback(
        &mut self,
        tool: &str,
        recorded_args: &Value,
        result: std::result::Result<Value, ToolsError>,
    ) -> std::result::Result<Value, ToolsError> {
        let signal = gateway_slump_signal(tool, result.as_ref());
        if let Some(signal) = signal {
            self.slump_outcomes.push(Some(signal));
            self.tracked_op_succeeded = false;
        }
        let val = result?;
        // h.read 已成功返回，才计入本回合的读取观察。
        // Count h.read only after it returned successfully.
        if !self.job_execution.as_ref().is_some_and(|e| e.was_steered()) {
            self.observations.record_read_tool_call(tool, recorded_args);
        }
        if is_mutating_tool(tool) {
            let bash_aborted = matches!(tool, "bash" | "h.bash") && val["status"] != "succeeded";
            if !bash_aborted && gateway_slump_signal(tool, Ok(&val)).is_none() {
                self.slump_outcomes.push(None);
                self.tracked_op_succeeded = true;
            }
        }
        Ok(val)
    }
    pub(super) fn finish_keeper_bash(
        &self,
        mut output: harness_tools::BashResult,
        tool: &str,
    ) -> std::result::Result<Value, ToolsError> {
        let gateway = self.gateway.lock().unwrap();
        gateway.finish_bash(&mut output);
        let value = serde_json::to_value(output)?;
        let features = gateway.features();
        Ok(if features.trace_bundling || features.receipt_facts {
            harness_tools::project_tool_result_js_additive(tool, &value, features, Some(gateway.workspace_root()))
                .into_owned()
        } else {
            value
        })
    }

    pub(super) fn observe_resumed_bash(
        &mut self,
        tool: &str,
        args: &Value,
        result: std::result::Result<Value, ToolsError>,
    ) -> std::result::Result<Value, ToolsError> {
        let result = self.observe_callback(tool, args, result);
        self.h_summary.record_call("bash", &HSummaryTracker::extract_meta("bash", args), result.as_ref());
        result
    }
}

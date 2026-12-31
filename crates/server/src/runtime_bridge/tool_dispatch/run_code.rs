//! The `run_code` tool: a script in the session's resident Node process, or in a process of the keeper.

use super::*;
use harness_tools::run_code::{encode_tools_error_info, RunCodeErrorInfo, RunCodeExecOutcome};

/// The arguments of a `run_code` call.
pub(in crate::runtime_bridge) struct Script {
    pub code: String,
    /// `None` means the default. So does 0, which some models send.
    pub timeout_ms: Option<u64>,
    /// How many characters of its result the model gets.
    pub output_cap: usize,
    /// The script asked to fold the turn when all of its changes pass the checks.
    pub squash: bool,
    pub hint: Option<harness_runtime::SoftGateHint>,
}

/// A script that ran, whether it succeeded or not, and everything it did on the way.
pub(in crate::runtime_bridge) struct ScriptRun {
    pub outcome: std::result::Result<RunCodeExecOutcome, ToolsError>,
    pub report: BatchReport,
    pub tracked_op_succeeded: bool,
    pub slump_outcomes: Vec<Option<harness_runtime::SlumpSignal>>,
    pub images: Vec<harness_types::ToolImage>,
    pub h_summary: run_code_host::HSummaryTracker,
    pub hot_files: Vec<harness_context::HotFileEntry>,
}

/// `Err` when there is no run to report: the batch could not begin or commit, or its thread died.
pub(in crate::runtime_bridge) type RunCodeWorkerResult = std::result::Result<ScriptRun, ToolsError>;

pub(in crate::runtime_bridge) fn timed_out(outcome: &std::result::Result<RunCodeExecOutcome, ToolsError>) -> bool {
    match outcome {
        Ok(outcome) => outcome.error.as_ref().is_some_and(|error| error.code == "TIMEOUT"),
        Err(ToolsError::RunCode { code, .. }) => code == "TIMEOUT",
        Err(_) => false,
    }
}

/// How long a script may run when it does not say so.
pub(in crate::runtime_bridge) fn default_timeout() -> Duration {
    RunCodeConfig::default().default_timeout
}

type Turn = tokio::sync::OwnedMutexGuard<()>;

impl ToolCall {
    pub(super) async fn run_code(self: &Arc<Self>) -> CallResult {
        let Some(code) = self.input["code"].as_str() else {
            return Err(self.fail("INVALID_ARGUMENT: run_code requires a 'code' string"));
        };
        if crate::text_picture::is_program_note(code) {
            return Err(self.fail(crate::text_picture::NOT_A_PROGRAM));
        }
        let hint = self.soft_gate(true)?;
        let runner = &self.runner;
        let script = Script {
            code: code.to_owned(),
            timeout_ms: self.input["timeout_ms"].as_u64().filter(|ms| *ms > 0),
            output_cap: run_code_host::output_cap(&self.input),
            squash: runner.readonly_tool_access.is_none() && self.input["squash_transaction"] == true,
            hint,
        };
        if let Some(job) = &self.job {
            if let Some(keeper) = runner.jobs.keeper_for_run_code(&job.id) {
                return Ok(runner.start_keeper_run_code(keeper, job, self, script).await);
            }
        }
        let (lane, slot) = self.wait_for_lane(script.timeout_ms).await?;
        let mut slot = Some(slot);
        let _foreground = self.job.as_ref().and_then(|job| slot.take().map(|slot| job.execution.hold_slot(slot)));
        if let Some(job) = &self.job {
            if let Some(keeper) = runner.jobs.keeper_for_promotable_run_code(&job.id) {
                // Keep the foreground slot until promotion or completion. This VM has its own batch and never needs
                // the lane of the resident process.
                drop(lane);
                return Ok(runner.start_keeper_run_code(keeper, job, self, script).await);
            }
        }
        let token = self.cancel_token(false);
        let work = self.start_resident(&script, token.clone());
        let joined = self.join(&token, work).await;
        let Script { output_cap, squash, hint, .. } = script;
        Ok(runner.finish_run_code_tool(&self.id, output_cap, squash, &self.features, hint, joined))
    }

    /// Only the resident process shares the session's batch of changes. Both waits use up one budget, and the write
    /// slot is never taken first.
    async fn wait_for_lane(&self, timeout_ms: Option<u64>) -> CallResult<(Turn, Turn)> {
        let (runner, owner) = (&self.runner, self.lane_owner());
        let queue = self.job.as_ref().map(|job| job.queue.clone()).unwrap_or_default();
        let budget = timeout_ms.map_or_else(default_timeout, Duration::from_millis);
        let acquire = async {
            let lane = runner.script_lane.lock(&owner, Some(&queue)).await;
            let slot = runner.execution_slot.lock(&owner, Some(&queue)).await;
            (lane, slot)
        };
        let turns = self.queued(async {
            tokio::select! { biased;
                turns = tokio::time::timeout(budget, acquire) => turns.ok(),
                _ = queue.promotion_failed.cancelled() => None,
            }
        });
        turns.await?.ok_or_else(|| {
            let blocker = queue.blocker().unwrap_or_else(|| "unknown owner".to_owned());
            if let Some(job) = &self.job {
                *job.exec_status.lock().unwrap() = Some((harness_tools::ExecStatus::TimedOut, None));
            }
            self.fail(format!("TIMEOUT: run_code waiting for script lane or execution slot; blocked by {blocker}"))
        })
    }

    /// Runs the script on a blocking thread, with all of its changes in one batch.
    fn start_resident(
        self: &Arc<Self>,
        script: &Script,
        cancel: CancelToken,
    ) -> tokio::task::JoinHandle<RunCodeWorkerResult> {
        let runner = &self.runner;
        let (code, timeout_ms, squash) = (script.code.clone(), script.timeout_ms, script.squash);
        let origin = self.job.as_ref().map(|job| (job.id.clone(), job.origin.clone()));
        let mut host = SessionRunCodeHost {
            child_runner: runner.child_wait_runner(self.features.enable_subagents),
            chatgpt: runner.chatgpt_accounts(),
            web: runner.web_accounts(),
            jobs: runner.bridge_job_registry(),
            readonly_tool_access: runner.readonly_tool_access,
            managed_timeout_ms: origin.as_ref().and(timeout_ms),
            images: Vec::new(),
            session_id: runner.session_id.clone(),
            permission_session: runner.permission_session().to_owned(),
            call_id: self.id.as_str().to_owned(),
            policy: Arc::clone(&runner.policy_id),
            job_execution: self.job.as_ref().map(|job| job.execution.clone()),
            pinned_policy: self.job.as_ref().map(|_| self.policy.clone()),
            permissions: Arc::clone(&runner.permissions),
            gateway: Arc::clone(&runner.gateway),
            browser: runner.browser.clone(),
            store: runner.store.clone(),
            window_server: runner.window_server.clone(),
            tokio_handle: tokio::runtime::Handle::current(),
            async_cancel: self.cancel.clone(),
            tracked_op_succeeded: false,
            slump_outcomes: Vec::new(),
            observations: runner.observations.clone(),
            h_summary: run_code_host::HSummaryTracker::with_team_job(runner.receipt_job()),
        };
        let call = self.clone();
        tokio::task::spawn_blocking(move || {
            // The lock covers the whole batch, not just the exchange with Node. Never hold the gateway lock while
            // waiting for Node or for a call of the script.
            let mut node = call.runner.run_code_runner.lock().expect("run_code_runner");
            let gateway = || call.runner.gateway.lock().expect("gateway");
            {
                let mut options = BatchOptions::with_two_tier();
                options.squash_transaction = squash;
                let mut gateway = gateway();
                gateway.set_features(call.features.clone());
                gateway.begin_batch_with_origin(options, origin)?;
            }
            let outcome = node.exec(call.id.as_str(), &code, timeout_ms, Some(cancel), &mut host);
            if let Some(job) = call.job.as_ref().filter(|_| timed_out(&outcome)) {
                *job.exec_status.lock().unwrap() = Some((harness_tools::ExecStatus::TimedOut, None));
            }
            let committed = gateway().commit_batch();
            let mut report = committed.inspect_err(|_| {
                let _ = gateway().rollback_batch();
            })?;
            let root = gateway().workspace_root().to_owned();
            host.h_summary.add_shell_json_diagnostics(&root, &mut report);
            let mut hot_files = host.h_summary.take_hot_files();
            run_code_host::add_changed_files(&mut hot_files, &report);
            Ok(ScriptRun {
                outcome,
                report,
                tracked_op_succeeded: host.tracked_op_succeeded,
                slump_outcomes: host.slump_outcomes,
                images: host.images,
                h_summary: host.h_summary,
                hot_files,
            })
        })
    }
}

impl SessionToolRunner {
    /// Closes the card of a script and builds what the model reads.
    pub(in crate::runtime_bridge) fn finish_run_code_tool(
        &self,
        call: &CallId,
        output_cap: usize,
        squash: bool,
        features: &HarnessFeatures,
        hint: Option<harness_runtime::SoftGateHint>,
        joined: RunCodeWorkerResult,
    ) -> ToolExecResult {
        let card = |state: &str, details: Value| self.tool_card(call, "run_code", "exec", state, details);
        let run = match joined {
            Ok(run) => run,
            Err(error) => {
                let error = encode_tools_error_info(&error);
                card("failed", json!({"error": format!("{}: {}", error.code, error.message)}));
                let output = format_run_code_failure_json(&error, &[], None, features.compact_edit_ack);
                return failed(self.behavior_gate_postprocess_run_code(features, 0, None, hint, output));
            }
        };
        let ScriptRun { outcome, report, mut h_summary, .. } = run;
        h_summary.record_batch(&report);
        let applied_file_changes = report.changes.len() + h_summary.child_changes;
        let changes_noted = h_summary.noted;
        let effective_changes = report.changes.iter().filter(|change| !change.is_unchanged()).count();
        let preflight_status = self.record_preflight(call, report.preflight.as_ref());
        let logs: &[String] = outcome.as_ref().map_or(&[], |outcome| &outcome.logs);
        let summary = h_summary.finish(logs, outcome.as_ref().ok().map(|outcome| &outcome.value));
        let annotate = |details: &mut Value| {
            if let Ok(o) = &outcome {
                run_code_host::annotate_log_truncation(
                    details,
                    o.logs_truncated,
                    o.dropped_log_calls,
                    o.dropped_error_calls,
                );
            }
        };
        let model_logs = match &outcome {
            Ok(o) => run_code_host::model_view_run_code_logs(
                &o.logs,
                features,
                o.logs_truncated,
                o.dropped_log_calls,
                o.dropped_error_calls,
            ),
            Err(_) => std::borrow::Cow::Borrowed(&[][..]),
        };
        let ok = outcome.as_ref().is_ok_and(|outcome| outcome.ok);
        let mut output = if ok {
            let mut result = serde_json::Map::new();
            result.insert("ok".to_owned(), Value::Bool(true));
            summary.attach_receipt(&mut result);
            result.insert("value".to_owned(), outcome.as_ref().map(|o| o.value.clone()).unwrap_or_default());
            if !logs.is_empty() {
                result.insert("logs".to_owned(), json!(logs));
            }
            if !report.changes.is_empty() {
                result.insert("applied_changes".to_owned(), json!(report.changes));
            }
            if let Some(preflight) = &report.preflight {
                result.insert("preflight".to_owned(), json!(preflight));
            }
            if !report.diagnostics.is_empty() {
                result.insert("diagnostics".to_owned(), json!(report.diagnostics));
            }
            let rejected = harness_types::RejectionCode::PreflightFailedNoSquash;
            if report.rejection_code == Some(rejected) {
                result.insert("rejection_code".to_owned(), json!(rejected.code_name()));
            }
            let mut result = Value::Object(result);
            let full = serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_owned());
            let (shown, cut) = card_output(&full);
            let display = tool_display::build_tool_display("run_code", &result);
            let mut details =
                json!({"output": shown, "output_truncated": cut, "display": display, "h_summary": summary});
            annotate(&mut details);
            card("completed", details);
            // The card keeps everything. The model gets a compact list of changes and logs without repeats.
            let shorter_logs = matches!(model_logs, std::borrow::Cow::Owned(_));
            if report.changes.is_empty() && report.diagnostics.is_empty() && !shorter_logs {
                full
            } else {
                if let Some(result) = result.as_object_mut() {
                    run_code_host::dedup_preflight_diagnostics(result);
                }
                if !report.changes.is_empty() {
                    result["applied_changes"] =
                        run_code_host::model_view_applied_changes(&report.changes, features.compact_edit_ack);
                }
                if shorter_logs {
                    result["logs"] = json!(model_logs);
                }
                serde_json::to_string(&result).unwrap_or(full)
            }
        } else {
            let error = match &outcome {
                Ok(outcome) => outcome.error.clone().unwrap_or(RunCodeErrorInfo {
                    code: "EXEC_ERROR".to_owned(),
                    message: "run_code execution failed".to_owned(),
                    stack: None,
                    detail: None,
                }),
                Err(error) => encode_tools_error_info(error),
            };
            let mut details = json!({"error": format!("{}: {}", error.code, error.message), "h_summary": summary});
            annotate(&mut details);
            card("failed", details);
            format_run_code_failure_json(&error, &model_logs, Some((&report, &summary)), features.compact_edit_ack)
        };
        if outcome.is_ok() {
            output = run_code_host::cap_model_output(&self.store, &self.session_id, output, output_cap);
        }
        ToolExecResult {
            images: run.images,
            is_error: !ok,
            applied_file_changes,
            squash_requested: ok && squash && report.squash_allowed,
            tracked_op_succeeded: ok && run.tracked_op_succeeded,
            preflight_status,
            slump_outcomes: run.slump_outcomes,
            hot_files: if self.is_subagent { Vec::new() } else { run.hot_files },
            changes_noted,
            ..ToolExecResult::ok_readonly(self.behavior_gate_postprocess_run_code(
                features,
                effective_changes,
                Some(&summary),
                hint,
                output,
            ))
        }
    }
}

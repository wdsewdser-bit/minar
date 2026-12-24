//! Bridge between the run_code runner and per-session tools.

use super::*;
use permissions::{ApprovalPolicy, Gate};

mod receipt;

impl Drop for RpcCancelHookGuard {
    fn drop(&mut self) {
        if let (Some(c), Some(id)) = (self.cancel.as_ref(), self.hook_id.take()) {
            c.unregister_abort_hook(id);
        }
    }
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

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct GrepSummary {
    pub calls: usize,
    pub context_lines_calls: usize,
    pub rev_short_calls: usize,
    pub before_calls: usize,
    pub after_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct EditSummary {
    pub calls: usize,
    pub multi_hunk_calls: usize,
    pub total_hunks: usize,
    pub expected_rev_calls: usize,
    pub object_overload_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct WriteSummary {
    pub calls: usize,
    pub cas_calls: usize,
    pub force_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ReadSummary {
    pub calls: usize,
    pub ranged_calls: usize,
    pub whole_file_calls: usize,
    pub large_whole_file_calls: usize,
    pub outline_calls: usize,
    pub overlap_calls: usize,
    pub total_lines_read: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct HSummary {
    // Host-private progress data, never included in model output or tool.state.
    #[serde(skip)]
    pub read_fingerprints: Vec<String>,
    pub total_calls: usize,
    pub by_tool: BTreeMap<String, usize>,
    pub error_count: usize,
    pub error_codes: BTreeMap<String, usize>,
    pub grep: GrepSummary,
    pub edit: EditSummary,
    pub write: WriteSummary,
    pub read: ReadSummary,
    pub logs_bytes: usize,
    pub value_bytes: usize,
    // Older keeper snapshots have no command records. Never reconstruct from JS output.
    #[serde(default, skip_serializing_if = "receipt::Receipt::is_empty")]
    receipt: receipt::Receipt,
}

impl HSummary {
    pub(super) fn attach_receipt(&self, out: &mut serde_json::Map<String, Value>) {
        if !self.receipt.is_empty() {
            out.insert("receipt".to_owned(), json!(self.receipt));
        }
    }
}

/// 在单次工具批次内合并热文件条目（按规范化路径去重并保留最新修订）。
/// Merge hot-file entries within a single tool batch by normalized path.
pub(super) fn upsert_hot_file_in_batch(
    hot_files: &mut Vec<harness_context::HotFileEntry>,
    path: &str,
    rev_short: &str,
) {
    if path.is_empty() {
        return;
    }
    let entry = harness_context::HotFileEntry {
        path_display: path.to_owned(),
        rev_short: rev_short.to_owned(),
        last_touched_seq: 0,
        is_pinned: false,
    };
    harness_runtime::TowerEngine::merge_hot_file_entry(hot_files, entry);
}

/// Adds the files that a batch has changed.
pub(super) fn add_changed_files(hot_files: &mut Vec<harness_context::HotFileEntry>, report: &BatchReport) {
    for change in report.changes.iter().filter(|change| !change.is_unchanged()) {
        upsert_hot_file_in_batch(hot_files, &change.path, &change.after_rev_short);
    }
}

/// 从 read / h.read 返回载荷提取 (path, rev_short)。
/// Extract (path, rev_short) from a successful read / h.read payload.
pub(super) fn extract_read_hot_file(val: &Value) -> Option<(&str, &str)> {
    let path = val.get("path").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let rev_short = val
        .get("rev_short")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("blake3").and_then(Value::as_str).map(|h| &h[..h.len().min(8)]))
        .unwrap_or("");
    Some((path, rev_short))
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct HSummaryTracker {
    // This host-only observer is scoped to the same run_code batch as the summary.
    #[serde(skip)]
    receipt_job: Option<team_receipts::ReceiptJob>,
    #[serde(default)]
    pub(super) child_changes: usize,
    #[serde(default)]
    shell_json_since_ms: Option<i64>,
    summary: HSummary,
    /// (normalized_path, rev) -> [(start_line, end_line)].
    #[serde(with = "ranges")]
    seen_reads: HashMap<(String, String), Vec<(usize, usize)>>,
    /// Successful file reads in this run_code batch, merged by normalized path.
    hot_files: Vec<harness_context::HotFileEntry>,
}

mod ranges {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::HashMap;
    type Reads = HashMap<(String, String), Vec<(usize, usize)>>;
    pub(super) fn serialize<S: Serializer>(m: &Reads, s: S) -> Result<S::Ok, S::Error> {
        m.iter().collect::<Vec<_>>().serialize(s)
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Reads, D::Error> {
        Ok(Vec::<((String, String), Vec<(usize, usize)>)>::deserialize(d)?.into_iter().collect())
    }
}

/// Fingerprint returned evidence, not the JS wrapper/rationale. Avoid re-encoding
/// full file bodies: the content hash already covers them.
pub(super) fn read_fingerprint(tool: &str, value: &Value) -> Option<String> {
    let mut digest = blake3::Hasher::new();
    digest.update(tool.as_bytes());
    match tool {
        "read" => {
            let (path, rev) = extract_read_hot_file(value)?;
            if rev.is_empty() {
                return None;
            }
            serde_json::to_writer(&mut digest, &(path, rev, &value["start_line"], &value["end_line"])).ok()?;
        }
        "grep" | "glob" => {
            let hits = value[if tool == "grep" { "matches" } else { "files" }].as_array()?;
            if hits.is_empty() {
                return None;
            }
            serde_json::to_writer(&mut digest, hits).ok()?;
        }
        _ => return None,
    }
    Some(digest.finalize().to_hex().to_string())
}

pub(super) fn command_fingerprint(args: &Value) -> String {
    let mut digest = blake3::Hasher::new();
    let _ = serde_json::to_writer(&mut digest, &("bash", &args["cmd"], &args["cwd"], &args["shell"]));
    digest.finalize().to_hex().to_string()
}

struct CallMeta {
    command_fingerprint: Option<String>,
    fallback_path: String,
    read_outline_only: bool,
    read_has_range: bool,
    grep_has_context_lines: bool,
    edit_hunks: usize,
    edit_has_expected_rev: bool,
    edit_object_overload: bool,
    write_has_expected_rev: bool,
    write_force: bool,
}

impl HSummaryTracker {
    pub(super) fn with_team_job(receipt_job: Option<team_receipts::ReceiptJob>) -> Self {
        Self { receipt_job, ..Self::default() }
    }

    fn extract_meta(canonical: &str, args: &Value) -> CallMeta {
        CallMeta {
            command_fingerprint: (canonical == "bash").then(|| command_fingerprint(args)),
            fallback_path: args.get("path").and_then(Value::as_str).unwrap_or_default().to_owned(),
            read_outline_only: canonical == "read"
                && args.get("outline_only").and_then(Value::as_bool).unwrap_or(false),
            read_has_range: canonical == "read"
                && (args.get("start").is_some_and(|v| !v.is_null()) || args.get("end").is_some_and(|v| !v.is_null())),
            grep_has_context_lines: canonical == "grep"
                && args.get("context_lines").and_then(Value::as_u64).is_some_and(|n| n > 0),
            edit_hunks: if canonical == "edit" {
                args.get("edits").and_then(Value::as_array).map_or(0, Vec::len)
            } else {
                0
            },
            edit_has_expected_rev: canonical == "edit"
                && args.get("expected_rev").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
            edit_object_overload: canonical == "edit"
                && args.get("_object_overload").and_then(Value::as_bool).unwrap_or(false),
            write_has_expected_rev: canonical == "write"
                && args.get("expected_rev").and_then(Value::as_str).is_some_and(|s| !s.is_empty()),
            write_force: canonical == "write" && args.get("force").and_then(Value::as_bool).unwrap_or(false),
        }
    }

    fn record_call(&mut self, canonical: &str, meta: &CallMeta, res: std::result::Result<&Value, &ToolsError>) {
        if let Ok(value) = res {
            if let Some(key) = read_fingerprint(canonical, value)
                .or_else(|| meta.command_fingerprint.clone().filter(|_| value["status"] == "succeeded"))
            {
                self.summary.read_fingerprints.push(key);
            }
        }
        self.summary.total_calls += 1;
        self.summary.receipt.observe(self.summary.total_calls, canonical, res);
        *self.summary.by_tool.entry(canonical.to_owned()).or_insert(0) += 1;

        match canonical {
            "grep" => {
                self.summary.grep.calls += 1;
                if meta.grep_has_context_lines {
                    self.summary.grep.context_lines_calls += 1;
                }
                if let Ok(val) = res {
                    if let Some(matches) = val.get("matches").and_then(Value::as_array) {
                        if matches
                            .iter()
                            .any(|m| m.get("rev_short").and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
                        {
                            self.summary.grep.rev_short_calls += 1;
                        }
                        if matches
                            .iter()
                            .any(|m| m.get("before").and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
                        {
                            self.summary.grep.before_calls += 1;
                        }
                        if matches
                            .iter()
                            .any(|m| m.get("after").and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
                        {
                            self.summary.grep.after_calls += 1;
                        }
                    }
                }
            }
            "edit" => {
                self.summary.edit.calls += 1;
                self.summary.edit.total_hunks += meta.edit_hunks;
                if meta.edit_hunks > 1 {
                    self.summary.edit.multi_hunk_calls += 1;
                }
                if meta.edit_has_expected_rev {
                    self.summary.edit.expected_rev_calls += 1;
                }
                if meta.edit_object_overload {
                    self.summary.edit.object_overload_calls += 1;
                }
            }
            "write" => {
                self.summary.write.calls += 1;
                if meta.write_has_expected_rev {
                    self.summary.write.cas_calls += 1;
                }
                if meta.write_force {
                    self.summary.write.force_calls += 1;
                }
            }
            "read" => {
                self.summary.read.calls += 1;
                if meta.read_outline_only {
                    self.summary.read.outline_calls += 1;
                } else if meta.read_has_range {
                    self.summary.read.ranged_calls += 1;
                } else {
                    self.summary.read.whole_file_calls += 1;
                }
                if let Ok(val) = res {
                    if let Some((path, rev_short)) = extract_read_hot_file(val) {
                        upsert_hot_file_in_batch(&mut self.hot_files, path, rev_short);
                    }
                    if !meta.read_outline_only && !meta.read_has_range {
                        let total_lines = val.get("total_lines").and_then(Value::as_u64).unwrap_or(0);
                        let bytes = val.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                        if total_lines > tool_dispatch::WHOLE_FILE_READ_HINT_MIN_LINES
                            || bytes > tool_dispatch::WHOLE_FILE_READ_HINT_MIN_BYTES
                        {
                            self.summary.read.large_whole_file_calls += 1;
                        }
                    }
                    if !meta.read_outline_only {
                        let path = val.get("path").and_then(Value::as_str).unwrap_or(&meta.fallback_path);
                        let rev = val
                            .get("rev_short")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or_else(|| val.get("blake3").and_then(Value::as_str))
                            .unwrap_or("");
                        let start = val.get("start_line").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let end = val.get("end_line").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if start > 0 && end >= start {
                            self.summary.read.total_lines_read += end - start + 1;
                        }
                        if !path.is_empty() && !rev.is_empty() {
                            let ranges = self.seen_reads.entry((path.to_owned(), rev.to_owned())).or_default();
                            if ranges.iter().any(|&(ps, pe)| ps <= end && start <= pe) {
                                self.summary.read.overlap_calls += 1;
                            }
                            ranges.push((start, end));
                        }
                    }
                }
            }
            _ => {}
        }

        if let Err(err) = res {
            self.summary.error_count += 1;
            let code = encode_tools_error_info(err).code;
            *self.summary.error_codes.entry(code).or_insert(0) += 1;
        }
    }

    /// Remember when this program first ran a shell command that mentions JSON.
    fn note_shell_json(&mut self, args: &Value) {
        let cmd = args["cmd"].as_str().or_else(|| args["command"].as_str()).unwrap_or_default();
        if self.shell_json_since_ms.is_none() && cmd.to_ascii_lowercase().contains("json") {
            self.shell_json_since_ms = Some(auth::now_ms());
        }
    }

    /// h.write 的 JSON 已有预检；shell 写出的在这里补查，只提醒，不影响结果。
    /// Batch preflight covers h.write; check JSON written by shell commands here. A reminder only.
    pub(super) fn add_shell_json_diagnostics(&self, root: &Path, report: &mut BatchReport) {
        let Some(since) = self.shell_json_since_ms.and_then(|ms| u64::try_from(ms).ok()) else { return };
        // Coarse file clocks may lag slightly behind the wall clock.
        let since = std::time::UNIX_EPOCH + Duration::from_millis(since.saturating_sub(50));
        for found in harness_tools::broken_json_since(root, since) {
            if !report.diagnostics.iter().any(|d| d.path == found.path) {
                report.diagnostics.push(found);
            }
        }
    }

    pub(super) fn record_batch(&mut self, report: &BatchReport) {
        self.summary.receipt.commit(report);
    }

    pub(super) fn take_hot_files(&mut self) -> Vec<harness_context::HotFileEntry> {
        std::mem::take(&mut self.hot_files)
    }

    pub(super) fn finish(mut self, logs: &[String], value: Option<&Value>) -> HSummary {
        self.summary.logs_bytes = logs.iter().map(String::len).sum();
        self.summary.value_bytes = value.and_then(|v| serde_json::to_string(v).ok()).map_or(0, |s| s.len());
        self.summary
    }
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
            let hook_id = cancel.as_ref().and_then(|c| {
                let wait = wait.clone();
                c.register_abort_hook(move || wait.cancel())
            });
            let _guard = RpcCancelHookGuard { cancel, hook_id };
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

                let rpc_async_cancel = CancellationToken::new();
                let hook_id = cancel.as_ref().and_then(|c| {
                    let ac = rpc_async_cancel.clone();
                    c.register_abort_hook(move || ac.cancel())
                });
                let _hook_guard = RpcCancelHookGuard { cancel: cancel.clone(), hook_id };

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
            let hook_id = cancel.as_ref().and_then(|c| {
                let wait = wait.clone();
                c.register_abort_hook(move || wait.cancel())
            });
            let _guard = RpcCancelHookGuard { cancel, hook_id };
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

/// applied_changes 的模型视图：去掉 unified_diff 全文和 blake3（模型刚写过这些改动，回显全文是重复上下文），
/// 只留路径、操作、版本与改动行范围；界面/事件仍用完整结构。
/// Model view of applied_changes: drop the full unified_diff and blake3 hashes, keep path/op/revs and hunk ranges.
pub(super) fn model_view_applied_changes(changes: &[harness_tools::FileMutationResult], compact: bool) -> Value {
    Value::Array(
        changes
            .iter()
            .map(|c| {
                // 内容未变时显式标出，免得模型把"执行成功"当成"改到了"。
                // Flag no-op mutations so the model cannot mistake success for an actual change.
                if compact {
                    let mut ack =
                        harness_tools::compact_file_mutation_ack(&c.path, Some(&c.after_rev_short), &c.unified_diff);
                    if c.is_unchanged() {
                        ack["unchanged"] = json!(true);
                    }
                    return ack;
                }
                let (mut added, mut removed) = (0usize, 0usize);
                let mut hunks: Vec<String> = Vec::new();
                for line in c.unified_diff.lines() {
                    if let Some(rest) = line.strip_prefix("@@") {
                        if let Some(end) = rest.find("@@") {
                            hunks.push(rest[..end].trim().to_owned());
                        }
                    } else if line.starts_with('+') && !line.starts_with("+++") {
                        added += 1;
                    } else if line.starts_with('-') && !line.starts_with("---") {
                        removed += 1;
                    }
                }
                let mut o = serde_json::Map::new();
                o.insert("change_id".to_owned(), json!(c.change_id));
                o.insert("path".to_owned(), json!(c.path));
                o.insert("operation".to_owned(), json!(c.operation));
                if let Some(b) = &c.before_rev_short {
                    o.insert("before_rev_short".to_owned(), json!(b));
                }
                o.insert("after_rev_short".to_owned(), json!(c.after_rev_short));
                o.insert("lines_added".to_owned(), json!(added));
                o.insert("lines_removed".to_owned(), json!(removed));
                if !hunks.is_empty() {
                    o.insert("hunks".to_owned(), json!(hunks));
                }
                if c.is_unchanged() {
                    o.insert("unchanged".to_owned(), json!(true));
                }
                Value::Object(o)
            })
            .collect(),
    )
}

/// Optional model-only log projection; audit still sees the original logs.
pub(super) fn model_view_run_code_logs<'a>(
    logs: &'a [String],
    features: &HarnessFeatures,
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
) -> std::borrow::Cow<'a, [String]> {
    harness_tools::project_run_code_logs_for_model(
        logs,
        logs_truncated,
        dropped_log_calls,
        dropped_error_calls,
        features.object_object_hint,
    )
}

/// Audit/UI-only: record runner log drops on the tool.state payload (absent when nothing was dropped).
pub(super) fn annotate_log_truncation(
    payload: &mut Value,
    logs_truncated: Option<bool>,
    dropped_log_calls: Option<u64>,
    dropped_error_calls: Option<u64>,
) {
    if logs_truncated != Some(true) {
        return;
    }
    payload["logs_truncated"] = json!(true);
    payload["dropped_log_calls"] = json!(dropped_log_calls.unwrap_or(0));
    payload["dropped_error_calls"] = json!(dropped_error_calls.unwrap_or(0));
}

pub(super) fn format_run_code_failure_json(
    err: &RunCodeErrorInfo,
    logs: &[String],
    batch: Option<(&BatchReport, &HSummary)>,
    compact_edit_ack: bool,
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
    if let Some((report, summary)) = batch {
        summary.attach_receipt(&mut out_obj);
        if !report.changes.is_empty() {
            out_obj.insert("applied_changes".to_owned(), model_view_applied_changes(&report.changes, compact_edit_ack));
            out_obj.insert("applied_writes_retained".to_owned(), Value::Bool(true));
            let applied = report.changes.iter().filter(|c| !c.is_unchanged()).count();
            out_obj.insert(
                "note".to_owned(),
                json!(format!(
                    "{applied} write(s) changed files; {} left content unchanged. No automatic rollback.",
                    report.changes.len() - applied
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
    dedup_preflight_diagnostics(&mut out_obj);
    serde_json::to_string(&Value::Object(out_obj)).unwrap_or_else(|_| {
        json!({
            "ok": false,
            "error": { "code": err.code, "message": err.message }
        })
        .to_string()
    })
}

/// Preserve the top-level diagnostics consumed by clients. Keep distinct
/// preflight diagnostics and every other field (including squash status).
pub(super) fn dedup_preflight_diagnostics(obj: &mut serde_json::Map<String, Value>) {
    // A skipped status is already explicit. Keep actionable diagnostics and the raw event.
    if obj.get("preflight").and_then(|p| p.get("status")).and_then(Value::as_str) == Some("skipped") {
        for key in ["diagnostics", "preflight"] {
            let Some(value) = obj.get_mut(key) else {
                continue;
            };
            let diagnostics = if key == "preflight" { value.get_mut("diagnostics") } else { Some(value) };
            if let Some(items) = diagnostics.and_then(Value::as_array_mut) {
                items.retain(|d| !d["message"].as_str().is_some_and(|m| m.starts_with("PRECHECK_SKIPPED:")));
            }
        }
    }
    if obj
        .get("diagnostics")
        .is_some_and(|d| d.is_array() && obj.get("preflight").and_then(|p| p.get("diagnostics")) == Some(d))
    {
        if let Some(pf) = obj.get_mut("preflight").and_then(Value::as_object_mut) {
            pf.remove("diagnostics");
        }
    }
}

const DEFAULT_OUTPUT_CHARS: usize = 8_000;

/// 读取 maxChars 并夹到 1000..=50000 / Read maxChars, clamped to 1000..=50000.
pub(super) fn output_cap(input: &Value) -> usize {
    input.get("maxChars").and_then(Value::as_u64).map_or(DEFAULT_OUTPUT_CHARS, |n| n.clamp(1_000, 50_000) as usize)
}

/// Bound the entire serialized model response. Keep structural fields where possible
/// and save the full omitted body (including oversized metadata) under a handle.
pub(super) fn cap_model_output(store: &Store, session_id: &str, out: String, cap: usize) -> String {
    let out = if out.contains("error_context") {
        // The JS program keeps the raw BashResult. Only its direct return is a model view.
        if let Ok(mut response) = serde_json::from_str::<Value>(&out) {
            if let Some(bash) = response.get_mut("value").and_then(Value::as_object_mut) {
                if bash.get("status").is_some_and(|s| s == "failed")
                    && bash.contains_key("job_id")
                    && bash.contains_key("stderr")
                    && bash.contains_key("stdout")
                    && bash.contains_key("error_context")
                {
                    bash.remove("error_context");
                    bash.remove("output");
                }
            }
            response.to_string()
        } else {
            out
        }
    } else {
        out
    };
    if out.chars().count() <= cap {
        return out;
    }
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&out) else {
        return harness_tools::output_limit::clip(&out, cap);
    };
    let mut parts = Vec::new();
    if let Some(Value::Array(logs)) = obj.remove("logs") {
        parts.extend(logs.iter().map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned)));
    }
    match obj.remove("value") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => parts.push(format!("return: {s}")),
        Some(v) => {
            parts.push(format!("return: {}", serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string())))
        }
    }
    // Charge every field, including diagnostics, stacks, diffs and receipts.
    let mut overhead = Value::Object(obj.clone()).to_string().chars().count();
    if overhead > cap / 2 {
        let mut overflow = serde_json::Map::new();
        let mut used = 0;
        for key in ["ok", "receipt", "rejection_code", "applied_writes_retained", "applied_changes", "error"] {
            if let Some(value) = obj.remove(key) {
                let cost = value.to_string().chars().count() + key.len() + 4;
                if used + cost <= cap * 3 / 4 {
                    used += cost;
                    overflow.insert(key.into(), value);
                } else {
                    // A large JS stack must not hide the actionable error code and message.
                    if key == "error" && value.is_object() && used + 130 < cap * 3 / 4 {
                        let message = value["message"].as_str().unwrap_or_default();
                        let short = json!({"code":value["code"], "message":harness_tools::output_limit::clip(message, (cap * 3 / 4 - used - 96).min(450))});
                        let cost = short.to_string().chars().count() + 9;
                        if used + cost <= cap * 3 / 4 {
                            used += cost;
                            overflow.insert(key.into(), short);
                        }
                    }
                    obj.insert(key.into(), value);
                }
            }
        }
        std::mem::swap(&mut obj, &mut overflow);
        if !overflow.is_empty() {
            parts.push(Value::Object(overflow).to_string());
        }
        overhead = used;
    }
    let full = parts.join("\n");
    let total = full.chars().count();
    let mut budget = cap.saturating_sub(overhead + 220).min(total);
    let handle = store.put_blob(full.as_bytes(), "text/plain; charset=utf-8").and_then(|blob| {
        store.issue_evidence_handle(
            session_id,
            &blob.blake3,
            harness_store::EvidenceHandleMeta {
                captured_bytes: full.len(),
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_lossy: false,
                stderr_lossy: false,
                streams_merged_not_interleaved: false,
                source_tool: harness_store::RUN_CODE_OUTPUT_SOURCE.to_owned(),
            },
        )
    });
    obj.insert("output_truncated".to_owned(), Value::Bool(true));
    loop {
        let (head_end, tail_start) = harness_tools::output_limit::bounds(&full, budget);
        let how = match &handle {
            Ok(handle) => format!("bytes {head_end}..{tail_start}: h.evidence_slice({{ handle: \"{handle}\", offset: {head_end}, limit: 6000 }})"),
            Err(_) => "the full text could not be saved".to_owned(),
        };
        let text = format!("{}\n[output truncated: {total} chars; {how}]\n{}", &full[..head_end], &full[tail_start..]);
        obj.insert("output".to_owned(), Value::String(text));
        let serialized = serde_json::to_string(&obj).unwrap();
        let len = serialized.chars().count();
        if len <= cap || budget == 0 {
            return serialized;
        }
        // Escape expansion in JSON (especially control characters) counts, too.
        budget = budget.saturating_mul(cap.saturating_sub(overhead + 220)) / (len - overhead).max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn real_run_code_results_read_as_text_and_keep_problems() {
        use crate::runtime_bridge::{tool_images::mcp_content, *};
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            root,
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );
        let run = async |id: &str, code: &str| {
            runner
                .execute(
                    CallId::new(id),
                    "run_code".into(),
                    json!({
                        "code": code, "rationale": "Exercise the model view of a finished script."
                    }),
                    CancellationToken::new(),
                )
                .await
        };
        let text = |res: &ToolExecResult| harness_tools::run_code_model_text(&res.output);

        let res = run("plain", "console.log('a \"b\"'); console.log('c');").await;
        assert_eq!(text(&res).unwrap(), "a \"b\"\nc");
        assert!(serde_json::from_str::<Value>(&res.output).is_ok(), "stored result keeps the envelope");

        let code = if cfg!(windows) {
            "await h.bash('exit 3', {shell:'power_shell'}); console.log('after');"
        } else {
            "await h.bash('exit 3', {shell:'sh'}); console.log('after');"
        };
        let view = text(&run("exit", code).await).unwrap();
        assert!(view.starts_with("after\n[run_code] WARNING:") && view.contains("\"exit_code\":3"), "{view}");

        let res = run("throw", "console.log('before'); throw new Error('boom');").await;
        assert!(res.is_error && text(&res).is_none() && res.output.contains("boom"), "{}", res.output);

        let res = run("big", "console.log('x\\n'.repeat(9000));").await;
        let view = text(&res).unwrap();
        assert!(view.contains("[output truncated:") && view.ends_with("[run_code] output_truncated: true"), "{view}");

        let mut res = run("image", "console.log('shot');").await;
        res.images.push(harness_types::ToolImage {
            blob: f.service.store.put_blob(b"png", "image/png").unwrap(),
            path: "a.png".into(),
            width: 1,
            height: 1,
        });
        let content = mcp_content(Some(&f.service.store), &res, false).unwrap();
        let view = harness_tools::run_code_model_text(content[0]["text"].as_str().unwrap()).unwrap();
        assert!(view.starts_with("shot\n") && view.contains("a.png"), "{view}");
        f.shutdown().await;
    }

    #[test]
    fn h_summary_tracker_counts_errors_flags_overlaps_and_bytes() {
        let mut tracker = HSummaryTracker::default();

        // 1) h.read [1..10] rev1
        let m1 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 1, "end": 10 }));
        let r1 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 1, "end_line": 10 });
        tracker.record_call("read", &m1, Ok(&r1));

        // 2) h.read [5..15] rev1 -> overlaps [1..10]
        let m2 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 5, "end": 15 }));
        let r2 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 5, "end_line": 15 });
        tracker.record_call("read", &m2, Ok(&r2));

        // 3) h.read [16..20] rev1 -> disjoint
        let m3 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 16, "end": 20 }));
        let r3 = json!({ "path": "a.rs", "rev_short": "rev1", "start_line": 16, "end_line": 20 });
        tracker.record_call("read", &m3, Ok(&r3));

        // 4) h.read [1..10] rev2 -> different version, not an overlap
        let m4 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "start": 1, "end": 10 }));
        let r4 = json!({ "path": "a.rs", "rev_short": "rev2", "start_line": 1, "end_line": 10 });
        tracker.record_call("read", &m4, Ok(&r4));

        // 5) h.read outline_only -> should not count as overlap
        let m5 = HSummaryTracker::extract_meta("read", &json!({ "path": "a.rs", "outline_only": true }));
        let r5 = json!({ "path": "a.rs", "rev_short": "rev2", "start_line": 1, "end_line": 20 });
        tracker.record_call("read", &m5, Ok(&r5));

        // 6) h.read whole file on b.rs
        let m6 = HSummaryTracker::extract_meta("read", &json!({ "path": "b.rs" }));
        let r6 = json!({ "path": "b.rs", "rev_short": "revb", "start_line": 1, "end_line": 5 });
        tracker.record_call("read", &m6, Ok(&r6));

        // 7) h.grep with context_lines + rev_short/before/after in result
        let mg = HSummaryTracker::extract_meta("grep", &json!({ "pattern": "fn", "context_lines": 2 }));
        let rg = json!({
            "matches": [{
                "path": "a.rs",
                "line": 3,
                "text": "fn main() {}",
                "rev_short": "rev1",
                "before": [{ "line": 2, "text": "//" }],
                "after": [{ "line": 4, "text": "}" }]
            }]
        });
        tracker.record_call("grep", &mg, Ok(&rg));

        // 8) h.edit multi-hunk + expected_rev + object overload
        let me = HSummaryTracker::extract_meta(
            "edit",
            &json!({
                "path": "a.rs",
                "edits": [{ "start": 1, "end": 1 }, { "start": 5, "end": 5 }],
                "expected_rev": "rev1",
                "_object_overload": true
            }),
        );
        let re = json!({ "path": "a.rs", "after_rev_short": "rev2" });
        tracker.record_call("edit", &me, Ok(&re));

        // 9) h.write CAS ok
        let mw1 =
            HSummaryTracker::extract_meta("write", &json!({ "path": "c.rs", "content": "x", "expected_rev": "rev0" }));
        tracker.record_call("write", &mw1, Ok(&json!({ "path": "c.rs" })));

        // 10) h.write error (simulating caught JS error)
        let mw2 = HSummaryTracker::extract_meta("write", &json!({ "path": "c.rs", "content": "x", "force": true }));
        let err = ToolsError::PermissionDenied("PERMISSION_DENIED: denied".to_owned());
        tracker.record_call("write", &mw2, Err(&err));

        let logs = vec!["hello".to_owned(), "世界".to_owned()];
        let val = json!({ "ok": 1 });
        let summary = tracker.finish(&logs, Some(&val));

        assert_eq!(summary.total_calls, 10);
        assert_eq!(summary.by_tool.get("read"), Some(&6));
        assert_eq!(summary.by_tool.get("grep"), Some(&1));
        assert_eq!(summary.by_tool.get("edit"), Some(&1));
        assert_eq!(summary.by_tool.get("write"), Some(&2));
        assert_eq!(summary.error_count, 1);
        assert_eq!(summary.error_codes.get("PERMISSION_DENIED"), Some(&1));

        assert_eq!(summary.read.calls, 6);
        assert_eq!(summary.read.ranged_calls, 4);
        assert_eq!(summary.read.whole_file_calls, 1);
        assert_eq!(summary.read.outline_calls, 1);
        assert_eq!(summary.read.overlap_calls, 1);
        assert_eq!(summary.read.total_lines_read, 10 + 11 + 5 + 10 + 5);

        assert_eq!(summary.grep.calls, 1);
        assert_eq!(summary.grep.context_lines_calls, 1);
        assert_eq!(summary.grep.rev_short_calls, 1);
        assert_eq!(summary.grep.before_calls, 1);
        assert_eq!(summary.grep.after_calls, 1);

        assert_eq!(summary.edit.calls, 1);
        assert_eq!(summary.edit.multi_hunk_calls, 1);
        assert_eq!(summary.edit.total_hunks, 2);
        assert_eq!(summary.edit.expected_rev_calls, 1);
        assert_eq!(summary.edit.object_overload_calls, 1);

        assert_eq!(summary.write.calls, 2);
        assert_eq!(summary.write.cas_calls, 1);
        assert_eq!(summary.write.force_calls, 1);

        assert_eq!(summary.logs_bytes, 11);
        assert_eq!(summary.value_bytes, 8);

        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("a.rs"));
        assert!(!serialized.contains("b.rs"));
        assert!(!serialized.contains("c.rs"));
    }

    #[test]
    fn output_cap_includes_large_diagnostics_and_json_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let raw = json!({"ok":false, "diagnostics": format!("START{}END", "\n\t".repeat(40_000))});
        let capped = cap_model_output(&store, "session", raw.to_string(), 1000);
        assert!(capped.chars().count() <= 1000);
        let val: Value = serde_json::from_str(&capped).unwrap();
        assert_eq!(val["ok"], false);
        assert_eq!(val["output_truncated"], true);
        assert!(capped.contains("START") && capped.contains("END"));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_many_records_ordered_reads_in_a_readonly_session() {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::write(root.join("a"), "one\ntwo\n").unwrap();
        std::fs::write(root.join("b"), "other\n").unwrap();
        let mut runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            root.clone(),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
            Arc::new(Mutex::new("deny_unapproved".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );
        runner.readonly_tool_access = Some(false);
        let code = r#"
            const rows = await h.read_many(['b',{path:'a',start:2,end:2}]);
            return rows.map(r=>r.content);
        "#;
        let res = runner
            .execute(
                CallId::new("rc-many"),
                "run_code".into(),
                json!({
                    "code": code, "rationale": "Read two independent excerpts without changing files."
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(!res.is_error, "{}", res.output);
        let result: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(result["value"], json!(["other\n", "two\n"]));
        let events = f.events(&sid, "tool.state");
        let event = events.iter().find(|e| e["call_id"] == "rc-many" && e["state"] == "completed").unwrap();
        assert_eq!(event["h_summary"]["by_tool"]["read"], 2);
        assert_eq!(event["h_summary"]["read"]["ranged_calls"], 1);
        assert_eq!(res.applied_file_changes, 0);
        assert_eq!(res.hot_files.len(), 2);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn h_summary_e2e_ipc_attaches_to_tool_state_without_changing_model_output() {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let lines: String = (1..=20)
            .map(|i| {
                format!(
                    "line_{i}
"
                )
            })
            .collect();
        std::fs::write(root.join("sample.txt"), &lines).unwrap();

        let runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            root.clone(),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures {
                compact_edit_ack: true,
                object_object_hint: true,
                ..HarnessFeatures::ultra_saver()
            })),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );

        let code = r#"
            const r1 = await h.read("sample.txt", { start: 1, end: 5 });
            const r2 = await h.read("sample.txt", { start: 3, end: 8 });
            const g = await h.grep("line_10", { context_lines: 1 });
            const ed = await h.edit({
                path: "sample.txt",
                edits: [
                    { start: 1, end: 1, old_anchor: "line_1", new_text: "LINE_1" },
                    { start: 2, end: 2, old_anchor: "line_2", new_text: "LINE_2" },
                ],
                expected_rev: r1.rev_short,
            });
            let caught = null;
            try {
                await h.write("sample.txt", "overwrite", { expected_rev: "00000000" });
            } catch (e) {
                caught = e.code;
            }
            console.log("log_entry");
            return { ed_ok: !!ed.after_rev_short, caught, g_count: g.matches.length };
        "#;

        let res = runner
            .execute(
                CallId::new("rc-e2e-ok"),
                "run_code".into(),
                json!({ "code": code, "rationale": "Execute read/grep/edit/write CAS batch for h_summary verification." }),
                CancellationToken::new(),
            )
            .await;
        assert!(!res.is_error, "expected ok, got: {}", res.output);
        assert!(!res.output.contains("h_summary"), "model output must not contain h_summary");
        assert!(!res.output.contains("_object_overload"));

        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["value"], json!({ "ed_ok": true, "caught": "STALE_REVISION", "g_count": 1 }));
        assert_eq!(parsed["logs"], json!(["log_entry"]));
        assert!(parsed["applied_changes"].as_array().is_some_and(|a| a.len() == 1));

        let states = f.events(&sid, "tool.state");
        let completed = states
            .iter()
            .find(|e| e["call_id"] == "rc-e2e-ok" && e["state"] == "completed")
            .expect("completed tool.state event");
        let hs = &completed["h_summary"];
        assert_eq!(hs["total_calls"], 5);
        assert_eq!(hs["by_tool"]["read"], 2);
        assert_eq!(hs["by_tool"]["grep"], 1);
        assert_eq!(hs["by_tool"]["edit"], 1);
        assert_eq!(hs["by_tool"]["write"], 1);
        assert_eq!(hs["error_count"], 1);
        assert_eq!(hs["error_codes"]["STALE_REVISION"], 1);
        assert_eq!(hs["read"]["ranged_calls"], 2);
        assert_eq!(hs["read"]["overlap_calls"], 1);
        assert_eq!(hs["grep"]["context_lines_calls"], 1);
        assert_eq!(hs["grep"]["rev_short_calls"], 1);
        assert_eq!(hs["grep"]["before_calls"], 1);
        assert_eq!(hs["grep"]["after_calls"], 1);
        assert_eq!(hs["edit"]["multi_hunk_calls"], 1);
        assert_eq!(hs["edit"]["total_hunks"], 2);
        assert_eq!(hs["edit"]["expected_rev_calls"], 1);
        assert_eq!(hs["edit"]["object_overload_calls"], 1);
        assert_eq!(hs["write"]["cas_calls"], 1);
        assert_eq!(hs["logs_bytes"], "log_entry".len());
        assert_eq!(hs["value_bytes"], serde_json::to_string(&parsed["value"]).unwrap().len());

        // Also verify failed run_code + >16k output truncation independence
        let big_code = r#"
            await h.read("sample.txt", { start: 1, end: 2 });
            return "x".repeat(20000);
        "#;
        let big_res = runner
            .execute(
                CallId::new("rc-e2e-big"),
                "run_code".into(),
                json!({ "code": big_code, "rationale": "Verify output truncation keeps h_summary intact." }),
                CancellationToken::new(),
            )
            .await;
        assert!(!big_res.is_error);
        let big_ev = f
            .events(&sid, "tool.state")
            .into_iter()
            .find(|e| e["call_id"] == "rc-e2e-big" && e["state"] == "completed")
            .expect("big completed event");
        assert_eq!(big_ev["output_truncated"], true);
        assert_eq!(big_ev["h_summary"]["total_calls"], 1);
        assert_eq!(big_ev["h_summary"]["value_bytes"], 20002);

        let fail_res = runner
            .execute(
                CallId::new("rc-e2e-fail"),
                "run_code".into(),
                json!({ "code": "await h.read('sample.txt'); await h.write('before-throw.txt', 'retained'); console.log([{}, {}, {}].join(' ')); throw new Error('boom');", "rationale": "Verify failed run_code still records h_summary." }),
                CancellationToken::new(),
            )
            .await;
        assert!(fail_res.is_error);
        let failure: Value = serde_json::from_str(&fail_res.output).unwrap();
        let logs = failure["logs"].as_array().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0], "[object Object] [object Object] [object Object]");
        assert!(logs[1].as_str().unwrap().starts_with("提示：输出里有 3 处 [object Object]"));
        assert_eq!(failure["applied_writes_retained"], true);
        let ack = &failure["applied_changes"][0];
        assert_eq!(ack["path"], "before-throw.txt");
        assert_eq!(ack["ok"], true);
        assert!(ack.get("change_id").is_none() && ack.get("hunks").is_none());
        let fail_ev = f
            .events(&sid, "tool.state")
            .into_iter()
            .find(|e| e["call_id"] == "rc-e2e-fail" && e["state"] == "failed")
            .expect("failed event");
        assert_eq!(fail_ev["h_summary"]["total_calls"], 2);
        assert_eq!(fail_ev["h_summary"]["by_tool"]["write"], 1);
        assert_eq!(fail_ev["h_summary"]["by_tool"]["read"], 1);
        assert_eq!(fail_ev["h_summary"]["error_count"], 0);
    }
}

#[cfg(test)]
mod model_view_changes_tests {
    use super::*;
    #[test]
    fn removes_only_exact_duplicate_preflight_diagnostics() {
        let mut output = json!({"diagnostics":["a"], "preflight":{"diagnostics":["a"],"allow_squash":false}});
        dedup_preflight_diagnostics(output.as_object_mut().unwrap());
        assert_eq!(output, json!({"diagnostics":["a"], "preflight":{"allow_squash":false}}));
        output["preflight"]["diagnostics"] = json!(["b"]);
        dedup_preflight_diagnostics(output.as_object_mut().unwrap());
        assert_eq!(output["preflight"]["diagnostics"], json!(["b"]));
    }

    #[test]
    fn object_hint_appends_only_to_model_logs_when_enabled() {
        let raw = vec!["[object Object]\n[object Object]\n[object Object]".to_owned()];
        assert!(matches!(
            model_view_run_code_logs(&raw, &HarnessFeatures::default(), None, None, None),
            std::borrow::Cow::Borrowed(_)
        ));
        let features = HarnessFeatures { object_object_hint: true, ..HarnessFeatures::default() };
        let projected = model_view_run_code_logs(&raw, &features, None, None, None);
        assert_eq!(&projected[..raw.len()], raw.as_slice());
        assert_eq!(projected.len(), raw.len() + 1);
        assert!(projected.last().unwrap().starts_with("提示：输出里有 3 处 [object Object]"));
        let off = HarnessFeatures { object_object_hint: false, ..features };
        assert!(matches!(model_view_run_code_logs(&raw, &off, None, None, None), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn annotate_log_truncation_only_when_dropped() {
        let mut clean = json!({"state": "completed"});
        annotate_log_truncation(&mut clean, None, None, None);
        assert!(clean.get("logs_truncated").is_none());
        let mut v = json!({"state": "failed"});
        annotate_log_truncation(&mut v, Some(true), Some(3), Some(1));
        assert_eq!(v["logs_truncated"], true);
        assert_eq!(v["dropped_log_calls"], 3);
        assert_eq!(v["dropped_error_calls"], 1);
    }

    #[test]
    fn logs_truncated_hint_appends_when_truncated_and_borrows_otherwise() {
        let raw = vec!["ok".to_owned()];
        assert!(matches!(
            model_view_run_code_logs(&raw, &HarnessFeatures::default(), None, None, None),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            model_view_run_code_logs(&raw, &HarnessFeatures::default(), Some(false), Some(0), Some(0)),
            std::borrow::Cow::Borrowed(_)
        ));
        let projected = model_view_run_code_logs(&raw, &HarnessFeatures::default(), Some(true), Some(3), Some(1));
        assert_eq!(
            projected.as_ref(),
            &["ok".to_owned(), "[logs truncated: 3 console calls dropped, including 1 console.error]".to_owned()]
        );
    }

    #[test]
    fn model_view_flags_unchanged_mutations_only() {
        let mk = |before: Option<&str>, after: &str| -> harness_tools::FileMutationResult {
            serde_json::from_value(json!({
                "change_id": "c", "path": "a.py", "operation": "replace",
                "before_rev_short": before.map(|_| "r0"), "before_blake3": before,
                "after_rev_short": "r0", "after_blake3": after, "unified_diff": ""
            }))
            .unwrap()
        };
        let noop = mk(Some("same"), "same");
        let changed = mk(Some("b0"), "b1");
        let created = mk(None, "b1");
        assert!(noop.is_unchanged() && !changed.is_unchanged() && !created.is_unchanged());
        for compact in [false, true] {
            let v = model_view_applied_changes(&[noop.clone(), changed.clone(), created.clone()], compact);
            assert_eq!(v[0]["unchanged"], true, "compact={compact}");
            assert!(v[1].get("unchanged").is_none() && v[2].get("unchanged").is_none(), "compact={compact}");
        }
    }

    #[test]
    fn model_view_drops_diff_keeps_revs_and_hunks() {
        let c: harness_tools::FileMutationResult = serde_json::from_value(json!({
            "change_id": "c1", "path": "a.py", "operation": "replace",
            "before_rev_short": "r0", "before_blake3": "b0",
            "after_rev_short": "r1", "after_blake3": "b1",
            "unified_diff": "--- a/a.py\n+++ b/a.py\n@@ -3,2 +3,3 @@\n x\n-y\n+y2\n+z\n"
        }))
        .unwrap();
        let changes = [c];
        let v = model_view_applied_changes(&changes, false);
        assert_eq!(
            model_view_applied_changes(&changes, true),
            json!([
                {"path":"a.py", "ok":true, "after_rev_short":"r1", "line_range":[4,5]}
            ])
        );
        let o = &v[0];
        assert!(o.get("unified_diff").is_none() && o.get("after_blake3").is_none());
        assert_eq!(o["after_rev_short"], "r1");
        assert_eq!(o["before_rev_short"], "r0");
        assert_eq!(o["lines_added"], 2);
        assert_eq!(o["lines_removed"], 1);
        assert_eq!(o["hunks"][0], "-3,2 +3,3");
    }
}

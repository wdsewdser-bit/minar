//! What a script did through its tools: counts, files, and fingerprints of what it read.

use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct GrepSummary {
    pub calls: usize,
    pub context_lines_calls: usize,
    pub rev_short_calls: usize,
    pub before_calls: usize,
    pub after_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct EditSummary {
    pub calls: usize,
    pub multi_hunk_calls: usize,
    pub total_hunks: usize,
    pub expected_rev_calls: usize,
    pub object_overload_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct WriteSummary {
    pub calls: usize,
    pub cas_calls: usize,
    pub force_calls: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct ReadSummary {
    pub calls: usize,
    pub ranged_calls: usize,
    pub whole_file_calls: usize,
    pub large_whole_file_calls: usize,
    pub outline_calls: usize,
    pub overlap_calls: usize,
    pub total_lines_read: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::runtime_bridge) struct HSummary {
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
    pub(in crate::runtime_bridge) fn attach_receipt(&self, out: &mut serde_json::Map<String, Value>) {
        if !self.receipt.is_empty() {
            out.insert("receipt".to_owned(), json!(self.receipt));
        }
    }
}

/// Adds a file to those of one batch. The same path counts once, with its latest revision.
pub(in crate::runtime_bridge) fn upsert_hot_file_in_batch(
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
pub(in crate::runtime_bridge) fn add_changed_files(
    hot_files: &mut Vec<harness_context::HotFileEntry>,
    report: &BatchReport,
) {
    for change in report.changes.iter().filter(|change| !change.is_unchanged()) {
        upsert_hot_file_in_batch(hot_files, &change.path, &change.after_rev_short);
    }
}

/// The path and the short revision in the result of a read.
pub(in crate::runtime_bridge) fn extract_read_hot_file(val: &Value) -> Option<(&str, &str)> {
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
pub(in crate::runtime_bridge) struct HSummaryTracker {
    // This host-only observer is scoped to the same run_code batch as the summary.
    #[serde(skip)]
    pub(super) receipt_job: Option<team_receipts::ReceiptJob>,
    #[serde(default)]
    pub(in crate::runtime_bridge) child_changes: usize,
    /// The script wrote a ledger entry, and nothing after it can have changed a file.
    #[serde(default)]
    pub(in crate::runtime_bridge) noted: bool,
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
pub(in crate::runtime_bridge) fn read_fingerprint(tool: &str, value: &Value) -> Option<String> {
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

pub(in crate::runtime_bridge) fn command_fingerprint(args: &Value) -> String {
    let mut digest = blake3::Hasher::new();
    let _ = serde_json::to_writer(&mut digest, &("bash", &args["cmd"], &args["cwd"], &args["shell"]));
    digest.finalize().to_hex().to_string()
}

pub(super) struct CallMeta {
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
    pub(in crate::runtime_bridge) fn with_team_job(receipt_job: Option<team_receipts::ReceiptJob>) -> Self {
        Self { receipt_job, ..Self::default() }
    }

    pub(super) fn extract_meta(canonical: &str, args: &Value) -> CallMeta {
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

    pub(super) fn record_call(
        &mut self,
        canonical: &str,
        meta: &CallMeta,
        res: std::result::Result<&Value, &ToolsError>,
    ) {
        if let Ok(value) = res {
            if let Some(key) = read_fingerprint(canonical, value)
                .or_else(|| meta.command_fingerprint.clone().filter(|_| value["status"] == "succeeded"))
            {
                self.summary.read_fingerprints.push(key);
            }
        }
        if canonical == "ledger_append" {
            self.noted |= res.is_ok();
        } else if matches!(canonical, "apply_patch" | "subagent_wait") || is_mutating_tool(canonical) {
            self.noted = false;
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

    /// Remember when this program first ran a shell command that names a JSON file. One that only prints JSON is not
    /// worth the walk through the workspace that follows.
    pub(super) fn note_shell_json(&mut self, args: &Value) {
        let cmd = args["cmd"].as_str().or_else(|| args["command"].as_str()).unwrap_or_default();
        if self.shell_json_since_ms.is_none() && cmd.to_ascii_lowercase().contains(".json") {
            self.shell_json_since_ms = Some(auth::now_ms());
        }
    }

    /// Batch preflight covers h.write; check JSON written by shell commands here. A reminder only.
    pub(in crate::runtime_bridge) fn add_shell_json_diagnostics(&self, root: &Path, report: &mut BatchReport) {
        let Some(since) = self.shell_json_since_ms.and_then(|ms| u64::try_from(ms).ok()) else { return };
        // Coarse file clocks may lag slightly behind the wall clock.
        let since = std::time::UNIX_EPOCH + Duration::from_millis(since.saturating_sub(50));
        for found in harness_tools::broken_json_since(root, since) {
            if !report.diagnostics.iter().any(|d| d.path == found.path) {
                report.diagnostics.push(found);
            }
        }
    }

    pub(in crate::runtime_bridge) fn record_batch(&mut self, report: &BatchReport) {
        self.summary.receipt.commit(report);
    }

    pub(in crate::runtime_bridge) fn take_hot_files(&mut self) -> Vec<harness_context::HotFileEntry> {
        std::mem::take(&mut self.hot_files)
    }

    pub(in crate::runtime_bridge) fn finish(mut self, logs: &[String], value: Option<&Value>) -> HSummary {
        self.summary.logs_bytes = logs.iter().map(String::len).sum();
        self.summary.value_bytes = value.and_then(|v| serde_json::to_string(v).ok()).map_or(0, |s| s.len());
        self.summary
    }
}

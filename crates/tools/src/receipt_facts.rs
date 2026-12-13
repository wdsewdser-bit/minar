//! P1b: Fact-backed receipts (ReceiptFacts / ReceiptJudgment) and offline reconstruction (ROADMAP §20).
//!
//! Separates host-reconstructed objective facts from model-authored subjective judgments.
//! Every fact carries explicit certainty/staleness metadata and never overclaims unobserved state.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use harness_types::BlobRef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::combine_streams;
use crate::files::compute_blake3;
use crate::output_summary::{normalize_summary_path, parse_pytest_detailed, SummaryCounts};
use crate::ToolsError;

pub const RECEIPT_FACTS_SCHEMA_VERSION: u32 = 1;
pub const REDACTED_VALUE: &str = "[REDACTED]";

/// 事实可信度标记（§20.4 不允许宿主 100% 知道所有事实的过度宣称）/ Certainty level of a reconstructed fact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactCertainty {
    Observed,
    Verified,
    Inferred,
    Unknown,
    Stale,
}

/// 工具/脚本实际打开或读取过的文件与行段（§20.2）/ File range accessed by a tool or script.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessedRange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev_short: Option<String>,
    pub outline_only: bool,
    pub stale: bool,
    pub certainty: FactCertainty,
    pub source_tool: String,
}

/// 模型可见范围状态（§20.2 & 案例 A）/ Model visibility status for an accessed range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVisibilityStatus {
    Complete,
    FilteredOrTruncatedInPtc,
    TruncatedByBudget,
    Unknown,
}

/// 模型请求中确实收到原样、完整、可定位的源代码范围（§20.2）/ Range actually visible in the model context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVisibleRange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    pub stale: bool,
    pub filtered_or_truncated_in_ptc: bool,
    pub visibility: ModelVisibilityStatus,
    pub certainty: FactCertainty,
}

/// 文件变更归属（§20.3 案例 C）/ Attribution of a file change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeAttribution {
    ToolTracked,
    UnattributedBashOrExternal,
    GeneratedOrIgnored,
}

/// 改动文件事实 / File change fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeFact {
    pub path: String,
    pub attribution: ChangeAttribution,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_blake3: Option<String>,
    pub certainty: FactCertainty,
}

/// 测试/命令执行环境条件（§20.3 案例 E）/ Execution environment conditions for verification.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionEnvironmentFact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selector_flags: Vec<String>,
    pub is_scoped_check: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sanitized_env_overrides: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependency_versions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_config_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_tree_hash: Option<String>,
    pub stale: bool,
}

/// 测试/检查覆盖事实（§20.2 & 案例 D/E）/ Verification coverage fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedCoverageFact {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<SummaryCounts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selector_passed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asserted_targets: Vec<String>,
    pub scope: String,
    pub is_full_suite: bool,
    pub env_conditions: ExecutionEnvironmentFact,
    pub certainty: FactCertainty,
}

/// 宿主据真实证据离线重建的客观事实包（§20.1）/ Objective facts reconstructed by host from real evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptFacts {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_accessed_ranges: Vec<AccessedRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_visible_ranges: Vec<ModelVisibleRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<FileChangeFact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_coverage: Vec<VerifiedCoverageFact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknowns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_tree_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_tree_after: Option<String>,
}

impl Default for ReceiptFacts {
    fn default() -> Self {
        Self {
            schema_version: RECEIPT_FACTS_SCHEMA_VERSION,
            tool_accessed_ranges: Vec::new(),
            model_visible_ranges: Vec::new(),
            file_changes: Vec::new(),
            verified_coverage: Vec::new(),
            unknowns: Vec::new(),
            workspace_tree_before: None,
            workspace_tree_after: None,
        }
    }
}

/// 模型侧表达的主观判断部分（与 ReceiptFacts 严格分离，§20.1）/ Subjective judgment separated from objective facts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptJudgment {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_cause_hypotheses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refuting_evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_blind_spots: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_actions: Vec<String>,
}

/// 事实与判断分离的完整交接回执（§20.1）/ Fact-backed receipt combining objective facts and optional model judgment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactBackedReceipt {
    pub facts: ReceiptFacts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgment: Option<ReceiptJudgment>,
}

/// 工作区源码树版本快照 / Workspace source tree snapshot (normalized path -> BLAKE3 hex).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceTreeSnapshot {
    pub tree_blake3: String,
    pub files: BTreeMap<String, String>,
}

impl WorkspaceTreeSnapshot {
    pub fn from_files(files: BTreeMap<String, String>) -> Self {
        let mut normalized = BTreeMap::new();
        for (k, v) in files {
            normalized.insert(normalize_summary_path(&k, None), v);
        }
        let tree_blake3 = compute_tree_blake3(&normalized);
        Self {
            tree_blake3,
            files: normalized,
        }
    }
}

fn compute_tree_blake3(files: &BTreeMap<String, String>) -> String {
    let mut buf = String::new();
    for (path, hash) in files {
        buf.push_str(path);
        buf.push('\0');
        buf.push_str(hash);
        buf.push('\n');
    }
    compute_blake3(buf.as_bytes()).0
}

/// 判断路径是否属于测试环境/构建生成/临时产物（案例 C 不无差别当成源码修改）/ Check if path is generated or env artifact.
pub fn is_generated_or_env_artifact(path: &str) -> bool {
    let norm = normalize_summary_path(path, None);
    let lower = norm.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    if segments.iter().any(|s| {
        matches!(
            *s,
            ".git"
                | ".pytest_cache"
                | "__pycache__"
                | "node_modules"
                | "target"
                | ".venv"
                | "venv"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".tox"
        )
    }) {
        return true;
    }
    lower.ends_with(".pyc")
        || lower.ends_with(".pyo")
        || lower.ends_with(".tmp")
        || lower.ends_with(".coverage")
}

/// 采集工作区源码树快照（跳过生成物与缓存目录）/ Capture workspace source snapshot.
pub fn capture_workspace_snapshot(root: &Path) -> Result<WorkspaceTreeSnapshot, ToolsError> {
    WorkspaceScan::default().snapshot(root)
}

/// Reuse unchanged files only within a single before/after comparison.
#[derive(Default)]
pub struct WorkspaceScan {
    hashes: BTreeMap<String, (u64, std::time::SystemTime, Option<std::time::SystemTime>, String)>,
}
impl WorkspaceScan {
    pub fn snapshot(&mut self, root: &Path) -> Result<WorkspaceTreeSnapshot, ToolsError> {
        let mut files = BTreeMap::new();
        collect_snapshot_dir(root, root, &mut files, self)?;
        Ok(WorkspaceTreeSnapshot::from_files(files))
    }
}

fn collect_snapshot_dir(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, String>,
    scan: &mut WorkspaceScan,
) -> Result<(), ToolsError> {
    let entries = fs::read_dir(dir)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if is_generated_or_env_artifact(&rel) {
            continue;
        }
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_snapshot_dir(root, &path, files, scan)?;
        } else if meta.is_file() {
            let changed = meta.modified().ok();
            let created = meta.created().ok();
            if let Some((size, stamp, birth, hash)) = scan.hashes.get(&rel) {
                if *size == meta.len() && Some(*stamp) == changed && *birth == created {
                    files.insert(rel, hash.clone());
                    continue;
                }
            }
            let hash = compute_blake3(&fs::read(&path)?).0;
            if let Some(stamp) = changed {
                scan.hashes.insert(rel.clone(), (meta.len(), stamp, created, hash.clone()));
            }
            files.insert(rel, hash);
        }
    }
    Ok(())
}

/// 敏感环境变量键名判定 / Detect sensitive env var keys.
fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "SECRET",
        "TOKEN",
        "KEY",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
        "PRIVATE",
        "CERT",
    ]
    .iter()
    .any(|kw| upper.contains(kw))
}

fn is_sensitive_env_value(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("akia")
        || lower.starts_with("bearer ")
}

/// 敏感环境变量脱敏（案例 E：绝不泄漏明文）/ Sanitize environment overrides.
pub fn sanitize_env_map(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            if is_sensitive_env_key(k) || is_sensitive_env_value(v) {
                (k.clone(), REDACTED_VALUE.to_owned())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// 命令行敏感赋值轻量脱敏 / Redact inline KEY=SECRET assignments in command string.
pub fn sanitize_command(cmd: &str) -> String {
    let mut out_parts = Vec::new();
    for token in cmd.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            let key_clean = k.trim_start_matches('-');
            if is_sensitive_env_key(key_clean) || is_sensitive_env_value(v) {
                out_parts.push(format!("{k}={REDACTED_VALUE}"));
                continue;
            }
        }
        out_parts.push(token.to_owned());
    }
    out_parts.join(" ")
}

/// 识别命令行中的测试选择器与收敛参数（案例 E）/ Detect scoping/selector flags in test commands.
pub fn detect_selector_flags(cmd: &str) -> Vec<String> {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if matches!(tok, "-k" | "--maxfail" | "--filter" | "--test" | "-t") {
            if i + 1 < tokens.len() {
                flags.push(format!("{} {}", tok, tokens[i + 1]));
                i += 2;
                continue;
            }
            flags.push(tok.to_owned());
        } else if tok.starts_with("-k=")
            || tok.starts_with("--maxfail=")
            || tok.starts_with("--filter=")
            || tok.starts_with("--test=")
        {
            flags.push(tok.to_owned());
        } else if tok == "-x" || tok == "--exitfirst" {
            flags.push(tok.to_owned());
        } else if tok.contains("::test_") || tok.contains("::") && tok.ends_with(".py") == false {
            flags.push(tok.to_owned());
        }
        i += 1;
    }
    flags
}

/// PTC 内部一次 h.* 调用记录 / Single h.* call record inside run_code.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtcHostCallRecord {
    pub tool_name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub is_error: bool,
}

/// 离线重建所需的单条工具执行记录 / Single tool execution record for offline fact reconstruction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptToolRecord {
    pub tool_name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub output_truncated_by_budget: bool,
    #[serde(default)]
    pub is_ptc: bool,
    #[serde(default)]
    pub ptc_output_filtered_or_truncated: bool,
    #[serde(default)]
    pub ptc_host_calls: Vec<PtcHostCallRecord>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub dependency_versions: BTreeMap<String, String>,
    #[serde(default)]
    pub runtime_config_fingerprint: Option<String>,
    #[serde(default)]
    pub workspace_tree_at_exec: Option<String>,
    #[serde(default)]
    pub runtime_touched_files: Vec<String>,
    #[serde(default)]
    pub asserted_targets: Vec<String>,
}

/// 离线重建输入包 / Input bundle for offline ReceiptFacts reconstruction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRebuildInput {
    #[serde(default)]
    pub records: Vec<ReceiptToolRecord>,
    #[serde(default)]
    pub workspace_before: Option<WorkspaceTreeSnapshot>,
    #[serde(default)]
    pub workspace_after: Option<WorkspaceTreeSnapshot>,
}

/// 从真实工具记录与工作区快照离线重建 ReceiptFacts（§20.1–20.4）/ Reconstruct ReceiptFacts offline.
pub fn rebuild_receipt_facts(input: &ReceiptRebuildInput) -> ReceiptFacts {
    let mut facts = ReceiptFacts {
        schema_version: RECEIPT_FACTS_SCHEMA_VERSION,
        workspace_tree_before: input
            .workspace_before
            .as_ref()
            .map(|s| s.tree_blake3.clone()),
        workspace_tree_after: input
            .workspace_after
            .as_ref()
            .map(|s| s.tree_blake3.clone()),
        ..Default::default()
    };

    let mut latest_hashes: BTreeMap<String, String> = input
        .workspace_before
        .as_ref()
        .map(|s| s.files.clone())
        .unwrap_or_default();
    let mut tracked_changes: BTreeMap<String, FileChangeFact> = BTreeMap::new();
    let mut modified_after_read: BTreeSet<String> = BTreeSet::new();
    let mut unknowns: BTreeSet<String> = BTreeSet::new();

    for rec in &input.records {
        if rec.is_ptc || matches!(rec.tool_name.as_str(), "run_code") {
            if rec.ptc_host_calls.is_empty() && !rec.is_error {
                unknowns.insert("ptc_internal_calls_not_captured".to_owned());
            }
            for hc in &rec.ptc_host_calls {
                if hc.is_error {
                    continue;
                }
                let sub = ReceiptToolRecord {
                    tool_name: hc.tool_name.clone(),
                    args: hc.args.clone(),
                    result: hc.result.clone(),
                    exit_code: hc.result.get("exit_code").and_then(Value::as_i64).map(|v| v as i32),
                    status: hc.result.get("status").and_then(Value::as_str).map(str::to_owned),
                    is_error: hc.is_error,
                    output_truncated_by_budget: rec.output_truncated_by_budget,
                    is_ptc: true,
                    ptc_output_filtered_or_truncated: rec.ptc_output_filtered_or_truncated,
                    ptc_host_calls: Vec::new(),
                    cwd: rec.cwd.clone(),
                    env_overrides: rec.env_overrides.clone(),
                    dependency_versions: rec.dependency_versions.clone(),
                    runtime_config_fingerprint: rec.runtime_config_fingerprint.clone(),
                    workspace_tree_at_exec: rec.workspace_tree_at_exec.clone(),
                    runtime_touched_files: rec.runtime_touched_files.clone(),
                    asserted_targets: rec.asserted_targets.clone(),
                };
                process_single_record(
                    &sub,
                    &mut facts,
                    &mut latest_hashes,
                    &mut tracked_changes,
                    &mut modified_after_read,
                    &mut unknowns,
                );
            }
            continue;
        }

        if rec.is_error {
            continue;
        }
        process_single_record(
            rec,
            &mut facts,
            &mut latest_hashes,
            &mut tracked_changes,
            &mut modified_after_read,
            &mut unknowns,
        );
    }

    // 案例 C：对比工作区前后快照，捕获 Bash 绕开 h.edit 的未归属写入，同时区分生成物。
    if let (Some(before), Some(after)) = (&input.workspace_before, &input.workspace_after) {
        let mut all_paths: BTreeSet<&str> = BTreeSet::new();
        for p in before.files.keys() {
            all_paths.insert(p.as_str());
        }
        for p in after.files.keys() {
            all_paths.insert(p.as_str());
        }
        for path in all_paths {
            let b = before.files.get(path).cloned();
            let a = after.files.get(path).cloned();
            if b == a {
                continue;
            }
            if is_generated_or_env_artifact(path) {
                tracked_changes
                    .entry(path.to_owned())
                    .or_insert_with(|| FileChangeFact {
                        path: path.to_owned(),
                        attribution: ChangeAttribution::GeneratedOrIgnored,
                        before_blake3: b,
                        after_blake3: a,
                        certainty: FactCertainty::Observed,
                    });
                continue;
            }
            if let Some(existing) = tracked_changes.get_mut(path) {
                if existing.after_blake3.as_ref() != a.as_ref() {
                    existing.attribution = ChangeAttribution::UnattributedBashOrExternal;
                    existing.after_blake3 = a.clone();
                    unknowns.insert("unattributed_workspace_file_change".to_owned());
                }
            } else {
                tracked_changes.insert(
                    path.to_owned(),
                    FileChangeFact {
                        path: path.to_owned(),
                        attribution: ChangeAttribution::UnattributedBashOrExternal,
                        before_blake3: b,
                        after_blake3: a.clone(),
                        certainty: FactCertainty::Observed,
                    },
                );
                unknowns.insert("unattributed_workspace_file_change".to_owned());
            }
            if let Some(after_hash) = a {
                latest_hashes.insert(path.to_owned(), after_hash);
            } else {
                latest_hashes.remove(path);
            }
            modified_after_read.insert(path.to_owned());
        }
    }

    facts.file_changes = tracked_changes.into_values().collect();

    // 案例 B：检查先读后写造成的 stale 范围（跨修订比较 BLAKE3）。
    let final_hashes: &BTreeMap<String, String> = input
        .workspace_after
        .as_ref()
        .map(|s| &s.files)
        .unwrap_or(&latest_hashes);

    for r in &mut facts.tool_accessed_ranges {
        let hash_changed = match (&r.blake3, final_hashes.get(&r.path)) {
            (Some(read_hash), Some(cur_hash)) => read_hash != cur_hash,
            (Some(_), None) if input.workspace_after.is_some() => true,
            _ => modified_after_read.contains(&r.path),
        };
        if hash_changed {
            r.stale = true;
            r.certainty = FactCertainty::Stale;
        }
    }

    for r in &mut facts.model_visible_ranges {
        let hash_changed = match (&r.blake3, final_hashes.get(&r.path)) {
            (Some(read_hash), Some(cur_hash)) => read_hash != cur_hash,
            (Some(_), None) if input.workspace_after.is_some() => true,
            _ => modified_after_read.contains(&r.path),
        };
        if hash_changed {
            r.stale = true;
            r.certainty = FactCertainty::Stale;
        }
    }

    // 案例 E：检查验证执行后工作区是否再次发生漂移。
    if let Some(after) = &input.workspace_after {
        for cov in &mut facts.verified_coverage {
            if let Some(exec_tree) = &cov.env_conditions.workspace_tree_hash {
                if exec_tree != &after.tree_blake3 {
                    cov.env_conditions.stale = true;
                    cov.certainty = FactCertainty::Stale;
                }
            }
        }
    }

    facts.unknowns = unknowns.into_iter().collect();
    facts
}

fn process_single_record(
    rec: &ReceiptToolRecord,
    facts: &mut ReceiptFacts,
    latest_hashes: &mut BTreeMap<String, String>,
    tracked_changes: &mut BTreeMap<String, FileChangeFact>,
    modified_after_read: &mut BTreeSet<String>,
    unknowns: &mut BTreeSet<String>,
) {
    match rec.tool_name.as_str() {
        "read" | "h.read" => {
            let raw_path = rec
                .result
                .get("path")
                .or_else(|| rec.args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if raw_path.is_empty() {
                return;
            }
            let path = normalize_summary_path(raw_path, None);
            let start_line = rec
                .result
                .get("start_line")
                .or_else(|| rec.args.get("start"))
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let end_line = rec
                .result
                .get("end_line")
                .or_else(|| rec.args.get("end"))
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            let blake3 = rec
                .result
                .get("blake3")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| latest_hashes.get(&path).cloned());
            let rev_short = rec
                .result
                .get("rev_short")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| blake3.as_ref().map(|h| h.chars().take(8).collect()));
            let outline_only = rec
                .args
                .get("outline_only")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || rec.result.get("outline").is_some();

            if let Some(h) = &blake3 {
                latest_hashes.insert(path.clone(), h.clone());
            }

            facts.tool_accessed_ranges.push(AccessedRange {
                path: path.clone(),
                start_line,
                end_line,
                blake3: blake3.clone(),
                rev_short,
                outline_only,
                stale: false,
                certainty: FactCertainty::Observed,
                source_tool: rec.tool_name.clone(),
            });

            // 案例 A：PTC 过滤/截断或预算裁剪时，不把 tool_accessed_ranges 臆造为完整模型可见。
            if rec.ptc_output_filtered_or_truncated {
                facts.model_visible_ranges.push(ModelVisibleRange {
                    path,
                    start_line: None,
                    end_line: None,
                    blake3,
                    stale: false,
                    filtered_or_truncated_in_ptc: true,
                    visibility: ModelVisibilityStatus::FilteredOrTruncatedInPtc,
                    certainty: FactCertainty::Unknown,
                });
                unknowns.insert("ptc_internal_read_filtered_or_truncated".to_owned());
            } else if rec.output_truncated_by_budget {
                facts.model_visible_ranges.push(ModelVisibleRange {
                    path,
                    start_line: None,
                    end_line: None,
                    blake3,
                    stale: false,
                    filtered_or_truncated_in_ptc: false,
                    visibility: ModelVisibilityStatus::TruncatedByBudget,
                    certainty: FactCertainty::Unknown,
                });
                unknowns.insert("model_visible_range_truncated".to_owned());
            } else {
                facts.model_visible_ranges.push(ModelVisibleRange {
                    path,
                    start_line,
                    end_line,
                    blake3,
                    stale: false,
                    filtered_or_truncated_in_ptc: false,
                    visibility: ModelVisibilityStatus::Complete,
                    certainty: FactCertainty::Observed,
                });
            }
        }
        "edit" | "h.edit" | "write" | "h.write" => {
            let raw_path = rec
                .result
                .get("path")
                .or_else(|| rec.args.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if raw_path.is_empty() {
                return;
            }
            let path = normalize_summary_path(raw_path, None);
            let before_blake3 = rec
                .result
                .get("before_blake3")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| latest_hashes.get(&path).cloned());
            let after_blake3 = rec
                .result
                .get("after_blake3")
                .or_else(|| rec.result.get("blake3"))
                .and_then(Value::as_str)
                .map(str::to_owned);

            if let Some(h) = &after_blake3 {
                latest_hashes.insert(path.clone(), h.clone());
            } else {
                // 没有返回新 hash 时，标记读取过该文件的旧范围过期。
                modified_after_read.insert(path.clone());
            }

            let entry = tracked_changes
                .entry(path.clone())
                .or_insert_with(|| FileChangeFact {
                    path: path.clone(),
                    attribution: ChangeAttribution::ToolTracked,
                    before_blake3: before_blake3.clone(),
                    after_blake3: after_blake3.clone(),
                    certainty: FactCertainty::Observed,
                });
            entry.after_blake3 = after_blake3;
            entry.attribution = ChangeAttribution::ToolTracked;
        }
        "bash" | "h.bash" => {
            let raw_cmd = rec
                .args
                .get("command")
                .or_else(|| rec.result.get("command"))
                .and_then(Value::as_str);
            let sanitized_cmd = raw_cmd.map(sanitize_command);
            let selector_flags = raw_cmd.map(detect_selector_flags).unwrap_or_default();
            let is_scoped_check = !selector_flags.is_empty();

            let exit_code = rec
                .exit_code
                .or_else(|| rec.result.get("exit_code").and_then(Value::as_i64).map(|v| v as i32));
            let status = rec
                .status
                .clone()
                .or_else(|| {
                    rec.result
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| {
                    if exit_code == Some(0) {
                        "succeeded".to_owned()
                    } else {
                        "unknown".to_owned()
                    }
                });

            let evidence_ref = rec
                .result
                .get("output_ref")
                .and_then(|v| BlobRef::deserialize(v).ok());
            let evidence_handle = rec
                .result
                .get("evidence_handle")
                .and_then(Value::as_str)
                .map(str::to_owned);

            let combined_text = match (
                rec.result.get("stdout").and_then(Value::as_str),
                rec.result.get("stderr").and_then(Value::as_str),
            ) {
                (Some(out), Some(err)) => Some(combine_streams(out, err)),
                _ => rec
                    .result
                    .get("output")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            };

            let mut counts = None;
            let mut selector_passed = Vec::new();
            if let Some(text) = &combined_text {
                if let Some(parsed) = parse_pytest_detailed(text, exit_code, false) {
                    if parsed.counts.passed > 0 && !selector_flags.is_empty() {
                        selector_passed = selector_flags.clone();
                    }
                    counts = Some(parsed.counts);
                }
            }

            let env_conditions = ExecutionEnvironmentFact {
                cwd: rec
                    .cwd
                    .as_deref()
                    .or_else(|| rec.args.get("cwd").and_then(Value::as_str))
                    .map(|p| normalize_summary_path(p, None)),
                selector_flags: selector_flags.clone(),
                is_scoped_check,
                sanitized_env_overrides: sanitize_env_map(&rec.env_overrides),
                dependency_versions: rec.dependency_versions.clone(),
                runtime_config_fingerprint: rec.runtime_config_fingerprint.clone(),
                workspace_tree_hash: rec.workspace_tree_at_exec.clone(),
                stale: false,
            };

            // 案例 D：bash 即使退出 0 且有 passed 计数，若无明确 asserted_targets，不能升格为全业务 Verified。
            let certainty = if status == "succeeded" && !rec.asserted_targets.is_empty() && !is_scoped_check {
                FactCertainty::Verified
            } else if counts.is_some() || exit_code.is_some() {
                FactCertainty::Observed
            } else {
                FactCertainty::Unknown
            };

            facts.verified_coverage.push(VerifiedCoverageFact {
                tool_name: rec.tool_name.clone(),
                command: sanitized_cmd,
                exit_code,
                status,
                counts,
                evidence_ref,
                evidence_handle,
                selector_passed,
                runtime_touched_files: rec
                    .runtime_touched_files
                    .iter()
                    .map(|p| normalize_summary_path(p, None))
                    .collect(),
                asserted_targets: rec.asserted_targets.clone(),
                scope: if is_scoped_check {
                    "scoped".to_owned()
                } else {
                    "unknown".to_owned()
                },
                is_full_suite: false,
                env_conditions,
                certainty,
            });
        }
        "verify_targets" | "h.verify_targets" => {
            let status = rec
                .result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let scope = rec
                .result
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("targeted")
                .to_owned();
            let is_full_suite = rec
                .result
                .get("is_full_suite")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && scope == "full";

            let passed_targets: Vec<String> = rec
                .result
                .get("passed_targets")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| normalize_summary_path(s, None))
                        .collect()
                })
                .unwrap_or_default();

            let counts = rec
                .result
                .get("counts")
                .and_then(|v| SummaryCounts::deserialize(v).ok());
            let evidence_ref = rec
                .result
                .get("evidence_ref")
                .and_then(|v| BlobRef::deserialize(v).ok());
            let evidence_handle = rec
                .result
                .get("evidence_handle")
                .and_then(Value::as_str)
                .map(str::to_owned);

            let is_scoped_check = !is_full_suite;
            let asserted_targets = if !rec.asserted_targets.is_empty() {
                rec.asserted_targets.clone()
            } else {
                Vec::new()
            };

            let certainty = if status == "passed" && !asserted_targets.is_empty() {
                FactCertainty::Verified
            } else if !passed_targets.is_empty() || counts.is_some() {
                FactCertainty::Observed
            } else {
                FactCertainty::Unknown
            };

            facts.verified_coverage.push(VerifiedCoverageFact {
                tool_name: rec.tool_name.clone(),
                command: None,
                exit_code: rec
                    .exit_code
                    .or_else(|| rec.result.get("exit_code").and_then(Value::as_i64).map(|v| v as i32)),
                status,
                counts,
                evidence_ref,
                evidence_handle,
                selector_passed: passed_targets,
                runtime_touched_files: rec
                    .runtime_touched_files
                    .iter()
                    .map(|p| normalize_summary_path(p, None))
                    .collect(),
                asserted_targets,
                scope,
                is_full_suite,
                env_conditions: ExecutionEnvironmentFact {
                    cwd: rec
                        .cwd
                        .as_deref()
                        .or_else(|| rec.args.get("cwd").and_then(Value::as_str))
                        .map(|p| normalize_summary_path(p, None)),
                    selector_flags: Vec::new(),
                    is_scoped_check,
                    sanitized_env_overrides: sanitize_env_map(&rec.env_overrides),
                    dependency_versions: rec.dependency_versions.clone(),
                    runtime_config_fingerprint: rec.runtime_config_fingerprint.clone(),
                    workspace_tree_hash: rec.workspace_tree_at_exec.clone(),
                    stale: false,
                },
                certainty,
            });
        }
        _ => {}
    }
}

/// 从 tool.state 事件序列离线重建 ReceiptFacts / Reconstruct ReceiptFacts from tool.state event payloads.
pub fn rebuild_receipt_facts_from_tool_states(
    events: &[Value],
    workspace_before: Option<&WorkspaceTreeSnapshot>,
    workspace_after: Option<&WorkspaceTreeSnapshot>,
) -> ReceiptFacts {
    let mut records = Vec::new();
    for ev in events {
        let state = ev.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "completed" && state != "failed" {
            continue;
        }
        let name = ev
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let meta = ev.get("meta").cloned().unwrap_or(Value::Null);
        let output_val: Value = ev
            .get("output")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let output_truncated = ev
            .get("output_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let mut args = Value::Object(serde_json::Map::new());
        if let Some(path) = meta.get("path").and_then(Value::as_str) {
            args["path"] = json!(path);
        }
        if let Some(start) = meta.get("start_line").and_then(Value::as_u64) {
            args["start"] = json!(start);
        }
        if let Some(end) = meta.get("end_line").and_then(Value::as_u64) {
            args["end"] = json!(end);
        }
        if let Some(cmd) = meta.get("command").and_then(Value::as_str) {
            args["command"] = json!(cmd);
        }

        let result = if output_val.is_object() {
            output_val
        } else {
            meta.clone()
        };

        records.push(ReceiptToolRecord {
            tool_name: name.clone(),
            args,
            result: result.clone(),
            exit_code: result.get("exit_code").and_then(Value::as_i64).map(|v| v as i32),
            status: result.get("status").and_then(Value::as_str).map(str::to_owned),
            is_error: state == "failed",
            output_truncated_by_budget: output_truncated,
            is_ptc: name == "run_code",
            ptc_output_filtered_or_truncated: output_truncated,
            ptc_host_calls: Vec::new(),
            cwd: meta.get("cwd").and_then(Value::as_str).map(str::to_owned),
            env_overrides: BTreeMap::new(),
            dependency_versions: BTreeMap::new(),
            runtime_config_fingerprint: None,
            workspace_tree_at_exec: None,
            runtime_touched_files: Vec::new(),
            asserted_targets: Vec::new(),
        });
    }
    rebuild_receipt_facts(&ReceiptRebuildInput {
        records,
        workspace_before: workspace_before.cloned(),
        workspace_after: workspace_after.cloned(),
    })
}

/// 仅当 HarnessFeatures::receipt_facts 开启时，向工具结果附加 receipt_facts 客观字段（默认关闭）。
pub fn project_receipt_facts_for_tool<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    current: Cow<'a, Value>,
    _workspace_root: Option<&Path>,
) -> Cow<'a, Value> {
    if !matches!(
        tool_name,
        "bash" | "h.bash" | "verify_targets" | "h.verify_targets" | "patch_proof" | "h.patch_proof"
            | "edit" | "h.edit" | "write" | "h.write"
    ) {
        return current;
    }
    if !raw_value.is_object() {
        return current;
    }

    let rec = ReceiptToolRecord {
        tool_name: tool_name.to_owned(),
        args: Value::Null,
        result: raw_value.clone(),
        exit_code: raw_value
            .get("exit_code")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        status: raw_value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_error: false,
        ..Default::default()
    };
    let facts = rebuild_receipt_facts(&ReceiptRebuildInput {
        records: vec![rec],
        workspace_before: None,
        workspace_after: None,
    });
    let mut facts = facts;
    if matches!(tool_name, "bash" | "h.bash") {
        if let Some(changes) = raw_value.get("file_changes") {
            facts.file_changes = serde_json::from_value(changes.clone()).unwrap_or_default();
        }
    }
    let Ok(facts_val) = serde_json::to_value(&facts) else {
        return current;
    };
    let mut owned = current.into_owned();
    if let Some(obj) = owned.as_object_mut() {
        obj.remove("file_changes");
        obj.insert("receipt_facts".to_owned(), facts_val);
    }
    Cow::Owned(owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(s: &str) -> String {
        compute_blake3(s.as_bytes()).0
    }

    #[test]
    fn case_a_ptc_filtered_or_truncated_never_claims_model_visible() {
        let rev1 = hash_of("line1\nline2\n");
        let input = ReceiptRebuildInput {
            records: vec![ReceiptToolRecord {
                tool_name: "run_code".to_owned(),
                is_ptc: true,
                ptc_output_filtered_or_truncated: true,
                ptc_host_calls: vec![PtcHostCallRecord {
                    tool_name: "h.read".to_owned(),
                    args: json!({ "path": "src/app.py", "start": 1, "end": 200 }),
                    result: json!({
                        "path": "src/app.py",
                        "start_line": 1,
                        "end_line": 200,
                        "blake3": rev1,
                        "rev_short": &rev1[..8]
                    }),
                    is_error: false,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        let facts = rebuild_receipt_facts(&input);
        assert_eq!(facts.tool_accessed_ranges.len(), 1);
        assert_eq!(facts.tool_accessed_ranges[0].start_line, Some(1));
        assert_eq!(facts.tool_accessed_ranges[0].end_line, Some(200));
        assert_eq!(facts.tool_accessed_ranges[0].certainty, FactCertainty::Observed);

        assert_eq!(facts.model_visible_ranges.len(), 1);
        let mv = &facts.model_visible_ranges[0];
        assert!(mv.filtered_or_truncated_in_ptc);
        assert_eq!(mv.visibility, ModelVisibilityStatus::FilteredOrTruncatedInPtc);
        assert_eq!(mv.certainty, FactCertainty::Unknown);
        assert!(mv.start_line.is_none() && mv.end_line.is_none());
        assert!(facts
            .unknowns
            .contains(&"ptc_internal_read_filtered_or_truncated".to_owned()));
    }

    #[test]
    fn case_b_read_then_write_marks_prior_ranges_stale() {
        let rev1 = hash_of("v1");
        let rev2 = hash_of("v2");
        let input = ReceiptRebuildInput {
            records: vec![
                ReceiptToolRecord {
                    tool_name: "read".to_owned(),
                    args: json!({ "path": "src/lib.rs", "start": 1, "end": 100 }),
                    result: json!({
                        "path": "src/lib.rs",
                        "start_line": 1,
                        "end_line": 100,
                        "blake3": rev1,
                        "rev_short": &rev1[..8]
                    }),
                    ..Default::default()
                },
                ReceiptToolRecord {
                    tool_name: "edit".to_owned(),
                    args: json!({ "path": "src/lib.rs" }),
                    result: json!({
                        "path": "src/lib.rs",
                        "before_blake3": rev1,
                        "after_blake3": rev2
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let facts = rebuild_receipt_facts(&input);
        assert_eq!(facts.tool_accessed_ranges[0].stale, true);
        assert_eq!(facts.tool_accessed_ranges[0].certainty, FactCertainty::Stale);
        assert_eq!(facts.model_visible_ranges[0].stale, true);
        assert_eq!(facts.model_visible_ranges[0].certainty, FactCertainty::Stale);
        assert_eq!(facts.file_changes.len(), 1);
        assert_eq!(facts.file_changes[0].attribution, ChangeAttribution::ToolTracked);
    }

    #[test]
    fn case_c_bash_unattributed_write_captured_and_generated_artifacts_distinguished() {
        let before = WorkspaceTreeSnapshot::from_files(BTreeMap::from([
            ("src/main.py".to_owned(), hash_of("old")),
            ("src/keep.py".to_owned(), hash_of("keep")),
        ]));
        let after = WorkspaceTreeSnapshot::from_files(BTreeMap::from([
            ("src/main.py".to_owned(), hash_of("patched_by_bash")),
            ("src/keep.py".to_owned(), hash_of("keep")),
            (".pytest_cache/v/cache/lastfailed".to_owned(), hash_of("cache")),
            ("__pycache__/main.cpython-312.pyc".to_owned(), hash_of("pyc")),
        ]));
        let input = ReceiptRebuildInput {
            records: vec![ReceiptToolRecord {
                tool_name: "bash".to_owned(),
                args: json!({ "command": "python fix.py" }),
                result: json!({ "status": "succeeded", "exit_code": 0, "output": "ok" }),
                exit_code: Some(0),
                status: Some("succeeded".to_owned()),
                ..Default::default()
            }],
            workspace_before: Some(before),
            workspace_after: Some(after),
        };

        let facts = rebuild_receipt_facts(&input);
        let main_change = facts
            .file_changes
            .iter()
            .find(|c| c.path == "src/main.py")
            .expect("unattributed src/main.py change must be captured");
        assert_eq!(
            main_change.attribution,
            ChangeAttribution::UnattributedBashOrExternal
        );
        let cache_change = facts
            .file_changes
            .iter()
            .find(|c| c.path.contains(".pytest_cache"))
            .expect("generated artifact recorded separately");
        assert_eq!(cache_change.attribution, ChangeAttribution::GeneratedOrIgnored);
        assert!(facts
            .unknowns
            .contains(&"unattributed_workspace_file_change".to_owned()));
    }

    #[test]
    fn case_d_selector_passed_is_not_promoted_to_asserted_business_verification() {
        let input = ReceiptRebuildInput {
            records: vec![ReceiptToolRecord {
                tool_name: "bash".to_owned(),
                args: json!({ "command": "pytest -k test_save_state" }),
                result: json!({
                    "status": "succeeded",
                    "exit_code": 0,
                    "stdout": "=== 1 passed in 0.12s ===",
                    "stderr": ""
                }),
                exit_code: Some(0),
                status: Some("succeeded".to_owned()),
                runtime_touched_files: vec!["src/control_state_store.py".to_owned()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let facts = rebuild_receipt_facts(&input);
        assert_eq!(facts.verified_coverage.len(), 1);
        let cov = &facts.verified_coverage[0];
        assert_eq!(cov.selector_passed, vec!["-k test_save_state".to_owned()]);
        assert_eq!(
            cov.runtime_touched_files,
            vec!["src/control_state_store.py".to_owned()]
        );
        assert!(cov.asserted_targets.is_empty());
        assert!(!cov.is_full_suite);
        assert_ne!(cov.certainty, FactCertainty::Verified);
    }

    #[test]
    fn case_e_env_drift_scoped_check_and_secret_redaction() {
        let snap_exec = WorkspaceTreeSnapshot::from_files(BTreeMap::from([(
            "src/a.py".to_owned(),
            hash_of("v1"),
        )]));
        let snap_after = WorkspaceTreeSnapshot::from_files(BTreeMap::from([(
            "src/a.py".to_owned(),
            hash_of("v2"),
        )]));

        let mut env = BTreeMap::new();
        env.insert("API_TOKEN".to_owned(), "sk-secret-123456".to_owned());
        env.insert("PYTEST_DISABLE_PLUGIN_AUTOLOAD".to_owned(), "1".to_owned());

        let input = ReceiptRebuildInput {
            records: vec![ReceiptToolRecord {
                tool_name: "bash".to_owned(),
                args: json!({ "command": "API_KEY=secret123 pytest -k smoke --maxfail=1" }),
                result: json!({ "status": "succeeded", "exit_code": 0, "output": "1 passed in 0.1s" }),
                exit_code: Some(0),
                status: Some("succeeded".to_owned()),
                cwd: Some("D:\\Harness\\sub".to_owned()),
                env_overrides: env,
                workspace_tree_at_exec: Some(snap_exec.tree_blake3.clone()),
                ..Default::default()
            }],
            workspace_before: Some(snap_exec),
            workspace_after: Some(snap_after),
        };

        let facts = rebuild_receipt_facts(&input);
        let cov = &facts.verified_coverage[0];
        assert!(cov.env_conditions.is_scoped_check);
        assert!(!cov.is_full_suite);
        assert_eq!(cov.env_conditions.cwd.as_deref(), Some("D:/Harness/sub"));
        assert_eq!(
            cov.env_conditions.sanitized_env_overrides.get("API_TOKEN").map(String::as_str),
            Some(REDACTED_VALUE)
        );
        assert_eq!(
            cov.env_conditions
                .sanitized_env_overrides
                .get("PYTEST_DISABLE_PLUGIN_AUTOLOAD")
                .map(String::as_str),
            Some("1")
        );
        assert!(!cov.command.as_deref().unwrap().contains("secret123"));
        assert!(cov.env_conditions.stale);
        assert_eq!(cov.certainty, FactCertainty::Stale);
    }

    #[test]
    fn facts_and_judgment_remain_strictly_separated() {
        let receipt = FactBackedReceipt {
            facts: rebuild_receipt_facts(&ReceiptRebuildInput::default()),
            judgment: Some(ReceiptJudgment {
                root_cause_hypotheses: vec!["web _save_state bypasses ControlStateStore".to_owned()],
                refuting_evidence: vec![],
                remaining_blind_spots: vec!["web config endpoint not executed".to_owned()],
                next_actions: vec!["add integration test for _save_state".to_owned()],
            }),
        };
        let v = serde_json::to_value(&receipt).unwrap();
        assert!(v.get("facts").is_some());
        assert!(v.get("judgment").is_some());
        assert!(v["facts"].get("root_cause_hypotheses").is_none());
    }
}

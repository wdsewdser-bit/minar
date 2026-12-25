//! P3.1 TargetedVerify: controlled post-write targeted pytest verification.
//! Reuses exec.rs process-tree execution with timeout and output budget,
//! parses pytest results via output_summary.rs, compares against known
//! baseline failures without discarding baseline state changes. The tool
//! description says that a targeted pass is not a full-suite pass.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use harness_store::Store;
use harness_types::{BlobRef, HarnessFeatures};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::{combine_streams, execute_bash, resolve_workspace_cwd, BashOptions, BashResult, BashShell};
use crate::files::resolve_workspace_path;
use crate::jobs::{CancelToken, JobRegistry};
use crate::output_summary::{
    normalize_summary_path, parse_pytest_with_exact_evidence, strip_ansi, FailureSnippet, PytestDetailedParse,
    SummaryCounts, MAX_FAILURE_ITEMS,
};
use crate::ToolsError;

pub const DEFAULT_VERIFY_TARGETS_TIMEOUT_MS: u64 = 30_000;
pub const MAX_VERIFY_TARGETS_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_VERIFY_MAX_CAPTURE_BYTES: usize = 512 * 1024;
pub(crate) const MAX_EXACT_TARGETS: usize = 64;
/// Most passed and most skipped tests that a result lists; enough for every exact target.
const MAX_LISTED_TARGETS: usize = MAX_EXACT_TARGETS;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VerifyTargetsOptions {
    pub targets: Vec<String>,
    #[serde(default)]
    pub require_exact: bool,
    /// Additional workspace-relative source/config paths to bind. Selected
    /// pytest files are included automatically by the host.
    #[serde(default)]
    pub proof_paths: Option<Vec<String>>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_capture_bytes: Option<usize>,
    #[serde(default)]
    pub baseline_failures: Option<Vec<String>>,
    #[serde(skip)]
    pub cancel: Option<CancelToken>,
    /// Configured only by the host; never supplied by a tool invocation.
    #[serde(skip)]
    pub pytest_bin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineChanges {
    pub turned_green: Vec<String>,
    pub still_red: Vec<String>,
    pub not_run: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExactIncompleteReason {
    OutputIncomplete,
    MissingTargets,
    NotAllPassed,
    InconsistentReport,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactVerification {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nonpassing_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_reason: Option<ExactIncompleteReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationRevisionState {
    Bound,
    Changed,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationRevision {
    pub state: VerificationRevisionState,
    pub file_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyTargetsResult {
    pub status: String,
    pub targets: Vec<String>,
    pub passed_targets: Vec<String>,
    pub failed_targets: Vec<String>,
    pub skipped_targets: Vec<String>,
    /// Passed and skipped tests that the two lists leave out; `counts` has them all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omitted_targets: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<ExactVerification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<VerificationRevision>,
    pub counts: SummaryCounts,
    pub baseline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_failures: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_changes: Option<BaselineChanges>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_snippets: Vec<FailureSnippet>,
    pub parsed_ok: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_meta_ref: Option<BlobRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn validate_selector_token(raw: &str, field: &str) -> Result<String, ToolsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolsError::InvalidArgument(format!("verify_targets '{field}' entries must be non-empty")));
    }
    if trimmed
        .chars()
        .any(|c| matches!(c, '\0' | '\r' | '\n' | '"' | '&' | '|' | ';' | '<' | '>' | '^' | '%' | '!' | '`' | '$'))
    {
        return Err(ToolsError::InvalidArgument(format!(
            "verify_targets '{field}' contains disallowed shell characters: {trimmed}"
        )));
    }
    Ok(trimmed.to_owned())
}

fn quote_shell_arg(arg: &str) -> String {
    if cfg!(windows) {
        format!("\"{arg}\"")
    } else {
        let escaped = arg.replace('\'', "'\\''");
        format!("'{escaped}'")
    }
}

pub(crate) fn exact_node_parts(node_id: &str) -> Option<(&str, &str)> {
    let (file, node) = node_id.split_once("::")?;
    let selector = node.split_once('[').map_or(node, |(name, _)| name);
    (file.ends_with(".py")
        && !file.starts_with('-')
        && !node_id.chars().any(char::is_whitespace)
        && !selector.split("::").any(str::is_empty))
    .then_some((file, node))
}

fn exact_node_key(root: &Path, base: &Path, node_id: &str) -> Result<String, ToolsError> {
    let (file, node) = exact_node_parts(node_id).ok_or_else(|| {
        ToolsError::InvalidArgument(format!(
            "require_exact expects pytest node IDs like tests/test_x.py::test_y, got '{node_id}'"
        ))
    })?;
    let path = base.join(file);
    let path =
        path.to_str().ok_or_else(|| ToolsError::InvalidArgument("pytest node path is not valid UTF-8".to_owned()))?;
    let key = resolve_workspace_path(root, path)?.key;
    // A platform's path rules only apply to the file portion, not case names
    // or parameter IDs (e.g. [a/b] and [a\b] are distinct).
    Ok(format!("{key}::{node}"))
}

fn check_exact_evidence(
    root: &Path,
    cwd: &Path,
    expected: &[(String, String)],
    detailed: Option<&PytestDetailedParse>,
    process: &BashResult,
) -> ExactVerification {
    use ExactIncompleteReason::*;
    let evidence = detailed.and_then(|parsed| parsed.exact.as_ref());
    let mut seen = HashMap::<String, bool>::new();
    if let Some(evidence) = evidence {
        let report_base = match evidence.rootdir.as_deref() {
            Some(path) if Path::new(path).is_absolute() => resolve_workspace_cwd(root, Some(path)).ok(),
            Some(_) => None,
            None => Some(cwd.to_path_buf()),
        };
        if let Some(base) = report_base {
            for (node, passed) in &evidence.observed_cases {
                if let Ok(key) = exact_node_key(root, &base, node) {
                    *seen.entry(key).or_insert(true) &= passed;
                }
            }
        }
    }
    let mut missing_targets = Vec::new();
    let mut nonpassing_targets = Vec::new();
    for (target, key) in expected {
        match seen.get(key) {
            None => missing_targets.push(target.clone()),
            Some(&false) => nonpassing_targets.push(target.clone()),
            Some(_) => {}
        }
    }
    let incomplete_reason = if process.stdout_truncated
        || process.stderr_truncated
        || process.stdout_lossy
        || process.stderr_lossy
        || process.cleanup_incomplete
        || !evidence.is_some_and(|proof| proof.has_clean_footer)
    {
        Some(OutputIncomplete)
    } else if !nonpassing_targets.is_empty() {
        Some(NotAllPassed)
    } else if !missing_targets.is_empty() {
        Some(MissingTargets)
    } else if !detailed.is_some_and(|d| {
        d.collected_items == Some(expected.len())
            && d.counts.passed == expected.len()
            && d.counts.skipped == 0
            && d.failed_tests.is_empty()
            && d.skipped_tests.is_empty()
    }) || !evidence.is_some_and(|e| e.observed_cases.len() == expected.len())
    {
        Some(InconsistentReport)
    } else {
        None
    };
    ExactVerification { missing_targets, nonpassing_targets, incomplete_reason }
}

pub(crate) fn parse_verify_targets_args(
    args: &Value,
    cancel: Option<CancelToken>,
) -> Result<VerifyTargetsOptions, ToolsError> {
    let obj = args
        .as_object()
        .ok_or_else(|| ToolsError::InvalidArgument("verify_targets requires an object argument".to_owned()))?;
    let targets_arr = obj.get("targets").and_then(Value::as_array).ok_or_else(|| {
        ToolsError::InvalidArgument("verify_targets requires a non-empty 'targets' string array".to_owned())
    })?;
    if targets_arr.is_empty() {
        return Err(ToolsError::InvalidArgument("verify_targets 'targets' array must not be empty".to_owned()));
    }
    let mut targets = Vec::with_capacity(targets_arr.len());
    for item in targets_arr {
        let s = item.as_str().ok_or_else(|| {
            ToolsError::InvalidArgument("verify_targets 'targets' entries must be strings".to_owned())
        })?;
        targets.push(s.to_owned());
    }

    let require_exact = match obj.get("require_exact") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(ToolsError::InvalidArgument("verify_targets 'require_exact' must be a boolean".to_owned()))
        }
    };
    let proof_paths = match obj.get("proof_paths") {
        None => None,
        Some(value) => Some(serde_json::from_value::<Vec<String>>(value.clone()).map_err(|_| {
            ToolsError::InvalidArgument("verify_targets 'proof_paths' must be a string array".to_owned())
        })?),
    };

    let cwd = match obj.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(ToolsError::InvalidArgument("verify_targets 'cwd' must be a string".to_owned())),
    };

    let timeout_ms = match obj.get("timeout_ms") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                ToolsError::InvalidArgument("verify_targets 'timeout_ms' must be a positive integer".to_owned())
            })?;
            Some(v)
        }
        Some(_) => {
            return Err(ToolsError::InvalidArgument("verify_targets 'timeout_ms' must be an integer".to_owned()))
        }
    };

    let baseline_failures = match obj.get("baseline_failures") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => {
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ToolsError::InvalidArgument("verify_targets 'baseline_failures' entries must be strings".to_owned())
                })?;
                list.push(s.to_owned());
            }
            Some(list)
        }
        Some(_) => {
            return Err(ToolsError::InvalidArgument(
                "verify_targets 'baseline_failures' must be a string array".to_owned(),
            ))
        }
    };

    if obj.contains_key("pytest_bin") {
        return Err(ToolsError::InvalidArgument(
            "verify_targets uses the host's pytest executable; omit pytest_bin".to_owned(),
        ));
    }

    Ok(VerifyTargetsOptions {
        targets,
        require_exact,
        proof_paths,
        cwd,
        timeout_ms,
        max_capture_bytes: None,
        baseline_failures,
        cancel,
        pytest_bin: None,
    })
}

pub fn execute_verify_targets(
    workspace_root: &Path,
    opts: VerifyTargetsOptions,
    features: &HarnessFeatures,
    jobs: &JobRegistry,
    store: Option<&Store>,
) -> Result<VerifyTargetsResult, ToolsError> {
    let (command, bash, plan) = prepare_verify_targets(workspace_root, opts)?;
    let output = execute_bash(workspace_root, &command, bash, features, jobs, store)?;
    finish_verify_targets(workspace_root, features, plan, output)
}

// Everything needed to interpret the result is fixed before the process starts.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct VerifyPlan {
    normalized_targets: Vec<String>,
    cwd: std::path::PathBuf,
    exact_expected: Option<Vec<(String, String)>>,
    baseline_failures: Option<Vec<String>>,
}

pub(crate) fn prepare_verify_targets(
    workspace_root: &Path,
    opts: VerifyTargetsOptions,
) -> Result<(String, BashOptions, VerifyPlan), ToolsError> {
    if opts.targets.is_empty() {
        return Err(ToolsError::InvalidArgument("verify_targets requires at least one target selector".to_owned()));
    }

    let mut validated_targets = Vec::with_capacity(opts.targets.len());
    for raw_t in &opts.targets {
        validated_targets.push(validate_selector_token(raw_t, "targets")?);
    }
    let normalized_targets: Vec<String> = validated_targets.iter().map(|t| normalize_summary_path(t, None)).collect();

    let cwd = resolve_workspace_cwd(workspace_root, opts.cwd.as_deref())?;
    let exact_expected = if opts.require_exact {
        if validated_targets.len() > MAX_EXACT_TARGETS {
            return Err(ToolsError::InvalidArgument(format!(
                "require_exact accepts at most {MAX_EXACT_TARGETS} node IDs"
            )));
        }
        let mut unique = HashSet::new();
        let mut expected = Vec::new();
        for target in &validated_targets {
            let key = exact_node_key(workspace_root, &cwd, target)?;
            if !unique.insert(key.clone()) {
                return Err(ToolsError::InvalidArgument(format!("duplicate require_exact test node: {target}")));
            }
            expected.push((target.clone(), key));
        }
        Some(expected)
    } else {
        None
    };

    let pytest_bin = match opts.pytest_bin.as_deref() {
        Some(bin) => validate_selector_token(bin, "pytest_bin")?,
        None => "pytest".to_owned(),
    };

    if opts.timeout_ms == Some(0) {
        return Err(ToolsError::InvalidArgument("timeout_ms must be >= 1".to_owned()));
    }
    let timeout_ms = opts.timeout_ms.unwrap_or(DEFAULT_VERIFY_TARGETS_TIMEOUT_MS).min(MAX_VERIFY_TARGETS_TIMEOUT_MS);
    let max_capture_bytes = opts.max_capture_bytes.unwrap_or(DEFAULT_VERIFY_MAX_CAPTURE_BYTES).max(1024);

    let mut cmd_parts = Vec::with_capacity(validated_targets.len() + 2);
    let bin_needs_quote = pytest_bin.contains(' ');
    cmd_parts.push(if bin_needs_quote { quote_shell_arg(&pytest_bin) } else { pytest_bin.clone() });
    cmd_parts.push("-v".to_owned());
    if opts.require_exact {
        cmd_parts.push("--".to_owned());
    }
    for t in &validated_targets {
        cmd_parts.push(quote_shell_arg(t));
    }
    let joined = cmd_parts.join(" ");
    let cmd = if cfg!(windows) && bin_needs_quote { format!("\"{joined}\"") } else { joined };

    let bash = BashOptions {
        cwd: opts.cwd,
        timeout_ms: Some(timeout_ms),
        shell: BashShell::Auto,
        pipefail: false,
        cancel: opts.cancel,
        compress_override: Some(false),
        compress_config: None,
        max_capture_bytes: Some(max_capture_bytes),
        cleanup_timeout: None,
        hooks: Default::default(),
    };
    Ok((cmd, bash, VerifyPlan { normalized_targets, cwd, exact_expected, baseline_failures: opts.baseline_failures }))
}

pub(crate) fn finish_verify_targets(
    workspace_root: &Path,
    features: &HarnessFeatures,
    plan: VerifyPlan,
    bash_res: BashResult,
) -> Result<VerifyTargetsResult, ToolsError> {
    let VerifyPlan { normalized_targets, cwd, exact_expected, baseline_failures } = plan;
    let require_exact = exact_expected.is_some();

    let capture_truncated = bash_res.stdout_truncated || bash_res.stderr_truncated;
    let full_text = combine_streams(&bash_res.stdout, &bash_res.stderr);
    let clean_text = strip_ansi(&full_text);
    // Strict receipts use pytest's own stdout, never incidental stderr.
    let stdout_only = require_exact.then(|| strip_ansi(&bash_res.stdout));
    let detailed = parse_pytest_with_exact_evidence(
        stdout_only.as_deref().unwrap_or(&clean_text),
        bash_res.exit_code,
        true,
        require_exact,
        features.trace_bundling.then_some(cwd.as_path()),
    );
    let exact = exact_expected
        .as_ref()
        .map(|expected| check_exact_evidence(workspace_root, &cwd, expected, detailed.as_ref(), &bash_res));

    let (
        parsed_ok,
        mut passed_targets,
        failed_targets,
        mut skipped_targets,
        counts,
        mut failure_snippets,
        parsed_no_tests,
    ) = match detailed {
        Some(d) => (true, d.passed_tests, d.failed_tests, d.skipped_tests, d.counts, d.failures, d.no_tests_ran),
        None => (false, Vec::new(), Vec::new(), Vec::new(), SummaryCounts::default(), Vec::new(), false),
    };
    if failure_snippets.len() > MAX_FAILURE_ITEMS {
        failure_snippets.truncate(MAX_FAILURE_ITEMS);
    }

    if features.trace_bundling {
        // Limit path resolution to the bounded set that is actually emitted.
        // An unresolvable location must not fall back to a root-level namesake.
        for item in &mut failure_snippets {
            if item.line.is_some() {
                item.path = item
                    .path
                    .as_deref()
                    .and_then(|path| resolve_workspace_path(workspace_root, path).ok())
                    .map(|file| file.display);
            }
        }
    }

    let text_lower = clean_text.to_ascii_lowercase();
    let no_tests_ran = parsed_no_tests
        || bash_res.exit_code == Some(5)
        || (bash_res.exit_code == Some(4) && counts.passed == 0 && counts.failed == 0)
        || (counts.passed == 0
            && counts.failed == 0
            && counts.errors == 0
            && (text_lower.contains("no tests ran") || text_lower.contains("collected 0 items")));

    let status = if bash_res.timed_out {
        "timed_out"
    } else if bash_res.cancelled {
        "cancelled"
    } else if no_tests_ran {
        "no_match"
    } else if let Some(strict) = &exact {
        if bash_res.exit_code != Some(0) || counts.failed > 0 || counts.errors > 0 {
            "failed"
        } else if strict.incomplete_reason.is_some() {
            "incomplete"
        } else {
            "passed"
        }
    } else if bash_res.exit_code == Some(0)
        && counts.failed == 0
        && counts.errors == 0
        && (counts.passed > 0 || !passed_targets.is_empty())
    {
        "passed"
    } else {
        "failed"
    };

    let (baseline, new_failures, baseline_changes) = match baseline_failures {
        None => ("unknown".to_owned(), None, None),
        Some(raw_baseline) => {
            let mut baseline_list = Vec::new();
            let mut baseline_set = HashSet::new();
            for item in raw_baseline {
                let trimmed = item.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let norm = normalize_summary_path(trimmed, None);
                if baseline_set.insert(norm.clone()) {
                    baseline_list.push(norm);
                }
            }
            let passed_set: HashSet<&str> = passed_targets.iter().map(String::as_str).collect();
            let failed_set: HashSet<&str> = failed_targets.iter().map(String::as_str).collect();

            let new_fails: Vec<String> =
                failed_targets.iter().filter(|f| !baseline_set.contains(f.as_str())).cloned().collect();

            let mut turned_green = Vec::new();
            let mut still_red = Vec::new();
            let mut not_run = Vec::new();
            for b in baseline_list {
                if passed_set.contains(b.as_str()) {
                    turned_green.push(b);
                } else if failed_set.contains(b.as_str()) {
                    still_red.push(b);
                } else {
                    not_run.push(b);
                }
            }
            ("known".to_owned(), Some(new_fails), Some(BaselineChanges { turned_green, still_red, not_run }))
        }
    };

    let omitted: usize = [&mut passed_targets, &mut skipped_targets]
        .into_iter()
        .map(|list| {
            let all = list.len();
            list.truncate(MAX_LISTED_TARGETS);
            all - list.len()
        })
        .sum();
    Ok(VerifyTargetsResult {
        status: status.to_owned(),
        targets: normalized_targets,
        passed_targets,
        failed_targets,
        skipped_targets,
        omitted_targets: (omitted > 0).then_some(omitted),
        exact,
        revision: None,
        counts,
        baseline,
        new_failures,
        baseline_changes,
        failure_snippets,
        parsed_ok,
        timed_out: bash_res.timed_out,
        cancelled: bash_res.cancelled,
        exit_code: bash_res.exit_code,
        duration_ms: bash_res.duration_ms,
        output_truncated: capture_truncated,
        evidence_handle: bash_res.evidence_handle,
        output_ref: bash_res.output_ref,
        output_meta_ref: bash_res.output_meta_ref,
        warnings: bash_res.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_lists_every_failure_but_only_the_first_passed_tests() {
        let line = |i: usize, state: &str| format!("tests/test_a.py::test_{i} {state} [ 50%]");
        let mut out: Vec<_> = (0..MAX_LISTED_TARGETS + 6).map(|i| line(i, "PASSED")).collect();
        out.extend((100..170).map(|i| line(i, "FAILED")));
        out.push("==== 70 failed, 70 passed in 0.10s ====".to_owned());
        let bash = json!({"job_id":"j", "status":"failed", "exit_code":1, "timed_out":false, "cancelled":false,
            "compressed":false, "stdout":out.join("\n"), "stderr":"", "output":"", "stdout_lossy":false,
            "stderr_lossy":false, "duration_ms":5});
        let plan = VerifyPlan {
            normalized_targets: vec!["tests/test_a.py".to_owned()],
            cwd: std::path::PathBuf::from("."),
            exact_expected: None,
            baseline_failures: None,
        };
        let bash = serde_json::from_value(bash).unwrap();
        let result = finish_verify_targets(Path::new("."), &HarnessFeatures::default(), plan, bash).unwrap();
        assert_eq!((result.counts.passed, result.counts.failed), (70, 70));
        assert_eq!((result.passed_targets.len(), result.omitted_targets), (MAX_LISTED_TARGETS, Some(6)));
        assert_eq!(result.failed_targets.len(), 70);
    }
}

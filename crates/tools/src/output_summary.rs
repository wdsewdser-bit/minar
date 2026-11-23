//! Preserves command execution, exit_code, status, and output_ref blob untouched;
//! projects model-visible output when HarnessFeatures::pytest_summary is enabled and output_ref is present.

use std::borrow::Cow;
use std::sync::OnceLock;

use harness_types::BlobRef;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::exec::combine_streams;

/// 单条失败错误片段的最大字符数上限 / Maximum character count per failure snippet.
pub const MAX_FAILURE_SNIPPET_CHARS: usize = 240;

/// 摘要中最多列出的详细失败项条数 / Maximum number of failure items rendered in detail.
pub const MAX_FAILURE_ITEMS: usize = 25;

/// 单条失败测试或编译诊断的短错误片段 / Bounded error snippet for a single failed test or compiler diagnostic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSnippet {
    /// 归一化后的测试 ID 或诊断位置 / Normalized test ID or diagnostic location.
    pub id: String,
    /// 归一化后的文件路径（反斜杠已转为正斜杠）/ Normalized file path ('\\' -> '/').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 报错行号（若能提取）/ 1-based line number if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// 受长度上限约束的短错误片段 / Short error snippet bounded by MAX_FAILURE_SNIPPET_CHARS.
    pub snippet: String,
}

/// 通过/失败/跳过/错误计数汇总 / Pass, fail, skip, and error counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryCounts {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// 执行后结构化摘要元数据 / Post-execution structured summary metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredOutputSummary {
    /// 解析是否成功（失败时 fail-open 保留原正文且 parsed_ok = false）/ Whether structured parsing succeeded.
    pub parsed_ok: bool,
    /// 识别出的工具/日志类型（"pytest" | "rustc" | "tsc" | "unknown"）/ Detected log kind.
    pub kind: String,
    /// 命令终端状态（与原 BashResult.status 一致）/ Command execution status.
    pub status: String,
    /// 命令退出码（与原 BashResult.exit_code 一致）/ Command exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 通过计数 / Passed count.
    pub passed: usize,
    /// 失败计数 / Failed count.
    pub failed: usize,
    /// 跳过计数 / Skipped count.
    pub skipped: usize,
    /// 收集/编译错误计数 / Collection or compile error count.
    pub errors: usize,
    /// 结构化计数子对象 / Counts sub-object.
    pub counts: SummaryCounts,
    /// 归一化后的失败测试 ID 列表 / Normalized failed/error test IDs.
    pub failed_tests: Vec<String>,
    /// 每个失败项的短错误片段列表 / Bounded error snippets per failure.
    pub failures: Vec<FailureSnippet>,
    /// 原始输出是否在捕获阶段或流末尾被截断 / Whether the source output was truncated.
    pub truncated: bool,
    /// 指向原始输出 Blob 的引用（可用 h.evidence_slice 回读）/ Reference to the raw output blob.
    pub evidence_ref: BlobRef,
    /// 会话作用域的不透明证据句柄（可用 evidence_slice({ handle }) 回读）/ Opaque session-scoped evidence handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_handle: Option<String>,
    /// 原始捕获文本字符数 / Character count of the raw captured output.
    pub raw_chars: usize,
    /// 摘要后文本字符数 / Character count of the resulting output text.
    pub summary_chars: usize,
}

/// 路径归一化：将反斜杠转为正斜杠、剥离 rootdir 前缀与前导 "./"。
/// Normalize paths in test IDs and locations: convert '\\' to '/', strip optional rootdir prefix and leading "./".
pub fn normalize_summary_path(raw: &str, rootdir: Option<&str>) -> String {
    let mut s = raw.trim().replace('\\', "/");
    if let Some(root) = rootdir {
        let mut r = root.trim().replace('\\', "/");
        while r.ends_with('/') {
            r.pop();
        }
        if !r.is_empty()
            && s.len() > r.len()
            && s[..r.len()].eq_ignore_ascii_case(&r)
            && s.as_bytes().get(r.len()) == Some(&b'/')
        {
            s = s[(r.len() + 1)..].to_owned();
        }
    }
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_owned();
    }
    s
}

pub fn clamp_snippet_chars(raw: &str, max_chars: usize) -> String {
    let normalized = raw
        .replace('\\', "/")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    let count = normalized.chars().count();
    if count <= max_chars {
        normalized
    } else if max_chars <= 3 {
        normalized.chars().take(max_chars).collect()
    } else {
        let mut out: String = normalized.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    }
}

pub(crate) fn strip_ansi(text: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").expect("ansi regex"));
    re.replace_all(text, "").into_owned()
}

fn strip_trailing_warnings<'a>(output: &'a str, warnings: Option<&Value>) -> &'a str {
    let mut cur = output;
    if let Some(arr) = warnings.and_then(Value::as_array) {
        for w in arr.iter().rev() {
            if let Some(w_str) = w.as_str() {
                let tag = format!("[warning: {w_str}]");
                if let Some(stripped) = cur.strip_suffix(&tag) {
                    cur = stripped.strip_suffix('\n').unwrap_or(stripped);
                }
            }
        }
    }
    cur
}

fn extract_full_captured_text(raw: &Map<String, Value>) -> String {
    let stdout = raw.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = raw.get("stderr").and_then(Value::as_str).unwrap_or("");
    if !stdout.is_empty() || !stderr.is_empty() {
        return combine_streams(stdout, stderr);
    }
    let output = raw.get("output").and_then(Value::as_str).unwrap_or("");
    strip_trailing_warnings(output, raw.get("warnings")).replace("\r\n", "\n")
}

/// 在 P0a 投影之后对 bash/h.bash 结果执行结构化摘要投影。
/// 若 output_ref 为空或不存在，直接原样返回 base（不摘要）。
/// 若解析失败，fail-open 保留 base 的原正文并标注 parsed_ok = false。
pub fn project_bash_output_summary<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    base: Cow<'a, Value>,
) -> Cow<'a, Value> {
    project_bash_output_summary_inner(tool_name, raw_value, base, false)
}

/// 仅向 JS 宿主视图追加结构化摘要字段，不删除或改写 stdout/stderr/error_context/output 等原字段。
pub fn append_bash_output_summary<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    base: Cow<'a, Value>,
) -> Cow<'a, Value> {
    project_bash_output_summary_inner(tool_name, raw_value, base, true)
}

fn project_bash_output_summary_inner<'a>(
    tool_name: &str,
    raw_value: &'a Value,
    base: Cow<'a, Value>,
    additive_only: bool,
) -> Cow<'a, Value> {
    if !matches!(tool_name, "bash" | "h.bash") {
        return base;
    }
    let Some(raw) = raw_value.as_object() else {
        return base;
    };
    let Some(output_ref_val) = raw.get("output_ref") else {
        return base;
    };
    let Ok(evidence_ref) = BlobRef::deserialize(output_ref_val) else {
        return base;
    };
    if evidence_ref.blake3.trim().is_empty() {
        return base;
    }

    let evidence_handle = raw
        .get("evidence_handle")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let status_str = raw
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let exit_code = raw
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok());
    let capture_truncated = raw
        .get("stdout_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || raw
            .get("stderr_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let full_text = extract_full_captured_text(raw);
    let raw_chars = full_text.chars().count();
    let clean_text = strip_ansi(&full_text);

    let parsed = parse_pytest_output(
        &clean_text,
        &status_str,
        exit_code,
        capture_truncated,
        &evidence_ref,
        raw_chars,
    )
    .or_else(|| {
        parse_compiler_output(
            &clean_text,
            &status_str,
            exit_code,
            capture_truncated,
            &evidence_ref,
            raw_chars,
        )
    });

    let mut obj = match base {
        Cow::Borrowed(v) => v.as_object().cloned().unwrap_or_default(),
        Cow::Owned(v) => match v {
            Value::Object(m) => m,
            _ => return Cow::Borrowed(raw_value),
        },
    };

    match parsed {
        Some(mut summary) => {
            summary.evidence_handle = evidence_handle.clone();
            let mut rendered = render_structured_summary(&summary);
            if let Some(warnings) = raw.get("warnings").and_then(Value::as_array) {
                for w in warnings {
                    if let Some(w_str) = w.as_str() {
                        if !rendered.ends_with('\n') {
                            rendered.push('\n');
                        }
                        rendered.push_str(&format!("[warning: {w_str}]"));
                    }
                }
            }
            let summary_chars = rendered.chars().count();
            summary.summary_chars = summary_chars;
            // Rebuild header with final summary_chars count so text and metadata agree.
            let mut final_rendered = render_structured_summary(&summary);
            if let Some(warnings) = raw.get("warnings").and_then(Value::as_array) {
                for w in warnings {
                    if let Some(w_str) = w.as_str() {
                        if !final_rendered.ends_with('\n') {
                            final_rendered.push('\n');
                        }
                        final_rendered.push_str(&format!("[warning: {w_str}]"));
                    }
                }
            }
            summary.summary_chars = final_rendered.chars().count();

            if !additive_only {
                obj.remove("stdout");
                obj.remove("stderr");
                obj.remove("error_context");
                obj.insert("output".to_owned(), Value::String(final_rendered));
            }
            obj.insert("parsed_ok".to_owned(), Value::Bool(true));
            obj.insert(
                "evidence_ref".to_owned(),
                serde_json::to_value(&summary.evidence_ref).unwrap_or(Value::Null),
            );
            if let Some(ref h) = evidence_handle {
                obj.insert("evidence_handle".to_owned(), Value::String(h.clone()));
            }
            obj.insert("raw_chars".to_owned(), json!(summary.raw_chars));
            obj.insert("summary_chars".to_owned(), json!(summary.summary_chars));
            obj.insert(
                "summary".to_owned(),
                serde_json::to_value(&summary).unwrap_or(Value::Null),
            );
            Cow::Owned(Value::Object(obj))
        }
        None => {
            // Fail-open: keep original output & diagnostic fields intact, mark parsed_ok = false.
            let current_output_chars = obj
                .get("output")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(raw_chars);
            let fail_open_summary = StructuredOutputSummary {
                parsed_ok: false,
                kind: "unknown".to_owned(),
                status: status_str,
                exit_code,
                passed: 0,
                failed: 0,
                skipped: 0,
                errors: 0,
                counts: SummaryCounts::default(),
                failed_tests: Vec::new(),
                failures: Vec::new(),
                truncated: capture_truncated,
                evidence_ref: evidence_ref.clone(),
                evidence_handle: evidence_handle.clone(),
                raw_chars,
                summary_chars: current_output_chars,
            };
            obj.insert("parsed_ok".to_owned(), Value::Bool(false));
            obj.insert(
                "evidence_ref".to_owned(),
                serde_json::to_value(&evidence_ref).unwrap_or(Value::Null),
            );
            if let Some(ref h) = evidence_handle {
                obj.insert("evidence_handle".to_owned(), Value::String(h.clone()));
            }
            obj.insert("raw_chars".to_owned(), json!(raw_chars));
            obj.insert("summary_chars".to_owned(), json!(current_output_chars));
            obj.insert(
                "summary".to_owned(),
                serde_json::to_value(&fail_open_summary).unwrap_or(Value::Null),
            );
            Cow::Owned(Value::Object(obj))
        }
    }
}

fn render_structured_summary(s: &StructuredOutputSummary) -> String {
    let exit_part = match s.exit_code {
        Some(code) => format!("exit_code={code}"),
        None => "exit_code=null".to_owned(),
    };
    let mut lines = Vec::new();
    let handle_part = match &s.evidence_handle {
        Some(h) => format!(" | evidence_handle={h}"),
        None => String::new(),
    };
    lines.push(format!(
        "[{} summary: status={} {} | passed={} failed={} skipped={} errors={} | truncated={} | raw_chars={}->summary_chars={} | evidence_ref={}{}]",
        s.kind,
        s.status,
        exit_part,
        s.passed,
        s.failed,
        s.skipped,
        s.errors,
        s.truncated,
        s.raw_chars,
        s.summary_chars,
        s.evidence_ref.blake3,
        handle_part
    ));
    if !s.failed_tests.is_empty() {
        lines.push(format!("failed_tests: {}", s.failed_tests.join(", ")));
    }
    for f in s.failures.iter().take(MAX_FAILURE_ITEMS) {
        let loc = match (&f.path, f.line) {
            (Some(p), Some(l)) => format!(" ({p}:{l})"),
            (Some(p), None) => format!(" ({p})"),
            _ => String::new(),
        };
        lines.push(format!("- {}{}: {}", f.id, loc, f.snippet));
    }
    if s.failures.len() > MAX_FAILURE_ITEMS {
        let hint = match &s.evidence_handle {
            Some(h) => format!(
                "... ({} more failures omitted; use h.evidence_slice with handle \"{h}\" or evidence_ref)",
                s.failures.len() - MAX_FAILURE_ITEMS
            ),
            None => format!(
                "... ({} more failures omitted; use h.evidence_slice with evidence_ref)",
                s.failures.len() - MAX_FAILURE_ITEMS
            ),
        };
        lines.push(hint);
    }
    lines.join("\n")
}

fn parse_pytest_footer_line(line: &str) -> Option<SummaryCounts> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let inner = trimmed.trim_matches('=').trim();
    let (before_in, after_in) = inner.rsplit_once(" in ")?;
    let time_part = after_in.trim();
    // Validate "<float>s" or "<float>s (H:MM:SS)" or "<float> seconds"
    let secs_str = time_part
        .split_whitespace()
        .next()?
        .strip_suffix('s')
        .or_else(|| time_part.strip_suffix(" seconds"))?;
    if secs_str.is_empty() || !secs_str.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }

    let clauses_str = before_in.trim();
    if clauses_str.eq_ignore_ascii_case("no tests ran") {
        return Some(SummaryCounts::default());
    }

    let mut counts = SummaryCounts::default();
    let mut matched_core = false;
    for raw_clause in clauses_str.split(',') {
        let clause = raw_clause.trim();
        if clause.is_empty() {
            return None;
        }
        let mut parts = clause.split_whitespace();
        let num_str = parts.next()?;
        let num: usize = num_str.parse().ok()?;
        let label = parts.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        match label.as_str() {
            "passed" => {
                counts.passed += num;
                matched_core = true;
            }
            "failed" => {
                counts.failed += num;
                matched_core = true;
            }
            "skipped" => {
                counts.skipped += num;
                matched_core = true;
            }
            "error" | "errors" => {
                counts.errors += num;
                matched_core = true;
            }
            "xfailed" | "xpassed" => {
                matched_core = true;
            }
            "warning" | "warnings" | "deselected" | "rerun" | "reruns" | "subtests passed" => {}
            _ => return None,
        }
    }

    matched_core.then_some(counts)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PytestSection {
    HeaderOrProgress,
    Failures,
    Errors,
    ShortSummary,
    Warnings,
}

struct RawBlock {
    is_error_section: bool,
    title: String,
    lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PytestDetailedParse {
    pub summary: StructuredOutputSummary,
    pub passed_tests: Vec<String>,
    pub skipped_tests: Vec<String>,
    pub collected_items: Option<usize>,
    pub no_tests_ran: bool,
}

fn parse_pytest_output(
    text: &str,
    status_str: &str,
    exit_code: Option<i32>,
    capture_truncated: bool,
    evidence_ref: &BlobRef,
    raw_chars: usize,
) -> Option<StructuredOutputSummary> {
    parse_pytest_detailed(
        text,
        status_str,
        exit_code,
        capture_truncated,
        evidence_ref,
        raw_chars,
        false,
    )
    .map(|d| d.summary)
}

pub(crate) fn parse_pytest_detailed(
    text: &str,
    status_str: &str,
    exit_code: Option<i32>,
    capture_truncated: bool,
    evidence_ref: &BlobRef,
    raw_chars: usize,
    allow_empty_collection: bool,
) -> Option<PytestDetailedParse> {
    static VERBOSE_TEST_RE: OnceLock<Regex> = OnceLock::new();
    static VERBOSE_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static BLOCK_HEADER_RE: OnceLock<Regex> = OnceLock::new();
    static FILE_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static COLLECTED_RE: OnceLock<Regex> = OnceLock::new();

    let verbose_re = VERBOSE_TEST_RE.get_or_init(|| {
        Regex::new(
            r"^(\S+?\.py(?:::\S+)+)\s+(PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS)(?:\s+\(.*\))?(?:\s+\[\s*\d+%\])?\s*$",
        )
        .expect("verbose_re")
    });
    let verbose_prefix_re = VERBOSE_PREFIX_RE.get_or_init(|| {
        Regex::new(r"^(PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS)\s+(\S+?\.py(?:::\S+)+)(?:\s+-\s+(.*))?$")
            .expect("verbose_prefix_re")
    });
    let block_header_re = BLOCK_HEADER_RE.get_or_init(|| {
        Regex::new(r"^_{3,}\s+(.+?)\s+_{3,}$").expect("block_header_re")
    });
    let file_line_re = FILE_LINE_RE.get_or_init(|| {
        Regex::new(r"^((?:[A-Za-z]:[\\/])?[^\s:]+\.py):(\d+):\s*(.*)$").expect("file_line_re")
    });
    let collected_re = COLLECTED_RE.get_or_init(|| {
        Regex::new(r"^collected\s+(\d+)\s+items?(?:\s*/\s*(\d+)\s+errors?)?").expect("collected_re")
    });

    let mut has_session_header = false;
    let mut has_collected_line = false;
    let mut collected_items: Option<usize> = None;
    let mut collected_errors = 0usize;
    let mut has_internal_error = false;
    let mut rootdir: Option<String> = None;
    let mut footer_counts: Option<SummaryCounts> = None;
    let mut verbose_counts = SummaryCounts::default();
    let mut verbose_total = 0usize;
    let mut passed_tests: Vec<String> = Vec::new();
    let mut skipped_tests: Vec<String> = Vec::new();
    let mut failed_tests: Vec<String> = Vec::new();
    let mut short_summary_reasons: Vec<(String, Option<String>, bool)> = Vec::new();
    let mut section = PytestSection::HeaderOrProgress;
    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut current_block: Option<RawBlock> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("[warning: ") && trimmed.ends_with(']') {
            continue;
        }
        if trimmed.starts_with("INTERNALERROR>") {
            has_internal_error = true;
            continue;
        }

        // Check for footer line
        if let Some(fc) = parse_pytest_footer_line(trimmed) {
            if let Some(blk) = current_block.take() {
                blocks.push(blk);
            }
            footer_counts = Some(fc);
            continue;
        }

        // Section banners: === ... ===
        if trimmed.starts_with("===") && trimmed.ends_with("===") && trimmed.len() >= 10 {
            let banner = trimmed.trim_matches('=').trim().to_ascii_lowercase();
            if banner == "test session starts" {
                has_session_header = true;
                section = PytestSection::HeaderOrProgress;
                continue;
            } else if banner == "failures" {
                if let Some(blk) = current_block.take() {
                    blocks.push(blk);
                }
                section = PytestSection::Failures;
                continue;
            } else if banner == "errors" {
                if let Some(blk) = current_block.take() {
                    blocks.push(blk);
                }
                section = PytestSection::Errors;
                continue;
            } else if banner == "short test summary info" {
                if let Some(blk) = current_block.take() {
                    blocks.push(blk);
                }
                section = PytestSection::ShortSummary;
                continue;
            } else if banner == "warnings summary" {
                if let Some(blk) = current_block.take() {
                    blocks.push(blk);
                }
                section = PytestSection::Warnings;
                continue;
            }
        }

        if trimmed.starts_with("!!!") && trimmed.ends_with("!!!") && trimmed.contains("Interrupted:") {
            if let Some(blk) = current_block.take() {
                blocks.push(blk);
            }
            continue;
        }

        match section {
            PytestSection::HeaderOrProgress => {
                if let Some(rest) = trimmed.strip_prefix("rootdir:") {
                    let dir_part = rest
                        .split(", configfile:")
                        .next()
                        .unwrap_or(rest)
                        .split(", inifile:")
                        .next()
                        .unwrap_or(rest)
                        .trim();
                    if !dir_part.is_empty() {
                        rootdir = Some(dir_part.to_owned());
                    }
                    continue;
                }
                if let Some(caps) = collected_re.captures(trimmed) {
                    has_collected_line = true;
                    if let Some(item_m) = caps.get(1) {
                        if let Ok(n) = item_m.as_str().parse::<usize>() {
                            collected_items = Some(n);
                        }
                    }
                    if let Some(err_m) = caps.get(2) {
                        if let Ok(n) = err_m.as_str().parse::<usize>() {
                            collected_errors = collected_errors.max(n);
                        }
                    }
                    continue;
                }
                if let Some(caps) = verbose_re.captures(trimmed) {
                    let raw_id = caps.get(1).unwrap().as_str();
                    let status = caps.get(2).unwrap().as_str();
                    let norm_id = normalize_summary_path(raw_id, rootdir.as_deref());
                    verbose_total += 1;
                    match status {
                        "PASSED" | "XPASS" => {
                            verbose_counts.passed += 1;
                            if !passed_tests.contains(&norm_id) {
                                passed_tests.push(norm_id);
                            }
                        }
                        "FAILED" => {
                            verbose_counts.failed += 1;
                            if !failed_tests.contains(&norm_id) {
                                failed_tests.push(norm_id);
                            }
                        }
                        "SKIPPED" | "XFAIL" => {
                            verbose_counts.skipped += 1;
                            if !skipped_tests.contains(&norm_id) {
                                skipped_tests.push(norm_id);
                            }
                        }
                        "ERROR" => {
                            verbose_counts.errors += 1;
                            if !failed_tests.contains(&norm_id) {
                                failed_tests.push(norm_id);
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            PytestSection::Failures | PytestSection::Errors => {
                if let Some(caps) = block_header_re.captures(trimmed) {
                    if let Some(blk) = current_block.take() {
                        blocks.push(blk);
                    }
                    let title = caps.get(1).unwrap().as_str().trim().to_owned();
                    current_block = Some(RawBlock {
                        is_error_section: section == PytestSection::Errors,
                        title,
                        lines: Vec::new(),
                    });
                } else if let Some(blk) = current_block.as_mut() {
                    blk.lines.push(line.to_owned());
                }
            }
            PytestSection::ShortSummary => {
                if let Some(caps) = verbose_prefix_re.captures(trimmed) {
                    let status = caps.get(1).unwrap().as_str();
                    let raw_id = caps.get(2).unwrap().as_str();
                    let reason = caps.get(3).map(|m| m.as_str().trim().to_owned());
                    let norm_id = normalize_summary_path(raw_id, rootdir.as_deref());
                    if matches!(status, "FAILED" | "ERROR") {
                        if !failed_tests.contains(&norm_id) {
                            failed_tests.push(norm_id.clone());
                        }
                        short_summary_reasons.push((norm_id, reason, status == "ERROR"));
                    }
                } else if let Some(rest) = trimmed
                    .strip_prefix("FAILED ")
                    .or_else(|| trimmed.strip_prefix("ERROR "))
                {
                    let is_err = trimmed.starts_with("ERROR ");
                    let (raw_id, reason) = match rest.split_once(" - ") {
                        Some((id, r)) => (id.trim(), Some(r.trim().to_owned())),
                        None => (rest.trim(), None),
                    };
                    if !raw_id.is_empty() {
                        let norm_id = normalize_summary_path(raw_id, rootdir.as_deref());
                        if !failed_tests.contains(&norm_id) {
                            failed_tests.push(norm_id.clone());
                        }
                        short_summary_reasons.push((norm_id, reason, is_err));
                    }
                }
            }
            PytestSection::Warnings => {}
        }
    }

    if let Some(blk) = current_block.take() {
        blocks.push(blk);
    }

    // Decide whether this is a valid recognizable pytest output.
    let has_footer = footer_counts.is_some();
    let empty_collection = allow_empty_collection
        && (exit_code == Some(5) || (has_collected_line && collected_items == Some(0)));
    let has_evidence_of_tests = has_footer
        || verbose_total > 0
        || !blocks.is_empty()
        || !short_summary_reasons.is_empty()
        || empty_collection;
    if !has_evidence_of_tests {
        return None;
    }
    if has_internal_error && !has_footer && verbose_total == 0 && blocks.is_empty() {
        return None;
    }

    // Process failure & error blocks into FailureSnippets.
    let mut failures: Vec<FailureSnippet> = Vec::new();
    let mut block_failures = 0usize;
    let mut block_errors = 0usize;

    for blk in &blocks {
        if blk.is_error_section {
            block_errors += 1;
        } else {
            block_failures += 1;
        }

        let mut loc_path: Option<String> = None;
        let mut loc_line: Option<usize> = None;
        let mut e_lines: Vec<String> = Vec::new();
        let mut pointer_line: Option<String> = None;
        let mut fallback_lines: Vec<String> = Vec::new();

        for l in &blk.lines {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            if let Some(rest) = l.strip_prefix("E ").or_else(|| l.strip_prefix("E\t")) {
                let msg = rest.trim();
                if !msg.is_empty() {
                    e_lines.push(msg.to_owned());
                }
                continue;
            }
            if let Some(rest) = l.strip_prefix("> ").or_else(|| l.strip_prefix(">\t")) {
                let code = rest.trim();
                if !code.is_empty() {
                    pointer_line = Some(code.to_owned());
                }
                continue;
            }
            if let Some(caps) = file_line_re.captures(t) {
                let raw_p = caps.get(1).unwrap().as_str();
                let ln = caps.get(2).unwrap().as_str().parse::<usize>().ok();
                let norm_p = normalize_summary_path(raw_p, rootdir.as_deref());
                loc_path = Some(norm_p);
                loc_line = ln;
                let suffix = caps.get(3).map(|m| m.as_str().trim()).unwrap_or("");
                if !suffix.is_empty() && !suffix.starts_with("in ") {
                    fallback_lines.push(suffix.to_owned());
                }
                continue;
            }
            fallback_lines.push(t.to_owned());
        }

        // Resolve canonical normalized ID for this block.
        let id = resolve_block_test_id(
            &blk.title,
            loc_path.as_deref(),
            rootdir.as_deref(),
            &failed_tests,
        );
        if !failed_tests.contains(&id) {
            failed_tests.push(id.clone());
        }
        if loc_path.is_none() {
            if let Some(file_part) = id.split("::").next() {
                if file_part.ends_with(".py") {
                    loc_path = Some(file_part.to_owned());
                }
            }
        }

        let raw_snippet = if !e_lines.is_empty() {
            if let Some(ptr) = &pointer_line {
                format!("{ptr} => {}", e_lines.join("; "))
            } else {
                e_lines.join("; ")
            }
        } else if let Some(ptr) = &pointer_line {
            ptr.clone()
        } else if !fallback_lines.is_empty() {
            let start = fallback_lines.len().saturating_sub(2);
            fallback_lines[start..].join("; ")
        } else {
            blk.title.clone()
        };

        let snippet = clamp_snippet_chars(&raw_snippet, MAX_FAILURE_SNIPPET_CHARS);
        failures.push(FailureSnippet {
            id,
            path: loc_path,
            line: loc_line,
            snippet,
        });
    }

    // Merge short test summary info items that weren't in blocks (or enrich existing ones).
    let mut summary_error_items = 0usize;
    let mut summary_fail_items = 0usize;
    for (norm_id, reason, is_err) in short_summary_reasons {
        if is_err {
            summary_error_items += 1;
        } else {
            summary_fail_items += 1;
        }
        if let Some(existing) = failures.iter_mut().find(|f| {
            f.id == norm_id
                || norm_id.ends_with(&format!("::{}", f.id))
                || f.id.ends_with(&format!("::{norm_id}"))
        }) {
            existing.id = norm_id.clone();
            if existing.snippet.is_empty() {
                if let Some(r) = reason {
                    existing.snippet = clamp_snippet_chars(&r, MAX_FAILURE_SNIPPET_CHARS);
                }
            }
        } else {
            let path = norm_id
                .split("::")
                .next()
                .filter(|p| p.ends_with(".py"))
                .map(str::to_owned);
            let snippet = clamp_snippet_chars(
                reason.as_deref().unwrap_or(if is_err {
                    "collection/setup error"
                } else {
                    "test failed"
                }),
                MAX_FAILURE_SNIPPET_CHARS,
            );
            failures.push(FailureSnippet {
                id: norm_id,
                path,
                line: None,
                snippet,
            });
        }
    }

    // Ensure every failed_test has a FailureSnippet entry.
    for ft in &failed_tests {
        if !failures.iter().any(|f| &f.id == ft) {
            let path = ft
                .split("::")
                .next()
                .filter(|p| p.ends_with(".py"))
                .map(str::to_owned);
            failures.push(FailureSnippet {
                id: ft.clone(),
                path,
                line: None,
                snippet: "test failed".to_owned(),
            });
        }
    }

    let counts = match footer_counts {
        Some(fc) => fc,
        None => SummaryCounts {
            passed: verbose_counts.passed,
            failed: verbose_counts
                .failed
                .max(block_failures)
                .max(summary_fail_items),
            skipped: verbose_counts.skipped,
            errors: verbose_counts
                .errors
                .max(block_errors)
                .max(summary_error_items)
                .max(collected_errors),
        },
    };

    // If the footer line was missing (e.g. output cut off mid-run), mark truncated = true.
    let truncated = capture_truncated || !has_footer;
    let _ = has_session_header;
    let _ = has_collected_line;

    let no_tests_ran = (exit_code == Some(5))
        || (collected_items == Some(0)
            && counts.errors == 0
            && counts.passed == 0
            && counts.failed == 0);
    let summary = StructuredOutputSummary {
        parsed_ok: true,
        kind: "pytest".to_owned(),
        status: status_str.to_owned(),
        exit_code,
        passed: counts.passed,
        failed: counts.failed,
        skipped: counts.skipped,
        errors: counts.errors,
        counts,
        failed_tests,
        failures,
        truncated,
        evidence_ref: evidence_ref.clone(),
        evidence_handle: None,
        raw_chars,
        summary_chars: 0,
    };
    Some(PytestDetailedParse {
        summary,
        passed_tests,
        skipped_tests,
        collected_items,
        no_tests_ran,
    })
}

fn resolve_block_test_id(
    raw_title: &str,
    loc_path: Option<&str>,
    rootdir: Option<&str>,
    known_failed_tests: &[String],
) -> String {
    let title = raw_title
        .strip_prefix("ERROR collecting ")
        .or_else(|| raw_title.strip_prefix("ERROR at setup of "))
        .or_else(|| raw_title.strip_prefix("ERROR at teardown of "))
        .unwrap_or(raw_title)
        .trim();

    if title.ends_with(".py") || title.contains("::") {
        return normalize_summary_path(title, rootdir);
    }

    // Pytest block headers use dots for class methods (e.g. "TestSuite.test_item"), while nodeids use "::".
    let colon_title = title.replace('.', "::");
    let suffix = format!("::{colon_title}");
    for known in known_failed_tests {
        if known.ends_with(&suffix) {
            if let Some(lp) = loc_path {
                if known.starts_with(lp) {
                    return known.clone();
                }
            } else {
                return known.clone();
            }
        }
    }

    if let Some(lp) = loc_path {
        format!("{lp}::{colon_title}")
    } else {
        normalize_summary_path(&colon_title, rootdir)
    }
}

fn parse_compiler_output(
    text: &str,
    status_str: &str,
    exit_code: Option<i32>,
    capture_truncated: bool,
    evidence_ref: &BlobRef,
    raw_chars: usize,
) -> Option<StructuredOutputSummary> {
    static RUSTC_ERR_RE: OnceLock<Regex> = OnceLock::new();
    static RUSTC_LOC_RE: OnceLock<Regex> = OnceLock::new();
    static TSC_ERR_RE: OnceLock<Regex> = OnceLock::new();

    let rustc_err_re = RUSTC_ERR_RE.get_or_init(|| {
        Regex::new(r"^error(?:\[(E\d+)\])?:\s+(.+)$").expect("rustc_err_re")
    });
    let rustc_loc_re = RUSTC_LOC_RE.get_or_init(|| {
        Regex::new(r"^\s*-->\s+((?:[A-Za-z]:[\\/])?[^:\n]+):(\d+):(\d+)\s*$").expect("rustc_loc_re")
    });
    let tsc_err_re = TSC_ERR_RE.get_or_init(|| {
        Regex::new(r"^((?:[A-Za-z]:[\\/])?[^\s(:]+)(?:\((\d+),\d+\)|:(\d+):\d+)\s*[-:]\s*error\s+(TS\d+):\s+(.+)$")
            .expect("tsc_err_re")
    });

    let mut rustc_failures: Vec<FailureSnippet> = Vec::new();
    let mut pending_rustc: Option<(Option<String>, String)> = None;
    let mut tsc_failures: Vec<FailureSnippet> = Vec::new();

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if let Some(caps) = rustc_err_re.captures(trimmed) {
            let code = caps.get(1).map(|m| m.as_str().to_owned());
            let msg = caps.get(2).unwrap().as_str().trim().to_owned();
            if !msg.starts_with("could not compile") && !msg.starts_with("aborting due to") {
                pending_rustc = Some((code, msg));
            }
            continue;
        }
        if let Some(caps) = rustc_loc_re.captures(raw_line) {
            if let Some((code, msg)) = pending_rustc.take() {
                let norm_path = normalize_summary_path(caps.get(1).unwrap().as_str(), None);
                let line = caps.get(2).unwrap().as_str().parse::<usize>().ok();
                let id = match (&code, line) {
                    (Some(c), Some(l)) => format!("{norm_path}:{l}:{c}"),
                    (None, Some(l)) => format!("{norm_path}:{l}"),
                    _ => norm_path.clone(),
                };
                let snippet = clamp_snippet_chars(&msg, MAX_FAILURE_SNIPPET_CHARS);
                rustc_failures.push(FailureSnippet {
                    id,
                    path: Some(norm_path),
                    line,
                    snippet,
                });
            }
            continue;
        }
        if let Some(caps) = tsc_err_re.captures(trimmed) {
            let norm_path = normalize_summary_path(caps.get(1).unwrap().as_str(), None);
            let line = caps
                .get(2)
                .or_else(|| caps.get(3))
                .and_then(|m| m.as_str().parse::<usize>().ok());
            let code = caps.get(4).unwrap().as_str();
            let msg = caps.get(5).unwrap().as_str();
            let id = match line {
                Some(l) => format!("{norm_path}:{l}:{code}"),
                None => format!("{norm_path}:{code}"),
            };
            let snippet = clamp_snippet_chars(&format!("{code}: {msg}"), MAX_FAILURE_SNIPPET_CHARS);
            tsc_failures.push(FailureSnippet {
                id,
                path: Some(norm_path),
                line,
                snippet,
            });
        }
    }

    if !rustc_failures.is_empty() {
        let failed_tests: Vec<String> = rustc_failures.iter().map(|f| f.id.clone()).collect();
        let errors = rustc_failures.len();
        let counts = SummaryCounts {
            passed: 0,
            failed: 0,
            skipped: 0,
            errors,
        };
        return Some(StructuredOutputSummary {
            parsed_ok: true,
            kind: "rustc".to_owned(),
            status: status_str.to_owned(),
            exit_code,
            passed: 0,
            failed: 0,
            skipped: 0,
            errors,
            counts,
            failed_tests,
            failures: rustc_failures,
            truncated: capture_truncated,
            evidence_ref: evidence_ref.clone(),
            evidence_handle: None,
            raw_chars,
            summary_chars: 0,
        });
    }

    if !tsc_failures.is_empty() {
        let failed_tests: Vec<String> = tsc_failures.iter().map(|f| f.id.clone()).collect();
        let errors = tsc_failures.len();
        let counts = SummaryCounts {
            passed: 0,
            failed: 0,
            skipped: 0,
            errors,
        };
        return Some(StructuredOutputSummary {
            parsed_ok: true,
            kind: "tsc".to_owned(),
            status: status_str.to_owned(),
            exit_code,
            passed: 0,
            failed: 0,
            skipped: 0,
            errors,
            counts,
            failed_tests,
            failures: tsc_failures,
            truncated: capture_truncated,
            evidence_ref: evidence_ref.clone(),
            evidence_handle: None,
            raw_chars,
            summary_chars: 0,
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_view::{project_tool_result, project_tool_result_with_features};
    use harness_types::HarnessFeatures;

    fn make_bash_value(status: &str, exit_code: i32, stdout: &str, stderr: &str, output: &str, truncated: bool) -> Value {
        let combined = combine_streams(stdout, stderr);
        let blob = BlobRef::from_bytes(combined.as_bytes(), "text/plain; charset=utf-8");
        json!({
            "job_id": "job-pytest-test",
            "status": status,
            "exit_code": exit_code,
            "timed_out": false,
            "cancelled": false,
            "compressed": false,
            "stdout": stdout,
            "stderr": stderr,
            "output": output,
            "stdout_lossy": false,
            "stderr_lossy": false,
            "stdout_truncated": truncated,
            "stderr_truncated": false,
            "cleanup_incomplete": false,
            "duration_ms": 120,
            "output_ref": blob,
        })
    }

    fn features_on() -> HarnessFeatures {
        let mut f = HarnessFeatures::ultra_saver();
        f.pytest_summary = true;
        f
    }

    #[test]
    fn feature_off_is_byte_for_byte_identical_to_p0a() {
        let off = HarnessFeatures::ultra_saver();
        assert!(!off.pytest_summary);

        let sample_ok = "============================= test session starts =============================\ncollected 2 items\n\ntests/test_a.py::test_1 PASSED [ 50%]\ntests/test_a.py::test_2 PASSED [100%]\n\n============================== 2 passed in 0.03s ==============================";
        let raw_ok = make_bash_value("succeeded", 0, sample_ok, "", sample_ok, false);
        let p0_ok = serde_json::to_vec(project_tool_result("bash", &raw_ok).as_ref()).unwrap();
        let p1_off_ok = serde_json::to_vec(project_tool_result_with_features("bash", &raw_ok, &off).as_ref()).unwrap();
        assert_eq!(p0_ok, p1_off_ok);

        let sample_fail = "============================= test session starts =============================\ncollected 1 item\n\ntests/test_a.py::test_1 FAILED [100%]\n\n============================== 1 failed in 0.05s ==============================";
        let raw_fail = make_bash_value("failed", 1, sample_fail, "", "extracted error snippet", false);
        let p0_fail = serde_json::to_vec(project_tool_result("bash", &raw_fail).as_ref()).unwrap();
        let p1_off_fail = serde_json::to_vec(project_tool_result_with_features("bash", &raw_fail, &off).as_ref()).unwrap();
        assert_eq!(p0_fail, p1_off_fail);
    }

    #[test]
    fn sample_1_all_passed_and_sample_5_q_vs_v_formats() {
        let f = features_on();

        // -v format (all passed + 1 skipped)
        let v_out = "\
============================= test session starts =============================
platform win32 -- Python 3.12.2, pytest-8.3.2, pluggy-1.5.0
rootdir: D:\\workspace\\proj
collected 4 items

tests\\unit\\test_math.py::test_add PASSED                               [ 25%]
tests\\unit\\test_math.py::test_sub PASSED                               [ 50%]
tests\\unit\\test_math.py::test_mul PASSED                               [ 75%]
tests\\unit\\test_math.py::test_skip SKIPPED (win32 skip)                [100%]

======================== 3 passed, 1 skipped in 0.04s =========================";
        let raw_v = make_bash_value("succeeded", 0, v_out, "", v_out, false);
        let proj_v = project_tool_result_with_features("bash", &raw_v, &f);
        assert_eq!(proj_v["status"], "succeeded");
        assert_eq!(proj_v["exit_code"], 0);
        assert_eq!(proj_v["parsed_ok"], true);
        assert_eq!(proj_v["summary"]["kind"], "pytest");
        assert_eq!(proj_v["summary"]["passed"], 3);
        assert_eq!(proj_v["summary"]["failed"], 0);
        assert_eq!(proj_v["summary"]["skipped"], 1);
        assert_eq!(proj_v["summary"]["errors"], 0);
        assert_eq!(proj_v["summary"]["failed_tests"], json!([]));
        assert_eq!(proj_v["summary"]["truncated"], false);
        assert_eq!(proj_v["evidence_ref"], raw_v["output_ref"]);
        assert_eq!(proj_v["raw_chars"], v_out.chars().count());
        assert_eq!(
            proj_v["summary_chars"],
            proj_v["output"].as_str().unwrap().chars().count()
        );
        assert!(proj_v.get("stdout").is_none());
        assert!(proj_v.get("stderr").is_none());

        // -q format (quiet mode without === banners)
        let q_out = "\
..F.s                                                                    [100%]
================================== FAILURES ===================================
___________________________ TestCalc.test_divide_by_zero ______________________
tests\\unit\\test_calc.py:19: in test_divide_by_zero
    return divide(10, 0)
E   ZeroDivisionError: division by zero
=========================== short test summary info ===========================
FAILED tests\\unit\\test_calc.py::TestCalc::test_divide_by_zero - ZeroDivisionError: division by zero
1 failed, 3 passed, 1 skipped in 0.06s";
        let raw_q = make_bash_value("failed", 1, q_out, "", "local extract only", false);
        let proj_q = project_tool_result_with_features("bash", &raw_q, &f);
        assert_eq!(proj_q["status"], "failed");
        assert_eq!(proj_q["exit_code"], 1);
        assert_eq!(proj_q["parsed_ok"], true);
        assert_eq!(proj_q["summary"]["passed"], 3);
        assert_eq!(proj_q["summary"]["failed"], 1);
        assert_eq!(proj_q["summary"]["skipped"], 1);
        assert_eq!(proj_q["summary"]["errors"], 0);
        assert_eq!(
            proj_q["summary"]["failed_tests"],
            json!(["tests/unit/test_calc.py::TestCalc::test_divide_by_zero"])
        );
        assert_eq!(proj_q["summary"]["failures"][0]["path"], "tests/unit/test_calc.py");
        assert_eq!(proj_q["summary"]["failures"][0]["line"], 19);
        assert!(proj_q["summary"]["failures"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("ZeroDivisionError: division by zero"));
    }

    #[test]
    fn sample_2_failures_with_path_normalization_snippet_cap_and_exec_trap() {
        let f = features_on();
        let long_msg = "X".repeat(400);
        let fail_out = format!(
            "\
============================= test session starts =============================
platform win32 -- Python 3.12.2, pytest-8.3.2, pluggy-1.5.0
rootdir: D:\\Harness\\work, configfile: pyproject.toml
collected 3 items

D:\\Harness\\work\\tests\\sub\\test_api.py::test_health PASSED           [ 33%]
D:\\Harness\\work\\tests\\sub\\test_api.py::test_auth FAILED             [ 66%]
.\\tests\\sub\\test_api.py::TestOrder::test_limit FAILED                 [100%]

================================== FAILURES ===================================
__________________________________ test_auth __________________________________

    def test_auth():
        token = login()
>       assert token == 'expected', '{long_msg}'
E       AssertionError: {long_msg}
E       assert 'actual' == 'expected'

D:\\Harness\\work\\tests\\sub\\test_api.py:42: AssertionError
_____________________________ TestOrder.test_limit ____________________________

    def test_limit():
>       raise ValueError('limit exceeded in .\\tests\\sub\\test_api.py')
E       ValueError: limit exceeded in .\\tests\\sub\\test_api.py

tests\\sub\\test_api.py:88: ValueError
=========================== short test summary info ===========================
FAILED D:\\Harness\\work\\tests\\sub\\test_api.py::test_auth - AssertionError: {long_msg}
FAILED .\\tests\\sub\\test_api.py::TestOrder::test_limit - ValueError: limit exceeded
========================= 2 failed, 1 passed in 0.22s ========================="
        );

        // Simulate exec.rs failed branch trap: compressed=false, but output field is only a partial extract!
        let mut raw = make_bash_value(
            "failed",
            1,
            &fail_out,
            "",
            "[error context: lines 10..20 of 40]",
            false,
        );
        raw["error_context"] = json!({
            "rendered": "[error context]",
            "snippets": [],
            "total_lines": 40,
            "error_lines_detected": [15]
        });

        let proj = project_tool_result_with_features("bash", &raw, &f);
        assert_eq!(proj["status"], "failed");
        assert_eq!(proj["exit_code"], 1);
        assert_eq!(proj["parsed_ok"], true);
        assert_eq!(proj["summary"]["passed"], 1);
        assert_eq!(proj["summary"]["failed"], 2);
        assert_eq!(
            proj["summary"]["failed_tests"],
            json!([
                "tests/sub/test_api.py::test_auth",
                "tests/sub/test_api.py::TestOrder::test_limit"
            ])
        );
        let failures = proj["summary"]["failures"].as_array().unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0]["id"], "tests/sub/test_api.py::test_auth");
        assert_eq!(failures[0]["path"], "tests/sub/test_api.py");
        assert_eq!(failures[0]["line"], 42);
        let snip0 = failures[0]["snippet"].as_str().unwrap();
        assert!(
            snip0.chars().count() <= MAX_FAILURE_SNIPPET_CHARS,
            "snippet length {} exceeded cap {}",
            snip0.chars().count(),
            MAX_FAILURE_SNIPPET_CHARS
        );
        assert!(snip0.ends_with("..."));
        assert!(!snip0.contains('\\'));
        assert!(proj.get("error_context").is_none());
    }

    #[test]
    fn sample_3_collection_error() {
        let f = features_on();
        let coll_out = "\
============================= test session starts =============================
platform win32 -- Python 3.12.2, pytest-8.3.2, pluggy-1.5.0
rootdir: D:\\repo
collected 0 items / 1 error

=================================== ERRORS ====================================
_________________ ERROR collecting tests\\broken\\test_import.py ________________
ImportError while importing test module 'D:\\repo\\tests\\broken\\test_import.py'.
Traceback:
tests\\broken\\test_import.py:4: in <module>
    import nonexistent_module_xyz
E   ModuleNotFoundError: No module named 'nonexistent_module_xyz'
=========================== short test summary info ===========================
ERROR tests\\broken\\test_import.py
!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!
============================== 1 error in 0.08s ===============================";

        let raw = make_bash_value("failed", 2, coll_out, "", "partial error context", false);
        let proj = project_tool_result_with_features("bash", &raw, &f);
        assert_eq!(proj["status"], "failed");
        assert_eq!(proj["exit_code"], 2);
        assert_eq!(proj["parsed_ok"], true);
        assert_eq!(proj["summary"]["passed"], 0);
        assert_eq!(proj["summary"]["failed"], 0);
        assert_eq!(proj["summary"]["errors"], 1);
        assert_eq!(
            proj["summary"]["failed_tests"],
            json!(["tests/broken/test_import.py"])
        );
        assert_eq!(proj["summary"]["failures"][0]["path"], "tests/broken/test_import.py");
        assert_eq!(proj["summary"]["failures"][0]["line"], 4);
        assert!(proj["summary"]["failures"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("ModuleNotFoundError: No module named 'nonexistent_module_xyz'"));
    }

    #[test]
    fn sample_4_truncated_pytest_output() {
        let f = features_on();
        // Cut off mid-traceback before final === summary === footer, and stdout_truncated = true
        let trunc_out = "\
============================= test session starts =============================
platform win32 -- Python 3.12.2, pytest-8.3.2, pluggy-1.5.0
rootdir: D:\\repo
collected 5 items

tests\\test_core.py::test_step_1 PASSED                                  [ 20%]
tests\\test_core.py::test_step_2 FAILED                                  [ 40%]

================================== FAILURES ===================================
_________________________________ test_step_2 _________________________________

    def test_step_2():
>       assert compute_value() == 100
E       AssertionError: expected 100 but got 0
tests\\test_core.py:55: AssertionError";

        let raw = make_bash_value("failed", 1, trunc_out, "", "partial", true);
        let proj = project_tool_result_with_features("bash", &raw, &f);
        assert_eq!(proj["parsed_ok"], true);
        assert_eq!(proj["summary"]["truncated"], true);
        assert_eq!(proj["summary"]["passed"], 1);
        assert_eq!(proj["summary"]["failed"], 1);
        assert_eq!(
            proj["summary"]["failed_tests"],
            json!(["tests/test_core.py::test_step_2"])
        );
        assert!(proj["output"].as_str().unwrap().contains("truncated=true"));
    }

    #[test]
    fn sample_6_unparseable_output_fails_open_and_empty_output_ref_skips_summary() {
        let f = features_on();

        // 6a. Unparseable pytest internal crash
        let crash_out = "\
INTERNALERROR> Traceback (most recent call last):
INTERNALERROR>   File \"_pytest/main.py\", line 283, in wrap_session
INTERNALERROR> RuntimeError: catastrophic plugin crash";
        let raw_crash = make_bash_value("failed", 3, crash_out, "", "original error extract body", false);
        let proj_crash = project_tool_result_with_features("bash", &raw_crash, &f);
        assert_eq!(proj_crash["parsed_ok"], false);
        assert_eq!(proj_crash["summary"]["parsed_ok"], false);
        assert_eq!(proj_crash["output"], "original error extract body");
        assert_eq!(proj_crash["stdout"], crash_out);
        assert_eq!(proj_crash["status"], "failed");
        assert_eq!(proj_crash["exit_code"], 3);
        assert_eq!(proj_crash["evidence_ref"], raw_crash["output_ref"]);

        // 6b. Missing output_ref -> does not summarize at all
        let mut no_ref = make_bash_value("succeeded", 0, "1 passed in 0.01s", "", "1 passed in 0.01s", false);
        no_ref.as_object_mut().unwrap().remove("output_ref");
        let proj_no_ref = project_tool_result_with_features("bash", &no_ref, &f);
        assert!(proj_no_ref.get("parsed_ok").is_none());
        assert!(proj_no_ref.get("summary").is_none());
        assert_eq!(proj_no_ref["output"], "1 passed in 0.01s");
    }

    #[test]
    fn compiler_diagnostics_rustc_and_tsc_summarized_with_normalized_paths() {
        let f = features_on();
        let rustc_out = "\
   Compiling demo v0.1.0 (D:\\demo)
error[E0308]: mismatched types
  --> crates\\demo\\src\\lib.rs:14:9
   |
14 |         \"not-an-int\"
   |         ^^^^^^^^^^^^ expected u32, found &str
error: aborting due to 1 previous error";
        let raw_rustc = make_bash_value("failed", 101, "", rustc_out, rustc_out, false);
        let proj_rustc = project_tool_result_with_features("bash", &raw_rustc, &f);
        assert_eq!(proj_rustc["parsed_ok"], true);
        assert_eq!(proj_rustc["summary"]["kind"], "rustc");
        assert_eq!(proj_rustc["summary"]["errors"], 1);
        assert_eq!(
            proj_rustc["summary"]["failed_tests"],
            json!(["crates/demo/src/lib.rs:14:E0308"])
        );

        let tsc_out = "src\\components\\Button.tsx(28,11): error TS2322: Type 'number' is not assignable to type 'string'.";
        let raw_tsc = make_bash_value("failed", 2, tsc_out, "", tsc_out, false);
        let proj_tsc = project_tool_result_with_features("bash", &raw_tsc, &f);
        assert_eq!(proj_tsc["parsed_ok"], true);
        assert_eq!(proj_tsc["summary"]["kind"], "tsc");
        assert_eq!(proj_tsc["summary"]["errors"], 1);
        assert_eq!(
            proj_tsc["summary"]["failed_tests"],
            json!(["src/components/Button.tsx:28:TS2322"])
        );
    }
}

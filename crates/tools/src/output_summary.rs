//! Shared pytest log parsing for targeted verification and receipt facts.

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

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
            && s.get(..r.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(&r))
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
    let normalized =
        raw.replace('\\', "/").lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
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

fn parse_pytest_footer_line(line: &str) -> Option<SummaryCounts> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let inner = trimmed.trim_matches('=').trim();
    let (before_in, after_in) = inner.rsplit_once(" in ")?;
    let time_part = after_in.trim();
    // Validate "<float>s" or "<float>s (H:MM:SS)" or "<float> seconds"
    let secs_str =
        time_part.split_whitespace().next()?.strip_suffix('s').or_else(|| time_part.strip_suffix(" seconds"))?;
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
    pub counts: SummaryCounts,
    pub failed_tests: Vec<String>,
    pub failures: Vec<FailureSnippet>,
    pub passed_tests: Vec<String>,
    pub skipped_tests: Vec<String>,
    pub collected_items: Option<usize>,
    pub no_tests_ran: bool,
    pub exact: Option<PytestExactEvidence>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PytestExactEvidence {
    pub rootdir: Option<String>,
    pub has_clean_footer: bool,
    /// Keep real `PASSED` separate from XPASS and report every observation,
    /// including conflicting outcomes for the same node.
    pub observed_cases: Vec<(String, bool)>,
}

pub(crate) fn parse_pytest_detailed(
    text: &str,
    exit_code: Option<i32>,
    allow_empty_collection: bool,
) -> Option<PytestDetailedParse> {
    parse_pytest_with_exact_evidence(text, exit_code, allow_empty_collection, false, None)
}

pub(crate) fn parse_pytest_with_exact_evidence(
    text: &str,
    exit_code: Option<i32>,
    allow_empty_collection: bool,
    collect_exact: bool,
    trace_cwd: Option<&std::path::Path>,
) -> Option<PytestDetailedParse> {
    static VERBOSE_TEST_RE: OnceLock<Regex> = OnceLock::new();
    static VERBOSE_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static BLOCK_HEADER_RE: OnceLock<Regex> = OnceLock::new();
    static FILE_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static COLLECTED_RE: OnceLock<Regex> = OnceLock::new();

    // The parameters of a test may hold spaces: test_a.py::test_b[x - y]
    const ID: &str = r"(\S+?\.py(?:::[^\s\[]+)+(?:\[.*?\])?)";
    const STATUS: &str = "(PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS)";
    let verbose_re = VERBOSE_TEST_RE.get_or_init(|| {
        Regex::new(&format!(r"^{ID}\s+{STATUS}(?:\s+\(.*\))?(?:\s+\[\s*\d+%\])?\s*$")).expect("verbose_re")
    });
    let verbose_prefix_re = VERBOSE_PREFIX_RE
        .get_or_init(|| Regex::new(&format!(r"^{STATUS}\s+{ID}(?:\s+-\s+(.*))?$")).expect("verbose_prefix_re"));
    let block_header_re =
        BLOCK_HEADER_RE.get_or_init(|| Regex::new(r"^_{3,}\s+(.+?)\s+_{3,}$").expect("block_header_re"));
    let file_line_re = FILE_LINE_RE
        .get_or_init(|| Regex::new(r"^((?:[A-Za-z]:[\\/])?[^\s:]+\.py):(\d+):\s*(.*)$").expect("file_line_re"));
    let collected_re = COLLECTED_RE
        .get_or_init(|| Regex::new(r"^collected\s+(\d+)\s+items?(?:\s*/\s*(\d+)\s+errors?)?").expect("collected_re"));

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
    let mut observed_cases = collect_exact.then(Vec::new);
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
                    if let Some(cases) = observed_cases.as_mut() {
                        cases.push((raw_id.to_owned(), status == "PASSED"));
                    }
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
                    current_block =
                        Some(RawBlock { is_error_section: section == PytestSection::Errors, title, lines: Vec::new() });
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
                } else if let Some(rest) = trimmed.strip_prefix("FAILED ").or_else(|| trimmed.strip_prefix("ERROR ")) {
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
    let empty_collection =
        allow_empty_collection && (exit_code == Some(5) || (has_collected_line && collected_items == Some(0)));
    let has_evidence_of_tests =
        has_footer || verbose_total > 0 || !blocks.is_empty() || !short_summary_reasons.is_empty() || empty_collection;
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
        let mut raw_location = None;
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
                raw_location = ln.map(|_| raw_p);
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
        let id = resolve_block_test_id(&blk.title, loc_path.as_deref(), rootdir.as_deref(), &failed_tests);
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
        // Pytest's traceback locations are relative to the invocation cwd,
        // not necessarily its discovery rootdir. Preserve absolute locations
        // before rootdir normalization; do not change IDs or baseline matching.
        if let (Some(cwd), Some(raw)) = (trace_cwd, raw_location) {
            let path = cwd.join(normalize_summary_path(raw, None));
            loc_path = path.to_str().map(str::to_owned);
        }
        failures.push(FailureSnippet { id, path: loc_path, line: loc_line, snippet });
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
            f.id == norm_id || norm_id.ends_with(&format!("::{}", f.id)) || f.id.ends_with(&format!("::{norm_id}"))
        }) {
            existing.id = norm_id.clone();
            if existing.snippet.is_empty() {
                if let Some(r) = reason {
                    existing.snippet = clamp_snippet_chars(&r, MAX_FAILURE_SNIPPET_CHARS);
                }
            }
        } else {
            let path = norm_id.split("::").next().filter(|p| p.ends_with(".py")).map(str::to_owned);
            let snippet = clamp_snippet_chars(
                reason.as_deref().unwrap_or(if is_err { "collection/setup error" } else { "test failed" }),
                MAX_FAILURE_SNIPPET_CHARS,
            );
            failures.push(FailureSnippet { id: norm_id, path, line: None, snippet });
        }
    }

    // Ensure every failed_test has a FailureSnippet entry.
    for ft in &failed_tests {
        if !failures.iter().any(|f| &f.id == ft) {
            let path = ft.split("::").next().filter(|p| p.ends_with(".py")).map(str::to_owned);
            failures.push(FailureSnippet { id: ft.clone(), path, line: None, snippet: "test failed".to_owned() });
        }
    }

    let counts = match footer_counts {
        Some(fc) => fc,
        None => SummaryCounts {
            passed: verbose_counts.passed,
            failed: verbose_counts.failed.max(block_failures).max(summary_fail_items),
            skipped: verbose_counts.skipped,
            errors: verbose_counts.errors.max(block_errors).max(summary_error_items).max(collected_errors),
        },
    };

    let no_tests_ran = (exit_code == Some(5))
        || (collected_items == Some(0) && counts.errors == 0 && counts.passed == 0 && counts.failed == 0);
    Some(PytestDetailedParse {
        counts,
        failed_tests,
        failures,
        passed_tests,
        skipped_tests,
        collected_items,
        no_tests_ran,
        exact: observed_cases.map(|observed_cases| PytestExactEvidence {
            rootdir,
            has_clean_footer: has_footer && !has_internal_error && collected_errors == 0,
            observed_cases,
        }),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pytest_id_may_hold_spaces_and_dashes_in_its_parameters() {
        let text = "\
============================= test session starts =============================
collected 3 items

test_a.py::test_y[a b] PASSED                                            [ 33%]
test_a.py::test_y[a - b] FAILED                                          [ 66%]
test_a.py::TestK::test_z[x] SKIPPED (no [gpu] here)                      [100%]

=========================== short test summary info ===========================
FAILED test_a.py::test_y[a - b] - assert [1] == [2]
==================== 1 failed, 1 passed, 1 skipped in 0.12s ====================
";
        let parsed = parse_pytest_detailed(text, Some(1), false).unwrap();
        assert_eq!(parsed.passed_tests, ["test_a.py::test_y[a b]"]);
        assert_eq!(parsed.failed_tests, ["test_a.py::test_y[a - b]"]);
        assert_eq!(parsed.skipped_tests, ["test_a.py::TestK::test_z[x]"]);
    }
}

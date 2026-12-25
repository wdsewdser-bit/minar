//! Shared pytest log parsing for targeted verification and receipt facts.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::output_limit::first_chars;

/// Maximum character count per failure snippet.
pub(crate) const MAX_FAILURE_SNIPPET_CHARS: usize = 240;

/// Maximum number of failure items rendered in detail.
pub(crate) const MAX_FAILURE_ITEMS: usize = 25;

/// Bounded error snippet for a single failed test or compiler diagnostic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureSnippet {
    /// Normalized test ID or diagnostic location.
    pub id: String,
    /// Normalized file path ('\\' -> '/').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 1-based line number if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Short error snippet bounded by MAX_FAILURE_SNIPPET_CHARS.
    pub snippet: String,
}

/// Pass, fail, skip, and error counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryCounts {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: usize,
}

/// Normalize paths in test IDs and locations: convert '\\' to '/', strip optional rootdir prefix and leading "./".
pub(crate) fn normalize_summary_path(raw: &str, rootdir: Option<&str>) -> String {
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

/// Puts an error on one line of at most MAX_FAILURE_SNIPPET_CHARS characters.
fn clamp_snippet(raw: &str) -> String {
    let line = raw.replace('\\', "/").lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" | ");
    if line.chars().nth(MAX_FAILURE_SNIPPET_CHARS).is_none() {
        return line;
    }
    format!("{}...", first_chars(&line, MAX_FAILURE_SNIPPET_CHARS - 3))
}

pub(crate) fn strip_ansi(text: &str) -> String {
    static ANSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").unwrap());
    ANSI.replace_all(text, "").into_owned()
}

fn parse_pytest_footer_line(line: &str) -> Option<SummaryCounts> {
    let (before_in, after_in) = line.trim().trim_matches('=').trim().rsplit_once(" in ")?;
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
        let mut parts = raw_clause.split_whitespace();
        let num: usize = parts.next()?.parse().ok()?;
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
    pub has_clean_footer: bool,
    /// Keep real `PASSED` separate from XPASS and report every observation,
    /// including conflicting outcomes for the same node. The names are relative
    /// to the directory pytest was started in, not to its rootdir.
    pub observed_cases: Vec<(String, bool)>,
}

/// A test with its file. Its parameters may hold spaces: test_a.py::test_b[x - y]
const ID: &str = r"(\S+?\.py(?:::[^\s\[]+)+(?:\[.*?\])?)";
const STATUS: &str = "(PASSED|FAILED|SKIPPED|ERROR|XFAIL|XPASS)";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Progress,
    Failures,
    Errors,
    ShortSummary,
    Warnings,
}

/// The section that starts with a line like `=== FAILURES ===`.
fn section_of(line: &str) -> Option<Section> {
    if line.len() < 10 || !line.starts_with("===") || !line.ends_with("===") {
        return None;
    }
    match line.trim_matches('=').trim().to_ascii_lowercase().as_str() {
        "test session starts" => Some(Section::Progress),
        "failures" => Some(Section::Failures),
        "errors" => Some(Section::Errors),
        "short test summary info" => Some(Section::ShortSummary),
        "warnings summary" => Some(Section::Warnings),
        _ => None,
    }
}

/// The part of the failures or errors that belongs to one test.
struct Block {
    is_error: bool,
    title: String,
    lines: Vec<String>,
}

/// One failure of the short summary.
struct Reason {
    id: String,
    is_error: bool,
    text: Option<String>,
}

/// What the lines of a pytest log say, one by one.
#[derive(Default)]
struct Scan {
    section: Section,
    /// The last block still takes lines.
    block_open: bool,
    blocks: Vec<Block>,
    reasons: Vec<Reason>,
    rootdir: Option<String>,
    collected_items: Option<usize>,
    collected_errors: usize,
    internal_error: bool,
    footer: Option<SummaryCounts>,
    /// The tests that a verbose run names with their result.
    verbose: SummaryCounts,
    observed_cases: Vec<(String, bool)>,
    passed: Vec<String>,
    failed: Vec<String>,
    skipped: Vec<String>,
}

impl Scan {
    fn of(text: &str) -> Self {
        let mut scan = Self::default();
        for line in text.lines().map(str::trim_end) {
            let from_the_harness = line.trim_start().starts_with("[warning: ") && line.ends_with(']');
            if !line.is_empty() && !from_the_harness {
                scan.line(line);
            }
        }
        scan
    }

    fn line(&mut self, line: &str) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("INTERNALERROR>") {
            self.internal_error = true;
        } else if let Some(counts) = parse_pytest_footer_line(trimmed) {
            self.footer = Some(counts);
            self.block_open = false;
        } else if let Some(section) = section_of(trimmed) {
            self.section = section;
            self.block_open = false;
        } else if trimmed.starts_with("!!!") && trimmed.ends_with("!!!") && trimmed.contains("Interrupted:") {
            self.block_open = false;
        } else {
            match self.section {
                Section::Progress => self.progress_line(trimmed),
                Section::Failures | Section::Errors => self.block_line(line),
                Section::ShortSummary => self.short_summary_line(trimmed),
                Section::Warnings => {}
            }
        }
    }

    fn progress_line(&mut self, line: &str) {
        // Without a terminal, `pytest -v` writes both parts on one line: "collecting ... collected 2 items".
        static COLLECTED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^(?:collecting \.\.\. )?collected\s+(\d+)\s+items?(?:\s*/\s*(\d+)\s+errors?)?").unwrap()
        });
        static VERBOSE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(&format!(r"^{ID}\s+{STATUS}(?:\s+\(.*\))?(?:\s+\[\s*\d+%\])?\s*$")).unwrap());

        if let Some(rest) = line.strip_prefix("rootdir:") {
            let dir =
                [", configfile:", ", inifile:"].iter().fold(rest, |dir, end| dir.split(end).next().unwrap_or(dir));
            if !dir.trim().is_empty() {
                self.rootdir = Some(dir.trim().to_owned());
            }
        } else if let Some(found) = COLLECTED.captures(line) {
            let number = |group| found.get(group).and_then(|m| m.as_str().parse::<usize>().ok());
            self.collected_items = number(1).or(self.collected_items);
            self.collected_errors = self.collected_errors.max(number(2).unwrap_or(0));
        } else if let Some(found) = VERBOSE.captures(line) {
            let (_, [raw_id, status]) = found.extract();
            self.observed_cases.push((raw_id.to_owned(), status == "PASSED"));
            let id = normalize_summary_path(raw_id, self.rootdir.as_deref());
            let (count, tests) = match status {
                "PASSED" | "XPASS" => (&mut self.verbose.passed, &mut self.passed),
                "SKIPPED" | "XFAIL" => (&mut self.verbose.skipped, &mut self.skipped),
                "ERROR" => (&mut self.verbose.errors, &mut self.failed),
                _ => (&mut self.verbose.failed, &mut self.failed),
            };
            *count += 1;
            push_unique(tests, &id);
        }
    }

    fn block_line(&mut self, line: &str) {
        static HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^_{3,}\s+(.+?)\s+_{3,}$").unwrap());

        if let Some(found) = HEADER.captures(line.trim_start()) {
            let is_error = self.section == Section::Errors;
            self.blocks.push(Block { is_error, title: found[1].trim().to_owned(), lines: Vec::new() });
            self.block_open = true;
        } else if let Some(block) = self.blocks.last_mut().filter(|_| self.block_open) {
            block.lines.push(line.to_owned());
        }
    }

    fn short_summary_line(&mut self, line: &str) {
        static NAMED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(&format!(r"^{STATUS}\s+{ID}(?:\s+-\s+(.*))?$")).unwrap());

        let (status, id, text) = if let Some(found) = NAMED.captures(line) {
            let group = |n| found.get(n).map(|m| m.as_str());
            (group(1).unwrap_or_default(), group(2).unwrap_or_default(), group(3))
        } else {
            // A module that could not be collected has no `::`.
            let (status, rest) = line.split_once(' ').unwrap_or_default();
            let (id, text) = rest.split_once(" - ").map_or((rest, None), |(id, text)| (id, Some(text)));
            (status, id.trim(), text)
        };
        if matches!(status, "FAILED" | "ERROR") && !id.is_empty() {
            let id = normalize_summary_path(id, self.rootdir.as_deref());
            push_unique(&mut self.failed, &id);
            let text = text.map(|text| text.trim().to_owned());
            self.reasons.push(Reason { id, is_error: status == "ERROR", text });
        }
    }

    /// Whether this is the log of a pytest run at all.
    fn is_of_pytest(&self, empty_collection: bool) -> bool {
        let saw_tests = self.footer.is_some() || self.verbose != SummaryCounts::default() || !self.blocks.is_empty();
        saw_tests || (!self.internal_error && (empty_collection || !self.reasons.is_empty()))
    }

    /// What the last line counts. Without it, the most that any part of the log shows.
    fn counts(&self) -> SummaryCounts {
        self.footer.unwrap_or_else(|| {
            let shown = |errors: bool| {
                let blocks = self.blocks.iter().filter(|block| block.is_error == errors).count();
                blocks.max(self.reasons.iter().filter(|reason| reason.is_error == errors).count())
            };
            SummaryCounts {
                failed: self.verbose.failed.max(shown(false)),
                errors: self.verbose.errors.max(shown(true)).max(self.collected_errors),
                ..self.verbose
            }
        })
    }

    /// One entry for each test that failed: first those with a block, then what only the short summary or a verbose line
    /// names. A test that only a block names joins the failed ones.
    fn failures(&mut self, trace_cwd: Option<&Path>) -> Vec<FailureSnippet> {
        let mut failures = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            let failure = block.failure(self.rootdir.as_deref(), &self.failed, trace_cwd);
            push_unique(&mut self.failed, &failure.id);
            failures.push(failure);
        }
        let named = |id: &str, text: &str| FailureSnippet {
            id: id.to_owned(),
            path: file_of(id),
            line: None,
            snippet: clamp_snippet(text),
        };
        for Reason { id, is_error, text } in &self.reasons {
            // The title of a block may lack the file or the class.
            let same = |a: &str, b: &str| a == b || a.strip_suffix(b).is_some_and(|rest| rest.ends_with("::"));
            match failures.iter_mut().find(|failure| same(id, &failure.id) || same(&failure.id, id)) {
                Some(failure) => failure.id = id.clone(),
                None => {
                    let unknown = if *is_error { "collection/setup error" } else { "test failed" };
                    failures.push(named(id, text.as_deref().unwrap_or(unknown)));
                }
            }
        }
        for id in &self.failed {
            if !failures.iter().any(|failure| failure.id == *id) {
                failures.push(named(id, "test failed"));
            }
        }
        failures
    }
}

impl Block {
    fn failure(&self, rootdir: Option<&str>, known_failed: &[String], trace_cwd: Option<&Path>) -> FailureSnippet {
        static FILE_LINE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^((?:[A-Za-z]:[\\/])?[^\s:]+\.py):(\d+):\s*(.*)$").unwrap());

        let (mut location, mut code, mut errors, mut others) = (None, None, Vec::new(), Vec::new());
        for line in &self.lines {
            let marked =
                |mark: char| line.strip_prefix(mark).filter(|rest| rest.starts_with([' ', '\t'])).map(str::trim);
            if let Some(error) = marked('E') {
                errors.extend(Some(error).filter(|error| !error.is_empty()));
            } else if let Some(at) = marked('>') {
                code = Some(at).filter(|at| !at.is_empty()).or(code);
            } else if let Some(found) = FILE_LINE.captures(line.trim()) {
                let (_, [path, number, what]) = found.extract();
                location = Some((path, number.parse().ok()));
                others.extend(Some(what.trim()).filter(|what| !what.is_empty() && !what.starts_with("in ")));
            } else {
                others.push(line.trim());
            }
        }

        let mut path = location.map(|(path, _)| normalize_summary_path(path, rootdir));
        let id = resolve_block_test_id(&self.title, path.as_deref(), rootdir, known_failed);
        path = path.or_else(|| file_of(&id));
        // Pytest writes the places of a traceback relative to the directory it was started in, not to its rootdir.
        if let (Some(cwd), Some((raw, Some(_)))) = (trace_cwd, location) {
            path = cwd.join(normalize_summary_path(raw, None)).to_str().map(str::to_owned);
        }
        let errors = errors.join("; ");
        let snippet = match code {
            Some(code) if errors.is_empty() => code.to_owned(),
            Some(code) => format!("{code} => {errors}"),
            None if !errors.is_empty() => errors,
            None if others.is_empty() => self.title.clone(),
            None => others[others.len().saturating_sub(2)..].join("; "),
        };
        FailureSnippet { id, path, line: location.and_then(|(_, line)| line), snippet: clamp_snippet(&snippet) }
    }
}

fn push_unique(tests: &mut Vec<String>, id: &str) {
    if !tests.iter().any(|known| known == id) {
        tests.push(id.to_owned());
    }
}

/// The file of a test: the part before the first `::`.
fn file_of(id: &str) -> Option<String> {
    id.split("::").next().filter(|file| file.ends_with(".py")).map(str::to_owned)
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
    trace_cwd: Option<&Path>,
) -> Option<PytestDetailedParse> {
    /// Pytest exits with this code when it has found no test.
    const NOTHING_COLLECTED: Option<i32> = Some(5);

    let mut scan = Scan::of(text);
    let empty = exit_code == NOTHING_COLLECTED || scan.collected_items == Some(0);
    if !scan.is_of_pytest(allow_empty_collection && empty) {
        return None;
    }
    let counts = scan.counts();
    let failures = scan.failures(trace_cwd);
    let has_clean_footer = scan.footer.is_some() && !scan.internal_error && scan.collected_errors == 0;
    let nothing_counted = counts.errors == 0 && counts.passed == 0 && counts.failed == 0;
    Some(PytestDetailedParse {
        counts,
        failed_tests: scan.failed,
        failures,
        passed_tests: scan.passed,
        skipped_tests: scan.skipped,
        collected_items: scan.collected_items,
        no_tests_ran: exit_code == NOTHING_COLLECTED || (scan.collected_items == Some(0) && nothing_counted),
        exact: collect_exact.then_some(PytestExactEvidence { has_clean_footer, observed_cases: scan.observed_cases }),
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

    #[test]
    fn a_block_and_the_short_summary_tell_of_one_failure() {
        let text = "\
============================= test session starts =============================
rootdir: D:\\work\\app, configfile: pytest.ini
collected 2 items / 1 error

================================== FAILURES ===================================
_____________________________ TestCart.test_total _____________________________

    def test_total(self):
>       assert total([1, 2]) == 4
E       assert 3 == 4
E        +  where 3 = total([1, 2])

tests\\test_cart.py:12: AssertionError
=========================== short test summary info ===========================
FAILED tests/test_cart.py::TestCart::test_total - assert 3 == 4
ERROR tests/test_broken.py - ImportError: no module named nowhere
";
        let parsed = parse_pytest_with_exact_evidence(text, Some(1), false, true, Some(Path::new("/start"))).unwrap();
        let [total, broken] = &parsed.failures[..] else { panic!("{:?}", parsed.failures) };
        assert_eq!(total.id, "tests/test_cart.py::TestCart::test_total");
        assert_eq!(total.path.as_deref(), Path::new("/start").join("tests/test_cart.py").to_str());
        assert_eq!(total.line, Some(12));
        assert_eq!(total.snippet, "assert total([1, 2]) == 4 => assert 3 == 4; +  where 3 = total([1, 2])");
        assert_eq!(broken.id, "tests/test_broken.py");
        assert_eq!((broken.path.as_deref(), broken.line), (Some("tests/test_broken.py"), None));
        assert_eq!(broken.snippet, "ImportError: no module named nowhere");
        // The log ends before its last line, so the counts are what the parts show.
        assert_eq!(parsed.counts, SummaryCounts { failed: 1, errors: 1, ..Default::default() });
        assert!(!parsed.exact.unwrap().has_clean_footer);
    }

    #[test]
    fn a_block_belongs_to_the_test_and_the_error_that_its_lines_name() {
        let verbose = "tests/test_a.py::test_more FAILED\ntests/test_b.py::TestA::test_x FAILED\n\
                       tests/test_c.py::TestA::test_x FAILED\n";
        for (title, lines, id, line, snippet) in [
            // What a test writes may look like a heading, and a step on the way to the error is not the error.
            (
                "test_a",
                "errors\nboom\ntests/test_a.py:3: in test_a",
                "tests/test_a.py::test_a",
                Some(3),
                "errors; boom",
            ),
            // Without a place it is the first failed test with this name.
            ("TestA.test_x", "boom", "tests/test_b.py::TestA::test_x", None, "boom"),
            ("TestA.test_x", "tests/test_c.py:5: ValueError", "tests/test_c.py::TestA::test_x", Some(5), "ValueError"),
            (r"ERROR collecting tests\test_d.py", "", "tests/test_d.py", None, "ERROR collecting tests/test_d.py"),
        ] {
            let text = format!(
                "{verbose}=== FAILURES ===\n___ {title} ___\n{lines}\n!!! Interrupted: stopping after 1 failures !!!\nbye\n"
            );
            let failure = parse_pytest_detailed(&text, Some(1), false).unwrap().failures.swap_remove(0);
            assert_eq!((failure.id.as_str(), failure.line, failure.snippet.as_str()), (id, line, snippet));
            assert_eq!(failure.path.as_deref(), id.split("::").next());
        }
    }

    #[test]
    fn the_last_line_counts_every_kind_of_result() {
        let counts = |passed, failed, skipped, errors| Some(SummaryCounts { passed, failed, skipped, errors });
        for (line, expected) in [
            ("=== 2 failed, 1 passed, 3 skipped, 1 error in 61.02s (0:01:01) ===", counts(1, 2, 3, 1)),
            ("=== 1 passed, 2 warnings, 4 deselected, 1 rerun in 0.1s ===", counts(1, 0, 0, 0)),
            ("2 errors in 0.50 seconds", counts(0, 0, 0, 2)),
            ("1 failed in 0.02s", counts(0, 1, 0, 0)),
            ("=== 3 skipped in 0.01s ===", counts(0, 0, 3, 0)),
            ("1 xfailed in 0.02s", counts(0, 0, 0, 0)),
            ("=== 3 warnings in 0.1s ===", None),
            ("1 passed, in 0.1s", None),
            ("1 broken in 0.1s", None),
            ("1 passed in files", None),
        ] {
            assert_eq!(parse_pytest_footer_line(line), expected, "{line}");
        }
    }

    /// Without such an end no check can pass that asks for a proof.
    #[test]
    fn a_run_has_a_clean_end_if_nothing_broke_before_its_last_line() {
        for (text, clean) in [
            ("collected 1 item\n=== 1 passed in 1.00s ===", true),
            ("a.py::test_b PASSED", false),
            ("collected 1 item / 1 error\n=== 1 passed in 1.00s ===", false),
            ("collected 1 item\nINTERNALERROR> boom\n=== 1 passed in 1.00s ===", false),
        ] {
            let parsed = parse_pytest_with_exact_evidence(text, Some(0), false, true, None).unwrap();
            assert_eq!(parsed.exact.unwrap().has_clean_footer, clean, "{text}");
        }
    }

    #[test]
    fn a_path_is_told_from_the_root_only_if_it_is_below_it() {
        for (path, root, expected) in [
            (r".\.\tests\test_a.py", None, "tests/test_a.py"),
            (r"D:\Work\app\test_a.py", Some(r"d:\work\APP\"), "test_a.py"),
            ("/work/app2/test_a.py", Some("/work/app"), "/work/app2/test_a.py"),
            ("/test_a.py", Some("/"), "/test_a.py"),
        ] {
            assert_eq!(normalize_summary_path(path, root), expected);
        }
    }

    #[test]
    fn only_the_log_of_a_pytest_run_is_parsed() {
        let parse = |text, exit, allow_empty| parse_pytest_detailed(text, Some(exit), allow_empty);
        for text in ["", "ok 1 - adds\n1..1", "collected 0 items", "INTERNALERROR> boom\nFAILED a.py::b - x"] {
            assert_eq!(parse(text, 1, false), None, "{text:?}");
        }
        assert!(parse("nothing to say", 5, true).unwrap().no_tests_ran);
        assert!(parse("collected 0 items", 0, true).unwrap().no_tests_ran);
        assert_eq!(parse("=== no tests ran in 0.01s ===", 0, false).unwrap().counts, SummaryCounts::default());
        let crashed = parse("INTERNALERROR> boom\n=== 2 passed in 1.00s ===", 3, false).unwrap();
        assert_eq!((crashed.counts.passed, crashed.no_tests_ran), (2, false));
    }
}

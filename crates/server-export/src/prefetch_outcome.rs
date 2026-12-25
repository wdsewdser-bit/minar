//! Prefetch outcome loop: compares the slices injected into a turn with what the main model did.
//!
//! Verdict rules (schema_version = 2, per file):
//! 1. The file was not read again this turn:
//!    - covered_used: the final answer cites a line inside the slice (such as `scheduler.rs:478`), or an identifier
//!      (>= 4 chars, no keyword) of the slice body appears as a word in this turn's tool inputs.
//!    - unused: neither signal is present. Only covered_used counts as coverage.
//! 2. Read again, and every read span lies inside the slices -> redundant_read: the injected content was not
//!    trusted and had to be read again.
//! 3. Any read outside the slices (including whole-file reads) -> miss.
//! 4. Reading a file outside the prefetch set -> miss_file per file.
//! 5. Containment is conservative: only reads with both bounds and 1 <= start <= end can be inside; a one-sided
//!    range is open-ended and counts as out-of-slice.
//! 6. outline_only reads never load body lines and are ignored; failed reads are not recorded.
//! 7. Paths are normalized (\ -> /, strip ./) before matching; no workspace resolution is done.
//!
//! This module is pure computation; observation collection happens in runtime_bridge.

use harness_types::PrefetchedSlice;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

/// Payload version; v1 events carry no field, v2 onwards always do.
pub const SCHEMA_VERSION: u32 = 2;
/// Minimum identifier length used for coverage evidence.
const MIN_IDENTIFIER_CHARS: usize = 4;
/// Bounds for the tool-input log: entry count and per-entry characters.
const MAX_TOOL_INPUTS: usize = 128;
const MAX_TOOL_INPUT_CHARS: usize = 16_384;
/// Evidence identifiers kept per file.
const MAX_EVIDENCE_IDENTIFIERS: usize = 5;

/// Keywords and noise words: never used as coverage evidence even when present in a slice.
const IGNORED_IDENTIFIERS: &[&str] = &[
    "self",
    "super",
    "crate",
    "this",
    "that",
    "then",
    "than",
    "with",
    "from",
    "into",
    "none",
    "null",
    "true",
    "false",
    "some",
    "void",
    "async",
    "await",
    "else",
    "elif",
    "while",
    "loop",
    "break",
    "continue",
    "match",
    "return",
    "const",
    "static",
    "struct",
    "class",
    "trait",
    "impl",
    "enum",
    "type",
    "where",
    "pub",
    "let",
    "mut",
    "ref",
    "move",
    "dyn",
    "unsafe",
    "extern",
    "fn",
    "def",
    "lambda",
    "pass",
    "raise",
    "catch",
    "throw",
    "finally",
    "switch",
    "case",
    "default",
    "public",
    "private",
    "protected",
    "function",
    "import",
    "export",
    "require",
    "console",
    "print",
    "format",
    "string",
    "number",
    "object",
    "array",
    "boolean",
    "float",
    "double",
    "char",
    "line",
    "lines",
    "test",
    "tests",
    "name",
    "path",
    "file",
    "files",
    "value",
    "values",
    "data",
    "args",
    "arg",
    "input",
    "output",
    "start",
    "end",
    "main",
    "body",
    "text",
    "and",
    "not",
    "for",
    "the",
    "var",
    "new",
    "delete",
    "typeof",
    "yield",
    "select",
    "goto",
    "result",
    "option",
    "unwrap",
    "expect",
    "collect",
    "iter",
];

/// One observed read-tool call; None line bounds mean a whole-file read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedRead {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
}

impl ObservedRead {
    /// Whole-file read without line bounds.
    pub fn is_whole_file(&self) -> bool {
        self.start_line.is_none() || self.end_line.is_none()
    }
}

/// Extract a read request from a tool name and its arguments; only read / h.read count.
pub fn read_tool_call(name: &str, args: &Value) -> Option<ObservedRead> {
    if !matches!(name, "read" | "h.read") {
        return None;
    }
    if args.get("outline_only").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let path = args.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    let bound =
        |key: &str| args.get(key).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).filter(|v| *v >= 1);
    Some(ObservedRead { path: path.to_owned(), start_line: bound("start"), end_line: bound("end") })
}

/// How many turns keep their observations. A finished turn needs its own until its outcome event
/// is written, and by then the next turn can already be running.
const MAX_OBSERVED_RUNS: usize = 4;

/// What one turn read, and what it passed to its tools.
struct RunObservations {
    run_id: String,
    reads: Vec<ObservedRead>,
    tool_inputs: Vec<String>,
}

/// Observations of a session's latest turns. The runtime opens a turn, the tool runner records into
/// the newest one, and whoever settles a turn takes the observations of that turn.
#[derive(Clone, Default)]
pub struct TurnObservations {
    runs: Arc<Mutex<VecDeque<RunObservations>>>,
}

impl TurnObservations {
    fn runs(&self) -> MutexGuard<'_, VecDeque<RunObservations>> {
        self.runs.lock().expect("turn observations")
    }

    /// Later records belong to this run. Opening the newest run again keeps what it has.
    pub fn begin(&self, run_id: &str) {
        let newest = self.runs().back().is_some_and(|run| run.run_id == run_id);
        if !newest {
            self.adopt(run_id, vec![], vec![]);
        }
    }

    /// Opens a run that already has observations: the process that started it handed them over.
    pub fn adopt(&self, run_id: &str, reads: Vec<ObservedRead>, tool_inputs: Vec<String>) {
        let mut runs = self.runs();
        runs.retain(|run| run.run_id != run_id);
        runs.push_back(RunObservations { run_id: run_id.to_owned(), reads, tool_inputs });
        if runs.len() > MAX_OBSERVED_RUNS {
            runs.pop_front();
        }
    }

    /// Records one successful read call; other tools and outline reads are ignored here.
    pub fn record_read_tool_call(&self, name: &str, args: &Value) {
        if let (Some(read), Some(run)) = (read_tool_call(name, args), self.runs().back_mut()) {
            run.reads.push(read);
        }
    }

    /// Records one tool call's arguments for identifier matching; truncated and bounded.
    pub fn record_tool_input(&self, args: &Value) {
        let Ok(text) = serde_json::to_string(args) else {
            return;
        };
        if let Some(run) = self.runs().back_mut().filter(|run| run.tool_inputs.len() < MAX_TOOL_INPUTS) {
            run.tool_inputs.push(text.chars().take(MAX_TOOL_INPUT_CHARS).collect());
        }
    }

    /// Removes and returns what a finished run observed.
    pub fn take(&self, run_id: &str) -> (Vec<ObservedRead>, String) {
        let mut runs = self.runs();
        let found = runs.iter().position(|run| run.run_id == run_id).and_then(|at| runs.remove(at));
        found.map(|run| (run.reads, run.tool_inputs.join("\n"))).unwrap_or_default()
    }

    /// Copies what a running turn observed so far. An aborted hot switch keeps collecting here.
    pub fn at_fence(&self, run_id: &str) -> (Vec<ObservedRead>, Vec<String>) {
        let runs = self.runs();
        let found = runs.iter().find(|run| run.run_id == run_id);
        found.map(|run| (run.reads.clone(), run.tool_inputs.clone())).unwrap_or_default()
    }
}

/// Text signals available for the "coverage was sufficient" verdict.
#[derive(Clone, Copy, Debug, Default)]
pub struct TurnSignals<'a> {
    /// Final assistant text of this turn.
    pub final_text: &'a str,
    /// Concatenated tool call arguments of this turn.
    pub tool_inputs: &'a str,
}

/// Verdict for one prefetched file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    CoveredUsed,
    Unused,
    RedundantRead,
    Miss,
}

/// Slices, reads, verdict and evidence.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileOutcome {
    pub path: String,
    pub slices: Vec<SliceSpan>,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
    pub verdict: Verdict,
    /// Final answer cited a line inside a slice.
    pub line_reference: bool,
    /// Final answer quotes a meaningful source line (ignoring whitespace).
    pub code_quote: bool,
    /// Slice identifiers found in tool inputs (max 5).
    pub identifier_hits: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SliceSpan {
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ReadSpan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// Whole-file read without line bounds.
    pub whole_file: bool,
}

/// A file read outside the prefetch set.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MissFile {
    pub path: String,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
}

/// Counts: covered excludes unused slices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub covered: usize,
    pub covered_used: usize,
    pub unused: usize,
    pub redundant: usize,
    pub miss: usize,
    pub miss_file: usize,
}

/// What a prefetch by an agent cost: time, tokens, and whether it ran out of time.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PrefetchOutcomeMeta {
    pub prefetch_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent: Option<harness_runtime::prefetch::PrefetchAgentMeta>,
}

/// Full outcome report for one turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OutcomeReport {
    pub files: Vec<FileOutcome>,
    pub miss_files: Vec<MissFile>,
    pub counts: Counts,
    /// Whole-file reads this turn.
    pub whole_file_reads: usize,
}

impl OutcomeReport {
    /// The event that the end of a turn stores. `meta` says how the prefetch itself went: its mode, time and tokens.
    pub fn payload(
        &self,
        input_id: &str,
        run_id: &str,
        turn_status: &str,
        meta: Option<&PrefetchOutcomeMeta>,
    ) -> Value {
        let mut notes = Vec::new();
        if self.whole_file_reads > 0 {
            notes.push(
                "whole_file_read_counts_as_miss: reads without both start and end cannot be proven inside a slice",
            );
        }
        let mut obj = json!({
            "schema_version": SCHEMA_VERSION,
            "input_id": input_id,
            "run_id": run_id,
            "turn_status": turn_status,
            "files": self.files,
            "miss_files": self.miss_files,
            "counts": self.counts,
            "whole_file_reads": self.whole_file_reads,
            "notes": notes,
        });
        if let Some(m) = meta {
            obj["prefetch_mode"] = json!(m.prefetch_mode);
            if let Some(sub) = &m.subagent {
                obj["subagent"] = json!(sub);
            }
        }
        obj
    }
}

/// Extract cited path:line or path:start-end coordinates from subagent findings.
pub fn extract_cited_slices_from_conclusion(
    conclusion: &str,
    workspace_root: &std::path::Path,
    candidate_files: &[String],
) -> Vec<harness_runtime::prefetch::SliceCoordinate> {
    use harness_runtime::prefetch::SliceCoordinate;
    let bytes = conclusion.as_bytes();
    let mut coords: Vec<SliceCoordinate> = Vec::new();
    let mut seen: BTreeSet<(String, u32, u32)> = BTreeSet::new();
    let normalized_candidates: Vec<String> = candidate_files.iter().map(|p| path_key(p)).collect();

    let is_path_char = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'\\' | b'-');

    for (colon_idx, _) in conclusion.match_indices(':') {
        let mut start_idx = colon_idx;
        while start_idx > 0 && is_path_char(bytes[start_idx - 1]) {
            start_idx -= 1;
        }
        let raw_path = &conclusion[start_idx..colon_idx];
        if raw_path.is_empty() || (!raw_path.contains('.') && !raw_path.contains('/')) {
            continue;
        }
        let after = &conclusion[colon_idx + 1..];
        let after_trimmed = after.trim_start_matches(' ');
        let start_digits: String = after_trimmed.chars().take_while(char::is_ascii_digit).collect();
        if start_digits.is_empty() {
            continue;
        }
        let Ok(start_line) = start_digits.parse::<u32>() else {
            continue;
        };
        let rest_after_start = &after_trimmed[start_digits.len()..];
        // Seed-window echoes (path:1..80) are not verified path:line citations.
        if rest_after_start.starts_with('.') {
            continue;
        }
        let mut end_line = start_line;
        if let Some(after_dash) = rest_after_start.strip_prefix('-').or_else(|| rest_after_start.strip_prefix('–')) {
            let end_digits: String =
                after_dash.trim_start_matches(' ').chars().take_while(char::is_ascii_digit).collect();
            if let Ok(parsed_end) = end_digits.parse::<u32>() {
                end_line = parsed_end;
            }
        }

        let norm = path_key(raw_path);
        // Retain missing/unsafe citations for runtime validation and rejection events.
        // Only an unambiguous bare filename may resolve to a candidate; never remap ../x.
        let mut path = norm.clone();
        if !norm.contains('/')
            && !harness_tools::files::resolve_workspace_path(workspace_root, &norm)
                .ok()
                .is_some_and(|wp| wp.abs.is_file())
        {
            let matches: Vec<_> =
                normalized_candidates.iter().filter(|c| c.rsplit('/').next() == Some(norm.as_str())).collect();
            if matches.len() == 1 {
                path = matches[0].clone();
            }
        }
        let resolved = Some(path);

        if let Some(path) = resolved {
            if seen.insert((path.clone(), start_line, end_line)) {
                coords.push(SliceCoordinate {
                    path,
                    start_line,
                    end_line,
                    reason: "cited by prefetch subagent".to_owned(),
                });
            }
        }
    }
    coords
}

/// Normalize a path for comparison.
fn path_key(path: &str) -> String {
    let mut key = path.trim().replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    key
}

/// Whether a read span lies inside one slice.
fn contained(read: &ObservedRead, slices: &[SliceSpan]) -> bool {
    let (Some(start), Some(end)) = (read.start_line, read.end_line) else {
        return false;
    };
    if start > end {
        return false;
    }
    slices.iter().any(|s| s.start_line <= start && end <= s.end_line)
}

/// Candidate identifiers from a slice body (>= 4 chars, has a letter, not a keyword).
fn identifiers(text: &str) -> BTreeSet<&str> {
    let is_evidence = |word: &&str| {
        word.len() >= MIN_IDENTIFIER_CHARS
            && word.bytes().any(|b| b.is_ascii_alphabetic())
            && !IGNORED_IDENTIFIERS.contains(&word.to_ascii_lowercase().as_str())
    };
    text.split(outside_identifier).filter(is_evidence).collect()
}

fn outside_identifier(c: char) -> bool {
    !c.is_ascii_alphanumeric() && c != '_'
}

/// The words of tool arguments. They are JSON text, where a letter behind a backslash belongs to an escape
/// (`\nlet`) or to the word (`\\new_module`): the word counts with it and without it.
fn words(json: &str) -> HashSet<&str> {
    let mut words = HashSet::new();
    let mut escaped = false;
    for piece in json.split_inclusive(outside_identifier) {
        let word = piece.trim_end_matches(outside_identifier);
        words.insert(word);
        if escaped && !word.is_empty() {
            words.insert(&word[1..]);
        }
        escaped = piece.ends_with('\\');
    }
    words
}

/// Parse a leading line reference such as ":478" or ": 478-484"; returns the first line.
fn parse_line_reference(rest: &str) -> Option<u32> {
    let rest = rest.trim_start().strip_prefix(':')?;
    let rest = rest.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u32>().ok().filter(|line| *line >= 1)
}

/// Whether the final answer cites a line inside this file's slices (e.g. `scheduler.rs:478`).
fn cites_line_in_slices(text: &str, path: &str, slices: &[SliceSpan]) -> bool {
    if text.is_empty() {
        return false;
    }
    let key = path_key(path);
    let basename = key.rsplit('/').next().unwrap_or(key.as_str()).to_owned();
    let mut needles = vec![key];
    if basename != needles[0] {
        needles.push(basename);
    }
    for needle in needles {
        for (idx, _) in text.match_indices(&needle) {
            let rest = &text[idx + needle.len()..];
            if let Some(line) = parse_line_reference(rest) {
                if slices.iter().any(|s| s.start_line <= line && line <= s.end_line) {
                    return true;
                }
            }
        }
    }
    let lower = text.to_ascii_lowercase();
    for (idx, _) in lower.char_indices() {
        let rest = &lower[idx..];
        let number = if let Some(rest) = rest.strip_prefix('第') {
            let rest = rest.trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if rest[digits.len()..].trim_start().starts_with('行') {
                digits.parse::<u32>().ok()
            } else {
                None
            }
        } else if (idx == 0 || !lower[..idx].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_'))
            && rest.starts_with("line")
            && rest[4..].starts_with(char::is_whitespace)
        {
            let rest = rest[4..].trim_start();
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if rest[digits.len()..].chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                None
            } else {
                digits.parse::<u32>().ok()
            }
        } else {
            None
        };
        if number.is_some_and(|line| slices.iter().any(|s| s.start_line <= line && line <= s.end_line)) {
            return true;
        }
    }
    false
}

fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn quotes_code_line(text: &str, lines: &[String]) -> bool {
    let answer = compact(text);
    lines.iter().any(|line| answer.contains(line))
}

struct FileGroup<'a> {
    path: String,
    slices: Vec<SliceSpan>,
    identifiers: BTreeSet<&'a str>,
    code_lines: Vec<String>,
}

/// Classify injected slices against this turn's behaviour; pure function, no I/O.
pub fn classify(prefetched: &[PrefetchedSlice], reads: &[ObservedRead], signals: TurnSignals<'_>) -> OutcomeReport {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::BTreeMap<String, FileGroup<'_>> = std::collections::BTreeMap::new();
    for slice in prefetched {
        let key = path_key(&slice.path);
        let group = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            FileGroup {
                path: slice.path.clone(),
                slices: Vec::new(),
                identifiers: BTreeSet::new(),
                code_lines: Vec::new(),
            }
        });
        group.slices.push(SliceSpan { start_line: slice.start_line, end_line: slice.end_line });
        // Slice bodies are kept at injection time; identifiers are unioned per file.
        group.identifiers.extend(identifiers(&slice.verbatim_lines));
        group.code_lines.extend(slice.verbatim_lines.lines().filter_map(|line| {
            let trimmed = line.trim();
            let code = compact(line);
            // Exclude blank lines, comments, delimiters and trivial keyword-only lines.
            (code.len() >= 8
                && code.chars().filter(|c| c.is_alphanumeric()).count() >= 4
                && !trimmed.starts_with(['/', '#', '*'])
                && code.chars().any(|c| "=();.[]:".contains(c)))
            .then_some(code)
        }));
    }
    let used_words = words(signals.tool_inputs);
    let mut report = OutcomeReport::default();
    for key in &order {
        let group = groups.get_mut(key).expect("prefetch group");
        let file_reads: Vec<&ObservedRead> = reads.iter().filter(|r| path_key(&r.path) == *key).collect();
        let mut outcome = FileOutcome {
            path: group.path.clone(),
            slices: group.slices.clone(),
            reads: file_reads.iter().map(|r| read_span(r)).collect(),
            whole_file_reads: file_reads.iter().filter(|r| r.is_whole_file()).count(),
            verdict: Verdict::Unused,
            line_reference: false,
            code_quote: false,
            identifier_hits: Vec::new(),
        };
        outcome.verdict = if file_reads.is_empty() {
            // Not read again: tell "coverage was enough" from "coverage was not used".
            outcome.line_reference = cites_line_in_slices(signals.final_text, &group.path, &group.slices);
            let used = group.identifiers.iter().filter(|name| used_words.contains(*name));
            outcome.identifier_hits = used.take(MAX_EVIDENCE_IDENTIFIERS).map(ToString::to_string).collect();
            outcome.code_quote = quotes_code_line(signals.final_text, &group.code_lines);
            if outcome.line_reference || outcome.code_quote || !outcome.identifier_hits.is_empty() {
                Verdict::CoveredUsed
            } else {
                Verdict::Unused
            }
        } else if file_reads.iter().all(|r| contained(r, &group.slices)) {
            Verdict::RedundantRead
        } else {
            Verdict::Miss
        };
        match outcome.verdict {
            Verdict::CoveredUsed => report.counts.covered_used += 1,
            Verdict::Unused => report.counts.unused += 1,
            Verdict::RedundantRead => report.counts.redundant += 1,
            Verdict::Miss => report.counts.miss += 1,
        }
        report.files.push(outcome);
    }
    report.counts.covered = report.counts.covered_used;
    // Files outside the prefetch set: one entry per file, first-seen order.
    let mut miss_order: Vec<String> = Vec::new();
    let mut miss_groups: std::collections::BTreeMap<String, Vec<ObservedRead>> = std::collections::BTreeMap::new();
    for read in reads.iter().filter(|r| !groups.contains_key(&path_key(&r.path))) {
        let key = path_key(&read.path);
        if !miss_groups.contains_key(&key) {
            miss_order.push(key.clone());
        }
        miss_groups.entry(key).or_default().push(read.clone());
    }
    for key in miss_order {
        let group = &miss_groups[&key];
        let whole_file_reads = group.iter().filter(|r| r.is_whole_file()).count();
        report.counts.miss_file += 1;
        report.miss_files.push(MissFile {
            path: group[0].path.clone(),
            reads: group.iter().map(read_span).collect(),
            whole_file_reads,
        });
    }
    report.whole_file_reads = report
        .files
        .iter()
        .map(|f| f.whole_file_reads)
        .chain(report.miss_files.iter().map(|f| f.whole_file_reads))
        .sum();
    report
}

fn read_span(read: &ObservedRead) -> ReadSpan {
    ReadSpan { start_line: read.start_line, end_line: read.end_line, whole_file: read.is_whole_file() }
}

/// Net value of the latest prefetch.outcome events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetOutcomeSummary {
    pub samples: usize,
    pub covered: usize,
    pub redundant: usize,
    pub miss: usize,
    pub net: i64,
}

/// Net value (covered - redundant - miss) of prefetch.outcome payloads, v1 and v2.
pub fn summarize_recent_outcomes(payloads: &[Value]) -> NetOutcomeSummary {
    let mut out = NetOutcomeSummary::default();
    for p in payloads {
        let Some(counts) = p.get("counts").and_then(Value::as_object) else {
            continue;
        };
        out.samples += 1;
        let version = p.get("schema_version").and_then(Value::as_u64).unwrap_or(1);
        let (covered, redundant, miss) = if version >= 2 || counts.contains_key("covered") {
            // Older v2 producers included unused slices in covered. Prefer the split.
            let cov = counts.get("covered_used").and_then(Value::as_u64).unwrap_or_else(|| {
                let total = counts.get("covered").and_then(Value::as_u64).unwrap_or(0);
                total.saturating_sub(counts.get("unused").and_then(Value::as_u64).unwrap_or(0))
            }) as usize;
            let red = counts.get("redundant").and_then(Value::as_u64).unwrap_or(0) as usize;
            let mis = counts.get("miss").and_then(Value::as_u64).unwrap_or(0) as usize;
            (cov, red, mis)
        } else {
            let cov = 0; // v1 has no evidence of actual use.
            let red = counts.get("hit").and_then(Value::as_u64).unwrap_or(0) as usize;
            let mis = counts.get("miss").and_then(Value::as_u64).unwrap_or(0) as usize;
            (cov, red, mis)
        };
        out.covered += covered;
        out.redundant += redundant;
        out.miss += miss;
    }
    out.net = out.covered as i64 - (out.redundant as i64 + out.miss as i64);
    out
}

#[cfg(test)]
mod tests;

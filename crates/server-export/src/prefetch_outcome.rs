//! 预取效果闭环：把本轮注入的切片与主模型的行为对照，产出可离线回放的判定。
//! Prefetch outcome loop: compare this turn's injected slices with the main model's behaviour.
//!
//! 判定规则（schema_version = 2，按文件判定）/ Verdict rules (schema_version = 2, per file):
//! 1. 本回合没有再读该预取文件 / The file was not read again this turn:
//!    - covered_used：最终回答文本引用了该文件切片范围内的行号（如 `scheduler.rs:478`），
//!      或本回合工具调用入参里出现切片正文中的标识符（长度 >= 4、非关键字）；
//!      covered_used: the final answer cites a line number inside the slice, or any identifier
//!      (>= 4 chars, non-keyword) from the slice body appears in this turn's tool inputs.
//!    - unused：两者都没有 / neither signal is present.
//!      只有实际使用才算命中 / Only covered_used counts as coverage.
//! 2. 读了该文件且读取行段全部落在切片内 → redundant_read（重复读取已注入的内容）。
//!    Read again, and every read span lies inside the slices → redundant_read: the injected
//!    content was not trusted and had to be re-read.
//! 3. 读了切片以外的位置（含无行号整文件读取）→ miss，规则沿用 v1。
//!    Any read outside the slices (including whole-file reads) → miss, unchanged from v1.
//! 4. 读了不在预取集合里的文件按文件记 miss_file，规则沿用 v1。
//!    Reading a file outside the prefetch set → miss_file per file, unchanged from v1.
//! 5. 行段判定是保守的：只有 start 与 end 都给全、且 1 <= start <= end 的读取才算位于切片内；
//!    只给一端视为开放区间，按越界处理。
//!    Containment is conservative: only reads with both bounds and 1 <= start <= end can be
//!    inside; a one-sided range is open-ended and counts as out-of-slice.
//! 6. outline_only 读取不读正文行，因此不参与统计；失败或被拒绝的读取不记录。
//!    outline_only reads never load body lines and are ignored; failed reads are not recorded.
//! 7. 路径按 / 归一（Windows 反斜杠转正斜杠、去掉 ./ 前缀）后比对，不做工作区解析。
//!    Paths are normalized (\ -> /, strip ./) before matching; no workspace resolution is done.
//!
//! 本模块只做纯计算；观察数据的采集在 runtime_bridge 的工具执行路径上完成。
//! This module is pure computation; observation collection happens in runtime_bridge.

use harness_types::PrefetchedSlice;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

/// 事件载荷版本；v1 没有该字段，v2 起始终写入。
/// Payload version; v1 events carry no field, v2 onwards always do.
pub const SCHEMA_VERSION: u32 = 2;
/// 标识符最短长度 / Minimum identifier length used for coverage evidence.
pub const MIN_IDENTIFIER_CHARS: usize = 4;
/// 工具入参日志上限：条数与单条字符数，避免整轮写文件参数撑爆内存。
/// Bounds for the tool-input log: entry count and per-entry characters.
const MAX_TOOL_INPUTS: usize = 128;
const MAX_TOOL_INPUT_CHARS: usize = 16_384;
/// 每个文件最多保留的证据标识符数量 / Evidence identifiers kept per file.
const MAX_EVIDENCE_IDENTIFIERS: usize = 5;

/// 常见关键字与噪声词：即使出现在切片正文里也不作为命中证据。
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

/// 一次 read 工具调用观察到的目标；行号为 None 表示整文件读取。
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
    /// 整文件读取（未给行号）/ Whole-file read without line bounds.
    pub fn is_whole_file(&self) -> bool {
        self.start_line.is_none() || self.end_line.is_none()
    }
}

/// 从工具名与参数提取读文件请求；只认 read / h.read，忽略 outline_only 与缺 path 的调用。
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

/// 本回合可用于“覆盖已够用”判定的文本信号。
/// Text signals available for the "coverage was sufficient" verdict.
#[derive(Clone, Copy, Debug, Default)]
pub struct TurnSignals<'a> {
    /// 本回合最终回答文本 / Final assistant text of this turn.
    pub final_text: &'a str,
    /// 本回合全部工具调用入参拼接 / Concatenated tool call arguments of this turn.
    pub tool_inputs: &'a str,
}

/// 单文件判定 / Verdict for one prefetched file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    CoveredUsed,
    Unused,
    RedundantRead,
    Miss,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CoveredUsed => "covered_used",
            Self::Unused => "unused",
            Self::RedundantRead => "redundant_read",
            Self::Miss => "miss",
        }
    }

    pub fn is_covered(self) -> bool {
        matches!(self, Self::CoveredUsed)
    }
}

/// 一个被预取文件的切片、实际读取、判定与证据 / Slices, reads, verdict and evidence.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileOutcome {
    pub path: String,
    pub slices: Vec<SliceSpan>,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
    pub verdict: Verdict,
    /// 最终回答是否引用了切片内的行号 / Final answer cited a line inside a slice.
    pub line_reference: bool,
    /// Final answer quotes a meaningful source line (ignoring whitespace).
    pub code_quote: bool,
    /// 工具入参命中的切片标识符（最多 5 个）/ Slice identifiers found in tool inputs (max 5).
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
    /// 无行号的整文件读取 / Whole-file read without line bounds.
    pub whole_file: bool,
}

/// 读了预取集合之外的文件 / A file read outside the prefetch set.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MissFile {
    pub path: String,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
}

/// 计数：covered 只计实际使用的切片。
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

/// agent 模式预取统计元数据（耗时、token、是否超时）。
#[derive(Clone, Debug, Default, Serialize)]
pub struct PrefetchOutcomeMeta {
    pub prefetch_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent: Option<harness_runtime::prefetch::PrefetchAgentMeta>,
}

/// 一回合的完整判定报告 / Full outcome report for one turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OutcomeReport {
    pub files: Vec<FileOutcome>,
    pub miss_files: Vec<MissFile>,
    pub counts: Counts,
    /// 本回合无行号整文件读取的次数 / Whole-file reads this turn.
    pub whole_file_reads: usize,
}

impl OutcomeReport {
    /// 事件载荷；runtime_bridge 在回合结束写入 event 表。
    /// Event payload written to the event table at turn end by runtime_bridge.
    pub fn payload(&self, input_id: &str, run_id: &str, turn_status: &str) -> Value {
        self.payload_with_meta(input_id, run_id, turn_status, None)
    }

    /// 带预取模式和子代理元数据（耗时、token、超时标记）的事件载荷。
    pub fn payload_with_meta(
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

/// 从子代理结论文本中提取引用的 path:line / path:start-end 坐标。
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

/// 归一化路径以便比较 / Normalize a path for comparison.
fn path_key(path: &str) -> String {
    let mut key = path.trim().replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    key
}

/// 读取行段是否落在某个切片内 / Whether a read span lies inside one slice.
fn contained(read: &ObservedRead, slices: &[SliceSpan]) -> bool {
    let (Some(start), Some(end)) = (read.start_line, read.end_line) else {
        return false;
    };
    if start > end {
        return false;
    }
    slices.iter().any(|s| s.start_line <= start && end <= s.end_line)
}

/// 从切片正文抽出的候选标识符（长度 >= 4、含字母、非关键字、去重排序）。
/// Candidate identifiers from a slice body (>= 4 chars, has a letter, not a keyword, deduped).
pub fn identifiers(text: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            current.push(ch);
            continue;
        }
        flush_identifier(&mut current, &mut found);
    }
    flush_identifier(&mut current, &mut found);
    found.into_iter().collect()
}

fn flush_identifier(current: &mut String, found: &mut BTreeSet<String>) {
    if current.is_empty() {
        return;
    }
    let keyword = current.to_ascii_lowercase();
    let keep = current.chars().count() >= MIN_IDENTIFIER_CHARS
        && current.chars().any(|c| c.is_ascii_alphabetic())
        && !IGNORED_IDENTIFIERS.contains(&keyword.as_str());
    if keep {
        found.insert(std::mem::take(current));
    } else {
        current.clear();
    }
}

/// 解析 “:478” / “: 478-484” 这类行号引用，返回第一个行号。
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

/// 最终回答是否引用了该文件切片范围内的行号（如 `scheduler.rs:478`）。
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

/// 切片标识符里在工具入参中出现过的那些（最多保留 5 个）。
/// Slice identifiers that appear in this turn's tool arguments (at most 5 kept).
fn identifier_hits(candidates: &[String], tool_inputs: &str) -> Vec<String> {
    if tool_inputs.is_empty() {
        return Vec::new();
    }
    candidates
        .iter()
        .filter(|ident| tool_inputs.contains(ident.as_str()))
        .take(MAX_EVIDENCE_IDENTIFIERS)
        .cloned()
        .collect()
}

struct FileGroup {
    path: String,
    slices: Vec<SliceSpan>,
    identifiers: Vec<String>,
    code_lines: Vec<String>,
}

/// 对照注入切片与本回合行为，产出判定报告；纯函数，不读写磁盘。
/// Classify injected slices against this turn's behaviour; pure function, no I/O.
pub fn classify(prefetched: &[PrefetchedSlice], reads: &[ObservedRead], signals: TurnSignals<'_>) -> OutcomeReport {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::BTreeMap<String, FileGroup> = std::collections::BTreeMap::new();
    for slice in prefetched {
        let key = path_key(&slice.path);
        let group = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            FileGroup { path: slice.path.clone(), slices: Vec::new(), identifiers: Vec::new(), code_lines: Vec::new() }
        });
        group.slices.push(SliceSpan { start_line: slice.start_line, end_line: slice.end_line });
        // 切片正文在注入时留存，这里抽标识符；同一文件多个切片取并集。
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
    let mut report = OutcomeReport::default();
    for key in &order {
        let group = groups.get_mut(key).expect("prefetch group");
        group.identifiers.sort();
        group.identifiers.dedup();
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
            // 没再读：区分“预取已够用”和“预取没用上”。
            // Not read again: tell "coverage was enough" from "coverage was not used".
            outcome.line_reference = cites_line_in_slices(signals.final_text, &group.path, &group.slices);
            outcome.identifier_hits = identifier_hits(&group.identifiers, signals.tool_inputs);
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
    // 预取集合之外的文件：按文件聚合，保持首次出现的顺序。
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

/// 近 N 轮 prefetch.outcome 净收益汇总。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetOutcomeSummary {
    pub samples: usize,
    pub covered: usize,
    pub redundant: usize,
    pub miss: usize,
    pub net: i64,
}

/// 基于 prefetch.outcome 事件载荷统计净收益（covered - redundant - miss），兼容 v1/v2。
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
mod tests {
    use super::*;

    fn slice(path: &str, start_line: u32, end_line: u32, body: &str) -> PrefetchedSlice {
        PrefetchedSlice {
            path: path.into(),
            start_line,
            end_line,
            rev_short: "abc".into(),
            verbatim_lines: body.into(),
            reason: "test".into(),
        }
    }

    fn read(path: &str, start: Option<u32>, end: Option<u32>) -> ObservedRead {
        ObservedRead { path: path.into(), start_line: start, end_line: end }
    }

    fn scheduler() -> PrefetchedSlice {
        slice(
            "crates/runtime/src/scheduler.rs",
            440,
            520,
            "fn schedule_wave(\n    let budget = RateLimiterBudget::load(&config);\n}\n",
        )
    }

    #[test]
    fn hot_prefetch_fence_keeps_pre_and_post_swap_observations_once() {
        let old = TurnObservations::default();
        old.begin("run");
        old.record_read_tool_call("read", &json!({"path":"before.rs"}));
        old.record_tool_input(&json!({"key":"before"}));
        let (reads, inputs) = old.at_fence("run");
        // Candidate can abort before GO: obtaining an opaque snapshot must not drain the old logs.
        assert_eq!(old.at_fence("run"), (reads.clone(), inputs.clone()));
        let new = TurnObservations::default();
        new.adopt("run", reads, inputs);
        new.record_read_tool_call("read", &json!({"path":"after.rs"}));
        new.record_tool_input(&json!({"key":"after"}));
        let (all_reads, all_inputs) = new.take("run");
        assert_eq!(all_reads, vec![read("before.rs", None, None), read("after.rs", None, None)]);
        assert_eq!(all_inputs.lines().collect::<Vec<_>>(), vec![r#"{"key":"before"}"#, r#"{"key":"after"}"#]);
        assert_eq!(new.take("run"), (vec![], String::new()));
    }

    #[test]
    fn covered_used_when_final_answer_cites_a_line_inside_the_slice() {
        // 8787 实测案例：切片 440..520，回答引用 scheduler.rs:478，本回合没有再读。
        // Field case: slice 440..520, answer cites scheduler.rs:478, no re-read.
        let report = classify(
            &[scheduler()],
            &[],
            TurnSignals { final_text: "The limiter is applied at scheduler.rs:478-484.", tool_inputs: "" },
        );
        assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
        assert!(report.files[0].line_reference);
        assert!(report.files[0].identifier_hits.is_empty());
        assert_eq!(
            report.counts,
            Counts { covered: 1, covered_used: 1, unused: 0, redundant: 0, miss: 0, miss_file: 0 }
        );
    }

    #[test]
    fn natural_line_references_and_verbatim_code_but_not_names_or_trivia() {
        for text in ["问题在第 478 行。", "See line 478.", "LINE 520", "第440行"] {
            let report = classify(&[scheduler()], &[], TurnSignals { final_text: text, tool_inputs: "" });
            assert_eq!(report.files[0].verdict, Verdict::CoveredUsed, "{text}");
            assert!(report.files[0].line_reference);
        }
        let report = classify(
            &[scheduler()],
            &[],
            TurnSignals { final_text: "原因是 let budget=RateLimiterBudget::load(&config);", tool_inputs: "" },
        );
        assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
        assert!(report.files[0].code_quote);
        for text in ["scheduler.rs needs a fix", "第 778 行", "line 439", "outline 478", "line 478abc", "}", "fn"] {
            let report = classify(&[scheduler()], &[], TurnSignals { final_text: text, tool_inputs: "" });
            assert_eq!(report.files[0].verdict, Verdict::Unused, "{text}");
        }
        for body in ["", "}", "// meaningful comment();", "# comment = four", "return;"] {
            let report = classify(&[slice("a.rs", 1, 2, body)], &[], TurnSignals { final_text: body, tool_inputs: "" });
            assert_eq!(report.files[0].verdict, Verdict::Unused, "{body}");
        }
    }

    #[test]
    fn covered_used_when_a_slice_identifier_appears_in_tool_arguments() {
        let report = classify(
            &[scheduler()],
            &[],
            TurnSignals {
                final_text: "Done.",
                tool_inputs: r#"{"pattern":"RateLimiterBudget","path":"crates/runtime/src"}"#,
            },
        );
        assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
        assert_eq!(report.files[0].identifier_hits, vec!["RateLimiterBudget".to_owned()]);
        assert!(!report.files[0].line_reference);
        assert_eq!(report.counts.covered_used, 1);
    }

    #[test]
    fn unused_when_neither_a_line_reference_nor_an_identifier_appears() {
        let report = classify(
            &[scheduler()],
            &[],
            TurnSignals { final_text: "Nothing to report.", tool_inputs: r#"{"pattern":"unrelated","path":"web"}"# },
        );
        assert_eq!(report.files[0].verdict, Verdict::Unused);
        assert_eq!(
            report.counts,
            Counts { covered: 0, covered_used: 0, unused: 1, redundant: 0, miss: 0, miss_file: 0 }
        );
    }

    #[test]
    fn line_reference_outside_the_slice_does_not_count_as_used() {
        let report = classify(
            &[scheduler()],
            &[],
            TurnSignals { final_text: "See scheduler.rs:778 for the retry path.", tool_inputs: "" },
        );
        assert_eq!(report.files[0].verdict, Verdict::Unused);
    }

    #[test]
    fn keyword_only_slice_body_yields_no_identifier_evidence() {
        let report = classify(
            &[slice("src/a.rs", 1, 20, "return let self mut pub struct impl")],
            &[],
            TurnSignals { final_text: "", tool_inputs: "return let self mut pub struct impl" },
        );
        assert_eq!(report.files[0].verdict, Verdict::Unused);
    }

    #[test]
    fn re_reading_inside_the_slice_is_redundant_not_hit() {
        let report = classify(
            &[scheduler()],
            &[read("crates/runtime/src/scheduler.rs", Some(478), Some(484))],
            TurnSignals::default(),
        );
        assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
        assert_eq!(
            report.counts,
            Counts { covered: 0, covered_used: 0, unused: 0, redundant: 1, miss: 0, miss_file: 0 }
        );
        assert!(!report.files[0].line_reference);
    }

    #[test]
    fn reading_outside_the_slice_is_miss() {
        let report = classify(
            &[scheduler()],
            &[
                read("crates/runtime/src/scheduler.rs", Some(478), Some(484)),
                read("crates/runtime/src/scheduler.rs", Some(510), Some(540)),
            ],
            TurnSignals::default(),
        );
        assert_eq!(report.files[0].verdict, Verdict::Miss);
        assert_eq!(
            report.counts,
            Counts { covered: 0, covered_used: 0, unused: 0, redundant: 0, miss: 1, miss_file: 0 }
        );
    }

    #[test]
    fn whole_file_read_is_miss_and_flagged_in_the_payload() {
        let report =
            classify(&[scheduler()], &[read("crates/runtime/src/scheduler.rs", None, None)], TurnSignals::default());
        assert_eq!(report.files[0].verdict, Verdict::Miss);
        assert_eq!(report.files[0].whole_file_reads, 1);
        assert_eq!(report.whole_file_reads, 1);
        let payload = report.payload("inp_1", "run_1", "succeeded");
        assert_eq!(payload["schema_version"], 2);
        assert_eq!(payload["whole_file_reads"], 1);
        assert!(payload["notes"][0].as_str().unwrap().contains("whole_file_read"));
    }

    #[test]
    fn read_of_another_file_is_miss_file_per_file() {
        let report = classify(
            &[scheduler()],
            &[
                read("crates/runtime/src/scheduler.rs", Some(450), Some(460)),
                read("crates/runtime/src/tower.rs", Some(1), Some(5)),
                read("crates/runtime/src/tower.rs", Some(8), Some(9)),
                read("web/src/app.tsx", None, None),
            ],
            TurnSignals::default(),
        );
        assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
        assert_eq!(
            report.counts,
            Counts { covered: 0, covered_used: 0, unused: 0, redundant: 1, miss: 0, miss_file: 2 }
        );
        let tower = report.miss_files.iter().find(|f| f.path.ends_with("tower.rs")).unwrap();
        assert_eq!(tower.reads.len(), 2);
        assert_eq!(tower.whole_file_reads, 0);
        let web = report.miss_files.iter().find(|f| f.path.ends_with("app.tsx")).unwrap();
        assert_eq!(web.whole_file_reads, 1);
        assert_eq!(report.whole_file_reads, 1);
    }

    #[test]
    fn adjacent_slices_are_not_merged_for_containment() {
        let report = classify(
            &[slice("src/a.rs", 10, 20, ""), slice("src/a.rs", 21, 30, "")],
            &[read("src/a.rs", Some(15), Some(25))],
            TurnSignals::default(),
        );
        assert_eq!(report.files[0].verdict, Verdict::Miss);
    }

    #[test]
    fn one_sided_or_inverted_ranges_are_out_of_slice() {
        let slices = [slice("src/a.rs", 10, 40, "")];
        for (start, end) in [(Some(12), None), (None, Some(12)), (Some(30), Some(20)), (Some(0), Some(5))] {
            let report = classify(&slices, &[read("src/a.rs", start, end)], TurnSignals::default());
            assert_eq!(report.files[0].verdict, Verdict::Miss, "range {start:?}..{end:?} must be a miss");
        }
    }

    #[test]
    fn paths_are_normalized_before_matching() {
        let report = classify(
            &[slice("src\\lib.rs", 1, 10, "")],
            &[read(".\\src/lib.rs", Some(2), Some(4))],
            TurnSignals::default(),
        );
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
        assert!(report.miss_files.is_empty());
    }

    #[test]
    fn read_tool_call_accepts_read_and_h_read_variants() {
        assert_eq!(
            read_tool_call("read", &json!({"path":"a.rs","start":3,"end":8})),
            Some(read("a.rs", Some(3), Some(8)))
        );
        assert_eq!(read_tool_call("h.read", &json!({"path":"a.rs","start":3})), Some(read("a.rs", Some(3), None)));
        assert_eq!(read_tool_call("read", &json!({"path":"a.rs"})), Some(read("a.rs", None, None)));
        assert_eq!(read_tool_call("grep", &json!({"path":"a.rs"})), None);
        assert_eq!(read_tool_call("read", &json!({"start":1,"end":2})), None);
        assert_eq!(
            read_tool_call("read", &json!({"path":"a.rs","outline_only":true})),
            None,
            "outline reads never load body lines"
        );
    }

    #[test]
    fn identifiers_skip_short_tokens_digits_and_keywords() {
        let found = identifiers("fn run() { let x = 1234; parse_config_value(&RateLimiterBudget); }");
        assert!(found.contains(&"parse_config_value".to_owned()));
        assert!(found.contains(&"RateLimiterBudget".to_owned()));
        assert!(!found.contains(&"1234".to_owned()), "all-digit tokens are not identifiers");
        assert!(!found.contains(&"run".to_owned()), "tokens shorter than 4 chars are skipped");
        assert!(!found.contains(&"let".to_owned()));
    }

    #[test]
    fn payload_reports_covered_split_and_schema_version() {
        let report = classify(
            &[scheduler(), slice("src/b.rs", 1, 9, "BudgetLedger::new()")],
            &[],
            TurnSignals { final_text: "scheduler.rs:500 is the entry.", tool_inputs: "" },
        );
        assert_eq!(report.counts.covered, 1);
        assert_eq!(report.counts.covered_used, 1);
        assert_eq!(report.counts.unused, 1);
        let payload = report.payload("inp_9", "run_9", "succeeded");
        assert_eq!(payload["schema_version"], 2);
        assert_eq!(payload["counts"]["covered"], 1);
        assert_eq!(payload["counts"]["covered_used"], 1);
        assert_eq!(payload["counts"]["unused"], 1);
        assert_eq!(payload["counts"]["redundant"], 0);
        assert_eq!(payload["counts"]["miss"], 0);
        assert_eq!(payload["counts"]["miss_file"], 0);
        assert_eq!(payload["files"][0]["verdict"], "covered_used");
        assert_eq!(payload["files"][1]["verdict"], "unused");
        assert_eq!(payload["notes"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn observations_buffer_records_reads_and_tool_inputs_and_drains_once() {
        let observations = TurnObservations::default();
        observations.begin("run");
        observations.record_read_tool_call("read", &json!({"path":"a.rs","start":5,"end":6}));
        observations.record_read_tool_call("grep", &json!({"pattern":"x"}));
        observations.record_tool_input(&json!({"path":"a.rs","reason":"inspect"}));
        let (reads, inputs) = observations.take("run");
        assert_eq!(reads, vec![read("a.rs", Some(5), Some(6))]);
        assert!(inputs.contains("inspect"));
        let (reads, inputs) = observations.take("run");
        assert!(reads.is_empty());
        assert!(inputs.is_empty());
    }

    #[test]
    fn a_run_keeps_its_observations_while_the_next_one_records() {
        let observations = TurnObservations::default();
        observations.record_read_tool_call("read", &json!({"path":"no-run.rs"}));
        for run in ["run-1", "run-2"] {
            observations.begin(run);
            observations.begin(run);
            observations.record_read_tool_call("read", &json!({"path":run}));
            observations.record_tool_input(&json!({"key":run}));
        }
        assert_eq!(observations.take("run-1"), (vec![read("run-1", None, None)], r#"{"key":"run-1"}"#.into()));
        assert_eq!(observations.take("run-2"), (vec![read("run-2", None, None)], r#"{"key":"run-2"}"#.into()));
        for run in 0..100 {
            observations.begin(&format!("untracked-{run}"));
        }
        assert_eq!(observations.runs().len(), MAX_OBSERVED_RUNS, "runs that nobody settles must not pile up");
    }

    #[test]
    fn summarize_recent_outcomes_computes_net_across_v1_and_v2() {
        let empty = summarize_recent_outcomes(&[]);
        assert_eq!(empty.samples, 0);
        assert_eq!(empty.net, 0);

        let payloads = vec![
            json!({"schema_version": 2, "counts": {"covered": 2, "covered_used": 1, "unused": 1, "redundant": 1, "miss": 2}}),
            json!({"counts": {"unused": 1, "hit": 2, "miss": 0}}),
        ];
        let summary = summarize_recent_outcomes(&payloads);
        assert_eq!(summary.samples, 2);
        assert_eq!(summary.covered, 1);
        assert_eq!(summary.redundant, 3);
        assert_eq!(summary.miss, 2);
        assert_eq!(summary.net, -4);
    }
}

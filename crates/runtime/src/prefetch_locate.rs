//! Deterministic local line-range locator for prefetch: extract identifiers from the user
//! message and the ledger anchors, grep them in each candidate file, and return merged windows.
//!
//! Rules:
//! 1. The terms are names, paths and quoted errors of the user's message, and the text of the ledger anchors.
//! 2. A match brings `CONTEXT_LINES` lines on each side; windows that touch become one, up to `MAX_WINDOW_LINES`.
//! 3. `MAX_FILE_LINES`, `MAX_TOTAL_LINES` and `MAX_LOCATE_SLICES` limit a file, a run and the number of windows.
//! 4. Without any match a small file is taken whole, a large one only by its first `FALLBACK_HEAD_LINES` lines.

use crate::prefetch::{SliceCoordinate, MAX_FILE_BYTES};
use std::path::Path;

/// Window radius around each matched line.
pub const CONTEXT_LINES: usize = 40;
/// Maximum lines in one merged window.
pub const MAX_WINDOW_LINES: usize = 120;
/// Maximum total lines contributed by one file.
pub const MAX_FILE_LINES: usize = 180;
/// Maximum total lines across all files.
pub const MAX_TOTAL_LINES: usize = 400;
/// Maximum slices per locate run.
pub const MAX_LOCATE_SLICES: usize = 12;
/// Head-of-file fallback length when nothing matches.
pub const FALLBACK_HEAD_LINES: usize = 80;
/// Maximum extracted search terms.
pub const MAX_TERMS: usize = 24;
const MAX_TERM_CHARS: usize = 64;
/// Stop when the remaining budget is smaller than this.
const MIN_TRUNCATED_WINDOW: usize = 12;
const MAX_REASON_CHARS: usize = 120;

/// One search term; anchor marks terms taken from ledger anchors rather than the user message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocateTerm {
    pub text: String,
    pub anchor: bool,
}

/// Extract search terms from the user message and ledger text (deduped, first-seen order).
pub fn terms(user_text: &str, ledger_and_notes: &str) -> Vec<LocateTerm> {
    let mut out: Vec<LocateTerm> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (text, anchor) in [(user_text, false), (ledger_and_notes, true)] {
        for token in tokens(text) {
            let key = token.to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            out.push(LocateTerm { text: token, anchor });
            if out.len() >= MAX_TERMS {
                return out;
            }
        }
    }
    out
}

/// Locate windows across candidate files; unreadable files are skipped with a diagnostic.
pub fn locate_in_workspace(
    root: &Path,
    candidates: &[String],
    user_text: &str,
    ledger_and_notes: &str,
) -> (Vec<SliceCoordinate>, Vec<String>) {
    locate_workspace(root, candidates, user_text, ledger_and_notes, true)
}

/// Same budgets and ranking as the standard locator, but only return windows containing a
/// keyword or ledger anchor. A fallback cannot consume budget ahead of a later anchored file.
pub fn locate_matches_in_workspace(
    root: &Path,
    candidates: &[String],
    user_text: &str,
    ledger_and_notes: &str,
) -> (Vec<SliceCoordinate>, Vec<String>) {
    locate_workspace(root, candidates, user_text, ledger_and_notes, false)
}

fn locate_workspace(
    root: &Path,
    candidates: &[String],
    user_text: &str,
    ledger_and_notes: &str,
    allow_fallback: bool,
) -> (Vec<SliceCoordinate>, Vec<String>) {
    let terms = terms(user_text, ledger_and_notes);
    let mut coords: Vec<SliceCoordinate> = Vec::new();
    let mut diagnostics: Vec<String> = Vec::new();
    let mut total_used = 0usize;
    for path in candidates {
        if coords.len() >= MAX_LOCATE_SLICES || total_used >= MAX_TOTAL_LINES {
            break;
        }
        if path.len() > 512 {
            diagnostics.push("locate: candidate path too long".into());
            continue;
        }
        let Ok(workspace_path) = harness_tools::files::resolve_workspace_path(root, path) else {
            diagnostics.push("locate: candidate path rejected outside workspace".into());
            continue;
        };
        let Ok(meta) = std::fs::metadata(&workspace_path.abs) else {
            diagnostics.push("locate: candidate unreadable".into());
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            diagnostics.push("locate: candidate is not a regular sized file".into());
            continue;
        }
        let Ok(bytes) = std::fs::read(&workspace_path.abs) else {
            diagnostics.push("locate: candidate unreadable".into());
            continue;
        };
        let Ok(content) = String::from_utf8(bytes) else {
            diagnostics.push("locate: candidate is not valid utf-8".into());
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        if lines.is_empty() {
            diagnostics.push("locate: candidate is empty".into());
            continue;
        }
        let mut file_used = 0usize;
        for window in windows(&lines, &terms, allow_fallback) {
            if coords.len() >= MAX_LOCATE_SLICES {
                break;
            }
            let budget = (MAX_FILE_LINES.saturating_sub(file_used)).min(MAX_TOTAL_LINES.saturating_sub(total_used));
            if budget < MIN_TRUNCATED_WINDOW {
                break;
            }
            let len = window.end - window.start + 1;
            let (start, end) = if len <= budget {
                (window.start, window.end)
            } else {
                truncate_around(window.start, window.end, window.focus, budget)
            };
            if end < start {
                continue;
            }
            let used = end - start + 1;
            file_used += used;
            total_used += used;
            coords.push(SliceCoordinate {
                path: path.clone(),
                start_line: start as u32,
                end_line: end as u32,
                reason: window.reason,
            });
        }
    }
    (coords, diagnostics)
}

struct Window {
    start: usize,
    end: usize,
    /// First matched line inside the window, kept when a budget truncates the window.
    focus: usize,
    reason: String,
}

fn windows(lines: &[&str], terms: &[LocateTerm], allow_fallback: bool) -> Vec<Window> {
    let total = lines.len();
    if total == 0 {
        return Vec::new();
    }
    let normalized: Vec<String> = terms.iter().map(|t| t.text.to_ascii_lowercase()).collect();
    // Lines (1-based) matched by each term.
    let mut term_hits: Vec<Vec<usize>> = vec![Vec::new(); terms.len()];
    for (index, line) in lines.iter().enumerate() {
        for term in matching_terms(line, terms, &normalized) {
            term_hits[term].push(index + 1);
        }
    }
    if term_hits.iter().all(Vec::is_empty) {
        if !allow_fallback {
            return Vec::new();
        }
        let end = total.min(FALLBACK_HEAD_LINES);
        return vec![Window {
            start: 1,
            end,
            focus: 1,
            reason: if end == total {
                format!("local fallback: no term matched in {total} lines; whole small file")
            } else {
                format!("local fallback: no term matched in {total} lines; head of file")
            },
        }];
    }
    // Rarer terms claim windows first (fewer matched lines, then user before anchor, then order),
    // so a file-name stem repeated in every comment cannot starve a once-only identifier.
    let mut order: Vec<usize> = (0..terms.len()).filter(|i| !term_hits[*i].is_empty()).collect();
    order.sort_by_key(|i| (term_hits[*i].len(), terms[*i].anchor, *i));
    // Terms with the same hit count form one tier so their windows still merge.
    let mut tiers: Vec<Vec<usize>> = Vec::new();
    for i in order {
        match tiers.last_mut() {
            Some(tier) if term_hits[tier[0]].len() == term_hits[i].len() => tier.push(i),
            _ => tiers.push(vec![i]),
        }
    }
    let mut covered: Vec<(usize, usize)> = Vec::new();
    let mut out = Vec::new();
    for tier in tiers {
        // (line, term); the tier's earlier term wins a line.
        let mut hits: Vec<(usize, usize)> = Vec::new();
        for term in &tier {
            for line in &term_hits[*term] {
                if !covered.iter().any(|(s, e)| s <= line && line <= e) && !hits.iter().any(|(l, _)| l == line) {
                    hits.push((*line, *term));
                }
            }
        }
        hits.sort();
        // Merge overlapping or touching windows.
        let mut groups: Vec<(usize, usize, Vec<usize>, usize)> = Vec::new();
        for (line, term) in hits {
            let start = line.saturating_sub(CONTEXT_LINES).max(1);
            let end = (line + CONTEXT_LINES).min(total);
            match groups.last_mut() {
                Some(group) if start <= group.1 => {
                    group.1 = group.1.max(end);
                    group.2.push(line);
                }
                _ => groups.push((start, end, vec![line], term)),
            }
        }
        let mut claimed = Vec::new();
        for (group_start, group_end, group_hits, term_index) in groups {
            for (seg_start, seg_end) in uncovered(group_start, group_end, &covered) {
                let mut start = seg_start;
                while start <= seg_end {
                    let end = (start + MAX_WINDOW_LINES - 1).min(seg_end);
                    let focus = group_hits.iter().copied().find(|line| *line >= start && *line <= end);
                    if focus.is_none() && !allow_fallback {
                        start = end + 1;
                        continue;
                    }
                    let focus = focus.unwrap_or(start);
                    out.push(Window { start, end, focus, reason: bounded_reason(&terms[term_index]) });
                    claimed.push((start, end));
                    start = end + 1;
                }
            }
        }
        covered.extend(claimed);
    }
    out
}

/// Segments of [start,end] not already claimed by rarer terms.
fn uncovered(start: usize, end: usize, covered: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut taken: Vec<(usize, usize)> = covered.iter().copied().filter(|(s, e)| *s <= end && *e >= start).collect();
    taken.sort();
    let mut out = Vec::new();
    let mut cursor = start;
    for (s, e) in taken {
        if s > cursor {
            out.push((cursor, s - 1));
        }
        cursor = cursor.max(e + 1);
    }
    if cursor <= end {
        out.push((cursor, end));
    }
    out
}

fn matching_terms(line: &str, terms: &[LocateTerm], normalized: &[String]) -> Vec<usize> {
    let lowered = line.to_ascii_lowercase();
    (0..terms.len()).filter(|i| line.contains(&terms[*i].text) || lowered.contains(normalized[*i].as_str())).collect()
}

fn bounded_reason(term: &LocateTerm) -> String {
    let text: String = term.text.chars().take(MAX_REASON_CHARS).collect();
    if term.anchor {
        format!("local match (ledger anchor): {text}")
    } else {
        format!("local match: {text}")
    }
}

/// Truncate around the first matched line so the target line stays inside the slice.
fn truncate_around(start: usize, end: usize, focus: usize, budget: usize) -> (usize, usize) {
    let focus = focus.clamp(start, end);
    let mut new_start = focus.saturating_sub(budget / 2).max(start);
    let mut new_end = new_start + budget - 1;
    if new_end > end {
        new_end = end;
        new_start = end.saturating_sub(budget - 1).max(start);
    }
    if new_end < focus {
        new_start = focus;
        new_end = (focus + budget - 1).min(end);
    }
    (new_start, new_end)
}

fn tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut rest = String::with_capacity(text.len());
    let mut quoted: Vec<String> = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if matches!(current, '"' | '\'' | '\u{60}') {
            let mut end = index + 1;
            while end < chars.len() && end - index <= MAX_TERM_CHARS && chars[end] != current && chars[end] != '\n' {
                end += 1;
            }
            if end < chars.len() && chars[end] == current && end > index + 1 {
                let inner: String = chars[index + 1..end].iter().collect();
                quoted.extend(words(&inner));
                rest.push(' ');
                index = end + 1;
                continue;
            }
        }
        let keep = current.is_ascii_alphanumeric() || matches!(current, '_' | '/' | '\\' | '.' | '-' | ':' | '@' | '$');
        rest.push(if keep { current } else { ' ' });
        index += 1;
    }
    // Quoted spans first: raw error strings, paths and command fragments.
    let mut out = Vec::new();
    for word in quoted {
        expand_word(&word, &mut out);
    }
    for word in words(&rest) {
        expand_word(&word, &mut out);
    }
    out
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| {
                matches!(
                    c,
                    '.' | ','
                        | ';'
                        | ':'
                        | '-'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | '!'
                        | '?'
                        | '/'
                        | '\\'
                        | '='
                        | '+'
                        | '*'
                        | '&'
                        | '|'
                        | '~'
                        | '^'
                        | '%'
                        | '#'
                )
            })
            .to_owned()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

fn expand_word(word: &str, out: &mut Vec<String>) {
    let word = word.trim();
    if word.is_empty() || word.chars().count() > MAX_TERM_CHARS * 2 {
        return;
    }
    let lower = word.to_ascii_lowercase();
    if STOPWORDS.contains(&lower.as_str()) || !word.chars().any(|c| c.is_ascii_alphanumeric()) {
        return;
    }
    if word.contains('/') || word.contains('\\') {
        push_unique(out, word);
        if let Some(base) = word.rsplit(['/', '\\']).find(|s| !s.is_empty()) {
            push_unique(out, base);
            if let Some(stem) = split_extension(base) {
                push_unique(out, stem);
            }
        }
        return;
    }
    let first = word.chars().next().unwrap_or(' ');
    let identifier = (first.is_ascii_alphabetic() || first == '_')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.'));
    if !identifier {
        return;
    }
    push_unique(out, word);
    if let Some((_, tail)) = word.rsplit_once("::") {
        push_unique(out, tail);
    }
    if let Some(stem) = split_extension(word) {
        push_unique(out, stem);
    }
}

fn split_extension(word: &str) -> Option<&str> {
    let (stem, extension) = word.rsplit_once('.')?;
    const SOURCE_EXTENSIONS: [&str; 16] =
        ["rs", "ts", "tsx", "js", "mjs", "cjs", "jsx", "py", "json", "toml", "md", "c", "h", "go", "java", "css"];
    (SOURCE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) && stem.chars().count() >= 3).then_some(stem)
}

fn push_unique(out: &mut Vec<String>, word: &str) {
    let word = word.trim();
    if word.chars().count() < 3
        || word.chars().count() > MAX_TERM_CHARS
        || word.chars().all(|c| c.is_ascii_digit())
        || STOPWORDS.contains(&word.to_ascii_lowercase().as_str())
        || !word.chars().any(|c| c.is_ascii_alphanumeric())
        || out.iter().any(|existing| existing.eq_ignore_ascii_case(word))
    {
        return;
    }
    out.push(word.to_owned());
}

/// High-frequency generic words and language keywords would only waste the slice budget.
const STOPWORDS: &[&str] = &[
    "the",
    "and",
    "for",
    "with",
    "this",
    "that",
    "from",
    "into",
    "not",
    "but",
    "you",
    "your",
    "are",
    "was",
    "were",
    "has",
    "have",
    "had",
    "how",
    "why",
    "what",
    "when",
    "where",
    "which",
    "should",
    "would",
    "could",
    "can",
    "cannot",
    "please",
    "then",
    "than",
    "there",
    "here",
    "they",
    "them",
    "their",
    "its",
    "all",
    "any",
    "some",
    "one",
    "two",
    "use",
    "using",
    "used",
    "run",
    "runs",
    "file",
    "files",
    "line",
    "lines",
    "code",
    "source",
    "function",
    "functions",
    "test",
    "tests",
    "error",
    "errors",
    "fix",
    "bug",
    "issue",
    "change",
    "make",
    "add",
    "remove",
    "update",
    "check",
    "read",
    "write",
    "edit",
    "grep",
    "path",
    "value",
    "string",
    "type",
    "name",
    "return",
    "const",
    "struct",
    "impl",
    "enum",
    "match",
    "self",
    "true",
    "false",
    "none",
    "some",
    "async",
    "await",
    "static",
    "import",
    "export",
    "class",
];

//! Stateful Delta-Read ledger for P2 same-session read deduplication.
//!
//! Tracks per-session, epoch- and model-bound `(path, blake3, line_ranges)`
//! observations so repeated reads of unchanged or slightly modified files
//! return compact references, uncovered line slices, or contextual diffs.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

const MAX_CACHED_LINES_PER_FILE: usize = 10_000;
const DIFF_CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 250_000;

#[derive(Clone, Debug)]
struct FileReadRecord {
    blake3: String,
    rev_short: String,
    last_turn: u64,
    ranges: Vec<(usize, usize)>,
    /// 1-based line number -> raw line text (without trailing LF/CRLF).
    lines_cache: BTreeMap<usize, String>,
}

/// Per-session stateful read ledger bound to the active context epoch and model.
#[derive(Clone, Debug, Default)]
pub struct DeltaReadLedger {
    turn_index: u64,
    epoch_no: Option<u64>,
    model_id: Option<String>,
    entries: HashMap<String, FileReadRecord>,
}

impl DeltaReadLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Advance the session turn counter at a turn boundary.
    pub fn on_turn_start(&mut self) {
        self.turn_index += 1;
    }

    /// Synchronize active epoch and model; any change invalidates cached reads
    /// because the model/window may no longer hold prior file contents.
    pub fn sync_session_state(&mut self, epoch_no: u64, model_id: &str) {
        let changed = self.epoch_no.is_some_and(|e| e != epoch_no)
            || self.model_id.as_deref().is_some_and(|m| m != model_id);
        if changed {
            self.entries.clear();
        }
        self.epoch_no = Some(epoch_no);
        self.model_id = Some(model_id.to_owned());
    }

    /// Invalidate all tracked reads (e.g. after compaction, truncation, squash, or revert).
    pub fn invalidate(&mut self, _reason: &str) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Project a `read` / `h.read` tool result through the stateful delta-read ledger.
    /// Fails open (returns `Cow::Borrowed(current_val)`) on any unexpected shape,
    /// outline-only read, or empty file.
    pub fn project_read<'a>(&mut self, input: &Value, current_val: &'a Value) -> Cow<'a, Value> {
        let Some(obj) = current_val.as_object() else {
            return Cow::Borrowed(current_val);
        };
        if input.get("outline_only").and_then(Value::as_bool) == Some(true)
            || obj
                .get("outline")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            return Cow::Borrowed(current_val);
        }

        let Some(path) = obj.get("path").and_then(Value::as_str) else {
            return Cow::Borrowed(current_val);
        };
        let Some(blake3) = obj.get("blake3").and_then(Value::as_str) else {
            return Cow::Borrowed(current_val);
        };
        let Some(rev_short) = obj.get("rev_short").and_then(Value::as_str) else {
            return Cow::Borrowed(current_val);
        };
        let Some(total_lines) = obj.get("total_lines").and_then(Value::as_u64).map(|v| v as usize) else {
            return Cow::Borrowed(current_val);
        };
        let Some(start_line) = obj.get("start_line").and_then(Value::as_u64).map(|v| v as usize) else {
            return Cow::Borrowed(current_val);
        };
        let Some(end_line) = obj.get("end_line").and_then(Value::as_u64).map(|v| v as usize) else {
            return Cow::Borrowed(current_val);
        };
        let Some(numbered_content) = obj.get("numbered_content").and_then(Value::as_str) else {
            return Cow::Borrowed(current_val);
        };

        if total_lines == 0 || start_line == 0 || end_line < start_line {
            return Cow::Borrowed(current_val);
        }

        let Some(parsed_lines) = parse_numbered_lines(numbered_content, start_line, end_line) else {
            return Cow::Borrowed(current_val);
        };

        let effective_turn = self.turn_index.max(1);
        let force_full = input.get("force").and_then(Value::as_bool) == Some(true)
            || input.get("force_full").and_then(Value::as_bool) == Some(true)
            || input.get("fresh").and_then(Value::as_bool) == Some(true);

        let Some(existing) = self.entries.get(path).cloned() else {
            let mut lines_cache = BTreeMap::new();
            cache_lines_at(&mut lines_cache, start_line, &parsed_lines);
            self.entries.insert(
                path.to_owned(),
                FileReadRecord {
                    blake3: blake3.to_owned(),
                    rev_short: rev_short.to_owned(),
                    last_turn: effective_turn,
                    ranges: vec![(start_line, end_line)],
                    lines_cache,
                },
            );
            return Cow::Borrowed(current_val);
        };

        if force_full {
            let mut updated = if existing.blake3 == blake3 {
                existing
            } else {
                FileReadRecord {
                    blake3: blake3.to_owned(),
                    rev_short: rev_short.to_owned(),
                    last_turn: effective_turn,
                    ranges: Vec::new(),
                    lines_cache: BTreeMap::new(),
                }
            };
            merge_range(&mut updated.ranges, (start_line, end_line));
            updated.last_turn = effective_turn;
            cache_lines_at(&mut updated.lines_cache, start_line, &parsed_lines);
            self.entries.insert(path.to_owned(), updated);
            return Cow::Borrowed(current_val);
        }

        if existing.blake3 == blake3 {
            let missing = subtract_ranges((start_line, end_line), &existing.ranges);
            if missing.is_empty() {
                let covered_ranges: Vec<[usize; 2]> =
                    existing.ranges.iter().map(|&(s, e)| [s, e]).collect();
                let mut out = strip_body_fields(obj);
                out.insert(
                    "delta_read".to_owned(),
                    json!({
                        "status": "unchanged_ref",
                        "read_in_turn": existing.last_turn,
                        "rev_short": rev_short,
                        "covered_ranges": covered_ranges,
                        "hint": format!(
                            "Already read lines {start_line}-{end_line} of {path} at rev {rev_short} in turn {}. Pass force=true or fresh=true for full text.",
                            existing.last_turn
                        ),
                    }),
                );
                return Cow::Owned(Value::Object(out));
            }

            let has_overlap = ranges_overlap((start_line, end_line), &existing.ranges);
            let mut updated = existing.clone();
            merge_range(&mut updated.ranges, (start_line, end_line));
            updated.last_turn = effective_turn;
            cache_lines_at(&mut updated.lines_cache, start_line, &parsed_lines);
            self.entries.insert(path.to_owned(), updated);

            if !has_overlap {
                return Cow::Borrowed(current_val);
            }

            let partial_numbered = format_partial_numbered(
                &parsed_lines,
                start_line,
                &missing,
                existing.last_turn,
                rev_short,
            );
            let mut out = strip_body_fields(obj);
            if missing.len() == 1 {
                out.insert("start_line".to_owned(), json!(missing[0].0));
                out.insert("end_line".to_owned(), json!(missing[0].1));
            }
            out.insert("numbered_content".to_owned(), Value::String(partial_numbered));
            let returned_ranges: Vec<[usize; 2]> = missing.iter().map(|&(s, e)| [s, e]).collect();
            out.insert(
                "delta_read".to_owned(),
                json!({
                    "status": "partial_ref",
                    "read_in_turn": existing.last_turn,
                    "rev_short": rev_short,
                    "requested_range": [start_line, end_line],
                    "returned_ranges": returned_ranges,
                    "hint": format!(
                        "Omitted lines already read in turn {} at rev {rev_short}; pass force=true or fresh=true for full text.",
                        existing.last_turn
                    ),
                }),
            );
            return Cow::Owned(Value::Object(out));
        }

        // Version changed (existing.blake3 != blake3).
        let old_rev_short = existing.rev_short.clone();
        let old_turn = existing.last_turn;

        let diff_opt = if ranges_overlap((start_line, end_line), &existing.ranges) {
            compute_contextual_diff(&existing.lines_cache, &parsed_lines, start_line)
        } else {
            None
        };

        let mut new_cache = BTreeMap::new();
        cache_lines_at(&mut new_cache, start_line, &parsed_lines);
        self.entries.insert(
            path.to_owned(),
            FileReadRecord {
                blake3: blake3.to_owned(),
                rev_short: rev_short.to_owned(),
                last_turn: effective_turn,
                ranges: vec![(start_line, end_line)],
                lines_cache: new_cache,
            },
        );

        if let Some(diff_text) = diff_opt {
            if !diff_text.is_empty() && diff_text.len() < (numbered_content.len() * 3) / 4 {
                let mut out = strip_body_fields(obj);
                out.insert(
                    "delta_read".to_owned(),
                    json!({
                        "status": "changed_diff",
                        "previous_rev_short": old_rev_short,
                        "previous_turn": old_turn,
                        "rev_short": rev_short,
                        "diff": diff_text,
                        "hint": format!(
                            "File changed since turn {old_turn} (rev {old_rev_short} -> {rev_short}). Showing diff with context; pass force=true or fresh=true for full text."
                        ),
                    }),
                );
                return Cow::Owned(Value::Object(out));
            }
        }

        let mut out = obj.clone();
        out.insert(
            "delta_read".to_owned(),
            json!({
                "status": "changed_full",
                "previous_rev_short": old_rev_short,
                "previous_turn": old_turn,
                "rev_short": rev_short,
                "hint": format!(
                    "File changed since turn {old_turn} (rev {old_rev_short} -> {rev_short}); returning full requested slice."
                ),
            }),
        );
        Cow::Owned(Value::Object(out))
    }
}

fn strip_body_fields(obj: &Map<String, Value>) -> Map<String, Value> {
    obj.iter()
        .filter(|(k, _)| !matches!(k.as_str(), "content" | "numbered_content"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn parse_numbered_lines(
    numbered_content: &str,
    start_line: usize,
    end_line: usize,
) -> Option<Vec<String>> {
    let expected = end_line.checked_sub(start_line)?.checked_add(1)?;
    let mut lines = Vec::with_capacity(expected);
    for (idx, raw_line) in numbered_content.split('\n').enumerate() {
        let (num_str, body) = raw_line.split_once(": ")?;
        if num_str != (start_line + idx).to_string() {
            return None;
        }
        lines.push(body.to_owned());
    }
    (lines.len() == expected).then_some(lines)
}

fn cache_lines_at(cache: &mut BTreeMap<usize, String>, start_line: usize, lines: &[String]) {
    if cache.len() >= MAX_CACHED_LINES_PER_FILE {
        return;
    }
    for (idx, line) in lines.iter().enumerate() {
        if cache.len() >= MAX_CACHED_LINES_PER_FILE {
            break;
        }
        cache.insert(start_line + idx, line.clone());
    }
}

fn merge_range(ranges: &mut Vec<(usize, usize)>, new_range: (usize, usize)) {
    ranges.push(new_range);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(s, e) in ranges.iter() {
        if let Some(last) = merged.last_mut() {
            if s <= last.1.saturating_add(1) {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    *ranges = merged;
}

fn ranges_overlap(req: (usize, usize), covered: &[(usize, usize)]) -> bool {
    covered
        .iter()
        .any(|&(cs, ce)| req.0 <= ce && cs <= req.1)
}

fn subtract_ranges(req: (usize, usize), covered: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut missing = Vec::new();
    let mut cursor = req.0;
    for &(cs, ce) in covered {
        if ce < cursor {
            continue;
        }
        if cs > req.1 {
            break;
        }
        if cs > cursor {
            missing.push((cursor, cs - 1));
        }
        cursor = ce.saturating_add(1);
        if cursor > req.1 {
            break;
        }
    }
    if cursor <= req.1 {
        missing.push((cursor, req.1));
    }
    missing
}

fn format_partial_numbered(
    parsed_lines: &[String],
    start_line: usize,
    missing: &[(usize, usize)],
    prev_turn: u64,
    rev_short: &str,
) -> String {
    let mut out = Vec::new();
    let mut prev_end: Option<usize> = None;
    for &(ms, me) in missing {
        if let Some(pe) = prev_end {
            out.push(format!(
                "... (lines {}-{} already read in turn {prev_turn} at rev {rev_short}) ...",
                pe + 1,
                ms - 1
            ));
        }
        for line_no in ms..=me {
            let idx = line_no - start_line;
            if let Some(body) = parsed_lines.get(idx) {
                out.push(format!("{line_no}: {body}"));
            }
        }
        prev_end = Some(me);
    }
    out.join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize), // (old_idx, new_idx)
    Delete(usize),       // old_idx
    Insert(usize),       // new_idx
}

fn compute_contextual_diff(
    old_cache: &BTreeMap<usize, String>,
    new_lines: &[String],
    new_start: usize,
) -> Option<String> {
    if new_lines.is_empty() {
        return None;
    }
    let new_end = new_start + new_lines.len() - 1;
    // Collect contiguous old lines covering at least the overlapping cached window.
    let old_entries: Vec<(usize, &String)> = old_cache
        .range(new_start..=new_end.saturating_add(32))
        .map(|(&ln, text)| (ln, text))
        .collect();
    if old_entries.is_empty() {
        return None;
    }
    // Require contiguous old lines from new_start (or first cached line) to avoid false diffs on gaps.
    let old_base = old_entries[0].0;
    let mut old_lines: Vec<&str> = Vec::with_capacity(old_entries.len());
    for (idx, (ln, text)) in old_entries.iter().enumerate() {
        if *ln != old_base + idx {
            break;
        }
        old_lines.push(text.as_str());
    }
    if old_lines.is_empty() {
        return None;
    }

    let n = old_lines.len();
    let m = new_lines.len();
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        return None;
    }

    // Standard bottom-up LCS DP table.
    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if old_lines[i] == new_lines[j] {
                1 + dp[(i + 1) * stride + (j + 1)]
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            ops.push(DiffOp::Equal(i, j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            ops.push(DiffOp::Delete(i));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert(j));
        j += 1;
    }

    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| match op {
            DiffOp::Equal(_, _) => None,
            _ => Some(idx),
        })
        .collect();
    if changed_indices.is_empty() {
        return None;
    }

    // Group changed indices into hunks with DIFF_CONTEXT_LINES of context.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for c_idx in changed_indices {
        let hs = c_idx.saturating_sub(DIFF_CONTEXT_LINES);
        let he = (c_idx + DIFF_CONTEXT_LINES).min(ops.len() - 1);
        if let Some(last) = hunks.last_mut() {
            if hs <= last.1 + 1 {
                last.1 = last.1.max(he);
                continue;
            }
        }
        hunks.push((hs, he));
    }

    let mut out = Vec::new();
    for (hs, he) in hunks {
        let mut old_hunk_start = None;
        let mut new_hunk_start = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut body = Vec::new();
        for op in &ops[hs..=he] {
            match *op {
                DiffOp::Equal(oi, ni) => {
                    old_hunk_start.get_or_insert(old_base + oi);
                    new_hunk_start.get_or_insert(new_start + ni);
                    old_count += 1;
                    new_count += 1;
                    body.push(format!("  {}: {}", new_start + ni, new_lines[ni]));
                }
                DiffOp::Delete(oi) => {
                    old_hunk_start.get_or_insert(old_base + oi);
                    old_count += 1;
                    body.push(format!("- {}: {}", old_base + oi, old_lines[oi]));
                }
                DiffOp::Insert(ni) => {
                    new_hunk_start.get_or_insert(new_start + ni);
                    new_count += 1;
                    body.push(format!("+ {}: {}", new_start + ni, new_lines[ni]));
                }
            }
        }
        let os = old_hunk_start.unwrap_or(old_base);
        let ns = new_hunk_start.unwrap_or(new_start);
        out.push(format!("@@ -{os},{old_count} +{ns},{new_count} @@"));
        out.extend(body);
    }

    Some(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_read_val(path: &str, rev: &str, start: usize, lines: &[&str]) -> Value {
        let end = start + lines.len() - 1;
        let numbered = lines
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{}: {l}", start + i))
            .collect::<Vec<_>>()
            .join("\n");
        let content = lines.join("\n");
        json!({
            "path": path,
            "rev_short": &rev[..8],
            "blake3": rev,
            "bytes": content.len(),
            "total_lines": end,
            "start_line": start,
            "end_line": end,
            "content": content,
            "numbered_content": numbered,
        })
    }

    #[test]
    fn unchanged_ref_and_force_fresh() {
        let mut ledger = DeltaReadLedger::new();
        ledger.sync_session_state(1, "model-a");
        ledger.on_turn_start(); // turn 1

        let rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let raw = make_read_val("src/lib.rs", rev, 1, &["fn a() {}", "fn b() {}", "fn c() {}"]);
        let input = json!({ "path": "src/lib.rs", "start": 1, "end": 3 });

        // First read passes through untouched.
        assert!(matches!(ledger.project_read(&input, &raw), Cow::Borrowed(_)));

        // Turn 2: same range -> unchanged_ref
        ledger.on_turn_start();
        let proj = ledger.project_read(&input, &raw);
        let obj = proj.as_object().unwrap();
        assert!(obj.get("content").is_none());
        assert!(obj.get("numbered_content").is_none());
        assert_eq!(obj["delta_read"]["status"], "unchanged_ref");
        assert_eq!(obj["delta_read"]["read_in_turn"], 1);
        assert_eq!(obj["delta_read"]["rev_short"], "aaaaaaaa");
        let hint = obj["delta_read"]["hint"].as_str().unwrap();
        assert!(hint.contains("force") && hint.contains("fresh"));

        // force=true and fresh=true return full text
        assert!(matches!(
            ledger.project_read(&json!({ "path": "src/lib.rs", "force": true }), &raw),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            ledger.project_read(&json!({ "path": "src/lib.rs", "fresh": true }), &raw),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn partial_overlap_returns_only_uncovered_lines() {
        let mut ledger = DeltaReadLedger::new();
        ledger.on_turn_start();
        let rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let r1 = make_read_val("a.rs", rev, 1, &["l1", "l2", "l3"]);
        assert!(matches!(
            ledger.project_read(&json!({ "path": "a.rs", "start": 1, "end": 3 }), &r1),
            Cow::Borrowed(_)
        ));

        ledger.on_turn_start();
        let r2 = make_read_val("a.rs", rev, 2, &["l2", "l3", "l4", "l5"]);
        let proj = ledger.project_read(&json!({ "path": "a.rs", "start": 2, "end": 5 }), &r2);
        assert_eq!(proj["delta_read"]["status"], "partial_ref");
        assert_eq!(proj["start_line"], 4);
        assert_eq!(proj["end_line"], 5);
        assert_eq!(proj["numbered_content"], "4: l4\n5: l5");
        assert!(proj.get("content").is_none());
    }

    #[test]
    fn version_change_returns_contextual_diff() {
        let mut ledger = DeltaReadLedger::new();
        ledger.on_turn_start();
        let rev1 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let rev2 = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
        let lines1: Vec<&str> = (1..=20).map(|_| "unchanged line of code").collect();
        let mut lines2 = lines1.clone();
        lines2[9] = "modified line 10!";

        let r1 = make_read_val("b.rs", rev1, 1, &lines1);
        assert!(matches!(
            ledger.project_read(&json!({ "path": "b.rs" }), &r1),
            Cow::Borrowed(_)
        ));

        ledger.on_turn_start();
        let r2 = make_read_val("b.rs", rev2, 1, &lines2);
        let proj = ledger.project_read(&json!({ "path": "b.rs" }), &r2);
        assert_eq!(proj["delta_read"]["status"], "changed_diff");
        assert_eq!(proj["delta_read"]["previous_rev_short"], "cccccccc");
        assert_eq!(proj["delta_read"]["rev_short"], "dddddddd");
        let diff = proj["delta_read"]["diff"].as_str().unwrap();
        assert!(diff.contains("- 10: unchanged line of code"));
        assert!(diff.contains("+ 10: modified line 10!"));
        assert!(proj.get("numbered_content").is_none());
    }

    #[test]
    fn invalidates_on_compaction_epoch_and_model_switch() {
        let mut ledger = DeltaReadLedger::new();
        ledger.sync_session_state(1, "model-a");
        ledger.on_turn_start();
        let rev = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
        let raw = make_read_val("c.rs", rev, 1, &["x", "y"]);
        let input = json!({ "path": "c.rs" });

        assert!(matches!(ledger.project_read(&input, &raw), Cow::Borrowed(_)));
        assert_eq!(ledger.project_read(&input, &raw)["delta_read"]["status"], "unchanged_ref");

        // Compaction invalidates
        ledger.invalidate("skeletal_handoff");
        assert!(matches!(ledger.project_read(&input, &raw), Cow::Borrowed(_)));
        assert_eq!(ledger.project_read(&input, &raw)["delta_read"]["status"], "unchanged_ref");

        // Model switch invalidates
        ledger.sync_session_state(1, "model-b");
        assert!(matches!(ledger.project_read(&input, &raw), Cow::Borrowed(_)));
        assert_eq!(ledger.project_read(&input, &raw)["delta_read"]["status"], "unchanged_ref");

        // Epoch change invalidates
        ledger.sync_session_state(2, "model-b");
        assert!(matches!(ledger.project_read(&input, &raw), Cow::Borrowed(_)));
    }
}

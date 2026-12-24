//! The text that replaces the squashed messages.

use std::collections::BTreeMap;

use harness_types::message::{Block, NoteTag, Role};

use super::gate::PreflightGateStatus;
use super::{RewindSquashInput, SquashedFileDiff};
use crate::normalize_newlines;
use crate::note_text::note_label;

pub const SQUASH_MAX_FILE_ENTRIES: usize = 30;
/// Characters kept from each side of a diff excerpt.
pub const SQUASH_EXCERPT_SIDE_CHARS: usize = 200;
const SQUASH_FILE_SECTION_MAX_CHARS: usize = 12_000;
/// For all diff excerpts together.
const SQUASH_EXCERPT_BUDGET_CHARS: usize = 6_000;
const SQUASH_RATIONALE_MAX_CHARS: usize = 2_000;
/// Hard cap for the whole summary. Notes count, but are never cut.
pub const SQUASH_SUMMARY_MAX_CHARS: usize = 24_000;

pub(super) fn format_system_squash_summary(
    input: &RewindSquashInput,
    through_seq: u64,
    squashed_notes: &[NoteTag],
) -> String {
    let rationales = collect_squash_rationales(input);
    let rationale = if rationales.is_empty() {
        "无额外操作说明".to_string()
    } else {
        clip_chars(&rationales.join("；"), SQUASH_RATIONALE_MAX_CHARS)
    };
    let mut lines = vec![
        format!("已完成微事务 [#{}~#{}]:", input.from_seq, through_seq),
        format!("- 操作说明 (Rationale): {rationale}"),
    ];
    let preflight_tag = match input.preflight_status {
        PreflightGateStatus::Passed => "预检通过",
        PreflightGateStatus::NotRun => "未运行预检",
        PreflightGateStatus::SkippedTimeout => "preflight_status = skipped (不支持、未配置或超时；未完成校验)",
        PreflightGateStatus::Failed { .. } => "预检失败",
    };
    if input.file_diffs.is_empty() {
        lines.push(format!("- 快照变更摘要 (Snapshot Diff): 无文件写入 ({preflight_tag})"));
    } else {
        lines.extend(format_file_diff_lines(&input.file_diffs, preflight_tag));
    }

    let notes: Vec<String> = squashed_notes.iter().map(format_squashed_note).collect();
    let notes_chars: usize = notes.iter().map(|n| n.chars().count() + 1).sum();
    let head_budget = SQUASH_SUMMARY_MAX_CHARS.saturating_sub(notes_chars).max(1_000);
    let mut head = lines.join("\n");
    if head.chars().count() > head_budget {
        head = format!(
            "{}\n…(摘要超出 {} 字符上限，已截断)",
            head.chars().take(head_budget).collect::<String>(),
            SQUASH_SUMMARY_MAX_CHARS
        );
    }
    std::iter::once(head).chain(notes).collect::<Vec<_>>().join("\n")
}

fn format_squashed_note(note: &NoteTag) -> String {
    let label = note_label(&note.kind, note.task_key.as_deref(), note.status.as_deref(), note.evidence_seq);
    format!("- 事务笔记 (<{label}>): {}", normalize_newlines(note.content.trim()))
}

fn collect_squash_rationales(input: &RewindSquashInput) -> Vec<String> {
    let assistant_blocks = || {
        input
            .window_messages
            .iter()
            .filter(|msg| {
                msg.role == Role::Assistant && msg.seq > input.tx_start_through_seq && msg.seq <= input.through_seq
            })
            .flat_map(|msg| &msg.blocks)
    };
    let mut rationales: Vec<_> = assistant_blocks()
        .filter_map(|block| match block {
            Block::ToolUse { rationale, input, .. } => rationale
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .or_else(|| input.get("rationale").and_then(serde_json::Value::as_str)),
            _ => None,
        })
        .chain(input.rationales.iter().map(String::as_str))
        .map(|r| normalize_newlines(r.trim()))
        .filter(|r| !r.is_empty())
        .collect();
    // Fall back to assistant prose only when neither tool nor caller supplied a rationale.
    if rationales.is_empty() {
        rationales.extend(assistant_blocks().filter_map(|block| match block {
            Block::Text { text } if !text.trim().is_empty() => Some(normalize_newlines(text.trim())),
            _ => None,
        }));
    }
    rationales
}

pub(super) fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

const EXCERPT_AFTER_MARK: &str = "\n+++ snapshot after\n";
const EXCERPT_BEFORE_MARK: &str = "--- snapshot before\n";

/// The text before and after the change, from a snapshot excerpt or a unified diff; `None` for anything else.
fn split_excerpt(e: &str) -> Option<(String, String)> {
    let norm = normalize_newlines(e);
    if let Some(rest) = norm.strip_prefix(EXCERPT_BEFORE_MARK) {
        if let Some(idx) = rest.find(EXCERPT_AFTER_MARK) {
            return Some((rest[..idx].to_string(), rest[idx + EXCERPT_AFTER_MARK.len()..].to_string()));
        }
    }
    let mut lines = norm.lines();
    let first = lines.next()?;
    let second = lines.next()?;
    if !first.starts_with("--- ") || !second.starts_with("+++ ") {
        return None;
    }
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut saw_hunk = false;
    for line in lines {
        if line.starts_with("@@") {
            saw_hunk = true;
            continue;
        }
        if line.starts_with("\\ No newline") {
            continue;
        }
        if let Some(removed) = line.strip_prefix('-') {
            if !line.starts_with("--- ") {
                before.push(removed);
            }
        } else if let Some(added) = line.strip_prefix('+') {
            if !line.starts_with("+++ ") {
                after.push(added);
            }
        }
    }
    if !saw_hunk && before.is_empty() && after.is_empty() {
        return None;
    }
    Some((before.join("\n"), after.join("\n")))
}

fn one_line(s: &str) -> String {
    s.trim().replace('\n', "\\n")
}

/// Orders the changes of one file by their revisions, so the result does not depend on the order of the input.
fn chain_order(group: Vec<SquashedFileDiff>) -> Vec<SquashedFileDiff> {
    let n = group.len();
    let mut used = vec![false; n];
    let mut out = Vec::with_capacity(n);
    let start =
        (0..n).find(|&i| !(0..n).any(|j| j != i && group[j].post_rev_short == group[i].pre_rev_short)).unwrap_or(0);
    let mut cur = start;
    loop {
        used[cur] = true;
        out.push(cur);
        let post = &group[cur].post_rev_short;
        match (0..n).find(|&j| !used[j] && &group[j].pre_rev_short == post).or_else(|| (0..n).find(|&j| !used[j])) {
            Some(next) => cur = next,
            None => break,
        }
    }
    let mut slots: Vec<Option<SquashedFileDiff>> = group.into_iter().map(Some).collect();
    out.into_iter().filter_map(|i| slots[i].take()).collect()
}

fn merge_path_changes(group: Vec<SquashedFileDiff>) -> (SquashedFileDiff, usize) {
    let count = group.len();
    let ordered = chain_order(group);
    let first = &ordered[0];
    let last = &ordered[count - 1];
    let created = first.operation == "create" || first.pre_rev_short == "absent";
    let deleted = last.operation == "delete" || last.post_rev_short == "absent";
    let operation = match (created, deleted) {
        (true, true) => "create+delete".to_string(),
        (true, false) => "create".to_string(),
        (false, true) => "delete".to_string(),
        (false, false) => last.operation.clone(),
    };
    let excerpt = match (split_excerpt(&first.unified_diff_excerpt), split_excerpt(&last.unified_diff_excerpt)) {
        (Some((before, _)), Some((_, after))) => {
            let before = one_line(&before);
            let after = one_line(&after);
            if before.is_empty() && after.is_empty() {
                String::new()
            } else {
                format!(
                    "before: {} | after: {}",
                    clip_chars(&before, SQUASH_EXCERPT_SIDE_CHARS),
                    clip_chars(&after, SQUASH_EXCERPT_SIDE_CHARS)
                )
            }
        }
        _ => clip_chars(&one_line(&last.unified_diff_excerpt), SQUASH_EXCERPT_SIDE_CHARS * 2),
    };
    let merged = SquashedFileDiff {
        path: first.path.clone(),
        operation,
        pre_rev_short: first.pre_rev_short.clone(),
        post_rev_short: last.post_rev_short.clone(),
        lines_added: ordered.iter().fold(0u32, |a, d| a.saturating_add(d.lines_added)),
        lines_removed: ordered.iter().fold(0u32, |a, d| a.saturating_add(d.lines_removed)),
        unified_diff_excerpt: excerpt,
    };
    (merged, count)
}

/// One entry per file, within the limits for entries and characters.
fn format_file_diff_lines(file_diffs: &[SquashedFileDiff], preflight_tag: &str) -> Vec<String> {
    let mut diffs: Vec<SquashedFileDiff> = file_diffs
        .iter()
        .map(|d| SquashedFileDiff {
            path: normalize_newlines(&d.path),
            operation: normalize_newlines(&d.operation),
            unified_diff_excerpt: normalize_newlines(&d.unified_diff_excerpt),
            ..d.clone()
        })
        .collect();
    diffs.sort();
    diffs.dedup();
    let mut groups: BTreeMap<String, Vec<SquashedFileDiff>> = BTreeMap::new();
    for diff in diffs {
        groups.entry(diff.path.clone()).or_default().push(diff);
    }
    let total = groups.len();
    let mut out = Vec::new();
    let mut used_chars = 0usize;
    let mut excerpt_chars = 0usize;
    let mut listed = 0usize;
    for (_, group) in groups {
        if listed >= SQUASH_MAX_FILE_ENTRIES {
            break;
        }
        let (d, count) = merge_path_changes(group);
        let times = if count > 1 { format!(", {} 次变更", count) } else { String::new() };
        let head = format!(
            "- 快照变更摘要 (Snapshot Diff): {} {} (+{}/-{}, pre_rev: {} -> post_rev: {}{}, {})",
            d.operation,
            clip_chars(&d.path, 300),
            d.lines_added,
            d.lines_removed,
            d.pre_rev_short,
            d.post_rev_short,
            times,
            preflight_tag
        );
        let diff =
            if d.unified_diff_excerpt.is_empty() { None } else { Some(format!("  diff: {}", d.unified_diff_excerpt)) };
        let head_len = head.chars().count() + 1;
        let diff_len = diff.as_ref().map_or(0, |s| s.chars().count() + 1);
        if used_chars + head_len > SQUASH_FILE_SECTION_MAX_CHARS {
            break;
        }
        used_chars += head_len;
        out.push(head);
        if let Some(diff) = diff {
            if excerpt_chars + diff_len <= SQUASH_EXCERPT_BUDGET_CHARS {
                excerpt_chars += diff_len;
                out.push(diff);
            }
        }
        listed += 1;
    }
    if total > listed {
        out.push(format!("- 另有 {} 个文件变更未逐条列出 (共 {} 个文件)", total - listed, total));
    }
    out
}

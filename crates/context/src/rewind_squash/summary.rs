//! The text that replaces the squashed messages.

use harness_types::message::{Block, NoteTag, Role};

use super::gate::PreflightGateStatus;
use super::{RewindSquashInput, SquashedFileDiff};
use crate::normalize_newlines;

pub(super) fn note_priority(n: &NoteTag) -> u8 {
    match n.status.as_deref() {
        Some("todo" | "active" | "blocked") => 0,
        _ => 1,
    }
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

pub(super) fn format_system_squash_summary(
    input: &RewindSquashInput,
    effective_through_seq: u64,
    preflight_skipped_timeout: bool,
    squashed_notes: &[NoteTag],
) -> String {
    let mut lines = Vec::new();
    lines.push(format!("已完成微事务 [#{}~#{}]:", input.from_seq, effective_through_seq));

    let norm_rationales = collect_squash_rationales(input);
    let rationale_text = if norm_rationales.is_empty() {
        "无额外操作说明".to_string()
    } else {
        clip_chars(&norm_rationales.join("；"), SQUASH_RATIONALE_MAX_CHARS)
    };
    lines.push(format!("- 操作说明 (Rationale): {}", rationale_text));

    let preflight_tag = if preflight_skipped_timeout {
        "preflight_status = skipped (不支持、未配置或超时；未完成校验)"
    } else {
        match input.preflight_status {
            PreflightGateStatus::Passed => "预检通过",
            PreflightGateStatus::NotRun => "未运行预检",
            PreflightGateStatus::SkippedTimeout => "preflight_status = skipped (不支持、未配置或超时；未完成校验)",
            PreflightGateStatus::Failed { .. } => "预检失败",
        }
    };

    if input.file_diffs.is_empty() {
        lines.push(format!("- 快照变更摘要 (Snapshot Diff): 无文件写入 ({})", preflight_tag));
    } else {
        let mut sorted_diffs: Vec<SquashedFileDiff> = input
            .file_diffs
            .iter()
            .map(|d| SquashedFileDiff {
                path: normalize_newlines(&d.path),
                operation: normalize_newlines(&d.operation),
                pre_rev_short: d.pre_rev_short.clone(),
                post_rev_short: d.post_rev_short.clone(),
                lines_added: d.lines_added,
                lines_removed: d.lines_removed,
                unified_diff_excerpt: normalize_newlines(&d.unified_diff_excerpt),
            })
            .collect();
        sorted_diffs.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.operation.cmp(&b.operation))
                .then_with(|| a.pre_rev_short.cmp(&b.pre_rev_short))
                .then_with(|| a.post_rev_short.cmp(&b.post_rev_short))
                .then_with(|| a.lines_added.cmp(&b.lines_added))
                .then_with(|| a.lines_removed.cmp(&b.lines_removed))
                .then_with(|| a.unified_diff_excerpt.cmp(&b.unified_diff_excerpt))
        });
        sorted_diffs.dedup();
        lines.extend(format_file_diff_lines(sorted_diffs, preflight_tag));
    }

    let notes_start = lines.len();
    for note in squashed_notes {
        let task = note.task_key.as_deref().map(|t| format!(" task={}", t)).unwrap_or_default();
        let status = note.status.as_deref().map(|s| format!(" status={}", s)).unwrap_or_default();
        let ev = note.evidence_seq.map(|e| format!(" evidence=#{}", e)).unwrap_or_default();
        lines.push(format!(
            "- 事务笔记 (<note:{}{}{}{}>): {}",
            crate::skeletal_tower::note_display_kind(&note.kind),
            task,
            status,
            ev,
            normalize_newlines(note.content.trim())
        ));
    }

    // 兜底只截前面的说明与文件段，事务笔记完整保留 / The hard cap trims the head only; notes stay whole.
    let notes = lines.split_off(notes_start);
    let mut head = lines.join("\n");
    let notes_chars: usize = notes.iter().map(|n| n.chars().count() + 1).sum();
    let head_budget = SQUASH_SUMMARY_MAX_CHARS.saturating_sub(notes_chars).max(1_000);
    if head.chars().count() > head_budget {
        head = format!(
            "{}\n…(摘要超出 {} 字符上限，已截断)",
            head.chars().take(head_budget).collect::<String>(),
            SQUASH_SUMMARY_MAX_CHARS
        );
    }
    std::iter::once(head).chain(notes).collect::<Vec<_>>().join("\n")
}

/// 摘要中最多逐条列出的文件数 / Max file entries listed in a squash summary.
pub const SQUASH_MAX_FILE_ENTRIES: usize = 30;
/// diff 摘录前后各保留的字符数 / Chars kept from each side of a diff excerpt.
pub const SQUASH_EXCERPT_SIDE_CHARS: usize = 200;
/// 文件条目行的字符预算 / Char budget for file entry lines.
pub const SQUASH_FILE_SECTION_MAX_CHARS: usize = 12_000;
/// 全部 diff 摘录合计的字符预算 / Total char budget for all diff excerpts.
pub const SQUASH_EXCERPT_BUDGET_CHARS: usize = 6_000;
/// 操作说明的字符上限 / Char cap for the rationale line.
pub const SQUASH_RATIONALE_MAX_CHARS: usize = 2_000;
/// 整个摘要的兜底上限 / Hard cap for the whole summary.
pub const SQUASH_SUMMARY_MAX_CHARS: usize = 24_000;

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

const EXCERPT_AFTER_MARK: &str = "\n+++ snapshot after\n";
const EXCERPT_BEFORE_MARK: &str = "--- snapshot before\n";

/// 拆出摘录中的 before/after 两段（同时兼容快照格式与标准 unified diff）；格式不符时返回 None。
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

/// 同一路径的多次变更按 rev 衔接排出先后，与输入顺序无关。
/// Order same-path changes by rev chaining so the result is independent of input order.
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

/// 文件变更段：同路径合并、条目数与字符预算上限、摘录单行化。
/// File-change section: merge per path, cap entries and chars, single-line excerpts.
fn format_file_diff_lines(sorted_diffs: Vec<SquashedFileDiff>, preflight_tag: &str) -> Vec<String> {
    let mut groups: std::collections::BTreeMap<String, Vec<SquashedFileDiff>> = std::collections::BTreeMap::new();
    for d in sorted_diffs {
        groups.entry(d.path.clone()).or_default().push(d);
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

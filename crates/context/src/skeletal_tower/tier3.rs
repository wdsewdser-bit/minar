//! Tier 3: the recent conversation, reduced to what was said.

use harness_types::message::{Block, Message, Role};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::image_fold::folded_image_text;
use super::tier1::format_extracted_note;
use super::LineTokenTracker;
use crate::{estimate_tokens, normalize_newlines, truncate_to_token_budget};

/// Line-count threshold above which fenced code blocks are dehydrated during skeletal handoff.
const CODE_BLOCK_DEHYDRATE_LINE_LIMIT: usize = 15;

/// Replaces fenced code of more than 15 lines by a reference to its message.
pub fn dehydrate_long_code_blocks(raw_text: &str, seq: u64) -> String {
    let text = normalize_newlines(raw_text);
    if text.is_empty() {
        return String::new();
    }

    // Body lines come from the parser's code text, which already excludes container
    // prefixes and the closing fence.
    let mut fenced_ranges: Vec<(usize, usize, usize)> = Vec::new();
    // (start, end, line breaks so far, whether the last text ended with one, whether there was any text)
    let mut current: Option<(usize, usize, usize, bool, bool)> = None;
    for (event, range) in Parser::new_ext(&text, Options::empty()).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                current = Some((range.start, range.end, 0, true, false));
            }
            Event::Text(t) => {
                if let Some((_, _, newlines, ends_nl, saw_text)) = current.as_mut() {
                    *newlines += t.matches('\n').count();
                    *ends_nl = t.ends_with('\n');
                    *saw_text = true;
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((start, end, newlines, ends_nl, saw_text)) = current.take() {
                    let body_lines = newlines + usize::from(saw_text && !ends_nl);
                    fenced_ranges.push((start, end, body_lines));
                }
            }
            _ => {}
        }
    }

    if fenced_ranges.is_empty() {
        return text.trim_end().to_string();
    }

    fenced_ranges.sort_unstable();
    fenced_ranges.dedup();

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (start, end, body_lines) in fenced_ranges {
        if start < cursor {
            continue;
        }
        out.push_str(&text[cursor..start]);
        let block_slice = &text[start..end];
        if body_lines > CODE_BLOCK_DEHYDRATE_LINE_LIMIT {
            if block_slice.ends_with('\n') {
                out.push_str(&format!("[代码片段已归档 -> #{}]\n", seq));
            } else {
                out.push_str(&format!("[代码片段已归档 -> #{}]", seq));
            }
        } else {
            out.push_str(block_slice);
        }
        cursor = end;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }

    out.trim_end().to_string()
}

pub(super) const TIER3_HEADER: &str = "[L3.3 近期抽骨对话流]";

pub(super) struct RenderedTier3Msg<'a> {
    pub(super) message: &'a Message,
    pub(super) line: String,
}

pub(super) fn build_tier3(
    rendered: &[RenderedTier3Msg<'_>],
    budget_tokens: u64,
    latest_user_idx: Option<usize>,
) -> (String, u64, Vec<u64>) {
    let mut tracker = LineTokenTracker::default();
    tracker.push(TIER3_HEADER.to_owned());
    let mut start = rendered.len();
    while start > 0 && tracker.tokens_if_push(&rendered[start - 1].line) <= budget_tokens {
        start -= 1;
        tracker.push(rendered[start].line.clone());
    }

    let mut user_anchor = None;
    if let Some(idx) = latest_user_idx.filter(|idx| *idx < start) {
        let line = &rendered[idx].line;
        let (prefix, body) = split_tier3_user_prefix(line);
        let mut header_only = LineTokenTracker::default();
        header_only.push(TIER3_HEADER.to_owned());
        let minimum = format!("{prefix}{}", truncate_to_token_budget(body, 4));
        let required = if header_only.tokens_if_push(line) <= budget_tokens { line } else { &minimum };
        // Keep the contiguous suffix unless it would displace a latest user
        // input that fits, or the useful start of an input longer than the tier.
        // A separate job notification can stay in the suffix across a gap.
        let has_job_notice = rendered[start..].iter().any(|m| is_job_notice(m.message));
        if (start > idx + 1 && !has_job_notice) || tracker.tokens_if_push(required) > budget_tokens {
            start = rendered.len();
            tracker = header_only;
        }
        if tracker.tokens_if_push(line) <= budget_tokens {
            user_anchor = Some((idx, line.clone()));
        } else {
            let room = budget_tokens.saturating_sub(tracker.tokens_if_push(prefix));
            let excerpt = truncate_to_token_budget(body, room);
            let candidate = format!("{prefix}{excerpt}").trim_end().to_owned();
            if tracker.tokens_if_push(&candidate) <= budget_tokens {
                user_anchor = Some((idx, candidate));
            }
        }
    }

    let (anchor_idx, anchor) = user_anchor.unzip();
    let candidates = rendered[..start]
        .iter()
        .enumerate()
        .filter(|(idx, _)| Some(*idx) != anchor_idx)
        .map(|(_, m)| m.message.seq)
        .collect();
    if anchor.is_none() && start == rendered.len() {
        return (String::new(), 0, candidates);
    }
    let text = std::iter::once(TIER3_HEADER)
        .chain(anchor.as_deref())
        .chain(rendered[start..].iter().map(|m| m.line.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens, candidates)
}

fn is_job_notice(msg: &Message) -> bool {
    msg.role == Role::User
        && !msg.is_real_user_input()
        && msg.native_items.iter().any(|item| item.backend == "harness" && item.kind == "job_notification")
}

fn split_tier3_user_prefix(line: &str) -> (&str, &str) {
    if let Some(pos) = line.find("] ") {
        (&line[..pos + 2], &line[pos + 2..])
    } else {
        ("", line)
    }
}

/// Whether a message leaves anything in the tower: raw tool output, thinking and prefetch do not.
pub fn has_skeleton(msg: &Message) -> bool {
    skeletonize_message(msg).is_some()
}

/// A background notice takes one line: which job, how it ended, the first line of its result.
/// The full text stays in history under the same number.
fn job_notice_line(msg: &Message) -> Option<String> {
    let first_line = |text: &str, max: usize| {
        let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
        let mut out: String = line.chars().take(max).collect();
        if line.chars().nth(max).is_some() {
            out.push('…');
        }
        out
    };
    let payload = msg
        .native_items
        .iter()
        .find(|item| item.backend == "harness" && item.kind == "job_notification")
        .map(|item| &item.payload)?;
    let jobs = payload["jobs"].as_array().map_or_else(|| std::slice::from_ref(payload), Vec::as_slice);
    let line_of = |job: &serde_json::Value| {
        let text = |key: &str| job[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        let summary = text("summary")?;
        // A script's summary is its raw JSON result; its command says more in one line.
        let body = match text("command").filter(|_| summary.starts_with('{')) {
            Some(command) => format!(
                "{} {}: {}",
                text("job_kind").unwrap_or("job"),
                text("status").unwrap_or("finished"),
                first_line(command, 160)
            ),
            None => first_line(summary, 200),
        };
        Some(match text("error").filter(|e| !body.contains(e)) {
            Some(error) => format!("{body} ({})", first_line(error, 120)),
            None => body,
        })
    };
    let lines: Vec<String> = jobs.iter().filter_map(line_of).collect();
    if !lines.is_empty() {
        return Some(lines.join(" · "));
    }
    msg.blocks.iter().find_map(|block| match block {
        Block::Text { text } => Some(first_line(&normalize_newlines(text), 200)).filter(|l| !l.is_empty()),
        _ => None,
    })
}

pub(super) fn skeletonize_message(msg: &Message) -> Option<String> {
    let role_label = match msg.role {
        Role::User if is_job_notice(msg) => {
            return job_notice_line(msg).map(|line| format!("[#{} NOTICE] {line}", msg.seq));
        }
        Role::User => "USER",
        Role::Assistant => "ASSISTANT",
        Role::System => "SYSTEM",
        Role::Tool => "TOOL",
    };

    let mut parts: Vec<String> = Vec::new();
    for block in &msg.blocks {
        match block {
            // Strip machine payloads: thinking, raw tool_result, prefetched slices.
            Block::Reasoning { .. }
            | Block::ToolResult { .. }
            | Block::PrefetchedContext { .. }
            | Block::HarnessNote { .. } => {}
            Block::Text { text } => {
                let normalized = normalize_newlines(text);
                // Pinned messages have their own projection in Tier 1.
                let processed = if msg.role == Role::Assistant {
                    dehydrate_long_code_blocks(&normalized, msg.seq)
                } else {
                    normalized.trim().to_string()
                };
                if !processed.is_empty() {
                    parts.push(processed);
                }
            }
            Block::ToolUse { name, rationale, .. } => {
                // Single-line tool signpost, only when it says what was done: a bare tool name and number tells nothing.
                if let Some(rat) = rationale.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(format!(
                        "[已执行 #{}: {} ({}) -> 查详情调 h.history({{seq:{}}})]",
                        msg.seq,
                        name,
                        normalize_newlines(rat),
                        msg.seq
                    ));
                }
            }
            Block::Image { blob, alt_text } => {
                parts.push(folded_image_text(blob, alt_text.as_deref(), msg.seq));
            }
            Block::SystemSquash { summary, .. } => {
                let s = normalize_newlines(summary.trim());
                if !s.is_empty() {
                    parts.push(s);
                }
            }
        }
    }

    // Restore extracted_notes into skeleton if body text no longer carries inline <note> tags.
    if !msg.extracted_notes.is_empty() {
        let joined = parts.join("\n");
        for note in &msg.extracted_notes {
            let norm_content = normalize_newlines(&note.content);
            if !joined.contains("<note") || !joined.contains(&norm_content) {
                let mut cloned_note = note.clone();
                cloned_note.content = norm_content;
                parts.push(format_extracted_note(&cloned_note));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(format!("[#{} {}] {}", msg.seq, role_label, parts.join("\n")))
    }
}

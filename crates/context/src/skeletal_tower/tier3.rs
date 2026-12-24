//! Tier 3: the recent conversation, reduced to what was said.

use harness_types::message::{Block, Message, Role};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::tier1::format_extracted_note;
use super::LineTokenTracker;
use crate::{estimate_tokens, normalize_newlines, truncate_to_token_budget};

/// 抽骨时代码块脱水行数阈值（DESIGN 5.7：超过 15 行的代码块脱水）。
/// Line-count threshold above which fenced code blocks are dehydrated during skeletal handoff.
const CODE_BLOCK_DEHYDRATE_LINE_LIMIT: usize = 15;

/// 抽骨脱水：使用 `pulldown-cmark` 识别 CommonMark 围栏代码块（杜绝缩进伪闭合），
/// 超过 15 行的代码块替换为 `[代码片段已归档 -> #seq]`（DESIGN 5.7），并统一归一化为 `\n`。
/// Dehydrate CommonMark fenced code blocks exceeding 15 body lines using `pulldown-cmark`.
pub fn dehydrate_long_code_blocks(raw_text: &str, seq: u64) -> String {
    let text = normalize_newlines(raw_text);
    if text.is_empty() {
        return String::new();
    }

    // 正文行数取自解析器给出的代码文本（已剥离容器前缀与闭合围栏），
    // 避免引用块/深缩进列表内的闭合行被误计为正文。
    // Body lines come from the parser's code text, which already excludes container
    // prefixes and the closing fence.
    let mut fenced_ranges: Vec<(usize, usize, usize)> = Vec::new();
    // (start, end, 已见换行数, 末段是否以换行结尾, 是否见过文本)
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

    // 去重并排序区间（避免嵌套重复事件）/ Sort & deduplicate ranges.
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

/// 消息抽骨后是否还剩内容；工具原始输出、思考和预取切片没有骨架，进不了塔。
/// Whether a message leaves anything in the tower: raw tool output, thinking and prefetch do not.
pub fn has_skeleton(msg: &Message) -> bool {
    skeletonize_message(msg).is_some()
}

pub(super) fn skeletonize_message(msg: &Message) -> Option<String> {
    let role_label = match msg.role {
        Role::User if is_job_notice(msg) => "NOTICE",
        Role::User => "USER",
        Role::Assistant => "ASSISTANT",
        Role::System => "SYSTEM",
        Role::Tool => "TOOL",
    };

    let mut parts: Vec<String> = Vec::new();
    for block in &msg.blocks {
        match block {
            // 100% 剥离机器载荷：thinking、tool_result 原始输出、预取切片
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
                // 单行工具路标 / Single-line tool signpost.
                let rat = rationale
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" ({})", normalize_newlines(s)))
                    .unwrap_or_default();
                parts
                    .push(format!("[已执行 #{}: {}{} -> 查详情调 h.history({{seq:{}}})]", msg.seq, name, rat, msg.seq));
            }
            Block::Image { blob, alt_text } => {
                let summary = alt_text.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("已归档图像");
                parts.push(format!("[图片附件 #{}: 已在第 #{} 轮识别 -> {}]", blob.rev_short, msg.seq, summary));
            }
            Block::SystemSquash { summary, .. } => {
                let s = normalize_newlines(summary.trim());
                if !s.is_empty() {
                    parts.push(s);
                }
            }
        }
    }

    // 若消息已剥离正文内联标签但携带了 extracted_notes，补回抽骨骨架中的笔记结晶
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

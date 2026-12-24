//! Tier 2: one short card per old chapter.

use harness_types::message::{Block, Message, Role};

use super::tier3::dehydrate_long_code_blocks;
use super::types::ChapterCard;
use crate::{count_token_chars, estimate_tokens, normalize_newlines, truncate_to_token_budget};

pub(super) fn build_tier2(cards: &[ChapterCard], budget_tokens: u64) -> (String, u64) {
    if cards.is_empty() || budget_tokens == 0 {
        return (String::new(), 0);
    }
    let mut sorted = cards.to_vec();
    sorted.sort_by(|a, b| {
        a.start_seq
            .cmp(&b.start_seq)
            .then_with(|| a.end_seq.cmp(&b.end_seq))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.outcome_summary.cmp(&b.outcome_summary))
    });

    let header = "[L3.2 远古历史章节卡]".to_string();
    let (h_ascii, h_non_ascii) = count_token_chars(&header);
    let mut ascii_acc = h_ascii;
    let mut non_ascii_acc = h_non_ascii;
    let mut selected_rev = Vec::new();

    // 倒序滑动窗口遇到第一条放不下的章节卡立即 break，保证连续后缀无时间空洞。
    // Reverse window breaks on first card exceeding budget to preserve contiguous suffix.
    for card in sorted.iter().rev() {
        let quotes = if card.user_quotes.is_empty() {
            String::new()
        } else {
            let norm_quotes: Vec<String> = card.user_quotes.iter().map(|q| normalize_newlines(q)).collect();
            format!(" | 用户原话: {}", norm_quotes.join(" / "))
        };
        let line = format!(
            "- [#{}-#{}] {}: {}{}",
            card.start_seq,
            card.end_seq,
            normalize_newlines(&card.title),
            normalize_newlines(&card.outcome_summary),
            quotes
        );
        let (la, lna) = count_token_chars(&line);
        let next_tokens = (ascii_acc + 1 + la).div_ceil(4) + (non_ascii_acc + lna);
        let declared_tokens = (ascii_acc.div_ceil(4) + non_ascii_acc).saturating_add(card.token_count);
        if next_tokens.max(declared_tokens) <= budget_tokens {
            ascii_acc += 1 + la;
            non_ascii_acc += lna;
            selected_rev.push(line);
        } else {
            break;
        }
    }

    if selected_rev.is_empty() {
        return (String::new(), 0);
    }
    selected_rev.reverse();
    let mut lines = vec![header];
    lines.extend(selected_rev);
    let text = lines.join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens)
}

/// 将被 Tier 3 逐出的历史消息序列确定性压缩为一张 ~350 Token 章节卡（保留 `user_quotes`）。
/// Deterministically compress evicted Tier 3 messages into a ~350-token ChapterCard preserving `user_quotes`.
pub fn compress_messages_to_chapter_card(
    id: impl Into<String>,
    messages: &[Message],
    candidate_seqs: &[u64],
) -> Option<ChapterCard> {
    if candidate_seqs.is_empty() {
        return None;
    }
    let mut seqs: Vec<u64> = candidate_seqs.to_vec();
    seqs.sort_unstable();
    seqs.dedup();

    let selected: Vec<&Message> =
        messages.iter().filter(|m| seqs.binary_search(&m.seq).is_ok() && !m.is_pinned).collect();
    if selected.is_empty() {
        return None;
    }

    let start_seq = selected.iter().map(|m| m.seq).min().unwrap_or(0);
    let end_seq = selected.iter().map(|m| m.seq).max().unwrap_or(start_seq);

    let mut user_quotes: Vec<String> = Vec::new();
    let mut summary_parts: Vec<String> = Vec::new();
    // Keep the opening pair and a rolling closing pair, including late conclusions.
    let mut remember = |part: String| {
        if summary_parts.len() == 4 {
            summary_parts.remove(2);
        }
        summary_parts.push(part);
    };
    let mut first_user_title: Option<String> = None;

    for msg in &selected {
        for block in &msg.blocks {
            match block {
                Block::Text { text } => {
                    let norm = normalize_newlines(text).trim().to_string();
                    if norm.is_empty() {
                        continue;
                    }
                    if msg.is_real_user_input() {
                        let quote = truncate_to_token_budget(&norm, 48);
                        if first_user_title.is_none() {
                            first_user_title = Some(truncate_to_token_budget(&norm, 16));
                        }
                        if user_quotes.len() < 3 && !quote.is_empty() {
                            user_quotes.push(quote);
                        }
                    } else if msg.role == Role::Assistant {
                        let snippet = truncate_to_token_budget(&dehydrate_long_code_blocks(&norm, msg.seq), 64);
                        if !snippet.is_empty() {
                            remember(format!("#{} {}", msg.seq, snippet));
                        }
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    let norm = normalize_newlines(summary).trim().to_string();
                    if !norm.is_empty() {
                        remember(truncate_to_token_budget(&norm, 64));
                    }
                }
                Block::ToolUse { name, rationale, .. } => {
                    let rat = rationale.as_deref().map(str::trim).unwrap_or("");
                    if rat.is_empty() {
                        remember(format!("#{} {}", msg.seq, name));
                    } else {
                        remember(format!(
                            "#{} {}: {}",
                            msg.seq,
                            name,
                            truncate_to_token_budget(&normalize_newlines(rat), 32)
                        ));
                    }
                }
                _ => {}
            }
        }
    }

    let title =
        first_user_title.filter(|s| !s.is_empty()).unwrap_or_else(|| format!("章节 #{}-#{}", start_seq, end_seq));
    let raw_summary = if summary_parts.is_empty() {
        format!("压缩历史轮次 #{}..#{}（{} 条消息）", start_seq, end_seq, selected.len())
    } else {
        // Split the token budget too; a long opening must not clip the last entry.
        let per_part = 196 / summary_parts.len() as u64;
        summary_parts.iter().map(|s| truncate_to_token_budget(s, per_part)).collect::<Vec<_>>().join("; ")
    };
    let outcome_summary = truncate_to_token_budget(&raw_summary, 200);
    let token_count = estimate_tokens(&title)
        + estimate_tokens(&outcome_summary)
        + user_quotes.iter().map(|q| estimate_tokens(q)).sum::<u64>();

    Some(ChapterCard {
        id: id.into(),
        start_seq,
        end_seq,
        title,
        user_quotes,
        outcome_summary,
        token_count: token_count.min(350),
    })
}

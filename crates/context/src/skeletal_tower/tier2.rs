//! Tier 2: what the user said in older rounds, kept in one short card per chapter.

use std::collections::{HashSet, VecDeque};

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

    let header = "[L3.2 更早的用户原话]".to_string();
    let (h_ascii, h_non_ascii) = count_token_chars(&header);
    let mut ascii_acc = h_ascii;
    let mut non_ascii_acc = h_non_ascii;
    let mut selected_rev = Vec::new();

    // Old rounds keep only the user's words, one per line; clipped step summaries were almost never used again.
    // Newest first, stopping at the first that does not fit, so there is no gap in time.
    let mut seqs = HashSet::new();
    let mut openings = HashSet::new();
    'cards: for card in sorted.iter().rev() {
        for quote in card.user_quotes.iter().rev() {
            let quote = quote.split_whitespace().collect::<Vec<_>>().join(" ");
            // Cards written before quotes carried their number only have a range.
            let numbered = quote
                .strip_prefix('#')
                .and_then(|rest| rest.split_once(' '))
                .and_then(|(n, text)| Some((n.parse::<u64>().ok()?, text)));
            let text = numbered.map_or(quote.as_str(), |(_, text)| text);
            if text.is_empty() {
                continue;
            }
            // Repeated compaction can list one message in several cards.
            let opening: String = text.chars().take(24).collect();
            let repeated = match numbered {
                Some((seq, _)) => !seqs.insert(seq),
                None => openings.contains(&opening),
            };
            openings.insert(opening);
            if repeated {
                continue;
            }
            let line = match numbered {
                Some((seq, _)) => format!("- #{seq} {text}"),
                None => format!("- [#{}-#{}] {text}", card.start_seq, card.end_seq),
            };
            let (la, lna) = count_token_chars(&line);
            if (ascii_acc + 1 + la).div_ceil(4) + (non_ascii_acc + lna) > budget_tokens {
                break 'cards;
            }
            ascii_acc += 1 + la;
            non_ascii_acc += lna;
            selected_rev.push(line);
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

/// Limit for one user quote of a card.
const CARD_QUOTE_TOKENS: u64 = 120;
/// Limit for all quotes of a card.
const CARD_QUOTES_TOKENS: u64 = 330;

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

    let mut user_quotes: VecDeque<(String, u64)> = VecDeque::new();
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
                        if first_user_title.is_none() {
                            first_user_title = Some(truncate_to_token_budget(&norm, 16));
                        }
                        let quote = format!("#{} {}", msg.seq, truncate_to_token_budget(&norm, CARD_QUOTE_TOKENS));
                        let tokens = estimate_tokens(&quote);
                        user_quotes.push_back((quote, tokens));
                        // Over budget the oldest words go first; their originals stay in history.
                        while user_quotes.iter().map(|(_, n)| n).sum::<u64>() > CARD_QUOTES_TOKENS {
                            user_quotes.pop_front();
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
    let user_quotes: Vec<String> = user_quotes.into_iter().map(|(quote, _)| quote).collect();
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

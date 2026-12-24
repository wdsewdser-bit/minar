//! 15k 3-tier skeletal memory tower (with permanent Pins), image TTL folding, and ratio-based handoff (SPEC 4.1 & DESIGN 5.7).

use std::collections::BTreeSet;

use harness_types::features::HarnessFeatures;
use harness_types::MessageId;

use self::tier1::{build_tier1, TIER1_HEADER};
use self::tier2::build_tier2;
use self::tier3::{build_tier3, skeletonize_message, RenderedTier3Msg, TIER3_HEADER};
use crate::{count_token_chars, estimate_tokens};

pub use crate::note_text::note_display_kind;

pub use self::image_fold::{fold_expired_images, DEFAULT_IMAGE_TTL_TURNS};
pub use self::tier1::STANDING_LABEL;
pub use self::tier2::compress_messages_to_chapter_card;
pub use self::tier3::{dehydrate_long_code_blocks, has_skeleton};
pub use self::types::{
    ChapterCard, HotFileEntry, LedgerNoteEntry, PinnedItem, SkeletalTower, SkeletalTowerInput, TowerBudget,
};

mod image_fold;
mod tier1;
mod tier2;
mod tier3;
mod types;

/// 行拼接精确预算追踪器（将行间 `\n` 纳入计算，与 `estimate_tokens(&lines.join("\n"))` 100% 吻合）。
/// Exact newline-aware token accumulator matching `estimate_tokens(&lines.join("\n"))`.
#[derive(Default)]
struct LineTokenTracker {
    lines: Vec<String>,
    ascii_chars: u64,
    non_ascii_chars: u64,
}

impl LineTokenTracker {
    fn push(&mut self, line: String) {
        let (a, na) = count_token_chars(&line);
        if !self.lines.is_empty() {
            self.ascii_chars += 1; // "\n"
        }
        self.ascii_chars += a;
        self.non_ascii_chars += na;
        self.lines.push(line);
    }

    fn tokens_if_push(&self, line: &str) -> u64 {
        let (a, na) = count_token_chars(line);
        let sep = u64::from(!self.lines.is_empty());
        (self.ascii_chars + sep + a).div_ceil(4) + (self.non_ascii_chars + na)
    }

    fn current_tokens(&self) -> u64 {
        if self.lines.is_empty() {
            0
        } else {
            self.ascii_chars.div_ceil(4) + self.non_ascii_chars
        }
    }

    fn finish(self) -> (String, u64) {
        let text = self.lines.join("\n");
        let tokens = estimate_tokens(&text);
        (text, tokens)
    }
}

/// 构建 15k 三级抽骨记忆塔（纯函数，字节确定性输出）。
/// Build the 3-level skeletal memory tower (pure & byte-deterministic).
pub fn build_skeletal_tower(input: &SkeletalTowerInput, features: &HarnessFeatures) -> SkeletalTower {
    build_skeletal_tower_with_live_pins(input, features, &BTreeSet::new())
}

/// Skip tower bodies already retained verbatim in the API child's live messages.
/// Only use this when those messages will actually be sent in the new window.
pub fn build_skeletal_tower_with_live_pins(
    input: &SkeletalTowerInput,
    features: &HarnessFeatures,
    live_pins: &BTreeSet<MessageId>,
) -> SkeletalTower {
    if !features.enable_skeletal_handoff {
        return SkeletalTower::disabled();
    }

    let messages = fold_expired_images(&input.messages, input.image_ttl_turns);
    let latest_user = messages.iter().rev().find(|msg| msg.is_real_user_input());
    // A latest input retained in the live window or already projected as a pin has
    // its own place. Otherwise reserve its Tier 3 space before admitting old pins/cards.
    let recent: Vec<_> = messages
        .iter()
        .filter(|msg| !msg.is_pinned && !live_pins.contains(&msg.id))
        .filter_map(|message| skeletonize_message(message).map(|line| RenderedTier3Msg { message, line }))
        .collect();
    let latest_user_idx = latest_user.and_then(|user| recent.iter().rposition(|entry| entry.message.id == user.id));
    let user_reserve = latest_user_idx.map_or(0, |idx| {
        let line = &recent[idx].line;
        estimate_tokens(TIER3_HEADER)
            .saturating_add(estimate_tokens(line))
            .saturating_add(1)
            .min(input.budget.tier3_tokens)
            .min(input.budget.total_tokens.saturating_sub(estimate_tokens(TIER1_HEADER) + 2))
    });
    let old_history_budget = input.budget.total_tokens.saturating_sub(user_reserve + 2);
    let (tier1_text, tier1_tokens, pinned_overflow) =
        build_tier1(input, &messages, live_pins, latest_user.map(|m| &m.id), old_history_budget);
    let effective_t2_budget = input.budget.tier2_tokens.min(old_history_budget.saturating_sub(tier1_tokens));

    // -------------------------------------------------------------------------
    // Tier 2: 远古历史章节卡目录（连续后缀，保留 user_quotes 与 [start_seq..end_seq]）
    // -------------------------------------------------------------------------
    let (tier2_text, tier2_tokens) = build_tier2(&input.chapter_cards, effective_t2_budget);

    // 预留至多 2 个跨层分隔符 `\n\n` (~1 tok) 以确保渲染后总 Token 不突破 total_tokens
    let section_sep_reserve = if tier2_text.is_empty() { 1 } else { 2 };
    let remaining_after_t2 = input
        .budget
        .total_tokens
        .saturating_sub(tier1_tokens)
        .saturating_sub(tier2_tokens)
        .saturating_sub(section_sep_reserve);
    // Non-message pins (e.g. pinned notes) may themselves exceed the soft tower
    // cap. Even then do not silently drop the latest user's input.
    let effective_t3_budget = input.budget.tier3_tokens.min(remaining_after_t2.max(user_reserve));

    let (tier3_text, tier3_tokens, chapter_compression_candidate_seqs) =
        build_tier3(&recent, effective_t3_budget, latest_user_idx);

    let mut sections = Vec::new();
    if !tier1_text.is_empty() {
        sections.push(tier1_text.clone());
    }
    if !tier2_text.is_empty() {
        sections.push(tier2_text.clone());
    }
    if !tier3_text.is_empty() {
        sections.push(tier3_text.clone());
    }
    let rendered_text = sections.join("\n\n");
    let total_tokens = estimate_tokens(&rendered_text);

    SkeletalTower {
        enabled: true,
        tier1_text,
        tier2_text,
        tier3_text,
        rendered_text,
        tier1_tokens,
        tier2_tokens,
        tier3_tokens,
        total_tokens,
        pinned_overflow,
        chapter_compression_candidate_seqs,
    }
}

//! 15k 三级抽骨记忆塔（含 Pin 永驻）、图片 TTL 折叠与按比例换窗决策（SPEC 4.1 & DESIGN 5.7）。
//! 15k 3-tier skeletal memory tower (with permanent Pins), image TTL folding, and ratio-based handoff (SPEC 4.1 & DESIGN 5.7).

use std::collections::BTreeSet;

use harness_types::backend::{RequestCapabilities, SquashStrategy};
use harness_types::events::{Block, Message, Role};
use harness_types::features::{ContextLimits, HarnessFeatures};
use serde::{Deserialize, Serialize};

use crate::estimate_tokens;

/// 默认图片活跃窗口保留轮数（DESIGN 5.x：保留 3 轮后自动折叠）。
/// Default active-window retention turns for images before TTL folding.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;

/// 抽骨时代码块脱水行数阈值（DESIGN 5.7：超过 15 行的代码块脱水）。
/// Line-count threshold above which fenced code blocks are dehydrated during skeletal handoff.
pub const CODE_BLOCK_DEHYDRATE_LINE_LIMIT: usize = 15;

/// Layer 3 抽骨记忆塔标准总上限（15,000 Tokens，按 2:3:10 分为三级）。
/// Standard Layer 3 skeletal tower ceiling (15,000 tokens, split 2:3:10 across 3 tiers).
pub const DEFAULT_TOWER_TOTAL_TOKENS: u64 = 15_000;

/// 当有效上限低于此阈值时，记忆塔总上限按 25% 比例缩放以避免挤压 Layer 1/2/4。
/// When effective_limit < 60,000, scale tower budget proportionally to 25% of effective_limit.
pub const PROPORTIONAL_SCALE_CUTOFF_TOKENS: u64 = 60_000;

/// 换窗触发原因 / Reason for triggering skeletal handoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    HintThreshold,
    UrgeThreshold,
    ForceThreshold,
    CacheExpired,
    AgyMicroWindow,
}

/// 换窗评估动作（纯函数输出）/ Evaluated handoff action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum HandoffAction {
    /// 特性开关 enable_skeletal_handoff == false，跳过抽骨换窗 / Skeletal handoff disabled.
    Disabled,
    /// 未达到任何比例阈值 / Below all thresholds.
    None,
    /// 达到 hint 比例（默认 0.50）：Idle 边界提示可换窗 / Hint to handoff at natural Idle breakpoint.
    Hint,
    /// 达到 urge 比例（默认 0.75）：要求本任务下一断点换窗 / Urge handoff at next breakpoint.
    Urge,
    /// 达到 force 比例（默认 0.90）或缓存过期规则：强制换窗 / Force handoff.
    ForceHandoff { reason: HandoffReason },
    /// AGY 显式配置了 agy_micro_window_ratio 且达标 / Explicit agy micro-window rebuild.
    MicroWindowRebuild,
}

/// 换窗比例评估报告 / Ratio-based handoff evaluation report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandoffDecision {
    pub effective_limit: u64,
    pub current_usage_tokens: u64,
    pub usage_ratio: f64,
    pub action: HandoffAction,
}

/// 按有效上限比例评估是否需要换窗（DESIGN 5.7：不写死 55k Token，全部按 effective_limit 比例）。
/// Evaluate handoff trigger strictly using ratios of `effective_limit` (DESIGN 5.7).
pub fn evaluate_handoff(
    limits: &ContextLimits,
    capabilities: &RequestCapabilities,
    features: &HarnessFeatures,
    model_window: u64,
    max_output_reserve: u64,
    current_usage_tokens: u64,
    idle_secs: u64,
) -> HandoffDecision {
    let effective_limit = limits.effective_limit(model_window, max_output_reserve);
    let usage_ratio = if effective_limit == 0 {
        if current_usage_tokens > 0 { 1.0 } else { 0.0 }
    } else {
        current_usage_tokens as f64 / effective_limit as f64
    };

    if !features.enable_skeletal_handoff {
        return HandoffDecision {
            effective_limit,
            current_usage_tokens,
            usage_ratio,
            action: HandoffAction::Disabled,
        };
    }

    let action = if usage_ratio >= limits.thresholds.force as f64 {
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold,
        }
    } else if idle_secs > capabilities.cache_ttl_secs
        && usage_ratio >= limits.cache_expiry_handoff_ratio as f64
    {
        HandoffAction::ForceHandoff {
            reason: HandoffReason::CacheExpired,
        }
    } else if capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild
        && limits
            .agy_micro_window_ratio
            .map(|r| usage_ratio >= r as f64)
            .unwrap_or(false)
    {
        HandoffAction::MicroWindowRebuild
    } else if usage_ratio >= limits.thresholds.urge as f64 {
        HandoffAction::Urge
    } else if usage_ratio >= limits.thresholds.hint as f64 {
        HandoffAction::Hint
    } else {
        HandoffAction::None
    };

    HandoffDecision {
        effective_limit,
        current_usage_tokens,
        usage_ratio,
        action,
    }
}

/// 三级抽骨记忆塔容量预算 / Token budget for the 3-level skeletal memory tower.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TowerBudget {
    pub total_tokens: u64,
    pub tier1_tokens: u64,
    pub tier2_tokens: u64,
    pub tier3_tokens: u64,
}

impl Default for TowerBudget {
    fn default() -> Self {
        Self {
            total_tokens: 15_000,
            tier1_tokens: 2_000,
            tier2_tokens: 3_000,
            tier3_tokens: 10_000,
        }
    }
}

impl TowerBudget {
    /// 根据有效上下文上限计算三级记忆塔预算（按 DESIGN 5.7 比例原则）。
    /// Compute 3-tier tower budget from `effective_limit`.
    ///
    /// 冲突取舍说明 / Conflict resolution note:
    /// SPEC 4.1 规定 Layer 3 为 15,000 Tokens (2k/3k/10k)，而 DESIGN 5.7 要求按有效上限比例配置避免小窗口溢出。
    /// 因此当 `effective_limit >= 60,000` 时采用 SPEC 标准 `15,000` (2k/3k/10k)；
    /// 当 `effective_limit < 60,000` 时按 `effective_limit * 25%` 等比例缩放并保持 2:3:10 分配。
    pub fn for_effective_limit(effective_limit: u64) -> Self {
        if effective_limit >= PROPORTIONAL_SCALE_CUTOFF_TOKENS {
            return Self::default();
        }
        let total = (effective_limit.saturating_mul(25) / 100).min(DEFAULT_TOWER_TOTAL_TOKENS);
        let tier1 = total.saturating_mul(2) / 15;
        let tier2 = total.saturating_mul(3) / 15;
        let tier3 = total.saturating_sub(tier1).saturating_sub(tier2);
        Self {
            total_tokens: total,
            tier1_tokens: tier1,
            tier2_tokens: tier2,
            tier3_tokens: tier3,
        }
    }
}

/// 用户手动 📌 Pin 钉住项（消息/文件切片/决策，在第一级永驻不淘汰）。
/// User-pinned item (message/slice/decision) permanently retained in Tier 1.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedItem {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_seq: Option<u64>,
}

/// 账本 <note> 条目输入 / Ledger note entry for Tier 1 assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerNoteEntry {
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_seq: Option<u64>,
    pub is_pinned: bool,
}

/// 热文件工作集条目 / Hot file workset entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotFileEntry {
    pub path_display: String,
    pub rev_short: String,
    pub last_touched_seq: u64,
    pub is_pinned: bool,
}

/// 第二级远古历史章节卡（~350 Tokens/卡，含 user_quotes）。
/// Tier 2 historical chapter card (~350 tokens/card, preserving user_quotes).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterCard {
    pub id: String,
    pub start_seq: u64,
    pub end_seq: u64,
    pub title: String,
    pub user_quotes: Vec<String>,
    pub outcome_summary: String,
    pub token_count: u64,
}

/// 构建抽骨记忆塔的纯函数输入 / Pure input for building the 3-level skeletal tower.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkeletalTowerInput {
    pub budget: TowerBudget,
    pub core_ledger_summary: String,
    pub pinned_items: Vec<PinnedItem>,
    pub notes: Vec<LedgerNoteEntry>,
    pub hot_files: Vec<HotFileEntry>,
    pub chapter_cards: Vec<ChapterCard>,
    pub messages: Vec<Message>,
    #[serde(default = "default_image_ttl_turns")]
    pub image_ttl_turns: u64,
}

fn default_image_ttl_turns() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

/// 抽骨记忆塔输出 / Built 3-level skeletal tower result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkeletalTower {
    pub enabled: bool,
    pub tier1_text: String,
    pub tier2_text: String,
    pub tier3_text: String,
    pub rendered_text: String,
    pub tier1_tokens: u64,
    pub tier2_tokens: u64,
    pub tier3_tokens: u64,
    pub total_tokens: u64,
    /// 第一级 Pin 永驻项是否超出 tier1_tokens 软预算（永驻项绝不丢弃，仅置位告警标记）。
    /// True if permanent pinned items alone exceed tier1_tokens (pins are never evicted).
    pub pinned_overflow: bool,
    /// 因超出第三级预算而被移出近期流、可压缩为章节卡的消息 seq 列表。
    /// Message seqs evicted from Tier 3 due to budget, candidates for chapter_card compression.
    pub chapter_compression_candidate_seqs: Vec<u64>,
}

impl SkeletalTower {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            tier1_text: String::new(),
            tier2_text: String::new(),
            tier3_text: String::new(),
            rendered_text: String::new(),
            tier1_tokens: 0,
            tier2_tokens: 0,
            tier3_tokens: 0,
            total_tokens: 0,
            pinned_overflow: false,
            chapter_compression_candidate_seqs: Vec::new(),
        }
    }
}

/// 图片 TTL 折叠（纯函数）：截图在活跃窗口保留 `image_ttl_turns`（默认 3）轮后，
/// 自动替换为 `[图片附件 #rev_short: 已在第 #seq 轮识别 -> 摘要]`。
///
/// Pure image TTL folding: images aged >= `image_ttl_turns` user turns are replaced with
/// `[图片附件 #rev_short: 已在第 #seq 轮识别 -> summary]`.
pub fn fold_expired_images(messages: &[Message], image_ttl_turns: u64) -> Vec<Message> {
    if messages.is_empty() {
        return Vec::new();
    }

    let mut msg_turn_ordinals = Vec::with_capacity(messages.len());
    let mut user_turns: u64 = 0;
    for msg in messages {
        if msg.role == Role::User {
            user_turns += 1;
        }
        msg_turn_ordinals.push(user_turns.saturating_sub(1));
    }
    let latest_turn = user_turns.saturating_sub(1);

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            let age = latest_turn.saturating_sub(msg_turn_ordinals[idx]);
            if age < image_ttl_turns {
                return msg.clone();
            }
            let mut cloned = msg.clone();
            cloned.blocks = cloned
                .blocks
                .into_iter()
                .map(|b| match b {
                    Block::Image { blob, alt_text } => {
                        let summary = alt_text
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("已归档图像");
                        Block::Text {
                            text: format!(
                                "[图片附件 #{}: 已在第 #{} 轮识别 -> {}]",
                                blob.rev_short, msg.seq, summary
                            ),
                        }
                    }
                    other => other,
                })
                .collect();
            cloned
        })
        .collect()
}

/// 抽骨脱水：超过 15 行的 Markdown 围栏代码块替换为 `[代码片段已归档 -> #seq]`（DESIGN 5.7）。
/// Dehydrate fenced code blocks exceeding 15 body lines to `[代码片段已归档 -> #seq]`.
pub fn dehydrate_long_code_blocks(text: &str, seq: u64) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut line_start = 0usize;

    struct ActiveFence {
        ch: u8,
        len: usize,
        start_offset: usize,
        body_lines: usize,
    }
    let mut active: Option<ActiveFence> = None;

    while line_start < bytes.len() {
        let mut line_end = line_start;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let line_end_with_nl = if line_end < bytes.len() && bytes[line_end] == b'\n' {
            line_end + 1
        } else {
            line_end
        };

        let line = &text[line_start..line_end];
        let trimmed = line
            .trim_start_matches(|c| c == ' ' || c == '\t')
            .trim_end_matches('\r');

        match &mut active {
            None => {
                if let Some((ch, len, rest)) = parse_fence_start(trimmed) {
                    if !(ch == b'`' && rest.contains('`')) {
                        active = Some(ActiveFence {
                            ch,
                            len,
                            start_offset: line_start,
                            body_lines: 0,
                        });
                        line_start = line_end_with_nl;
                        continue;
                    }
                }
                out.push_str(&text[line_start..line_end_with_nl]);
            }
            Some(fence) => {
                if is_fence_end(trimmed, fence.ch, fence.len) {
                    if fence.body_lines > CODE_BLOCK_DEHYDRATE_LINE_LIMIT {
                        out.push_str(&format!("[代码片段已归档 -> #{}]\n", seq));
                    } else {
                        out.push_str(&text[fence.start_offset..line_end_with_nl]);
                    }
                    active = None;
                } else {
                    fence.body_lines += 1;
                }
            }
        }

        line_start = line_end_with_nl;
    }

    // 处理未闭合围栏 / Handle unclosed fence at EOF.
    if let Some(fence) = active {
        if fence.body_lines > CODE_BLOCK_DEHYDRATE_LINE_LIMIT {
            out.push_str(&format!("[代码片段已归档 -> #{}]", seq));
        } else {
            out.push_str(&text[fence.start_offset..]);
        }
    }

    out.trim_end().to_string()
}

fn parse_fence_start(trimmed: &str) -> Option<(u8, usize, &str)> {
    let bytes = trimmed.as_bytes();
    let &ch = bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len >= 3 {
        Some((ch, len, &trimmed[len..]))
    } else {
        None
    }
}

fn is_fence_end(trimmed: &str, ch: u8, min_len: usize) -> bool {
    let bytes = trimmed.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < min_len {
        return false;
    }
    bytes[len..].iter().all(|&b| b == b' ' || b == b'\t' || b == b'\r')
}

/// 构建 15k 三级抽骨记忆塔（纯函数，字节确定性输出）。
/// Build the 3-level skeletal memory tower (pure & byte-deterministic).
pub fn build_skeletal_tower(
    input: &SkeletalTowerInput,
    features: &HarnessFeatures,
) -> SkeletalTower {
    if !features.enable_skeletal_handoff {
        return SkeletalTower::disabled();
    }

    // -------------------------------------------------------------------------
    // Tier 1: 核心账本 + 📌 Pin 永驻项 + 活跃 <note> + 热文件工作集
    // -------------------------------------------------------------------------
    let (tier1_text, tier1_tokens, pinned_overflow) = build_tier1(input);

    // -------------------------------------------------------------------------
    // Tier 2: 远古历史章节卡目录（保留 user_quotes 与 [start_seq..end_seq]）
    // -------------------------------------------------------------------------
    let (tier2_text, tier2_tokens) = build_tier2(&input.chapter_cards, input.budget.tier2_tokens);

    // -------------------------------------------------------------------------
    // Tier 3: 近期完整抽骨纯文字对话流（100% 剥离机器载荷，保留用户原文/助手正文/单行路标）
    // -------------------------------------------------------------------------
    let (tier3_text, tier3_tokens, chapter_compression_candidate_seqs) = build_tier3(
        &input.messages,
        input.image_ttl_turns,
        input.budget.tier3_tokens,
        features,
    );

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
    let total_tokens = tier1_tokens + tier2_tokens + tier3_tokens;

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

fn build_tier1(input: &SkeletalTowerInput) -> (String, u64, bool) {
    let mut lines: Vec<String> = vec!["[L3.1 核心账本与 Pin 永驻]".to_string()];
    let mut used = estimate_tokens(&lines[0]);

    // 1. 📌 所有 Pin 永驻项无条件先行写入（绝不因预算淘汰）
    // 1. All pinned items are unconditionally preserved first (never evicted).
    let mut sorted_pins = input.pinned_items.clone();
    sorted_pins.sort_by(|a, b| a.source_seq.cmp(&b.source_seq).then_with(|| a.id.cmp(&b.id)));
    for pin in &sorted_pins {
        let seq_hint = pin
            .source_seq
            .map(|s| format!(" @#{}", s))
            .unwrap_or_default();
        let line = format!("- 📌 [PIN:{}{}] {}: {}", pin.kind, seq_hint, pin.title, pin.content);
        used += estimate_tokens(&line);
        lines.push(line);
    }

    let mut pinned_notes: Vec<&LedgerNoteEntry> = input
        .notes
        .iter()
        .filter(|n| n.is_pinned)
        .collect();
    pinned_notes.sort_by(|a, b| a.id.cmp(&b.id));
    for n in pinned_notes {
        let line = format_note_line(n);
        used += estimate_tokens(&line);
        lines.push(line);
    }

    let mut pinned_files: Vec<&HotFileEntry> = input
        .hot_files
        .iter()
        .filter(|f| f.is_pinned)
        .collect();
    pinned_files.sort_by(|a, b| a.path_display.cmp(&b.path_display));
    for f in pinned_files {
        let line = format!("- 📌 [FILE] {} (rev: {}, seq: #{})", f.path_display, f.rev_short, f.last_touched_seq);
        used += estimate_tokens(&line);
        lines.push(line);
    }

    let pinned_overflow = used > input.budget.tier1_tokens;

    // 2. 非 Pin 核心账本摘要、活跃 <note> 与热文件在剩余预算内填充
    // 2. Fill remaining Tier 1 budget with core summary, active notes, and hot files.
    if !input.core_ledger_summary.trim().is_empty() {
        let summary_line = format!("摘要: {}", input.core_ledger_summary.trim());
        let cost = estimate_tokens(&summary_line);
        if used + cost <= input.budget.tier1_tokens || lines.len() == 1 {
            used += cost;
            lines.push(summary_line);
        }
    }

    let mut active_notes: Vec<&LedgerNoteEntry> = input
        .notes
        .iter()
        .filter(|n| !n.is_pinned && n.status.as_deref() != Some("revoked"))
        .collect();
    active_notes.sort_by(|a, b| a.evidence_seq.cmp(&b.evidence_seq).then_with(|| a.id.cmp(&b.id)));
    for n in active_notes {
        let line = format_note_line(n);
        let cost = estimate_tokens(&line);
        if used + cost <= input.budget.tier1_tokens {
            used += cost;
            lines.push(line);
        }
    }

    let mut hot_files: Vec<&HotFileEntry> = input
        .hot_files
        .iter()
        .filter(|f| !f.is_pinned)
        .collect();
    hot_files.sort_by(|a, b| {
        b.last_touched_seq
            .cmp(&a.last_touched_seq)
            .then_with(|| a.path_display.cmp(&b.path_display))
    });
    for f in hot_files {
        let line = format!("- [HOT] {} (rev: {}, seq: #{})", f.path_display, f.rev_short, f.last_touched_seq);
        let cost = estimate_tokens(&line);
        if used + cost <= input.budget.tier1_tokens {
            used += cost;
            lines.push(line);
        }
    }

    let text = lines.join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens, pinned_overflow)
}

fn format_note_line(n: &LedgerNoteEntry) -> String {
    let pin_prefix = if n.is_pinned { "📌 " } else { "" };
    let task = n
        .task_key
        .as_deref()
        .map(|t| format!(" task={}", t))
        .unwrap_or_default();
    let status = n
        .status
        .as_deref()
        .map(|s| format!(" status={}", s))
        .unwrap_or_default();
    let ev = n
        .evidence_seq
        .map(|e| format!(" evidence=#{}", e))
        .unwrap_or_default();
    format!("- {}[note:{}{}{}{}] {}", pin_prefix, n.kind, task, status, ev, n.content)
}

fn build_tier2(cards: &[ChapterCard], budget_tokens: u64) -> (String, u64) {
    if cards.is_empty() || budget_tokens == 0 {
        return (String::new(), 0);
    }
    let mut sorted = cards.to_vec();
    sorted.sort_by(|a, b| {
        a.start_seq
            .cmp(&b.start_seq)
            .then_with(|| a.end_seq.cmp(&b.end_seq))
            .then_with(|| a.id.cmp(&b.id))
    });

    let header = "[L3.2 远古历史章节卡]".to_string();
    let header_cost = estimate_tokens(&header);
    let mut used = header_cost;
    let mut selected_rev = Vec::new();

    // 从最近章节往前挑选，确保紧接 Tier 3 的连续性，再恢复时间正序。
    // Select newest cards first within budget for continuity with Tier 3, then restore chronological order.
    for card in sorted.iter().rev() {
        let quotes = if card.user_quotes.is_empty() {
            String::new()
        } else {
            format!(" | 用户原话: {}", card.user_quotes.join(" / "))
        };
        let line = format!(
            "- [#{}-#{}] {}: {}{}",
            card.start_seq, card.end_seq, card.title, card.outcome_summary, quotes
        );
        let cost = card.token_count.max(estimate_tokens(&line));
        if used + cost <= budget_tokens {
            used += cost;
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

fn build_tier3(
    messages: &[Message],
    image_ttl_turns: u64,
    budget_tokens: u64,
    features: &HarnessFeatures,
) -> (String, u64, Vec<u64>) {
    if messages.is_empty() || budget_tokens == 0 {
        return (String::new(), 0, Vec::new());
    }

    let folded = fold_expired_images(messages, image_ttl_turns);
    let mut rendered_msgs: Vec<(u64, String)> = Vec::new();

    for msg in &folded {
        if let Some(line) = skeletonize_message(msg, features) {
            rendered_msgs.push((msg.seq, line));
        }
    }

    if rendered_msgs.is_empty() {
        return (String::new(), 0, Vec::new());
    }

    let header = "[L3.3 近期抽骨对话流]".to_string();
    let mut used = estimate_tokens(&header);
    let mut kept_rev: Vec<String> = Vec::new();
    let mut kept_seqs: BTreeSet<u64> = BTreeSet::new();

    for (seq, line) in rendered_msgs.iter().rev() {
        let cost = estimate_tokens(line);
        if used + cost <= budget_tokens {
            used += cost;
            kept_rev.push(line.clone());
            kept_seqs.insert(*seq);
        }
    }

    let candidate_seqs: Vec<u64> = rendered_msgs
        .iter()
        .filter(|(seq, _)| !kept_seqs.contains(seq))
        .map(|(seq, _)| *seq)
        .collect();

    if kept_rev.is_empty() {
        return (String::new(), 0, candidate_seqs);
    }

    kept_rev.reverse();
    let mut lines = vec![header];
    lines.extend(kept_rev);
    let text = lines.join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens, candidate_seqs)
}

fn skeletonize_message(msg: &Message, _features: &HarnessFeatures) -> Option<String> {
    let role_label = match msg.role {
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
            Block::Reasoning { .. } | Block::ToolResult { .. } | Block::PrefetchedContext { .. } => {}
            Block::Text { text } => {
                let dehydrated = if msg.role == Role::Assistant {
                    dehydrate_long_code_blocks(text, msg.seq)
                } else {
                    text.trim().to_string()
                };
                if !dehydrated.is_empty() {
                    parts.push(dehydrated);
                }
            }
            Block::ToolUse { name, rationale, .. } => {
                // 单行工具路标 / Single-line tool signpost.
                let rat = rationale
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" ({})", s))
                    .unwrap_or_default();
                parts.push(format!(
                    "[已执行 #{}: {}{} -> 查详情调 h.history({{seq:{}}})]",
                    msg.seq, name, rat, msg.seq
                ));
            }
            Block::Image { blob, alt_text } => {
                let summary = alt_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("已归档图像");
                parts.push(format!(
                    "[图片附件 #{}: 已在第 #{} 轮识别 -> {}]",
                    blob.rev_short, msg.seq, summary
                ));
            }
            Block::SystemSquash { summary, .. } => {
                if !summary.trim().is_empty() {
                    parts.push(summary.trim().to_string());
                }
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(format!("[#{} {}] {}", msg.seq, role_label, parts.join("\n")))
    }
}

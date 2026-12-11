//! 15k 3-tier skeletal memory tower (with permanent Pins), image TTL folding, and ratio-based handoff (SPEC 4.1 & DESIGN 5.7).

use harness_types::backend::{RequestCapabilities, SquashStrategy, TokenUsage};
use harness_types::events::{Block, Message, NoteTag, Role};
use harness_types::features::{ContextLimits, HarnessFeatures};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::{
    count_token_chars, estimate_tokens, normalize_message, normalize_newlines,
    truncate_to_token_budget,
};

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
    /// 未触发换窗或达到软水位 / No rollover trigger or soft watermark.
    None,
    /// 达到 hint 软水位（默认 0.50），仅用于状态 / Hint watermark (default 0.50); status only.
    Hint,
    /// 达到 urge 软水位（默认 0.75），不注入提示；委派任务含 <note> 的无工具回复仍可按 UrgeThreshold 自动换窗。
    /// Urge watermark (default 0.75); no model prompt. A tool-free delegation reply with a <note> can still roll over at UrgeThreshold.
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

/// 换窗阈值评估输入用量口径（未缓存输入 + 缓存读 + 已知缓存写，不含输出，保留未知缓存写标记）。
/// Input token accounting for handoff evaluation: uncached input + cache_read + known cache_write (excluding output).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffInputUsage {
    pub total_input_tokens: u64,
    pub cache_write_known: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_cache_write_tokens: Option<u64>,
}

/// 按规格口径计算换窗评估输入用量：未缓存输入 + 缓存读 + 已知缓存写，绝不混入输出；未知缓存写保持未知标记。
/// Compute handoff input usage from normalized TokenUsage without output tokens or fabricating unknown cache writes.
pub fn compute_handoff_input_usage(usage: &TokenUsage) -> HandoffInputUsage {
    let known_cache_write_tokens = if usage.cache_write_known {
        Some(usage.cache_write_tokens)
    } else {
        None
    };
    HandoffInputUsage {
        total_input_tokens: usage.total_input_tokens(),
        cache_write_known: usage.cache_write_known,
        known_cache_write_tokens,
    }
}

/// 计算模型有效上下文上限：优先复用 `ContextLimits::effective_limit`；
/// 若小窗口模型扣减 20k 换窗预留后归零但 `model_window > max_output_reserve`，则按可用空间的 75% 保底，避免死循环换窗。
/// Compute effective context limit with safe small-window fallback when `model_window <= max_output_reserve + 20_000`.
pub fn effective_context_limit(
    limits: &ContextLimits,
    model_window: u64,
    max_output_reserve: u64,
) -> u64 {
    let available = model_window.saturating_sub(max_output_reserve);
    if available == 0 {
        return 0;
    }
    let standard = limits.effective_limit(model_window, max_output_reserve);
    let proportional_floor = (available.saturating_mul(3) / 4)
        .max(1)
        .min(limits.limit_tokens);
    standard.max(proportional_floor)
}

/// 将 f32 十进制配置比例转为精确百万分比（ppm），并用 u128 交叉相乘判定 `usage / limit >= ratio`，消除 IEEE-754 精度误差。
/// Exact integer cross-multiplication against rounded ppm to avoid f32->f64 threshold boundary drift.
fn meets_ratio_threshold(usage: u64, effective_limit: u64, ratio: f32) -> bool {
    if effective_limit == 0 {
        return usage > 0;
    }
    let ratio_ppm = ((ratio as f64) * 1_000_000.0).round().clamp(0.0, 1_000_000.0) as u128;
    (usage as u128).saturating_mul(1_000_000) >= (effective_limit as u128).saturating_mul(ratio_ppm)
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
    let effective_limit = effective_context_limit(limits, model_window, max_output_reserve);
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

    let action = if effective_limit == 0 {
        HandoffAction::None
    } else if meets_ratio_threshold(current_usage_tokens, effective_limit, limits.thresholds.force) {
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold,
        }
    } else if capabilities.cache_ttl_secs > 0
        && idle_secs > capabilities.cache_ttl_secs
        && meets_ratio_threshold(
            current_usage_tokens,
            effective_limit,
            limits.cache_expiry_handoff_ratio,
        )
    {
        HandoffAction::ForceHandoff {
            reason: HandoffReason::CacheExpired,
        }
    } else if capabilities.squash_strategy == SquashStrategy::MicroWindowRebuild
        && limits
            .agy_micro_window_ratio
            .map(|r| meets_ratio_threshold(current_usage_tokens, effective_limit, r))
            .unwrap_or(false)
    {
        HandoffAction::MicroWindowRebuild
    } else if meets_ratio_threshold(current_usage_tokens, effective_limit, limits.thresholds.urge) {
        HandoffAction::Urge
    } else if meets_ratio_threshold(current_usage_tokens, effective_limit, limits.thresholds.hint) {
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
/// 自动替换为 `[图片附件 #rev_short: 已在第 #seq 轮识别 -> 摘要]`；
/// `is_pinned == true` 的消息永不折叠图片，且折叠后同步清理失效的 `canonical_bytes_ref`。
///
/// Pure image TTL folding: images aged >= `image_ttl_turns` user turns on non-pinned messages
/// are replaced with `[图片附件 #rev_short: 已在第 #seq 轮识别 -> summary]` and clear `canonical_bytes_ref`.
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
            let mut cloned = normalize_message(msg);
            if cloned.is_pinned {
                return cloned;
            }
            let age = latest_turn.saturating_sub(msg_turn_ordinals[idx]);
            if age < image_ttl_turns {
                return cloned;
            }
            let mut folded_any = false;
            cloned.blocks = cloned
                .blocks
                .into_iter()
                .map(|b| match b {
                    Block::Image { blob, alt_text } => {
                        folded_any = true;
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
                    Block::ToolResult{call_id,content,is_error,artifact_ref,images} if !images.is_empty()=>{
                        folded_any=true;
                        Block::ToolResult{call_id,content:crate::tool_images::folded(content,images),is_error,artifact_ref,images:Vec::new()}
                    },
                    other => other,
                })
                .collect();
            if folded_any {
                cloned.canonical_bytes_ref = None;
            }
            cloned
        })
        .collect()
}

/// 抽骨脱水：使用 `pulldown-cmark` 识别 CommonMark 围栏代码块（杜绝缩进伪闭合），
/// 超过 15 行的代码块替换为 `[代码片段已归档 -> #seq]`（DESIGN 5.7），并统一归一化为 `\n`。
/// Dehydrate CommonMark fenced code blocks exceeding 15 body lines using `pulldown-cmark`.
pub fn dehydrate_long_code_blocks(raw_text: &str, seq: u64) -> String {
    let text = normalize_newlines(raw_text);
    if text.is_empty() {
        return String::new();
    }

    let mut fenced_ranges: Vec<(usize, usize)> = Vec::new();
    for (event, range) in Parser::new_ext(&text, Options::empty()).into_offset_iter() {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) = event {
            fenced_ranges.push((range.start, range.end));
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
    for (start, end) in fenced_ranges {
        if start < cursor {
            continue;
        }
        out.push_str(&text[cursor..start]);
        let block_slice = &text[start..end];
        if fenced_block_body_lines(block_slice) > CODE_BLOCK_DEHYDRATE_LINE_LIMIT {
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

fn fenced_block_body_lines(block_slice: &str) -> usize {
    let trimmed_nl = block_slice.strip_suffix('\n').unwrap_or(block_slice);
    let lines: Vec<&str> = trimmed_nl.split('\n').collect();
    if lines.len() <= 1 {
        return 0;
    }
    let opener_trimmed = lines[0].trim_start_matches(' ');
    let Some(&fence_ch) = opener_trimmed.as_bytes().first() else {
        return lines.len().saturating_sub(1);
    };
    let open_len = opener_trimmed
        .as_bytes()
        .iter()
        .take_while(|&&b| b == fence_ch)
        .count();

    let last_line = lines[lines.len() - 1];
    let leading_spaces = last_line.bytes().take_while(|&b| b == b' ').count();
    let last_trimmed = &last_line[leading_spaces..];
    let close_len = last_trimmed
        .as_bytes()
        .iter()
        .take_while(|&&b| b == fence_ch)
        .count();
    let is_valid_closer = leading_spaces <= 3
        && close_len >= open_len
        && last_trimmed[close_len..]
            .bytes()
            .all(|b| b == b' ' || b == b'\t');

    if is_valid_closer {
        lines.len().saturating_sub(2)
    } else {
        lines.len().saturating_sub(1)
    }
}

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
pub fn build_skeletal_tower(
    input: &SkeletalTowerInput,
    features: &HarnessFeatures,
) -> SkeletalTower {
    if !features.enable_skeletal_handoff {
        return SkeletalTower::disabled();
    }

    let normalized_messages: Vec<Message> = input.messages.iter().map(normalize_message).collect();

    // -------------------------------------------------------------------------
    // Tier 1: 核心账本 + 📌 Pin 永驻项（含 Pin 消息）+ 未闭合优先 <note> + 热文件
    // -------------------------------------------------------------------------
    let (tier1_text, tier1_tokens, pinned_overflow) = build_tier1(input, &normalized_messages);

    // 受 budget.total_tokens (默认 15k) 总闸门约束：若 Tier 1 Pin 溢出则压减后续层级预算
    // Enforce total_tokens gate across Tier 1 -> Tier 2 -> Tier 3.
    let remaining_after_t1 = input.budget.total_tokens.saturating_sub(tier1_tokens);
    let effective_t2_budget = input.budget.tier2_tokens.min(remaining_after_t1);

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
    let effective_t3_budget = input.budget.tier3_tokens.min(remaining_after_t2);

    // -------------------------------------------------------------------------
    // Tier 3: 近期完整抽骨纯文字对话流（连续后缀不跳孔 + 必留最后一轮用户输入 + Pin 永驻）
    // -------------------------------------------------------------------------
    let (tier3_text, tier3_tokens, chapter_compression_candidate_seqs) = build_tier3(
        &normalized_messages,
        input.image_ttl_turns,
        effective_t3_budget,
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

fn build_tier1(input: &SkeletalTowerInput, normalized_messages: &[Message]) -> (String, u64, bool) {
    let mut tracker = LineTokenTracker::default();
    tracker.push("[L3.1 核心账本与 Pin 永驻]".to_string());

    // 1. 📌 所有 Pin 永驻项无条件先行写入（绝不因预算淘汰）
    // 1. All pinned items (PinnedItem, pinned notes, pinned files, pinned messages) are never evicted.
    let mut sorted_pins = input.pinned_items.clone();
    sorted_pins.sort_by(|a, b| {
        a.source_seq
            .cmp(&b.source_seq)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.content.cmp(&b.content))
    });
    for pin in &sorted_pins {
        let seq_hint = pin
            .source_seq
            .map(|s| format!(" @#{}", s))
            .unwrap_or_default();
        let line = format!(
            "- 📌 [PIN:{}{}] {}: {}",
            normalize_newlines(&pin.kind),
            seq_hint,
            normalize_newlines(&pin.title),
            normalize_newlines(&pin.content)
        );
        tracker.push(line);
    }

    // Bridge appends have distinct IDs, and notes retain append order across checkpoints and replay.
    // Choose the head before filtering pins or revoked entries (a tombstone still closes its task).
    fn bridge_task(n: &LedgerNoteEntry) -> Option<&str> {
        n.task_key.as_deref().filter(|_| n.id.starts_with("bridge-ledger-"))
    }
    let mut heads = HashMap::new();
    for n in &input.notes {
        if let Some(task) = bridge_task(n) {
            heads.insert(task, n.id.as_str());
        }
    }
    let historical = |n: &LedgerNoteEntry| {
        bridge_task(n).and_then(|task| heads.get(task)).is_some_and(|&id| id != n.id)
    };

    let reserve_bridge_notes = input.notes.iter().any(historical)
        && input.notes.iter().any(|n| {
            bridge_task(n).is_some() && !n.is_pinned && n.kind != "progress"
                && n.status.as_deref() != Some("revoked")
        });
    let mut original_pins = Vec::new();
    let mut pinned_notes: Vec<&LedgerNoteEntry> =
        input.notes.iter().filter(|n| n.is_pinned).collect();
    pinned_notes.sort_by(|a, b| {
        b.evidence_seq
            .cmp(&a.evidence_seq)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.content.cmp(&b.content))
    });
    for n in pinned_notes {
        let old = historical(n);
        if old && reserve_bridge_notes {
            original_pins.push((tracker.lines.len(), format_note_line(n, false)));
        }
        tracker.push(format_note_line(n, old));
    }

    let mut pinned_files: Vec<&HotFileEntry> =
        input.hot_files.iter().filter(|f| f.is_pinned).collect();
    pinned_files.sort_by(|a, b| {
        a.path_display
            .cmp(&b.path_display)
            .then_with(|| a.rev_short.cmp(&b.rev_short))
            .then_with(|| a.last_touched_seq.cmp(&b.last_touched_seq))
    });
    for f in pinned_files {
        tracker.push(format!(
            "- 📌 [FILE] {} (rev: {}, seq: #{})",
            normalize_newlines(&f.path_display),
            f.rev_short,
            f.last_touched_seq
        ));
    }

    // 消息级 Pin 永驻索引：保护未重复写入 pinned_items 的 Message { is_pinned: true }
    let mut pinned_msgs: Vec<&Message> = normalized_messages
        .iter()
        .filter(|m| m.is_pinned)
        .collect();
    pinned_msgs.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.id.0.cmp(&b.id.0)));
    for m in pinned_msgs {
        if let Some(rendered) = render_pinned_message(m) {
            tracker.push(format!("- 📌 [MSG #{}] {}", m.seq, rendered));
        }
    }

    let pinned_overflow = tracker.current_tokens() > input.budget.tier1_tokens;

    let limit = input.budget.tier1_tokens;
    // Reconstruct the previous renderer's exact starting budget if a historical Pin changed size.
    let mut legacy = reserve_bridge_notes.then(|| {
        let mut prefix = LineTokenTracker::default();
        let mut originals = original_pins.into_iter().peekable();
        for (i, line) in tracker.lines.iter().enumerate() {
            if originals.peek().is_some_and(|(idx, _)| *idx == i) {
                prefix.push(originals.next().expect("matched pinned note").1);
            } else {
                prefix.push(line.clone());
            }
        }
        push_tier1_summary(&mut prefix, &input.core_ledger_summary, limit);
        prefix
    });
    push_tier1_summary(&mut tracker, &input.core_ledger_summary, limit);

    // Preserve the old relative order; admission is decided independently under contention.
    let mut notes: Vec<_> = input.notes.iter()
        .filter(|n| !n.is_pinned && n.status.as_deref() != Some("revoked"))
        .map(|n| (n, historical(n)))
        .filter(|(n, old)| legacy.is_some() || !*old || n.kind != "progress")
        .collect();
    notes.sort_by(|(a, _), (b, _)| {
        note_task_priority(a)
            .cmp(&note_task_priority(b))
            .then_with(|| b.evidence_seq.cmp(&a.evidence_seq))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.content.cmp(&b.content))
    });
    if let Some(legacy) = legacy.as_mut() {
        push_budgeted_bridge_notes(&mut tracker, legacy, notes, limit);
    } else {
        for (note, old) in notes {
            let line = format_note_line(note, old);
            if tracker.tokens_if_push(&line) <= limit {
                tracker.push(line);
            }
        }
    }

    // 4. 非 Pin 热文件工作集（按最近访问 seq 降序，全序兜底）
    let mut hot_files: Vec<&HotFileEntry> = input
        .hot_files
        .iter()
        .filter(|f| !f.is_pinned)
        .collect();
    hot_files.sort_by(|a, b| {
        b.last_touched_seq
            .cmp(&a.last_touched_seq)
            .then_with(|| a.path_display.cmp(&b.path_display))
            .then_with(|| a.rev_short.cmp(&b.rev_short))
    });
    for f in hot_files {
        let line = format!(
            "- [HOT] {} (rev: {}, seq: #{})",
            normalize_newlines(&f.path_display),
            f.rev_short,
            f.last_touched_seq
        );
        if tracker.tokens_if_push(&line) <= input.budget.tier1_tokens {
            tracker.push(line);
        }
    }

    let (text, tokens) = tracker.finish();
    (text, tokens, pinned_overflow)
}

fn push_tier1_summary(tracker: &mut LineTokenTracker, summary: &str, limit: u64) {
    let summary = normalize_newlines(summary.trim());
    if !summary.is_empty() {
        let full_line = format!("摘要: {}", summary);
        if tracker.tokens_if_push(&full_line) <= limit {
            tracker.push(full_line);
        } else {
            let remaining = limit
                .saturating_sub(tracker.current_tokens())
                .saturating_sub(1); // 换行分隔余量
            let prefix_cost = estimate_tokens("摘要: ");
            if remaining > prefix_cost {
                let truncated = truncate_to_token_budget(&summary, remaining - prefix_cost);
                if !truncated.is_empty() {
                    let line = format!("摘要: {}", truncated);
                    if tracker.tokens_if_push(&line) <= limit {
                        tracker.push(line);
                    }
                }
            }
        }
    }
}

/// Tier 1 keeps current unfinished bridge progress and the bodies of independent bridge notes
/// the old renderer admitted, if they fit together. A newly affordable historical decision
/// may use spare space but cannot evict either. Under pressure compact progress first; when
/// even that is too large, preserve old admissions before admitting additional current steps.
fn push_budgeted_bridge_notes(
    tracker: &mut LineTokenTracker,
    legacy: &mut LineTokenTracker,
    notes: Vec<(&LedgerNoteEntry, bool)>,
    limit: u64,
) {
    struct Candidate {
        full: String,
        compact: Option<String>,
        current: bool,
        protected: bool,
        legacy_kept: bool,
        chosen: bool,
    }
    // All notes follow the Tier 1 header. Each costs one ASCII separator in either order.
    let cost = |line: &str| {
        let (ascii, non_ascii) = count_token_chars(line);
        (ascii + 1, non_ascii)
    };
    let fits = |(ascii, non_ascii): (u64, u64)| ascii.div_ceil(4) + non_ascii <= limit;
    let add = |a: (u64, u64), b: (u64, u64)| (a.0 + b.0, a.1 + b.1);
    let prefix = (tracker.ascii_chars, tracker.non_ascii_chars);
    let mut candidates = Vec::new();
    for (note, old) in notes {
        let original = format_note_line(note, false);
        let legacy_kept = legacy.tokens_if_push(&original) <= limit;
        if legacy_kept {
            legacy.push(original.clone());
        }
        if old && note.kind == "progress" {
            continue;
        }
        let bridge = note.id.starts_with("bridge-ledger-") && note.task_key.is_some();
        let current = bridge && !old && note_task_priority(note) == 0;
        let protected = bridge && note.kind != "progress" && legacy_kept;
        let full = if old { format_note_line(note, true) } else { original };
        candidates.push((note, Candidate {
            full, compact: None, current, protected, legacy_kept, chosen: false,
        }));
    }

    let mut total = candidates.iter().filter(|(_, c)| c.current || c.protected)
        .fold(prefix, |total, (_, c)| add(total, cost(&c.full)));
    // Shorten only as many progress bodies as needed, starting with lower-ranked progress.
    // Keep the state, next step, evidence and anchors in the note; omit only free-form text.
    if !fits(total) {
        for (note, c) in candidates.iter_mut().rev() {
            if !c.current || note.kind != "progress" {
                continue;
            }
            if let Some(compact) = compact_bridge_progress(note) {
                let old = cost(&c.full);
                let new = cost(&compact);
                let smaller = (total.0 - old.0 + new.0, total.1 - old.1 + new.1);
                if smaller.0.div_ceil(4) + smaller.1 < total.0.div_ceil(4) + total.1 {
                    total = smaller;
                    c.compact = Some(compact);
                    if fits(total) {
                        break;
                    }
                }
            }
        }
    }
    let mut used = prefix;
    for priority in 0..3 {
        for (_, c) in &mut candidates {
            let required = c.current || c.protected;
            let rank = if required && c.legacy_kept {
                0
            } else if required {
                1
            } else {
                2
            };
            if rank != priority {
                continue;
            }
            let size = cost(c.compact.as_deref().unwrap_or(&c.full));
            let after = add(used, size);
            if fits(after) {
                used = after;
                c.chosen = true;
            }
        }
    }
    for (_, c) in candidates {
        if c.chosen {
            tracker.push(c.compact.unwrap_or(c.full));
        }
    }
}

fn compact_bridge_progress(note: &LedgerNoteEntry) -> Option<String> {
    let mut entry = serde_json::from_str::<serde_json::Value>(&note.content).ok()?;
    let entry = entry.as_object_mut()?;
    if entry.get("next_step")?.as_str()?.trim().is_empty() || !entry.contains_key("text") {
        return None;
    }
    entry.insert("text".into(), serde_json::Value::String(
        "[Progress details omitted; see task ledger.]".into(),
    ));
    Some(format_note_line_with_content(note, false, &serde_json::to_string(entry).ok()?))
}

fn note_task_priority(n: &LedgerNoteEntry) -> u8 {
    match n.status.as_deref() {
        Some("todo" | "active" | "blocked") => 0,
        _ => 1,
    }
}

fn render_pinned_message(msg: &Message) -> Option<String> {
    let mut parts = Vec::new();
    for block in &msg.blocks {
        match block {
            Block::Text { text } => {
                let t = text.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
            Block::Image { blob, alt_text } => {
                let alt = alt_text.as_deref().unwrap_or("原始图像");
                parts.push(format!("[PIN图像 #{}: {}]", blob.rev_short, alt));
            }
            Block::ToolUse { name, rationale, .. } => {
                let rat = rationale
                    .as_deref()
                    .map(|r| format!(" ({})", r.trim()))
                    .unwrap_or_default();
                parts.push(format!("[工具 {}#{}{}]", name, msg.seq, rat));
            }
            Block::SystemSquash { summary, .. } => {
                if !summary.trim().is_empty() {
                    parts.push(summary.trim().to_string());
                }
            }
            Block::Reasoning { .. }
            | Block::ToolResult { .. }
            | Block::PrefetchedContext { .. }
            | Block::HarnessNote { .. } => {}
        }
    }
    for n in &msg.extracted_notes {
        parts.push(format_extracted_note(n));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" | "))
    }
}

/// Model-facing label only; persisted note kinds and their parsers stay unchanged.
pub fn note_display_kind(kind: &str) -> &str {
    match kind {
        "reasoning" => "rationale",
        _ => kind,
    }
}

fn format_note_line(n: &LedgerNoteEntry, historical: bool) -> String {
    // Keep the pinned/decision content, evidence and anchors, not its obsolete execution fields.
    // Work on a rendering copy only: ledger reads and checkpoint bytes retain the original entry.
    let mut content = normalize_newlines(&n.content);
    if historical {
        if let Ok(serde_json::Value::Object(mut entry)) = serde_json::from_str(&n.content) {
            entry.remove("status");
            entry.remove("next_step");
            content = serde_json::Value::Object(entry).to_string();
        }
    }
    format_note_line_with_content(n, historical, &content)
}

fn format_note_line_with_content(n: &LedgerNoteEntry, historical: bool, content: &str) -> String {
    let pin_prefix = if n.is_pinned { "📌 " } else { "" };
    let task = n
        .task_key
        .as_deref()
        .map(|t| format!(" task={}", normalize_newlines(t)))
        .unwrap_or_default();
    let status = (if historical { Some("historical") } else { n.status.as_deref() })
        .map(|s| format!(" status={}", normalize_newlines(s)))
        .unwrap_or_default();
    let ev = n
        .evidence_seq
        .map(|e| format!(" evidence=#{}", e))
        .unwrap_or_default();
    format!(
        "- {}[note:{}{}{}{}] {}",
        pin_prefix,
        normalize_newlines(note_display_kind(&n.kind)),
        task,
        status,
        ev,
        content
    )
}

fn format_extracted_note(n: &NoteTag) -> String {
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
    format!("[note:{}{}{}{}] {}", note_display_kind(&n.kind), task, status, ev, n.content)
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
            let norm_quotes: Vec<String> =
                card.user_quotes.iter().map(|q| normalize_newlines(q)).collect();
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
        let next_tokens =
            (ascii_acc + 1 + la).div_ceil(4) + (non_ascii_acc + lna);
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

struct RenderedTier3Msg {
    seq: u64,
    is_user: bool,
    is_pinned: bool,
    line: String,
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
    let mut rendered_msgs: Vec<RenderedTier3Msg> = Vec::new();

    for msg in &folded {
        if let Some(line) = skeletonize_message(msg, features) {
            rendered_msgs.push(RenderedTier3Msg {
                seq: msg.seq,
                is_user: msg.role == Role::User,
                is_pinned: msg.is_pinned,
                line,
            });
        }
    }

    if rendered_msgs.is_empty() {
        return (String::new(), 0, Vec::new());
    }

    let header = "[L3.3 近期抽骨对话流]".to_string();
    let (h_ascii, h_non_ascii) = count_token_chars(&header);
    if h_ascii.div_ceil(4) + h_non_ascii > budget_tokens {
        let candidates = rendered_msgs
            .iter()
            .filter(|m| !m.is_pinned)
            .map(|m| m.seq)
            .collect();
        return (String::new(), 0, candidates);
    }

    let last_user_idx = rendered_msgs.iter().rposition(|m| m.is_user);
    let mut kept_flags = vec![false; rendered_msgs.len()];

    // 1. 先无条件锁定全部消息级 is_pinned 永驻项 / Unconditionally retain all message-level Pins first.
    for (idx, item) in rendered_msgs.iter().enumerate() {
        if item.is_pinned {
            kept_flags[idx] = true;
        }
    }

    // 2. 倒序填充连续非 Pin 后缀；遇到第一条放不下的非 Pin 消息立即 break（绝不跳孔）。
    // 2. Reverse scan for contiguous non-pinned suffix; break immediately on first overflow.
    let mut tracker = build_tracker_from_flags(&header, &rendered_msgs, &kept_flags);
    let mut break_at: Option<usize> = None;
    for idx in (0..rendered_msgs.len()).rev() {
        if kept_flags[idx] {
            continue;
        }
        if tracker.tokens_if_push(&rendered_msgs[idx].line) <= budget_tokens {
            tracker.push(rendered_msgs[idx].line.clone());
            kept_flags[idx] = true;
        } else {
            break_at = Some(idx);
            break;
        }
    }

    // 3. 若最后一轮用户输入未入选（包括自身超预算或被后续消息占满预算），保障：
    //    - 连续后缀不二次跳孔（清空 lu_idx 之后的非 Pin 消息腾出预算，若需要）；
    //    - 保留 "[#seq USER] " 头部，仅截断正文至剩余预算内；
    //    - 非 Pin 场景下严格不突破 budget_tokens 总上限。
    // 3. Guarantee last_user_idx without hole-skipping, body-swallowing, or budget overflow.
    if let Some(lu_idx) = last_user_idx {
        if !kept_flags[lu_idx] {
            // 若在 lu_idx 之后就发生了 break，先清空 (lu_idx + 1).. 非 Pin 消息消除二次跳孔。
            if break_at.map(|s| s > lu_idx).unwrap_or(false) {
                for i in (lu_idx + 1)..rendered_msgs.len() {
                    if !rendered_msgs[i].is_pinned {
                        kept_flags[i] = false;
                    }
                }
            }

            let (prefix, body) = split_tier3_user_prefix(&rendered_msgs[lu_idx].line);
            let prefix_tokens = estimate_tokens(prefix);
            let min_useful_body = estimate_tokens(body).min(4);

            // 若当前剩余预算不足以容纳前缀 + 最小有效正文，则驱逐 (lu_idx + 1).. 全部非 Pin 消息腾出预算。
            let mut base_tracker = build_tracker_from_flags(&header, &rendered_msgs, &kept_flags);
            let min_required_line = format!("{}{}", prefix, truncate_to_token_budget(body, min_useful_body));
            if base_tracker.tokens_if_push(&min_required_line) > budget_tokens {
                for i in (lu_idx + 1)..rendered_msgs.len() {
                    if !rendered_msgs[i].is_pinned {
                        kept_flags[i] = false;
                    }
                }
                base_tracker = build_tracker_from_flags(&header, &rendered_msgs, &kept_flags);
            }

            // 计算严格不超 budget_tokens 的最大正文可用预算，保留头部仅截断正文。
            let avail_line_tokens = budget_tokens
                .saturating_sub(base_tracker.current_tokens())
                .saturating_sub(1);
            let mut max_body_tokens = avail_line_tokens.saturating_sub(prefix_tokens);
            let mut candidate = if max_body_tokens == 0 && prefix_tokens > 0 {
                // 极窄预算下优先保证前缀 + 非空最小正文，仅当 Pin 已本身超预算时做保底
                if base_tracker.current_tokens() <= budget_tokens {
                    let room = budget_tokens.saturating_sub(base_tracker.current_tokens());
                    let b_tok = room.saturating_sub(prefix_tokens);
                    format!("{}{}", prefix, truncate_to_token_budget(body, b_tok))
                } else {
                    format!("{}{}", prefix, truncate_to_token_budget(body, 4))
                }
            } else {
                format!("{}{}", prefix, truncate_to_token_budget(body, max_body_tokens))
            };

            // 消除 div_ceil 拼接边界可能多出的 1 token，确保严格 <= budget_tokens（Pin 本身未超限前提下）
            if base_tracker.current_tokens() <= budget_tokens {
                while base_tracker.tokens_if_push(&candidate) > budget_tokens {
                    if max_body_tokens > 0 {
                        max_body_tokens -= 1;
                        candidate = format!("{}{}", prefix, truncate_to_token_budget(body, max_body_tokens));
                    } else {
                        break;
                    }
                }
            }

            if base_tracker.tokens_if_push(&candidate) <= budget_tokens
                || base_tracker.current_tokens() > budget_tokens
            {
                rendered_msgs[lu_idx].line = candidate;
                kept_flags[lu_idx] = true;
            }
        }
    }

    // 3. 按元素下标追踪淘汰候选集（修复同 seq 消息去重漏记缺陷）
    let candidate_seqs: Vec<u64> = rendered_msgs
        .iter()
        .enumerate()
        .filter(|(idx, _)| !kept_flags[*idx])
        .map(|(_, m)| m.seq)
        .collect();

    let kept_lines: Vec<String> = rendered_msgs
        .into_iter()
        .enumerate()
        .filter_map(|(idx, m)| if kept_flags[idx] { Some(m.line) } else { None })
        .collect();

    if kept_lines.is_empty() {
        return (String::new(), 0, candidate_seqs);
    }

    let mut lines = vec![header];
    lines.extend(kept_lines);
    let text = lines.join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens, candidate_seqs)
}

fn build_tracker_from_flags(
    header: &str,
    rendered_msgs: &[RenderedTier3Msg],
    kept_flags: &[bool],
) -> LineTokenTracker {
    let mut tracker = LineTokenTracker::default();
    tracker.push(header.to_string());
    for (idx, item) in rendered_msgs.iter().enumerate() {
        if kept_flags[idx] {
            tracker.push(item.line.clone());
        }
    }
    tracker
}

fn split_tier3_user_prefix(line: &str) -> (&str, &str) {
    if let Some(pos) = line.find("] ") {
        (&line[..pos + 2], &line[pos + 2..])
    } else {
        ("", line)
    }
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
            Block::Reasoning { .. }
            | Block::ToolResult { .. }
            | Block::PrefetchedContext { .. }
            | Block::HarnessNote { .. } => {}
            Block::Text { text } => {
                let normalized = normalize_newlines(text);
                // Pin 消息永不脱水长代码块；非 Pin 助手消息按 15 行阈值脱水
                let processed = if msg.role == Role::Assistant && !msg.is_pinned {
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
                if msg.is_pinned {
                    parts.push(format!("[📌 保留图像 #{}: {}]", blob.rev_short, summary));
                } else {
                    parts.push(format!(
                        "[图片附件 #{}: 已在第 #{} 轮识别 -> {}]",
                        blob.rev_short, msg.seq, summary
                    ));
                }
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
            if !joined.contains(&format!("<note")) || !joined.contains(&norm_content) {
                let mut cloned_note = note.clone();
                cloned_note.content = norm_content;
                parts.push(format_extracted_note(&cloned_note));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        let pin_tag = if msg.is_pinned { " 📌PIN" } else { "" };
        Some(format!(
            "[#{} {}{}] {}",
            msg.seq,
            role_label,
            pin_tag,
            parts.join("\n")
        ))
    }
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

    let selected: Vec<&Message> = messages
        .iter()
        .filter(|m| seqs.binary_search(&m.seq).is_ok() && !m.is_pinned)
        .collect();
    if selected.is_empty() {
        return None;
    }

    let start_seq = selected.iter().map(|m| m.seq).min().unwrap_or(0);
    let end_seq = selected.iter().map(|m| m.seq).max().unwrap_or(start_seq);

    let mut user_quotes: Vec<String> = Vec::new();
    let mut summary_parts: Vec<String> = Vec::new();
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
                        if !snippet.is_empty() && summary_parts.len() < 4 {
                            summary_parts.push(format!("#{} {}", msg.seq, snippet));
                        }
                    }
                }
                Block::SystemSquash { summary, .. } => {
                    let norm = normalize_newlines(summary).trim().to_string();
                    if !norm.is_empty() && summary_parts.len() < 4 {
                        summary_parts.push(truncate_to_token_budget(&norm, 64));
                    }
                }
                Block::ToolUse { name, rationale, .. } => {
                    if summary_parts.len() < 4 {
                        let rat = rationale.as_deref().map(str::trim).unwrap_or("");
                        if rat.is_empty() {
                            summary_parts.push(format!("#{} {}", msg.seq, name));
                        } else {
                            summary_parts.push(format!("#{} {}: {}", msg.seq, name, truncate_to_token_budget(&normalize_newlines(rat), 32)));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let title = first_user_title
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("章节 #{}-#{}", start_seq, end_seq));
    let raw_summary = if summary_parts.is_empty() {
        format!("压缩历史轮次 #{}..#{}（{} 条消息）", start_seq, end_seq, selected.len())
    } else {
        summary_parts.join("; ")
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

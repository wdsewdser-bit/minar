//! 15k 3-tier skeletal memory tower (with permanent Pins), image TTL folding, and ratio-based handoff (SPEC 4.1 & DESIGN 5.7).

use harness_types::backend::{RequestCapabilities, SquashStrategy, TokenUsage};
use harness_types::events::{Block, Message, NoteTag, Role};
use harness_types::features::{ContextLimits, HarnessFeatures};
use harness_types::MessageId;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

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
    evaluate_handoff_at_limit(limits, capabilities, features, effective_limit, current_usage_tokens, idle_secs)
}

/// A resolved session window already has a user-visible denominator. Output and
/// handoff reserves constrain prompt packing, not the reported occupancy ratio.
pub fn evaluate_handoff_at_limit(
    limits: &ContextLimits,
    capabilities: &RequestCapabilities,
    features: &HarnessFeatures,
    effective_limit: u64,
    current_usage_tokens: u64,
    idle_secs: u64,
) -> HandoffDecision {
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

/// User-pinned item. Durable even when an old projection is evicted from Tier 1.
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
    /// 固定项超过软预算或硬预算下只保留较新的投影；持久记录不变。
    /// True if message pin previews had to be shortened or the permanent pins exceed the Tier 1 soft budget.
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
        // HarnessNote-only / PrefetchedContext-only synthetic user messages do not represent a new user turn.
        let counts_as_user_turn = msg.role == Role::User
            && msg.blocks.iter().any(|b| {
                !matches!(
                    b,
                    Block::HarnessNote { .. } | Block::PrefetchedContext { .. }
                )
            });
        if counts_as_user_turn {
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

/// 未钉住的热文件最多列几个 / Most unpinned hot files to list.
const HOT_FILES_SHOWN: usize = 20;
const TIER1_HEADER: &str = "[L3.1 核心账本与 Pin 永驻]";
/// The tower travels in the system/developer role, so rules the model noted for itself must not
/// outrank a later change the user made or assigned.
pub const STANDING_LABEL: &str = "Standing requirements you wrote earlier (your own words, verbatim; they apply to the whole task and to every step, so keep following them and their self-checks, except any that a later instruction or assigned work item explicitly replaced):";
const TIER3_HEADER: &str = "[L3.3 近期抽骨对话流]";

/// 构建 15k 三级抽骨记忆塔（纯函数，字节确定性输出）。
/// Build the 3-level skeletal memory tower (pure & byte-deterministic).
pub fn build_skeletal_tower(
    input: &SkeletalTowerInput,
    features: &HarnessFeatures,
) -> SkeletalTower {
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
        .filter_map(|message| {
            skeletonize_message(message).map(|line| RenderedTier3Msg { message, line })
        })
        .collect();
    let latest_user_idx = latest_user.and_then(|user| {
        recent.iter().rposition(|entry| entry.message.id == user.id)
    });
    let user_reserve = latest_user_idx.map_or(0, |idx| {
        let line = &recent[idx].line;
        estimate_tokens(TIER3_HEADER)
            .saturating_add(estimate_tokens(line))
            .saturating_add(1)
            .min(input.budget.tier3_tokens)
            .min(input.budget.total_tokens.saturating_sub(estimate_tokens(TIER1_HEADER) + 2))
    });
    let old_history_budget = input.budget.total_tokens.saturating_sub(user_reserve + 2);
    let (tier1_text, tier1_tokens, pinned_overflow) = build_tier1(
        input,
        &messages,
        live_pins,
        latest_user.map(|m| &m.id),
        old_history_budget,
    );
    let effective_t2_budget = input
        .budget
        .tier2_tokens
        .min(old_history_budget.saturating_sub(tier1_tokens));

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

    let (tier3_text, tier3_tokens, chapter_compression_candidate_seqs) = build_tier3(
        &recent,
        effective_t3_budget,
        latest_user_idx,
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

struct MessagePin<'a> {
    id: &'a str,
    prefix: String,
    body: String,
    source_seq: Option<u64>,
}

fn build_tier1(
    input: &SkeletalTowerInput,
    messages: &[Message],
    live_pins: &BTreeSet<MessageId>,
    latest_user: Option<&MessageId>,
    hard_limit: u64,
) -> (String, u64, bool) {
    let mut tracker = LineTokenTracker::default();
    tracker.push(TIER1_HEADER.to_owned());

    // Keep one projection per message ID, not per sequence or by matching text.
    // Prefer the rich projection while the structured message is still available;
    // older snapshots can still render just the durable Pin record.
    let mut pinned_msgs: Vec<_> = messages.iter().filter(|m| m.is_pinned).collect();
    pinned_msgs.sort_by(|a, b| a.seq.cmp(&b.seq).then_with(|| a.id.cmp(&b.id)));
    let by_id: HashMap<_, _> = pinned_msgs.iter().map(|m| (m.id.as_str(), *m)).collect();
    let mut seen_messages = HashSet::new();
    let live_ids: HashSet<_> = live_pins.iter().map(MessageId::as_str).collect();
    let mut message_pins = Vec::new();

    let mut fixed = Vec::new();
    let mut sorted_pins: Vec<_> = input.pinned_items.iter().collect();
    sorted_pins.sort_by(|a, b| {
        a.source_seq
            .cmp(&b.source_seq)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.content.cmp(&b.content))
    });
    for pin in sorted_pins {
        let source = (pin.kind == "message")
            .then(|| by_id.get(pin.id.as_str()).copied())
            .flatten();
        let source_seq = source.map(|m| m.seq).or(pin.source_seq);
        let seq_hint = source_seq.map(|s| format!(" @#{s}")).unwrap_or_default();
        let prefix = format!(
            "- 📌 [PIN:{}{}] {}: ",
            normalize_newlines(&pin.kind),
            seq_hint,
            normalize_newlines(&pin.title),
        );
        if pin.kind != "message" {
            fixed.push((source_seq.unwrap_or_default(), format!("{prefix}{}", normalize_newlines(&pin.content)), None));
        } else if seen_messages.insert(pin.id.as_str()) && !live_ids.contains(pin.id.as_str()) {
            let body = source
                .and_then(render_pinned_message)
                .unwrap_or_else(|| normalize_newlines(&pin.content));
            message_pins.push(MessagePin { id: &pin.id, prefix, body, source_seq });
        }
    }
    for msg in pinned_msgs {
        if seen_messages.insert(msg.id.as_str()) && !live_pins.contains(&msg.id) {
            message_pins.push(MessagePin {
                id: msg.id.as_str(),
                prefix: format!("- 📌 [MSG #{}] ", msg.seq),
                body: render_pinned_message(msg).unwrap_or_else(|| normalize_newlines(&msg.skeletal_summary)),
                source_seq: Some(msg.seq),
            });
        }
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
        let original = (old && reserve_bridge_notes).then(|| format_note_line(n, false));
        fixed.push((n.evidence_seq.unwrap_or_default(), format_note_line(n, old), original));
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
        fixed.push((f.last_touched_seq, format!(
            "- 📌 [FILE] {} (rev: {}, seq: #{})",
            normalize_newlines(&f.path_display),
            f.rev_short,
            f.last_touched_seq
        ), None));
    }

    // Only the rendered projection is evicted. Retain the durable records for
    // history/replay, and keep the old rendering order when everything fits.
    let mut room = (hard_limit.saturating_sub(tracker.current_tokens()) * 4).min(32 * 1024);
    let mut token_room = hard_limit.saturating_sub(tracker.current_tokens());
    let mut order = (0..fixed.len()).collect::<Vec<_>>();
    order.sort_by_key(|&i| (fixed[i].0, i));
    let mut evicted = false;
    for i in order.into_iter().rev() {
        let line = &mut fixed[i].1;
        let bytes = line.len() as u64 + 1;
        let tokens = estimate_tokens(line) + 1;
        if bytes > room || tokens > token_room {
            evicted = true;
            line.clear();
        } else {
            room -= bytes;
            token_room -= tokens;
        }
    }
    for (_, line, original) in fixed {
        if line.is_empty() { continue; }
        if let Some(old) = original { original_pins.push((tracker.lines.len(), old)); }
        tracker.push(line);
    }

    // Reserve all pin index lines before spending the remaining room on bodies.
    // A pinned latest input gets first claim; always leave a durable #seq for a shortened pin.
    message_pins.sort_by_key(|pin| latest_user.is_none_or(|id| id.as_str() != pin.id));
    let shortened_pins = push_message_pins(&mut tracker, message_pins, hard_limit);
    let pinned_overflow = evicted || shortened_pins || tracker.current_tokens() > input.budget.tier1_tokens;
    let limit = input.budget.tier1_tokens.min(hard_limit);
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
    // Label the notes only when one carries standing rules and both still fit.
    let labelled = notes.iter()
        .find(|(n, old)| !old && n.id.starts_with("bridge-ledger-") && has_standing_rules(&n.content))
        .is_some_and(|(n, old)| {
            tracker.tokens_if_push(&format!("{STANDING_LABEL}\n{}", format_note_line(n, *old))) <= limit
        });
    if labelled {
        tracker.push(STANDING_LABEL.to_owned());
        if let Some(legacy) = legacy.as_mut() { legacy.push(STANDING_LABEL.to_owned()); }
    }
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
    // Without a cap the list grew to fill whatever room the notes left.
    for f in hot_files.into_iter().take(HOT_FILES_SHOWN) {
        let line = format!(
            "- [HOT] {} (rev: {}, seq: #{})",
            normalize_newlines(&f.path_display),
            f.rev_short,
            f.last_touched_seq
        );
        if tracker.tokens_if_push(&line) <= limit {
            tracker.push(line);
        }
    }

    let (text, tokens) = tracker.finish();
    (text, tokens, pinned_overflow)
}

fn push_message_pins(
    tracker: &mut LineTokenTracker,
    pins: Vec<MessagePin<'_>>,
    limit: u64,
) -> bool {
    let pins: Vec<_> = pins.into_iter().map(|pin| {
        let hint = pin.source_seq.map_or_else(
            || "[原文见消息记录]".to_owned(),
            |seq| format!("[原文见 #{seq}]"),
        );
        let full = format!("{}{}", pin.prefix, pin.body);
        let reference = format!("{}{hint}", pin.prefix);
        let reserve = if pin.body.is_empty() {
            estimate_tokens(&reference)
        } else {
            estimate_tokens(&full).min(estimate_tokens(&reference))
        } + 1;
        (pin, hint, full, reference, reserve)
    }).collect();
    let mut pins = pins;
    let mut remaining = pins.iter().map(|(_, _, _, _, reserve)| *reserve).sum::<u64>();
    let mut shortened = false;
    if tracker.current_tokens() + remaining > limit {
        let mut tokens = limit.saturating_sub(tracker.current_tokens());
        let mut bytes = tokens * 4;
        pins.sort_by_key(|(pin, ..)| std::cmp::Reverse(pin.source_seq));
        pins.retain(|(_, _, full, reference, reserve)| {
            let size = full.len().min(reference.len()) as u64 + 1;
            if size > bytes || *reserve > tokens {
                remaining -= reserve;
                shortened = true;
                return false;
            }
            tokens -= reserve;
            bytes -= size;
            true
        });
    }
    for (pin, hint, full, reference, reserve) in pins {
        remaining -= reserve;
        let available = limit.saturating_sub(remaining);
        if !pin.body.is_empty()
            && (tracker.tokens_if_push(&full) <= available || estimate_tokens(&full) <= estimate_tokens(&reference))
        {
            tracker.push(full);
            continue;
        }
        shortened |= !pin.body.is_empty();
        let room = available.saturating_sub(tracker.tokens_if_push(&reference) + 1);
        let excerpt = truncate_to_token_budget(&pin.body, room);
        tracker.push(if excerpt.is_empty() {
            reference
        } else {
            format!("{}{excerpt} {hint}", pin.prefix)
        });
    }
    shortened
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
                parts.push(format!("[📌 保留图像 #{}: {}]", blob.rev_short, alt));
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

fn has_standing_rules(content: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(content).ok()
        .and_then(|entry| entry.get("standing")?.as_str().map(|text| !text.trim().is_empty()))
        .unwrap_or(false)
}

fn format_note_line(n: &LedgerNoteEntry, historical: bool) -> String {
    // Keep the pinned/decision content, evidence and anchors, not its obsolete execution fields.
    // Work on a rendering copy only: ledger reads and checkpoint bytes retain the original entry.
    let is_bridge = n.id.starts_with("bridge-ledger-");
    let mut content = normalize_newlines(&n.content);
    if historical || is_bridge {
        if let Ok(serde_json::Value::Object(mut entry)) = serde_json::from_str(&n.content) {
            if historical {
                // The task's latest entry carries its current state, rules and experience.
                for key in ["status", "next_step", "standing", "work_style"] { entry.remove(key); }
            }
            if is_bridge {
                entry.retain(|k, v| match v {
                    serde_json::Value::Array(arr) => !arr.is_empty(),
                    serde_json::Value::String(s) if matches!(k.as_str(), "standing" | "work_style") => !s.trim().is_empty(),
                    serde_json::Value::Null => false,
                    _ => true,
                });
            }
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

    let header = "[L3.2 更早的用户原话]".to_string();
    let (h_ascii, h_non_ascii) = count_token_chars(&header);
    let mut ascii_acc = h_ascii;
    let mut non_ascii_acc = h_non_ascii;
    let mut selected_rev = Vec::new();

    // 旧轮次只留用户原话，一条一行：截断过的步骤摘要换窗后几乎用不上。
    // Old rounds keep only the user's words, one per line; clipped step summaries were almost never used again.
    // 从新到旧，遇到第一条放不下的就停，保证没有时间空洞。
    // Newest first, stopping at the first that does not fit, so there is no gap in time.
    let mut seqs = HashSet::new();
    let mut openings = HashSet::new();
    'cards: for card in sorted.iter().rev() {
        for quote in card.user_quotes.iter().rev() {
            let quote = quote.split_whitespace().collect::<Vec<_>>().join(" ");
            // Cards written before quotes carried their number only have a range.
            let numbered = quote.strip_prefix('#').and_then(|rest| rest.split_once(' '))
                .and_then(|(n, text)| Some((n.parse::<u64>().ok()?, text)));
            let text = numbered.map_or(quote.as_str(), |(_, text)| text);
            if text.is_empty() { continue; }
            // Repeated compaction can list one message in several cards.
            let opening: String = text.chars().take(24).collect();
            let repeated = match numbered {
                Some((seq, _)) => !seqs.insert(seq),
                None => openings.contains(&opening),
            };
            openings.insert(opening);
            if repeated { continue; }
            let line = match numbered {
                Some((seq, _)) => format!("- #{seq} {text}"),
                None => format!("- [#{}-#{}] {text}", card.start_seq, card.end_seq),
            };
            let (la, lna) = count_token_chars(&line);
            if (ascii_acc + 1 + la).div_ceil(4) + (non_ascii_acc + lna) > budget_tokens { break 'cards; }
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

struct RenderedTier3Msg<'a> {
    message: &'a Message,
    line: String,
}

fn build_tier3(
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
    let candidates = rendered[..start].iter().enumerate()
        .filter(|(idx, _)| Some(*idx) != anchor_idx)
        .map(|(_, m)| m.message.seq)
        .collect();
    if anchor.is_none() && start == rendered.len() {
        return (String::new(), 0, candidates);
    }
    let text = std::iter::once(TIER3_HEADER)
        .chain(anchor.as_deref())
        .chain(rendered[start..].iter().map(|m| m.line.as_str()))
        .collect::<Vec<_>>().join("\n");
    let tokens = estimate_tokens(&text);
    (text, tokens, candidates)
}

fn is_job_notice(msg: &Message) -> bool {
    msg.role == Role::User
        && !msg.is_real_user_input()
        && msg.native_items.iter().any(|item| {
            item.backend == "harness" && item.kind == "job_notification"
        })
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

/// 后台通知在塔里只占一行：哪个任务、怎样结束、结果的第一行。全文按编号在历史里。
/// A background notice takes one line: which job, how it ended, the first line of its result.
/// The full text stays in history under the same number.
fn job_notice_line(msg: &Message) -> Option<String> {
    let first_line = |text: &str, max: usize| {
        let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
        let mut out: String = line.chars().take(max).collect();
        if line.chars().nth(max).is_some() { out.push('…'); }
        out
    };
    let payload = msg.native_items.iter()
        .find(|item| item.backend == "harness" && item.kind == "job_notification").map(|item| &item.payload)?;
    let jobs = payload["jobs"].as_array().map_or_else(|| std::slice::from_ref(payload), Vec::as_slice);
    let lines: Vec<String> = jobs.iter().filter_map(|job| {
        let text = |key: &str| job[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        let summary = text("summary");
        // A script's summary is its raw JSON result; its command says more in one line.
        let body = match (summary, text("command")) {
            (Some(s), Some(command)) if s.starts_with('{') => format!("{} {}: {}",
                text("job_kind").unwrap_or("job"), text("status").unwrap_or("finished"), first_line(command, 160)),
            (Some(s), _) => first_line(s, 200),
            _ => return None,
        };
        Some(match text("error").filter(|e| !body.contains(e)) {
            Some(error) => format!("{body} ({})", first_line(error, 120)),
            None => body,
        })
    }).collect();
    if !lines.is_empty() { return Some(lines.join(" · ")); }
    msg.blocks.iter().find_map(|block| match block {
        Block::Text { text } => Some(first_line(&normalize_newlines(text), 200)).filter(|l| !l.is_empty()),
        _ => None,
    })
}

fn skeletonize_message(msg: &Message) -> Option<String> {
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
                // 单行工具路标，只在说明了做什么时才留；否则只有工具名和编号，占位而没有内容。
                // Single-line tool signpost, only when it says what was done: a bare tool name and number tells nothing.
                if let Some(rat) = rationale.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(format!(
                        "[已执行 #{}: {} ({}) -> 查详情调 h.history({{seq:{}}})]",
                        msg.seq, name, normalize_newlines(rat), msg.seq
                    ));
                }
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
        Some(format!("[#{} {}] {}", msg.seq, role_label, parts.join("\n")))
    }
}

/// 一条用户原话和一张卡全部原话的上限 / Limits for one user quote and for all quotes of one card.
const CARD_QUOTE_TOKENS: u64 = 120;
const CARD_QUOTES_TOKENS: u64 = 330;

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

    let mut user_quotes: std::collections::VecDeque<(String, u64)> = Default::default();
    let mut summary_parts: Vec<String> = Vec::new();
    // Keep the opening pair and a rolling closing pair, including late conclusions.
    let mut remember = |part: String| {
        if summary_parts.len() == 4 { summary_parts.remove(2); }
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
                        remember(format!("#{} {}: {}", msg.seq, name, truncate_to_token_budget(&normalize_newlines(rat), 32)));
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

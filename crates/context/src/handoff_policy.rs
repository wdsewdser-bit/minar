//! Decides when a session moves to a new context window, and how.

use harness_types::backend::{RequestCapabilities, SquashStrategy, TokenUsage};
use harness_types::features::{ContextLimits, HarnessFeatures, HANDOFF_RESERVE_TOKENS};
use serde::{Deserialize, Serialize};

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
    let known_cache_write_tokens = if usage.cache_write_known { Some(usage.cache_write_tokens) } else { None };
    HandoffInputUsage {
        total_input_tokens: usage.total_input_tokens(),
        cache_write_known: usage.cache_write_known,
        known_cache_write_tokens,
    }
}

/// The tokens a window may hold: the configured limit, or what the output and the handoff reserve leave of the model's
/// window. A small window would be left with nothing and hand off without end, so three quarters of the space after
/// the output reserve are the lower bound.
pub fn effective_context_limit(limits: &ContextLimits, model_window: u64, max_output_reserve: u64) -> u64 {
    let available = model_window.saturating_sub(max_output_reserve);
    if available == 0 {
        return 0;
    }
    let after_handoff_reserve = available.saturating_sub(HANDOFF_RESERVE_TOKENS);
    let lower_bound = (available.saturating_mul(3) / 4).max(1);
    after_handoff_reserve.max(lower_bound).min(limits.limit_tokens)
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
        if current_usage_tokens > 0 {
            1.0
        } else {
            0.0
        }
    } else {
        current_usage_tokens as f64 / effective_limit as f64
    };

    if !features.enable_skeletal_handoff {
        return HandoffDecision { effective_limit, current_usage_tokens, usage_ratio, action: HandoffAction::Disabled };
    }

    let action = if effective_limit == 0 {
        HandoffAction::None
    } else if meets_ratio_threshold(current_usage_tokens, effective_limit, limits.thresholds.force) {
        HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold }
    } else if capabilities.cache_ttl_secs > 0
        && idle_secs > capabilities.cache_ttl_secs
        && meets_ratio_threshold(current_usage_tokens, effective_limit, limits.cache_expiry_handoff_ratio)
    {
        HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired }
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

    HandoffDecision { effective_limit, current_usage_tokens, usage_ratio, action }
}

//! What the table knows about one model, and how its provider wants the thinking level written.

use std::collections::BTreeMap;

use harness_types::{ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel};
use serde::{Deserialize, Serialize};

use super::levels::{advertised_upper_effort, closest_level, dedupe_sorted_levels};
use crate::prefetch_cost::TokenPrices;

/// 模型能力条目来源（优先级：Override > Dynamic > Builtin）/ Provenance layer for capability entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCapabilitySource {
    Builtin,
    Dynamic,
    Override,
}

/// Anthropic 模型关闭思考（`ThinkingLevel::Off`）时的协议行为 / Anthropic behavior when thinking is Off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicOffBehavior {
    Unsupported,
    Disabled,
    BetweenTools,
}

/// Anthropic Adaptive 模型允许的最高 effort 档位 / Maximum supported wire effort for Anthropic Adaptive models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicMaxEffort {
    High,
    XHigh,
    MaxOnly,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnthropicThinkingMode {
    Adaptive { off_behavior: AnthropicOffBehavior, max_effort: AnthropicMaxEffort },
    Budgeted { allow_disabled: bool },
    None,
}

/// OpenAI 推理能力档位支持 / OpenAI reasoning effort capability profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpenAiReasoningMode {
    Efforts {
        allow_none: bool,
        allow_xhigh: bool,
        #[serde(default)]
        allow_max: bool,
    },
    None,
}

/// DeepSeek 思考能力支持 / DeepSeek thinking capability profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepSeekThinkingMode {
    Toggleable,
    AlwaysOn,
}

/// 供应商侧思维档位协议描述 / Provider-specific thinking/reasoning mode descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "family", rename_all = "snake_case")]
pub enum ProviderThinkingMode {
    Anthropic(AnthropicThinkingMode),
    OpenAi(OpenAiReasoningMode),
    DeepSeek(DeepSeekThinkingMode),
    /// AGY 等通过展开模型名切换思考档位的协议 / Variant-expanded model IDs (no independent wire effort).
    Agy,
    /// 自定义/动态模型（按 `supported_thinking_levels` 描述）/ Generic dynamic/custom profile.
    Fixed,
}

/// 动态拉取的模型能力补丁 / Dynamic capability metadata discovered from provider endpoints.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DynamicModelCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<TokenPrices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_cache_ttl_secs: Option<u64>,
}

/// 本地配置或 meta 表的模型能力覆盖补丁 / Local override patch persisted in config or meta table.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilityOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<TokenPrices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_cache_ttl_secs: Option<u64>,
}

/// 单个模型在统一能力表中的登记项 / Unified model entry in the capability table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCapabilityEntry {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub alias: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub supported_thinking_levels: Vec<ThinkingLevel>,
    pub default_thinking: ThinkingLevel,
    pub default_quota_bucket_id: QuotaBucketId,
    pub capabilities: RequestCapabilities,
    pub thinking_mode: ProviderThinkingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prices: Option<TokenPrices>,
    pub source: ModelCapabilitySource,
    /// 档位变体映射：`ThinkingLevel -> 实际线上传输模型名`（如 `High -> "gemini-4-argon-high"`）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_variants: BTreeMap<ThinkingLevel, String>,
    /// 展开模型名对应的独立上下文窗口（用于区分同一底模不同档位变体的历史窗口差异）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variant_context_windows: BTreeMap<String, u64>,
    /// 规范化别名（如 `"haiku"` -> `"claude-haiku-5-5"`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_aliases: Vec<String>,
}

impl ModelCapabilityEntry {
    /// 默认缓存有效期（秒）/ Default cache TTL in seconds.
    pub fn default_cache_ttl_secs(&self) -> u64 {
        self.capabilities.cache_ttl_secs
    }

    /// 是否支持视觉输入 / Whether vision input is supported.
    pub fn supports_vision(&self) -> bool {
        self.capabilities.supports_vision
    }

    pub(crate) fn openai_reasoning_mode(&self, mode: OpenAiReasoningMode) -> OpenAiReasoningMode {
        match mode {
            OpenAiReasoningMode::Efforts { .. } if self.supported_thinking_levels == [ThinkingLevel::Off] => {
                OpenAiReasoningMode::None
            }
            OpenAiReasoningMode::Efforts { .. } => OpenAiReasoningMode::Efforts {
                allow_none: self.supported_thinking_levels.contains(&ThinkingLevel::Off),
                allow_xhigh: self.supported_thinking_levels.contains(&ThinkingLevel::XHigh),
                allow_max: self.supported_thinking_levels.contains(&ThinkingLevel::Max),
            },
            other => other,
        }
    }

    /// See `CapabilityTable::claude_level`.
    pub(crate) fn claude_level(&self, requested: ThinkingLevel) -> ThinkingLevel {
        let levels = &self.supported_thinking_levels;
        let can_stop_thinking = match self.thinking_mode {
            ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive { off_behavior, .. }) => {
                off_behavior != AnthropicOffBehavior::Unsupported
            }
            _ => levels.contains(&ThinkingLevel::Off),
        };
        match requested {
            ThinkingLevel::Off if can_stop_thinking => ThinkingLevel::Off,
            ThinkingLevel::Off => closest_level(levels, ThinkingLevel::Low).unwrap_or(ThinkingLevel::Low),
            requested => closest_level(levels, requested).unwrap_or(requested),
        }
    }

    pub(crate) fn openai_reasoning_level(&self, mode: OpenAiReasoningMode, level: ThinkingLevel) -> ThinkingLevel {
        if level == ThinkingLevel::Max && matches!(mode, OpenAiReasoningMode::Efforts { .. }) {
            return advertised_upper_effort(&self.supported_thinking_levels, level).unwrap_or(level);
        }
        level
    }

    pub(super) fn routable_levels(&self, levels: impl IntoIterator<Item = ThinkingLevel>) -> Vec<ThinkingLevel> {
        dedupe_sorted_levels(
            levels
                .into_iter()
                .filter(|level| self.effort_variants.is_empty() || self.effort_variants.contains_key(level)),
        )
    }
}

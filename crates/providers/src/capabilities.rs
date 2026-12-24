//! 统一模型与通道能力表（SPEC 3.2, W07）。
//! Unified model and per-channel capability table (SPEC 3.2, W07).
//!
//! 单一事实来源 / Single source of truth:
//! - 内置默认（`Builtin`）+ 供应商动态拉取（`Dynamic`）+ 本地覆盖（`Override`，优先级最高）。
//! - 按模型登记：id、显示名、供应商、上下文窗口、支持的思考档位、视觉、输入/输出/缓存价格、默认缓存 TTL。
//! - 档位变体折叠（`-off/-low/-medium/-high/-xhigh/-max` 折叠为基础模型 + 思考档位，请求时再展开）。

mod builtin;
mod claude_models;
mod context_window;
mod entry;
mod levels;
mod provider_models;

use std::collections::BTreeMap;

use harness_types::ThinkingLevel;
use serde::{Deserialize, Serialize};

use crate::prefetch_cost::TokenPrices;
use claude_models::CLAUDE_MODELS;
use levels::closest_level;

pub use builtin::DEEPSEEK_FREE_POOL_MODELS;
pub(crate) use builtin::{is_gpt_model, supports_openai_responses_developer_prefix};
pub use claude_models::{set_model_data_dir, CLAUDE_FALLBACK, CLAUDE_KNOWN_AVAILABLE};
pub use entry::{
    AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode, DeepSeekThinkingMode, DynamicModelCapabilities,
    ModelCapabilityEntry, ModelCapabilityOverride, ModelCapabilityPatch, ModelCapabilitySource, OpenAiReasoningMode,
    ProviderThinkingMode,
};
pub(crate) use levels::claude_thinking_budget;
pub use levels::{
    advertised_upper_effort, derive_display_name, fold_model_id, levels_from_thinking_mode,
    resolve_openai_reasoning_effort, should_fold_variants, split_effort_variant, thinking_level_suffix,
};

/// 默认原生 API 缓存有效期（秒）/ Default native API cache TTL in seconds (Anthropic 5m = 300s).
pub const DEFAULT_NATIVE_CACHE_TTL_SECS: u64 = 300;

/// 统一供应商与模型能力表 / Unified registry of provider/model capabilities, pricing, variants, and TTLs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityTable {
    entries: Vec<ModelCapabilityEntry>,
    #[serde(default, skip_serializing)]
    output_defaults: OutputDefaults,
}

/// 未知模型输出上限兜底值（全局默认，可在设置里修改）/ Fallback output cap for models with no known capability data.
pub const DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS: u64 = 131_072;

/// 记录兜底值，以及哪些模型的输出上限来自该兜底 / Fallback cap plus the models whose cap came from it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
struct OutputDefaults {
    limit: Option<u64>,
    defaulted: std::collections::BTreeSet<(String, String)>,
}

static DEFAULT_CAPABILITY_TABLE: std::sync::OnceLock<CapabilityTable> = std::sync::OnceLock::new();

impl Default for CapabilityTable {
    fn default() -> Self {
        Self::shared().clone()
    }
}

impl CapabilityTable {
    /// 返回进程级共享的默认能力表（通过 `OnceLock` 缓存，避免高频热路径重复构造）。
    /// Return a process-wide cached default capability table via `OnceLock`.
    pub fn shared() -> &'static Self {
        DEFAULT_CAPABILITY_TABLE.get_or_init(|| Self::with_claude_models(&CLAUDE_MODELS))
    }

    /// 按 `provider_id` 与 `model_id`（含折叠基础名或别名）查询能力项。
    pub fn get(&self, provider_id: &str, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == model_id).or_else(|| {
            self.entries.iter().find(|e| {
                e.provider_id.as_str() == provider_id
                    && (e.effort_variants.values().any(|wire| wire == model_id)
                        || e.model_aliases.iter().any(|a| a == model_id))
            })
        })
    }

    /// 按 `provider_id`、`provider_kind` 与 `model_id`（含折叠与协议族回退）解析能力项。
    pub fn resolve(&self, provider_id: &str, provider_kind: &str, model_id: &str) -> Option<&ModelCapabilityEntry> {
        if let Some(found) = self.get(provider_id, model_id) {
            return Some(found);
        }
        let family_providers: &[&str] = match provider_kind {
            "claude" | "claude-bridge" => &["claude-bridge", "anthropic"],
            "anthropic" => &["anthropic", "claude-bridge"],
            "responses" | "chatgpt" | "openai" => &["openai"],
            "deepseek" => &["deepseek"],
            "agy" => &["agy"],
            "chat_completions" => &["openai", "deepseek"],
            _ => &[],
        };
        for fam in family_providers {
            if let Some(found) = self.get(fam, model_id) {
                return Some(found);
            }
        }
        self.get_by_model_id(model_id)
    }

    /// Whether a model takes pictures. One that is not in the table is asked.
    pub(crate) fn supports_vision(&self, provider_id: &str, provider_kind: &str, model_id: &str) -> bool {
        self.resolve(provider_id, provider_kind, model_id).is_none_or(|model| model.supports_vision())
    }

    /// The level a Claude model runs at when `requested` is asked for: the closest one it has.
    pub(crate) fn claude_level(
        &self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        requested: ThinkingLevel,
    ) -> ThinkingLevel {
        let Some(model) = self.resolve(provider_id, provider_kind, model_id) else {
            let max_effort = if model_id.to_ascii_lowercase().contains("haiku") {
                AnthropicMaxEffort::High
            } else {
                AnthropicMaxEffort::Max
            };
            let mode = AnthropicThinkingMode::Adaptive { off_behavior: AnthropicOffBehavior::Disabled, max_effort };
            let levels = levels_from_thinking_mode(ProviderThinkingMode::Anthropic(mode));
            return closest_level(&levels, requested).unwrap_or(requested);
        };
        model.claude_level(requested)
    }

    /// 仅按 `model_id`（含折叠基础名或别名）查询能力项。
    pub fn get_by_model_id(&self, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.model_id == model_id).or_else(|| {
            self.entries.iter().find(|e| {
                e.effort_variants.values().any(|wire| wire == model_id)
                    || e.model_aliases.iter().any(|alias| alias == model_id)
            })
        })
    }

    /// 设置“未知模型默认输出上限”（0 视为恢复内置默认）/ Set the fallback output cap for unknown models.
    pub fn set_default_max_output_tokens(&mut self, tokens: u64) {
        self.output_defaults.limit = (tokens > 0).then_some(tokens);
    }

    /// 当前未知模型默认输出上限 / Current fallback output cap for unknown models.
    pub fn default_max_output_tokens(&self) -> u64 {
        self.output_defaults.limit.unwrap_or(DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS)
    }

    /// 该模型的输出上限是否来自全局默认（没有已知能力数据）/ Whether this model's cap is the global fallback.
    pub fn max_output_is_default(&self, provider_id: &str, model_id: &str) -> bool {
        let canonical = self.get(provider_id, model_id).map_or(model_id, |e| e.model_id.as_str());
        self.output_defaults.defaulted.contains(&(provider_id.to_owned(), canonical.to_owned()))
    }

    /// 注册或覆盖一条模型能力项 / Register or replace a model capability entry.
    pub fn register(&mut self, entry: ModelCapabilityEntry) {
        if let Some(existing) =
            self.entries.iter_mut().find(|e| e.provider_id == entry.provider_id && e.model_id == entry.model_id)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// 返回全部已登记模型能力项 / Return all registered model capability entries.
    pub fn entries(&self) -> &[ModelCapabilityEntry] {
        &self.entries
    }

    /// 返回按 `provider_id/model_id` 索引的默认价格表 / Return default pricing table from entries.
    pub fn default_prices(&self) -> BTreeMap<String, TokenPrices> {
        let mut map = BTreeMap::new();
        for entry in &self.entries {
            if let Some(prices) = &entry.prices {
                map.insert(format!("{}/{}", entry.provider_id, entry.model_id), prices.clone());
                for wire in entry.effort_variants.values() {
                    map.insert(format!("{}/{wire}", entry.provider_id), prices.clone());
                }
            }
        }
        map
    }

    /// 规范化 Claude 别名或模型名 / Normalize Claude alias or model ID from the unified table.
    pub fn normalize_claude_model(&self, model_id: &str) -> String {
        let trimmed = model_id.trim().strip_prefix("claude/").unwrap_or(model_id.trim());
        if let Some(entry) = self.entries.iter().find(|e| {
            e.provider_id.as_str() == "claude-bridge"
                && (e.model_id == trimmed || e.model_aliases.iter().any(|a| a == trimmed))
        }) {
            entry.model_id.clone()
        } else {
            trimmed.to_owned()
        }
    }
}

#[cfg(test)]
mod tests;

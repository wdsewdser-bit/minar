//! What is known about each model of each provider.
//! Unified model and per-channel capability table (SPEC 3.2, W07).
//!
//! Single source of truth:
//! - Built-in entries (`Builtin`), what a provider reports (`Dynamic`) and what the user sets (`Override`, which wins).
//! - Per model: id, display name, provider, context window, thinking levels, vision, prices and cache TTL.
//! - Names that only differ in the level (`-off` to `-max`) are one model here and get the level back in the request.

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

/// Cache TTL of a native API in seconds (5m at Anthropic).
pub const DEFAULT_NATIVE_CACHE_TTL_SECS: u64 = 300;

/// Unified registry of provider/model capabilities, pricing, variants, and TTLs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapabilityTable {
    entries: Vec<ModelCapabilityEntry>,
    #[serde(default, skip_serializing)]
    output_defaults: OutputDefaults,
}

/// Output limit of a model that nothing is known about. The user can change it.
pub const DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS: u64 = 131_072;

/// Fallback cap plus the models whose cap came from it.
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
    /// The default table, built once per process.
    /// Return a process-wide cached default capability table via `OnceLock`.
    pub fn shared() -> &'static Self {
        DEFAULT_CAPABILITY_TABLE.get_or_init(|| Self::with_claude_models(&CLAUDE_MODELS))
    }

    /// The entry for a model name, one of its level names or an alias.
    pub fn get(&self, provider_id: &str, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == model_id).or_else(|| {
            self.entries.iter().find(|e| {
                e.provider_id.as_str() == provider_id
                    && (e.effort_variants.values().any(|wire| wire == model_id)
                        || e.model_aliases.iter().any(|a| a == model_id))
            })
        })
    }

    /// Like `get`, then the same protocol family, then any provider.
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

    /// The entry of any provider that knows this name.
    pub fn get_by_model_id(&self, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.model_id == model_id).or_else(|| {
            self.entries.iter().find(|e| {
                e.effort_variants.values().any(|wire| wire == model_id)
                    || e.model_aliases.iter().any(|alias| alias == model_id)
            })
        })
    }

    /// Sets the output limit of models that nothing is known about; 0 goes back to the built-in one.
    pub fn set_default_max_output_tokens(&mut self, tokens: u64) {
        self.output_defaults.limit = (tokens > 0).then_some(tokens);
    }

    /// Current fallback output cap for unknown models.
    pub fn default_max_output_tokens(&self) -> u64 {
        self.output_defaults.limit.unwrap_or(DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS)
    }

    /// Whether the output limit of this model is only that default.
    pub fn max_output_is_default(&self, provider_id: &str, model_id: &str) -> bool {
        let canonical = self.get(provider_id, model_id).map_or(model_id, |e| e.model_id.as_str());
        self.output_defaults.defaulted.contains(&(provider_id.to_owned(), canonical.to_owned()))
    }

    /// Register or replace a model capability entry.
    pub fn register(&mut self, entry: ModelCapabilityEntry) {
        if let Some(existing) =
            self.entries.iter_mut().find(|e| e.provider_id == entry.provider_id && e.model_id == entry.model_id)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// Return all registered model capability entries.
    pub fn entries(&self) -> &[ModelCapabilityEntry] {
        &self.entries
    }

    /// Return default pricing table from entries.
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

    /// Normalize Claude alias or model ID from the unified table.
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

//! The models the program knows without asking a provider.

use std::collections::BTreeMap;

use harness_types::{
    ChannelKind, ChannelSwitches, ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel,
    ThinkingTextAvailability,
};
use DeepSeekThinkingMode::{AlwaysOn, Toggleable};
use ThinkingLevel::{High, Low, Medium, Off};

use super::claude_models::ClaudeModel;
use super::context_window::AGY_CONTEXT_WINDOW;
use super::entry::{
    AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode, DeepSeekThinkingMode, ModelCapabilityEntry,
    ModelCapabilitySource, OpenAiReasoningMode, ProviderThinkingMode,
};
use super::levels::{default_thinking_for, derive_display_name, levels_from_thinking_mode};
use super::{CapabilityTable, OutputDefaults, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::prefetch_cost::TokenPrices;

/// Exact model IDs documented to cache the initial developer block, while
/// rendering top-level instructions at the tail. This is not a routing allowlist.
/// https://developers.openai.com/api/docs/guides/prompt-caching
pub(crate) fn supports_openai_responses_developer_prefix(model_id: &str) -> bool {
    matches!(model_id, "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol")
}

/// The DeepSeek models with a free daily quota.
pub const DEEPSEEK_FREE_POOL_MODELS: &[&str] = &["ds4.1f", "ds4.1-flash"];

const EVERY_EFFORT: OpenAiReasoningMode =
    OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true };
const LOW_TO_HIGH: OpenAiReasoningMode =
    OpenAiReasoningMode::Efforts { allow_none: false, allow_xhigh: false, allow_max: false };

/// Model, its short name behind `openai/`, whether `moyuu` has it too, context window, output limit, efforts.
type OpenAiModel = (&'static str, Option<&'static str>, bool, u64, u64, OpenAiReasoningMode);

const OPENAI_MODELS: [OpenAiModel; 8] = [
    ("gpt-6-astra", Some("astra"), true, 256_000, 32_768, EVERY_EFFORT),
    ("gpt-6-sol", Some("sol"), true, 256_000, 32_768, EVERY_EFFORT),
    ("gpt-6.1-sol", None, true, 256_000, 32_768, EVERY_EFFORT),
    ("gpt-5.6-sol", None, true, 256_000, 32_768, EVERY_EFFORT),
    ("gpt-5", None, false, 200_000, 32_768, LOW_TO_HIGH),
    ("gpt-5-mini", None, false, 200_000, 16_384, LOW_TO_HIGH),
    ("o3", None, false, 200_000, 32_768, LOW_TO_HIGH),
    ("gpt-4.1", None, false, 1_000_000, 32_768, OpenAiReasoningMode::None),
];

/// Provider, model, its short name behind `<provider>/`, display name, context window, output limit,
/// quota bucket of the provider, thinking, default level.
type DeepSeekModel = (
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
    u64,
    u64,
    &'static str,
    DeepSeekThinkingMode,
    ThinkingLevel,
);

const DEEPSEEK_MODELS: [DeepSeekModel; 9] = [
    ("deepseek", "ds4.1f", None, "DS 4.1 Flash (Free)", 128_000, 8_192, "free_daily", Toggleable, Off),
    ("deepseek", "ds4.1-flash", None, "DS 4.1 Flash (Free)", 128_000, 8_192, "free_daily", Toggleable, Off),
    ("deepseek", "deepseek-chat", Some("chat"), "DeepSeek Chat", 128_000, 8_192, "api", Toggleable, Off),
    ("deepseek", "deepseek-reasoner", Some("reasoner"), "DeepSeek Reasoner", 128_000, 64_000, "api", AlwaysOn, High),
    ("deepseek", "deepseek-flash", None, "DeepSeek Flash", 128_000, 16_384, "api", Toggleable, Off),
    ("deepseek", "deepseek-v4-pro", None, "DeepSeek V4 Pro", 128_000, 16_384, "api", Toggleable, High),
    ("workbuddy", "deepseek-v4.1-flash", None, "DeepSeek V4.1 Flash", 128_000, 16_384, "default", Toggleable, Off),
    (
        "command",
        "deepseek/deepseek-v4.1-flash",
        None,
        "DeepSeek V4.1 Flash",
        200_000,
        16_384,
        "default",
        Toggleable,
        Off,
    ),
    ("command", "deepseek/deepseek-v4-pro", None, "DeepSeek V4 Pro", 200_000, 16_384, "default", Toggleable, High),
];

/// Model, display name, and the windows that are known for single levels of it.
type AgyModel = (&'static str, &'static str, &'static [(ThinkingLevel, u64)]);

const AGY_MODELS: [AgyModel; 4] = [
    ("gemini-4-hydrogen", "Gemini 4 Hydrogen", &[(High, 512_000), (Medium, 256_000)]),
    ("gemini-4-carbon", "Gemini 4 Carbon", &[(High, 512_000)]),
    // The strongest model of AGY, and cheaper than Carbon. Shares the quota of the Gemini models.
    ("gemini-4-neon", "Gemini 4 Neon", &[(High, 512_000)]),
    // A newer family without the "4-" in its name. Its window is that of the others, not measured.
    ("gemini-helium", "Gemini Helium", &[(High, 512_000)]),
];

/// The backend refuses THINKING_LEVEL_XHIGH, although `agy models` lists names that end in -xhigh.
const AGY_LEVELS: [ThinkingLevel; 3] = [Low, Medium, High];

impl CapabilityTable {
    pub(super) fn with_claude_models(models: &[ClaudeModel]) -> Self {
        // The API and the subscription share the rows of the model list.
        let api = models.iter().filter_map(anthropic_entry);
        let subscription = models.iter().map(|model| {
            claude_entry(model, "claude-bridge", "claude:weekly", RequestCapabilities::claude_subscription())
        });
        let mut entries: Vec<_> = api.chain(subscription).collect();
        entries.extend(OPENAI_MODELS.into_iter().flat_map(openai_entries));
        entries.extend(DEEPSEEK_MODELS.into_iter().map(deepseek_entry));
        entries.extend(AGY_MODELS.into_iter().map(agy_entry));
        Self { entries, output_defaults: OutputDefaults::default() }
    }
}

/// An entry without prices, variants and other names.
fn plain_entry(
    provider: &str,
    model: &str,
    [context_window, max_output_tokens]: [u64; 2],
    thinking_mode: ProviderThinkingMode,
    capabilities: RequestCapabilities,
) -> ModelCapabilityEntry {
    let supported_thinking_levels = levels_from_thinking_mode(thinking_mode);
    ModelCapabilityEntry {
        provider_id: ProviderId::new(provider),
        model_id: model.to_owned(),
        alias: format!("{provider}/{model}"),
        display_name: derive_display_name(model),
        context_window,
        max_output_tokens,
        default_thinking: default_thinking_for(&supported_thinking_levels, Medium),
        supported_thinking_levels,
        default_quota_bucket_id: QuotaBucketId::new(format!("{provider}:default")),
        capabilities,
        thinking_mode,
        prices: None,
        source: ModelCapabilitySource::Builtin,
        effort_variants: BTreeMap::new(),
        variant_context_windows: BTreeMap::new(),
        model_aliases: Vec::new(),
    }
}

fn claude_entry(
    model: &ClaudeModel,
    provider: &str,
    bucket: &str,
    capabilities: RequestCapabilities,
) -> ModelCapabilityEntry {
    let thinking = ProviderThinkingMode::Anthropic(model.thinking);
    ModelCapabilityEntry {
        default_quota_bucket_id: QuotaBucketId::new(bucket),
        prices: model.prices.map(|[input, output]| {
            // Catalog overrides remain authoritative. For bundled values, use
            // provider-specific hit discounts; Haiku uses conservative long-tier
            // rates when a prefetch estimate has no measured prompt size.
            crate::usage_prices::claude(&model.id, 100_001)
                .filter(|p| p.input == input && p.output == output)
                .unwrap_or_else(|| TokenPrices::from_io(input, output))
        }),
        model_aliases: model.aliases.clone(),
        ..plain_entry(provider, &model.id, [model.context, model.output], thinking, capabilities)
    }
}

/// Only the models that the API has too.
fn anthropic_entry(model: &ClaudeModel) -> Option<ModelCapabilityEntry> {
    let alias = model.native_alias.clone()?;
    let mut capabilities = RequestCapabilities::native_api(DEFAULT_NATIVE_CACHE_TTL_SECS);
    capabilities.lossless_thinking_switch = false;
    capabilities.can_strip_thinking_in_window = false;
    capabilities.thinking_counts_in_later_input = true;
    Some(ModelCapabilityEntry { alias, ..claude_entry(model, "anthropic", "anthropic:api", capabilities) })
}

/// What an API with automatic caching can do: no cache breakpoints, and it does not report what it stored.
fn automatic_cache(ttl_secs: u64) -> RequestCapabilities {
    let mut capabilities = RequestCapabilities::native_api(ttl_secs);
    capabilities.supports_explicit_cache_breakpoints = false;
    capabilities.reports_cache_write = false;
    capabilities
}

pub(super) fn openai_entries(model: OpenAiModel) -> impl Iterator<Item = ModelCapabilityEntry> {
    let (id, short_name, on_moyuu, window, output, efforts) = model;
    let mut capabilities = automatic_cache(DEFAULT_NATIVE_CACHE_TTL_SECS);
    capabilities.lossless_thinking_switch = false;
    let entry = move |provider: &str| ModelCapabilityEntry {
        display_name: gpt_display_name(id),
        ..plain_entry(provider, id, [window, output], ProviderThinkingMode::OpenAi(efforts), capabilities.clone())
    };
    let openai = ModelCapabilityEntry {
        alias: format!("openai/{}", short_name.unwrap_or(id)),
        default_quota_bucket_id: QuotaBucketId::new("openai:api"),
        ..entry("openai")
    };
    std::iter::once(openai).chain(on_moyuu.then(|| entry("moyuu")))
}

/// `gpt-6.1-sol` is GPT-6.1 Sol.
fn gpt_display_name(model_id: &str) -> String {
    let Some(suffix) = model_id.strip_prefix("gpt-") else {
        return model_id.to_owned();
    };
    let mut parts = suffix.split('-');
    let mut name = format!("GPT-{}", parts.next().unwrap_or_default());
    for part in parts {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            name.push(' ');
            name.extend(first.to_uppercase());
            name.push_str(chars.as_str());
        }
    }
    name
}

fn deepseek_entry(model: DeepSeekModel) -> ModelCapabilityEntry {
    let (provider, id, short_name, name, window, output, bucket, thinking, default_thinking) = model;
    let mut capabilities = automatic_cache(DEFAULT_NATIVE_CACHE_TTL_SECS);
    capabilities.lossless_thinking_switch = false;
    capabilities.thinking_text_available = ThinkingTextAvailability::Always;
    ModelCapabilityEntry {
        alias: format!("{provider}/{}", short_name.unwrap_or(id)),
        display_name: name.to_owned(),
        default_thinking,
        default_quota_bucket_id: QuotaBucketId::new(format!("{provider}:{bucket}")),
        ..plain_entry(provider, id, [window, output], ProviderThinkingMode::DeepSeek(thinking), capabilities)
    }
}

/// AGY has one name per level. The table has one entry per model.
fn agy_entry((id, name, windows): AgyModel) -> ModelCapabilityEntry {
    let wire = |level: ThinkingLevel| format!("{id}-{}", level.as_str());
    ModelCapabilityEntry {
        display_name: name.to_owned(),
        supported_thinking_levels: AGY_LEVELS.to_vec(),
        default_thinking: High,
        default_quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        effort_variants: AGY_LEVELS.into_iter().map(|level| (level, wire(level))).collect(),
        variant_context_windows: windows.iter().map(|&(level, window)| (wire(level), window)).collect(),
        ..plain_entry("agy", id, [512_000, 16_384], ProviderThinkingMode::Agy, RequestCapabilities::agy_cli())
    }
}

pub(crate) fn is_gpt_model(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.starts_with("gpt-5") || id.starts_with("gpt-6")
}

/// The entry of a model nobody knows anything about: what its protocol usually has.
pub(super) fn default_entry_for_kind(
    provider_id: &str,
    provider_kind: &str,
    model_id: &str,
    channel_ttl_override: Option<u64>,
    default_max_output_tokens: u64,
) -> ModelCapabilityEntry {
    let channel = ChannelKind::of(provider_kind, ChannelSwitches::default());
    let ttl = channel_ttl_override.unwrap_or_else(|| channel.default_cache_ttl_secs());
    let mut capabilities = match provider_kind {
        "claude" | "claude-bridge" => RequestCapabilities::claude_subscription(),
        "agy" => RequestCapabilities::agy_cli(),
        "deepseek" | "responses" | "chatgpt" | "chat_completions" => automatic_cache(ttl),
        _ => RequestCapabilities::native_api(ttl),
    };
    capabilities.cache_ttl_secs = ttl;
    if provider_kind == "deepseek" {
        capabilities.thinking_text_available = ThinkingTextAvailability::Always;
    }
    let window = if channel.is_agy() { AGY_CONTEXT_WINDOW } else { 0 };
    let thinking = default_thinking_mode(provider_kind, &model_id.to_ascii_lowercase());
    ModelCapabilityEntry {
        source: ModelCapabilitySource::Dynamic,
        ..plain_entry(provider_id, model_id, [window, default_max_output_tokens], thinking, capabilities)
    }
}

fn default_thinking_mode(provider_kind: &str, model_id: &str) -> ProviderThinkingMode {
    let deepseek = ProviderThinkingMode::DeepSeek(Toggleable);
    let openai = ProviderThinkingMode::OpenAi(OpenAiReasoningMode::Efforts {
        allow_none: true,
        allow_xhigh: true,
        allow_max: is_gpt_model(model_id),
    });
    match provider_kind {
        "agy" => ProviderThinkingMode::Agy,
        "deepseek" => deepseek,
        "anthropic" | "responses" if model_id.contains("deepseek") => deepseek,
        "claude" | "claude-bridge" | "anthropic" => ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive {
            off_behavior: AnthropicOffBehavior::Disabled,
            max_effort: AnthropicMaxEffort::Max,
        }),
        "responses" | "chatgpt" => openai,
        _ if model_id.contains("deepseek") => deepseek,
        _ if model_id.contains("gpt-5") || model_id.contains("gpt-6") || model_id.starts_with("o3") => openai,
        _ => ProviderThinkingMode::Fixed,
    }
}

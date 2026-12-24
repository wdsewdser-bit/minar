//! The models the program knows without asking a provider.

use std::collections::BTreeMap;

use harness_types::{ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel, ThinkingTextAvailability};

use super::claude_models::ClaudeModel;
use super::entry::{
    AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode, DeepSeekThinkingMode, ModelCapabilityEntry,
    ModelCapabilitySource, OpenAiReasoningMode, ProviderThinkingMode,
};
use super::levels::{default_thinking_for, derive_display_name, levels_from_thinking_mode, thinking_level_suffix};
use super::{CapabilityTable, OutputDefaults, DEFAULT_NATIVE_CACHE_TTL_SECS};
use crate::prefetch_cost::TokenPrices;

/// Exact model IDs documented to cache the initial developer block, while
/// rendering top-level instructions at the tail. This is not a routing allowlist.
/// https://developers.openai.com/api/docs/guides/prompt-caching
pub(crate) fn supports_openai_responses_developer_prefix(model_id: &str) -> bool {
    matches!(model_id, "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol")
}

/// DeepSeek 每日免费池显式模型白名单 / Explicit allowlist of DeepSeek free-daily pool model IDs.
pub const DEEPSEEK_FREE_POOL_MODELS: &[&str] = &["ds4.1f", "ds4.1-flash"];

impl CapabilityTable {
    pub(super) fn with_claude_models(models: &[ClaudeModel]) -> Self {
        let mut entries = Vec::new();

        // Native API models and subscription aliases share the same capability rows.
        for model in models {
            let Some(alias) = model.native_alias.as_deref() else {
                continue;
            };
            let model_id = model.id.as_str();
            let (context_window, max_output_tokens) = (model.context, model.output);
            let thinking_mode = model.thinking;
            let prices = model.prices.map(|[input, output]| TokenPrices::from_io(input, output));
            let model_aliases = model.aliases.clone();
            let mut caps = RequestCapabilities::native_api(DEFAULT_NATIVE_CACHE_TTL_SECS);
            caps.lossless_thinking_switch = false;
            caps.can_strip_thinking_in_window = false;
            caps.thinking_counts_in_later_input = true;
            let mode = ProviderThinkingMode::Anthropic(thinking_mode);
            let supported = levels_from_thinking_mode(mode);
            let default_thinking = default_thinking_for(&supported, ThinkingLevel::Medium);
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("anthropic"),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                display_name: derive_display_name(model_id),
                context_window,
                max_output_tokens,
                supported_thinking_levels: supported,
                default_thinking,
                default_quota_bucket_id: QuotaBucketId::new("anthropic:api"),
                capabilities: caps,
                thinking_mode: mode,
                prices,
                source: ModelCapabilitySource::Builtin,
                effort_variants: BTreeMap::new(),
                variant_context_windows: BTreeMap::new(),
                model_aliases,
            });
        }

        // 2. Claude 订阅桥接模型（TTL 3600s）
        for model in models {
            let model_id = model.id.as_str();
            let (context_window, max_output_tokens) = (model.context, model.output);
            let thinking_mode = model.thinking;
            let prices = model.prices.map(|[input, output]| TokenPrices::from_io(input, output));
            let model_aliases = model.aliases.clone();
            let mode = ProviderThinkingMode::Anthropic(thinking_mode);
            let supported = levels_from_thinking_mode(mode);
            let default_thinking = default_thinking_for(&supported, ThinkingLevel::Medium);
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("claude-bridge"),
                model_id: model_id.to_owned(),
                alias: format!("claude-bridge/{model_id}"),
                display_name: derive_display_name(model_id),
                context_window,
                max_output_tokens,
                supported_thinking_levels: supported,
                default_thinking,
                default_quota_bucket_id: QuotaBucketId::new("claude:weekly"),
                capabilities: RequestCapabilities::claude_subscription(),
                thinking_mode: mode,
                prices,
                source: ModelCapabilitySource::Builtin,
                effort_variants: BTreeMap::new(),
                variant_context_windows: BTreeMap::new(),
                model_aliases,
            });
        }

        // 3. OpenAI / Responses 模型（含 openai 与 moyuu）
        let openai_models = [
            (
                "gpt-6-astra",
                Some("astra"),
                true,
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
            ),
            (
                "gpt-6-sol",
                Some("sol"),
                true,
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
            ),
            (
                "gpt-6.1-sol",
                None,
                true,
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
            ),
            (
                "gpt-5.6-sol",
                None,
                true,
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
            ),
            (
                "gpt-5",
                None,
                false,
                200_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: false, allow_xhigh: false, allow_max: false },
            ),
            (
                "gpt-5-mini",
                None,
                false,
                200_000_u64,
                16_384_u64,
                OpenAiReasoningMode::Efforts { allow_none: false, allow_xhigh: false, allow_max: false },
            ),
            (
                "o3",
                None,
                false,
                200_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts { allow_none: false, allow_xhigh: false, allow_max: false },
            ),
            ("gpt-4.1", None, false, 1_000_000_u64, 32_768_u64, OpenAiReasoningMode::None),
        ];

        for (id, short_alias, on_moyuu, window, max_output, mode) in openai_models {
            entries.extend(openai_capability_rows(id, short_alias, on_moyuu, window, max_output, mode));
        }

        // 4. DeepSeek / Workbuddy / Command 模型
        let deepseek_models = [
            (
                "deepseek",
                "ds4.1f",
                "deepseek/ds4.1f",
                "DS 4.1 Flash (Free)",
                128_000_u64,
                8_192_u64,
                "deepseek:free_daily",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "deepseek",
                "ds4.1-flash",
                "deepseek/ds4.1-flash",
                "DS 4.1 Flash (Free)",
                128_000_u64,
                8_192_u64,
                "deepseek:free_daily",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "deepseek",
                "deepseek-chat",
                "deepseek/chat",
                "DeepSeek Chat",
                128_000_u64,
                8_192_u64,
                "deepseek:api",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "deepseek",
                "deepseek-reasoner",
                "deepseek/reasoner",
                "DeepSeek Reasoner",
                128_000_u64,
                64_000_u64,
                "deepseek:api",
                DeepSeekThinkingMode::AlwaysOn,
                ThinkingLevel::High,
            ),
            (
                "deepseek",
                "deepseek-flash",
                "deepseek/deepseek-flash",
                "DeepSeek Flash",
                128_000_u64,
                16_384_u64,
                "deepseek:api",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "deepseek",
                "deepseek-v4-pro",
                "deepseek/deepseek-v4-pro",
                "DeepSeek V4 Pro",
                128_000_u64,
                16_384_u64,
                "deepseek:api",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::High,
            ),
            (
                "workbuddy",
                "deepseek-v4.1-flash",
                "workbuddy/deepseek-v4.1-flash",
                "DeepSeek V4.1 Flash",
                128_000_u64,
                16_384_u64,
                "workbuddy:default",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "command",
                "deepseek/deepseek-v4.1-flash",
                "command/deepseek/deepseek-v4.1-flash",
                "DeepSeek V4.1 Flash",
                200_000_u64,
                16_384_u64,
                "command:default",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::Off,
            ),
            (
                "command",
                "deepseek/deepseek-v4-pro",
                "command/deepseek/deepseek-v4-pro",
                "DeepSeek V4 Pro",
                200_000_u64,
                16_384_u64,
                "command:default",
                DeepSeekThinkingMode::Toggleable,
                ThinkingLevel::High,
            ),
        ];

        for (
            provider_id,
            model_id,
            alias,
            display_name,
            context_window,
            max_output_tokens,
            bucket,
            ds_mode,
            default_thinking,
        ) in deepseek_models
        {
            let mut caps = RequestCapabilities::native_api(DEFAULT_NATIVE_CACHE_TTL_SECS);
            caps.supports_explicit_cache_breakpoints = false;
            caps.reports_cache_write = false;
            caps.lossless_thinking_switch = false;
            caps.thinking_text_available = ThinkingTextAvailability::Always;
            let mode = ProviderThinkingMode::DeepSeek(ds_mode);
            let supported = levels_from_thinking_mode(mode);
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new(provider_id),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                display_name: display_name.to_owned(),
                context_window,
                max_output_tokens,
                supported_thinking_levels: supported,
                default_thinking,
                default_quota_bucket_id: QuotaBucketId::new(bucket),
                capabilities: caps,
                thinking_mode: mode,
                prices: None,
                source: ModelCapabilitySource::Builtin,
                effort_variants: BTreeMap::new(),
                variant_context_windows: BTreeMap::new(),
                model_aliases: Vec::new(),
            });
        }

        // 5. AGY 模型（按基础模型折叠，展开变体映射保留于 effort_variants）
        let agy_models = [
            (
                "gemini-4-hydrogen",
                "Gemini 4 Hydrogen",
                512_000_u64,
                16_384_u64,
                "agy:gemini",
                ThinkingLevel::High,
                // 服务端拒绝 THINKING_LEVEL_XHIGH（2026-11-18 实测），尽管 `agy models` 列出了 xhigh 变体。
                // The backend rejects THINKING_LEVEL_XHIGH even though `agy models` lists the variant.
                vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
                vec![("gemini-4-hydrogen-high", 512_000_u64), ("gemini-4-hydrogen-medium", 256_000_u64)],
            ),
            (
                "gemini-4-carbon",
                "Gemini 4 Carbon",
                512_000_u64,
                16_384_u64,
                "agy:gemini",
                ThinkingLevel::High,
                vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
                vec![("gemini-4-carbon-high", 512_000_u64)],
            ),
            (
                // Neon：AGY 内最强，且比 Carbon 便宜（2026-11-23 用户确认）；与 Gemini 共用额度池。
                // Neon: strongest AGY model, cheaper than Carbon; shares the Gemini quota pool.
                "gemini-4-neon",
                "Gemini 4 Neon",
                512_000_u64,
                16_384_u64,
                "agy:gemini",
                ThinkingLevel::High,
                vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
                vec![("gemini-4-neon-high", 512_000_u64)],
            ),
            (
                // Helium：2026-12 起 `agy models` 新列出的家族，ID 不带 "4-"。窗口按同代模型设定，未实测。
                // Helium: newer AGY family without the "4-" prefix; window assumed from siblings, not measured.
                "gemini-helium",
                "Gemini Helium",
                512_000_u64,
                16_384_u64,
                "agy:gemini",
                ThinkingLevel::High,
                vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
                vec![("gemini-helium-high", 512_000_u64)],
            ),
        ];

        for (
            model_id,
            display_name,
            context_window,
            max_output_tokens,
            bucket,
            default_thinking,
            levels,
            wire_windows,
        ) in agy_models
        {
            let mut effort_variants = BTreeMap::new();
            for &lvl in &levels {
                effort_variants.insert(lvl, format!("{model_id}-{}", thinking_level_suffix(lvl)));
            }
            let variant_context_windows = wire_windows.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("agy"),
                model_id: model_id.to_owned(),
                alias: format!("agy/{model_id}"),
                display_name: display_name.to_owned(),
                context_window,
                max_output_tokens,
                supported_thinking_levels: levels,
                default_thinking,
                default_quota_bucket_id: QuotaBucketId::new(bucket),
                capabilities: RequestCapabilities::agy_cli(),
                thinking_mode: ProviderThinkingMode::Agy,
                prices: None,
                source: ModelCapabilitySource::Builtin,
                effort_variants,
                variant_context_windows,
                model_aliases: Vec::new(),
            });
        }

        Self { entries, output_defaults: OutputDefaults::default() }
    }
}

pub(super) fn openai_capability_rows(
    model_id: &str,
    short_alias: Option<&str>,
    on_moyuu: bool,
    context_window: u64,
    max_output_tokens: u64,
    reasoning_mode: OpenAiReasoningMode,
) -> Vec<ModelCapabilityEntry> {
    let mode = ProviderThinkingMode::OpenAi(reasoning_mode);
    let supported = levels_from_thinking_mode(mode);
    let default_thinking = default_thinking_for(&supported, ThinkingLevel::Medium);
    let mut caps = RequestCapabilities::native_api(DEFAULT_NATIVE_CACHE_TTL_SECS);
    caps.supports_explicit_cache_breakpoints = false;
    caps.reports_cache_write = false;
    caps.lossless_thinking_switch = false;
    let display_name = if let Some(suffix) = model_id.strip_prefix("gpt-") {
        let mut parts = suffix.split('-');
        let mut label = format!("GPT-{}", parts.next().unwrap_or_default());
        for part in parts {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                label.push(' ');
                label.extend(first.to_uppercase());
                label.push_str(chars.as_str());
            }
        }
        label
    } else {
        model_id.to_owned()
    };
    let entry = ModelCapabilityEntry {
        provider_id: ProviderId::new("openai"),
        model_id: model_id.to_owned(),
        alias: format!("openai/{}", short_alias.unwrap_or(model_id)),
        display_name,
        context_window,
        max_output_tokens,
        supported_thinking_levels: supported,
        default_thinking,
        default_quota_bucket_id: QuotaBucketId::new("openai:api"),
        capabilities: caps,
        thinking_mode: mode,
        prices: None,
        source: ModelCapabilitySource::Builtin,
        effort_variants: BTreeMap::new(),
        variant_context_windows: BTreeMap::new(),
        model_aliases: Vec::new(),
    };
    if on_moyuu {
        let mut mirror = entry.clone();
        mirror.provider_id = ProviderId::new("moyuu");
        mirror.alias = format!("moyuu/{model_id}");
        mirror.default_quota_bucket_id = QuotaBucketId::new("moyuu:default");
        vec![entry, mirror]
    } else {
        vec![entry]
    }
}

pub(crate) fn is_gpt_model(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.starts_with("gpt-5") || id.starts_with("gpt-6")
}

pub(super) fn default_entry_for_kind(
    provider_id: &str,
    provider_kind: &str,
    model_id: &str,
    channel_ttl_override: Option<u64>,
    default_max_output_tokens: u64,
) -> ModelCapabilityEntry {
    let base_ttl = channel_ttl_override.unwrap_or(match provider_kind {
        "claude" | "claude-bridge" | "chatgpt" => 3600,
        _ => DEFAULT_NATIVE_CACHE_TTL_SECS,
    });
    let mut caps = match provider_kind {
        "claude" | "claude-bridge" => RequestCapabilities::claude_subscription(),
        "agy" => RequestCapabilities::agy_cli(),
        _ => RequestCapabilities::native_api(base_ttl),
    };
    caps.cache_ttl_secs = base_ttl;
    if provider_kind == "deepseek" {
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
        caps.thinking_text_available = ThinkingTextAvailability::Always;
    } else if matches!(provider_kind, "responses" | "chatgpt" | "chat_completions") {
        caps.supports_explicit_cache_breakpoints = false;
        caps.reports_cache_write = false;
    }
    let thinking_mode = match provider_kind {
        "agy" => ProviderThinkingMode::Agy,
        "anthropic" | "responses" if model_id.to_ascii_lowercase().contains("deepseek") => {
            ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::Toggleable)
        }
        "deepseek" => ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::Toggleable),
        "claude" | "claude-bridge" | "anthropic" => ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive {
            off_behavior: AnthropicOffBehavior::Disabled,
            max_effort: AnthropicMaxEffort::Max,
        }),
        "responses" | "chatgpt" => ProviderThinkingMode::OpenAi(OpenAiReasoningMode::Efforts {
            allow_none: true,
            allow_xhigh: true,
            allow_max: is_gpt_model(model_id),
        }),
        _ => {
            let lower = model_id.to_ascii_lowercase();
            if lower.contains("deepseek") {
                ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::Toggleable)
            } else if lower.contains("gpt-5") || lower.contains("gpt-6") || lower.starts_with("o3") {
                ProviderThinkingMode::OpenAi(OpenAiReasoningMode::Efforts {
                    allow_none: true,
                    allow_xhigh: true,
                    allow_max: is_gpt_model(model_id),
                })
            } else {
                ProviderThinkingMode::Fixed
            }
        }
    };
    let supported = levels_from_thinking_mode(thinking_mode);
    let default_thinking = default_thinking_for(&supported, ThinkingLevel::Medium);
    let context_window = if provider_kind == "agy" { 256_000 } else { 0 };
    // 没有任何已知能力数据的模型：用全局默认输出上限（原先写死 8192，会让 max 档思考被截断）。
    // Unknown model: use the configurable global default instead of the old hard-coded 8192.
    let max_output_tokens = default_max_output_tokens;
    ModelCapabilityEntry {
        provider_id: ProviderId::new(provider_id),
        model_id: model_id.to_owned(),
        alias: format!("{provider_id}/{model_id}"),
        display_name: derive_display_name(model_id),
        context_window,
        max_output_tokens,
        supported_thinking_levels: supported,
        default_thinking,
        default_quota_bucket_id: QuotaBucketId::new(format!("{provider_id}:default")),
        capabilities: caps,
        thinking_mode,
        prices: None,
        source: ModelCapabilitySource::Dynamic,
        effort_variants: BTreeMap::new(),
        variant_context_windows: BTreeMap::new(),
        model_aliases: Vec::new(),
    }
}

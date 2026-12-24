//! 统一模型与通道能力表（SPEC 3.2, W07）。
//! Unified model and per-channel capability table (SPEC 3.2, W07).
//!
//! 单一事实来源 / Single source of truth:
//! - 内置默认（`Builtin`）+ 供应商动态拉取（`Dynamic`）+ 本地覆盖（`Override`，优先级最高）。
//! - 按模型登记：id、显示名、供应商、上下文窗口、支持的思考档位、视觉、输入/输出/缓存价格、默认缓存 TTL。
//! - 档位变体折叠（`-off/-low/-medium/-high/-xhigh/-max` 折叠为基础模型 + 思考档位，请求时再展开）。

use std::collections::BTreeMap;

use harness_types::{
    ProviderError, ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel, ThinkingTextAvailability,
};
use serde::{Deserialize, Serialize};

use crate::prefetch_cost::TokenPrices;

/// 默认原生 API 缓存有效期（秒）/ Default native API cache TTL in seconds (Anthropic 5m = 300s).
pub const DEFAULT_NATIVE_CACHE_TTL_SECS: u64 = 300;

/// Exact model IDs documented to cache the initial developer block, while
/// rendering top-level instructions at the tail. This is not a routing allowlist.
/// https://developers.openai.com/api/docs/guides/prompt-caching
pub(crate) fn supports_openai_responses_developer_prefix(model_id: &str) -> bool {
    matches!(model_id, "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol")
}

/// DeepSeek 每日免费池显式模型白名单 / Explicit allowlist of DeepSeek free-daily pool model IDs.
pub const DEEPSEEK_FREE_POOL_MODELS: &[&str] = &["ds4.1f", "ds4.1-flash"];

/// Claude 订阅桥接回退与已知可用补充清单（单一来源）/ Claude fallback and known-available lists.
#[derive(Deserialize)]
struct ClaudeModel {
    id: String,
    context: u64,
    output: u64,
    thinking: AnthropicThinkingMode,
    prices: Option<[f64; 2]>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    fallback: bool,
    #[serde(default)]
    supplemental: bool,
    native_alias: Option<String>,
}

static MODEL_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Call before constructing the first capability table, including with --data-dir.
pub fn set_model_data_dir(dir: &std::path::Path) {
    let _ = MODEL_DIR.set(dir.to_owned());
}

static CLAUDE_MODELS: std::sync::LazyLock<Vec<ClaudeModel>> = std::sync::LazyLock::new(|| {
    let default_dir = || harness_process::harness_home().map(|home| home.join("data"));
    if let Some(dir) = MODEL_DIR.get().cloned().or_else(default_dir) {
        let path = dir.join("claude-models.json");
        if let Ok(raw) = std::fs::read_to_string(path) {
            match serde_json::from_str::<Vec<ClaudeModel>>(&raw) {
                Ok(rows) if !rows.is_empty() => return rows,
                _ => eprintln!("Invalid claude-models.json; using bundled catalog"),
            }
        }
    }
    serde_json::from_str(include_str!("claude-models.json")).expect("bundled Claude models")
});

pub static CLAUDE_FALLBACK: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| CLAUDE_MODELS.iter().filter(|m| m.fallback).map(|m| m.id.as_str()).collect());
pub static CLAUDE_KNOWN_AVAILABLE: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| CLAUDE_MODELS.iter().filter(|m| m.supplemental).map(|m| m.id.as_str()).collect());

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

/// 各通道默认缓存有效期配置（秒）/ Per-channel configurable cache TTL settings in seconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTtlConfig {
    pub anthropic_cache_ttl_secs: u64,
    pub openai_cache_ttl_secs: u64,
    pub deepseek_cache_ttl_secs: u64,
}

impl Default for ChannelTtlConfig {
    fn default() -> Self {
        Self {
            anthropic_cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            openai_cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
            deepseek_cache_ttl_secs: DEFAULT_NATIVE_CACHE_TTL_SECS,
        }
    }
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

    fn routable_levels(&self, levels: impl IntoIterator<Item = ThinkingLevel>) -> Vec<ThinkingLevel> {
        dedupe_sorted_levels(
            levels
                .into_iter()
                .filter(|level| self.effort_variants.is_empty() || self.effort_variants.contains_key(level)),
        )
    }
}

/// 将思考档位后缀从模型 ID 中拆分 / Split `-off/-low/-medium/-high/-xhigh` variant suffix.
pub fn split_effort_variant(model_id: &str) -> Option<(&str, ThinkingLevel)> {
    let (base, suffix) = model_id.rsplit_once('-')?;
    if base.is_empty() {
        return None;
    }
    let level = match suffix {
        "off" => ThinkingLevel::Off,
        "low" => ThinkingLevel::Low,
        "medium" => ThinkingLevel::Medium,
        "high" => ThinkingLevel::High,
        "xhigh" => ThinkingLevel::XHigh,
        "max" => ThinkingLevel::Max,
        _ => return None,
    };
    Some((base, level))
}

/// 判断一组候选项是否应按档位变体折叠为单一基础模型。
pub fn should_fold_variants(provider_kind: &str, variants: &BTreeMap<ThinkingLevel, String>) -> bool {
    if variants.is_empty() {
        return false;
    }
    if provider_kind == "agy" {
        return true;
    }
    variants.len() >= 2
        && (variants.contains_key(&ThinkingLevel::Medium) || variants.contains_key(&ThinkingLevel::High))
}

/// 折叠模型名（去除末尾 `-off/-low/-medium/-high/-xhigh`）/ Fold variant suffix to base model ID.
pub fn fold_model_id(model_id: &str) -> &str {
    split_effort_variant(model_id).map(|(base, _)| base).unwrap_or(model_id)
}

/// 思考档位标准后缀字符串 / Canonical suffix string for a `ThinkingLevel`.
pub fn thinking_level_suffix(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

/// 按规范化规则生成默认显示名 / Derive a clean human-readable display name for a model ID.
pub fn derive_display_name(model_id: &str) -> String {
    let trimmed = model_id.trim();
    if let Some(rest) = trimmed.strip_prefix("claude-") {
        let mut parts = rest.split('-');
        if let (Some(family), Some(major), Some(minor)) = (parts.next(), parts.next(), parts.next()) {
            if major.chars().all(|c| c.is_ascii_digit()) && minor.chars().all(|c| c.is_ascii_digit()) {
                let mut chars = family.chars();
                if let Some(first) = chars.next() {
                    let cap: String = first.to_uppercase().collect::<String>() + chars.as_str();
                    return format!("{cap} {major}.{minor} ({trimmed})");
                }
            }
        }
    }
    trimmed.to_owned()
}

/// 从 `ProviderThinkingMode` 推导支持的思考档位列表 / Derive supported levels from protocol mode.
pub fn levels_from_thinking_mode(mode: ProviderThinkingMode) -> Vec<ThinkingLevel> {
    match mode {
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Adaptive { off_behavior, max_effort }) => {
            let mut v = Vec::new();
            if off_behavior != AnthropicOffBehavior::Unsupported {
                v.push(ThinkingLevel::Off);
            }
            v.push(ThinkingLevel::Low);
            v.push(ThinkingLevel::Medium);
            v.push(ThinkingLevel::High);
            if matches!(max_effort, AnthropicMaxEffort::XHigh | AnthropicMaxEffort::Max) {
                v.push(ThinkingLevel::XHigh);
            }
            if matches!(max_effort, AnthropicMaxEffort::MaxOnly | AnthropicMaxEffort::Max) {
                v.push(ThinkingLevel::Max);
            }
            v
        }
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::Budgeted { allow_disabled }) => {
            let mut v = Vec::new();
            if allow_disabled {
                v.push(ThinkingLevel::Off);
            }
            v.extend([
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ]);
            v
        }
        ProviderThinkingMode::Anthropic(AnthropicThinkingMode::None) => vec![ThinkingLevel::Off],
        ProviderThinkingMode::OpenAi(OpenAiReasoningMode::Efforts { allow_none, allow_xhigh, allow_max }) => {
            let mut v = Vec::new();
            if allow_none {
                v.push(ThinkingLevel::Off);
            }
            v.push(ThinkingLevel::Low);
            v.push(ThinkingLevel::Medium);
            v.push(ThinkingLevel::High);
            if allow_xhigh {
                v.push(ThinkingLevel::XHigh);
            }
            if allow_max {
                v.push(ThinkingLevel::Max);
            }
            v
        }
        ProviderThinkingMode::OpenAi(OpenAiReasoningMode::None) => vec![ThinkingLevel::Off],
        ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::Toggleable) => {
            vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High, ThinkingLevel::Max]
        }
        ProviderThinkingMode::DeepSeek(DeepSeekThinkingMode::AlwaysOn) => vec![ThinkingLevel::High],
        ProviderThinkingMode::Agy => vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High],
        ProviderThinkingMode::Fixed => vec![ThinkingLevel::Off],
    }
}

fn dedupe_sorted_levels(levels: impl IntoIterator<Item = ThinkingLevel>) -> Vec<ThinkingLevel> {
    let mut set = std::collections::BTreeSet::new();
    for lvl in levels {
        set.insert(lvl);
    }
    set.into_iter().collect()
}

fn default_thinking_for(levels: &[ThinkingLevel], preferred: ThinkingLevel) -> ThinkingLevel {
    if levels.contains(&preferred) {
        preferred
    } else if levels.contains(&ThinkingLevel::Medium) {
        ThinkingLevel::Medium
    } else {
        levels.first().copied().unwrap_or(ThinkingLevel::Off)
    }
}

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

#[test]
fn configured_claude_alias_requires_no_code_change() {
    let rows: Vec<ClaudeModel> = serde_json::from_str(
        r#"[{"id":"claude-new","aliases":["new"],"context":65536,"output":4096,"thinking":{"kind":"none"}}]"#,
    )
    .unwrap();
    let table = CapabilityTable::with_claude_models(ChannelTtlConfig::default(), &rows);
    assert_eq!(table.normalize_claude_model("new"), "claude-new");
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
        DEFAULT_CAPABILITY_TABLE.get_or_init(|| Self::new(ChannelTtlConfig::default()))
    }
    /// 按每通道缓存 TTL 配置构建内置默认能力表（单一来源）。
    /// Construct the default unified capability table with per-channel cache TTL settings.
    pub fn new(ttl: ChannelTtlConfig) -> Self {
        Self::with_claude_models(ttl, &CLAUDE_MODELS)
    }

    fn with_claude_models(ttl: ChannelTtlConfig, models: &[ClaudeModel]) -> Self {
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
            let mut caps = RequestCapabilities::native_api(ttl.anthropic_cache_ttl_secs);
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
            entries.extend(openai_capability_rows(
                id,
                short_alias,
                on_moyuu,
                window,
                max_output,
                mode,
                ttl.openai_cache_ttl_secs,
            ));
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
            let mut caps = RequestCapabilities::native_api(ttl.deepseek_cache_ttl_secs);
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

    /// 按别名（如 `"claude/opus"`）查询能力项 / Lookup capability entry by canonical alias.
    pub fn get_by_alias(&self, alias: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.alias == alias)
    }

    /// 按通道更新 `cache_ttl_secs`（每通道属性）/ Update `cache_ttl_secs` for all models of a channel.
    pub fn set_channel_cache_ttl(&mut self, provider_id: &str, cache_ttl_secs: u64) -> usize {
        let mut updated = 0;
        for entry in &mut self.entries {
            if entry.provider_id.as_str() == provider_id {
                entry.capabilities.cache_ttl_secs = cache_ttl_secs;
                updated += 1;
            }
        }
        updated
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

    /// 返回指定供应商登记的线上传输模型列表（AGY 会展开变体；Claude 排除仅补充的已知模型）。
    pub fn provider_wire_models(&self, provider_id: &str) -> Vec<String> {
        let mut out = Vec::new();
        for entry in self.entries.iter().filter(|e| e.provider_id.as_str() == provider_id) {
            if provider_id == "claude-bridge" && CLAUDE_KNOWN_AVAILABLE.contains(&entry.model_id.as_str()) {
                continue;
            }
            if provider_id == "agy" && entry.model_id == "gemini-4-carbon" {
                continue;
            }
            if provider_id == "deepseek"
                && matches!(entry.model_id.as_str(), "ds4.1f" | "ds4.1-flash" | "deepseek-chat" | "deepseek-reasoner")
            {
                continue;
            }
            if !entry.effort_variants.is_empty() {
                for wire in entry.effort_variants.values() {
                    if !out.contains(wire) {
                        out.push(wire.clone());
                    }
                }
            } else if !out.contains(&entry.model_id) {
                out.push(entry.model_id.clone());
            }
        }
        out
    }

    /// 折叠并合并供应商的模型列表与动态拉取能力（`Dynamic` 层覆盖 `Builtin`）。
    /// Fold `-off/-low/-medium/-high/-xhigh` variants and merge dynamic provider discovery data.
    pub fn register_or_fold_provider_models(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        models: &[String],
        dynamic_caps: &BTreeMap<String, DynamicModelCapabilities>,
        channel_ttl_override: Option<u64>,
    ) {
        #[derive(Default)]
        struct Grouped {
            variants: BTreeMap<ThinkingLevel, String>,
            raw_ids: Vec<String>,
        }
        let mut candidate_groups: BTreeMap<String, Grouped> = BTreeMap::new();
        let mut plain_ids: Vec<String> = Vec::new();
        for raw in models {
            if raw.trim().is_empty() {
                continue;
            }
            if let Some((base, level)) = split_effort_variant(raw) {
                let g = candidate_groups.entry(base.to_owned()).or_default();
                g.variants.insert(level, raw.clone());
                g.raw_ids.push(raw.clone());
            } else if !plain_ids.contains(raw) {
                plain_ids.push(raw.clone());
            }
        }
        for raw in dynamic_caps.keys() {
            if raw.trim().is_empty() {
                continue;
            }
            if let Some((base, level)) = split_effort_variant(raw) {
                let g = candidate_groups.entry(base.to_owned()).or_default();
                g.variants.entry(level).or_insert_with(|| raw.clone());
                if !g.raw_ids.contains(raw) {
                    g.raw_ids.push(raw.clone());
                }
            } else if !plain_ids.contains(raw) {
                plain_ids.push(raw.clone());
            }
        }
        let mut grouped: BTreeMap<String, Grouped> = BTreeMap::new();
        for id in plain_ids {
            grouped.entry(id.clone()).or_default().raw_ids.push(id);
        }
        for (base, g) in candidate_groups {
            if should_fold_variants(provider_kind, &g.variants) {
                let target = grouped.entry(base).or_default();
                target.variants.extend(g.variants);
                for raw in g.raw_ids {
                    if !target.raw_ids.contains(&raw) {
                        target.raw_ids.push(raw);
                    }
                }
            } else {
                for raw in g.raw_ids {
                    grouped.entry(raw.clone()).or_default().raw_ids.push(raw);
                }
            }
        }

        for (base_id, group) in grouped {
            // 优先查找已有的同 provider/model，否则按协议族克隆默认模板或新建动态条目
            let mut output_defaulted = false;
            let mut entry = if let Some(existing) =
                self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == base_id).cloned()
            {
                output_defaulted = self.output_defaults.defaulted.contains(&(provider_id.to_owned(), base_id.clone()));
                existing
            } else if let Some(template) = self.resolve(provider_id, provider_kind, &base_id).cloned() {
                let mut cloned = template;
                cloned.provider_id = ProviderId::new(provider_id);
                cloned.model_id = base_id.clone();
                cloned.alias = format!("{provider_id}/{base_id}");
                cloned.source = ModelCapabilitySource::Builtin;
                // Metadata can be inherited across providers; advertised wire IDs cannot.
                cloned.effort_variants.clear();
                cloned.variant_context_windows.clear();
                cloned
            } else {
                output_defaulted = true;
                default_entry_for_kind(
                    provider_id,
                    provider_kind,
                    &base_id,
                    channel_ttl_override,
                    self.default_max_output_tokens(),
                )
            };

            // 合并变体折叠结果
            if !group.variants.is_empty() {
                // 若动态发现了变体，以发现到的变体集合为准（但保留已有的非空扩展信息）
                let mut levels = dedupe_sorted_levels(group.variants.keys().copied());
                if levels.is_empty() {
                    levels = entry.supported_thinking_levels.clone();
                }
                entry.effort_variants = group.variants.clone();
                entry.supported_thinking_levels = levels;
                entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
            }

            for wire in entry.effort_variants.values() {
                if let Some(window) = dynamic_caps.get(wire).and_then(|cap| cap.context_window).filter(|&n| n > 0) {
                    entry.variant_context_windows.insert(wire.clone(), window);
                }
            }

            // 查找针对 base_id 或任一原始变体 ID 的动态元数据
            let dyn_patch = dynamic_caps
                .get(&base_id)
                .cloned()
                .or_else(|| group.raw_ids.iter().find_map(|r| dynamic_caps.get(r).cloned()));
            if let Some(patch) = dyn_patch {
                let mut touched = false;
                if let Some(name) = patch.display_name.filter(|s| !s.trim().is_empty()) {
                    entry.display_name = name;
                    touched = true;
                }
                if let Some(cw) = patch.context_window.filter(|&w| w > 0) {
                    entry.context_window = cw;
                    touched = true;
                }
                if let Some(mot) = patch.max_output_tokens.filter(|&m| m > 0) {
                    entry.max_output_tokens = mot;
                    output_defaulted = false;
                    touched = true;
                }
                if let Some(levels) = patch.supported_thinking_levels.filter(|l| !l.is_empty()) {
                    let levels = entry.routable_levels(levels);
                    if !levels.is_empty() {
                        entry.supported_thinking_levels = levels;
                    }
                    entry.default_thinking =
                        default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
                    touched = true;
                }
                if let Some(dt) = patch.default_thinking {
                    if entry.supported_thinking_levels.contains(&dt) {
                        entry.default_thinking = dt;
                    }
                    touched = true;
                }
                if let Some(vis) = patch.supports_vision {
                    entry.capabilities.supports_vision = vis;
                    touched = true;
                }
                if let Some(prices) = patch.prices.filter(|p| p.valid()) {
                    entry.prices = Some(prices);
                    touched = true;
                }
                if let Some(ttl) = patch.default_cache_ttl_secs {
                    entry.capabilities.cache_ttl_secs = ttl;
                    touched = true;
                }
                if touched && entry.source == ModelCapabilitySource::Builtin {
                    entry.source = ModelCapabilitySource::Dynamic;
                }
            } else if self.entries.iter().all(|e| !(e.provider_id.as_str() == provider_id && e.model_id == base_id)) {
                entry.source = ModelCapabilitySource::Dynamic;
            }

            if let Some(ttl) = channel_ttl_override {
                entry.capabilities.cache_ttl_secs = ttl;
            }
            let key = (provider_id.to_owned(), entry.model_id.clone());
            if output_defaulted {
                self.output_defaults.defaulted.insert(key);
            } else {
                self.output_defaults.defaulted.remove(&key);
            }
            self.register(entry);
        }
    }

    /// 应用本地覆盖（优先级最高：Override > Dynamic > Builtin）。
    pub fn apply_override(
        &mut self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        patch: &ModelCapabilityOverride,
    ) {
        let base_id = self.get(provider_id, model_id).map_or_else(|| model_id.to_owned(), |e| e.model_id.clone());
        let base_id = base_id.as_str();
        let mut output_defaulted =
            self.output_defaults.defaulted.contains(&(provider_id.to_owned(), base_id.to_owned()));
        let mut entry = if let Some(existing) =
            self.entries.iter().find(|e| e.provider_id.as_str() == provider_id && e.model_id == base_id).cloned()
        {
            existing
        } else if let Some(template) = self.resolve(provider_id, provider_kind, base_id).cloned() {
            let mut cloned = template;
            cloned.provider_id = ProviderId::new(provider_id);
            cloned.model_id = base_id.to_owned();
            cloned.alias = format!("{provider_id}/{base_id}");
            cloned.effort_variants.clear();
            cloned.variant_context_windows.clear();
            cloned
        } else {
            output_defaulted = true;
            default_entry_for_kind(provider_id, provider_kind, base_id, None, self.default_max_output_tokens())
        };

        if let Some(name) = patch.display_name.as_ref().filter(|s| !s.trim().is_empty()) {
            entry.display_name = name.clone();
        }
        if let Some(cw) = patch.context_window.filter(|&w| w > 0) {
            entry.context_window = cw;
            for wire in entry.effort_variants.values() {
                entry.variant_context_windows.insert(wire.clone(), cw);
            }
        }
        if let Some(mot) = patch.max_output_tokens.filter(|&m| m > 0) {
            entry.max_output_tokens = mot;
            output_defaulted = false;
        }
        if let Some(levels) = patch.supported_thinking_levels.as_ref().filter(|l| !l.is_empty()) {
            let levels = entry.routable_levels(levels.iter().copied());
            if !levels.is_empty() {
                entry.supported_thinking_levels = levels;
            }
            entry.default_thinking = default_thinking_for(&entry.supported_thinking_levels, entry.default_thinking);
        }
        if let Some(dt) = patch.default_thinking.filter(|dt| entry.supported_thinking_levels.contains(dt)) {
            entry.default_thinking = dt;
        }
        if let Some(vis) = patch.supports_vision {
            entry.capabilities.supports_vision = vis;
        }
        if let Some(prices) = patch.prices.as_ref().filter(|p| p.valid()) {
            entry.prices = Some(prices.clone());
        }
        if let Some(ttl) = patch.default_cache_ttl_secs {
            entry.capabilities.cache_ttl_secs = ttl;
        }
        entry.source = ModelCapabilitySource::Override;
        let key = (provider_id.to_owned(), entry.model_id.clone());
        if output_defaulted {
            self.output_defaults.defaulted.insert(key);
        } else {
            self.output_defaults.defaulted.remove(&key);
        }
        self.register(entry);
    }

    /// 请求时将折叠模型 + 思考档位展开为实际发送给供应商的模型名。
    pub fn expand_model(
        &self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        thinking: ThinkingLevel,
    ) -> String {
        if let Some(entry) = self.get(provider_id, model_id) {
            if !entry.effort_variants.is_empty() {
                // For non-AGY providers, old selections that already name a wire model
                // retain that exact ID. AGY has historically used the requested effort.
                if provider_kind != "agy" && entry.effort_variants.values().any(|id| id == model_id) {
                    return model_id.to_owned();
                }
                return entry
                    .effort_variants
                    .get(&thinking)
                    .or_else(|| match thinking {
                        ThinkingLevel::Max => [
                            ThinkingLevel::XHigh,
                            ThinkingLevel::High,
                            ThinkingLevel::Medium,
                            ThinkingLevel::Low,
                            ThinkingLevel::Off,
                        ]
                        .iter()
                        .find_map(|level| entry.effort_variants.get(level)),
                        ThinkingLevel::XHigh => entry.effort_variants.get(&ThinkingLevel::Max),
                        _ => None,
                    })
                    .or_else(|| entry.effort_variants.get(&entry.default_thinking))
                    .or_else(|| entry.effort_variants.values().next())
                    .expect("non-empty variants")
                    .clone();
            }
            if matches!(provider_kind, "claude" | "claude-bridge") {
                return entry.model_id.clone();
            }
        } else if matches!(provider_kind, "claude" | "claude-bridge") {
            return self.normalize_claude_model(model_id);
        }
        model_id.to_owned()
    }

    /// Retain the old AGY per-wire capacity setting without changing sibling variants.
    pub fn apply_wire_context_window(&mut self, provider: &str, wire: &str, window: u64) {
        if window == 0 {
            return;
        }
        if let Some(mut entry) = self.get(provider, wire).cloned() {
            if entry.model_id == wire {
                entry.context_window = window;
            } else {
                entry.variant_context_windows.insert(wire.to_owned(), window);
            }
            entry.source = ModelCapabilitySource::Override;
            self.register(entry);
        }
    }

    /// 查询上下文窗口（支持 Override > variant_context_windows > entry.context_window）。
    pub fn context_window_for(&self, provider_id: &str, provider_kind: &str, model_id: &str) -> Option<u64> {
        let entry = self.resolve(provider_id, provider_kind, model_id)?;
        if let Some(&vw) = entry.variant_context_windows.get(model_id) {
            return Some(vw);
        }
        if provider_kind == "agy" && entry.effort_variants.values().any(|wire| wire == model_id) {
            return Some(256_000);
        }
        (entry.context_window > 0).then_some(entry.context_window)
    }

    /// AGY 线上传输模型名上下文窗口查询（兼容原有 `model_context_window` 语义）。
    pub fn agy_wire_context_window(&self, wire_model: &str) -> u64 {
        if let Some(entry) = self.get("agy", wire_model) {
            if let Some(&vw) = entry.variant_context_windows.get(wire_model) {
                return vw;
            }
            if split_effort_variant(wire_model).is_none() {
                return entry.context_window;
            }
            return 256_000;
        }
        256_000
    }
}

fn openai_capability_rows(
    model_id: &str,
    short_alias: Option<&str>,
    on_moyuu: bool,
    context_window: u64,
    max_output_tokens: u64,
    reasoning_mode: OpenAiReasoningMode,
    ttl: u64,
) -> Vec<ModelCapabilityEntry> {
    let mode = ProviderThinkingMode::OpenAi(reasoning_mode);
    let supported = levels_from_thinking_mode(mode);
    let default_thinking = default_thinking_for(&supported, ThinkingLevel::Medium);
    let mut caps = RequestCapabilities::native_api(ttl);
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

fn default_entry_for_kind(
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

/// 校验并返回 OpenAI 模型的 `reasoning.effort` / `reasoning_effort` 字符串值。
/// Validate and map OpenAI `ThinkingLevel` according to `OpenAiReasoningMode`.
pub fn resolve_openai_reasoning_effort(
    model_id: &str,
    mode: OpenAiReasoningMode,
    level: ThinkingLevel,
) -> Result<Option<&'static str>, ProviderError> {
    match mode {
        OpenAiReasoningMode::None => match level {
            ThinkingLevel::Off | ThinkingLevel::Max => Ok(None),
            other => Err(ProviderError::CapabilityUnsupported {
                capability: format!("reasoning={other:?} on non-reasoning model {model_id}"),
            }),
        },
        OpenAiReasoningMode::Efforts { allow_none, allow_xhigh, allow_max } => match level {
            ThinkingLevel::Off => {
                if allow_none {
                    Ok(Some("none"))
                } else {
                    Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=off on reasoning-only model {model_id}"),
                    })
                }
            }
            ThinkingLevel::Low => Ok(Some("low")),
            ThinkingLevel::Medium => Ok(Some("medium")),
            ThinkingLevel::High => Ok(Some("high")),
            ThinkingLevel::Persistent => Err(ProviderError::CapabilityUnsupported {
                capability: "native ChatGPT 6.3 Persistent is not a standard effort".into(),
            }),
            ThinkingLevel::Max => Ok(Some(if allow_max {
                "max"
            } else if allow_xhigh {
                "xhigh"
            } else {
                "high"
            })),
            ThinkingLevel::XHigh => {
                if allow_xhigh {
                    Ok(Some("xhigh"))
                } else if allow_max {
                    Ok(Some("max"))
                } else {
                    Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=xhigh on model {model_id}"),
                    })
                }
            }
        },
    }
}

/// Map Max to the highest advertised level, preserving the old XHigh spelling for
/// providers that previously exposed a wire-only Max as XHigh.
pub fn advertised_upper_effort(levels: &[ThinkingLevel], requested: ThinkingLevel) -> Option<ThinkingLevel> {
    matches!(requested, ThinkingLevel::XHigh | ThinkingLevel::Max).then(|| closest_level(levels, requested)).flatten()
}

/// The level out of `levels` that comes closest to `requested`: a lower one before a higher one, and no thinking only
/// when nothing else is left. The two highest levels stand for each other.
fn closest_level(levels: &[ThinkingLevel], requested: ThinkingLevel) -> Option<ThinkingLevel> {
    use ThinkingLevel::{High, Low, Max, Medium, Off, Persistent, XHigh};
    let candidates = match requested {
        Off => [Off, Low, Medium, High, XHigh, Max],
        Low => [Low, Medium, High, XHigh, Max, Off],
        Medium => [Medium, Low, High, XHigh, Max, Off],
        High => [High, Medium, Low, XHigh, Max, Off],
        XHigh => [XHigh, Max, High, Medium, Low, Off],
        Max | Persistent => [Max, XHigh, High, Medium, Low, Off],
    };
    candidates.into_iter().find(|level| levels.contains(level))
}

/// Thinking tokens per level, for Claude models that think on a budget instead of an effort.
pub(crate) fn claude_thinking_budget(level: ThinkingLevel) -> u64 {
    match level {
        ThinkingLevel::Off => 0,
        ThinkingLevel::Low => 1_024,
        ThinkingLevel::Medium => 4_096,
        ThinkingLevel::High => 8_192,
        ThinkingLevel::XHigh | ThinkingLevel::Max | ThinkingLevel::Persistent => 16_384,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn deepseek_models_keep_vision_on_every_kind() {
        for kind in ["anthropic", "responses", "chatgpt", "chat_completions", "deepseek"] {
            let e = default_entry_for_kind("p", kind, "deepseek-v4", None, DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS);
            assert!(e.supports_vision(), "{kind}");
        }
    }
    use super::*;

    #[test]
    fn the_closest_level_is_a_lower_one_before_a_higher_one_and_off_comes_last() {
        use ThinkingLevel::{High, Low, Max, Medium, Off, XHigh};
        for (levels, requested, expected) in [
            (&[Off, Low, High][..], Medium, Some(Low)),
            (&[Medium, High], Low, Some(Medium)),
            (&[Off, High], Low, Some(High)),
            (&[Low, Max], XHigh, Some(Max)),
            (&[Low, XHigh], Max, Some(XHigh)),
            (&[Low, High], Off, Some(Low)),
            (&[Off], Max, Some(Off)),
            (&[], High, None),
        ] {
            assert_eq!(closest_level(levels, requested), expected, "{requested:?} out of {levels:?}");
        }
        assert_eq!(advertised_upper_effort(&[Off, Low], Medium), None, "only the two highest levels are mapped here");
    }

    #[test]
    fn effort_variant_folding_and_expansion_roundtrip() {
        let mut table = CapabilityTable::default();
        table.register_or_fold_provider_models(
            "custom",
            "responses",
            &["gemini-4-argon-low".into(), "gemini-4-argon-medium".into(), "gemini-4-argon-high".into()],
            &BTreeMap::new(),
            None,
        );
        let entry = table.get("custom", "gemini-4-argon").unwrap();
        assert_eq!(entry.model_id, "gemini-4-argon");
        assert_eq!(
            entry.supported_thinking_levels,
            vec![ThinkingLevel::Low, ThinkingLevel::Medium, ThinkingLevel::High]
        );
        assert_eq!(
            table.expand_model("custom", "responses", "gemini-4-argon", ThinkingLevel::Low),
            "gemini-4-argon-low"
        );
        assert_eq!(
            table.expand_model("custom", "responses", "gemini-4-argon", ThinkingLevel::High),
            "gemini-4-argon-high"
        );
        assert!(table.get("agy", "gemini-4-argon").is_none());
        assert_eq!(
            table.expand_model("agy", "agy", "gemini-4-hydrogen", ThinkingLevel::Medium),
            "gemini-4-hydrogen-medium"
        );
    }

    #[test]
    fn expansion_never_synthesizes_an_unadvertised_variant() {
        use ThinkingLevel::*;
        let mut table = CapabilityTable::default();
        table.register_or_fold_provider_models(
            "other",
            "responses",
            &["demo-low".into(), "demo-high".into(), "standalone-high".into()],
            &BTreeMap::new(),
            None,
        );
        assert_eq!(table.expand_model("other", "responses", "demo", High), "demo-high");
        assert_eq!(table.expand_model("other", "responses", "demo", Off), "demo-low");
        assert_eq!(table.expand_model("other", "responses", "demo-high", Low), "demo-high");
        assert_eq!(table.expand_model("other", "responses", "standalone-high", Low), "standalone-high");
        assert!(table.get("other", "demo-medium").is_none());
        assert_eq!(table.expand_model("agy", "agy", "gemini-4-hydrogen", XHigh), "gemini-4-hydrogen-high");
        assert_eq!(table.expand_model("agy", "agy", "gemini-4-hydrogen", Max), "gemini-4-hydrogen-high");
        table.register_or_fold_provider_models(
            "agy",
            "agy",
            &["gemini-demo-high".into(), "gemini-demo-xhigh".into()],
            &BTreeMap::new(),
            None,
        );
        assert_eq!(table.expand_model("agy", "agy", "gemini-demo", Max), "gemini-demo-xhigh");
        assert_eq!(table.expand_model("agy", "agy", "unlisted", High), "unlisted");
        table.apply_wire_context_window("agy", "gemini-4-hydrogen-high", 400_000);
        assert_eq!(table.context_window_for("agy", "agy", "gemini-4-hydrogen-high"), Some(400_000));
        assert_eq!(table.context_window_for("agy", "agy", "gemini-4-hydrogen-medium"), Some(256_000));
        table.apply_override(
            "agy",
            "agy",
            "gemini-4-hydrogen",
            &ModelCapabilityOverride {
                supported_thinking_levels: Some(vec![Low, XHigh]),
                default_thinking: Some(XHigh),
                ..Default::default()
            },
        );
        let row = table.get("agy", "gemini-4-hydrogen").unwrap();
        assert_eq!(row.supported_thinking_levels, vec![Low]);
        assert_eq!(row.default_thinking, Low);
    }

    #[test]
    fn override_precedence_beats_dynamic_which_beats_builtin() {
        let mut table = CapabilityTable::default();
        assert_eq!(table.get("openai", "gpt-6.1-sol").unwrap().source, ModelCapabilitySource::Builtin);
        assert_eq!(table.get("openai", "gpt-6.1-sol").unwrap().context_window, 256_000);

        let mut dyn_map = BTreeMap::new();
        dyn_map.insert(
            "gpt-6.1-sol".to_owned(),
            DynamicModelCapabilities {
                display_name: Some("GPT-6.1 Sol Live".into()),
                context_window: Some(400_000),
                supports_vision: Some(false),
                default_cache_ttl_secs: Some(600),
                ..Default::default()
            },
        );
        table.register_or_fold_provider_models("openai", "responses", &["gpt-6.1-sol".into()], &dyn_map, None);
        let after_dyn = table.get("openai", "gpt-6.1-sol").unwrap();
        assert_eq!(after_dyn.source, ModelCapabilitySource::Dynamic);
        assert_eq!(after_dyn.context_window, 400_000);
        assert_eq!(after_dyn.display_name, "GPT-6.1 Sol Live");
        assert!(!after_dyn.supports_vision());
        assert_eq!(after_dyn.default_cache_ttl_secs(), 600);

        table.apply_override(
            "openai",
            "responses",
            "gpt-6.1-sol",
            &ModelCapabilityOverride {
                context_window: Some(1_024_000),
                supports_vision: Some(true),
                default_cache_ttl_secs: Some(3600),
                prices: Some(TokenPrices::from_io(2.0, 8.0)),
                ..Default::default()
            },
        );
        let after_ovr = table.get("openai", "gpt-6.1-sol").unwrap();
        assert_eq!(after_ovr.source, ModelCapabilitySource::Override);
        assert_eq!(after_ovr.context_window, 1_024_000);
        assert_eq!(after_ovr.display_name, "GPT-6.1 Sol Live");
        assert!(after_ovr.supports_vision());
        assert_eq!(after_ovr.default_cache_ttl_secs(), 3600);
        assert_eq!(after_ovr.prices.as_ref().unwrap().input, 2.0);
    }

    #[test]
    fn changing_one_builtin_id_updates_openai_moyuu_and_wire_lists() {
        let mut table = CapabilityTable {
            output_defaults: OutputDefaults::default(),
            entries: openai_capability_rows(
                "gpt-6.2-sol",
                None,
                true,
                384_000,
                32_768,
                OpenAiReasoningMode::Efforts { allow_none: true, allow_xhigh: true, allow_max: true },
                900,
            ),
        };
        for provider in ["openai", "moyuu"] {
            assert_eq!(table.provider_wire_models(provider), ["gpt-6.2-sol"]);
            let id = table.provider_wire_models(provider).pop().unwrap();
            let cap = table.get(provider, &id).unwrap();
            assert_eq!(cap.alias, format!("{provider}/gpt-6.2-sol"));
            assert_eq!(cap.display_name, "GPT-6.2 Sol");
            assert_eq!(cap.context_window, 384_000);
            assert_eq!(cap.default_cache_ttl_secs(), 900);
            assert!(cap.supported_thinking_levels.contains(&ThinkingLevel::XHigh));
            assert!(cap.supports_vision());
        }
        let ids = table.provider_wire_models("moyuu");
        table.register_or_fold_provider_models("moyuu", "responses", &ids, &BTreeMap::new(), None);
        assert_eq!(table.expand_model("moyuu", "responses", &ids[0], ThinkingLevel::High), ids[0]);
    }

    #[test]
    fn builtin_table_is_single_source_for_wire_models_and_prices() {
        let table = CapabilityTable::default();
        let moyuu_models = table.provider_wire_models("moyuu");
        assert!(moyuu_models.contains(&"gpt-6.1-sol".to_owned()));
        assert_eq!(table.default_prices().get("claude-bridge/claude-haiku-5-5").unwrap().input, 1.0);
        assert_eq!(table.normalize_claude_model("haiku"), "claude-haiku-5-5");
    }

    #[test]
    fn claude_physical_windows_and_output_limits_match_official_spec() {
        let table = CapabilityTable::default();
        for model in [
            "claude-fable-5-2",
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-haiku-5-5",
        ] {
            assert_eq!(
                table.context_window_for("claude-bridge", "claude-bridge", model),
                Some(1_000_000),
                "expected 1M context_window for {model}"
            );
            assert_eq!(
                table.context_window_for("anthropic", "anthropic", model),
                Some(1_000_000),
                "expected 1M context_window via anthropic for {model}"
            );
        }
        assert_eq!(table.context_window_for("claude-bridge", "claude-bridge", "claude-haiku-4-5"), Some(200_000));
        assert_eq!(table.context_window_for("anthropic", "anthropic", "claude-haiku-4-5"), Some(200_000));

        for model in [
            "claude-fable-5-2",
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-opus-5-6",
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-sonnet-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
        ] {
            let entry = table.resolve("claude-bridge", "claude-bridge", model).unwrap();
            assert_eq!(entry.max_output_tokens, 128_000, "expected 128K max_output_tokens for {model}");
        }

        for (alias, canonical) in [
            ("fable", "claude-fable-5-2"),
            ("opus", "claude-opus-5-6"),
            ("sonnet", "claude-sonnet-5-6"),
            ("haiku", "claude-haiku-5-5"),
        ] {
            assert_eq!(table.normalize_claude_model(alias), canonical);
            assert_eq!(table.context_window_for("claude-bridge", "claude-bridge", alias), Some(1_000_000));
            let entry = table.resolve("anthropic", "anthropic", alias).unwrap();
            assert_eq!(entry.model_id, canonical);
            assert_eq!(entry.context_window, 1_000_000);
            assert_eq!(entry.max_output_tokens, 128_000);
        }
    }

    fn unknown_table(default: Option<u64>) -> CapabilityTable {
        let mut table = CapabilityTable::default();
        if let Some(n) = default {
            table.set_default_max_output_tokens(n);
        }
        table.register_or_fold_provider_models(
            "custom",
            "chat_completions",
            &["@preset/dsk".into()],
            &BTreeMap::new(),
            None,
        );
        table
    }

    #[test]
    fn unknown_model_gets_128k_output_default() {
        let table = unknown_table(None);
        let cap = table.get("custom", "@preset/dsk").unwrap();
        assert_eq!(cap.max_output_tokens, 131_072);
        assert!(table.max_output_is_default("custom", "@preset/dsk"));
    }

    #[test]
    fn global_output_default_change_takes_effect() {
        let table = unknown_table(Some(65_536));
        assert_eq!(table.get("custom", "@preset/dsk").unwrap().max_output_tokens, 65_536);
        assert_eq!(table.default_max_output_tokens(), 65_536);
    }

    #[test]
    fn per_model_override_beats_global_default() {
        let mut table = unknown_table(Some(65_536));
        table.apply_override(
            "custom",
            "chat_completions",
            "@preset/dsk",
            &ModelCapabilityOverride { max_output_tokens: Some(32_000), ..Default::default() },
        );
        assert_eq!(table.get("custom", "@preset/dsk").unwrap().max_output_tokens, 32_000);
        assert!(!table.max_output_is_default("custom", "@preset/dsk"));
    }

    #[test]
    fn known_and_dynamic_models_ignore_global_default() {
        let mut table = CapabilityTable::default();
        table.set_default_max_output_tokens(999_999);
        let known = table.entries().iter().find(|e| e.provider_id.as_str() == "openai").cloned();
        let mut dynamic = BTreeMap::new();
        dynamic.insert(
            "dyn-model".to_owned(),
            DynamicModelCapabilities { max_output_tokens: Some(4_096), ..Default::default() },
        );
        table.register_or_fold_provider_models("custom", "chat_completions", &["dyn-model".into()], &dynamic, None);
        assert_eq!(table.get("custom", "dyn-model").unwrap().max_output_tokens, 4_096);
        assert!(!table.max_output_is_default("custom", "dyn-model"));
        if let Some(k) = known {
            let cap = table.get("openai", &k.model_id).unwrap();
            assert_eq!(cap.max_output_tokens, k.max_output_tokens);
            assert!(!table.max_output_is_default("openai", &k.model_id));
        }
    }
}

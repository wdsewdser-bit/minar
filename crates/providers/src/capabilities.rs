//! 模型与通道能力表（SPEC 3.2、W07）。
//! Model and per-channel capability table (SPEC 3.2, W07).
//! 
//! 关键约束 / Key invariants:
//! - Anthropic 原生 API 登记模型：`claude-fable-5-2`、`claude-opus-5-5`、`claude-sonnet-5-5`、`claude-haiku-5-5`。
//! - `cache_ttl_secs` 为每通道属性（API 取供应商默认如 300s，可配置）。
//! - `Opus` / `Fable` 的切思考能力（`lossless_thinking_switch`）未验证，按 `false` 处理。
//! - 按模型登记官方 thinking/reasoning 协议模式与档位支持范围，拒绝不支持的设置。

use harness_types::{
    ProviderError, ProviderId, QuotaBucketId, RequestCapabilities, ThinkingLevel,
    ThinkingTextAvailability,
};
use serde::{Deserialize, Serialize};

/// 默认原生 API 缓存有效期（秒）/ Default native API cache TTL in seconds (Anthropic 5m = 300s).
pub const DEFAULT_NATIVE_CACHE_TTL_SECS: u64 = 300;

/// DeepSeek 每日免费池显式模型白名单 / Explicit allowlist of DeepSeek free-daily pool model IDs.
pub const DEEPSEEK_FREE_POOL_MODELS: &[&str] = &["ds4.1f", "ds4.1-flash"];

/// Anthropic 模型思考参数协议族 / Anthropic model thinking protocol family.
/// Anthropic 模型关闭思考（`ThinkingLevel::Off`）时的协议行为 / Anthropic behavior when thinking is Off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicOffBehavior {
    /// 不允许关闭（返回 `CapabilityUnsupported`）/ Cannot disable thinking.
    Unsupported,
    /// 发送 `thinking: {"type": "disabled"}` / Emit `{"type": "disabled"}`.
    Disabled,
    /// 发送 `thinking: {"type": "between_tools"}`（不带其它字段）/ Emit `{"type": "between_tools"}` only.
    BetweenTools,
}

/// Anthropic Adaptive 模型允许的最高 effort 档位 / Maximum supported wire effort for Anthropic Adaptive models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicMaxEffort {
    /// 最高允许到 `high`（`sonnet` / `haiku`）/ Capped at `high`.
    High,
    /// 支持 `xhigh` / `max`（`opus` / `fable`）/ Supports up to `max`.
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnthropicThinkingMode {
    /// 自适应思考（`thinking: {type: adaptive}` + `output_config: {effort}`）。
    /// Adaptive thinking (`thinking: {type: adaptive}` + `output_config: {effort}`).
    Adaptive {
        off_behavior: AnthropicOffBehavior,
        max_effort: AnthropicMaxEffort,
    },
    /// 传统显式预算模式（`thinking: {type: enabled, budget_tokens}`，仅供旧款自定义模型）。
    /// Legacy explicit token-budget mode (`thinking: {type: enabled, budget_tokens}`).
    Budgeted { allow_disabled: bool },
    /// 不支持思考模式（仅允许 `ThinkingLevel::Off`）/ Thinking unsupported.
    None,
}

/// OpenAI 推理能力档位支持 / OpenAI reasoning effort capability profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OpenAiReasoningMode {
    /// 支持显式 `effort`（`none` / `low` / `medium` / `high` / 可选 `xhigh`）。
    /// Explicit `effort` support (`none` when `allow_none`, `xhigh` when `allow_xhigh`).
    Efforts { allow_none: bool, allow_xhigh: bool },
    /// 非推理模型（仅允许 `ThinkingLevel::Off`，不传 reasoning 参数）。
    /// Non-reasoning model (only `ThinkingLevel::Off` allowed).
    None,
}

/// DeepSeek 思考能力支持 / DeepSeek thinking capability profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeepSeekThinkingMode {
    /// 支持显式开关 `thinking: {type: enabled | disabled}`（如 ds4.1f / deepseek-chat）。
    Toggleable,
    /// 强制开启思考，不允许 `ThinkingLevel::Off`（如 deepseek-reasoner）。
    AlwaysOn,
}

/// 供应商侧思维档位协议描述 / Provider-specific thinking/reasoning mode descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "family", rename_all = "snake_case")]
pub enum ProviderThinkingMode {
    Anthropic(AnthropicThinkingMode),
    OpenAi(OpenAiReasoningMode),
    DeepSeek(DeepSeekThinkingMode),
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

/// 单个模型在能力表中的登记项 / Registered model entry in the capability table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilityEntry {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub alias: String,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub default_quota_bucket_id: QuotaBucketId,
    pub capabilities: RequestCapabilities,
    pub thinking_mode: ProviderThinkingMode,
}

/// 供应商与模型能力表 / Registry of provider/model capabilities and channel cache TTLs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityTable {
    entries: Vec<ModelCapabilityEntry>,
}

impl Default for CapabilityTable {
    fn default() -> Self {
        Self::new(ChannelTtlConfig::default())
    }
}

impl CapabilityTable {
    /// 按每通道缓存 TTL 配置构建默认原生 API 能力表。
    /// Construct the default native API capability table with per-channel cache TTL settings.
    pub fn new(ttl: ChannelTtlConfig) -> Self {
        let mut entries = Vec::new();

        // Anthropic 原生 API 模型（5.x/5.2/5.5 新代模型采用 adaptive + output_config.effort）
        // Opus / Fable 切思考能力未验证，lossless_thinking_switch 按 false 处理。
        let anthropic_models = [
            (
                "claude-fable-5-2",
                "claude/fable",
                200_000_u64,
                64_000_u64,
                AnthropicThinkingMode::Adaptive {
                    off_behavior: AnthropicOffBehavior::Unsupported,
                    max_effort: AnthropicMaxEffort::Max,
                },
            ),
            (
                "claude-opus-5-5",
                "claude/opus",
                200_000_u64,
                32_000_u64,
                AnthropicThinkingMode::Adaptive {
                    off_behavior: AnthropicOffBehavior::Unsupported,
                    max_effort: AnthropicMaxEffort::Max,
                },
            ),
            (
                "claude-sonnet-5-5",
                "claude/sonnet",
                200_000_u64,
                64_000_u64,
                AnthropicThinkingMode::Adaptive {
                    off_behavior: AnthropicOffBehavior::BetweenTools,
                    max_effort: AnthropicMaxEffort::High,
                },
            ),
            (
                "claude-haiku-5-5",
                "claude/haiku",
                200_000_u64,
                16_384_u64,
                AnthropicThinkingMode::Adaptive {
                    off_behavior: AnthropicOffBehavior::Disabled,
                    max_effort: AnthropicMaxEffort::High,
                },
            ),
        ];

        for (model_id, alias, context_window, max_output_tokens, thinking_mode) in anthropic_models {
            let mut caps = RequestCapabilities::native_api(ttl.anthropic_cache_ttl_secs);
            caps.lossless_thinking_switch = false;
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("anthropic"),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                context_window,
                max_output_tokens,
                default_quota_bucket_id: QuotaBucketId::new("anthropic:api"),
                capabilities: caps,
                thinking_mode: ProviderThinkingMode::Anthropic(thinking_mode),
            });
        }

        // OpenAI 原生 API 模型 / OpenAI native API models.
        let openai_models = [
            (
                "gpt-6-astra",
                "openai/astra",
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts {
                    allow_none: true,
                    allow_xhigh: true,
                },
            ),
            (
                "gpt-6-sol",
                "openai/sol",
                256_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts {
                    allow_none: true,
                    allow_xhigh: true,
                },
            ),
            (
                "gpt-5",
                "openai/gpt-5",
                200_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts {
                    allow_none: false,
                    allow_xhigh: false,
                },
            ),
            (
                "gpt-5-mini",
                "openai/gpt-5-mini",
                200_000_u64,
                16_384_u64,
                OpenAiReasoningMode::Efforts {
                    allow_none: false,
                    allow_xhigh: false,
                },
            ),
            (
                "o3",
                "openai/o3",
                200_000_u64,
                32_768_u64,
                OpenAiReasoningMode::Efforts {
                    allow_none: false,
                    allow_xhigh: false,
                },
            ),
            (
                "gpt-4.1",
                "openai/gpt-4.1",
                1_000_000_u64,
                32_768_u64,
                OpenAiReasoningMode::None,
            ),
        ];
        for (model_id, alias, context_window, max_output_tokens, reasoning_mode) in openai_models {
            let mut caps = RequestCapabilities::native_api(ttl.openai_cache_ttl_secs);
            caps.supports_explicit_cache_breakpoints = false;
            caps.reports_cache_write = false;
            caps.lossless_thinking_switch = false;
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("openai"),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                context_window,
                max_output_tokens,
                default_quota_bucket_id: QuotaBucketId::new("openai:api"),
                capabilities: caps,
                thinking_mode: ProviderThinkingMode::OpenAi(reasoning_mode),
            });
        }

        // DeepSeek Chat Completions 兼容模型（显式免费池白名单 ds4.1f / ds4.1-flash）
        // DeepSeek Chat Completions compatible models (explicit free-pool allowlist).
        let deepseek_models = [
            (
                "ds4.1f",
                "deepseek/ds4.1f",
                128_000_u64,
                8_192_u64,
                "deepseek:free_daily",
                DeepSeekThinkingMode::Toggleable,
            ),
            (
                "ds4.1-flash",
                "deepseek/ds4.1-flash",
                128_000_u64,
                8_192_u64,
                "deepseek:free_daily",
                DeepSeekThinkingMode::Toggleable,
            ),
            (
                "deepseek-chat",
                "deepseek/chat",
                128_000_u64,
                8_192_u64,
                "deepseek:api",
                DeepSeekThinkingMode::Toggleable,
            ),
            (
                "deepseek-reasoner",
                "deepseek/reasoner",
                128_000_u64,
                64_000_u64,
                "deepseek:api",
                DeepSeekThinkingMode::AlwaysOn,
            ),
        ];
        for (model_id, alias, context_window, max_output_tokens, bucket, ds_mode) in deepseek_models {
            let mut caps = RequestCapabilities::native_api(ttl.deepseek_cache_ttl_secs);
            caps.supports_vision = false;
            caps.supports_explicit_cache_breakpoints = false;
            caps.reports_cache_write = false;
            caps.lossless_thinking_switch = false;
            caps.thinking_text_available = ThinkingTextAvailability::Always;
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("deepseek"),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                context_window,
                max_output_tokens,
                default_quota_bucket_id: QuotaBucketId::new(bucket),
                capabilities: caps,
                thinking_mode: ProviderThinkingMode::DeepSeek(ds_mode),
            });
        }

        Self { entries }
    }

    /// 按 `provider_id` 与 `model_id` 查询能力项 / Lookup capability entry by provider and model ID.
    pub fn get(&self, provider_id: &str, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries
            .iter()
            .find(|e| e.provider_id.as_str() == provider_id && e.model_id == model_id)
    }

    /// 仅按 `model_id` 查询能力项 / Lookup capability entry by model ID.
    pub fn get_by_model_id(&self, model_id: &str) -> Option<&ModelCapabilityEntry> {
        self.entries.iter().find(|e| e.model_id == model_id)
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

    /// 注册或覆盖一条模型能力项 / Register or replace a model capability entry.
    pub fn register(&mut self, entry: ModelCapabilityEntry) {
        if let Some(existing) = self.entries.iter_mut().find(|e| {
            e.provider_id == entry.provider_id && e.model_id == entry.model_id
        }) {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    /// 返回全部已登记模型能力项 / Return all registered model capability entries.
    pub fn entries(&self) -> &[ModelCapabilityEntry] {
        &self.entries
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
            ThinkingLevel::Off => Ok(None),
            other => Err(ProviderError::CapabilityUnsupported {
                capability: format!("reasoning={other:?} on non-reasoning model {model_id}"),
            }),
        },
        OpenAiReasoningMode::Efforts {
            allow_none,
            allow_xhigh,
        } => match level {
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
            ThinkingLevel::XHigh => {
                if allow_xhigh {
                    Ok(Some("xhigh"))
                } else {
                    Err(ProviderError::CapabilityUnsupported {
                        capability: format!("thinking=xhigh on model {model_id}"),
                    })
                }
            }
        },
    }
}

/// 校验 Anthropic Adaptive 模型的显式 wire `effort` 字符串是否被允许（`sonnet`/`haiku` 仅允许 `<= high`）。
/// Validate explicit Anthropic wire effort string against `AnthropicMaxEffort`.
pub fn validate_anthropic_effort(
    model_id: &str,
    max_effort: AnthropicMaxEffort,
    effort: &str,
) -> Result<(), ProviderError> {
    let allowed = match max_effort {
        AnthropicMaxEffort::High => matches!(effort, "low" | "medium" | "high"),
        AnthropicMaxEffort::Max => matches!(effort, "low" | "medium" | "high" | "xhigh" | "max"),
    };
    if allowed {
        Ok(())
    } else {
        Err(ProviderError::CapabilityUnsupported {
            capability: format!("effort={effort} is not supported by model {model_id}"),
        })
    }
}

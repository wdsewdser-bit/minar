//! 模型与通道能力表（SPEC 3.2、W07）。
//! Model and per-channel capability table (SPEC 3.2, W07).
//!
//! 关键约束 / Key invariants:
//! - Anthropic 原生 API 登记模型：`claude-fable-5-2`、`claude-opus-5-5`、`claude-sonnet-5-5`、`claude-haiku-5-5`。
//! - `cache_ttl_secs` 为每通道属性（API 取供应商默认如 300s，可配置）。
//! - `Opus` / `Fable` 的切思考能力（`lossless_thinking_switch`）未验证，按 `false` 处理。

use harness_types::{ProviderId, QuotaBucketId, RequestCapabilities, ThinkingTextAvailability};
use serde::{Deserialize, Serialize};

/// 默认原生 API 缓存有效期（秒）/ Default native API cache TTL in seconds (Anthropic 5m = 300s).
pub const DEFAULT_NATIVE_CACHE_TTL_SECS: u64 = 300;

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

        // Anthropic 原生 API 模型（Opus/Fable 切思考能力未验证，按 false 处理）
        // Anthropic native API models (Opus/Fable lossless_thinking_switch = false).
        let anthropic_models = [
            ("claude-fable-5-2", "claude/fable", 200_000_u64, 64_000_u64),
            ("claude-opus-5-5", "claude/opus", 200_000_u64, 32_000_u64),
            ("claude-sonnet-5-5", "claude/sonnet", 200_000_u64, 64_000_u64),
            ("claude-haiku-5-5", "claude/haiku", 200_000_u64, 16_384_u64),
        ];

        for (model_id, alias, context_window, max_output_tokens) in anthropic_models {
            let mut caps = RequestCapabilities::native_api(ttl.anthropic_cache_ttl_secs);
            // 显式保持 false：Opus/Fable 切思考未验证，其余原生模型亦采用保守默认。
            // Explicitly false: Opus/Fable thinking switch is unverified; conservative default.
            caps.lossless_thinking_switch = false;
            entries.push(ModelCapabilityEntry {
                provider_id: ProviderId::new("anthropic"),
                model_id: model_id.to_owned(),
                alias: alias.to_owned(),
                context_window,
                max_output_tokens,
                default_quota_bucket_id: QuotaBucketId::new("anthropic:api"),
                capabilities: caps,
            });
        }

        // OpenAI 原生 API 模型 / OpenAI native API models (automatic prefix caching).
        let openai_models = [
            ("gpt-6-astra", "openai/astra", 256_000_u64, 32_768_u64),
            ("gpt-6-sol", "openai/sol", 256_000_u64, 32_768_u64),
            ("gpt-5", "openai/gpt-5", 200_000_u64, 32_768_u64),
            ("gpt-5-mini", "openai/gpt-5-mini", 200_000_u64, 16_384_u64),
        ];
        for (model_id, alias, context_window, max_output_tokens) in openai_models {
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
            });
        }

        // DeepSeek Chat Completions 兼容模型（含免费池 ds4.1f）
        // DeepSeek Chat Completions compatible models (including ds4.1f free pool).
        let deepseek_models = [
            ("ds4.1f", "deepseek/ds4.1f", 128_000_u64, 8_192_u64, "deepseek:free_daily"),
            ("ds4.1-flash", "deepseek/ds4.1-flash", 128_000_u64, 8_192_u64, "deepseek:free_daily"),
            ("deepseek-chat", "deepseek/chat", 128_000_u64, 8_192_u64, "deepseek:api"),
            ("deepseek-reasoner", "deepseek/reasoner", 128_000_u64, 64_000_u64, "deepseek:api"),
        ];
        for (model_id, alias, context_window, max_output_tokens, bucket) in deepseek_models {
            let mut caps = RequestCapabilities::native_api(ttl.deepseek_cache_ttl_secs);
            caps.supports_vision = false;
            caps.supports_explicit_cache_breakpoints = false;
            caps.reports_cache_write = false;
            // DeepSeek 切思考会改写模板起始标签并击穿前缀缓存 / Thinking toggle alters prefix tokens.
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

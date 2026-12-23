//! harness-providers：原生 API Adapters、SSE 流解析、能力表与异步后端 Trait（SPEC 3.2、W07）。
//! harness-providers: Native API adapters, SSE parser, capability table, and async backend traits (SPEC 3.2, W07).

pub mod prefetch_cost;
pub mod agy_bridge;
pub mod agy_gateway_sidecar;
pub mod agy_fork;
pub mod agy_usage;
pub mod claude_bridge;
pub mod catalog;
pub mod extra_body;
pub mod decision;
mod tool_images;
pub mod anthropic;
pub mod capabilities;
pub mod auto_effort;
pub mod chat_completions;
pub mod chatgpt;
pub mod gemini_native;
pub mod responses;
mod response_observation;
pub mod keeper_http;
pub mod stream;
pub(crate) mod process_job;
pub mod tool_activity;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, BlobRef, Message, ModelEvent, OpenSession,
    OpenedBackend, PreparedRequest, ProviderError, ProviderId, QuotaBucketId, RequestCapabilities,
    TokenUsage, WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

/// The session a prompt cache belongs to. A subagent's id is its parent's plus `-subagent-…`; the whole
/// tree shares its root's cohort, so a fork reads the prefix its parent wrote instead of missing it all.
pub(crate) fn cache_cohort(session_id: &str) -> &str {
    session_id.split_once("-subagent-").map_or(session_id, |(root, _)| root)
}

pub use agy_bridge::{
    AgyBridge, AgyBridgeConfig, AgyBucketQuota, AgyCommandRunner, AgyMcpSessionEnv,
    AgyQuotaSnapshot, AgyStreamParser, AgyTurnOptions, QuotaWindow, SpawnedAgyResident,
    SpawnedAgyTurn, DEFAULT_AGY_MAX_CONCURRENT_TURNS, DEFAULT_TOOL_GRACE_PERIOD,
    HARNESS_MCP_SERVER_NAME,
};
pub use claude_bridge::{
    ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeChannel, ClaudeMcpSessionEnv,
    ClaudeSelfCheckReport, ClaudeSelfCheckWarning, ClaudeStreamParser, ClaudeTailStripResult,
    ClaudeTurnOptions, SpawnedClaudeBridge, CLAUDE_CACHE_TTL_SECS,
    CLAUDE_FIRST_TURN_FIXED_PREFIX_TOKENS, CLAUDE_RESUME_FIXED_DELTA_TOKENS,
};
pub use anthropic::{AnthropicConfig, AnthropicProvider, AnthropicStreamDecoder};
pub use capabilities::{
    fold_model_id, resolve_openai_reasoning_effort, split_effort_variant,
    validate_anthropic_effort, AnthropicMaxEffort, AnthropicOffBehavior, AnthropicThinkingMode,
    CapabilityTable, ChannelTtlConfig, DeepSeekThinkingMode, DynamicModelCapabilities,
    ModelCapabilityEntry, ModelCapabilityOverride, DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS, ModelCapabilitySource, OpenAiReasoningMode,
    ProviderThinkingMode, CLAUDE_FALLBACK, CLAUDE_KNOWN_AVAILABLE, DEEPSEEK_FREE_POOL_MODELS,
    DEFAULT_NATIVE_CACHE_TTL_SECS,
};
pub use chat_completions::{
    ChatCompletionsConfig, ChatCompletionsDialect, ChatCompletionsProvider,
    ChatCompletionsStreamDecoder,
};
pub mod agy_accounts;
pub use gemini_native::{
    GeminiNativeConfig, GeminiNativeProvider, GeminiNativeStreamDecoder,
    DEFAULT_AGY_GATEWAY_BASE_URL,
};
mod quota_reset;
pub use quota_reset::{
    parse_duration_ms, parse_quota_reset_time, quota_backoff_ms, quota_reset_from_message,
};
pub use responses::{ResponsesConfig, ResponsesProvider, ResponsesStreamDecoder};
pub use stream::{
    classify_http_failure, parse_retry_after_ms, post_sse_with_retry, sse_bytes_to_model_stream,
    sse_bytes_to_model_stream_with_idle_timeout,
    ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTimeoutConfig,
    HttpTransport, HttpTransportError, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
    SseParser,
};

/// 零生命周期异步 Future 别名（SPEC 3.2）/ Lifetime-free boxed future alias (SPEC 3.2).
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 无状态模型事件流（SPEC 3.2）/ Streaming model event stream emitted by `RequestProvider`.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// 会话级后端事件流（SPEC 3.2）/ Streaming backend event stream emitted by a `SessionBackend`.
pub type BackendStream = Pin<Box<dyn Stream<Item = Result<BackendEvent, ProviderError>> + Send + 'static>>;

/// 无状态原生 API 请求提供者边界（SPEC 3.2）/ Stateless native request provider trait (SPEC 3.2).
pub trait RequestProvider: Send + Sync + 'static {
    fn capabilities(&self) -> RequestCapabilities;
    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError>;
    /// Use the runtime model inventory when available; non-catalog adapters may use their default.
    fn prepare_with_capability_table(
        &self,
        request: PreparedRequest,
        _table: &CapabilityTable,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare(request)
    }
    /// Optional host standing-guidance layout. Non-opted-in adapters must ignore the hint.
    fn prepare_with_stable_developer_prefix(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
        _prefix: &harness_types::backend::StableDeveloperPrefix,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, table)
    }
    fn start(
        &self,
        request: WireRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>>;
}

/// 有状态会话后端工厂接口（SPEC 3.2）/ Stateful session backend factory trait (SPEC 3.2).
pub trait SessionBackendFactory: Send + Sync + 'static {
    fn open(&self, spec: OpenSession) -> BoxFuture<Result<OpenedBackend, ProviderError>>;
}

/// 会话后端控制面接口（SPEC 3.2）/ Control-plane trait for a running session backend (SPEC 3.2).
pub trait BackendControl: Send + Sync + 'static {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>>;
}

/// 图像 Blob 内容解析接口（用于 O1：将 `Block::Image` 的 `BlobRef` 解析为真实图像字节，禁止静默降级为描述文字）。
/// Image blob resolver trait: fetches raw bytes for `Block::Image` so adapters never silently downgrade images to text.
pub trait ImageResolver: Send + Sync + 'static {
    fn resolve(&self, blob: &BlobRef) -> Result<Vec<u8>, ProviderError>;
}

/// 规范化用量与配额桶归属（in / cache_read / cache_write(含 unknown 与 5m/1h 分项) / out + quota_bucket + native_json）。
/// Normalized token usage retaining unknown cache-write state, 5m/1h breakdown, `quota_bucket_id`, and raw usage JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedUsage {
    pub quota_bucket_id: QuotaBucketId,
    /// 未命中缓存的输入 Token 数 / Uncached input tokens.
    pub input_tokens: u64,
    /// 缓存命中读取的输入 Token 数 / Cache-read input tokens.
    pub cache_read_tokens: u64,
    /// 缓存写入 Token 总数（仅当 `cache_write_known == true` 时有效）/ Total cache-write tokens when known.
    pub cache_write_tokens: u64,
    /// 供应商是否明确报告缓存写（false = unknown，不得当作 0 计费）/ Whether cache writes are reported (false = unknown).
    pub cache_write_known: bool,
    /// 5 分钟 TTL 缓存写入分项（如 Anthropic ephemeral_5m_input_tokens）/ 5m cache write breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_5m_tokens: Option<u64>,
    /// 1 小时 TTL 缓存写入分项（如 Anthropic ephemeral_1h_input_tokens）/ 1h cache write breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_30m_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_12h_tokens: Option<u64>,
    /// 输出 Token 总数 / Total output tokens.
    pub output_tokens: u64,
    /// 思考输出子集 Token 数（可选）/ Optional reasoning token subset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl NormalizedUsage {
    /// 从 `TokenUsage` 与 `QuotaBucketId` 构造规范化用量 / Construct from `TokenUsage` and `QuotaBucketId`.
    pub fn from_token_usage(quota_bucket_id: QuotaBucketId, usage: TokenUsage) -> Self {
        let bucket = usage.quota_bucket_id.unwrap_or(quota_bucket_id);
        Self {
            quota_bucket_id: bucket,
            input_tokens: usage.input_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            cache_write_known: usage.cache_write_known,
            cache_write_5m_tokens: usage.cache_write_5m_tokens,
            cache_write_1h_tokens: usage.cache_write_1h_tokens,
            cache_write_30m_tokens: usage.cache_write_30m_tokens,
            cache_write_12h_tokens: usage.cache_write_12h_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        }
    }

    /// 返回已知的缓存写入总数（未知时返回 `None`，避免把 unknown 当作 0）/ Return known cache write tokens or `None` if unknown.
    pub fn known_cache_write_tokens(&self) -> Option<u64> {
        if self.cache_write_known {
            Some(self.cache_write_tokens)
        } else {
            None
        }
    }

    /// 转换为核心 `TokenUsage` / Convert into core `TokenUsage`.
    pub fn to_token_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cache_write_known: self.cache_write_known,
            cache_write_5m_tokens: self.cache_write_5m_tokens,
            cache_write_1h_tokens: self.cache_write_1h_tokens,
            cache_write_30m_tokens: self.cache_write_30m_tokens,
            cache_write_12h_tokens: self.cache_write_12h_tokens,
            quota_bucket_id: Some(self.quota_bucket_id.clone()),
        }
    }

    /// 序列化为 `usage.recorded` / `usage` 表口径所需的规范 JSON（含 unknown 语义与 5m/1h 分项）。
    /// Serialize to normalized JSON preserving unknown cache_write semantics and 5m/1h breakdown.
    pub fn to_recorded_value(&self) -> Value {
        let cache_write_val = if self.cache_write_known {
            json!(self.cache_write_tokens)
        } else {
            Value::Null
        };
        json!({
            "quota_bucket_id": self.quota_bucket_id,
            "source": "reported",
            "in": self.input_tokens,
            "cache_read": self.cache_read_tokens,
            "cache_write": cache_write_val,
            "cache_write_known": self.cache_write_known,
            "cache_write_5m": self.cache_write_5m_tokens,
            "cache_write_1h": self.cache_write_1h_tokens,
            "cache_write_30m": self.cache_write_30m_tokens,
            "cache_write_12h": self.cache_write_12h_tokens,
            "out": self.output_tokens,
            "reasoning_tokens": self.reasoning_tokens,
        })
    }
}

/// 解析并回填 `quota_bucket_id`：显式请求桶 > DeepSeek 显式免费池白名单 > 通道默认桶 > 供应商默认桶。
/// Resolve `quota_bucket_id`: explicit request bucket > explicit DeepSeek free-pool allowlist > channel default.
pub fn resolve_quota_bucket(
    provider_id: &ProviderId,
    model_id: &str,
    requested: Option<&QuotaBucketId>,
    channel_default: Option<&QuotaBucketId>,
) -> QuotaBucketId {
    if let Some(req) = requested {
        let trimmed = req.as_str().trim();
        if !trimmed.is_empty() {
            return QuotaBucketId::new(trimmed);
        }
    }

    let prov = provider_id.as_str().to_ascii_lowercase();
    let model_lower = model_id.to_ascii_lowercase();

    if prov == "deepseek" && DEEPSEEK_FREE_POOL_MODELS.contains(&model_lower.as_str()) {
        return QuotaBucketId::new("deepseek:free_daily");
    }

    if let Some(def) = channel_default {
        let trimmed = def.as_str().trim();
        if !trimmed.is_empty() {
            return QuotaBucketId::new(trimmed);
        }
    }

    match prov.as_str() {
        "anthropic" => QuotaBucketId::new("anthropic:api"),
        "openai" => QuotaBucketId::new("openai:api"),
        "deepseek" => QuotaBucketId::new("deepseek:api"),
        "claude" | "claude-bridge" => QuotaBucketId::new("claude:weekly"),
        "agy" | "agy-bridge" => {
            if model_lower.contains("4a") || model_lower.contains("argon") {
                QuotaBucketId::new("agy:argon")
            } else {
                QuotaBucketId::new("agy:gemini")
            }
        }
        other => QuotaBucketId::new(format!("{other}:default")),
    }
}

/// 有界 `prepare -> start` 非 HTTP 元数据缓存，确保 `PreparedRequest.quota_bucket_id` 端到端不丢失。
/// Bounded non-HTTP metadata store bridging `prepare` -> `start` for `quota_bucket_id` without polluting wire JSON.
#[derive(Default)]
pub(crate) struct PreparedBucketStore {
    entries: Mutex<VecDeque<(String, QuotaBucketId)>>,
}

impl PreparedBucketStore {
    const MAX_ENTRIES: usize = 1024;

    pub(crate) fn insert(&self, request_key: &str, wire_hash: &str, bucket: QuotaBucketId) {
        let key = format!("{request_key}|{wire_hash}");
        let mut guard = self.entries.lock().expect("prepared bucket store poisoned");
        if let Some(pos) = guard.iter().position(|(k, _)| k == &key) {
            guard.remove(pos);
        }
        if guard.len() >= Self::MAX_ENTRIES {
            guard.pop_front();
        }
        guard.push_back((key, bucket));
    }

    pub(crate) fn lookup(&self, request_key: &str, wire_hash: &str) -> Option<QuotaBucketId> {
        let key = format!("{request_key}|{wire_hash}");
        let guard = self.entries.lock().expect("prepared bucket store poisoned");
        guard
            .iter()
            .rev()
            .find(|(k, _)| k == &key)
            .map(|(_, v)| v.clone())
    }
}

/// 定位当前活跃用户回合起始消息下标（最后一个包含非 ToolResult 内容块的用户消息）。
/// Locate the start index of the active user turn (last `Role::User` message with non-ToolResult blocks).
pub(crate) fn active_turn_start_index(messages: &[Message]) -> usize {
    Message::active_user_turn_start(messages)
}

/// 解析 `Block::Image` 为 Base64 Data URI 负载；无解析器或读取失败时显式报 `CapabilityUnsupported`（O1）。
/// Resolve `Block::Image` bytes and base64-encode; fails explicitly if no resolver is configured (O1).
pub(crate) fn resolve_image_base64(
    resolver: Option<&dyn ImageResolver>,
    blob: &BlobRef,
) -> Result<String, ProviderError> {
    let Some(res) = resolver else {
        return Err(ProviderError::CapabilityUnsupported {
            capability: format!(
                "vision image blob {} cannot be sent without an ImageResolver",
                blob.rev_short
            ),
        });
    };
    let bytes = res.resolve(blob)?;
    Ok(encode_base64(&bytes))
}

/// 纯 Rust RFC 4648 Base64 编码 / Pure-Rust RFC 4648 Base64 encoder.
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 从 `PreparedRequest.tools_schema` 中提取标准工具定义列表。
/// Extract normalized `(name, description, parameters)` tool definitions from `tools_schema`.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub fn extract_tool_definitions(tools_schema: &Value) -> Vec<ToolDefinition> {
    let items = match tools_schema {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(map) => match map.get("tools").and_then(Value::as_array) {
            Some(arr) => arr.as_slice(),
            None => return Vec::new(),
        },
        _ => return Vec::new(),
    };

    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let target = obj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(obj);
            let name = target.get("name")?.as_str()?.to_owned();
            let description = target
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let parameters = target
                .get("parameters")
                .or_else(|| target.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            Some(ToolDefinition {
                name,
                description,
                parameters,
            })
        })
        .collect()
}

/// 规范化拼接 `base_url` 与 `/v1/<resource>` 端点，兼容服务根、带 `/v1` 前缀与完整 endpoint 三种写法（N3）。
/// Normalize and join `base_url` with `/v1/<resource>` without duplicating `/v1` or the resource path (N3).
pub fn resolve_v1_endpoint(base_url: &str, resource: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let res = resource.trim_start_matches('/');
    let full_suffix = format!("/v1/{res}");
    if trimmed.ends_with(&full_suffix) || trimmed.ends_with(&format!("/{res}")) {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/{res}")
    } else {
        format!("{trimmed}/v1/{res}")
    }
}

/// Classify only the canonical first-party model endpoints. A compatible
/// protocol, familiar model name, or custom provider ID is not pricing evidence.
pub fn direct_usage_billing_profile(kind: &str, base_url: &str) -> harness_types::UsageBillingProfile {
    use harness_types::UsageBillingProfile as Profile;
    let (resolved, host, path, profile) = match kind {
        "responses" => (resolve_v1_endpoint(base_url, "responses"), "api.openai.com", "/v1/responses", Profile::OpenAiApi),
        "anthropic" => (anthropic::endpoint(base_url, "messages"), "api.anthropic.com", "/v1/messages", Profile::AnthropicApi),
        _ => return Profile::Unknown,
    };
    if reqwest::Url::parse(&resolved).is_ok_and(|url| {
        url.scheme() == "https" && url.host_str() == Some(host) && url.path() == path
            && url.port().is_none() && url.username().is_empty() && url.password().is_none()
            && url.query().is_none() && url.fragment().is_none()
    }) { profile } else { Profile::Unknown }
}

#[test]
fn billing_profile_requires_the_canonical_first_party_endpoint() {
    use harness_types::UsageBillingProfile::*;
    assert_eq!(direct_usage_billing_profile("responses", "https://api.openai.com/v1"), OpenAiApi);
    assert_eq!(direct_usage_billing_profile("anthropic", "https://api.anthropic.com"), AnthropicApi);
    for (kind, endpoint) in [
        ("responses", "https://relay.example/v1"),
        ("responses", "https://api.openai.com.relay.example/v1"),
        ("responses", "https://api.openai.com:8443/v1"),
        ("responses", "https://api.openai.com/private/v1/responses"),
        ("responses", "https://api.openai.com/v1/responses?charge=custom"),
        ("chatgpt", "https://api.openai.com/v1"),
        ("claude-bridge", "https://api.anthropic.com"),
    ] {
        assert_eq!(direct_usage_billing_profile(kind, endpoint), Unknown, "{kind}: {endpoint}");
    }
}

/// 生成确定性请求幂等键 / Build a deterministic request key for a prepared step.
pub fn build_request_key(req: &PreparedRequest) -> String {
    format!(
        "{}:{}:{}:{}",
        req.session_id, req.run_id, req.step_id, req.provider_id
    )
}

/// 计算线格式 JSON 载荷的 BLAKE3 十六进制摘要 / Compute deterministic BLAKE3 hex hash of wire JSON.
pub fn compute_wire_hash(payload: &Value) -> Result<String, ProviderError> {
    let bytes = serde_json::to_vec(payload).map_err(|err| ProviderError::Protocol {
        message: format!("failed to serialize wire payload: {err}"),
    })?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

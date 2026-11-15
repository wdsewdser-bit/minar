//! harness-providers：原生 API Adapters、SSE 流解析、能力表与异步后端 Trait（SPEC 3.2、W07）。
//! harness-providers: Native API adapters, SSE parser, capability table, and async backend traits (SPEC 3.2, W07).

pub mod anthropic;
pub mod capabilities;
pub mod chat_completions;
pub mod responses;
pub mod stream;

use std::future::Future;
use std::pin::Pin;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, ModelEvent, OpenSession, OpenedBackend,
    PreparedRequest, ProviderError, ProviderId, QuotaBucketId, RequestCapabilities, TokenUsage,
    WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub use anthropic::{AnthropicConfig, AnthropicProvider, AnthropicStreamDecoder};
pub use capabilities::{
    CapabilityTable, ChannelTtlConfig, ModelCapabilityEntry, DEFAULT_NATIVE_CACHE_TTL_SECS,
};
pub use chat_completions::{
    ChatCompletionsConfig, ChatCompletionsDialect, ChatCompletionsProvider,
    ChatCompletionsStreamDecoder,
};
pub use responses::{ResponsesConfig, ResponsesProvider, ResponsesStreamDecoder};
pub use stream::{
    classify_http_failure, parse_retry_after_ms, post_sse_with_retry, sse_bytes_to_model_stream,
    ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport,
    HttpTransportError, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder, SseParser,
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

/// 规范化用量与配额桶归属（in / cache_read / cache_write / out + quota_bucket）。
/// Normalized token usage (in / cache_read / cache_write / out) tagged with `quota_bucket_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedUsage {
    pub quota_bucket_id: QuotaBucketId,
    /// 未命中缓存的输入 Token 数 / Uncached input tokens.
    pub input_tokens: u64,
    /// 缓存命中读取的输入 Token 数 / Cache-read input tokens.
    pub cache_read_tokens: u64,
    /// 写入缓存的输入 Token 数 / Cache-write input tokens.
    pub cache_write_tokens: u64,
    /// 输出 Token 总数 / Total output tokens.
    pub output_tokens: u64,
    /// 思考输出子集 Token 数（可选）/ Optional reasoning token subset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl NormalizedUsage {
    /// 从 `TokenUsage` 与 `QuotaBucketId` 构造规范化用量 / Construct from `TokenUsage` and `QuotaBucketId`.
    pub fn from_token_usage(quota_bucket_id: QuotaBucketId, usage: TokenUsage) -> Self {
        Self {
            quota_bucket_id,
            input_tokens: usage.input_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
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
        }
    }

    /// 序列化为 `usage.recorded` 事件所需的规范 JSON / Serialize as normalized JSON for `usage.recorded`.
    pub fn to_recorded_value(&self) -> Value {
        json!({
            "quota_bucket_id": self.quota_bucket_id,
            "in": self.input_tokens,
            "cache_read": self.cache_read_tokens,
            "cache_write": self.cache_write_tokens,
            "out": self.output_tokens,
            "reasoning_tokens": self.reasoning_tokens,
        })
    }
}

/// 解析并回填 `quota_bucket_id`：优先采用显式请求桶，其次模型免费池规则，再次通道默认桶。
/// Resolve `quota_bucket_id` from explicit request bucket, free-pool model rules, or channel default.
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

    if prov == "deepseek" && (model_lower.contains("ds4.1f") || model_lower.contains("free") || model_lower.contains("flash")) {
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
            // 同时兼容 `{name, description, parameters}` 与 `{type:"function", function:{...}}`
            // Support both `{name, description, parameters}` and OpenAI `{type:"function", function:{...}}`.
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

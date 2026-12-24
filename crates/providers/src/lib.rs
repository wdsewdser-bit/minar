//! harness-providers：原生 API Adapters、SSE 流解析、能力表与异步后端 Trait（SPEC 3.2、W07）。
//! harness-providers: Native API adapters, SSE parser, capability table, and async backend traits (SPEC 3.2, W07).

pub mod agy_accounts;
pub mod agy_bridge;
pub mod agy_fork;
pub mod agy_gateway_sidecar;
pub mod agy_usage;
pub mod anthropic;
pub mod auto_effort;
pub mod capabilities;
pub mod catalog;
pub mod chat_completions;
pub mod chatgpt;
mod child_output;
pub mod claude_bridge;
pub mod decision;
mod endpoint;
pub mod extra_body;
#[cfg(test)]
extern crate self as harness_providers;
#[cfg(test)]
#[path = "../tests/it/support/fake_transport.rs"]
mod fake_transport;
#[cfg(test)]
#[path = "../../cli/tests/support/free_port.rs"]
mod free_port;
pub mod gemini_native;
pub mod keeper_http;
mod native;
mod optional_part;
pub mod prefetch_cost;
mod private_file;
pub(crate) mod process_job;
mod quota_bucket;
mod quota_reset;
mod request_body;
mod request_parts;
mod response_observation;
pub mod responses;
pub mod stream;
#[cfg(test)]
#[path = "../tests/it/support/temp_dir.rs"]
mod temp_dir;
pub mod tool_activity;
mod tool_images;

use std::future::Future;
use std::pin::Pin;

use futures_core::Stream;
use harness_types::{
    BackendAck, BackendCommand, BackendEvent, BlobRef, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities,
    WireRequest,
};
use tokio_util::sync::CancellationToken;

pub use agy_bridge::{
    AgyBridge, AgyBridgeConfig, AgyBucketQuota, AgyCommandRunner, AgyMcpSessionEnv, AgyQuotaSnapshot, AgyStreamParser,
    AgyTurnOptions, QuotaWindow, SpawnedAgyResident, SpawnedAgyTurn, DEFAULT_AGY_MAX_CONCURRENT_TURNS,
    DEFAULT_TOOL_GRACE_PERIOD, HARNESS_MCP_SERVER_NAME,
};
pub use anthropic::{AnthropicConfig, AnthropicProvider, AnthropicStreamDecoder};
pub use capabilities::{
    fold_model_id, resolve_openai_reasoning_effort, split_effort_variant, AnthropicMaxEffort, AnthropicOffBehavior,
    AnthropicThinkingMode, CapabilityTable, DeepSeekThinkingMode, DynamicModelCapabilities, ModelCapabilityEntry,
    ModelCapabilityOverride, ModelCapabilitySource, OpenAiReasoningMode, ProviderThinkingMode, CLAUDE_FALLBACK,
    CLAUDE_KNOWN_AVAILABLE, DEEPSEEK_FREE_POOL_MODELS, DEFAULT_NATIVE_CACHE_TTL_SECS,
    DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS,
};
pub use chat_completions::{
    ChatCompletionsConfig, ChatCompletionsDialect, ChatCompletionsProvider, ChatCompletionsStreamDecoder,
};
pub use claude_bridge::{
    ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeChannel, ClaudeMcpSessionEnv, ClaudeSelfCheckReport,
    ClaudeSelfCheckWarning, ClaudeStreamParser, ClaudeTurnOptions, SpawnedClaudeBridge, CLAUDE_CACHE_TTL_SECS,
};
pub use endpoint::{direct_usage_billing_profile, resolve_v1_endpoint};
pub use gemini_native::{
    GeminiNativeConfig, GeminiNativeProvider, GeminiNativeStreamDecoder, DEFAULT_AGY_GATEWAY_BASE_URL,
};
pub use native::{NativeProvider, NativeRequest};
pub use quota_bucket::resolve_quota_bucket;
pub(crate) use quota_bucket::PreparedBucketStore;
pub use quota_reset::{parse_duration_ms, parse_quota_reset_time, quota_backoff_ms, quota_reset_from_message};
pub use request_body::RequestBody;
pub use request_parts::{
    build_request_key, compute_wire_hash, encode_base64, extract_tool_definitions, ToolDefinition,
};
pub(crate) use request_parts::{cache_cohort, prefetched_text, prompt_cache_key, resolve_image_base64};
pub use responses::{ResponsesConfig, ResponsesProvider, ResponsesStreamDecoder};
pub use stream::{
    classify_http_failure, parse_retry_after_ms, sse_bytes_to_model_stream,
    sse_bytes_to_model_stream_with_idle_timeout, ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure,
    HttpTimeoutConfig, HttpTransport, HttpTransportError, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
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
    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>>;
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

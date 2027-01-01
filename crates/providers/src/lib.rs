//! The model channels: native APIs, the Claude and AGY bridges, SSE parsing, the capability table and the traits of the
//! backends.

pub mod agy_accounts;
pub mod agy_bridge;
pub mod agy_gateway_sidecar;
pub mod agy_usage;
pub mod anthropic;
pub mod auto_effort;
mod bridge_turn;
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
#[path = "../tests/it/support/conversation.rs"]
mod conversation;
#[cfg(test)]
#[path = "../tests/it/support/fake_transport.rs"]
mod fake_transport;
#[cfg(test)]
#[path = "../../cli/tests/it/support/free_port.rs"]
mod free_port;
pub mod gemini_native;
pub mod keeper_http;
pub mod key_store;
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
#[cfg(test)]
#[path = "../tests/it/support/scripted_api.rs"]
mod scripted_api;
pub mod stream;
#[cfg(test)]
#[path = "../tests/it/support/temp_dir.rs"]
mod temp_dir;
pub mod tool_activity;
mod tool_images;
pub mod usage_prices;
pub mod user_env;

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
pub use quota_reset::{parse_quota_reset_time, quota_backoff_ms, quota_reset_from_message};
pub use request_body::RequestBody;
pub use request_parts::{
    build_request_key, compute_wire_hash, encode_base64, extract_tool_definitions, wire_system_prompt, ToolDefinition,
};
pub(crate) use request_parts::{cache_cohort, prefetched_text, prompt_cache_key, resolve_image_base64};
pub use responses::{ResponsesConfig, ResponsesProvider, ResponsesStreamDecoder};
pub use stream::{
    classify_http_failure, parse_retry_after_ms, sse_bytes_to_model_stream,
    sse_bytes_to_model_stream_with_idle_timeout, ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpStatusFailure,
    HttpTimeoutConfig, HttpTransport, HttpTransportError, ReqwestTransport, RetryPolicy, SseEvent, SseEventDecoder,
    SseParser,
};

/// The home of a test program that has no `HARNESS_HOME`: beside the program, so that a test never uses the accounts of the user
/// of this computer.
#[cfg(any(test, feature = "test-support"))]
fn test_home() -> Option<std::path::PathBuf> {
    if std::env::var_os("HARNESS_HOME").is_some() {
        return None;
    }
    let program = std::env::current_exe().expect("the path of the test program");
    Some(program.with_file_name("test-home"))
}

/// A boxed future without a lifetime.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// The events of one model call.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// The events of a session backend.
pub type BackendStream = Pin<Box<dyn Stream<Item = Result<BackendEvent, ProviderError>> + Send + 'static>>;

/// A native API: takes a request, returns events and keeps no state.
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
    fn prepare_persistent_child(
        &self,
        request: PreparedRequest,
        table: &CapabilityTable,
        _account: &str,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare_with_capability_table(request, table)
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

/// What can be asked of a running session backend.
pub trait BackendControl: Send + Sync + 'static {
    fn command(&self, cmd: BackendCommand) -> BoxFuture<Result<BackendAck, ProviderError>>;
}

/// Reads the bytes of an image: a `Block::Image` only has a `BlobRef`. An image must not silently become a description.
pub trait ImageResolver: Send + Sync + 'static {
    fn resolve(&self, blob: &BlobRef) -> Result<Vec<u8>, ProviderError>;
}

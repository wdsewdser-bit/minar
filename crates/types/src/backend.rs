//! Plain data shared by all backends and providers. The async traits that use it live in
//! `harness-providers`, so this crate needs no async runtime.
//!
//! Pure data types for backend and provider boundaries (SPEC 3.2).
//! Note: Async traits (RequestProvider, SessionBackendFactory, BackendControl) that depend on
//! Stream / CancellationToken belong in the `harness-providers` crate. This crate avoids
//! tokio/futures/tokio-util and freezes only owned, lifetime-free data types.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::events::{Message, NativeItem};
use crate::ids::{CallId, CheckpointId, ProviderId, QuotaBucketId, RunId, SessionId, StepId};
use crate::tiers::{ThinkingLevel, Tier};

/// Whether a provider kind runs through the Claude bridge. Old config files say "claude".
pub fn is_claude_kind(kind: &str) -> bool {
    matches!(kind, "claude" | "claude-bridge")
}

/// Whether a provider kind runs through the agy command line tool. Old config files say "agy-bridge".
pub fn is_agy_kind(kind: &str) -> bool {
    matches!(kind, "agy" | "agy-bridge")
}

/// Rewind-Squash execution strategy per backend track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquashStrategy {
    /// Direct array rewind.
    NativeArrayRewind,
    /// SDK resumeSessionAt rewind.
    ResumeSessionAt,
    /// Handoff-only rebuild (micro-window disabled by default).
    MicroWindowRebuild,
}

/// Availability of thinking text in backend output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingTextAvailability {
    /// Always returned in stream.
    Always,
    /// Best-effort only.
    BestEffort,
    /// Never available in stream.
    Never,
}

/// Provider request capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestCapabilities {
    /// Whether image blocks are supported.
    pub supports_vision: bool,
    /// Whether explicit cache breakpoints are supported.
    pub supports_explicit_cache_breakpoints: bool,
    /// Lossless thinking switch flag.
    pub lossless_thinking_switch: bool,
    /// Rewind-Squash strategy for this backend.
    pub squash_strategy: SquashStrategy,
    /// Whether historical thinking can be stripped in-window.
    pub can_strip_thinking_in_window: bool,
    /// Whether in-window stripping may also remove active-turn thinking.
    #[serde(default)]
    pub can_strip_thinking_mid_tool_loop: bool,
    /// Whether Idle-boundary transcript tail-stripping of thinking is supported.
    pub can_tail_strip_thinking: bool,
    /// Runtime self-check result for rewind availability.
    pub rewind_available: bool,
    /// Prompt cache lifetime in seconds. 0 means unknown, so it never marks a cache as expired.
    /// Per-channel cache TTL in seconds; zero means unspecified, not immediately expired.
    pub cache_ttl_secs: u64,
    /// Availability of thinking text in backend output.
    pub thinking_text_available: ThinkingTextAvailability,
    /// Whether historical thinking tokens count in later input.
    pub thinking_counts_in_later_input: bool,
    /// Whether cache write tokens are reported.
    pub reports_cache_write: bool,
    /// Minimum prefix tokens required for cache hit.
    pub min_cacheable_prefix_tokens: Option<u32>,
}

impl Default for RequestCapabilities {
    fn default() -> Self {
        Self {
            supports_vision: false,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::NativeArrayRewind,
            can_strip_thinking_in_window: false,
            can_strip_thinking_mid_tool_loop: false,
            can_tail_strip_thinking: false,
            rewind_available: false,
            cache_ttl_secs: 300,
            thinking_text_available: ThinkingTextAvailability::Never,
            thinking_counts_in_later_input: false,
            reports_cache_write: false,
            min_cacheable_prefix_tokens: None,
        }
    }
}

impl RequestCapabilities {
    /// Claude subscription bridge: 1 h cache, thinking stays in the window. Switching the thinking
    /// level is not known to keep the cache, so it counts as lossy.
    /// Capability preset for Claude subscription bridge.
    pub fn claude_subscription() -> Self {
        Self {
            supports_vision: true,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::ResumeSessionAt,
            can_strip_thinking_in_window: false,
            can_strip_thinking_mid_tool_loop: false,
            can_tail_strip_thinking: true,
            rewind_available: true,
            cache_ttl_secs: 3600,
            thinking_text_available: ThinkingTextAvailability::Never,
            thinking_counts_in_later_input: true,
            reports_cache_write: true,
            min_cacheable_prefix_tokens: None,
        }
    }

    /// agy CLI bridge: no rewind, thinking cannot be removed, cache writes are not reported and the
    /// smallest cacheable prefix is about 1024 tokens.
    /// Capability preset for official agy CLI bridge.
    pub fn agy_cli() -> Self {
        Self {
            supports_vision: true,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::MicroWindowRebuild,
            can_strip_thinking_in_window: false,
            can_strip_thinking_mid_tool_loop: false,
            can_tail_strip_thinking: false,
            rewind_available: false,
            cache_ttl_secs: 300,
            thinking_text_available: ThinkingTextAvailability::BestEffort,
            thinking_counts_in_later_input: true,
            reports_cache_write: false,
            min_cacheable_prefix_tokens: Some(1024),
        }
    }

    /// Direct HTTP APIs: thinking can be removed after a turn and the cache lifetime comes from the
    /// provider configuration.
    /// Capability preset for native HTTP API providers.
    pub fn native_api(cache_ttl_secs: u64) -> Self {
        Self {
            supports_vision: true,
            supports_explicit_cache_breakpoints: true,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::NativeArrayRewind,
            can_strip_thinking_in_window: true,
            can_strip_thinking_mid_tool_loop: false,
            can_tail_strip_thinking: false,
            rewind_available: true,
            cache_ttl_secs,
            thinking_text_available: ThinkingTextAvailability::Always,
            thinking_counts_in_later_input: false,
            reports_cache_write: true,
            min_cacheable_prefix_tokens: None,
        }
    }
}

/// Trust boundary for pricing, not a claim that a request was charged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageBillingProfile {
    #[default]
    Unknown,
    #[serde(rename = "openai_api")]
    OpenAiApi,
    AnthropicApi,
    #[serde(rename = "chatgpt_subscription")]
    ChatGptSubscription,
    ClaudeSubscription,
}

/// Normalized token usage report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Whether the provider reported cache writes at all. False means unknown, not zero.
    /// Whether cache write tokens were explicitly reported by the provider (false => unknown, not zero).
    #[serde(default)]
    pub cache_write_known: bool,
    /// Part of the cache write with a 5 minute lifetime (Anthropic ephemeral_5m_input_tokens).
    /// 5-minute TTL cache write token breakdown (e.g. Anthropic ephemeral_5m_input_tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_5m_tokens: Option<u64>,
    /// Part of the cache write with a 1 hour lifetime (Anthropic ephemeral_1h_input_tokens).
    /// 1-hour TTL cache write token breakdown (e.g. Anthropic ephemeral_1h_input_tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    /// OpenAI Responses 30-minute writes; distinct from Anthropic 5m/1h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_30m_tokens: Option<u64>,
    /// OpenAI Responses 12-hour writes; distinct from Anthropic 5m/1h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_12h_tokens: Option<u64>,
    /// Resolved quota bucket ID for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_bucket_id: Option<QuotaBucketId>,
}

impl TokenUsage {
    /// Input including cache reads and known cache writes, excluding output.
    pub fn total_input_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.cache_read_tokens).saturating_add(if self.cache_write_known {
            self.cache_write_tokens
        } else {
            0
        })
    }
}

/// Logical prepared model request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PreparedRequest {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub step_id: StepId,
    pub provider_id: ProviderId,
    pub model_id: String,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    pub quota_bucket_id: QuotaBucketId,
    pub system_layers: Vec<String>,
    pub messages: Vec<Message>,
    pub tools_schema: Value,
    pub max_output_tokens: u64,
}

/// Ephemeral provenance for the leading, host-assembled standing instructions.
/// No extra text, digest or layout marker is sent to the provider or persisted.
#[derive(Clone, Copy, Debug)]
pub struct StableDeveloperPrefix {
    layer_count: usize,
    revision: blake3::Hash,
}

impl StableDeveloperPrefix {
    pub fn capture(standing_layers: &[String]) -> Option<Self> {
        standing_layers
            .iter()
            .any(|layer| !layer.is_empty())
            .then(|| Self { layer_count: standing_layers.len(), revision: Self::revision(standing_layers) })
    }

    pub fn split_verified<'a>(&self, layers: &'a [String]) -> Option<(&'a [String], &'a [String])> {
        let (standing, dynamic) = layers.split_at_checked(self.layer_count)?;
        (Self::revision(standing) == self.revision).then_some((standing, dynamic))
    }

    fn revision(layers: &[String]) -> blake3::Hash {
        let mut digest = blake3::Hasher::new_derive_key("minar/standing-developer-prefix/v1");
        for layer in layers {
            digest.update(&(layer.len() as u64).to_le_bytes());
            digest.update(layer.as_bytes());
        }
        digest.finalize()
    }
}

/// Wire-ready request payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireRequest {
    pub request_key: String,
    pub provider_id: ProviderId,
    pub model_id: String,
    pub wire_hash: String,
    pub payload: Value,
}

/// Specification to open a persistent backend session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenSession {
    pub session_id: SessionId,
    pub provider_id: ProviderId,
    pub model_id: String,
    pub thinking: ThinkingLevel,
    pub workspace_root: String,
    pub system_layers: Vec<String>,
    pub tools_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_checkpoint_ref: Option<String>,
}

/// Opened backend session metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedBackend {
    pub session_id: SessionId,
    pub provider_id: ProviderId,
    pub capabilities: RequestCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_session_ref: Option<String>,
}

/// Control command sent to a running session backend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendCommand {
    CancelStep {
        run_id: RunId,
        step_id: StepId,
    },
    Steer {
        run_id: RunId,
        text: String,
    },
    RewindTo {
        checkpoint_id: CheckpointId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_checkpoint_ref: Option<String>,
        system_squash: String,
    },
    UpdateThinking {
        thinking: ThinkingLevel,
    },
    Shutdown,
}

/// Acknowledgment from a backend control command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendAck {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ack_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

const INVALID_TOOL_ARGUMENTS: &str = "_invalid_arguments";

/// Decode a streamed tool call's arguments. A cut-off or malformed call becomes a small marker, so
/// the runner can answer that one call with an error instead of the whole run failing.
pub fn decode_tool_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return serde_json::json!({});
    }
    serde_json::from_str(raw).unwrap_or_else(
        |err| serde_json::json!({ INVALID_TOOL_ARGUMENTS: format!("{err} ({} bytes received)", raw.len()) }),
    )
}

/// The error text for a call whose arguments could not be decoded. It never varies, so the
/// repeated-failure guard can recognise a model that keeps sending cut-off calls.
pub fn invalid_tool_arguments(input: &Value) -> Option<&'static str> {
    let fields = input.as_object().filter(|fields| fields.len() == 1)?;
    fields.get(INVALID_TOOL_ARGUMENTS)?;
    Some("INVALID_ARGUMENT: the tool arguments were cut off or are not valid JSON, so nothing ran. Send the call again with complete arguments; split large content into several smaller calls.")
}

/// Streaming event emitted by a RequestProvider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelEvent {
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    /// Live-only thinking progress update (never persisted as durable message.part).
    ThinkingProgress {
        estimated_tokens: u64,
    },
    ToolCall {
        call_id: CallId,
        name: String,
        input: Value,
    },
    /// A signed reasoning block that has to go back unchanged: Anthropic thinking with its signature,
    /// redacted thinking, or a reasoning item of the Responses API.
    /// Captured opaque native item for verbatim replay (e.g. Anthropic thinking+signature / Responses reasoning item).
    NativeItemCaptured {
        item: NativeItem,
    },
    Usage {
        usage: TokenUsage,
    },
    /// Input-side context size for one model request, for display only.
    ContextSnapshot {
        input_tokens: u64,
    },
    /// Cache usage of one real request inside a native turn, not cumulative metering.
    RequestCacheUsage {
        cache_read_tokens: u64,
        cache_write_tokens: u64,
    },
    /// Cumulative snapshot of reported usage so far; replaced by final Usage, not a context-window sample.
    PartialUsage {
        usage: TokenUsage,
    },
    Finished {
        finish_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_finish_reason: Option<String>,
    },
}

/// Streaming event emitted by a SessionBackend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum BackendEvent {
    Model(ModelEvent),
    /// In-process usage for the direct AGY subagent stream only.
    #[serde(skip)]
    AgyUsage {
        usage: TokenUsage,
        turn_total: bool,
    },
    CheckpointCaptured {
        backend_checkpoint_ref: String,
    },
    StateChanged {
        state: String,
    },
    Warning {
        message: String,
    },
}

/// Provider and backend boundary error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderError {
    #[error("provider auth required: {message}")]
    AuthRequired { message: String },
    #[error("rate limited (retry_after_ms={retry_after_ms:?}): {message}")]
    RateLimited {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
    },
    #[error("capability unsupported: {capability}")]
    CapabilityUnsupported { capability: String },
    #[error("transport error: {message}")]
    Transport { message: String, retryable: bool },
    #[error("protocol error: {message}")]
    Protocol { message: String },
    #[error("cancelled")]
    Cancelled,
}

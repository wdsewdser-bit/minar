//! 后端与供应商纯数据契约（SPEC 3.2）。
//! 注意：依赖异步 Stream / CancellationToken 的核心 trait
//! （RequestProvider、SessionBackendFactory、BackendControl）定义在 harness-providers crate，
//! 本包不引入 tokio/futures/tokio-util，仅冻结零生命周期 'a 的共享数据结构。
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
    /// LoopBackend：API 直连直接回退消息数组 / Direct array rewind.
    NativeArrayRewind,
    /// claude-bridge：优先调用官方 SDK resumeSessionAt(uuid) 或 CLI --resume-session-at / SDK resumeSessionAt rewind.
    ResumeSessionAt,
    /// agy-bridge：仅换窗重建（不做窗口内 Rewind-Squash；微窗口默认关闭，仅在显式配置时启用）/ Handoff-only rebuild (micro-window disabled by default).
    MicroWindowRebuild,
}

/// 思考文本输出可用性 / Availability of thinking text in backend output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingTextAvailability {
    /// 总是可用（原生 API 返回完整思考文本）/ Always returned in stream.
    Always,
    /// 尽力获取（如 AGY CLI stream-json 不直接给文本，仅在部分转写日志中偶现）/ Best-effort only.
    BestEffort,
    /// 不可获取（如 Claude CLI 流中思考文本为空、仅含签名）/ Never available in stream.
    Never,
}

/// 后端请求能力声明（lossless_thinking_switch 默认为 false）/ Provider request capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestCapabilities {
    /// 是否支持视觉输入 / Whether image/vision blocks are supported.
    pub supports_vision: bool,
    /// 是否支持显式缓存断点标记 / Whether explicit cache breakpoints are supported.
    pub supports_explicit_cache_breakpoints: bool,
    /// 同模型中途修改思考档位时是否保证不破坏前缀缓存（默认 false）/ Lossless thinking switch flag.
    pub lossless_thinking_switch: bool,
    /// 该后端对应的闪回策略 / Rewind-Squash strategy for this backend.
    pub squash_strategy: SquashStrategy,
    /// 窗口内是否支持回合后剥离历史 thinking（桥接 false，原生 API true）/ Whether historical thinking can be stripped in-window.
    pub can_strip_thinking_in_window: bool,
    /// 是否也能剥离尚未结束用户回合的思考 / Whether in-window stripping may also remove active-turn thinking.
    #[serde(default)]
    pub can_strip_thinking_mid_tool_loop: bool,
    /// 空闲边界是否支持尾部剥离同会话转写中的思考块（claude-bridge 为 true，agy-bridge 与原生 API 为 false）/ Whether Idle-boundary transcript tail-stripping of thinking is supported.
    pub can_tail_strip_thinking: bool,
    /// 闪回能力在运行时是否可用（桥接启动自检结果；失败时退化为仅换窗瘦身并告警）/ Runtime self-check result for rewind availability.
    pub rewind_available: bool,
    /// 通道缓存有效期（秒）；0 表示未指定，不能据此判定缓存过期。
    /// Per-channel cache TTL in seconds; zero means unspecified, not immediately expired.
    pub cache_ttl_secs: u64,
    /// 思考文本流可用性 / Availability of thinking text in backend output.
    pub thinking_text_available: ThinkingTextAvailability,
    /// 历史思考 token 是否计入后续请求输入 / Whether historical thinking tokens count in later input.
    pub thinking_counts_in_later_input: bool,
    /// 用量统计是否回报缓存写入 token（AGY 为 false，记为未知不估算）/ Whether cache write tokens are reported.
    pub reports_cache_write: bool,
    /// 命中前缀缓存的最小前缀 token 门槛（如 AGY 约 1024）/ Minimum prefix tokens required for cache hit.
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
    /// Claude 官方订阅桥接能力预设（TTL 3600s；窗口内不剥离 thinking；Opus/Fable 切思考待 W13 前探针，保守默认 false）。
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

    /// 官方 agy CLI 桥接能力预设（不做 Rewind-Squash；不可剥离思考；不回报缓存写；最小缓存前缀约 1024）。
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

    /// 原生 HTTP API 直连能力预设（支持回合后剥离 thinking 与显式缓存断点，TTL 按供应商配置）。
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
/// 步级控制粒度 / Step-level control granularity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ControlLevel {
    Request,
    Cooperative,
    Turn,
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

/// 规范化 Token 用量统计 / Normalized token usage report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// 缓存写入 Token 是否由供应商明确报告（false 表示未知，禁止与明确报告为 0 混淆）。
    /// Whether cache write tokens were explicitly reported by the provider (false => unknown, not zero).
    #[serde(default)]
    pub cache_write_known: bool,
    /// 5 分钟 TTL 缓存写入 Token 分项（如 Anthropic ephemeral_5m_input_tokens）。
    /// 5-minute TTL cache write token breakdown (e.g. Anthropic ephemeral_5m_input_tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_5m_tokens: Option<u64>,
    /// 1 小时 TTL 缓存写入 Token 分项（如 Anthropic ephemeral_1h_input_tokens）。
    /// 1-hour TTL cache write token breakdown (e.g. Anthropic ephemeral_1h_input_tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    /// OpenAI Responses 30-minute writes; distinct from Anthropic 5m/1h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_30m_tokens: Option<u64>,
    /// OpenAI Responses 12-hour writes; distinct from Anthropic 5m/1h.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_12h_tokens: Option<u64>,
    /// 本次请求解析出的归属配额桶 ID / Resolved quota bucket ID for this request.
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

/// 逻辑层准备好的请求（尚未序列化为具体厂商 wire 格式）/ Logical prepared model request.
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

/// 准备发往网络/子进程边界的线格式请求 / Wire-ready request payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireRequest {
    pub request_key: String,
    pub provider_id: ProviderId,
    pub model_id: String,
    pub wire_hash: String,
    pub payload: Value,
}

/// 打开持久会话后端的规格 / Specification to open a persistent backend session.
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

/// 已打开后端句柄描述（纯数据部分）/ Opened backend session metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedBackend {
    pub session_id: SessionId,
    pub provider_id: ProviderId,
    pub capabilities: RequestCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_session_ref: Option<String>,
}

/// 发送给后端控制面的命令 / Control command sent to a running session backend.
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

/// 后端控制命令确认 / Acknowledgment from a backend control command.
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

/// 无状态模型流事件 / Streaming event emitted by a RequestProvider.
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
    /// 原生可验证推理/签名块捕获（如 Anthropic thinking+signature / redacted_thinking 或 OpenAI Responses reasoning item）。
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

/// 会话级后端流事件 / Streaming event emitted by a SessionBackend.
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

/// 后端/供应商错误 / Provider and backend boundary error.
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

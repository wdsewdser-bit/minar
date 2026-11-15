//! 后端与供应商纯数据类型（SPEC 3.2）。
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

use crate::events::Message;
use crate::ids::{CallId, CheckpointId, ProviderId, QuotaBucketId, RunId, SessionId, StepId};
use crate::tiers::{ThinkingLevel, Tier};

/// 闪回折叠执行策略 / Rewind-Squash execution strategy per backend track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SquashStrategy {
    /// LoopBackend：API 直连直接回退消息数组 / Direct array rewind.
    NativeArrayRewind,
    /// claude-bridge：调用官方 SDK resumeSessionAt(uuid) / SDK resumeSessionAt rewind.
    ResumeSessionAt,
    /// agy-bridge：依靠源头输出压缩与微窗口重建 / Micro-window rebuild.
    MicroWindowRebuild,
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
}

impl Default for RequestCapabilities {
    fn default() -> Self {
        Self {
            supports_vision: false,
            supports_explicit_cache_breakpoints: false,
            lossless_thinking_switch: false,
            squash_strategy: SquashStrategy::NativeArrayRewind,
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

/// 规范化 Token 用量统计 / Normalized token usage report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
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
    ToolCall {
        call_id: CallId,
        name: String,
        input: Value,
    },
    Usage {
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

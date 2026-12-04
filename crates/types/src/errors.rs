//! 协议错误码（1.7）与反向拒绝机器码（1.8）。
//! Protocol JSON-RPC error codes (1.7) and deterministic rejection codes (1.8).

use std::fmt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// JSON-RPC 2.0 标准与业务错误码（对应 SPEC 1.7）。
/// Standard and domain-specific JSON-RPC 2.0 error codes (SPEC 1.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RpcErrorCode {
    /// -32700：JSON 解析失败 / Invalid JSON payload.
    ParseError,
    /// -32600：非法请求或重复未完成 id / Invalid request or duplicate inflight id.
    InvalidRequest,
    /// -32601：方法不存在 / RPC method not found.
    MethodNotFound,
    /// -32602：参数校验失败 / Invalid method parameters.
    InvalidParams,
    /// -32603：服务端内部错误 / Internal server error.
    InternalError,
    /// -32001：未认证 / Client is unauthenticated.
    Unauthenticated,
    /// -32002：权限不足 / Missing required device scope or permission.
    Forbidden,
    /// -32003：协议版本不支持 / Unsupported protocol version.
    VersionUnsupported,
    /// -32004：资源未找到 / Target resource not found.
    NotFound,
    /// -32005：修订版本冲突 / Expected sequence or revision mismatch.
    RevisionConflict,
    /// -32006：目标繁忙 / Target session or resource is busy.
    Busy,
    /// -32007：能力不支持 / Requested capability is unsupported.
    CapabilityUnsupported,
    /// -32008：预算耗尽 / Token or cost budget exhausted.
    BudgetExhausted,
    /// -32009：幂等命令冲突 / Same command.id with different canonical params.
    CommandConflict,
    /// -32010：命令已过期 / Command timestamp or replay window expired.
    CommandExpired,
    /// -32011：需要重置订阅 / Client state reset required.
    ResetRequired,
    /// -32012：重连游标已过期 / Resume cursor has expired.
    CursorExpired,
    /// -32013：重连游标超前 / Resume cursor is ahead of server stream.
    CursorAhead,
    /// -32014：工作区写租约跨会话冲突 / Cross-session workspace lease conflict.
    WorkspaceConflict,
    /// -32015：后端供应商需要重新认证 / Provider authentication required.
    ProviderAuthRequired,
    /// -32016：触发速率限制 / Rate limited by server or upstream provider.
    RateLimited,
    /// -32017：存储空间已满 / Disk or blob storage full.
    StorageFull,
    /// -32018：操作状态不确定（崩溃恢复）/ Operation outcome uncertain after crash.
    OperationUncertain,
    /// -32019：业务规则校验失败 / Domain validation failed.
    ValidationFailed,
}

impl RpcErrorCode {
    /// 全部 1.7 错误码列表 / Complete list of SPEC 1.7 RPC error codes.
    pub const ALL: &'static [RpcErrorCode] = &[
        Self::ParseError,
        Self::InvalidRequest,
        Self::MethodNotFound,
        Self::InvalidParams,
        Self::InternalError,
        Self::Unauthenticated,
        Self::Forbidden,
        Self::VersionUnsupported,
        Self::NotFound,
        Self::RevisionConflict,
        Self::Busy,
        Self::CapabilityUnsupported,
        Self::BudgetExhausted,
        Self::CommandConflict,
        Self::CommandExpired,
        Self::ResetRequired,
        Self::CursorExpired,
        Self::CursorAhead,
        Self::WorkspaceConflict,
        Self::ProviderAuthRequired,
        Self::RateLimited,
        Self::StorageFull,
        Self::OperationUncertain,
        Self::ValidationFailed,
    ];

    /// 返回 JSON-RPC 数值错误码 / Return the numeric JSON-RPC error code.
    pub const fn code(self) -> i32 {
        match self {
            Self::ParseError => -32700,
            Self::InvalidRequest => -32600,
            Self::MethodNotFound => -32601,
            Self::InvalidParams => -32602,
            Self::InternalError => -32603,
            Self::Unauthenticated => -32001,
            Self::Forbidden => -32002,
            Self::VersionUnsupported => -32003,
            Self::NotFound => -32004,
            Self::RevisionConflict => -32005,
            Self::Busy => -32006,
            Self::CapabilityUnsupported => -32007,
            Self::BudgetExhausted => -32008,
            Self::CommandConflict => -32009,
            Self::CommandExpired => -32010,
            Self::ResetRequired => -32011,
            Self::CursorExpired => -32012,
            Self::CursorAhead => -32013,
            Self::WorkspaceConflict => -32014,
            Self::ProviderAuthRequired => -32015,
            Self::RateLimited => -32016,
            Self::StorageFull => -32017,
            Self::OperationUncertain => -32018,
            Self::ValidationFailed => -32019,
        }
    }

    /// 返回规范大写蛇形错误名称 / Return the canonical SCREAMING_SNAKE_CASE error name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ParseError => "PARSE_ERROR",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::MethodNotFound => "METHOD_NOT_FOUND",
            Self::InvalidParams => "INVALID_PARAMS",
            Self::InternalError => "INTERNAL_ERROR",
            Self::Unauthenticated => "UNAUTHENTICATED",
            Self::Forbidden => "FORBIDDEN",
            Self::VersionUnsupported => "VERSION_UNSUPPORTED",
            Self::NotFound => "NOT_FOUND",
            Self::RevisionConflict => "REVISION_CONFLICT",
            Self::Busy => "BUSY",
            Self::CapabilityUnsupported => "CAPABILITY_UNSUPPORTED",
            Self::BudgetExhausted => "BUDGET_EXHAUSTED",
            Self::CommandConflict => "COMMAND_CONFLICT",
            Self::CommandExpired => "COMMAND_EXPIRED",
            Self::ResetRequired => "RESET_REQUIRED",
            Self::CursorExpired => "CURSOR_EXPIRED",
            Self::CursorAhead => "CURSOR_AHEAD",
            Self::WorkspaceConflict => "WORKSPACE_CONFLICT",
            Self::ProviderAuthRequired => "PROVIDER_AUTH_REQUIRED",
            Self::RateLimited => "RATE_LIMITED",
            Self::StorageFull => "STORAGE_FULL",
            Self::OperationUncertain => "OPERATION_UNCERTAIN",
            Self::ValidationFailed => "VALIDATION_FAILED",
        }
    }

    /// 按数值反查枚举 / Look up enum variant by numeric JSON-RPC code.
    pub const fn from_code(code: i32) -> Option<Self> {
        match code {
            -32700 => Some(Self::ParseError),
            -32600 => Some(Self::InvalidRequest),
            -32601 => Some(Self::MethodNotFound),
            -32602 => Some(Self::InvalidParams),
            -32603 => Some(Self::InternalError),
            -32001 => Some(Self::Unauthenticated),
            -32002 => Some(Self::Forbidden),
            -32003 => Some(Self::VersionUnsupported),
            -32004 => Some(Self::NotFound),
            -32005 => Some(Self::RevisionConflict),
            -32006 => Some(Self::Busy),
            -32007 => Some(Self::CapabilityUnsupported),
            -32008 => Some(Self::BudgetExhausted),
            -32009 => Some(Self::CommandConflict),
            -32010 => Some(Self::CommandExpired),
            -32011 => Some(Self::ResetRequired),
            -32012 => Some(Self::CursorExpired),
            -32013 => Some(Self::CursorAhead),
            -32014 => Some(Self::WorkspaceConflict),
            -32015 => Some(Self::ProviderAuthRequired),
            -32016 => Some(Self::RateLimited),
            -32017 => Some(Self::StorageFull),
            -32018 => Some(Self::OperationUncertain),
            -32019 => Some(Self::ValidationFailed),
            _ => None,
        }
    }
}

impl fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.code())
    }
}

/// 宿主工具与状态机反向拒绝码（对应 SPEC 1.8）。
/// Deterministic negative rejection codes for host tools & state machine (SPEC 1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RejectionCode {
    /// expected_rev 与磁盘文件 BLAKE3 前 8 位短哈希不符 / File short BLAKE3 revision mismatch.
    StaleRevision,
    /// old_anchor 在指定行号范围内不唯一或不匹配 / Anchor missing or ambiguous in range.
    AnchorMismatch,
    /// 旧版理由校验拒绝码，保留用于读取历史数据 / Legacy rationale rejection code retained for historical data.
    MissingRationale,
    /// 显式指定的 model 不在已启用/已认证模型池中 / Requested model not in enabled/authed pool.
    UnavailableModelOverride,
    /// enable_silent_preflight 开启时批次预检报真实错误 / Batch preflight failed; disallow squash.
    PreflightFailedNoSquash,
    /// 纯只读事务且未显式请求折叠 / Readonly transaction skips auto rewind-squash.
    ReadonlyTxNoAutoSquash,
    /// low 档连续报错触发防滑坡提档至 med / Anti-slump guard escalated tier from low to med.
    SlumpGuardEscalated,
    /// <note> 的 evidence_seq 不存在或不属于当前会话 / Invalid or cross-session note evidence seq.
    InvalidNoteEvidence,
    /// 同一工作区已有未释放的写租约 / Workspace write lease already held.
    WorkspaceLocked,
    /// 恢复目标文件在计划后被外部修改 / Target file externally modified before restore apply.
    RestoreExternalModified,
    /// 崩溃重启后发现工具调用与文件变更处于不确定态 / Uncertain tool/file state after daemon crash.
    OperationUncertain,
}

impl RejectionCode {
    /// 全部 1.8 反向拒绝码列表 / Complete list of SPEC 1.8 rejection codes.
    pub const ALL: &'static [RejectionCode] = &[
        Self::StaleRevision,
        Self::AnchorMismatch,
        Self::MissingRationale,
        Self::UnavailableModelOverride,
        Self::PreflightFailedNoSquash,
        Self::ReadonlyTxNoAutoSquash,
        Self::SlumpGuardEscalated,
        Self::InvalidNoteEvidence,
        Self::WorkspaceLocked,
        Self::RestoreExternalModified,
        Self::OperationUncertain,
    ];

    /// 返回规范大写蛇形拒绝码名 / Return the canonical SCREAMING_SNAKE_CASE code name.
    pub const fn code_name(self) -> &'static str {
        match self {
            Self::StaleRevision => "STALE_REVISION",
            Self::AnchorMismatch => "ANCHOR_MISMATCH",
            Self::MissingRationale => "MISSING_RATIONALE",
            Self::UnavailableModelOverride => "UNAVAILABLE_MODEL_OVERRIDE",
            Self::PreflightFailedNoSquash => "PREFLIGHT_FAILED_NO_SQUASH",
            Self::ReadonlyTxNoAutoSquash => "READONLY_TX_NO_AUTO_SQUASH",
            Self::SlumpGuardEscalated => "SLUMP_GUARD_ESCALATED",
            Self::InvalidNoteEvidence => "INVALID_NOTE_EVIDENCE",
            Self::WorkspaceLocked => "WORKSPACE_LOCKED",
            Self::RestoreExternalModified => "RESTORE_EXTERNAL_MODIFIED",
            Self::OperationUncertain => "OPERATION_UNCERTAIN",
        }
    }
}

impl fmt::Display for RejectionCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code_name())
    }
}

/// 结构化反向拒绝错误载荷 / Structured deterministic rejection error payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Error)]
#[error("{code}: {message}")]
pub struct RejectionError {
    pub code: RejectionCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

impl RejectionError {
    /// 构造无附加细节的拒绝错误 / Create a rejection error without extra detail.
    pub fn new(code: RejectionCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// 附带结构化调试/恢复信息 / Attach structured diagnostic detail.
    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// RPC 结构化错误对象 / Structured JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Error)]
#[error("{code_name} ({code}): {message}")]
pub struct RpcErrorPayload {
    pub code: i32,
    pub code_name: RpcErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl RpcErrorPayload {
    /// 从 RpcErrorCode 构造载荷 / Build a payload from an RpcErrorCode.
    pub fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: code.code(),
            code_name: code,
            message: message.into(),
            data: None,
        }
    }
}

//! Protocol JSON-RPC error codes (1.7) and deterministic rejection codes (1.8).

use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// Standard and domain-specific JSON-RPC 2.0 error codes (SPEC 1.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RpcErrorCode {
    /// Invalid JSON payload.
    ParseError,
    /// Invalid request or duplicate inflight id.
    InvalidRequest,
    /// RPC method not found.
    MethodNotFound,
    /// Invalid method parameters.
    InvalidParams,
    /// Internal server error.
    InternalError,
    /// Client is unauthenticated.
    Unauthenticated,
    /// Missing required device scope or permission.
    Forbidden,
    /// Unsupported protocol version.
    VersionUnsupported,
    /// Target resource not found.
    NotFound,
    /// Expected sequence or revision mismatch.
    RevisionConflict,
    /// Target session or resource is busy.
    Busy,
    /// Requested capability is unsupported.
    CapabilityUnsupported,
    /// Token or cost budget exhausted.
    BudgetExhausted,
    /// Same command.id with different canonical params.
    CommandConflict,
    /// Command timestamp or replay window expired.
    CommandExpired,
    /// Client state reset required.
    ResetRequired,
    /// Resume cursor has expired.
    CursorExpired,
    /// Resume cursor is ahead of server stream.
    CursorAhead,
    /// Cross-session workspace lease conflict.
    WorkspaceConflict,
    /// Provider authentication required.
    ProviderAuthRequired,
    /// Rate limited by server or upstream provider.
    RateLimited,
    /// Disk or blob storage full.
    StorageFull,
    /// Operation outcome uncertain after crash.
    OperationUncertain,
    /// Domain validation failed.
    ValidationFailed,
}

impl RpcErrorCode {
    /// Complete list of SPEC 1.7 RPC error codes.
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

    /// Return the numeric JSON-RPC error code.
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

    /// Return the canonical SCREAMING_SNAKE_CASE error name.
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
}

impl fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.code())
    }
}

/// Deterministic negative rejection codes for host tools & state machine (SPEC 1.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum RejectionCode {
    /// File short BLAKE3 revision mismatch.
    StaleRevision,
    /// Anchor missing or ambiguous in range.
    AnchorMismatch,
    /// Legacy rationale rejection code retained for historical data.
    MissingRationale,
    /// The requested model is not enabled, or its provider is not signed in.
    UnavailableModelOverride,
    /// Batch preflight failed; disallow squash.
    PreflightFailedNoSquash,
    /// Readonly transaction skips auto rewind-squash.
    ReadonlyTxNoAutoSquash,
    /// Anti-slump guard escalated tier from low to med.
    SlumpGuardEscalated,
    /// Invalid or cross-session note evidence seq.
    InvalidNoteEvidence,
    /// Workspace write lease already held.
    WorkspaceLocked,
    /// Target file externally modified before restore apply.
    RestoreExternalModified,
    /// After a crash it is unknown whether the tool call or the file change took effect.
    OperationUncertain,
}

impl RejectionCode {
    /// Complete list of SPEC 1.8 rejection codes.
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

    /// Return the canonical SCREAMING_SNAKE_CASE code name.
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

/// Structured deterministic rejection error payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Error)]
#[error("{code}: {message}")]
pub struct RejectionError {
    pub code: RejectionCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

impl RejectionError {
    /// Create a rejection error without extra detail.
    pub fn new(code: RejectionCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), detail: None }
    }

    /// Attach structured diagnostic detail.
    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

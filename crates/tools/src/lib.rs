//! harness-tools：宿主文件工具网关、两阶段 BLAKE3 快照日志与批次静默预检（W04）。
//! harness-tools: host file tool gateway, two-phase BLAKE3 snapshot journal, and batch silent preflight (W04).

pub mod files;
pub mod gateway;
pub mod journal;
pub mod preflight;

use harness_store::StoreError;
use harness_types::{RejectionCode, RejectionError};
use serde_json::Value;
use thiserror::Error;

pub use files::{
    atomic_remove_file, atomic_write_bytes, compute_blake3, grep_workspace, read_file,
    resolve_workspace_path, EditHunk, GrepContextLine, GrepMatch, GrepOptions, GrepResult,
    OutlineEntry, ReadOptions, ReadResult, WorkspacePath, WriteOptions,
};
pub use gateway::{
    BatchOptions, BatchOutcome, BatchReport, BatchSession, FileMutationResult, ToolGateway,
};
pub use journal::{
    ChangeJournal, ChangeOperation, ChangePhase, JournalEntry, RollbackConflict, RollbackReport,
};
pub use preflight::{
    classify_node_output, classify_rustfmt_output, detect_rust_edition, run_command_with_timeout,
    run_preflight_gate, safe_cli_path_arg, CommandExecOutcome, DefaultPreflightChecker,
    PreflightChecker, PreflightDiagnostic, PreflightOutcome, PreflightStatus,
    SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner, SystemSyntaxToolRunner,
    TierCheckResult, TouchedFile, UnavailableSyntaxToolRunner,
};

/// 工具层统一错误类型 / Unified error type for harness-tools.
#[derive(Debug, Error)]
pub enum ToolsError {
    /// 对应 SPEC 1.8 的确定性反向拒绝错误 / Deterministic negative rejection error (SPEC 1.8).
    #[error("{0}")]
    Rejection(#[from] RejectionError),
    /// 来自 harness-store 的存储层错误 / Persistence error from harness-store.
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    /// 本地文件系统 I/O 错误 / Local filesystem I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON 序列化/反序列化错误 / JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// 参数校验失败 / Invalid tool argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// 路径试图越出工作区根目录 / Path escapes workspace root.
    #[error("path escapes workspace root: {path}")]
    PathEscape { path: String },
    /// 目标文件不存在 / Target file not found.
    #[error("file not found: {path}")]
    NotFound { path: String },
}

impl ToolsError {
    /// 若为 1.8 节反向拒绝错误，返回对应机器码 / Return the deterministic RejectionCode if applicable.
    pub fn rejection_code(&self) -> Option<RejectionCode> {
        match self {
            Self::Rejection(err) => Some(err.code),
            _ => None,
        }
    }

    /// 若为反向拒绝错误，返回结构化附带详情 / Return structured rejection detail if present.
    pub fn rejection_detail(&self) -> Option<&Value> {
        match self {
            Self::Rejection(err) => err.detail.as_ref(),
            _ => None,
        }
    }

    /// 构造带详情的反向拒绝错误 / Construct a deterministic rejection error with structured detail.
    pub fn rejected(code: RejectionCode, message: impl Into<String>, detail: Value) -> Self {
        Self::Rejection(RejectionError::new(code, message).with_detail(detail))
    }
}

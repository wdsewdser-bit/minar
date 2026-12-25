//! The tools of the host: files with a journal and an undo, commands, daemons, scripts, MCP servers and the browser.

mod apply_patch;
mod attachment_reads;
mod background;
pub mod browser;
pub mod daemon;
pub mod exec;
pub mod files;
pub mod gateway;
mod image_reads;
mod images;
pub mod jobs;
mod journal;
pub mod mcp;
mod model_view;
mod outline;
pub mod output_limit;
mod output_summary;
pub mod preflight;
mod process_guard;
pub mod process_tree;
mod proof_carrying_patch;
mod read_many;
pub mod receipt_facts;
pub mod report_images;
pub mod run_code;
mod session_events;
pub mod targeted_verify;
mod text_codec;
mod trace_bundling;

use harness_store::StoreError;
use harness_types::{RejectionCode, RejectionError};
use serde_json::Value;
use thiserror::Error;

pub use apply_patch::patch_paths;
pub use background::{reap_background, BackgroundOnSessionEnd, BackgroundOwner};
pub use daemon::{DaemonLogsOptions, DaemonManager, DaemonStartOptions, DaemonStatus, LogStream};
pub use exec::{execute_bash, BashOptions, BashResult, BashShell, ExecStatus};
pub use files::{
    atomic_remove_file, atomic_write_bytes, compute_blake3, glob_workspace, glob_workspace_with_cancel, grep_workspace,
    grep_workspace_with_cancel, read_file, read_file_with_cancel, resolve_workspace_path, EditHunk, GlobOptions,
    GrepOptions, ReadOptions, WorkspacePath, WriteOptions,
};
pub use gateway::{BashCall, BatchOptions, BatchReport, FileMutationResult, ToolGateway};
pub use harness_store::EvidenceHandleMeta;
pub use jobs::{AbortHook, CancelToken, HotDrainSignal, JobKind, JobRecord, JobRegistry, JobState};
pub use journal::{ChangeJournal, ChangeOperation, ChangePhase};
pub use model_view::{
    classic_read_preview, compact_file_mutation_ack, project_file_mutation_ack, project_run_code_logs_for_model,
    project_tool_result, project_tool_result_js_additive, project_tool_result_with_context, run_code_model_text,
};
pub use preflight::{
    broken_json_since, run_preflight_gate, PreflightChecker, PreflightDiagnostic, PreflightOutcome, PreflightStatus,
    SyntaxCheck, SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner, TierCheckResult, TierLimit, TouchedFile,
};
pub use process_tree::{
    is_process_alive, run_command_in_job, spawn_in_job, terminate_process_tree_toolhelp, JobAssigner, JobObject,
    ProcessControlHooks, ProcessTreeRunConfig, ProcessTreeStatus, ThreadResumer,
};
pub use proof_carrying_patch::{exact_pytest_fixtures, verification_receipt_is_current};
pub use read_many::read_many;
pub use run_code::{
    encode_tools_error_info, RunCodeConfig, RunCodeErrorInfo, RunCodeExecOutcome, RunCodeHost, RunCodeRunner,
};

/// Hint suffix for PATH_ESCAPE messages.
fn path_escape_hint(root: &Option<String>) -> String {
    match root {
        Some(r) => format!(
            " (workspace root: {r}; use a path inside it, e.g. relative; put temp files inside the workspace such as ./.tmp/, or redirect in the h.bash shell command)"
        ),
        None => String::new(),
    }
}

/// Unified error type for harness-tools.
#[derive(Debug, Error)]
pub enum ToolsError {
    /// Deterministic negative rejection error (SPEC 1.8).
    #[error("{0}")]
    Rejection(#[from] RejectionError),
    /// Persistence error from harness-store.
    #[error("{}", store_error_text(.0))]
    Store(#[from] StoreError),
    /// Local filesystem I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Invalid tool argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Path escapes workspace root.
    #[error("path escapes workspace root: {path}{}", path_escape_hint(.root))]
    PathEscape { path: String, root: Option<String> },
    /// Target file not found.
    #[error("file not found: {path}")]
    NotFound { path: String },
    /// Managed daemon not found.
    #[error("daemon not found: {id}")]
    DaemonNotFound { id: String },
    /// Managed daemon with same id is already running.
    #[error("daemon already running: {id}")]
    DaemonAlreadyRunning { id: String },
    /// Permission gate denied the operation.
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// Operation cancelled by caller.
    #[error("cancelled: {0}")]
    Cancelled(String),
    /// Requested capability is unsupported.
    #[error("capability unsupported: {0}")]
    CapabilityUnsupported(String),
    /// run_code runner error.
    #[error("{code}: {message}")]
    RunCode { code: String, message: String },
}

/// A full disk is not transient: name it and the reserve instead of asking for a retry.
fn store_error_text(err: &StoreError) -> String {
    const MIB: u64 = 1024 * 1024;
    match err {
        StoreError::StorageFull { available_bytes, required_bytes } => format!(
            "文件操作未完成：数据盘空间不足（剩余 {} MB，本次需写入 {} KB，且须保留 {} MB）。重试无效，请先清理磁盘 / File operation incomplete: the data drive is low on space ({} MB free, {} KB to write, {} MB reserve). Retrying will not help until space is freed",
            available_bytes / MIB,
            required_bytes.div_ceil(1024),
            harness_store::blobs::DEFAULT_FAIL_CLOSED_FREE_BYTES / MIB,
            available_bytes / MIB,
            required_bytes.div_ceil(1024),
            harness_store::blobs::DEFAULT_FAIL_CLOSED_FREE_BYTES / MIB,
        ),
        _ => "文件操作未完成：本地存储暂时出错，请保留会话并重试；仍失败时查看服务诊断 / File operation incomplete: local storage failed; retain the session and retry, or inspect server diagnostics".to_owned(),
    }
}

impl ToolsError {
    /// Return the deterministic RejectionCode if applicable.
    pub fn rejection_code(&self) -> Option<RejectionCode> {
        match self {
            Self::Rejection(err) => Some(err.code),
            _ => None,
        }
    }

    /// Return structured rejection detail if present.
    pub fn rejection_detail(&self) -> Option<&Value> {
        match self {
            Self::Rejection(err) => err.detail.as_ref(),
            _ => None,
        }
    }

    /// Construct a deterministic rejection error with structured detail.
    pub fn rejected(code: RejectionCode, message: impl Into<String>, detail: Value) -> Self {
        Self::Rejection(RejectionError::new(code, message).with_detail(detail))
    }
}

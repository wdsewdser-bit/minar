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
            "The file operation was not finished: the data drive is low on space ({} MB free, {} KB to write, {} MB reserve). Trying again does not help until there is space",
            available_bytes / MIB,
            required_bytes.div_ceil(1024),
            harness_store::blobs::DEFAULT_FAIL_CLOSED_FREE_BYTES / MIB,
        ),
        _ => "The file operation was not finished: the local storage failed for a moment. Keep the session and try again; if it still fails, look at the diagnostics of the server".to_owned(),
    }
}

/// Makes a panic of a tool an error of this one call. One that unwinds further poisons the locks that are held around the
/// call, and then no later call of the session gets past them.
pub fn contain_panic<T>(tool: &str, call: impl FnOnce() -> Result<T, ToolsError>) -> Result<T, ToolsError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).unwrap_or_else(|panic| {
        let reason = harness_types::text::panic_message(panic);
        let message = format!("tool {tool} panicked: {reason}. Only this call failed: check what it has changed, then use other arguments or another tool");
        Err(ToolsError::RunCode { code: "TOOL_PANICKED".to_owned(), message })
    })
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

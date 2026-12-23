//! harness-tools：宿主文件工具网关、两阶段 BLAKE3 快照日志与批次静默预检（W04）。
//! harness-tools: host file tool gateway, two-phase BLAKE3 snapshot journal, and batch silent preflight (W04).

mod apply_patch;
pub mod browser;
pub mod daemon;
pub mod exec;
pub mod files;
mod text_codec;
pub mod output_limit;
mod image_reads;
mod attachment_reads;
mod background;
pub use background::{reap_background, BackgroundOnSessionEnd, BackgroundOwner};
pub mod gateway;
pub mod jobs;
pub mod journal;
pub mod mcp;
mod process_guard;
mod model_view;
mod read_many;
pub use read_many::read_many;
pub mod output_summary;
pub mod preflight;
pub mod proof_carrying_patch;
pub mod receipt_facts;
pub mod report_images;
pub mod run_code;
pub mod targeted_verify;
pub mod trace_bundling;
pub mod windows_process;

use harness_store::StoreError;
use harness_types::{RejectionCode, RejectionError};
use serde_json::Value;
use thiserror::Error;

pub use files::{
    atomic_remove_file, atomic_write_bytes, compute_blake3, glob_workspace,
    glob_workspace_with_cancel, grep_workspace, grep_workspace_with_cancel, read_file,
    read_file_slice_without_hash, read_file_with_cancel, resolve_workspace_path, EditHunk,
    GlobOptions, GlobResult, GrepContextLine, GrepMatch, GrepOptions, GrepResult, OutlineEntry,
    ReadOptions, ReadResult, WorkspacePath, WriteOptions,
};
pub use run_code::{
    encode_tools_error_info, NoopRunCodeHost, RunCodeConfig, RunCodeErrorInfo,
    RunCodeExecOutcome, RunCodeHost, RunCodeRunner,
};
pub use gateway::{
    BatchOptions, BatchOutcome, BatchReport, BatchSession, FileMutationResult, ToolGateway,
};
pub use harness_store::{
    EvidenceAnchor, EvidenceHandleMeta, EvidenceSlice, EvidenceSliceRequest, HandleEvidenceSlice,
    DEFAULT_MAX_HANDLE_READ_BYTES, DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES,
    MAX_EVIDENCE_SLICE_BYTES,
};
pub use journal::{
    ChangeJournal, ChangeOperation, ChangePhase, JournalEntry, RollbackConflict, RollbackReport,
};
pub use daemon::{
    utf8_safe_split_index, DaemonLogs, DaemonLogsOptions, DaemonManager, DaemonStartOptions,
    DaemonStatus, LogLine, LogRingBuffer, LogStream, DEFAULT_DAEMON_LOG_LINES,
    DEFAULT_DAEMON_LOG_TAIL, DEFAULT_DAEMON_MAX_LINE_BYTES,
};
pub use exec::{
    execute_bash, extract_error_context, fold_exit_zero_output, BashCompressConfig, BashOptions,
    BashResult, BashShell, ErrorExtract, ErrorSnippet, ExecStatus, DEFAULT_BASH_TIMEOUT,
    DEFAULT_ERROR_CONTEXT_RADIUS,
};
pub use jobs::{CancelToken, HotDrainSignal, JobKind, JobRecord, JobRegistry, JobState};
pub use model_view::{
    classic_read_preview, compact_file_mutation_ack,
    logs_truncated_hint, object_object_log_hint, project_file_mutation_ack,
    project_run_code_logs_for_model, project_tool_result,
    project_tool_result_js_additive, project_tool_result_with_context,
    project_tool_result_with_features, run_code_model_text,
};
pub use proof_carrying_patch::{
    create_patch_proof, exact_pytest_fixtures, verification_receipt_is_current, verify_patch_proof, CreatePatchProofOptions, FileVersionStamp,
    PatchProof, PatchProofCheckResult, PatchVerifyBinding, StaleFileInfo, VerifyPatchProofOptions,
};
pub use trace_bundling::{
    build_trace_bundle, extract_trace_frames, project_trace_bundle, TraceBundle,
    TraceBundleOptions, TraceFrameSnippet,
};
pub use targeted_verify::{
    execute_verify_targets, BaselineChanges, VerifyTargetsOptions, VerifyTargetsResult,
    DEFAULT_VERIFY_MAX_CAPTURE_BYTES, DEFAULT_VERIFY_TARGETS_TIMEOUT_MS,
    MAX_VERIFY_TARGETS_TIMEOUT_MS, TARGETED_VERIFY_SCOPE, TARGETED_VERIFY_SCOPE_NOTE,
};
pub use receipt_facts::{
    capture_workspace_snapshot, detect_selector_flags, is_generated_or_env_artifact,
    project_receipt_facts_for_tool, rebuild_receipt_facts, rebuild_receipt_facts_from_tool_states,
    sanitize_command, sanitize_env_map, AccessedRange, ChangeAttribution,
    ExecutionEnvironmentFact, FactBackedReceipt, FactCertainty, FileChangeFact,
    ModelVisibilityStatus, ModelVisibleRange, PtcHostCallRecord, ReceiptFacts, ReceiptJudgment,
    ReceiptRebuildInput, ReceiptToolRecord, VerifiedCoverageFact, WorkspaceTreeSnapshot,
};
pub use output_summary::{
    clamp_snippet_chars, normalize_summary_path, FailureSnippet,
    SummaryCounts, MAX_FAILURE_ITEMS, MAX_FAILURE_SNIPPET_CHARS,
};
pub use preflight::{
    broken_json_since, classify_node_output, classify_rustfmt_output, detect_rust_edition,
    parse_cargo_short_diagnostics, parse_tsc_diagnostics, run_command_with_deadline,
    run_command_with_deadline_cancel, run_command_with_timeout, run_command_with_timeout_clock,
    run_preflight_gate, run_preflight_gate_arc, run_preflight_gate_arc_with_cancel,
    run_preflight_gate_with_timeouts, run_tier2_compile_check, safe_cli_path_arg,
    CommandExecOutcome, DefaultPreflightChecker, PreflightChecker, PreflightDiagnostic,
    PreflightOutcome, PreflightStatus, SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner,
    SystemSyntaxToolRunner, TierCheckResult, TouchedFile, UnavailableSyntaxToolRunner,
    DEFAULT_SYNTAX_TOOL_TIMEOUT,
};
pub use windows_process::{
    decode_raw_output, is_process_alive, run_command_in_job, spawn_in_job, spawn_tree_with_hooks,
    terminate_process_tree_toolhelp, DecodedOutput, JobAssigner, JobObject, ProcessControlHooks,
    ProcessTreeOutcome, ProcessTreeRunConfig, ProcessTreeStatus, SpawnTreeOutcome,
    SystemJobAssigner, SystemThreadResumer, ThreadResumer, DEFAULT_CLEANUP_TIMEOUT,
    DEFAULT_MAX_CAPTURE_BYTES,
};

/// PATH_ESCAPE 提示后缀（含工作区根与建议）/ Hint suffix for PATH_ESCAPE messages.
fn path_escape_hint(root: &Option<String>) -> String {
    match root {
        Some(r) => format!(
            " (workspace root: {r}; use a path inside it, e.g. relative; put temp files inside the workspace such as ./.tmp/, or redirect in the h.bash shell command)"
        ),
        None => String::new(),
    }
}

/// 工具层统一错误类型 / Unified error type for harness-tools.
#[derive(Debug, Error)]
pub enum ToolsError {
    /// 对应 SPEC 1.8 的确定性反向拒绝错误 / Deterministic negative rejection error (SPEC 1.8).
    #[error("{0}")]
    Rejection(#[from] RejectionError),
    /// 来自 harness-store 的存储层错误 / Persistence error from harness-store.
    #[error("{}", store_error_text(.0))]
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
    #[error("path escapes workspace root: {path}{}", path_escape_hint(.root))]
    PathEscape { path: String, root: Option<String> },
    /// 目标文件不存在 / Target file not found.
    #[error("file not found: {path}")]
    NotFound { path: String },
    /// 守护进程不存在 / Managed daemon not found.
    #[error("daemon not found: {id}")]
    DaemonNotFound { id: String },
    /// 同名守护进程已在运行 / Managed daemon with same id is already running.
    #[error("daemon already running: {id}")]
    DaemonAlreadyRunning { id: String },
    /// 权限门禁拒绝 / Permission gate denied the operation.
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    /// 操作被取消 / Operation cancelled by caller.
    #[error("cancelled: {0}")]
    Cancelled(String),
    /// 能力未就绪或不支持 / Requested capability is unsupported.
    #[error("capability unsupported: {0}")]
    CapabilityUnsupported(String),
    /// run_code 执行器错误 / run_code runner error.
    #[error("{code}: {message}")]
    RunCode { code: String, message: String },
}

/// 磁盘不足时重试无效，必须直说原因和要腾出的空间 / A full disk is not transient: name it and the reserve instead of asking for a retry.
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

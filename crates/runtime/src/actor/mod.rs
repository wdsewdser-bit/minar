//! 会话 Actor 状态机与单任务消息循环（SPEC 0, 1.4, 3.2, W05）。
//! Session Actor state machine and single-task message loop (SPEC 0, 1.4, 3.2, W05).
//!
//! - 单任务持有全部会话可变状态（`SessionActorState`、`TierRouter`、`SlumpGuard`、待处理队列），无锁串行化回合；
//! - `CancelActiveTurn` 与 `GetSnapshot` 通过 `tokio::select!` 立即响应，绝不被运行中步骤或门禁等待阻塞；
//! - 回合结束时（无论成功、失败或取消）100% 调用 `TierRouter::on_turn_finished` 归还临时借调档位，
//!   并在 `Succeeded` 路径按 `evaluate_idle_squash_policy` 保护只读探查热缓存。


use std::collections::{BTreeSet, VecDeque};
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_core::Stream;
use harness_context::{
    assemble_rewind_squash, compute_handoff_input_usage, estimate_tokens,
    extract_notes_with_seqs, should_mark_tx_start, AssembledContext, HandoffAction,
    HandoffDecision, HandoffInputUsage, HandoffReason, HotFileEntry, LedgerNoteEntry,
    PreflightGateStatus, RewindSquashInput, SquashOutcome,
};
use harness_store::{Store, StoreError};
use harness_tools::ToolsError;
use harness_types::events::{
    PinTargetKind, PrefetchedSlice, PreflightCompileStatus, RunStatus,
};
use harness_types::backend::StableDeveloperPrefix;
use harness_types::features::tool_surface_for_features;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    BlobRef, Block, CallId, CheckpointId, DeviceId, EphemeralNotification, EpochId,
    HarnessFeatures, InputId, Message, MessageId, ModelEvent, ModelSelector, OperationId,
    OverrideDuration, PersistentEvent, PreparedRequest, Provenance, ProviderError, ProviderId,
    QuotaBucketId, RejectionError, RequestCapabilities, Role, RunId, SessionId, StepId,
    ThinkingLevel, Tier, TokenUsage, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::early_stop::{EarlyStopContext, EarlyStopDecision, CONTINUE_NOTE};

use crate::cache_guard::{
    CacheDowngradeEvent, CacheInvalidationGuard, CapabilityDowngradeStore, Clock, SystemClock,
};
use crate::policy::{
    evaluate_idle_squash_policy, IdleSquashContext, SquashDecision, SquashSkipReason,
};
use crate::rewind::{
    apply_checkpoint_sealed, execute_store_pin_toggle, execute_store_record_note,
    execute_store_revert, execute_store_rewind_squash, execute_store_skeletal_handoff,
    execute_store_upsert_hot_file, execute_store_upsert_hot_files, next_uid, persist_turn_commit_with_notifications, query_tx_writes_and_preflight,
    reconstruct_session_context_from_events, CheckpointEntry, ContextRevertMode, PinToggleOutcome,
    ReconstructedSessionContext, RevertOutcome, RevertRequest, RevertTarget,
    NotificationTurnCommit, StoreRewindSquashRequest, StoreTurnCommitRequest,
};
use crate::slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal};
use crate::tier_router::{
    OverrideOutcome, ResolvedModelTarget, RoutingMode, TierRouter, TierRouterConfig,
    TierRouterError,
};
use crate::tower::{
    ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot,
};


mod contracts;
mod handle;
#[macro_use]
mod turn_state;
mod keepalive;
mod step_input;
mod turn_lifecycle;
mod turn_finish;
mod context_ops;
mod stream_runner;
mod hot;
mod tool_images;

/// What the transcript carries to the model for a finished tool call.
fn model_tool_text(name: &str, output: String) -> String {
    match name {
        "run_code" => harness_tools::run_code_model_text(&output).unwrap_or(output),
        _ => output,
    }
}

pub use contracts::{
    WindowBoundary, WindowVerdict,
    AcceptedInputChannels, ActorCompactRequest, ActorRevertRequest, BoxFuture, CompactOutcome,
    ContextStateSnapshot, InputBoundary, InputDisposition, InputPolicy, ModelStream,
    RuntimeBackend, RuntimeError, SessionActorConfig, SessionActorSnapshot, SessionActorState,
    ToolExecResult, ToolOutputRecord, ToolRunner, TurnOutcome, TurnRequest, WindowUsageSource,
    DEFAULT_MAX_PENDING_TURNS, MAX_SAFETY_RETRIES, RUN_FINISHED_REASON_BLOCKER_PREFIX,
    RUN_FINISHED_REASON_CANCELLED, RUN_FINISHED_REASON_EMPTY_RESPONSE, RUN_FINISHED_REASON_FAILED,
    RUN_FINISHED_REASON_QUOTA_PAUSED, RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX,
    RUN_FINISHED_REASON_SUCCEEDED, RUN_FINISHED_REASON_TRUNCATED,
};
use contracts::{
    ActorCommand, DeferredInput, TurnReply,
    CANCEL_GRACE, MAX_AUTO_CONTINUES, SHUTDOWN_ABORT_TIMEOUT,
};

pub use handle::{SessionActorHandle, WeakSessionActorHandle};

pub use hot::ActorHandoff;
use hot::{FenceSlot, HotCommand};

use turn_state::{
    parse_tool_loop_diagnosis, partial_usage_gate_context, render_deferred_job,
    reply_closed_to_command, AbortOnDrop, ActiveProgress, ActiveTurn,
    CacheProbe, CacheRequestObservation, CollectedToolCall, InFlightDone, InFlightPhase,
    QueuedTurn, SessionActor, StepFailure, StepModelOutput, StreakAction, ToolBatch,
    ToolFailureStreak, DEFERRED_JOB_BATCH_BYTES, DEFERRED_JOB_BATCH_ROWS,
    DEFERRED_JOB_NOTE_OVERHEAD, TOOL_LOOP_DEFAULT_HINT,
    TOOL_LOOP_NUDGE,
};

use turn_lifecycle::{consult_prefix, parse_effort_selector, prune_read_reports};

pub(crate) use turn_finish::now_unix_ms_actor;
use turn_finish::{
    compute_exploration_tokens, estimate_local_window_tokens, estimate_serialized_window_bytes,
    is_safety_block, is_safety_block_error, truncation_reason,
};

use stream_runner::{
    collect_step, execute_backend_step, execute_shadow_consult, poll_inflight,
    recv_cache_observation,
};

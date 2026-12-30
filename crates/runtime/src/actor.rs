//! The session actor. One task owns all state that changes, so turns need no locks.
//!
//! - Cancelling a turn and reading a snapshot are answered at once; a running step or a waiting approval never delays
//!   them.
//! - Every turn gives back a model it had borrowed, however the turn ends (`TierRouter::on_turn_finished`).
//! - After a successful turn `evaluate_idle_squash_policy` decides whether to shrink the window; an exploration that
//!   only read keeps its warm cache.

use std::collections::{BTreeSet, VecDeque};
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_core::Stream;
use harness_context::{
    assemble_rewind_squash, compute_handoff_input_usage, estimate_tokens, extract_notes_with_seqs,
    should_mark_tx_start, AssembledContext, HandoffAction, HandoffDecision, HandoffInputUsage, HandoffReason,
    HotFileEntry, LedgerNoteEntry, PreflightGateStatus, RewindSquashInput, SquashOutcome,
};
use harness_store::{Store, StoreError};
use harness_tools::ToolsError;
use harness_types::backend::StableDeveloperPrefix;
use harness_types::events::{PinTargetKind, PreflightCompileStatus, RunStatus};
use harness_types::message::PrefetchedSlice;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::tool_schema::tool_surface_for_features;
use harness_types::{
    clock, BlobRef, Block, CallId, ChannelKind, CheckpointId, Clock, DeviceId, EphemeralNotification, EpochId,
    HandoffTrigger, HarnessFeatures, InputId, Message, MessageId, ModelEvent, ModelSelector, OperationId,
    OverrideDuration, PersistentEvent, PreparedRequest, Provenance, ProviderError, ProviderId, QuotaBucketId,
    RejectionError, RequestCapabilities, Role, RunId, SessionId, StepId, StopClass, SystemClock, ThinkingLevel, Tier,
    TokenUsage, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::commands::{ActorCommand, DeferredInput, PendingInputFence, Reply, TurnReply};
use self::consult::consult_prefix;
use self::contracts::MAX_AUTO_CONTINUES;
use self::effort::parse_effort_selector;
use self::finish_reason::{is_safety_block, truncation_reason};
use self::hot::{FenceSlot, HotCommand};
use self::step_collector::{collect_step, StepLinks};
use self::stream_runner::{
    execute_backend_step, execute_shadow_consult, poll_inflight, recv_cache_observation, StepDelivery,
};
use self::tool_batch::{prune_known_notices, reports_job, ToolBatch};
use self::tool_runner::ReportedStop;
use self::turn_seal::compute_exploration_tokens;
use self::turn_state::{
    render_deferred_job, reply_closed_to_command, AbortOnDrop, ActiveProgress, ActiveTurn, CacheProbe,
    CacheRequestObservation, CollectedToolCall, InFlightDone, InFlightPhase, SessionActor, StepFailure,
    StepModelOutput, DEFERRED_JOB_BATCH_BYTES, DEFERRED_JOB_BATCH_ROWS, DEFERRED_JOB_NOTE_OVERHEAD,
};
use self::window_size::{estimate_local_window_tokens, estimate_serialized_window_bytes};
use crate::cache_guard::{
    load_downgrades, save_downgrade, CacheDowngradeEvent, CacheInvalidationGuard, CAPABILITY_TABLE_VERSION,
};
use crate::early_stop::{EarlyStopContext, EarlyStopDecision, CONTINUE_NOTE};
use crate::policy::{evaluate_idle_squash_policy, IdleSquashContext, SquashDecision, SquashSkipReason};
use crate::rewind::{
    apply_checkpoint_sealed, execute_store_delete_note, execute_store_pin_toggle, execute_store_record_note,
    execute_store_revert, execute_store_rewind_squash, execute_store_skeletal_handoff, execute_store_upsert_hot_files,
    next_uid, persist_turn_commit_with_notifications, query_tx_writes_and_preflight, CheckpointEntry,
    ContextRevertMode, NotificationTurnCommit, PinToggleOutcome, ReconstructedSessionContext, RevertOutcome,
    RevertRequest, RevertTarget, StoreRewindSquashRequest, StoreTurnCommitRequest,
};
use crate::slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal};
use crate::tier_router::{
    OverrideOutcome, ResolvedModelTarget, RoutingMode, TierRevertOutcome, TierRouter, TierRouterConfig, TierRouterError,
};
use crate::tool_loop::{
    diagnosis_note, parse_tool_loop_diagnosis, StreakAction, ToolFailureStreak, TOOL_LOOP_DEFAULT_HINT,
    TOOL_LOOP_NUDGE, TOOL_LOOP_STOP,
};
use crate::tower::{ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot};

mod contracts;
mod handle;
#[macro_use]
mod turn_state;
mod backend;
mod commands;
mod config;
mod consult;
mod context_ops;
mod effort;
mod error;
mod finish_reason;
mod hot;
mod idle_squash;
mod keepalive;
mod notes;
mod queue;
mod run_loop;
mod safety;
mod start;
mod step_collector;
mod step_input;
mod step_launch;
mod step_output;
mod step_result;
mod stream_runner;
mod tier_choice;
mod tool_batch;
mod tool_images;
mod tool_runner;
mod turn_finish;
mod turn_seal;
mod turn_start;
mod window;
mod window_size;

pub use self::backend::{BoxFuture, ModelStream, RuntimeBackend};
pub use self::config::{SessionActorConfig, DEFAULT_MAX_PENDING_TURNS};
pub use self::contracts::{
    AcceptedInputChannels, ActorCompactRequest, ActorRevertRequest, CompactOutcome, ContextStateSnapshot,
    InputBoundary, InputDisposition, InputPolicy, SessionActorSnapshot, SessionActorState, TurnOutcome, TurnRequest,
    WindowUsageSource, MAX_SAFETY_RETRIES,
};
pub use self::error::RuntimeError;
pub use self::finish_reason::{
    stopped_by_model, RUN_FINISHED_REASON_ASK_PREFIX, RUN_FINISHED_REASON_BLOCKER_PREFIX,
    RUN_FINISHED_REASON_CANCELLED, RUN_FINISHED_REASON_EMPTY_RESPONSE, RUN_FINISHED_REASON_FAILED,
    RUN_FINISHED_REASON_QUOTA_PAUSED, RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX, RUN_FINISHED_REASON_SUCCEEDED,
    RUN_FINISHED_REASON_TRUNCATED,
};
pub use self::handle::{SessionActorHandle, WeakSessionActorHandle};
pub use self::hot::ActorHandoff;
pub use self::tool_runner::{ToolExecResult, ToolOutputRecord, ToolRunner, WindowBoundary, WindowVerdict};
pub(crate) use self::turn_state::QueuedTurn;

/// What the transcript carries to the model for a finished tool call.
fn model_tool_text(name: &str, output: String) -> String {
    match name {
        "run_code" => harness_tools::run_code_model_text(&output).unwrap_or(output),
        _ => output,
    }
}

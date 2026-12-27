//! One session as an actor: it takes inputs, runs model steps and tool calls, decides when the context window is
//! replaced, and stores every change through `harness-store`.
//!
//! # Words for the context window
//!
//! Stored rows, RPC fields and settings use these words too, so they keep their spelling everywhere.
//!
//! - **epoch**: the time between two replacements of the window. The standing layers of the prompt keep their bytes
//!   for a whole epoch; that is what lets the provider's prompt cache hit.
//! - **handoff** (stored as `skeletal_handoff`): replaces the window. The history shrinks to the memory tower
//!   ([`tower`]) and the model goes on from there.
//! - **rollover**: a handoff inside a running turn.
//! - **micro window**: a handoff at its own low ratio (`agy_micro_window_ratio`), for backends that cannot resume an
//!   earlier point of a conversation.
//! - **squash** (stored as `rewind_squash`): replaces only the messages since a checkpoint, usually a read-only
//!   exploration, by its conclusions. What came before the checkpoint keeps its bytes.
//! - **compact**: the command of a user who asks for a handoff or a squash.
//!
//! `harness_store::part_packing` is something else: it packs the streamed parts of a finished message into one row.

pub mod actor;
mod input_dispatch;
pub use input_dispatch::StepDispatch;
mod turn_control;
pub use turn_control::{OpenToolCall, TurnInputControl, TurnInputState};
pub mod behavior_gate;
pub mod cache_guard;
pub mod cache_keepalive;
pub mod clock_util;
pub mod early_stop;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
pub mod policy;
pub mod prefetch;
pub mod prefetch_locate;
pub mod prefetch_precise;
pub mod rewind;
pub mod rollover;
pub mod slump_guard;
pub mod tier_router;
mod tool_loop;
pub mod tower;
mod user_content;

pub use actor::{
    stopped_by_model, AcceptedInputChannels, ActorCompactRequest, ActorRevertRequest, CompactOutcome,
    ContextStateSnapshot, InputBoundary, InputDisposition, InputPolicy, RuntimeBackend, RuntimeError,
    SessionActorConfig, SessionActorHandle, SessionActorSnapshot, SessionActorState, ToolExecResult, ToolRunner,
    TurnOutcome, TurnRequest, WindowBoundary, WindowUsageSource, WindowVerdict, DEFAULT_MAX_PENDING_TURNS,
    MAX_SAFETY_RETRIES, RUN_FINISHED_REASON_ASK_PREFIX, RUN_FINISHED_REASON_BLOCKER_PREFIX,
    RUN_FINISHED_REASON_CANCELLED, RUN_FINISHED_REASON_EMPTY_RESPONSE, RUN_FINISHED_REASON_FAILED,
    RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX, RUN_FINISHED_REASON_SUCCEEDED, RUN_FINISHED_REASON_TRUNCATED,
};
pub use behavior_gate::{
    apply_hint_to_output, ActionSignature, BehaviorGate, BehaviorSoftReject, GatePhase, PendingRetryGrant,
    PreExecDecision, PrecheckContext, RuleId, RuleState, SoftGateHint, BEHAVIOR_SOFT_REJECT_CODE,
    DEFAULT_GRACE_DURATION_MS, DEFAULT_RETRY_GRANT_TTL_MS, DEFAULT_ROLLING_WINDOW_MS, MAX_TEXT_HINT_CHARS,
    MICRO_HINT_MAX_PER_SESSION,
};
pub use cache_guard::{
    load_downgrades, save_downgrade, CacheDowngradeEvent, CacheInvalidationGuard, DowngradeRecord, ModelChannelKey,
    PendingSwitchCheck, CACHE_DROP_THRESHOLD_PERCENT, CACHE_INVALIDATION_WARNING_CODE,
    CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE, CAPABILITY_DOWNGRADE_TTL_MS,
    CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH, CAPABILITY_TABLE_VERSION,
};
#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeBackend, FakeStepScript, FakeToolRunner};
pub use harness_context::{compute_handoff_input_usage, HandoffInputUsage};
pub use harness_types::{Clock, ManualClock, SystemClock};
pub use policy::{evaluate_idle_squash_policy, IdleSquashContext, SquashDecision, SquashSkipReason};
pub use rewind::{
    apply_checkpoint_sealed, execute_store_pin_toggle, execute_store_record_note, execute_store_revert,
    execute_store_revert_with_hook, execute_store_skeletal_handoff, execute_store_skeletal_handoff_with_trigger,
    execute_store_upsert_hot_files, persist_turn_commit, query_tx_writes_and_preflight,
    reconstruct_session_context_from_events, reconstruct_session_context_up_to, CheckpointEntry, ContextRevertMode,
    ContextSpecPayload, FileRestoreConflict, FileRestoreReport, PinToggleOutcome, ReconstructedSessionContext,
    RestoreApplyHook, RevertOutcome, RevertRequest, RevertTarget, StoreHandoffOutcome, StoreTurnCommitRequest,
    TurnCommitOutcome, TxAuditStatus,
};
pub use slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal, DEFAULT_SLUMP_THRESHOLD, SLUMP_HEADER};
pub use tier_router::{
    OverrideOutcome, ResolvedModelTarget, RoutingMode, TierRevertOutcome, TierRouter, TierRouterConfig,
};
pub use tool_loop::ToolFailureStreak;
pub use tower::{ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot, CHANGE_DISCIPLINE};

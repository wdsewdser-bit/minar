//! harness-runtime: session actor state machine, four-tier router, anti-slump guard, readonly squash policy,
//! 15k skeletal tower, snapshot-level Rewind-Squash, three-way revert, and fake backend (W05, W17).
//!
//! 本 crate 严格遵守零生命周期 `'a` 约束，领域类型均直接复用 `harness-types`，不重复定义。
//! This crate enforces lifetime-free (`no 'a`) boundaries and reuses domain types directly from `harness-types`.

pub mod actor;
mod input_dispatch;
pub use input_dispatch::StepDispatch;
mod turn_control;
pub use turn_control::{OpenToolCall, TurnInputControl, TurnInputState};
pub mod behavior_gate;
mod user_content;
pub mod early_stop;
pub mod cache_guard;
pub mod cache_keepalive;
pub mod clock_util;
pub mod fake;
pub mod policy;
pub mod prefetch;
pub mod prefetch_locate;
pub mod prefetch_precise;
pub mod rewind;
pub mod rollover;
pub mod slump_guard;
pub mod tier_router;
pub mod tower;

pub use actor::{
    ActorCompactRequest, ActorRevertRequest, CompactOutcome, ContextStateSnapshot, RuntimeBackend,
    RuntimeError, SessionActorConfig, SessionActorHandle, SessionActorSnapshot, SessionActorState,
    AcceptedInputChannels, InputBoundary, InputDisposition, InputPolicy, ToolExecResult, ToolRunner, TurnOutcome, TurnRequest, WindowUsageSource,
    DEFAULT_MAX_PENDING_TURNS,
    RUN_FINISHED_REASON_BLOCKER_PREFIX, RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX, MAX_SAFETY_RETRIES, RUN_FINISHED_REASON_CANCELLED, RUN_FINISHED_REASON_EMPTY_RESPONSE,
    RUN_FINISHED_REASON_FAILED, RUN_FINISHED_REASON_SUCCEEDED, RUN_FINISHED_REASON_TRUNCATED,
};
pub use cache_guard::{
    default_capability_downgrades_path, BeforeRenameHook, CacheDowngradeEvent,
    CacheInvalidationGuard, CapabilityDowngradeKey, CapabilityDowngradeLoadResult,
    CapabilityDowngradeStore, Clock, DowngradeRecord, FileCapabilityDowngradeStore, ManualClock,
    ModelChannelKey, PendingSwitchCheck, PersistDowngradeTask, SystemClock,
    CACHE_DROP_THRESHOLD_PERCENT, CACHE_INVALIDATION_WARNING_CODE,
    CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE,
    CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE, CAPABILITY_DOWNGRADE_TTL_MS,
    CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH, DEFAULT_CAPABILITY_STORE_LOCK_TIMEOUT,
    DEFAULT_CAPABILITY_TABLE_VERSION,
};
pub use fake::{FakeBackend, FakeStepScript, FakeToolRunner};
pub use policy::{
    evaluate_idle_squash_policy, should_strip_thinking_in_window, should_tail_strip_thinking,
    IdleSquashContext, SquashDecision, SquashSkipReason,
};
pub use harness_context::{compute_handoff_input_usage, HandoffInputUsage};
pub use rewind::{
    apply_checkpoint_sealed, execute_store_pin_toggle, execute_store_record_note,
    execute_store_revert, execute_store_revert_with_hook, execute_store_rewind_squash,
    execute_store_skeletal_handoff, execute_store_upsert_hot_file, execute_store_upsert_hot_files, persist_turn_commit,
    query_tx_writes_and_preflight, reconstruct_session_context_from_events,
    reconstruct_session_context_up_to, CheckpointEntry, ContextRevertMode, ContextSpecPayload,
    FileChangeReplayState, FileRestoreConflict, FileRestoreReport, PinToggleOutcome,
    ReconstructedSessionContext, RestoreApplyHook, RevertOutcome, RevertRequest, RevertTarget,
    StoreHandoffOutcome, StoreRewindSquashOutcome, StoreRewindSquashRequest,
    StoreTurnCommitRequest, TurnCommitOutcome, TxAuditStatus,
};
pub use behavior_gate::{
    apply_hint_to_output, normalize_backend_event, verify_history_stability, ActionSignature,
    BehaviorGate, BehaviorSoftReject, GateBackendKind, GatePhase, MessageBlockKind,
    NormalizedHistoryBlock, NormalizedToolEvent, PendingRetryGrant, PreExecDecision,
    PrecheckContext, RuleId, RulePolicy, RuleState, SoftGateHint, ToolEventKind,
    BEHAVIOR_SOFT_REJECT_CODE, DEFAULT_GRACE_DURATION_MS, DEFAULT_RETRY_GRANT_TTL_MS,
    DEFAULT_ROLLING_WINDOW_MS, MAX_TEXT_HINT_CHARS, MICRO_HINT_MAX_PER_SESSION,
};
pub use slump_guard::{
    SlumpEscalation, SlumpGuard, SlumpSignal, DEFAULT_SLUMP_THRESHOLD, SLUMP_HEADER,
};
pub use tier_router::{
    OverrideOutcome, ResolvedModelTarget, RevertOutcome as TierRevertOutcome, RoutingMode,
    TierRouter, TierRouterConfig,
};
pub use tower::{
    ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot,
};

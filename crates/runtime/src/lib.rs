//! harness-runtime: session actor state machine, four-tier router, anti-slump guard, readonly squash policy,
//! 15k skeletal tower, snapshot-level Rewind-Squash, three-way revert, and fake backend (W05, W17).
//!
//! 本 crate 严格遵守零生命周期 `'a` 约束，领域类型均直接复用 `harness-types`，不重复定义。
//! This crate enforces lifetime-free (`no 'a`) boundaries and reuses domain types directly from `harness-types`.

pub mod actor;
pub mod cache_guard;
pub mod fake;
pub mod policy;
pub mod prefetch;
pub mod rewind;
pub mod slump_guard;
pub mod tier_router;
pub mod tower;

pub use actor::{
    ActorCompactRequest, ActorRevertRequest, CompactOutcome, ContextStateSnapshot, RuntimeBackend,
    RuntimeError, SessionActorConfig, SessionActorHandle, SessionActorSnapshot, SessionActorState,
    ToolExecResult, ToolRunner, TurnOutcome, TurnRequest, DEFAULT_MAX_PENDING_TURNS,
    RUN_FINISHED_REASON_CANCELLED, RUN_FINISHED_REASON_EMPTY_RESPONSE,
    RUN_FINISHED_REASON_FAILED, RUN_FINISHED_REASON_SUCCEEDED,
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
pub use rewind::{
    execute_store_pin_toggle, execute_store_revert, execute_store_rewind_squash,
    execute_store_skeletal_handoff, persist_turn_commit, reconstruct_session_context_from_events,
    CheckpointEntry, ContextRevertMode, ContextSpecPayload, FileChangeReplayState,
    FileRestoreConflict, FileRestoreReport, PinToggleOutcome, ReconstructedSessionContext,
    RevertOutcome, RevertRequest, RevertTarget, StoreHandoffOutcome, StoreRewindSquashOutcome,
    StoreRewindSquashRequest, StoreTurnCommitRequest,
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

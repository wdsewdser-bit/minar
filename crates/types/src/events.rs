//! The events stored in the log of a session.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::features::HarnessFeatures;
use crate::ids::{
    CallId, ChangeId, ChapterId, CheckpointId, DaemonId, DeviceId, EpochId, InputId, JobId, MessageId, NoteId,
    PermissionId, PolicyId, ProviderId, QuotaBucketId, RuleId, RunId, SessionId, StepId, UsageId, WorkspaceId,
};
use crate::tiers::{OverrideDuration, ThinkingLevel, Tier};

// Messages and live blocks used to be defined here; other crates still take them from this path.
pub use crate::live::{EphemeralNotification, LiveBlock, LiveBlockDelta, LiveFieldChange, LIVE_BLOCK_DELTA_V1};
pub use crate::message::{
    format_harness_note, BlobRef, Block, Message, NativeItem, NoteTag, PrefetchedSlice, Provenance, Role,
};

/// The names of all `PersistentEvent` variants, in their order. Kinds that only the server or the store writes as plain
/// JSON (`message.part`, `session.listed`, `subagent.*`, ...) are not among them.
pub const PERSISTENT_EVENT_TYPES: &[&str] = &[
    "provider.warning",
    "session.created",
    "session.changed",
    "effort.changed",
    "context.handoff_advised",
    "context.activated",
    "input.enqueued",
    "prefetch.completed",
    "input.dispatching",
    "input.uncertain",
    "input.delivered",
    "input.cancelled",
    "run.started",
    "run.finished",
    "message.finalized",
    "note.recorded",
    "pin.changed",
    "chapter.sealed",
    "tool.state",
    "preflight.checked",
    "daemon.changed",
    "job.changed",
    "permission.requested",
    "permission.resolved",
    "file.change",
    "checkpoint.sealed",
    "usage.recorded",
    "device.changed",
    "error.recorded",
    "backend.capability_downgraded",
    "file.change.aborted",
];

/// Reason for activating a new context epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextActivationReason {
    Initial,
    RewindSquash,
    SkeletalHandoff,
    Revert,
    ProviderSwitch,
    FeatureChange,
}

impl ContextActivationReason {
    /// The window was replaced: messages, usage and an open transaction from before it are not valid any more.
    pub fn resets_window(self) -> bool {
        matches!(self, Self::SkeletalHandoff | Self::Revert | Self::RewindSquash)
    }
}

/// Prefetch completion action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefetchAction {
    Skipped,
    Pass,
    Prefetch,
    Timeout,
    Disabled,
}

/// Input delivery mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryMode {
    Queue,
    Steer,
}

/// When delivered input takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveAt {
    NextStep,
    NextTurn,
}

/// Run terminal status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Succeeded,
    Failed,
    Cancelled,
    Uncertain,
}

/// Source of a recorded ledger note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteSource {
    InlineNote,
    UserRpc,
}

/// Target kind for Pin toggling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinTargetKind {
    Message,
    FileSlice,
    Note,
}

/// Result of the compiler or type check that runs after an edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightCompileStatus {
    Passed,
    Failed,
    Skipped,
}

/// Managed daemon state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Running,
    Stopped,
    Failed,
}

/// File journal phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangePhase {
    Prepared,
    Applied,
    Uncertain,
    Restored,
}

/// Device lifecycle action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceAction {
    Paired,
    Revoked,
    ScopeChanged,
}

/// Locator results gathered after the prefetch classifier crosses its threshold.
/// An absent count means the phase did not run; zero is a completed search with no hits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchStages {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_slices: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranked_slices: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_cost_reason: Option<String>,
}

/// Slice reference in prefetch.completed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchSliceRef {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub rev_short: String,
}

/// Server-formatted tool result display payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultDisplay {
    /// One-line summary.
    pub summary: String,
    /// Readable body without hashes or JSON escapes.
    pub body: String,
    /// Language or output kind.
    pub kind: String,
}

/// Token totals of the main requests in one turn or one session, without keepalive and subagent rows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnUsageSummary {
    /// Total input tokens.
    pub input_tokens: u64,
    /// Uncached input tokens.
    pub uncached_input_tokens: u64,
    /// Total output tokens.
    pub output_tokens: u64,
    /// Cache read tokens.
    pub cache_read_tokens: u64,
    /// Cache write tokens when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Cache hit rate.
    pub cache_hit_rate: f64,
}

impl TurnUsageSummary {
    /// Construct from main-request token totals.
    pub fn from_parts(
        uncached_input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: Option<u64>,
    ) -> Self {
        let input_tokens =
            uncached_input_tokens.saturating_add(cache_read_tokens).saturating_add(cache_write_tokens.unwrap_or(0));
        let cache_hit_rate = if input_tokens > 0 {
            let raw = (cache_read_tokens as f64 / input_tokens as f64).clamp(0.0, 1.0);
            (raw * 10_000.0).round() / 10_000.0
        } else {
            0.0
        };
        Self {
            input_tokens,
            uncached_input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cache_hit_rate,
        }
    }
}

impl PersistentEvent {
    /// Decodes a stored event from its type column and its payload.
    pub fn decode(event_type: &str, payload: Value) -> serde_json::Result<Self> {
        let mut tagged = serde_json::Map::with_capacity(2);
        tagged.insert("type".to_owned(), Value::String(event_type.to_owned()));
        tagged.insert("data".to_owned(), payload);
        serde_json::from_value(Value::Object(tagged))
    }
}

/// Persistent event payload variants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum PersistentEvent {
    #[serde(rename = "provider.warning")]
    ProviderWarning { code: String, message: String },
    #[serde(rename = "session.created")]
    SessionCreated {
        session_id: SessionId,
        workspace_id: WorkspaceId,
        title: String,
        baseline_tier: Tier,
        active_tier: Tier,
        backend: String,
        model: String,
        thinking: ThinkingLevel,
        features: HarnessFeatures,
        policy_id: PolicyId,
    },
    #[serde(rename = "session.changed")]
    SessionChanged { session_id: SessionId, patch: Value, revision_reason: String },
    #[serde(rename = "effort.changed")]
    EffortChanged {
        session_id: SessionId,
        previous_tier: Tier,
        active_tier: Tier,
        active_model: String,
        active_thinking: ThinkingLevel,
        duration: OverrideDuration,
        reason: String,
        auto_reverted: bool,
    },
    /// Once-per-level, per-window handoff advice.
    #[serde(rename = "context.handoff_advised")]
    ContextHandoffAdvised {
        epoch_id: EpochId,
        level: String,
        current_usage_tokens: u64,
        effective_limit: u64,
        message: String,
    },
    #[serde(rename = "context.activated")]
    ContextActivated {
        epoch_id: EpochId,
        reason: ContextActivationReason,
        context_spec_ref: BlobRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_epoch_id: Option<EpochId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_freed: Option<u64>,
        /// Why a skeletal handoff fired; absent on older events and non-handoff activations.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<HandoffTrigger>,
    },
    #[serde(rename = "input.enqueued")]
    InputEnqueued {
        input_id: InputId,
        content_ref: BlobRef,
        requested_delivery: InputDeliveryMode,
        device_id: DeviceId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        budget_ref: Option<BlobRef>,
    },
    #[serde(rename = "prefetch.completed")]
    PrefetchCompleted {
        input_id: InputId,
        action: PrefetchAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stages: Option<PrefetchStages>,
        slices: Vec<PrefetchSliceRef>,
        duration_ms: u64,
        tier: Tier,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
    },
    #[serde(rename = "input.dispatching")]
    InputDispatching { input_id: InputId, run_id: RunId, message_id: MessageId, step_id: StepId, segment_ref: BlobRef },
    #[serde(rename = "input.uncertain")]
    InputUncertain { input_id: InputId, run_id: RunId, step_id: StepId },
    #[serde(rename = "input.delivered")]
    InputDelivered {
        input_id: InputId,
        run_id: RunId,
        effective_at: EffectiveAt,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<MessageId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<StepId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_ack_ref: Option<String>,
    },
    #[serde(rename = "input.cancelled")]
    InputCancelled { input_id: InputId, reason: String },
    #[serde(rename = "run.started")]
    RunStarted {
        run_id: RunId,
        input_ids: Vec<InputId>,
        epoch_id: EpochId,
        tier: Tier,
        backend: String,
        model: String,
        thinking: ThinkingLevel,
        budget_ref: BlobRef,
        authorization_ref: String,
    },
    #[serde(rename = "run.finished")]
    RunFinished {
        run_id: RunId,
        status: RunStatus,
        reason: String,
        pending_input_ids: Vec<InputId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reverted_to_baseline_tier: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TurnUsageSummary>,
        /// Provider stop reason ("length", "max_tokens", ...) when the final reply was cut off by an output limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncation: Option<String>,
        /// The run reported a background result and failed. The session is woken for it again at this time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at_ms: Option<i64>,
    },
    #[serde(rename = "message.finalized")]
    MessageFinalized {
        message_id: MessageId,
        role: Role,
        content_ref: BlobRef,
        extracted_notes: Vec<NoteId>,
        finish: String,
        complete: bool,
    },
    #[serde(rename = "note.recorded")]
    NoteRecorded {
        note_id: NoteId,
        session_id: SessionId,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence_status: Option<String>,
        is_pinned: bool,
        source: NoteSource,
    },
    #[serde(rename = "pin.changed")]
    PinChanged { session_id: SessionId, target_kind: PinTargetKind, target_id: String, pinned: bool },
    #[serde(rename = "chapter.sealed")]
    ChapterSealed {
        chapter_id: ChapterId,
        session_id: SessionId,
        start_seq: u64,
        end_seq: u64,
        title: String,
        token_count: u64,
        card_ref: BlobRef,
    },
    #[serde(rename = "tool.state")]
    ToolState {
        call_id: CallId,
        run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<String>,
        state: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
        squash_requested: bool,
        args_ref: BlobRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_ref: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ToolResultDisplay>,
        effect_class: String,
    },
    #[serde(rename = "preflight.checked")]
    PreflightChecked {
        call_id: CallId,
        workspace_id: WorkspaceId,
        tier1_syntax_passed: bool,
        /// Distinguishes a real syntax failure from a skipped tier 1 (both have `tier1_syntax_passed: false`).
        /// Absent on events written before this field existed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tier1_syntax_failed: bool,
        tier2_compile_status: PreflightCompileStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnostics_summary: Option<String>,
        duration_ms: u64,
    },
    #[serde(rename = "daemon.changed")]
    DaemonChanged {
        workspace_id: WorkspaceId,
        daemon_id: DaemonId,
        state: DaemonState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        cmd: String,
    },
    #[serde(rename = "job.changed")]
    JobChanged {
        job_id: JobId,
        kind: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<CallId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preset: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tier: Option<Tier>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        output_refs: Vec<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
    },
    #[serde(rename = "permission.requested")]
    PermissionRequested {
        permission_id: PermissionId,
        call_id: CallId,
        action: String,
        resources: Vec<String>,
        rule_matches: Vec<RuleId>,
        expires_at_ms: i64,
    },
    #[serde(rename = "permission.resolved")]
    PermissionResolved {
        permission_id: PermissionId,
        decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by_device_id: Option<DeviceId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_id: Option<RuleId>,
        reason: String,
    },
    #[serde(rename = "file.change")]
    FileChange {
        change_id: ChangeId,
        workspace_id: WorkspaceId,
        path_key: String,
        phase: FileChangePhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_blake3: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_blake3: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unified_diff_ref: Option<BlobRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<CallId>,
    },
    #[serde(rename = "checkpoint.sealed")]
    CheckpointSealed {
        checkpoint_id: CheckpointId,
        through_seq: u64,
        context_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_checkpoint_ref: Option<String>,
        file_change_cut: String,
        is_tx_start: bool,
    },
    #[serde(rename = "usage.recorded")]
    UsageRecorded {
        usage_id: UsageId,
        run_id: RunId,
        request_key: String,
        quota_bucket_id: QuotaBucketId,
        normalized: Value,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        estimate_policy_id: Option<PolicyId>,
    },
    #[serde(rename = "device.changed")]
    DeviceChanged {
        device_id: DeviceId,
        action: DeviceAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scopes: Option<Vec<String>>,
    },
    #[serde(rename = "error.recorded")]
    ErrorRecorded {
        code: String,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<RunId>,
        message_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail_ref: Option<BlobRef>,
        retryable: bool,
    },
    #[serde(rename = "backend.capability_downgraded")]
    BackendCapabilityDowngraded {
        provider_id: ProviderId,
        model_id: String,
        capability: String,
        expected_cache_read: u64,
        actual_cache_read: u64,
        capability_table_version: String,
    },
    /// Paired terminal event for an aborted prepared file change.
    #[serde(rename = "file.change.aborted")]
    FileChangeAborted {
        change_id: String,
        workspace_id: String,
        path_key: String,
        prior_phase: String,
        prepared_gseq: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_blake3: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        reason: String,
    },
}

/// Background job completion notification payload (tolerant of legacy missing fields).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobNotificationPayload {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub job_kind: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_refs: Option<Vec<BlobRef>>,
}

/// Recorded trigger of a skeletal handoff (all fields optional for old-event compatibility).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffTrigger {
    /// force_threshold / cache_expired / agy_micro_window / urge_threshold / hint_threshold ...
    pub handoff_reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_tokens: Option<u64>,
    /// reported_canonical | local_estimated
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u64>,
}

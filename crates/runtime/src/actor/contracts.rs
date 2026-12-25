use super::*;

/// Standard `run.finished.reason` for normal completion.
/// Upper bound for automatic continuations of a truncated reply within one turn.
pub(super) const MAX_AUTO_CONTINUES: u32 = 3;
/// Consecutive automatic retries after a provider safety-classifier block, per user message (turn).
pub const MAX_SAFETY_RETRIES: u32 = 3;
/// Session Actor finite state machine states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActorState {
    /// Idle at turn boundary.
    Idle,
    /// Turn executing model inference.
    Running,
    /// Waiting on tool execution gate.
    WaitingGate,
    /// Cancelling active turn before returning to Idle.
    Cancelling,
    /// Actor shut down.
    Closed,
}

/// Turn submission payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub user_input: String,
    /// Accepted ingress ID; keep run.started correlated with turn.send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    #[serde(default)]
    pub user_content: Vec<Block>,
    /// Reuse the server-accepted user message ID at finalization.
    #[serde(default)]
    pub accepted_message_id: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_selector: Option<ModelSelector>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_advice: Option<harness_types::auto_tier::TierAdvice>,
    pub explicit_squash_requested: bool,
    pub has_tx_start_checkpoint: bool,
    pub system_layers: Vec<String>,
    pub max_output_tokens: u64,
    #[serde(default)]
    pub prefetched_slices: Vec<PrefetchedSlice>,
    #[serde(default)]
    pub harness_notes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_notification_meta: Option<Value>,
    /// Trusted durable receipt IDs, supplied only by notification admission.
    #[serde(skip)]
    pub job_notification_ids: Vec<String>,
    /// (account, provider, model) selected by the server for this autonomous wake.
    #[serde(skip)]
    pub job_notification_route: Option<(String, String, String)>,
    /// The turn goes on with the work of the last one in a new window. This is the first message there: the task ledger
    /// and what belongs to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_window: Option<String>,
}

impl TurnRequest {
    /// Construct a standard turn request.
    pub fn new(user_input: impl Into<String>) -> Self {
        Self {
            user_input: user_input.into(),
            input_id: None,
            user_content: Vec::new(),
            accepted_message_id: None,
            override_selector: None,
            tier_advice: None,
            explicit_squash_requested: false,
            has_tx_start_checkpoint: true,
            system_layers: Vec::new(),
            max_output_tokens: 4096,
            prefetched_slices: Vec::new(),
            harness_notes: Vec::new(),
            job_notification_meta: None,
            job_notification_ids: Vec::new(),
            job_notification_route: None,
            new_window: None,
        }
    }

    /// Preserve an already accepted input ID without changing the user payload.
    pub fn with_input_id(mut self, input_id: impl Into<String>) -> Self {
        self.input_id = Some(input_id.into());
        self
    }

    /// Attach an explicit `ModelSelector` override to this turn.
    pub fn with_override(mut self, selector: ModelSelector) -> Self {
        self.override_selector = Some(selector);
        self
    }

    /// Request explicit `squash_transaction: true`.
    pub fn with_explicit_squash(mut self, squash: bool) -> Self {
        self.explicit_squash_requested = squash;
        self
    }

    /// Attach tail HarnessNote entries (e.g. prefetch agent findings).
    pub fn with_harness_notes(mut self, notes: Vec<(String, String)>) -> Self {
        self.harness_notes = notes;
        self
    }
}

/// Structured result returned once a turn completes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub run_id: RunId,
    pub status: RunStatus,
    pub assistant_text: String,
    /// Public text of the terminal step in the latest native window, for delegated reports.
    #[serde(default)]
    pub final_assistant_text: String,
    pub steps_executed: usize,
    pub effective_target: ResolvedModelTarget,
    pub post_turn_target: ResolvedModelTarget,
    pub baseline_target: ResolvedModelTarget,
    pub reverted_to_baseline: bool,
    pub squash_decision: SquashDecision,
    pub hot_cache_preserved: bool,
    pub squash_triggered: bool,
    pub applied_file_changes: usize,
    pub override_outcomes: Vec<OverrideOutcome>,
    pub slump_escalations: Vec<SlumpEscalation>,
    pub cache_downgrades: Vec<CacheDowngradeEvent>,
    pub warnings: Vec<EphemeralNotification>,
    pub rejections: Vec<RejectionError>,
    pub tool_outputs: Vec<ToolOutputRecord>,
    pub events: Vec<PersistentEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub epoch_no: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash_outcome: Option<SquashOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_decision: Option<HandoffDecision>,
}

/// Point-in-time read-only snapshot of actor state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionActorSnapshot {
    pub session_id: SessionId,
    pub state: SessionActorState,
    pub baseline: ResolvedModelTarget,
    pub active: ResolvedModelTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_override_duration: Option<OverrideDuration>,
    pub features: HarnessFeatures,
    pub slump_consecutive_failures: u32,
    pub pending_turns: usize,
    pub hot_cache_preserved: bool,
    pub completed_turns: u64,
    pub epoch_no: u64,
    pub window_message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_blake3: Option<String>,
}

/// Live actor three-way revert request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorRevertRequest {
    pub target: RevertTarget,
    pub mode: RevertMode,
    #[serde(default)]
    pub context_revert_mode: ContextRevertMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
}

/// Explicit compact request for SessionActor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorCompactRequest {
    pub mode: CompactMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_checkpoint_id: Option<CheckpointId>,
    #[serde(default)]
    pub explicit_squash_requested: bool,
}

/// Result of an explicit session.compact operation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactOutcome {
    pub mode: CompactMode,
    pub epoch_no: u64,
    pub epoch_id: EpochId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squash_outcome: Option<SquashOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_result: Option<SkeletalHandoffResult>,
    pub persisted_events: Vec<(u64, PersistentEvent)>,
}

/// Source provenance for window input token accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowUsageSource {
    ReportedCanonical,
    #[default]
    LocalEstimated,
}

/// Read-only snapshot of live context window, tower, and checkpoints.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextStateSnapshot {
    pub epoch_no: u64,
    pub epoch_id: EpochId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    pub tower_state: TowerStateSnapshot,
    pub window_messages: Vec<Message>,
    pub checkpoints: Vec<CheckpointEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_start_checkpoint_id: Option<CheckpointId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_canonical_input_usage: Option<HandoffInputUsage>,
    #[serde(default)]
    pub window_usage_source: WindowUsageSource,
    #[serde(default)]
    pub effective_window_tokens: u64,
}

/// Policy for a user input already accepted by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPolicy {
    NextTurn,
    Queue,
    Steer,
}

pub use harness_types::InputBoundary;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDisposition {
    /// The input starts a turn of its own, which the host prepares now.
    Prepare,
    /// The provider took a request of the running turn that has the input.
    Injected,
    /// Such a request failed on its way.
    Uncertain,
}

pub type AcceptedInputChannels = (oneshot::Receiver<InputDisposition>, oneshot::Sender<TurnRequest>, TurnReply);

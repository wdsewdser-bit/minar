//! harness-types：零生命周期核心协议与领域类型（W00）。
//! harness-types: lifetime-free core protocol and domain types (W00).

pub mod backend;
pub mod browser;
pub mod clock;
pub mod tool_images;
pub use tool_images::ToolImage;
pub mod auto_tier;
pub mod early_stop;
pub mod errors;
pub mod events;
pub mod features;
pub mod handoff_prompt;
pub mod ids;
pub mod rpc;
pub mod text;
pub mod tiers;

pub use backend::{
    decode_tool_arguments, invalid_tool_arguments, is_agy_kind, is_claude_kind, BackendAck, BackendCommand,
    BackendEvent, ControlLevel, ModelEvent, OpenSession, OpenedBackend, PreparedRequest, ProviderError,
    RequestCapabilities, SquashStrategy, ThinkingTextAvailability, TokenUsage, UsageBillingProfile, WireRequest,
};
pub use clock::{Clock, ManualClock, SystemClock};
pub use errors::{RejectionCode, RejectionError, RpcErrorCode, RpcErrorPayload};
pub use events::{
    format_harness_note, BlobRef, Block, EphemeralNotification, EventEnvelope, HandoffTrigger, JobNotificationPayload,
    Message, NativeItem, NoteTag, PersistentEvent, PrefetchedSlice, Provenance, Role, ToolResultDisplay,
    TurnUsageSummary, PERSISTENT_EVENT_TYPES,
};
pub use features::{
    tool_surface, ContextLimits, ContextLimitsError, ContextThresholds, FeaturePreset, HarnessFeatures,
    HarnessFeaturesPatch, ToolSurfaceMode, HANDOFF_RESERVE_TOKENS,
};
pub use ids::{
    ArtifactId, AuthOperationId, CallId, ChangeId, ChapterId, CheckpointId, ClientInstanceId, CommandId, DaemonId,
    DeviceId, EpochId, EventId, GateId, InputId, JobId, MessageId, NoteId, OperationId, PermissionId, PlanId, PolicyId,
    ProviderId, QuotaBucketId, RuleId, RunId, ServerInstanceId, SessionId, StepId, StreamId, UsageId, WorkspaceId,
};
pub use rpc::{
    ClientInfo, ClientKind, CommandMeta, CompactMode, ConfigScope, DaemonAction, DeviceScope, InitializeParams,
    InitializeResult, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, MutationHeader,
    PermissionDecision, ProtocolVersion, ProtocolVersionRange, QuotaBucketStatus, RevertMode, RpcMethod,
    SessionSummary, SubscribeMode,
};
pub use tiers::{
    ModelPoolItem, ModelSelector, OverrideDuration, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};

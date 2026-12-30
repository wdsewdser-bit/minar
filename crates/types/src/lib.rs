//! Protocol and domain types shared by every crate.

pub mod backend;
pub mod browser;
pub mod channel;
pub mod clock;
pub mod tool_images;
pub use tool_images::{BesidePictures, ToolImage};
pub mod auto_tier;
pub mod early_stop;
pub mod errors;
pub mod events;
pub mod features;
pub mod handoff_prompt;
pub mod ids;
pub mod live;
pub mod message;
pub mod rpc;
pub mod stop_reason;
pub mod text;
pub mod tiers;
pub mod tool_schema;

pub use backend::{
    decode_tool_arguments, invalid_tool_arguments, is_agy_kind, is_claude_kind, unusable_tool_arguments, BackendAck,
    BackendCommand, BackendEvent, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, SquashStrategy,
    ThinkingTextAvailability, TokenUsage, UsageBillingProfile, WireRequest,
};
pub use channel::{ChannelKind, ChannelSwitches, ImageDelivery, InputBoundary, QuotaSource, WindowMode};
pub use clock::{Clock, ManualClock, SystemClock};
pub use errors::{RejectionCode, RejectionError, RpcErrorCode};
pub use events::{
    HandoffTrigger, JobNotificationPayload, PersistentEvent, ToolResultDisplay, TurnUsageSummary,
    PERSISTENT_EVENT_TYPES,
};
pub use features::{
    ContextLimits, ContextLimitsError, ContextThresholds, FeaturePreset, HarnessFeatures, HarnessFeaturesPatch,
    ToolSurfaceMode, HANDOFF_RESERVE_TOKENS,
};
pub use ids::{
    CallId, ChangeId, ChapterId, CheckpointId, ClientInstanceId, CommandId, DaemonId, DeviceId, EpochId, EventId,
    InputId, JobId, MessageId, NoteId, OperationId, PermissionId, PolicyId, ProviderId, QuotaBucketId, RuleId, RunId,
    SessionId, StepId, StreamId, UsageId, WorkspaceId,
};
pub use live::EphemeralNotification;
pub use message::{
    format_harness_note, BlobRef, Block, Message, NativeItem, NoteTag, PrefetchedSlice, Provenance, Role,
};
pub use rpc::{ClientInfo, CompactMode, DeviceScope, InitializeParams, ProtocolVersionRange, RevertMode, RpcMethod};
pub use stop_reason::StopClass;
pub use tiers::{
    ModelPoolItem, ModelSelector, OverrideDuration, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};
pub use tool_schema::tool_surface;

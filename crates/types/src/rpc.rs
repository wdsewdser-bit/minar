//! JSON-RPC 2.0 协议帧、握手、变更头部与方法契约（SPEC 1.1 - 1.3）。
//! JSON-RPC 2.0 wire frames, handshake, command envelopes, and method contracts (SPEC 1.1 - 1.3).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{Block, EffectiveAt, InputDeliveryMode, PinTargetKind, QuotaWindow};
use crate::features::{FeaturePreset, HarnessFeatures, HarnessFeaturesPatch};
use crate::ids::{
    CheckpointId, ClientInstanceId, CommandId, DaemonId, DeviceId, EpochId, InputId, JobId,
    OperationId, PermissionId, PolicyId, ProviderId, QuotaBucketId, ServerInstanceId,
    SessionId, WorkspaceId,
};
use crate::tiers::{OverrideDuration, ThinkingLevel, Tier, TierBindingTarget};

/// WebSocket 子协议名 / WebSocket subprotocol name.
pub const RPC_SUBPROTOCOL: &str = "harness.rpc.v1";

/// 主协议版本号 / Major RPC protocol version.
pub const RPC_PROTOCOL_MAJOR: u32 = 1;

/// WebSocket 单帧最大字节数（1 MiB）/ Maximum WebSocket frame size (1 MiB).
pub const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;

/// 列表查询默认页大小 / Default query page limit.
pub const DEFAULT_QUERY_LIMIT: u32 = 100;

/// 列表查询最大页大小 / Maximum query page limit.
pub const MAX_QUERY_LIMIT: u32 = 500;

/// 设备授权范围（SPEC 1.1）/ Device authorization scopes (SPEC 1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceScope {
    Read,
    Send,
    Approve,
    Manage,
    Exec,
}

/// 客户端类型 / Client kind for authentication pairing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    Web,
    Native,
}

/// JSON-RPC 2.0 请求帧（id 为客户端字符串）/ JSON-RPC 2.0 request frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// JSON-RPC 2.0 错误对象 / JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 响应帧 / JSON-RPC 2.0 response frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// JSON-RPC 2.0 服务端通知帧（例如 method = "event"）/ JSON-RPC 2.0 server notification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    pub params: Value,
}

/// 握手客户端信息 / Client metadata in initialize handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// 握手协议版本区间 / Client supported minor version range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersionRange {
    pub major: u32,
    pub min_minor: u32,
    pub max_minor: u32,
}

/// 协商后的协议版本 / Negotiated protocol version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u32,
    pub minor: u32,
}

/// initialize 请求参数（SPEC 1.2）/ Parameters for initialize handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub client: ClientInfo,
    pub protocol: ProtocolVersionRange,
    #[serde(default)]
    pub features: Vec<String>,
    pub client_instance_id: ClientInstanceId,
}

/// 握手响应中的设备信息 / Authenticated device descriptor in initialize result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceHandshakeInfo {
    pub id: DeviceId,
    pub scopes: Vec<DeviceScope>,
}

/// initialize 响应结果（SPEC 1.2）/ Result of initialize handshake.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub server_instance_id: ServerInstanceId,
    pub protocol: ProtocolVersion,
    pub device: DeviceHandshakeInfo,
    pub limits: Value,
    pub capabilities: Value,
    pub log_epoch: String,
}

/// 变更命令幂等元数据（SPEC 1.2）/ Idempotency metadata attached to mutation requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMeta {
    pub id: CommandId,
    /// Unix 毫秒时间戳 / Unix epoch milliseconds.
    pub created_at_ms: i64,
}

/// 所有变更方法共用的命令与并发乐观锁头部 / Common mutation command + expected_seq header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationHeader {
    pub command: CommandMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_seq: Option<String>,
}

/// SPEC 1.3 全部公开 RPC 方法清单 / Complete list of SPEC 1.3 RPC methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RpcMethod {
    #[serde(rename = "initialize")]
    Initialize,
    #[serde(rename = "event.subscribe")]
    EventSubscribe,
    #[serde(rename = "session.list")]
    SessionList,
    #[serde(rename = "session.create")]
    SessionCreate,
    #[serde(rename = "session.get")]
    SessionGet,
    #[serde(rename = "session.events")]
    SessionEvents,
    /// 大正文分块只读读取 / Read large message bodies in bounded chunks.
    #[serde(rename = "message.content")]
    MessageContent,
    #[serde(rename = "session.update")]
    SessionUpdate,
    #[serde(rename = "session.revert")]
    SessionRevert,
    #[serde(rename = "session.compact")]
    SessionCompact,
    #[serde(rename = "session.archive")]
    SessionArchive,
    #[serde(rename = "session.delete")]
    SessionDelete,
    #[serde(rename = "turn.send")]
    TurnSend,
    #[serde(rename = "turn.interrupt")]
    TurnInterrupt,
    #[serde(rename = "prefetch.skip")]
    PrefetchSkip,
    #[serde(rename = "input.cancel")]
    InputCancel,
    #[serde(rename = "permission.reply")]
    PermissionReply,
    #[serde(rename = "tier.list")]
    TierList,
    #[serde(rename = "tier.set")]
    TierSet,
    #[serde(rename = "features.get")]
    FeaturesGet,
    #[serde(rename = "features.set")]
    FeaturesSet,
    #[serde(rename = "pin.toggle")]
    PinToggle,
    #[serde(rename = "daemon.list")]
    DaemonList,
    #[serde(rename = "daemon.control")]
    DaemonControl,
    #[serde(rename = "model.list")]
    ModelList,
    #[serde(rename = "model.set_enabled")]
    ModelSetEnabled,
    #[serde(rename = "provider.delete")]
    ProviderDelete,
    #[serde(rename = "decision.key.delete")]
    DecisionKeyDelete,
    #[serde(rename = "provider.save")]
    ProviderSave,
    #[serde(rename = "provider.check")]
    ProviderCheck,
    #[serde(rename = "provider.list")]
    ProviderList,
    #[serde(rename = "chatgpt.status")]
    ChatGptStatus,
    #[serde(rename = "chatgpt.login")]
    ChatGptLogin,
    #[serde(rename = "chatgpt.import")]
    ChatGptImport,
    #[serde(rename = "chatgpt.logout")]
    ChatGptLogout,
    #[serde(rename = "decision.get")]
    DecisionGet,
    #[serde(rename = "decision.set")]
    DecisionSet,
    /// 预热决策 API 连接池，无参数、立即返回 / Warm the decision pool; no params, returns at once.
    #[serde(rename = "decision.warm")]
    DecisionWarm,
    #[serde(rename = "cache.keepalive.get")]
    CacheKeepaliveGet,
    #[serde(rename = "cache.keepalive.set")]
    CacheKeepaliveSet,
    #[serde(rename = "auth.login.start")]
    AuthLoginStart,
    #[serde(rename = "auth.login.submit")]
    AuthLoginSubmit,
    #[serde(rename = "auth.login.cancel")]
    AuthLoginCancel,
    #[serde(rename = "auth.status")]
    AuthStatus,
    #[serde(rename = "config.get")]
    ConfigGet,
    #[serde(rename = "config.set")]
    ConfigSet,
    #[serde(rename = "device.pair.create")]
    DevicePairCreate,
    #[serde(rename = "device.list")]
    DeviceList,
    #[serde(rename = "device.revoke")]
    DeviceRevoke,
    #[serde(rename = "job.list")]
    JobList,
    #[serde(rename = "job.get")]
    JobGet,
    #[serde(rename = "job.cancel")]
    JobCancel,
    #[serde(rename = "artifact.get")]
    ArtifactGet,
    #[serde(rename = "history.search")]
    HistorySearch,
    #[serde(rename = "ledger.get")]
    LedgerGet,
    #[serde(rename = "ledger.update")]
    LedgerUpdate,
    #[serde(rename = "workspace.restore.plan")]
    WorkspaceRestorePlan,
    #[serde(rename = "workspace.restore.apply")]
    WorkspaceRestoreApply,
    #[serde(rename = "usage.get")]
    UsageGet,
}

impl RpcMethod {
    /// 全部 RPC 方法列表 / Complete list of RPC methods.
    pub const ALL: &'static [RpcMethod] = &[
        Self::Initialize,
        Self::EventSubscribe,
        Self::SessionList,
        Self::SessionCreate,
        Self::SessionGet,
        Self::SessionEvents,
        Self::MessageContent,
        Self::SessionUpdate,
        Self::SessionRevert,
        Self::SessionCompact,
        Self::SessionArchive,
        Self::SessionDelete,
        Self::TurnSend,
        Self::TurnInterrupt,
        Self::PrefetchSkip,
        Self::InputCancel,
        Self::PermissionReply,
        Self::TierList,
        Self::TierSet,
        Self::FeaturesGet,
        Self::FeaturesSet,
        Self::PinToggle,
        Self::DaemonList,
        Self::DaemonControl,
        Self::ModelList,
        Self::ModelSetEnabled,
        Self::ProviderDelete,
        Self::DecisionKeyDelete,
        Self::ProviderSave,
        Self::ProviderCheck,
        Self::ProviderList,
        Self::ChatGptStatus,
        Self::ChatGptLogin,
        Self::ChatGptImport,
        Self::ChatGptLogout,
        Self::DecisionGet,
        Self::DecisionSet,
        Self::DecisionWarm,
        Self::CacheKeepaliveGet,
        Self::CacheKeepaliveSet,
        Self::AuthLoginStart,
        Self::AuthLoginSubmit,
        Self::AuthLoginCancel,
        Self::AuthStatus,
        Self::ConfigGet,
        Self::ConfigSet,
        Self::DevicePairCreate,
        Self::DeviceList,
        Self::DeviceRevoke,
        Self::JobList,
        Self::JobGet,
        Self::JobCancel,
        Self::ArtifactGet,
        Self::HistorySearch,
        Self::LedgerGet,
        Self::LedgerUpdate,
        Self::WorkspaceRestorePlan,
        Self::WorkspaceRestoreApply,
        Self::UsageGet,
    ];

    /// 返回点分方法名 / Return the canonical dotted method string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::EventSubscribe => "event.subscribe",
            Self::SessionList => "session.list",
            Self::SessionCreate => "session.create",
            Self::SessionGet => "session.get",
            Self::SessionEvents => "session.events",
            Self::MessageContent => "message.content",
            Self::SessionUpdate => "session.update",
            Self::SessionRevert => "session.revert",
            Self::SessionCompact => "session.compact",
            Self::SessionArchive => "session.archive",
            Self::SessionDelete => "session.delete",
            Self::TurnSend => "turn.send",
            Self::TurnInterrupt => "turn.interrupt",
            Self::PrefetchSkip => "prefetch.skip",
            Self::InputCancel => "input.cancel",
            Self::PermissionReply => "permission.reply",
            Self::TierList => "tier.list",
            Self::TierSet => "tier.set",
            Self::FeaturesGet => "features.get",
            Self::FeaturesSet => "features.set",
            Self::PinToggle => "pin.toggle",
            Self::DaemonList => "daemon.list",
            Self::DaemonControl => "daemon.control",
            Self::ModelList => "model.list",
            Self::ModelSetEnabled => "model.set_enabled",
            Self::ProviderDelete => "provider.delete",
            Self::DecisionKeyDelete => "decision.key.delete",
            Self::ProviderSave => "provider.save",
            Self::ProviderCheck => "provider.check",
            Self::ProviderList => "provider.list",
            Self::ChatGptStatus => "chatgpt.status",
            Self::ChatGptLogin => "chatgpt.login",
            Self::ChatGptImport => "chatgpt.import",
            Self::ChatGptLogout => "chatgpt.logout",
            Self::DecisionGet => "decision.get",
            Self::DecisionSet => "decision.set",
            Self::DecisionWarm => "decision.warm",
            Self::CacheKeepaliveGet => "cache.keepalive.get",
            Self::CacheKeepaliveSet => "cache.keepalive.set",
            Self::AuthLoginStart => "auth.login.start",
            Self::AuthLoginSubmit => "auth.login.submit",
            Self::AuthLoginCancel => "auth.login.cancel",
            Self::AuthStatus => "auth.status",
            Self::ConfigGet => "config.get",
            Self::ConfigSet => "config.set",
            Self::DevicePairCreate => "device.pair.create",
            Self::DeviceList => "device.list",
            Self::DeviceRevoke => "device.revoke",
            Self::JobList => "job.list",
            Self::JobGet => "job.get",
            Self::JobCancel => "job.cancel",
            Self::ArtifactGet => "artifact.get",
            Self::HistorySearch => "history.search",
            Self::LedgerGet => "ledger.get",
            Self::LedgerUpdate => "ledger.update",
            Self::WorkspaceRestorePlan => "workspace.restore.plan",
            Self::WorkspaceRestoreApply => "workspace.restore.apply",
            Self::UsageGet => "usage.get",
        }
    }
}

/// 订阅模式 / Event subscription mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscribeMode {
    Baseline,
    Resume,
}

/// event.subscribe 参数 / Parameters for event.subscribe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubscribeParams {
    pub session_ids: Vec<SessionId>,
    pub include_global: bool,
    pub mode: SubscribeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// event.subscribe 返回 / Result for event.subscribe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventSubscribeResult {
    pub subscription_key: String,
    pub mode: SubscribeMode,
    pub cut_gseq: String,
}

/// session.get 包含维度 / Data projection scope for session.get.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionInclude {
    Summary,
    Timeline,
    Tower,
}

/// session.revert 三向回退模式 / Three-way revert mode for session.revert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertMode {
    ContextOnly,
    FilesOnly,
    Both,
}

/// session.compact 压缩模式 / Compaction mode for session.compact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactMode {
    RewindSquash,
    SkeletalHandoff,
}

/// 权限审批决定 / Permission reply decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionDecision {
    Once,
    Always,
    Reject,
}

/// 配置/特性作用域 / Scope for config, tier, and feature settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigScope {
    Machine,
    Project,
    Session,
}

/// 守护进程控制动作 / Daemon control action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonAction {
    Start,
    Stop,
    Restart,
    Logs,
}

/// 会话摘要（对应 session.list）/ Session catalog summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub baseline_tier: Tier,
    pub active_tier: Tier,
    pub archived: bool,
    pub seq: String,
    pub updated_at_ms: i64,
    #[serde(default)]
    pub last_active_at_ms: i64,
}

/// session.create 参数 / Parameters for session.create.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreateParams {
    pub command: CommandMeta,
    pub workspace_id: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub baseline_tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features_override: Option<HarnessFeaturesPatch>,
    pub policy_id: PolicyId,
}

/// session.revert 返回 / Result for session.revert.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRevertResult {
    pub seq: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch_id: Option<EpochId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_job_id: Option<JobId>,
    pub operation_id: OperationId,
}

/// turn.send 参数 / Parameters for turn.send.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnSendParams {
    pub command: CommandMeta,
    pub expected_seq: String,
    pub session_id: SessionId,
    pub content: Vec<Block>,
    pub delivery: InputDeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_override: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_override: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_prefetch: Option<bool>,
}

/// turn.send 返回 / Result for turn.send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSendResult {
    pub input_id: InputId,
    pub seq: String,
    pub status: String,
    pub effective_at: EffectiveAt,
}

/// session.update 的补丁结构 / Patch payload for session.update.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUpdatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<OverrideDuration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features_patch: Option<HarnessFeaturesPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<PolicyId>,
}

/// tier.set 参数 / Parameters for tier.set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierSetParams {
    pub command: CommandMeta,
    pub scope: ConfigScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub tier: Tier,
    pub primary: TierBindingTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<TierBindingTarget>,
}

/// features.get 参数 / Parameters for features.get.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturesGetParams {
    pub scope: ConfigScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// features.get 返回 / Result for features.get.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturesGetResult {
    pub features: HarnessFeatures,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_preset: Option<FeaturePreset>,
}

/// features.set 参数 / Parameters for features.set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturesSetParams {
    pub command: CommandMeta,
    pub scope: ConfigScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<FeaturePreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<HarnessFeaturesPatch>,
}

/// features.set 返回 / Result for features.set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeaturesSetResult {
    pub revision: u64,
    pub next_epoch_required: bool,
}

/// pin.toggle 参数 / Parameters for pin.toggle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinToggleParams {
    pub command: CommandMeta,
    pub expected_seq: String,
    pub session_id: SessionId,
    pub target_kind: PinTargetKind,
    pub target_id: String,
    pub pinned: bool,
}

/// 权限规则 / Permission rule payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRuleSpec {
    pub resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

/// permission.reply 参数 / Parameters for permission.reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionReplyParams {
    pub command: CommandMeta,
    pub permission_id: PermissionId,
    pub decision: PermissionDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<PermissionRuleSpec>,
}

/// 独立配额桶状态（对应 usage.get）/ Independent quota bucket status.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaBucketStatus {
    pub quota_bucket_id: QuotaBucketId,
    pub provider_id: ProviderId,
    pub label: String,
    pub windows: Vec<QuotaWindow>,
}

/// usage.get 返回（对应 SPEC 1.3）/ Usage report returned by usage.get.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageGetResult {
    pub reported: Value,
    pub estimated: Value,
    pub saved_by_squash: u64,
    pub saved_by_prefetch: u64,
    pub quota_buckets: Vec<QuotaBucketStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_remaining_ms: Option<u64>,
    pub unknown_fields: Value,
}

/// 守护进程状态描述 / Managed workspace daemon info.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub daemon_id: DaemonId,
    pub workspace_id: WorkspaceId,
    pub cmd: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// 作业状态描述 / Background job info.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub job_id: JobId,
    pub kind: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<CheckpointId>,
}

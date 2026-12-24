//! 内容寻址 BlobRef、消息/块模型、持久事件信封与瞬时通知（SPEC 1.4, 1.5, 3.1）。
//! Content-addressed BlobRef, message/block model, persistent events, and ephemeral notifications.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::ControlLevel;
use crate::features::HarnessFeatures;
use crate::ids::{
    ArtifactId, CallId, ChangeId, ChapterId, CheckpointId, DaemonId, DeviceId, EpochId, EventId, GateId, InputId,
    JobId, MessageId, NoteId, OperationId, PermissionId, PolicyId, ProviderId, QuotaBucketId, RuleId, RunId,
    ServerInstanceId, SessionId, StepId, StreamId, UsageId, WorkspaceId,
};
use crate::tiers::{OverrideDuration, ThinkingLevel, Tier};

/// 全局统一 BLAKE3 内容寻址引用（SPEC 3.1）/ Unified BLAKE3 content-addressed blob reference.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobRef {
    /// 64 位小写 BLAKE3 十六进制全哈希（对应 blobs/<blake3>）/ 64-char hex BLAKE3 digest.
    pub blake3: String,
    /// 严格等于 blake3[0..8]，用于 h.read / h.edit expected_rev / Strictly blake3[0..8].
    pub rev_short: String,
    /// 原始字节长度 / Original byte length.
    pub bytes: u64,
    /// 媒体类型 / MIME media type.
    pub media_type: String,
}

impl BlobRef {
    /// 从原始字节与媒体类型计算 BLAKE3 BlobRef / Compute a BLAKE3 BlobRef from raw bytes.
    pub fn from_bytes(bytes: &[u8], media_type: impl Into<String>) -> Self {
        Self::from_hash(blake3::hash(bytes), bytes.len() as u64, media_type)
    }

    /// The reference for content that was hashed while it was written, without a copy of it in memory.
    pub fn from_hash(hash: blake3::Hash, bytes: u64, media_type: impl Into<String>) -> Self {
        let blake3 = hash.to_hex().to_string();
        let rev_short = blake3[..8].to_owned();
        Self { blake3, rev_short, bytes, media_type: media_type.into() }
    }
}

/// 正文内联 <note> 提取结构（SPEC 3.1）/ Extracted inline <note> record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteTag {
    /// "decision" | "progress" | "constraint" | "reasoning"
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// "todo" | "active" | "done" | "blocked" | "revoked"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_status: Option<String>,
    pub content: String,
}

/// 前置预取器读取的源码切片（SPEC 3.1）/ Verbatim source slice prefetched before turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchedSlice {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub rev_short: String,
    pub verbatim_lines: String,
    pub reason: String,
}

/// 消息角色 / Conversation message role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// 结构化消息内容块 / Structured message content block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolUse {
        call_id: CallId,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rationale: Option<String>,
    },
    ToolResult {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<crate::ToolImage>,
        call_id: CallId,
        content: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_ref: Option<BlobRef>,
    },
    Image {
        blob: BlobRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alt_text: Option<String>,
    },
    PrefetchedContext {
        slices: Vec<PrefetchedSlice>,
    },
    SystemSquash {
        summary: String,
        squashed_through_seq: u64,
    },
    HarnessNote {
        source: String,
        text: String,
    },
}

/// Format a Harness runtime note block for model consumption without mixing into tool outputs.
pub fn format_harness_note(source: &str, text: &str) -> String {
    format!("<harness_note source=\"{source}\">\n{text}\n</harness_note>")
}

/// 消息来源溯源 / Message provenance metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Provenance {
    User { device_id: DeviceId },
    Model { provider_id: ProviderId, model_id: String, tier: Tier },
    CoreSynthetic,
    Subagent { job_id: JobId },
}

/// 后端原生不透明记录项（用于订阅桥接断点恢复）/ Opaque backend-native item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeItem {
    pub backend: String,
    pub kind: String,
    pub payload: Value,
}

/// 完整消息实体（SPEC 3.1）/ Full persistent message record (SPEC 3.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub seq: u64,
    pub role: Role,
    pub blocks: Vec<Block>,
    pub extracted_notes: Vec<NoteTag>,
    pub skeletal_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_bytes_ref: Option<BlobRef>,
    pub source: Provenance,
    pub is_pinned: bool,
    pub complete: bool,
    pub native_items: Vec<NativeItem>,
}

impl Message {
    /// Tool results and synthetic additions to a request do not start a user turn.
    pub fn is_real_user_input(&self) -> bool {
        self.role == Role::User
            && matches!(self.source, Provenance::User { .. })
            && self.blocks.iter().any(|block| !matches!(block, Block::ToolResult { .. } | Block::HarnessNote { .. }))
    }

    /// A step injection is a real user message, but not a new cache/turn anchor.
    pub fn starts_user_turn(&self) -> bool {
        self.is_real_user_input()
            && !self.native_items.iter().any(|item| item.backend == "harness" && item.kind == "step_input")
    }

    /// Start of the active user turn; preserve all thinking if no user input is visible.
    pub fn active_user_turn_start(messages: &[Self]) -> usize {
        messages.iter().rposition(Self::starts_user_turn).unwrap_or(0)
    }
}

/// 持久事件公共信封（SPEC 1.4）/ Persistent event notification envelope (SPEC 1.4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub event_id: EventId,
    pub stream_id: StreamId,
    /// 流内单调递增序号（十进制字符串）/ Per-stream sequence as decimal string.
    pub seq: String,
    /// 全局单调递增序号（十进制字符串）/ Global sequence as decimal string.
    pub gseq: String,
    pub event_version: u32,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<OperationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(flatten)]
    pub event: PersistentEvent,
}

/// 全部 36 种持久事件类型名 / All 36 persistent event type names from SPEC 1.4.
pub const PERSISTENT_EVENT_TYPES: &[&str] = &[
    "session.created",
    "session.changed",
    "effort.changed",
    "context.activated",
    "input.enqueued",
    "prefetch.completed",
    "input.delivered",
    "input.cancelled",
    "run.started",
    "run.finished",
    "step.started",
    "step.finished",
    "message.started",
    "message.finalized",
    "message.checkpoint",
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
    "artifact.updated",
    "request.prepared",
    "usage.recorded",
    "quota.updated",
    "config.changed",
    "device.changed",
    "catalog.changed",
    "server.recovered",
    "error.recorded",
    "backend.capability_downgraded",
    "file.change.aborted",
];

/// 上下文纪元激活原因 / Reason for activating a new context epoch.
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

/// 预取执行结果动作 / Prefetch completion action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrefetchAction {
    Skipped,
    Pass,
    Prefetch,
    Timeout,
    Disabled,
}

/// 输入投递方式 / Input delivery mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryMode {
    Queue,
    Steer,
}

/// 输入生效时机 / When delivered input takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveAt {
    NextStep,
    NextTurn,
}

/// 运行结束状态 / Run terminal status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Succeeded,
    Failed,
    Cancelled,
    Uncertain,
}

/// 笔记来源 / Source of a recorded ledger note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteSource {
    InlineNote,
    UserRpc,
}

/// Pin 目标类型 / Target kind for Pin toggling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinTargetKind {
    Message,
    FileSlice,
    Note,
}

/// Tier 2 编译预检状态 / Tier-2 compiler/typecheck preflight status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightCompileStatus {
    Passed,
    Failed,
    Skipped,
}

/// 守护进程状态 / Managed daemon state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Running,
    Stopped,
    Failed,
}

/// 文件变更阶段 / File journal phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangePhase {
    Prepared,
    Applied,
    Uncertain,
    Restored,
}

/// 请求可见性 / Request visibility level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestVisibility {
    Wire,
    Logical,
}

/// 设备变更动作 / Device lifecycle action.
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

/// 预取切片引用（用于 prefetch.completed 事件）/ Slice reference in prefetch.completed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchSliceRef {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub rev_short: String,
}

/// 配额窗口观察值 / Observed quota window entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
    pub source: String,
    pub observed_at_ms: i64,
}

/// 工具结果展示载荷（服务端预格式化，前端优先直接渲染）/ Server-formatted tool result display payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultDisplay {
    /// 一行摘要（如 "src/a.rs · 第 1–30 行"、"退出码 0"、"命中 3 处"）/ One-line summary.
    pub summary: String,
    /// 可读正文（保留行号，去掉哈希与 JSON 转义）/ Readable body without hashes or JSON escapes.
    pub body: String,
    /// 语言或内容类型（如 "rust"、"bash"、"grep"、"json"、"text"）/ Language or output kind.
    pub kind: String,
}

/// Token totals of the main requests in one turn or one session, without keepalive and subagent rows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnUsageSummary {
    /// 本轮输入 Token 总量（未缓存输入 + 缓存读 + 已知缓存写）/ Total input tokens.
    pub input_tokens: u64,
    /// 本轮未缓存输入 Token / Uncached input tokens.
    pub uncached_input_tokens: u64,
    /// 本轮输出 Token 总量 / Total output tokens.
    pub output_tokens: u64,
    /// 本轮缓存读取 Token / Cache read tokens.
    pub cache_read_tokens: u64,
    /// 本轮缓存写入 Token（供应商未明确报告时为 None）/ Cache write tokens when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// 缓存命中率（0.0..=1.0；input_tokens > 0 时为 cache_read_tokens / input_tokens）/ Cache hit rate.
    pub cache_hit_rate: f64,
}

impl TurnUsageSummary {
    /// 按现有口径聚合单轮用量与缓存命中率 / Construct from main-request token totals.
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

/// 持久事件载荷（对应 SPEC 1.4 表全部 36 种事件）/ Persistent event payload variants.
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
    /// 每个窗口每级只发一次的交接建议 / Once-per-level, per-window handoff advice.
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
    },
    #[serde(rename = "step.started")]
    StepStarted { run_id: RunId, step_id: StepId, settings: Value, control_level: ControlLevel },
    #[serde(rename = "step.finished")]
    StepFinished {
        run_id: RunId,
        step_id: StepId,
        finish_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_finish_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gate_id: Option<GateId>,
    },
    #[serde(rename = "message.started")]
    MessageStarted {
        message_id: MessageId,
        run_id: RunId,
        role: Role,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step_id: Option<StepId>,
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
    #[serde(rename = "message.checkpoint")]
    MessageCheckpoint { message_id: MessageId, rev: u64, unfinished_ref: BlobRef },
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
    #[serde(rename = "artifact.updated")]
    ArtifactUpdated {
        artifact_id: ArtifactId,
        kind: String,
        version: u64,
        body_ref: BlobRef,
        hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        basis_checkpoint_id: Option<CheckpointId>,
    },
    #[serde(rename = "request.prepared")]
    RequestPrepared {
        run_id: RunId,
        step_id: StepId,
        artifact_ref: BlobRef,
        logical_context_hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wire_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix_change: Option<String>,
        visibility: RequestVisibility,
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
    #[serde(rename = "quota.updated")]
    QuotaUpdated {
        quota_bucket_id: QuotaBucketId,
        provider_id: ProviderId,
        label: String,
        windows: Vec<QuotaWindow>,
        unknown_fields: Value,
    },
    #[serde(rename = "config.changed")]
    ConfigChanged {
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        revision: u64,
        changed_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        template_hashes: Option<Value>,
    },
    #[serde(rename = "device.changed")]
    DeviceChanged {
        device_id: DeviceId,
        action: DeviceAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scopes: Option<Vec<String>>,
    },
    #[serde(rename = "catalog.changed")]
    CatalogChanged { session_id: SessionId, summary_patch: Value },
    #[serde(rename = "server.recovered")]
    ServerRecovered {
        server_instance_id: ServerInstanceId,
        interrupted_run_ids: Vec<RunId>,
        uncertain_job_ids: Vec<JobId>,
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
    /// prepared 阶段文件变更中止（STALE_REVISION 等）的配对终止事件 / Paired terminal event for an aborted prepared file change.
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

/// RPC initialize feature for revision-based live block updates.
pub const LIVE_BLOCK_DELTA_V1: &str = "live_block_delta_v1";

/// Live projection carried by RPC stream.snapshot and subscription.snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveBlock {
    pub session_id: String,
    pub message_id: String,
    pub rev: String,
    pub text: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

/// RPC stream.delta params for live_block_delta_v1, distinct from the
/// original channel-based EphemeralNotification::StreamDelta envelope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveBlockDelta {
    pub session_id: String,
    pub message_id: String,
    pub base_rev: String,
    pub rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<LiveFieldChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<LiveFieldChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveFieldChange {
    Append(String),
    Replace(String),
}

impl LiveFieldChange {
    fn between(old: &str, new: &str) -> Option<Self> {
        match new.strip_prefix(old) {
            Some("") => None,
            Some(suffix) => Some(Self::Append(suffix.to_owned())),
            None => Some(Self::Replace(new.to_owned())),
        }
    }

    fn apply(self, field: &mut String) {
        match self {
            Self::Append(suffix) => field.push_str(&suffix),
            Self::Replace(value) => *field = value,
        }
    }
}

fn advances_rev(base: &str, next: &str) -> bool {
    matches!((base.parse::<u64>(), next.parse::<u64>()), (Ok(a), Ok(b)) if a < b)
}

impl LiveBlock {
    pub fn delta_from(&self, base: &Self) -> Option<LiveBlockDelta> {
        if self.session_id != base.session_id
            || self.message_id != base.message_id
            || !advances_rev(&base.rev, &self.rev)
        {
            return None;
        }
        Some(LiveBlockDelta {
            session_id: self.session_id.clone(),
            message_id: self.message_id.clone(),
            base_rev: base.rev.clone(),
            rev: self.rev.clone(),
            text: LiveFieldChange::between(&base.text, &self.text),
            reasoning: LiveFieldChange::between(&base.reasoning, &self.reasoning),
            thinking_tokens: (self.thinking_tokens != base.thinking_tokens).then(|| self.thinking_tokens.unwrap_or(0)),
            updated_at_ms: (self.updated_at_ms != base.updated_at_ms).then(|| self.updated_at_ms.unwrap_or(0)),
        })
    }

    /// Do not guess when the baseline is missing or a delta is duplicated.
    pub fn apply_delta(&mut self, delta: LiveBlockDelta) -> bool {
        if self.session_id != delta.session_id
            || self.message_id != delta.message_id
            || self.rev != delta.base_rev
            || !advances_rev(&self.rev, &delta.rev)
        {
            return false;
        }
        if let Some(change) = delta.text {
            change.apply(&mut self.text);
        }
        if let Some(change) = delta.reasoning {
            change.apply(&mut self.reasoning);
        }
        if let Some(tokens) = delta.thinking_tokens {
            self.thinking_tokens = (tokens > 0).then_some(tokens);
        }
        if let Some(at) = delta.updated_at_ms {
            self.updated_at_ms = (at > 0).then_some(at);
        }
        self.rev = delta.rev;
        true
    }
}

/// 非持久瞬时通知（SPEC 1.5）/ Non-persistent ephemeral notifications (SPEC 1.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum EphemeralNotification {
    #[serde(rename = "stream.delta")]
    StreamDelta {
        session_id: SessionId,
        run_id: RunId,
        message_id: MessageId,
        rev: u64,
        channel: String,
        delta: String,
    },
    #[serde(rename = "stream.snapshot")]
    StreamSnapshot { session_id: SessionId, message_id: MessageId, rev: u64, blocks: Vec<Block> },
    #[serde(rename = "job.progress")]
    JobProgress { job_id: JobId, percent: Option<u8>, tail: String },
    #[serde(rename = "subscription.snapshot")]
    SubscriptionSnapshot { subscription_key: String, cut_gseq: String, sessions: Vec<Value> },
    #[serde(rename = "subscription.synced")]
    SubscriptionSynced { subscription_key: String, cut_gseq: String },
    #[serde(rename = "subscription.watermark")]
    SubscriptionWatermark { subscription_key: String, gseq: String },
    #[serde(rename = "server.warning")]
    ServerWarning { code: String, message: String },
}

/// 后台作业完成通知载荷（兼容缺省旧字段）/ Background job completion notification payload (tolerant of legacy missing fields).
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

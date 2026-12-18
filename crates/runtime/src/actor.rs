//! 会话 Actor 状态机与单任务消息循环（SPEC 0, 1.4, 3.2, W05）。
//! Session Actor state machine and single-task message loop (SPEC 0, 1.4, 3.2, W05).
//!
//! - 单任务持有全部会话可变状态（`SessionActorState`、`TierRouter`、`SlumpGuard`、待处理队列），无锁串行化回合；
//! - `CancelActiveTurn` 与 `GetSnapshot` 通过 `tokio::select!` 立即响应，绝不被运行中步骤或门禁等待阻塞；
//! - 回合结束时（无论成功、失败或取消）100% 调用 `TierRouter::on_turn_finished` 归还临时借调档位，
//!   并在 `Succeeded` 路径按 `evaluate_idle_squash_policy` 保护只读探查热缓存。

#[path="tool_image_history.rs"]
mod tool_image_history;
#[path = "actor_hot.rs"]
mod hot;
pub use hot::ActorHandoff;
use hot::{FenceSlot, HotCommand};

use std::collections::{BTreeSet, VecDeque};
use std::future::{poll_fn, Future};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_core::Stream;
use harness_context::{
    assemble_rewind_squash, compute_handoff_input_usage, estimate_tokens,
    extract_notes_with_seqs, should_mark_tx_start, AssembledContext, HandoffAction,
    HandoffDecision, HandoffInputUsage, HandoffReason, HotFileEntry, LedgerNoteEntry,
    PreflightGateStatus, RewindSquashInput, SquashOutcome,
};
use harness_store::{Store, StoreError};
use harness_tools::ToolsError;
use harness_types::events::{
    PinTargetKind, PrefetchedSlice, PreflightCompileStatus, RunStatus,
};
use harness_types::backend::StableDeveloperPrefix;
use harness_types::features::tool_surface_for_features;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    BlobRef, Block, CallId, CheckpointId, DeviceId, EphemeralNotification, EpochId,
    HarnessFeatures, InputId, Message, MessageId, ModelEvent, ModelSelector, OperationId,
    OverrideDuration, PersistentEvent, PreparedRequest, Provenance, ProviderError, ProviderId,
    QuotaBucketId, RejectionError, RequestCapabilities, Role, RunId, SessionId, StepId,
    ThinkingLevel, Tier, TokenUsage, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::early_stop::{EarlyStopContext, EarlyStopDecision, CONTINUE_NOTE};

use crate::cache_guard::{
    CacheDowngradeEvent, CacheInvalidationGuard, CapabilityDowngradeStore, Clock, SystemClock,
};
use crate::policy::{
    evaluate_idle_squash_policy, IdleSquashContext, SquashDecision, SquashSkipReason,
};
use crate::rewind::{
    apply_checkpoint_sealed, execute_store_pin_toggle, execute_store_record_note,
    execute_store_revert, execute_store_rewind_squash, execute_store_skeletal_handoff,
    execute_store_upsert_hot_file, execute_store_upsert_hot_files, next_uid, persist_turn_commit_with_notifications, query_tx_writes_and_preflight,
    reconstruct_session_context_from_events, CheckpointEntry, ContextRevertMode, PinToggleOutcome,
    ReconstructedSessionContext, RevertOutcome, RevertRequest, RevertTarget,
    NotificationTurnCommit, StoreRewindSquashRequest, StoreTurnCommitRequest,
};
use crate::slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal};
use crate::tier_router::{
    OverrideOutcome, ResolvedModelTarget, RoutingMode, TierRouter, TierRouterConfig,
    TierRouterError,
};
use crate::tower::{
    ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot,
};

/// `run.finished.reason` 常量：正常完成 / Standard `run.finished.reason` for normal completion.
/// Upper bound for automatic continuations of a truncated reply within one turn.
const MAX_AUTO_CONTINUES: u32 = 3;
/// Consecutive automatic retries after a provider safety-classifier block, per user message (turn).
pub const MAX_SAFETY_RETRIES: u32 = 3;
/// How long a cancelled turn may take to wind down before the actor force-finishes it.
const CANCEL_GRACE: Duration = Duration::from_secs(30);
pub const RUN_FINISHED_REASON_TRUNCATED: &str = "truncated";
pub const RUN_FINISHED_REASON_SUCCEEDED: &str = "succeeded";
/// The wrap-up succeeded, but the original task is waiting for quota recovery.
pub const RUN_FINISHED_REASON_QUOTA_PAUSED: &str = "quota_paused";
/// `run.finished.reason` 常量：模型返回空响应（无有效文本且无工具调用）/ `run.finished.reason` for empty model response.
pub const RUN_FINISHED_REASON_EMPTY_RESPONSE: &str = "empty_model_response";
/// `run.finished.reason` 常量：回合被取消 / `run.finished.reason` for cancelled turn.
pub const RUN_FINISHED_REASON_CANCELLED: &str = "cancelled";
/// `run.finished.reason` 常量：回合失败默认原因 / Default `run.finished.reason` for failed turn.
pub const RUN_FINISHED_REASON_FAILED: &str = "failed";
/// Prefix for a model-reported blocker in the durable run.finished reason.
pub const RUN_FINISHED_REASON_BLOCKER_PREFIX: &str = "needs_human: ";
/// Prefix for a model-confirmed safety block (report_safety_block) in the durable run.finished reason.
pub const RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX: &str = "safety_block: ";
/// 默认排队回合上限（防止无界队列内存增长）/ Default bounded queue capacity for pending turns.
pub const DEFAULT_MAX_PENDING_TURNS: usize = 64;
/// 关闭时等待已 abort 的步骤/工具任务退出的上限 / Bounded wait for aborted step/tool tasks.
const SHUTDOWN_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// 零生命周期异步 Future 别名（SPEC 3.2）/ Lifetime-free boxed future alias (SPEC 3.2).
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 无状态模型事件流（SPEC 3.2）/ Streaming model event stream (SPEC 3.2).
pub type ModelStream =
    Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// 运行时后端抽象（无 `'a` 生命周期）/ Runtime model backend trait (lifetime-free).
pub trait RuntimeBackend: Send + Sync + 'static {
    /// 声明后端能力 / Return capability flags for this backend.
    fn capabilities(&self) -> RequestCapabilities;

    /// 路由后按目标供应商查询能力 / Resolve capabilities for the routed provider.
    fn capabilities_for(&self, _provider_id: &ProviderId) -> RequestCapabilities { self.capabilities() }

    /// A host may publish new local catalog entries after actor construction.
    /// This is a local lookup, not an invitation to probe the provider.
    fn discovered_models_for_explicit_lookup(&self) -> Option<Vec<harness_types::ModelPoolItem>> { None }

    /// 提交前验证原生锚点；纯数组后端无需外部预检 / Validate native anchors before commit; array backends need none.
    fn validate_rewind_target(&self, _session: &SessionId, _provider: &ProviderId, _anchor: &str) -> Result<(), RuntimeError> { Ok(()) }

    /// 模型特定容量，None 保留原策略 / Model-specific capacity; None preserves the existing policy.
    fn context_window_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> { None }
    /// 模型声明的最大输出，None 沿用请求值 / Model-declared max output; None keeps the request value.
    fn max_output_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> { None }
    /// 后端本地会话文件量 / Backend-local conversation data size.
    fn session_data_bytes(&self, _session: &SessionId) -> u64 { 0 }

    /// Snapshot the public text already streamed for a run, including any unfinished step.
    fn streamed_assistant_text(&self, _run: &RunId) -> Option<String> { None }

    /// Remove only the abandoned attempt from the live preview before replaying an API step.
    fn discard_step_output(&self, _run: &RunId, _text: &str, _reasoning: &str) {}

    /// Results already executed inside a CLI turn; consuming these must never execute them again.
    fn take_completed_tools(&self, _session: &SessionId) -> Vec<(CallId, String, ToolExecResult)> { Vec::new() }

    /// Persist routing changes before the next complete turn starts executing.
    fn on_turn_start(&self, _session: &SessionId, _run: &RunId, _events: &[PersistentEvent], _user_turn: bool) -> Result<(), RuntimeError> { Ok(()) }

    /// Confirm a host-issued wrap against its still-live route and recovery receipt.
    fn quota_pause_confirmed(&self, _session: &SessionId, _run: &RunId, _target: &ResolvedModelTarget,
        _wrap: Option<&Value>) -> bool { false }

    /// Return true only after the host durably schedules recovery from a known quota reset.
    fn schedule_quota_recovery(&self, _session: &SessionId, _run: &RunId, _error: &ProviderError) -> bool { false }

    /// Disabled by default; semantic classification belongs to the shared host decision backend.
    /// Host supplies trusted backend kind; provider names and model IDs cannot imply subscription.
    fn tier_cache_provider_kind(&self, _provider:&ProviderId)->String {"unknown".into()}
    fn auto_thresholds(&self)->(f64,f64,u8) {(0.6,0.85,3)}
    fn map_auto_effort(&self,_provider:&ProviderId,_model:&str,effort:ThinkingLevel)->Option<ThinkingLevel> {Some(effort)}
    fn auto_selection_still_enabled(&self,_session:&SessionId,_mode:harness_types::auto_tier::AutoTierMode)->bool {true}
    fn record_tier_decision(&self, _session:&SessionId, _run:&RunId, _message:Option<&MessageId>, _target:&ResolvedModelTarget, _decision:&harness_types::auto_tier::TierDecision) {}
    /// Arm a one-shot switch to a fresh native window for the next request of this session (safety block).
    /// Returns false when the host cannot switch windows for this route.
    fn arm_safety_window_switch(&self, _session: &SessionId) -> bool { false }
    fn early_stop_enabled(&self) -> bool { false }
    fn early_stop_threshold(&self) -> f64 { harness_types::early_stop::DEFAULT_THRESHOLD }
    fn decide_early_stop(&self, _context: EarlyStopContext) -> BoxFuture<EarlyStopDecision> {
        Box::pin(async { EarlyStopDecision::unavailable("unconfigured") })
    }
    /// Host persists an event with run/step keys matching usage. Never changes routing.
    fn record_early_stop(&self, _context: &EarlyStopContext, _decision: &EarlyStopDecision, _resumed: bool, _reason: &str) {}

    fn at_cache_rebuild(&self, _provider: &ProviderId) -> BoxFuture<()> { Box::pin(async {}) }

    fn cache_keepalive_policy(&self, _request:&PreparedRequest)->Option<crate::cache_keepalive::Policy> {None}
    fn cache_keepalive_quota(&self, _request:&PreparedRequest)->Option<f64> {None}
    /// Seconds until a pending subscription quota wake for this session (reset + resume delay).
    fn cache_keepalive_quota_wake(&self, _request:&PreparedRequest)->Option<u64> {None}
    fn cache_keepalive(&self, _request:PreparedRequest, _cancel:CancellationToken)->BoxFuture<Result<crate::cache_keepalive::Probe,ProviderError>> {
        Box::pin(async {Err(ProviderError::Protocol{message:"cache keepalive unsupported".into()})})
    }
    fn cache_keepalive_status(&self, _session:&SessionId, _status:Value) {}
    fn cache_keepalive_restore(&self, _session: &SessionId) -> Option<(PreparedRequest, crate::cache_keepalive::SavedKeeper)> { None }
    fn cache_keepalive_save(&self, _request: &PreparedRequest, _keeper: crate::cache_keepalive::SavedKeeper, _fresh: bool) {}
    fn cache_keepalive_invalidate(&self, _session: &SessionId) {}

    /// Whether the actor or the native backend owns the tool loop for this route.
    fn input_boundary(&self, _session: &SessionId, _provider: &ProviderId, _run: &RunId) -> InputBoundary { InputBoundary::Api }

    fn run_step_with_dispatch(&self, request: PreparedRequest, cancel: CancellationToken, dispatch: Option<Arc<crate::StepDispatch>>, _input_control: Arc<crate::TurnInputControl>, _stable_prefix: Option<StableDeveloperPrefix>) -> BoxFuture<Result<ModelStream, ProviderError>> {
        if let Some(dispatch) = dispatch {
            if let Err(error) = dispatch.begin() { return Box::pin(async { Err(error) }); }
        }
        self.run_step(request, cancel)
    }

    /// Text-only consultation without touching the main live stream, tools or cache.
    fn run_shadow_consult(&self, _request: PreparedRequest, _cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        Box::pin(async { Err(ProviderError::CapabilityUnsupported { capability: "isolated shadow consultation".into() }) })
    }

    /// 启动单步模型请求流 / Start a single model inference step stream.
    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>>;
}

/// 工具执行输出摘要 / Outcome of executing a single host tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<harness_types::ToolImage>,
    pub output: String,
    pub is_error: bool,
    pub applied_file_changes: usize,
    pub squash_requested: bool,
    #[serde(default)]
    pub tracked_op_succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_status: Option<PreflightCompileStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slump_signal: Option<SlumpSignal>,
    /// 有序内部结果：None 成功重置，Some 失败。/ Ordered inner outcomes: None resets on success, Some records failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slump_outcomes: Vec<Option<SlumpSignal>>,
    /// Harness 运行时补充通告（独立通道注入，不混入工具输出）。/ Harness runtime notes injected outside tool results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harness_notes: Vec<(String, String)>,
    /// 本次工具调用产生并需要登记到会话热文件工作集的条目（已按批合并去重）。
    /// Hot-file workset entries produced by this tool call (merged within the batch).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hot_files: Vec<HotFileEntry>,
}

impl ToolExecResult {
    /// 构造成功的只读工具结果 / Construct a successful read-only tool result.
    pub fn ok_readonly(output: impl Into<String>) -> Self {
        Self {
            images: Vec::new(),
            output: output.into(),
            is_error: false,
            applied_file_changes: 0,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        }
    }

    /// 附加一条 Harness 运行时通告，在工具结果之后独立注入。/ Attach a Harness runtime note injected after tool results.
    pub fn with_harness_note(mut self, source: impl Into<String>, text: impl Into<String>) -> Self {
        self.harness_notes.push((source.into(), text.into()));
        self
    }

    /// A successful report_blocker result carries the summary separately from its `ok` output.
    pub fn reported_blocker(&self) -> Option<&str> {
        self.harness_notes.iter().find_map(|(source, text)| {
            (!self.is_error && source == "report_blocker").then_some(text.as_str())
        })
    }

    /// A successful report_blocker / report_safety_block result: (tool name, text, durable run.finished reason).
    pub fn reported_stop(&self) -> Option<(&'static str, String, String)> {
        self.harness_notes.iter().find_map(|(source, text)| {
            if self.is_error { return None; }
            match source.as_str() {
                "report_blocker" => Some(("report_blocker", text.clone(), format!("{RUN_FINISHED_REASON_BLOCKER_PREFIX}{text}"))),
                "report_safety_block" => Some(("report_safety_block", text.clone(), format!("{RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX}{text}"))),
                _ => None,
            }
        })
    }

    /// 构造 D4 行为软拒绝结果（独立分类，不计入工具失败或防滑坡升级）。
    /// Construct an isolated D4 BehaviorSoftReject result.
    pub fn behavior_soft_reject(reject: &crate::behavior_gate::BehaviorSoftReject) -> Self {
        let payload = serde_json::json!({
            "status": "behavior_soft_reject",
            "code": reject.code,
            "rule_id": reject.rule_id,
            "message": reject.message,
            "retry_hint": reject.retry_hint,
            "grant_id": reject.grant_id,
        });
        Self::ok_readonly(payload.to_string())
            .with_harness_note("behavior_gate_soft_reject", reject.code.clone())
    }

    /// 判断是否为 D4 行为软拒绝结果。
    pub fn is_behavior_soft_reject(&self) -> bool {
        self.harness_notes
            .iter()
            .any(|(src, _)| src == "behavior_gate_soft_reject")
    }

    /// 标记本次调用（例如 `Compact2` 下的 `run_code`）内部执行了成功的 `h.edit`/`h.bash` 操作。
    /// Mark that this tool call executed a successful tracked op (`h.edit`/`h.bash`).
    // TODO(W12): W12 工具层接入 `Compact2` 时在此设置真实内部受追踪操作成功信号。
    // TODO(W12): W12 tool runner will populate `tracked_op_succeeded` from `run_code` inner ops.
    pub fn with_tracked_op_succeeded(mut self, succeeded: bool) -> Self {
        self.tracked_op_succeeded = succeeded;
        self
    }

    /// 附加本次工具调用产生的热文件工作集条目 / Attach hot-file workset entries from this tool call.
    pub fn with_hot_files(mut self, hot_files: Vec<HotFileEntry>) -> Self {
        self.hot_files = hot_files;
        self
    }
}

/// 工具执行器抽象（无 `'a` 生命周期）/ Host tool runner trait (lifetime-free).
pub trait ToolRunner: Send + Sync + 'static {
    /// Reset per-logical-call parameter repair budgets at a complete turn boundary.
    fn on_turn_start(&self) {}
    /// Called by the owner of a paused MCP execution future, while permission replies are fenced.
    fn hot_wait_ref(&self, _call: &CallId) -> Option<Value> { None }
    fn restore_hot_wait(&self, _call: &CallId, _wait: &Value) -> Result<(), String> {
        Err("runner cannot restore this wait".into())
    }
    fn has_background_work(&self)->bool {false}
    fn blocks_window_handoff(&self) -> bool {
        self.has_background_work() || self.bridge_job_registry().is_some_and(|jobs| jobs.blocks_handoff())
    }
    fn on_turn_context(&self, _user_input:String, _tier:Tier) {}
    /// 返回已连接 MCP 服务器的工具定义（已规范化）。
    fn mcp_tools_schema(&self) -> Vec<Value> { Vec::new() }
    /// Available only for a managed native deployment. Absent on the cold path.
    fn hot_deploy_tool_schema(&self) -> Option<Value> { None }
    /// Some(allow_session_logs) denotes a readonly tool runner; None permits normal policy checks.
    fn readonly_tool_access(&self) -> Option<bool> { None }
    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> { None }
    fn execute_in_turn_controlled(&self, run: &RunId, call: CallId, name: String, input: Value, cancel: CancellationToken,
        _control: Arc<crate::TurnInputControl>) -> BoxFuture<ToolExecResult> {
        self.execute_in_turn(run, call, name, input, cancel)
    }
    /// 返回已连接 MCP 服务器的指令摘要（写入 Layer 2 静态锚点）。
    fn mcp_skills_entries(&self) -> Vec<String> { Vec::new() }
    /// 挂载（或卸载）Actor 持有的 D4 BehaviorGate 状态机。
    fn attach_behavior_gate(
        &self,
        _gate: Option<Arc<std::sync::Mutex<crate::behavior_gate::BehaviorGate>>>,
        _clock: Option<Arc<dyn Clock>>,
    ) {
    }
    /// 同步 Actor 计算的上下文 token 估算及子代理工具面暴露状态。
    fn on_behavior_gate_context(&self, _context_tokens: u64, _subagent_exposed: bool) {}
    /// Associate bridge tools with one native model response, when observed.
    fn on_behavior_gate_sdk_batch(&self, _batch: &(String, String)) {}
    /// 返回用于流式用量实时回写的原子槽（仅 soft_gate 开启时使用）。
    fn behavior_gate_context_sink(&self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
        None
    }
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult>;

    /// Execute a provider-emitted call with its owning turn's identity.
    fn execute_in_turn(
        &self,
        _run: &RunId,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        self.execute(call_id, name, input, cancel)
    }
}

/// 会话 Actor 状态机状态 / Session Actor finite state machine states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActorState {
    /// 空闲待命（回合边界，已完成借调归还与策略检查）/ Idle at turn boundary.
    Idle,
    /// 回合执行中（模型请求/流式接收中）/ Turn executing model inference.
    Running,
    /// 工具网关执行/审批等待中（不阻塞控制命令与取消）/ Waiting on tool execution gate.
    WaitingGate,
    /// 已收到取消信号、正在排空收敛回 `Idle` / Cancelling active turn before returning to Idle.
    Cancelling,
    /// Actor 已关闭 / Actor shut down.
    Closed,
}

/// 会话 Actor 运行时错误 / Runtime errors returned by `SessionActorHandle`.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    RouterInit(#[from] TierRouterError),
    #[error("empty turn input")]
    EmptyTurnInput,
    #[error("session actor is closed")]
    ActorClosed,
    #[error("rejected: {0}")]
    Rejected(#[from] RejectionError),
    #[error("max steps per turn ({0}) exceeded")]
    MaxStepsExceeded(usize),
    #[error("capability downgrade store i/o error: {0}")]
    DowngradeStoreIo(String),
    #[error("automatic job notification is deferred")]
    JobWakeDeferred,
    #[error("pending turn queue full (capacity {capacity})")]
    QueueFull { capacity: usize },
    #[error("effort override conflict on queued turn '{input_id}': request already specifies an override")]
    EffortOverrideConflict { input_id: String },
    #[error("store error: {0}")]
    Store(String),
    #[error("tools error: {0}")]
    Tools(String),
    #[error("i/o error: {0}")]
    Io(String),
    #[error("session actor is busy executing a turn")]
    SessionBusy,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("revision conflict: expected seq {expected_seq}, actual {actual_seq}")]
    RevisionConflict { expected_seq: u64, actual_seq: u64 },
}

impl From<StoreError> for RuntimeError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::RevisionConflict {
                expected_seq,
                actual_seq,
                ..
            } => Self::RevisionConflict {
                expected_seq,
                actual_seq,
            },
            StoreError::NotFound { entity, id } => Self::NotFound(format!("{entity}: {id}")),
            StoreError::InvalidArgument(msg) => Self::InvalidArgument(msg),
            other => Self::Store(other.to_string()),
        }
    }
}

impl From<ToolsError> for RuntimeError {
    fn from(err: ToolsError) -> Self {
        Self::Tools(err.to_string())
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// 会话 Actor 启动配置 / Configuration used to spawn a `SessionActor`.
#[derive(Clone)]
pub struct SessionActorConfig {
    pub session_id: SessionId,
    pub features: HarnessFeatures,
    pub router_config: TierRouterConfig,
    pub estimated_window_tokens: u64,
    pub max_steps_per_turn: usize,
    /// Automatically continue a turn whose reply was cut off by an output limit. Off by default.
    pub auto_continue_on_truncation: bool,
    /// Automatically retry (up to MAX_SAFETY_RETRIES) when the provider's safety classifier blocks a reply.
    pub auto_retry_safety_block: bool,
    pub max_pending_turns: usize,
    in_turn_rollover_limit: Option<u64>,
    initial_prompt_prefix: Option<(Vec<String>, Value)>,
    delegation_tools_schema: Option<Value>,
    downgrade_store: Option<(Arc<dyn CapabilityDowngradeStore>, String, Arc<dyn Clock>)>,
    /// 跨重启单调起始回合序号（默认 1）/ Initial monotonic run sequence across restarts (default: 1).
    pub initial_run_seq: u64,
    pub initial_baseline: Option<ModelSelector>,
    store: Option<Arc<Store>>,
    workspace_id: Option<WorkspaceId>,
    workspace_root: Option<PathBuf>,
    context_config: Option<ContextAssemblyConfig>,
    reconstructed_context: Option<ReconstructedSessionContext>,
    clock: Arc<dyn Clock>,
    job_wake: Arc<Notify>,
    idle_wake_tx: Option<mpsc::Sender<()>>,
    busy_wake_tx: Option<mpsc::Sender<()>>,
}

impl std::fmt::Debug for SessionActorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionActorConfig")
            .field("session_id", &self.session_id)
            .field("features", &self.features)
            .field("router_config", &self.router_config)
            .field("estimated_window_tokens", &self.estimated_window_tokens)
            .field("max_steps_per_turn", &self.max_steps_per_turn)
            .field("max_pending_turns", &self.max_pending_turns)
            .field("has_downgrade_store", &self.downgrade_store.is_some())
            .finish()
    }
}

impl SessionActorConfig {
    /// 使用默认窗口估计（0）与最大步数（32）构建配置 / Construct config with sensible defaults.
    pub fn new(
        session_id: SessionId,
        features: HarnessFeatures,
        router_config: TierRouterConfig,
    ) -> Self {
        Self {
            session_id,
            features,
            router_config,
            estimated_window_tokens: 0,
            // 只兜底失控循环：原生工具循环（AGY 网关、GPT 直连）的长任务一回合常超过 32 步，
            // 达到上限会把回合判为失败。/ Runaway guard only; long native-loop turns routinely exceed 32 steps.
            max_steps_per_turn: 1000,
            auto_continue_on_truncation: false,
            auto_retry_safety_block: false,
            max_pending_turns: DEFAULT_MAX_PENDING_TURNS,
            in_turn_rollover_limit: None,
            initial_prompt_prefix: None,
            delegation_tools_schema: None,
            downgrade_store: None,
            initial_run_seq: 1,
            initial_baseline: None,
            store: None,
            workspace_id: None,
            workspace_root: None,
            context_config: None,
            reconstructed_context: None,
            clock: Arc::new(SystemClock),
            job_wake: Arc::new(Notify::new()),
            idle_wake_tx: None,
            busy_wake_tx: None,
        }
    }

    /// Continue a private API delegation across skeletal context windows.
    pub fn with_in_turn_rollovers(
        mut self,
        limit: u64,
        initial_prompt_prefix: Option<(Vec<String>, Value)>,
        tools_schema: Value,
    ) -> Self {
        self.in_turn_rollover_limit = Some(limit);
        self.initial_prompt_prefix = initial_prompt_prefix;
        self.delegation_tools_schema = Some(tools_schema);
        self.max_steps_per_turn = usize::MAX;
        self
    }

    /// 注入会话时钟（用于测试确定性缓存 TTL 到期评估）/ Inject clock for deterministic cache TTL checks.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// 注入后台作业完成唤醒 Notify / Attach job-completion wake Notify for idle wakeup.
    pub fn with_job_wake(mut self, job_wake: Arc<Notify>) -> Self {
        self.job_wake = job_wake;
        self
    }

    /// 绑定空闲唤醒通知通道（由宿主接收并投递 job_notification）/ Attach idle-wake sender channel.
    pub fn with_idle_wake_tx(mut self, tx: mpsc::Sender<()>) -> Self {
        self.idle_wake_tx = Some(tx);
        self
    }

    /// 回合进行中有后台作业结束时的唤醒通道：宿主据此把结束通知排进队列，在当前工具批结束后送达。
    /// Wake channel for jobs that finish while a turn runs, so the host can queue their notices now.
    pub fn with_busy_wake_tx(mut self, tx: mpsc::Sender<()>) -> Self {
        self.busy_wake_tx = Some(tx);
        self
    }

    /// 设置起始回合序号（用于服务重启后恢复单调递增）/ Set initial run sequence for restart recovery.
    pub fn with_initial_run_seq(mut self, seq: u64) -> Self {
        self.initial_run_seq = seq.max(1);
        self
    }

    /// 设置排队回合上限（反压保护）/ Set max queued pending turns capacity.
    pub fn with_max_pending_turns(mut self, max_pending_turns: usize) -> Self {
        self.max_pending_turns = max_pending_turns;
        self
    }

    /// 设置估计的上下文窗口 Token 数（用于路径 A/B 路由判断）/ Set estimated window token count.
    pub fn with_estimated_window_tokens(mut self, tokens: u64) -> Self {
        self.estimated_window_tokens = tokens;
        self
    }

    /// 绑定跨会话能力降级持久化存储、能力表版本与时钟 / Attach cross-session downgrade store.
    pub fn with_downgrade_store(
        mut self,
        store: Arc<dyn CapabilityDowngradeStore>,
        capability_table_version: impl Into<String>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        self.downgrade_store = Some((store, capability_table_version.into(), clock));
        self
    }

    /// 绑定单一 SQLite/Blob Store，用于单写事务事件落盘、文件回退与重建 / Attach Store.
    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.store = Some(store);
        self
    }

    /// 绑定会话所属工作区 ID 与磁盘根目录（用于文件级回退）/ Attach workspace ID and root path.
    pub fn with_workspace(
        mut self,
        workspace_id: WorkspaceId,
        workspace_root: PathBuf,
    ) -> Self {
        self.workspace_id = Some(workspace_id);
        self.workspace_root = Some(workspace_root);
        self
    }

    /// 启用 15k 抽骨记忆塔与四层三明治请求拼装管道 / Enable 15k skeletal tower & 4-layer sandwich pipeline.
    pub fn with_context_config(mut self, config: ContextAssemblyConfig) -> Self {
        self.context_config = Some(config);
        self
    }

    /// 注入从事件日志重建的会话上下文状态（用于重启恢复）/ Seed actor with event-reconstructed context.
    pub fn with_reconstructed_context(
        mut self,
        reconstructed: ReconstructedSessionContext,
    ) -> Self {
        self.reconstructed_context = Some(reconstructed);
        self
    }
}

/// 提交给会话 Actor 的回合请求 / Turn submission payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub user_input: String,
    /// Accepted ingress ID; keep run.started correlated with turn.send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_id: Option<String>,
    #[serde(default)]
    pub user_content: Vec<Block>,
    /// 服务端已接受的用户消息 ID，定稿必须沿用 / Reuse the server-accepted user message ID at finalization.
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
    pub user_steer_notes: Vec<String>,
    #[serde(default)]
    pub harness_notes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_notification_meta: Option<serde_json::Value>,
    /// Trusted durable receipt IDs, supplied only by notification admission.
    #[serde(skip)]
    pub job_notification_ids: Vec<String>,
    /// (account, provider, model) selected by the server for this autonomous wake.
    #[serde(skip)]
    pub job_notification_route: Option<(String, String, String)>,
}

impl TurnRequest {
    /// 构造标准回合请求 / Construct a standard turn request.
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
            user_steer_notes: Vec::new(),
            harness_notes: Vec::new(),
            job_notification_meta: None,
            job_notification_ids: Vec::new(),
            job_notification_route: None,
        }
    }

    /// Preserve an already accepted input ID without changing the user payload.
    pub fn with_input_id(mut self, input_id: impl Into<String>) -> Self {
        self.input_id = Some(input_id.into());
        self
    }

    /// 附带一个显式越级选择器 / Attach an explicit `ModelSelector` override to this turn.
    pub fn with_override(mut self, selector: ModelSelector) -> Self {
        self.override_selector = Some(selector);
        self
    }

    /// 显式声明在回合结束时折叠 / Request explicit `squash_transaction: true`.
    pub fn with_explicit_squash(mut self, squash: bool) -> Self {
        self.explicit_squash_requested = squash;
        self
    }

    /// 附带本轮预取源码切片 / Attach prefetched source slices for Layer 4.
    pub fn with_prefetched_slices(mut self, slices: Vec<PrefetchedSlice>) -> Self {
        self.prefetched_slices = slices;
        self
    }

    /// 附带本轮用户实时 Steer 插话 / Attach real-time [USER STEER] notes for Layer 4.
    pub fn with_user_steer_notes(mut self, notes: Vec<String>) -> Self {
        self.user_steer_notes = notes;
        self
    }

    /// 附带本轮末尾注入的 Harness 调查通告 / Attach tail HarnessNote entries (e.g. prefetch agent findings).
    pub fn with_harness_notes(mut self, notes: Vec<(String, String)>) -> Self {
        self.harness_notes = notes;
        self
    }
}

/// 回合中单次工具调用的记录（含可能注入的防滑坡头）/ Tool execution record for a turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutputRecord {
    pub call_id: CallId,
    pub name: String,
    pub output: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slump_escalation: Option<SlumpEscalation>,
}

/// 单个回合完成后的完整结构化回执 / Structured result returned once a turn completes.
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

/// 会话 Actor 当前只读快照 / Point-in-time read-only snapshot of actor state.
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
    pub startup_warnings: Vec<EphemeralNotification>,
    pub epoch_no: u64,
    pub window_message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_blake3: Option<String>,
}

/// 面向实时 Actor 的三向回退请求 / Live actor three-way revert request.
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

/// 面向实时 Actor 的显式压缩请求（对应 session.compact）/ Explicit compact request for SessionActor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorCompactRequest {
    pub mode: CompactMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_checkpoint_id: Option<CheckpointId>,
    #[serde(default)]
    pub explicit_squash_requested: bool,
}

/// 显式压缩执行结果 / Result of an explicit session.compact operation.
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

/// 窗口输入用量来源标记（区分真实后端规范回报与本地回退估算）/ Source provenance for window input token accounting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowUsageSource {
    ReportedCanonical,
    #[default]
    LocalEstimated,
}

/// 会话上下文与记忆塔只读快照 / Read-only snapshot of live context window, tower, and checkpoints.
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
pub enum InputPolicy { NextTurn, Queue, Steer }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoundary { Api, ClaudeSdk, NextTurn }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDisposition { Prepare, Injected, Uncertain }

type TurnReply = oneshot::Receiver<Result<TurnOutcome, RuntimeError>>;
type PendingInputFence = Box<dyn FnOnce(&MessageId) -> Result<bool, RuntimeError> + Send>;
pub type AcceptedInputChannels = (oneshot::Receiver<InputDisposition>, oneshot::Sender<TurnRequest>, TurnReply);

struct DeferredInput {
    policy: InputPolicy,
    route: Option<ResolvedModelTarget>,
    origin_run: Option<RunId>,
    device_id: DeviceId,
    disposition: oneshot::Sender<InputDisposition>,
    prepared: oneshot::Receiver<TurnRequest>,
}

enum ActorCommand {
    Hot(Box<HotCommand>),
    SubmitTurn {
        request: TurnRequest,
        deferred: Option<DeferredInput>,
        reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
    },
    SetEffort {
        selector: ModelSelector,
        reply: oneshot::Sender<Result<OverrideOutcome, RuntimeError>>,
    },
    UpdateBaseline {
        selector: ModelSelector,
        reply: oneshot::Sender<Result<OverrideOutcome, RuntimeError>>,
    },
    NotifyContextCompacted {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    UpdateFeatures {
        features: HarnessFeatures,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    WithdrawQueuedInput {
        input_id: InputId,
        commit: PendingInputFence,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    CancelActiveTurn {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    CancelRun {
        expected_run_id: RunId,
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    RefreshTierBindings {
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ClearCapabilityDowngrade {
        provider_id: ProviderId,
        model_id: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ClearAllCapabilityDowngrades {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Revert {
        request: ActorRevertRequest,
        reply: oneshot::Sender<Result<RevertOutcome, RuntimeError>>,
    },
    CompactRewindCutoff {
        request: ActorCompactRequest,
        expected_seq: u64,
        reply: oneshot::Sender<Result<Option<u64>, RuntimeError>>,
    },
    Compact {
        request: ActorCompactRequest,
        expected_seq: Option<u64>,
        reply: oneshot::Sender<Result<CompactOutcome, RuntimeError>>,
    },
    TogglePin {
        target_kind: PinTargetKind,
        target_id: String,
        pinned: bool,
        reply: oneshot::Sender<Result<PinToggleOutcome, RuntimeError>>,
    },
    BridgeHandoff {
        run_id: String,
        preview_epoch: Option<String>,
        migration: Option<crate::rewind::NativeHandoffCommit>,
        reply: oneshot::Sender<Result<Value, RuntimeError>>,
    },
    RecordNote {
        note: LedgerNoteEntry,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    UpsertHotFile {
        file: HotFileEntry,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ContextSnapshot {
        reply: oneshot::Sender<Result<ContextStateSnapshot, RuntimeError>>,
    },
    AssembleCurrentContext {
        prefetched_slices: Vec<PrefetchedSlice>,
        user_steer_notes: Vec<String>,
        reply: oneshot::Sender<Result<AssembledContext, RuntimeError>>,
    },
    RestoreFromStoreEvents {
        reply: oneshot::Sender<Result<ContextStateSnapshot, RuntimeError>>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<SessionActorSnapshot, RuntimeError>>,
    },
    ReadyForJobWake {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// 会话 Actor 外部句柄（可克隆，全部通信经由单一消息通道）。
/// Cloneable handle to the single-task `SessionActor`.
#[derive(Clone)]
pub struct SessionActorHandle {
    tx: mpsc::Sender<ActorCommand>,
    shutdown_status: watch::Receiver<Option<Result<(), RuntimeError>>>,
}

#[derive(Clone)]
pub struct WeakSessionActorHandle {
    tx: mpsc::WeakSender<ActorCommand>,
    shutdown_status: watch::Receiver<Option<Result<(), RuntimeError>>>,
}

impl WeakSessionActorHandle {
    pub fn upgrade(&self) -> Option<SessionActorHandle> {
        Some(SessionActorHandle { tx: self.tx.upgrade()?, shutdown_status: self.shutdown_status.clone() })
    }
}

impl SessionActorHandle {
    pub fn downgrade(&self) -> WeakSessionActorHandle {
        WeakSessionActorHandle { tx: self.tx.downgrade(), shutdown_status: self.shutdown_status.clone() }
    }

    /// 启动新的会话 Actor 任务并返回句柄 / Spawn a new `SessionActor` task and return its handle.
    pub fn spawn<B, T>(
        config: SessionActorConfig,
        backend: Arc<B>,
        tools: Arc<T>,
    ) -> Result<Self, RuntimeError>
    where
        B: RuntimeBackend,
        T: ToolRunner,
    {
        // Initialization completes synchronously before a handle is exposed.
        // The tiny downgrade file uses path-scoped in-process and OS file locks.
        let guard = match config.downgrade_store {
            Some((store, version, clock)) => {
                CacheInvalidationGuard::with_store(version, clock, store)
            }
            None => CacheInvalidationGuard::new(),
        };
        let mut router = TierRouter::new_with_guard(config.router_config.clone(), guard)?;
        if let Some(selector) = config.initial_baseline {
            router.update_baseline(selector).map_err(RuntimeError::Rejected)?;
        }
        let (tx, rx) = mpsc::channel(64);
        let (shutdown_status_tx, shutdown_status) = watch::channel(None);
        let (
            tower_engine,
            window_messages,
            checkpoints,
            active_checkpoint,
            tx_start_checkpoint,
            next_msg_seq,
            last_file_change_cut,
            completed_turns,
            last_cache_activity_ms,
            last_canonical_input_usage,
            estimated_window_tokens,
            window_usage_source,
        ) = if let Some(reconstructed) = config.reconstructed_context {
            let max_msg_seq = reconstructed
                .window_messages
                .iter()
                .map(|m| m.seq)
                .max()
                .unwrap_or(0)
                + 1;
            let active_cp = reconstructed
                .active_checkpoint_id
                .as_ref()
                .and_then(|id| {
                    reconstructed
                        .checkpoints
                        .iter()
                        .find(|c| &c.checkpoint_id == id)
                        .cloned()
                });
            let tx_cp = reconstructed
                .tx_start_checkpoint_id
                .as_ref()
                .and_then(|id| {
                    reconstructed
                        .checkpoints
                        .iter()
                        .find(|c| &c.checkpoint_id == id)
                        .cloned()
                });
            let file_cut = active_cp
                .as_ref()
                .map(|c| c.file_change_cut)
                .or_else(|| reconstructed.checkpoints.last().map(|c| c.file_change_cut))
                .unwrap_or(0);
            let engine = config
                .context_config
                .map(|cfg| TowerEngine::from_snapshot(cfg, reconstructed.tower_state));
            let (reported, win_tokens, source) =
                if let Some(u) = reconstructed.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
                    (
                        Some(u),
                        u.total_input_tokens,
                        WindowUsageSource::ReportedCanonical,
                    )
                } else {
                    let est = if config.estimated_window_tokens > 0 {
                        config.estimated_window_tokens
                    } else {
                        estimate_local_window_tokens(engine.as_ref(), &reconstructed.window_messages)
                    };
                    (None, est, WindowUsageSource::LocalEstimated)
                };
            (
                engine,
                reconstructed.window_messages,
                reconstructed.checkpoints,
                active_cp,
                tx_cp,
                max_msg_seq,
                file_cut,
                reconstructed.completed_turns,
                reconstructed.last_cache_activity_ms,
                reported,
                win_tokens,
                source,
            )
        } else {
            (
                config.context_config.map(TowerEngine::new),
                Vec::new(),
                Vec::new(),
                None,
                None,
                1,
                0,
                0,
                None,
                None,
                config.estimated_window_tokens,
                WindowUsageSource::LocalEstimated,
            )
        };

        let pending_slump: bool = config.store.as_ref().map(|store| store.read_with(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)", [format!("pending_slump:{}", config.session_id.as_str())], |r|r.get(0))?))).transpose()?.unwrap_or(false);
        let auto_slump_protection=config.store.as_ref().and_then(|s|s.read_with(|c|Ok(c.query_row("SELECT value_json FROM meta WHERE key=?1",[format!("auto_slump_protection:{}",config.session_id.as_str())],|r|r.get::<_,String>(0)).ok())).ok().flatten()).and_then(|s|s.parse().ok()).unwrap_or(0);
        let behavior_gate = if config.features.soft_gate {
            let gate = Arc::new(std::sync::Mutex::new(
                crate::behavior_gate::BehaviorGate::new(),
            ));
            tools.attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&config.clock)));
            Some(gate)
        } else {
            None
        };
        let mut tower_engine = tower_engine;
        if let (Some(engine), Some(schema)) = (&mut tower_engine, config.delegation_tools_schema) {
            engine.configure_delegation(schema);
        }
        if let (Some(engine), Some((layers, schema))) =
            (&mut tower_engine, config.initial_prompt_prefix)
        {
            let state = engine.state_mut();
            state.legacy_prompt_prefix = Some((state.epoch_no, layers, schema));
        }
        let mut actor = SessionActor {
            session_id: config.session_id,
            state: SessionActorState::Idle,
            features: config.features,
            behavior_gate,
            tier_router: router,
            slump_guard: SlumpGuard::new(),
            estimated_window_tokens,
            last_canonical_input_usage,
            window_usage_source,
            max_steps_per_turn: config.max_steps_per_turn,
            auto_continue_on_truncation: config.auto_continue_on_truncation,
            auto_retry_safety_block: config.auto_retry_safety_block,
            in_turn_rollover_limit: config.in_turn_rollover_limit,
            max_pending_turns: config.max_pending_turns,
            backend,
            tools,
            store: config.store,
            workspace_id: config.workspace_id,
            workspace_root: config.workspace_root,
            tower_engine,
            window_messages,
            checkpoints,
            active_checkpoint,
            tx_start_checkpoint,
            exploration_basis_checkpoint: None,
            cumulative_tx_exploration_tokens: 0,
            cumulative_tx_thinking_tokens: 0,
            last_assembled: None,
            last_file_change_cut,
            last_cache_activity_ms,
            clock: config.clock,
            shutdown_status: shutdown_status_tx,
            pending_turns: VecDeque::new(),
            safety_retry_count: 0,
            safety_switch_pending: false,
            safety_window_switched: false,
            preparing: None,
            active_turn: None,
            hot_cache_preserved: true,
            completed_turns,
            next_run_seq: config.initial_run_seq.max(1),
            next_input_seq: 1,
            next_msg_seq,
            startup_warnings_emitted: false,
            next_step_routing_mode: RoutingMode::InPlace,
            pending_once_override: None,
            tier_history: Default::default(),
            auto_slump_protection,
            pending_slump,
            cache_keeper:Default::default(), cache_request:None, cache_policy:None,
            cache_probe: None,
            job_wake: config.job_wake,
            idle_wake_tx: config.idle_wake_tx,
            busy_wake_tx: config.busy_wake_tx,
            job_wake_deferred: false,
        };
        if let Some((request, saved)) = actor.backend.cache_keepalive_restore(&actor.session_id) {
            if let Some(policy) = actor.backend.cache_keepalive_policy(&request) {
                let now = crate::clock_util::now(actor.clock.as_ref());
                let started_ms = saved.started_ms;
                actor.cache_keeper = crate::cache_keepalive::Keeper::restore(saved, actor.clock.as_ref(), policy.ttl_secs);
                if actor.cache_keeper.paused.is_none() { actor.last_cache_activity_ms = Some(started_ms); }
                actor.cache_keeper.set_quota_wake(actor.backend.cache_keepalive_quota_wake(&request));
                actor.cache_policy = Some(policy);
                actor.cache_request = Some((request, now));
                actor.publish_cache_status(false);
            }
        }
        tokio::spawn(actor.run_loop(rx));
        Ok(Self {
            tx,
            shutdown_status,
        })
    }

    /// 提交回合请求并返回结果接收端（不借用 `&self` 跨越等待，便于在释放全部句柄后等待收敛）。
    /// Submit a turn and return its reply channel without borrowing `&self` across `.await`.
    pub async fn submit_turn_channel(
        &self,
        request: TurnRequest,
    ) -> Result<oneshot::Receiver<Result<TurnOutcome, RuntimeError>>, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::SubmitTurn {
                request,
                deferred: None,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        Ok(reply_rx)
    }

    /// Reserve a FIFO position before any independent preparation.
    pub async fn admit_turn(&self, request: TurnRequest, policy: InputPolicy) -> Result<AcceptedInputChannels, RuntimeError> {
        let (command, channels) = Self::accepted_command(request, policy, DeviceId::new("local-device"));
        self.tx.send(command).await.map_err(|_| RuntimeError::ActorClosed)?;
        Ok(channels)
    }

    pub fn try_admit_turn(&self, request: TurnRequest, policy: InputPolicy, device_id: DeviceId) -> Result<AcceptedInputChannels, RuntimeError> {
        let (command, channels) = Self::accepted_command(request, policy, device_id);
        self.tx.try_send(command).map_err(|error| match error {
            mpsc::error::TrySendError::Closed(_) => RuntimeError::ActorClosed,
            mpsc::error::TrySendError::Full(_) => RuntimeError::QueueFull { capacity: self.tx.max_capacity() },
        })?;
        Ok(channels)
    }

    /// Withdraw an input still in this actor's FIFO. The durable fence runs before
    /// removal, while this actor alone owns it; prepared or step-selected inputs
    /// cannot be withdrawn through this boundary.
    pub async fn withdraw_queued_input(
        &self,
        input_id: InputId,
        commit: impl FnOnce(&MessageId) -> Result<bool, RuntimeError> + Send + 'static,
    ) -> Result<bool, RuntimeError> {
        let (reply, received) = oneshot::channel();
        self.tx.send(ActorCommand::WithdrawQueuedInput { input_id, commit: Box::new(commit), reply })
            .await.map_err(|_| RuntimeError::ActorClosed)?;
        received.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    fn accepted_command(request: TurnRequest, policy: InputPolicy, device_id: DeviceId) -> (ActorCommand, AcceptedInputChannels) {
        let (disposition, rx) = oneshot::channel();
        let (prepare, prepared) = oneshot::channel();
        let (reply, outcome) = oneshot::channel();
        let deferred = Some(DeferredInput { policy, route: None, origin_run: None, device_id, disposition, prepared });
        (ActorCommand::SubmitTurn { request, deferred, reply }, (rx, prepare, outcome))
    }

    /// 提交一条回合消息（并发提交将由 Actor 严格按 FIFO 串行化执行）。
    /// Submit a turn; concurrent submissions are strictly serialized by the actor queue.
    pub async fn submit_turn(&self, request: TurnRequest) -> Result<TurnOutcome, RuntimeError> {
        let reply_rx = self.submit_turn_channel(request).await?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 对应 `session.update` 更新会话基准档位，不打断运行中的 `Turn`/`Once` 越级或熔断提档。
    /// Update session baseline without interrupting an active temporary override or slump escalation.
    pub async fn update_baseline(
        &self,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpdateBaseline {
                selector,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 通知运行时上下文已执行 `Rewind-Squash` / `Skeletal Handoff`，重置缓存守卫基线。
    /// Notify runtime that context compaction occurred, resetting cache guard baselines.
    pub async fn notify_context_compacted(&self) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::NotifyContextCompacted { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 显式设置模型/思考越级（`Once` / `Turn` / `Pinned`）/ Apply an explicit effort override.
    pub async fn set_effort(
        &self,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        Self::send_effort(&self.tx, selector).await
    }

    async fn send_effort(
        tx: &mpsc::Sender<ActorCommand>,
        selector: ModelSelector,
    ) -> Result<OverrideOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(ActorCommand::SetEffort {
                selector,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Bridge tools set effort through the actor mailbox without keeping the actor alive.
    pub fn bridge_effort_handler(&self) -> impl Fn(Value) -> BoxFuture<ToolExecResult> + Send + Sync + 'static {
        let tx = self.tx.downgrade();
        move |mut input| {
            let tx = tx.clone();
            Box::pin(async move {
                // A bridge cannot change the already-running provider request. By default,
                // apply the tool's override once, to the next model request.
                if let Some(arguments) = input.as_object_mut() {
                    if arguments.get("duration").is_none_or(Value::is_null) {
                        arguments.insert("duration".to_owned(), json!("once"));
                    }
                }
                let result = match (parse_effort_selector(&input), tx.upgrade()) {
                    (Ok(selector), Some(tx)) => Self::send_effort(&tx, selector).await.map_err(|err| err.to_string()),
                    (Ok(_), None) => Err(RuntimeError::ActorClosed.to_string()),
                    (Err(err), _) => Err(err),
                };
                match result {
                    Ok(outcome) => ToolExecResult::ok_readonly(json!({
                        "ok": true, "active_tier": outcome.active.tier,
                        "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
                        "active_thinking": outcome.active.thinking, "duration": outcome.duration,
                        "routing_mode": outcome.routing_mode,
                    }).to_string()),
                    Err(err) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(err) },
                }
            })
        }
    }

    /// 动态更新特性开关（如开启/关闭 `enable_anti_slump`）/ Update runtime `HarnessFeatures`.
    pub async fn update_features(&self, features: HarnessFeatures) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpdateFeatures {
                features,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 立即取消当前正在运行的回合（不会阻塞在流/工具等待上）；返回是否有运行中回合被取消。
    /// Cancel the active turn immediately without blocking on pending turns or tool gates.
    pub async fn cancel_active_turn(&self) -> Result<bool, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::CancelActiveTurn { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 仅当当前活动回合 ID 匹配 expected_run_id 时才取消，防止旧中断取消新回合。
    /// Cancel only if the active turn matches expected_run_id, preventing stale interrupts from cancelling newer turns.
    pub async fn cancel_run(&self, expected_run_id: RunId) -> Result<bool, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::CancelRun {
                expected_run_id,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 刷新 Actor 内部四档位绑定与模型池 / Refresh all four tier bindings and enabled pool inside the actor.
    pub async fn refresh_tier_bindings(
        &self,
        tier_bindings: Vec<harness_types::TierBindingInfo>,
        enabled_pool: Vec<harness_types::ModelPoolItem>,
    ) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RefreshTierBindings {
                tier_bindings,
                enabled_pool,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 手动清除指定「模型 + 通道」的跨会话降级记录 / Clear downgrade for a specific model+channel.
    pub async fn clear_capability_downgrade(
        &self,
        provider_id: ProviderId,
        model_id: impl Into<String>,
    ) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ClearCapabilityDowngrade {
                provider_id,
                model_id: model_id.into(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 手动清除全部能力降级记录 / Clear all capability downgrades.
    pub async fn clear_all_capability_downgrades(&self) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ClearAllCapabilityDowngrades { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Check for an idle actor under the caller's admission gate. If busy, keep a wake
    /// pending so the worker snapshots the durable queue after the actor is idle again.
    pub async fn ready_for_job_wake(&self) -> Result<bool, RuntimeError> {
        let (reply, result) = oneshot::channel();
        self.tx.send(ActorCommand::ReadyForJobWake { reply }).await.map_err(|_| RuntimeError::ActorClosed)?;
        result.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 获取当前 Actor 状态快照 / Fetch a point-in-time snapshot of the actor state.
    pub async fn snapshot(&self) -> Result<SessionActorSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Snapshot { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 执行三向回退（仅对话 / 仅文件 / 同步回退）/ Execute three-way revert (ContextOnly / FilesOnly / Both).
    pub async fn revert(&self, request: ActorRevertRequest) -> Result<RevertOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Revert {
                request,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 显式执行上下文压缩或抽骨换窗（对应 session.compact）/ Explicitly execute Rewind-Squash or Skeletal Handoff.
    pub async fn compact(
        &self,
        request: ActorCompactRequest,
    ) -> Result<CompactOutcome, RuntimeError> {
        self.compact_checked(request, None).await
    }

    /// Read-only preview: a cutoff exists only if explicit squash would rewind.
    pub async fn compact_rewind_cutoff(&self, request: ActorCompactRequest, expected_seq: u64) -> Result<Option<u64>, RuntimeError> {
        let (reply, response) = oneshot::channel();
        self.tx.send(ActorCommand::CompactRewindCutoff { request, expected_seq, reply })
            .await.map_err(|_| RuntimeError::ActorClosed)?;
        response.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Actor 串行门内检查版本 / Check the revision inside the actor serialization boundary.
    pub async fn compact_checked(&self, request: ActorCompactRequest, expected_seq: Option<u64>) -> Result<CompactOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Compact {
                request,
                expected_seq,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 切换消息 / 文件切片 / 账本记录的永久 Pin 状态（对应 pin.toggle）/ Toggle permanent Pin state.
    pub async fn toggle_pin(
        &self,
        target_kind: PinTargetKind,
        target_id: impl Into<String>,
        pinned: bool,
    ) -> Result<PinToggleOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::TogglePin {
                target_kind,
                target_id: target_id.into(),
                pinned,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 写入或更新工作记忆账本笔记 / Upsert a ledger note entry into the skeletal tower.
    pub async fn bridge_handoff(&self, run_id: String, preview_epoch: Option<String>, migration: Option<crate::rewind::NativeHandoffCommit>) -> Result<Value, RuntimeError> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply }).await.map_err(|_| RuntimeError::ActorClosed)?;
        rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    pub async fn record_note(&self, note: LedgerNoteEntry) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RecordNote {
                note,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 登记或更新热文件工作集摘要 / Upsert a hot file workset entry into the skeletal tower.
    pub async fn upsert_hot_file(&self, file: HotFileEntry) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::UpsertHotFile {
                file,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 读取当前上下文窗口、记忆塔与检查点的只读快照 / Read point-in-time context & tower snapshot.
    pub async fn context_snapshot(&self) -> Result<ContextStateSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::ContextSnapshot { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 按当前会话窗口拼装一次 15k 四层三明治请求（便于校验前缀缓存稳定与预算）/ Assemble current 15k sandwich context.
    pub async fn assemble_current_context(
        &self,
        prefetched_slices: Vec<PrefetchedSlice>,
        user_steer_notes: Vec<String>,
    ) -> Result<AssembledContext, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::AssembleCurrentContext {
                prefetched_slices,
                user_steer_notes,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 从 Store 事件流重建并覆盖会话内存上下文与记忆塔状态 / Reconstruct live context state from Store events.
    pub async fn restore_from_store_events(&self) -> Result<ContextStateSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::RestoreFromStoreEvents { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Close admission, cancel the turn, abort step/tool tasks and wait up to the
    /// deadline. Timeout only logs a warning; tools own process-tree termination
    /// via the cancellation token. Persistence is always synchronous.
    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        let (reply, _ignored) = oneshot::channel();
        let mut status = self.shutdown_status.clone();
        let _ = self.tx.send(ActorCommand::Shutdown { reply }).await;
        loop {
            if let Some(result) = status.borrow().clone() {
                return result;
            }
            status
                .changed()
                .await
                .map_err(|_| RuntimeError::ActorClosed)?;
        }
    }
}

struct QueuedTurn {
    input_id: InputId,
    device_id: DeviceId,
    request: TurnRequest,
    deferred: Option<DeferredInput>,
    reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
}

impl QueuedTurn {
    fn steers(&self) -> bool { self.deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Steer) }
}

struct StepFailure {
    error: ProviderError,
    text: String,
    reasoning_text: String,
    had_calls: bool,
}

impl From<ProviderError> for StepFailure {
    fn from(error: ProviderError) -> Self {
        Self { error, text: String::new(), reasoning_text: String::new(), had_calls: false }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StepModelOutput {
    native_items: Vec<harness_types::NativeItem>,
    text: String,
    final_window_text_start: usize,
    reasoning_text: String,
    tool_calls: Vec<CollectedToolCall>,
    last_usage: Option<TokenUsage>,
    observed_request_usage: bool,
    finished_normally: bool,
    batch_boundary_end: bool,
    /// Set when the provider stopped because it hit an output limit (max_tokens / length).
    #[serde(default)]
    truncated: Option<String>,
    /// Set when the provider's safety classifier stopped the reply (refusal / content_filter).
    #[serde(default)]
    safety_blocked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CollectedToolCall {
    call_id: CallId,
    name: String,
    input: Value,
}

const TOOL_LOOP_FAILURE_LIMIT: usize = 8;
const TOOL_LOOP_NUDGE_AT: usize = 3;
const TOOL_LOOP_MAX_DIAGNOSES: usize = 3;
const TOOL_LOOP_RECENT_FAILURES: usize = 5;
const TOOL_LOOP_NUDGE: &str = "This tool call keeps failing with the same result. Do not retry it unchanged: change the arguments or switch to a different approach.";
const TOOL_LOOP_DEFAULT_HINT: &str = "Repeated tool failures: read the error text carefully and change the arguments or approach instead of retrying unchanged.";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FailedCallRecord {
    name: String,
    input: Value,
    error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ToolFailureStreak {
    name: String,
    input: Value,
    output: String,
    same_call: usize,
    same_error: usize,
    /// Diagnoses already spent on this streak.
    #[serde(default)]
    diagnoses: usize,
    #[serde(default)]
    recent: Vec<FailedCallRecord>,
}

enum StreakAction {
    Continue,
    Nudge,
    Diagnose,
    Stop(String),
}

impl ToolFailureStreak {
    fn observe(streak: &mut Option<Self>, call: &CollectedToolCall, result: &ToolExecResult) -> StreakAction {
        if !result.is_error {
            *streak = None;
            return StreakAction::Continue;
        }
        let mut same_call = 1;
        let mut same_error = 1;
        let (mut diagnoses, mut recent) = (0, Vec::new());
        if let Some(previous) = streak.take() {
            if previous.name == call.name && previous.input == call.input {
                same_call += previous.same_call;
            }
            if previous.output == result.output && !result.output.trim().is_empty() {
                same_error += previous.same_error;
            }
            diagnoses = previous.diagnoses;
            recent = previous.recent;
        }
        recent.push(FailedCallRecord { name: call.name.clone(), input: call.input.clone(), error: result.output.chars().take(600).collect() });
        if recent.len() > TOOL_LOOP_RECENT_FAILURES {
            recent.remove(0);
        }
        let summary: String = result.output.lines().map(str::trim)
            .find(|line| !line.is_empty()).unwrap_or("(empty tool error)")
            .chars().take(200).collect();
        let at_limit = same_call >= TOOL_LOOP_FAILURE_LIMIT || same_error >= TOOL_LOOP_FAILURE_LIMIT;
        let mut action = StreakAction::Continue;
        if at_limit {
            if diagnoses >= TOOL_LOOP_MAX_DIAGNOSES {
                let cause = if same_call >= TOOL_LOOP_FAILURE_LIMIT { "same call failed" } else { "same error repeated" };
                return StreakAction::Stop(format!("tool loop: {cause} {TOOL_LOOP_FAILURE_LIMIT} times after {diagnoses} diagnoses: {summary}"));
            }
            diagnoses += 1;
            action = StreakAction::Diagnose;
        } else if same_call == TOOL_LOOP_NUDGE_AT || same_error == TOOL_LOOP_NUDGE_AT {
            action = StreakAction::Nudge;
        }
        *streak = Some(Self { name: call.name.clone(), input: call.input.clone(), output: result.output.clone(), same_call, same_error, diagnoses, recent });
        action
    }

    /// After a "progressing" verdict: restart the repeat counters, keep the ceiling counters.
    fn reset_after_diagnosis(&mut self) {
        self.same_call = 0;
        self.same_error = 0;
        self.output.clear();
    }

    fn diagnosis_prompt(&self) -> String {
        let mut prompt = String::from("The same tool call or error keeps repeating. Failed calls, oldest first:\n");
        for (index, failure) in self.recent.iter().enumerate() {
            prompt.push_str(&format!("\n#{} tool={} input={}\nerror: {}\n", index + 1, failure.name, failure.input, failure.error));
        }
        prompt
    }
}

/// (is_loop, one-sentence hint/reason). Unparseable text counts as "progressing".
fn parse_tool_loop_diagnosis(text: &str) -> (bool, String) {
    let mut is_loop = false;
    let mut hint = String::new();
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("verdict:") {
            is_loop = rest.trim().starts_with("loop");
        } else if lower.starts_with("hint:") {
            hint = line["hint:".len()..].trim().to_owned();
        }
    }
    if hint.is_empty() {
        hint = TOOL_LOOP_DEFAULT_HINT.to_owned();
    }
    (is_loop, hint.chars().take(500).collect())
}

struct ToolBatch {
    executed: Vec<(CollectedToolCall, ToolExecResult)>,
    skipped: Vec<CallId>,
    streak: Option<ToolFailureStreak>,
    stop_reason: Option<String>,
    diagnose: bool,
}

struct CacheRequestObservation {
    at: tokio::time::Instant,
    read: u64,
    write: u64,
    identity: Option<harness_types::NativeItem>,
}

enum InFlightPhase {
    BeforeNextStep(CancellationToken),
    ShadowConsult(ResolvedModelTarget, JoinHandle<Result<String, ProviderError>>),
    DecidingEarlyStop(JoinHandle<(EarlyStopContext, EarlyStopDecision)>),
    DiagnosingToolLoop(JoinHandle<Result<String, ProviderError>>),
    RunningStep(JoinHandle<Result<StepModelOutput, StepFailure>>),
    RunningTools(JoinHandle<ToolBatch>),
}

const DEFERRED_JOB_BATCH_BYTES: usize = 8 * 1024;
const DEFERRED_JOB_NOTE_BYTES: usize = DEFERRED_JOB_BATCH_BYTES / 2;
const DEFERRED_JOB_BATCH_ROWS: u32 = 32;
const DEFERRED_JOB_NOTE_OVERHEAD: usize = 64;

fn render_deferred_job(kind: &str, receipt: &str, payload: &Value) -> String {
    let id = payload["job_id"].as_str().unwrap_or(receipt);
    let status = payload["status"].as_str().unwrap_or("unknown");
    let mut text = format!("后台作业 {id} ({kind}) · {status}");
    for key in ["command", "summary", "error", "output"] {
        if let Some(value) = payload[key].as_str() { text.push_str(&format!("\n{key}: {value}")); }
    }
    for key in ["exit_code", "port"] {
        if let Some(value) = payload[key].as_i64() { text.push_str(&format!("\n{key}: {value}")); }
    }
    let output_access = (kind == "job.bridge" && payload["output_refs"].as_array().is_some_and(|refs| !refs.is_empty()))
        .then(|| format!("\njob(action: wait, job_id: {id}) returns full output"));
    if text.len() + DEFERRED_JOB_NOTE_OVERHEAD + output_access.as_ref().map_or(0, String::len) > DEFERRED_JOB_NOTE_BYTES {
        let original = match (kind, output_access) {
            (_, Some(access)) => access,
            ("job.subagent", None) => format!("可在子代理 {id} 的会话记录中查看原结果"),
            _ => format!("可查作业 {id} 的原始通知记录（回执 {receipt}）"),
        };
        let truncated = format!("\n[结果已截断；{}]", original.trim());
        let mut end = DEFERRED_JOB_NOTE_BYTES.saturating_sub(DEFERRED_JOB_NOTE_OVERHEAD + truncated.len()).min(text.len());
        while !text.is_char_boundary(end) { end -= 1; }
        text.truncate(end);
        text.push_str(&truncated);
    } else if let Some(access) = output_access {
        text.push_str(&access);
    }
    text
}

// The two structs deliberately share a field list: adding live progress to ActiveTurn
// must not silently omit it from a same-step handoff. Channels/handles stay process local.
macro_rules! active_turn {
    ($($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)?) => {
        #[derive(Clone, Debug, Serialize, Deserialize)]
        struct ActiveProgress { $( $(#[$attr])* $field: $ty, )* }

        struct ActiveTurn {
            $( $field: $ty, )*
            fence: FenceSlot,
            native_arm: Option<u64>,
            pending_verdict: Option<String>,
            input_control: Arc<crate::TurnInputControl>,
            end_reason: Option<&'static str>,
            truncation: Option<String>,
            auto_continues: u32,
            safety_retries: u32,
            cancel_deadline: Option<tokio::time::Instant>,
    interrupted_text: String,
            dispatching: Option<(Arc<crate::StepDispatch>, Vec<QueuedTurn>)>,
            reply: Option<oneshot::Sender<Result<TurnOutcome, RuntimeError>>>,
            cancel: CancellationToken,
            phase: InFlightPhase,
            cache_observations: Option<mpsc::Receiver<CacheRequestObservation>>,
            context_sample: Arc<std::sync::atomic::AtomicU64>,
        }
        impl ActiveTurn {
            fn progress(&self) -> ActiveProgress {
                ActiveProgress { $( $field: self.$field.clone(), )* }
            }

            fn estimated_prepared_input_tokens(&self) -> Option<u64> {
                self.prepared_input_estimate.or_else(|| {
                    self.last_assembled.as_ref().map(|ctx| ctx.budget.total_tokens)
                })
            }
        }
        impl ActiveProgress {
            fn attach(self, phase: InFlightPhase, fence: FenceSlot, input_control: Arc<crate::TurnInputControl>,
                cancel: CancellationToken, context_sample: Arc<std::sync::atomic::AtomicU64>,
                observations: mpsc::Receiver<CacheRequestObservation>,
                reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>) -> ActiveTurn {
                ActiveTurn { $( $field: self.$field, )* phase, fence, native_arm: None, pending_verdict: None, input_control, cancel, context_sample,
                    cache_observations: Some(observations), reply: Some(reply), dispatching: None, end_reason: None, truncation: None, auto_continues: 0, safety_retries: 0, cancel_deadline: None, interrupted_text: String::new() }
            }
        }
    }
}
active_turn! {
    run_id: RunId,
    request: TurnRequest,
    deferred_job_receipts: Option<(MessageId, Vec<String>)>,
    tool_boundary: bool,
    closed_for_steer: bool,
    provider_failed: bool,
    quota_recovery_scheduled: bool,
    messages: Vec<Message>,
    assistant_text: String,
    final_assistant_text: String,
    reasoning_text: String,
    last_usage: Option<TokenUsage>,
    rollovers: u64,
    stalled_windows: u64,
    window_start_changes: usize,
    window_start_notes: u64,
    note_only_without_rollover: bool,
    last_assembled: Option<AssembledContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared_input_estimate: Option<u64>,
    pre_request_handoff_decision: Option<HandoffDecision>,
    steps_executed: usize,
    applied_file_changes: usize,
    explicit_squash_requested: bool,
    preflight_status: Option<PreflightCompileStatus>,
    step_provider_id: ProviderId,
    step_model_id: String,
    step_ran_with_once: bool,
    step_routing_mode: RoutingMode,
    reverted_in_turn: bool,
    reverted_tier_name: Option<String>,
    #[serde(default)]
    shadowed_target: Option<ResolvedModelTarget>,
    last_executed_target: Option<ResolvedModelTarget>,
    override_outcomes: Vec<OverrideOutcome>,
    slump_escalations: Vec<SlumpEscalation>,
    cache_downgrades: Vec<CacheDowngradeEvent>,
    warnings: Vec<EphemeralNotification>,
    rejections: Vec<RejectionError>,
    tool_outputs: Vec<ToolOutputRecord>,
    tool_failure_streak: Option<ToolFailureStreak>,
    events: Vec<PersistentEvent>,
    slump_borrowed: bool,
    slump_fallback_used: bool,
    early_stop_resumed: bool,
}

struct CacheProbe {
    started: tokio::time::Instant,
    claude: bool,
    invalidated: bool,
    cancel: CancellationToken,
    result: BoxFuture<Result<crate::cache_keepalive::Probe, ProviderError>>,
}

struct SessionActor<B, T> {
    session_id: SessionId,
    state: SessionActorState,
    features: HarnessFeatures,
    behavior_gate: Option<Arc<std::sync::Mutex<crate::behavior_gate::BehaviorGate>>>,
    tier_router: TierRouter,
    slump_guard: SlumpGuard,
    estimated_window_tokens: u64,
    last_canonical_input_usage: Option<HandoffInputUsage>,
    window_usage_source: WindowUsageSource,
    max_steps_per_turn: usize,
    auto_continue_on_truncation: bool,
    auto_retry_safety_block: bool,
    in_turn_rollover_limit: Option<u64>,
    max_pending_turns: usize,
    backend: Arc<B>,
    tools: Arc<T>,
    store: Option<Arc<Store>>,
    workspace_id: Option<WorkspaceId>,
    workspace_root: Option<PathBuf>,
    tower_engine: Option<TowerEngine>,
    window_messages: Vec<Message>,
    checkpoints: Vec<CheckpointEntry>,
    active_checkpoint: Option<CheckpointEntry>,
    tx_start_checkpoint: Option<CheckpointEntry>,
    exploration_basis_checkpoint: Option<CheckpointEntry>,
    cumulative_tx_exploration_tokens: u64,
    cumulative_tx_thinking_tokens: u64,
    last_assembled: Option<AssembledContext>,
    last_file_change_cut: u64,
    last_cache_activity_ms: Option<i64>,
    clock: Arc<dyn Clock>,
    shutdown_status: watch::Sender<Option<Result<(), RuntimeError>>>,
    pending_turns: VecDeque<QueuedTurn>,
    /// Session-level count of consecutive safety-block retries; reset by each user (non-notification) turn.
    safety_retry_count: u32,
    /// A window switch was armed after a bridge safety block and has not committed yet.
    safety_switch_pending: bool,
    /// This user message already moved to a new native window once because of a safety block.
    safety_window_switched: bool,
    preparing: Option<(QueuedTurn, oneshot::Receiver<TurnRequest>)>,
    active_turn: Option<ActiveTurn>,
    hot_cache_preserved: bool,
    completed_turns: u64,
    next_run_seq: u64,
    next_input_seq: u64,
    next_msg_seq: u64,
    startup_warnings_emitted: bool,
    next_step_routing_mode: RoutingMode,
    pending_once_override: Option<ModelSelector>,
    tier_history: harness_types::auto_tier::TierHistory,
    auto_slump_protection:u8,
    pending_slump: bool,
    cache_keeper:crate::cache_keepalive::Keeper,
    cache_request:Option<(PreparedRequest,tokio::time::Instant)>,
    cache_policy:Option<crate::cache_keepalive::Policy>,
    cache_probe: Option<CacheProbe>,
    job_wake: Arc<Notify>,
    idle_wake_tx: Option<mpsc::Sender<()>>,
    busy_wake_tx: Option<mpsc::Sender<()>>,
    /// A wake was consumed while a turn ran; repeat it once the turn ends.
    job_wake_deferred: bool,
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    async fn run_loop(mut self, mut rx: mpsc::Receiver<ActorCommand>) {
        let mut shutdown_reply: Option<oneshot::Sender<()>> = None;
        let mut last_cache_tick = crate::clock_util::now(self.clock.as_ref());

        loop {
            // A snapshot or other control message must not postpone the next
            // probe by restarting a relative sleep from scratch.
            let cache_deadline = if self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none() {
                self.idle_cache_deadline(last_cache_tick)
            } else { None };
            match self.active_turn.take() {
                None => match tokio::select! {
                    biased;
                    result = async { (&mut self.cache_probe.as_mut().expect("in-flight cache probe").result).await }, if self.cache_probe.is_some() => {
                        self.complete_cache_probe(result);
                        self.start_next_queued_turn();
                        continue;
                    }
                    cmd = rx.recv() => cmd,
                    result = async { (&mut self.preparing.as_mut().expect("polled only while preparing").1).await }, if self.preparing.is_some() => {
                        let (mut queued, _) = self.preparing.take().expect("prepared input");
                        let started = match result {
                            Ok(mut request) => {
                                request.input_id = queued.request.input_id.take();
                                request.accepted_message_id = queued.request.accepted_message_id.take();
                                request.override_selector = queued.request.override_selector.take();
                                queued.request = request;
                                self.try_start_turn(queued)
                            }
                            Err(_) => { let _ = queued.reply.send(Err(RuntimeError::ActorClosed)); false }
                        };
                        if !started { self.start_next_queued_turn(); }
                        continue;
                    }
                    // Notify retains one permit while busy. The worker drains the durable queue.
                    _ = self.job_wake.notified(), if self.idle_wake_tx.is_some() && self.preparing.is_none() && self.cache_probe.is_none() => {
                        if let Some(tx) = &self.idle_wake_tx {
                            let _ = tx.try_send(());
                        }
                        continue;
                    }
                    _ = crate::clock_util::sleep_until(self.clock.as_ref(), cache_deadline.unwrap_or(last_cache_tick)), if cache_deadline.is_some() => {
                        last_cache_tick = crate::clock_util::now(self.clock.as_ref());
                        self.tick_cache_keepalive();
                        continue;
                    }
                } {
                    Some(cmd) => {
                        if let Some(reply) = self.handle_command(cmd).await {
                            shutdown_reply = reply;
                            break;
                        }
                    }
                    None => break,
                },
                Some(mut turn) => {
                    // A cancelled turn that has not wound down by the deadline is force-finished.
                    let cancel_deadline = turn.cancel.is_cancelled().then(|| {
                        *turn.cancel_deadline.get_or_insert_with(|| tokio::time::Instant::now() + CANCEL_GRACE)
                    });
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(cancel_deadline.unwrap_or_else(tokio::time::Instant::now)), if cancel_deadline.is_some() => {
                            self.force_finish_cancelled(turn);
                        }
                        maybe_cmd = rx.recv() => {
                            self.active_turn = Some(turn);
                            match maybe_cmd {
                                Some(cmd) => {
                                    if let Some(sr) = self.handle_command(cmd).await {
                                        shutdown_reply = sr;
                                        break;
                                    }
                                }
                                None => break,
                            }
                        }
                        // A job finished while this turn runs. The host queues its notice now so it
                        // is delivered at the next tool boundary; the idle wake is repeated at turn end.
                        _ = self.job_wake.notified(), if self.busy_wake_tx.is_some() => {
                            if let Some(tx) = &self.busy_wake_tx { let _ = tx.try_send(()); }
                            self.job_wake_deferred = true;
                            self.active_turn = Some(turn);
                        }
                        observation = recv_cache_observation(&mut turn.cache_observations) => {
                            if let Some(observation) = observation {
                                self.observe_cache_request(observation);
                            } else {
                                turn.cache_observations = None;
                            }
                            self.active_turn = Some(turn);
                        }
                        res = poll_inflight(&mut turn.phase) => {
                            // A terminating step may enqueue its last observation after the receive
                            // was polled. Apply it before handling the final result.
                            if let Some(mut observations) = turn.cache_observations.take() {
                                while let Ok(observation) = observations.try_recv() {
                                    self.observe_cache_request(observation);
                                }
                            }
                            self.on_inflight_completed(turn, res).await;
                        }
                    }
                }
            }
            if self.state == SessionActorState::Closed {
                break;
            }
        }

        self.shutdown_and_drain(&mut rx).await;
        // Release the store, backend, and tool runner before waking shutdown callers.
        let status = self.shutdown_status.clone();
        drop(self);
        status.send_replace(Some(Ok(())));
        if let Some(tx) = shutdown_reply {
            let _ = tx.send(());
        }
    }

    fn force_finish_cancelled(&mut self, mut turn: ActiveTurn) {
        match &turn.phase {
            InFlightPhase::RunningStep(h) => h.abort(),
            InFlightPhase::RunningTools(h) => h.abort(),
            InFlightPhase::ShadowConsult(_, h) => h.abort(),
            InFlightPhase::DecidingEarlyStop(h) => h.abort(),
            InFlightPhase::DiagnosingToolLoop(h) => h.abort(),
            InFlightPhase::BeforeNextStep(_) => {}
        }
        eprintln!("session {} run {}: cancelled turn did not stop within {:?}; forcing it to finish", self.session_id, turn.run_id, CANCEL_GRACE);
        turn.warnings.push(EphemeralNotification::ServerWarning {
            code: "CANCEL_FORCED".into(),
            message: "cancelled turn did not stop in time and was force-finished".into(),
        });
        self.close_open_tool_calls(&mut turn, Vec::new(), "cancelled: the turn was force-finished after the stop grace period");
        self.finish_turn(turn, RunStatus::Cancelled, None);
    }

    fn invalidate_cache(&mut self, reason: &str) {
        // A control command may invalidate the baseline while a probe is in flight.
        // Drain that probe before starting a turn, but never persist its result.
        if let Some(probe) = &mut self.cache_probe { probe.invalidated = true; }
        self.backend.cache_keepalive_invalidate(&self.session_id);
        // 还没有任何真实请求时没有旧基线可作废；暂停会让首回合的冷写入也建不起基线。
        // With no request yet there is nothing stale; pausing would reject the first cold write as a baseline.
        if self.cache_request.is_some() {
            self.cache_keeper.pause(reason);
        }
    }

    fn save_cache(&self, fresh: bool) {
        if let (Some((request, _)), Some(keeper)) = (&self.cache_request, self.cache_keeper.snapshot(self.clock.as_ref())) {
            self.backend.cache_keepalive_save(request, keeper, fresh);
        }
    }

    fn update_cache_request_identity(&mut self, identity: &harness_types::NativeItem) {
        let Some((request, _)) = self.cache_request.as_mut() else { return; };
        if let Some(provider) = identity.payload["provider_id"].as_str() {
            if provider != request.provider_id.as_str() {
                self.cache_keeper.pause("backend_changed");
                request.provider_id = ProviderId::new(provider);
            }
        }
        if let Some(model) = identity.payload["model_id"].as_str() {
            request.model_id = model.into();
        }
        if let Ok(thinking) = serde_json::from_value(identity.payload["thinking"].clone()) {
            request.thinking = thinking;
        }
        self.cache_policy = self.backend.cache_keepalive_policy(request);
    }

    fn observe_cache_request(&mut self, observation: CacheRequestObservation) {
        if self.cache_request.is_none() { return; }
        if let Some(identity) = observation.identity.as_ref() {
            self.update_cache_request_identity(identity);
        }
        self.cache_keeper.baseline(observation.at, observation.read, observation.write);
        self.publish_cache_status(true);
    }

    fn publish_cache_status(&self,running:bool) {
        let Some((req,_))=&self.cache_request else{return;};
        let Some(p)=self.backend.cache_keepalive_policy(req) else{return;};
        let reason=self.cache_keeper.reason_with(&p,running,self.backend.cache_keepalive_quota(req),|t| crate::clock_util::elapsed(self.clock.as_ref(), t));
        let elapsed = |t| crate::clock_util::elapsed(self.clock.as_ref(), t).as_millis() as i64;
        let interval=p.effective_interval_secs();
        let next = self.cache_keeper.next_probe_in_ms(&p, |t| crate::clock_util::elapsed(self.clock.as_ref(), t))
            .map(|ms| self.clock.now_ms().saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)));
        self.backend.cache_keepalive_status(&self.session_id,serde_json::json!({"expires_at_ms":self.cache_keeper.started.map(|t|self.clock.now_ms()+(p.ttl_secs as i64*1000)-elapsed(t)),"ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"interval_secs":interval,"interval_source":p.interval_source,"cache_metrics_note":p.cache_metrics_note,"count":self.cache_keeper.count,"failures":self.cache_keeper.failures,"max_idle_keepalives":p.max_idle,"max_idle_source":p.max_idle_source,"background_active":self.cache_keeper.background_active,"reason":reason,"quota_wake_in_secs":self.cache_keeper.quota_wake_in_secs,"next_at_ms":if reason.is_none(){next}else{None},"state":if reason.is_none(){"keeping_alive"}else{"stopped"}}));
    }
    /// The actor still receives user input, job notifications, control commands and
    /// in-flight probe completions directly. Only the idle keeper timer is coalesced.
    fn idle_cache_deadline(&self, last_tick: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.cache_request.as_ref()?;
        let keeper = &self.cache_keeper;
        let start = keeper.started?;
        if keeper.paused.is_some() { return None; }
        let checked = last_tick.max(start);
        // No current policy can also mean a transient hot-deploy fence.
        let Some(p) = &self.cache_policy else { return Some(checked + Duration::from_secs(5)); };
        let elapsed = |at| checked.saturating_duration_since(at);
        let ttl = Duration::from_secs(p.ttl_secs).saturating_sub(elapsed(start));
        // Expiry was already observed; only fresh user/model work can establish
        // another baseline. Do not burn a database read per idle session/sec.
        if ttl.is_zero() { return None; }
        // Refresh dynamic quota/idle counters promptly while waiting or running a
        // background job, and at the existing 1s cadence once a probe is due.
        let cap = if keeper.background_active || keeper.quota_wake_in_secs.is_some() { 5_000 } else { 15_000 };
        let delay = keeper.next_probe_in_ms(p, elapsed).unwrap_or(cap).clamp(1_000, cap);
        // An idle session with nothing pending sleeps at the long cadence; only imminent work shortens it.
        Some(checked + ttl.min(Duration::from_millis(delay)))
    }

    fn tick_cache_keepalive(&mut self) {
        self.cache_keeper.background(self.tools.has_background_work());
        let Some((req,_))=&self.cache_request else{return;};
        let Some(p)=self.backend.cache_keepalive_policy(req) else{return;};
        if self.cache_policy.as_ref().is_some_and(|old|old.ttl_secs!=p.ttl_secs || old.enabled!=p.enabled) {self.invalidate_cache("ttl_configuration_changed");}
        self.cache_policy=Some(p.clone());
        let Some((req,_))=&self.cache_request else{return;};
        self.cache_keeper.set_quota_wake(self.backend.cache_keepalive_quota_wake(req));
        if self.cache_keeper.due_with(&p,false,self.backend.cache_keepalive_quota(req),|t| crate::clock_util::elapsed(self.clock.as_ref(), t)) {
            let cancel = CancellationToken::new();
            self.cache_probe = Some(CacheProbe {
                started: crate::clock_util::now(self.clock.as_ref()),
                claude: self.backend.tier_cache_provider_kind(&req.provider_id).starts_with("claude"),
                invalidated: false,
                result: self.backend.cache_keepalive(req.clone(), cancel.clone()),
                cancel,
            });
        } else {
            self.publish_cache_status(false);
        }
    }

    fn complete_cache_probe(&mut self, result: Result<crate::cache_keepalive::Probe, ProviderError>) {
        let probe = self.cache_probe.take().expect("completed cache probe");
        if !probe.invalidated {
            let finished = crate::clock_util::now(self.clock.as_ref());
            let hit = self.cache_keeper.apply_probe(probe.started, finished, &result, probe.claude);
            self.save_cache(false);
            if hit {
                self.last_cache_activity_ms = Some(self.clock.now_ms() - crate::clock_util::elapsed(self.clock.as_ref(), probe.started).as_millis() as i64);
            }
        }
        self.publish_cache_status(false);
    }

    async fn shutdown_and_drain(&mut self, rx: &mut mpsc::Receiver<ActorCommand>) {
        rx.close();
        // All persistence calls have already returned. Only Actor tasks need supervision.
        let mut phase = self.active_turn.take().map(|mut turn| {
            turn.cancel.cancel();
            let _ = self.tier_router.on_turn_finished();
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::ActorClosed));
            }
            turn.phase
        });
        self.pending_once_override = None;
        if let Some((queued, _)) = self.preparing.take() { let _ = queued.reply.send(Err(RuntimeError::ActorClosed)); }
        while let Some(queued) = self.pending_turns.pop_front() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(rem) = rx.recv().await {
            reply_closed_to_command(rem);
        }
        self.state = SessionActorState::Closed;
        if let Some(probe) = self.cache_probe.take() {
            probe.cancel.cancel();
            // Keep the prior shutdown guarantee that a live provider finishes its
            // probe before the actor releases the backend (some RPCs only time out).
            let _ = probe.result.await;
        }
        let converge = async {
            if let Some(phase) = phase.as_mut() {
                match phase {
                    InFlightPhase::BeforeNextStep(_) => {},
                    InFlightPhase::ShadowConsult(_, h) => { h.abort(); let _ = h.await; }
                    InFlightPhase::DiagnosingToolLoop(h) => { h.abort(); let _ = h.await; }
                    InFlightPhase::DecidingEarlyStop(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningStep(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningTools(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                }
            }
        };
        tokio::pin!(converge);
        if tokio::time::timeout(SHUTDOWN_ABORT_TIMEOUT, &mut converge)
            .await
            .is_err()
        {
            tracing::warn!(session_id = %self.session_id.0, "timed out waiting for aborted session step/tool tasks; cancellation remains signalled");
        }
    }

    fn is_claude_window(&self, provider: &ProviderId) -> bool {
        matches!(self.backend.tier_cache_provider_kind(provider).as_str(), "claude" | "claude-bridge")
    }

    fn handoff_blocked_by_background(&self, provider: &ProviderId) -> bool {
        self.is_claude_window(provider) && self.tools.blocks_window_handoff()
    }

    /// 最近一次 Claude 回合是否启用了回合内换窗 / Whether the latest Claude run had in-turn handoff.
    fn model_managed_window(&self, provider: &ProviderId) -> bool {
        self.is_claude_window(provider) && self.features.enable_claude_in_turn_handoff && self.store.as_ref().is_some_and(|store| {
            store.read_with(|c| Ok(c.query_row(
                "SELECT COALESCE((SELECT json_extract(payload_json,'$.enabled')=1 FROM event WHERE stream_id=?1 AND type='context.bridge_handoff_mode' ORDER BY seq DESC LIMIT 1),0)",
                [self.session_id.as_str()], |r| r.get::<_,bool>(0))?)).unwrap_or(false)
        })
    }

    fn bridge_handoff(&mut self, run_id: &str, preview_epoch: Option<&str>, migration: Option<crate::rewind::NativeHandoffCommit>) -> Result<Value, RuntimeError> {
        let unavailable = |s: &str| RuntimeError::InvalidArgument(s.into());
        let turn = self.active_turn.as_mut().filter(|t| t.run_id.as_str() == run_id && !t.cancel.is_cancelled())
            .ok_or_else(|| unavailable("The run is not active"))?;
        if !self.features.enable_claude_in_turn_handoff || !self.features.enable_skeletal_handoff {
            return Err(unavailable("Claude in-turn handoff is disabled"));
        }
        let engine = self.tower_engine.as_mut().ok_or_else(|| unavailable("Context tower is unavailable"))?;
        if let Some(migration) = migration {
            if preview_epoch != Some(engine.state().epoch_id.as_str()) {
                return Err(unavailable("Context changed while opening the candidate window"));
            }
            let store = self.store.as_ref().ok_or_else(|| unavailable("Context store is unavailable"))?;
            // The host may have applied writes during this still-active run. Its handoff
            // checkpoint must include those writes, not use the previous run's file cut.
            let file_change_cut = store.read_with(|c| Ok(c.query_row(
                "SELECT MAX(?2, COALESCE(MAX(COALESCE(fc.completed_gseq,fc.prepared_gseq)),0))
                 FROM file_change fc JOIN event e ON e.gseq=fc.prepared_gseq
                 WHERE e.stream_id=?1 AND fc.phase='applied'",
                (self.session_id.as_str(), self.last_file_change_cut), |row| row.get(0))?))?;
            let out = crate::rewind::execute_store_bridge_handoff(store, &self.session_id, engine,
                &self.features, &self.window_messages, file_change_cut, migration)?;
            turn.events.extend(out.persisted_events.into_iter().map(|(_, ev)| ev));
            self.last_file_change_cut = out.sealed_checkpoint.file_change_cut;
            apply_checkpoint_sealed(&mut self.checkpoints, &mut self.active_checkpoint, &mut self.tx_start_checkpoint, out.sealed_checkpoint);
            if std::mem::take(&mut self.safety_switch_pending) { self.safety_window_switched = true; }
            self.window_messages = out.handoff.retained_messages;
            self.tx_start_checkpoint = None;
            self.exploration_basis_checkpoint = None;
            self.cumulative_tx_exploration_tokens = 0;
            self.cumulative_tx_thinking_tokens = 0;
            self.last_cache_activity_ms = None;
            self.last_canonical_input_usage = None;
            self.estimated_window_tokens = 0;
            self.window_usage_source = WindowUsageSource::LocalEstimated;
            self.hot_cache_preserved = false;
            self.backend.cache_keepalive_invalidate(&self.session_id);
            self.cache_keeper.pause("context_changed");
            self.tier_router.notify_all_context_compacted();
            turn.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
            turn.last_assembled = None;
            turn.prepared_input_estimate = None;
            self.last_assembled = None;
            return Ok(serde_json::json!({"epoch_id": out.handoff.new_epoch_id}));
        }
        let mut preview = engine.clone();
        let handoff = preview.execute_handoff(&self.features, &self.window_messages, HandoffReason::UrgeThreshold);
        Ok(serde_json::json!({"epoch_id": engine.state().epoch_id, "tower": handoff.tower.rendered_text,
            "user_request": turn.request.user_input, "has_steer": !turn.request.user_steer_notes.is_empty()}))
    }

    async fn handle_command(&mut self, cmd: ActorCommand) -> Option<Option<oneshot::Sender<()>>> {
        match cmd {
            ActorCommand::SubmitTurn { request, mut deferred, reply } => {
                let input_id = InputId(request.input_id.clone().unwrap_or_else(|| format!("input-{}", self.next_input_seq)));
                self.next_input_seq += 1;
                // A cache probe is background work: a user turn cancels it instead of queueing behind it.
                if self.active_turn.is_none() && self.preparing.is_none() && request.job_notification_meta.is_none() {
                    if let Some(probe) = self.cache_probe.take() {
                        probe.cancel.cancel();
                        drop(probe);
                        self.publish_cache_status(false);
                    }
                }
                // A probe occupies the generation slot, not the command loop.
                let busy = self.active_turn.is_some() || self.preparing.is_some() || self.cache_probe.is_some();
                if busy && self.pending_turns.len() >= self.max_pending_turns && request.job_notification_meta.is_none() {
                    let _ = reply.send(Err(RuntimeError::QueueFull { capacity: self.max_pending_turns }));
                    return None;
                }
                if let Some(turn) = self.active_turn.as_mut() {
                    if let Some(input) = deferred.as_mut() {
                        input.route = turn.last_executed_target.clone();
                        input.origin_run = Some(turn.run_id.clone());
                    }
                    let steer = deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Steer);
                    let boundary = self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id);
                    // Anything queued behind this run, a job notice included, waits for its next tool boundary.
                    let open_tool_calls = if boundary != InputBoundary::NextTurn { turn.input_control.enqueue(steer) } else { 0 };
                    // A steer does not wait for the model. A native run is interrupted only while it has
                    // no tool call open: open calls are detached by the fence and its batch hook ends the run.
                    // A steer-policy notice (quota wrap-up) still waits for the native run's own boundary.
                    let interrupt = steer && !turn.cancel.is_cancelled() && match boundary {
                        InputBoundary::Api => true,
                        InputBoundary::ClaudeSdk => open_tool_calls == 0 && request.job_notification_meta.is_none(),
                        InputBoundary::NextTurn => false,
                    };
                    if interrupt {
                        turn.end_reason = Some("user_steered");
                        // In-flight tools get the fence, not the hard stop token.
                        if !matches!(turn.phase, InFlightPhase::RunningTools(_)) { turn.cancel.cancel(); }
                    }
                }
                let device_id = deferred.as_ref().map_or_else(|| DeviceId::new("local-device"), |d| d.device_id.clone());
                self.pending_turns.push_back(QueuedTurn { input_id, device_id, request, deferred, reply });
                if !busy { self.start_next_queued_turn(); }
                None
            }
            ActorCommand::WithdrawQueuedInput { input_id, commit, reply } => {
                let index = self.pending_turns.iter().position(|turn| {
                    turn.input_id == input_id
                        && turn.deferred.as_ref().is_some_and(|input| input.policy != InputPolicy::Steer)
                        && turn.request.override_selector.is_none() && turn.request.job_notification_meta.is_none()
                        && turn.request.accepted_message_id.is_some()
                });
                let result = index.map_or(Ok(false), |i| {
                    let message_id = self.pending_turns[i].request.accepted_message_id.as_ref().expect("queued user message");
                    if !commit(message_id)? { return Ok(false); }
                    // Drop the admission channels: their waiter treats this as closed
                    // and leaves the cancellation already committed by the fence alone.
                    self.pending_turns.remove(i);
                    if self.pending_turns.is_empty() {
                        if let Some(turn) = &self.active_turn {
                            if turn.dispatching.is_none() { turn.input_control.clear_queue_waiting(); }
                        }
                    }
                    Ok(true)
                });
                let _ = reply.send(result);
                None
            }
            ActorCommand::SetEffort { selector, reply } => {
                self.include_discovered_model(&selector);
                self.invalidate_cache("configuration_changed");
                self.publish_cache_status(self.active_turn.is_some());
                let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
                if self.active_turn.is_some() {
                    match selector.duration {
                        // 排队中有待执行回合时，Turn 绑定到下一回合（队首）而非队尾，已有请求级越级则显式报冲突。
                        OverrideDuration::Turn if !self.pending_turns.is_empty() => {
                            if let Some(next_turn) = self.pending_turns.front_mut() {
                                if next_turn.request.override_selector.is_some() {
                                    let _ = reply.send(Err(RuntimeError::EffortOverrideConflict {
                                        input_id: next_turn.input_id.0.clone(),
                                    }));
                                    return None;
                                }
                                let res = self
                                    .tier_router
                                    .preview_override(
                                        &selector,
                                        &caps,
                                        self.estimated_window_tokens,
                                    )
                                    .map_err(RuntimeError::Rejected);
                                if res.is_ok() {
                                    next_turn.request.override_selector = Some(selector);
                                }
                                let _ = reply.send(res);
                            }
                            return None;
                        }
                        // Once 在活跃回合中只暂存至下一次实际发出的模型请求再消费，避免当前步骤直接结束时被未执行即归还或污染当前回合。
                        OverrideDuration::Once => {
                            let res = self
                                .tier_router
                                .preview_override(&selector, &caps, self.estimated_window_tokens)
                                .map_err(RuntimeError::Rejected);
                            if res.is_ok() {
                                self.pending_once_override = Some(selector);
                            }
                            let _ = reply.send(res);
                            return None;
                        }
                        OverrideDuration::Turn | OverrideDuration::Pinned => {}
                    }
                }

                let res = self
                    .tier_router
                    .apply_override(selector, &caps, self.estimated_window_tokens)
                    .map_err(RuntimeError::Rejected);
                if let Ok(ref outcome) = res {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if let Some(turn) = self.active_turn.as_mut() {
                        if outcome.previous != outcome.active {
                            turn.events.push(outcome.event.clone());
                        }
                        turn.shadowed_target = None;
                        turn.override_outcomes.push(outcome.clone());
                    }
                }
                let _ = reply.send(res);
                None
            }
            ActorCommand::UpdateBaseline { selector, reply } => {
                self.include_discovered_model(&selector);
                self.invalidate_cache("configuration_changed");
                self.publish_cache_status(self.active_turn.is_some());
                let res = self
                    .tier_router
                    .update_baseline(selector)
                    .map_err(RuntimeError::Rejected);
                if let Ok(ref outcome) = res {
                    if self.tier_router.active_override_duration().is_none()
                        && outcome.previous != outcome.active
                    {
                        self.next_step_routing_mode = RoutingMode::InPlace;
                        if let Some(turn) = self.active_turn.as_mut() {
                            turn.events.push(outcome.event.clone());
                        }
                    }
                }
                let _ = reply.send(res);
                None
            }
            ActorCommand::NotifyContextCompacted { reply } => {
                self.invalidate_cache("configuration_changed");
                self.publish_cache_status(self.active_turn.is_some());
                self.tier_router.notify_all_context_compacted();
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::UpdateFeatures { features, reply } => {
                if !features.enable_anti_slump
                    || features.anti_slump_mode == harness_types::features::AntiSlumpMode::Subagent
                {
                    self.slump_guard.reset();
                    self.set_pending_slump(false);
                }
                if features.soft_gate {
                    if self.behavior_gate.is_none() {
                        let gate = Arc::new(std::sync::Mutex::new(
                            crate::behavior_gate::BehaviorGate::new(),
                        ));
                        self.tools
                            .attach_behavior_gate(Some(Arc::clone(&gate)), Some(Arc::clone(&self.clock)));
                        self.behavior_gate = Some(gate);
                    }
                } else if self.behavior_gate.is_some() {
                    self.behavior_gate = None;
                    self.tools.attach_behavior_gate(None, None);
                }
                self.features = features;
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::CancelActiveTurn { reply } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    self.state = SessionActorState::Cancelling;
                    turn.input_control.hard_stop();
                    turn.end_reason = None;
                    turn.cancel.cancel();
                    let _ = reply.send(Ok(true));
                } else {
                    let _ = reply.send(Ok(false));
                }
                None
            }
            ActorCommand::CancelRun {
                expected_run_id,
                reply,
            } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    if turn.run_id == expected_run_id {
                        // Write the fence before releasing the stopped run or admitting queued work.
                        if self.in_turn_rollover_limit.is_none() {
                            if let Some(store) = &self.store {
                                let (sid, run_id, now) = (self.session_id.clone(), turn.run_id.clone(), now_unix_ms_actor());
                                if let Err(error) = store.write_with(move |tx, _| {
                                    harness_store::job_notifications::fence_stopped_job_wakes_in_tx(tx, sid.as_str(), run_id.as_str(), now)
                                }) {
                                    // Stopping the running work still takes priority over an inbox write failure.
                                    eprintln!("could not fence receipts for stopped session {}: {error}", self.session_id);
                                }
                            }
                        }
                        self.state = SessionActorState::Cancelling;
                        turn.input_control.hard_stop();
                        turn.end_reason = None;
                        turn.cancel.cancel();
                        let _ = reply.send(Ok(true));
                    } else {
                        let _ = reply.send(Ok(false));
                    }
                } else {
                    let _ = reply.send(Ok(false));
                }
                None
            }
            ActorCommand::RefreshTierBindings {
                tier_bindings,
                enabled_pool,
                reply,
            } => {
                self.invalidate_cache("configuration_changed");
                self.publish_cache_status(self.active_turn.is_some());
                let res = self
                    .tier_router
                    .refresh_bindings(tier_bindings, enabled_pool)
                    .map_err(RuntimeError::RouterInit);
                let _ = reply.send(res);
                None
            }
            ActorCommand::ClearCapabilityDowngrade {
                provider_id,
                model_id,
                reply,
            } => {
                let result = self
                    .tier_router
                    .clear_capability_downgrade(&provider_id, &model_id)
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(result);
                None
            }
            ActorCommand::ClearAllCapabilityDowngrades { reply } => {
                let result = self
                    .tier_router
                    .clear_all_capability_downgrades()
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(result);
                None
            }
            ActorCommand::Revert { request, reply } => {
                let res = self.handle_revert_command(request);
                let _ = reply.send(res);
                None
            }
            ActorCommand::CompactRewindCutoff { request, expected_seq, reply } => {
                let res = self.check_expected_seq(Some(expected_seq)).and_then(|()| self.compact_rewind_cutoff(&request));
                let _ = reply.send(res);
                None
            }
            ActorCommand::Compact { request, expected_seq, reply } => {
                let res = self.check_expected_seq(expected_seq).and_then(|()| self.handle_compact_command(request));
                let _ = reply.send(res);
                None
            }
            ActorCommand::TogglePin {
                target_kind,
                target_id,
                pinned,
                reply,
            } => {
                let res = self.handle_toggle_pin_command(target_kind, &target_id, pinned);
                let _ = reply.send(res);
                None
            }
            ActorCommand::BridgeHandoff { run_id, preview_epoch, migration, reply } => {
                let _ = reply.send(self.bridge_handoff(&run_id, preview_epoch.as_deref(), migration));
                None
            }
            ActorCommand::RecordNote { note, reply } => {
                let res = if let Some(engine) = self.tower_engine.as_mut() {
                    if let Some(store) = self.store.as_ref() {
                        match execute_store_record_note(store, &self.session_id, &note) {
                            Ok(_) => {
                                engine.upsert_note(note);
                                Ok(())
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        engine.upsert_note(note);
                        Ok(())
                    }
                } else {
                    Err(RuntimeError::InvalidArgument(
                        "context_config is required for record_note".to_string(),
                    ))
                };
                let _ = reply.send(res);
                None
            }
            ActorCommand::UpsertHotFile { file, reply } => {
                let res = if let Some(engine) = self.tower_engine.as_mut() {
                    // 写时复制：先在副本上按在线逻辑合并（含保留已有 Pin），持久化成功后才替换在线状态。
                    let mut working_engine = engine.clone();
                    let merged_file = TowerEngine::merge_hot_file_entry(
                        &mut working_engine.state_mut().hot_files,
                        file,
                    );
                    if let Some(store) = self.store.as_ref() {
                        match execute_store_upsert_hot_file(store, &self.session_id, &merged_file) {
                            Ok(_) => {
                                *engine = working_engine;
                                Ok(())
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        *engine = working_engine;
                        Ok(())
                    }
                } else {
                    Err(RuntimeError::InvalidArgument(
                        "context_config is required for upsert_hot_file".to_string(),
                    ))
                };
                let _ = reply.send(res);
                None
            }
            ActorCommand::ContextSnapshot { reply } => {
                let _ = reply.send(Ok(self.build_context_snapshot()));
                None
            }
            ActorCommand::AssembleCurrentContext {
                prefetched_slices,
                user_steer_notes,
                reply,
            } => {
                let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
                let is_first = self.completed_turns == 0;
                let mcp_tools = self.tools.mcp_tools_schema();
                let mcp_skills = self.tools.mcp_skills_entries();
                if let Some(engine) = self.tower_engine.as_mut() {
                    let assembled = engine.assemble_request_with_mcp(
                        &self.features,
                        &caps,
                        &self.window_messages,
                        &prefetched_slices,
                        &user_steer_notes,
                        is_first,
                        &mcp_tools,
                        &mcp_skills,
                    );
                    self.last_assembled = Some(assembled.clone());
                    let _ = reply.send(Ok(assembled));
                } else {
                    let _ = reply.send(Err(RuntimeError::InvalidArgument(
                        "context_config is required for assemble_current_context".to_string(),
                    )));
                }
                None
            }
            ActorCommand::RestoreFromStoreEvents { reply } => {
                let res = self.handle_restore_from_events_command();
                let _ = reply.send(res);
                None
            }
            ActorCommand::ReadyForJobWake { reply } => {
                let ready = self.active_turn.is_none() && self.preparing.is_none() && self.cache_probe.is_none();
                if !ready { self.job_wake.notify_one(); }
                let _ = reply.send(Ok(ready));
                None
            }
            ActorCommand::Snapshot { reply } => {
                let prefix_blake3 = self
                    .last_assembled
                    .as_ref()
                    .map(|a| a.prefix_blob.blake3.clone());
                let _ = reply.send(Ok(SessionActorSnapshot {
                    session_id: self.session_id.clone(),
                    state: self.state,
                    baseline: self.tier_router.baseline().clone(),
                    active: self.tier_router.active().clone(),
                    active_override_duration: self.tier_router.active_override_duration(),
                    features: self.features.clone(),
                    slump_consecutive_failures: self.slump_guard.consecutive_failures(),
                    pending_turns: self.pending_turns.len(),
                    hot_cache_preserved: self.hot_cache_preserved,
                    completed_turns: self.completed_turns,
                    startup_warnings: self.tier_router.cache_guard().startup_warnings().to_vec(),
                    epoch_no: self.current_epoch_no(),
                    window_message_count: self.window_messages.len(),
                    prefix_blake3,
                }));
                None
            }
            ActorCommand::Hot(command) => self.handle_hot(*command).await,
            ActorCommand::Shutdown { reply } => Some(Some(reply)),
        }
    }

    fn is_lead_member_wake(&self, request: &TurnRequest) -> bool {
        self.in_turn_rollover_limit.is_some() && !request.job_notification_ids.is_empty()
            && request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "job.subagent")
    }

    fn include_discovered_model(&mut self, selector: &ModelSelector) {
        if let Some(requested) = selector.explicit_model.as_deref() {
            let backend = &self.backend;
            self.tier_router.include_discovered_model(requested, || {
                backend.discovered_models_for_explicit_lookup()
            });
        }
    }

    fn try_start_turn(&mut self, mut queued: QueuedTurn) -> bool {
        if let Some(store) = self.store.as_ref().filter(|_| !queued.request.job_notification_ids.is_empty()) {
            let request = &mut queued.request;
            if let Err(error) = prune_read_reports(store, self.session_id.as_str(), request) {
                let _ = queued.reply.send(Err(error));
                return false;
            }
            let is_resume = request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "quota.resume");
            let eligible = store.read_with(|c| harness_store::job_notifications::job_wake_allowed(
                c, self.session_id.as_str(), &request.job_notification_ids,
                request.job_notification_route.as_ref().map(|(a, p, m)| (a.as_str(), p.as_str(), m.as_str())), is_resume, now_unix_ms_actor(),
            ));
            let rejection = match eligible {
                Ok(true) => None,
                Ok(false) => Some(RuntimeError::JobWakeDeferred),
                Err(error) => Some(error.into()),
            };
            if let Some(error) = rejection {
                let _ = queued.reply.send(Err(error));
                return false;
            }
        }
        if queued.request.user_input.trim().is_empty() && !queued.request.user_content.iter().any(|b|matches!(b,Block::Image{..})) {
            // 空输入边界拒绝，同时清理任何孤立的临时借调 / Reject empty input & clear dangling temp overrides.
            let _ = self.tier_router.on_turn_finished();
            self.next_step_routing_mode = RoutingMode::InPlace;
            self.state = SessionActorState::Idle;
            let _ = queued.reply.send(Err(RuntimeError::EmptyTurnInput));
            return false;
        }

        let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
        let mut initial_events = Vec::new();
        let mut initial_overrides = Vec::new();
        let mut effective_selector = queued.request.override_selector.clone().or_else(|| {
            if self.tier_router.active_override_duration().is_none() {
                self.pending_once_override.take()
            } else {
                None
            }
        });
        // Decide after earlier queued turns finish, never on a stale server snapshot.
        use harness_types::auto_tier::{AutoTierMode,tier_switch_breaks_cache};
        let advice=queued.request.tier_advice.clone().filter(|a|a.shadow||self.backend.auto_selection_still_enabled(&self.session_id,a.mode));
        let user_explicit=effective_selector.is_some();
        let protected=self.pending_slump||self.auto_slump_protection>0;
        self.set_auto_slump_protection(self.auto_slump_protection.saturating_sub(1));
        let mut tier_decision = advice.map(|mut advice| {
            let explicit=effective_selector.is_some();
            let previous=self.tier_router.active();
            let (up,down,_)=self.backend.auto_thresholds();
            if let Some(raw)=advice.direction.clone() {
                let direction=harness_types::auto_tier::accepted_direction(&raw,advice.confidence,up,down,protected);
                match advice.mode {
                    AutoTierMode::Tier=>advice.suggested=Some(harness_types::auto_tier::relative_tier(previous.tier,direction)),
                    AutoTierMode::Effort=>advice.suggested_effort=Some(harness_types::auto_tier::relative_effort(previous.thinking,direction)),
                }
                if raw!=direction {advice.reason=if protected&&raw=="down" {"防滑坡保护期，禁止自动下降"} else {"置信度不足，保持当前"}.into();}
            }
            if protected&&advice.direction.is_none() {
                if advice.baseline_tier<previous.tier {advice.baseline_tier=previous.tier;}
                if advice.baseline_effort<previous.thinking {advice.baseline_effort=previous.thinking;}
            }
            let mapped=advice.suggested_effort.and_then(|e|self.backend.map_auto_effort(&previous.provider_id,&previous.model_id,e));
            let selector=match advice.mode {
                AutoTierMode::Tier=>ModelSelector{tier:Some(advice.suggested.unwrap_or(advice.baseline_tier)),explicit_model:None,thinking:None,duration:OverrideDuration::Pinned},
                AutoTierMode::Effort=>ModelSelector{tier:None,explicit_model:None,thinking:Some(mapped.unwrap_or(advice.baseline_effort)),duration:OverrideDuration::Pinned},
            };
            let preview=self.tier_router.preview_override(&selector,&caps,self.estimated_window_tokens).ok();
            let cost=preview.as_ref().is_none_or(|p|self.tier_router.cache_guard().is_downgraded(&previous.provider_id,&previous.model_id)||tier_switch_breaks_cache(&self.backend.tier_cache_provider_kind(&previous.provider_id),
                &harness_types::TierBindingTarget{provider_id:previous.provider_id.clone(),model_id:previous.model_id.clone(),default_thinking:previous.thinking},
                &harness_types::TierBindingTarget{provider_id:p.active.provider_id.clone(),model_id:p.active.model_id.clone(),default_thinking:p.active.thinking}));
            let shadow=advice.shadow;
            let mut shadow_history=harness_types::auto_tier::TierHistory::default();
            let history=if shadow {&mut shadow_history} else {&mut self.tier_history};
            let mut d=match advice.mode {
                AutoTierMode::Tier=>history.decide_with_cache(previous.tier,explicit&&!shadow,advice,cost),
                AutoTierMode::Effort=>history.decide_effort(previous.tier,previous.thinking,mapped,explicit&&!shadow,advice,cost),
            };
            if shadow {d.adopted=false;d.reason="shadow_only".into();}
            d
        });
        if tier_decision.is_none() {self.tier_history.reset();}
        if let Some(d)=&mut tier_decision {
            if !d.advice.shadow&&(d.adopted||d.reason=="api_unavailable_baseline") && (d.selected!=d.previous||d.selected_effort.is_some_and(|e|e!=self.tier_router.active().thinking)) {
                let selector=match d.advice.mode {
                    AutoTierMode::Tier=>ModelSelector{tier:Some(d.selected),explicit_model:None,thinking:None,duration:OverrideDuration::Pinned},
                    AutoTierMode::Effort=>ModelSelector{tier:None,explicit_model:None,thinking:d.selected_effort,duration:OverrideDuration::Pinned},
                };
                match self.tier_router.preview_override(&selector,&caps,self.estimated_window_tokens) {
                    Ok(p) if d.switch_breaks_cache&&p.requires_skeletal_handoff=>{d.adopted=false;d.selected=d.previous;d.selected_effort=d.previous_effort;d.reason="large_cache_rebuild_requires_explicit_selection".into();self.tier_history.reset();},
                    Ok(_)=>{d.cache_rebuild=d.switch_breaks_cache;effective_selector=Some(selector);},
                    Err(_)=>{d.adopted=false;d.selected=d.previous;d.selected_effort=d.previous_effort;d.reason="unavailable_target".into();self.tier_history.reset();},
                }
            }
        }
        let mut slump_borrowed = false;
        if self.pending_slump {
            self.set_pending_slump(false);
            if !user_explicit && !self.tier_router.has_explicit_model() && self.features.enable_anti_slump && self.features.anti_slump_mode == harness_types::features::AntiSlumpMode::Borrow && self.tier_router.active_override_duration().is_none() {
                if let Some(outcome) = self.tier_router.escalate_from_slump(&caps, self.estimated_window_tokens) {
                    // Apply before RunStarted and keep one model for the complete borrowed turn.
                    self.next_step_routing_mode = RoutingMode::InPlace;
                    initial_events.push(outcome.event.clone());
                    initial_overrides.push(outcome);
                    slump_borrowed = true;
                    effective_selector=None;
                    self.set_auto_slump_protection(self.backend.auto_thresholds().2);
                    if let Some(d)=&mut tier_decision {d.adopted=false;d.cache_rebuild=false;d.reason="anti_slump_priority".into();}
                }
            }
        }
        if let Some(selector) = effective_selector {
            if user_explicit {
                self.include_discovered_model(&selector);
            }
            let result=if let Some(d)=tier_decision.as_ref().filter(|d|!d.advice.shadow&&d.reason!="explicit_selection") {
                self.tier_router.apply_auto_selection(selector,&caps,self.estimated_window_tokens,d.switch_breaks_cache)
            } else {self.tier_router.apply_override(selector,&caps,self.estimated_window_tokens)};
            match result {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if outcome.previous != outcome.active {
                        initial_events.push(outcome.event.clone());
                    }
                    initial_overrides.push(outcome);
                }
                Err(rej) => {
                    let _ = self.tier_router.on_turn_finished();
                    self.next_step_routing_mode = RoutingMode::InPlace;
                    self.state = SessionActorState::Idle;
                    let _ = queued.reply.send(Err(RuntimeError::Rejected(rej)));
                    return false;
                }
            }
        }

        let run_id = RunId(format!("{}-run-{}", self.session_id.0, self.next_run_seq));
        self.next_run_seq += 1;
        if let Some(d)=&mut tier_decision {
            d.selected=self.tier_router.active().tier;
            d.selected_effort=Some(self.tier_router.active().thinking);
            self.backend.record_tier_decision(&self.session_id,&run_id,queued.request.accepted_message_id.as_ref(),self.tier_router.active(),d);
        }
        self.tools.on_turn_start();
        self.tools.on_turn_context(queued.request.user_input.clone(), self.tier_router.active().tier);

        let active = self.tier_router.active().clone();
        initial_events.push(PersistentEvent::RunStarted {
            run_id: run_id.clone(),
            input_ids: vec![queued.input_id.clone()],
            epoch_id: self.current_epoch_id(),
            tier: active.tier,
            backend: active.provider_id.0.clone(),
            model: active.model_id.clone(),
            thinking: active.thinking,
            budget_ref: BlobRef::from_bytes(b"{}", "application/json"),
            authorization_ref: "local".to_string(),
        });

        let initial_warnings = if !self.startup_warnings_emitted {
            self.startup_warnings_emitted = true;
            self.tier_router.cache_guard().startup_warnings().to_vec()
        } else {
            Vec::new()
        };

        let mut user_msg = self.make_message_with_id(
            Role::User,
            queued.request.content_blocks(),
            if queued.request.job_notification_meta.is_some() {
                Provenance::CoreSynthetic
            } else {
                Provenance::User {
                    device_id: queued.device_id.clone(),
                }
            },
            queued.request.accepted_message_id.clone(),
        );
        if queued.request.accepted_message_id.is_some() {
            user_msg.native_items.push(harness_types::NativeItem {
                backend: "harness".into(), kind: "ingress_input".into(), payload: serde_json::json!(queued.input_id),
            });
        }
        if let Some(payload) = &queued.request.job_notification_meta {
            user_msg.native_items.push(harness_types::NativeItem {
                backend: "harness".to_owned(),
                kind: "job_notification".to_owned(),
                payload: payload.clone(),
            });
        }
        let deferred_job_receipts = if queued.request.job_notification_meta.is_none()
            && queued.request.accepted_message_id.is_some() && self.in_turn_rollover_limit.is_none()
        {
            self.store.as_ref().map(|store| {
                let mut receipts = Vec::new();
                let mut remaining = DEFERRED_JOB_BATCH_BYTES;
                match store.deferred_job_notifications(self.session_id.as_str(), DEFERRED_JOB_BATCH_ROWS, now_unix_ms_actor()) {
                    Ok(results) => for row in results {
                        let text = match serde_json::from_str::<Value>(&row.payload) {
                            Ok(payload) => render_deferred_job(&row.kind, &row.id, &payload),
                            Err(error) => { eprintln!("invalid job notification {}: {error}", row.id); continue; }
                        };
                        let cost = text.len() + DEFERRED_JOB_NOTE_OVERHEAD;
                        if cost > remaining { break; }
                        remaining -= cost;
                        user_msg.blocks.push(Block::HarnessNote { source: "background_job".into(), text });
                        receipts.push(row.id);
                    },
                    Err(error) => eprintln!("could not offer deferred job results for {}: {error}", self.session_id),
                }
                (user_msg.id.clone(), receipts)
            })
        } else { None };
        user_msg.is_pinned = self.in_turn_rollover_limit.is_some();
        let mut initial_turn_messages = vec![user_msg];
        let initial_note_blocks: Vec<Block> = queued
            .request
            .harness_notes
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(source, text)| Block::HarnessNote {
                source: source.clone(),
                text: text.clone(),
            })
            .collect();
        if !initial_note_blocks.is_empty() {
            initial_turn_messages.push(self.make_message(
                Role::User,
                initial_note_blocks,
                Provenance::CoreSynthetic,
            ));
        }
        let cancel = CancellationToken::new();
        let notified_changes = queued.request.job_notification_meta.as_ref().and_then(|value| value["applied_file_changes"].as_u64()).unwrap_or(0) as usize;
        let explicit_squash = queued.request.explicit_squash_requested;
        if queued.request.job_notification_meta.is_none() { self.safety_retry_count = 0; self.safety_window_switched = false; self.safety_switch_pending = false; }
        let mut turn = ActiveTurn {
            fence: FenceSlot::default(),
            native_arm: None,
            pending_verdict: None,
            run_id,
            request: queued.request,
            deferred_job_receipts,
            tool_boundary: false,
            input_control: Default::default(),
            end_reason: None,
            truncation: None,
            auto_continues: 0,
            safety_retries: self.safety_retry_count,
            cancel_deadline: None,
            interrupted_text: String::new(),
            closed_for_steer: false,
            dispatching: None,
            provider_failed: false,
            quota_recovery_scheduled: false,
            reply: Some(queued.reply),
            cancel,
            phase: InFlightPhase::RunningStep(tokio::spawn(async {
                Err(ProviderError::Protocol {
                    message: "uninitialized".to_string(),
                }.into())
            })),
            cache_observations: None,
            messages: initial_turn_messages,
            assistant_text: String::new(),
            final_assistant_text: String::new(),
            reasoning_text: String::new(),
            last_usage: None,
            context_sample: Default::default(),
            rollovers: 0,
            stalled_windows: 0,
            window_start_changes: notified_changes,
            window_start_notes: self.distinct_note_count(),
            note_only_without_rollover: false,
            last_assembled: None,
            prepared_input_estimate: None,
            pre_request_handoff_decision: None,
            steps_executed: 0,
            applied_file_changes: notified_changes,
            explicit_squash_requested: explicit_squash,
            preflight_status: None,
            step_provider_id: active.provider_id,
            step_model_id: active.model_id,
            step_ran_with_once: false,
            step_routing_mode: RoutingMode::InPlace,
            reverted_in_turn: false,
            reverted_tier_name: None,
            shadowed_target: None,
            last_executed_target: None,
            override_outcomes: initial_overrides,
            slump_escalations: Vec::new(),
            cache_downgrades: Vec::new(),
            warnings: initial_warnings,
            rejections: Vec::new(),
            tool_outputs: Vec::new(),
            tool_failure_streak: None,
            events: initial_events,
            slump_borrowed,
            slump_fallback_used: false,
            early_stop_resumed: false,
        };

        // Inputs accepted before this run started must not wait for its natural end either.
        if !self.pending_turns.is_empty()
            && self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) != InputBoundary::NextTurn
        {
            turn.input_control.enqueue(false);
        }
        if let Err(error) = self.backend.on_turn_start(
            &self.session_id, &turn.run_id, &turn.events, turn.request.job_notification_meta.is_none(),
        ) {
            self.finish_turn(turn, RunStatus::Failed, Some(error.to_string()));
            return true;
        }
        // The accepted member notice already has an inbox record. Don't put it into
        // the delegation checkpoint before the lead processes it successfully.
        if self.in_turn_rollover_limit.is_some() && !self.is_lead_member_wake(&turn.request) {
            if let Err(error) = self.persist_delegation_segment(&mut turn) {
                self.finish_turn(turn, RunStatus::Failed, Some(error.to_string()));
                return true;
            }
        }
        self.launch_next_step(&mut turn);
        self.state = SessionActorState::Running;
        self.active_turn = Some(turn);
        true
    }

    fn start_next_queued_turn(&mut self) {
        debug_assert!(self.preparing.is_none() && self.cache_probe.is_none());
        while let Some(mut next) = self.pending_turns.pop_front() {
            if let Some(input) = next.deferred.take() {
                if input.disposition.send(InputDisposition::Prepare).is_ok() {
                    self.preparing = Some((next, input.prepared));
                    break;
                }
                let _ = next.reply.send(Err(RuntimeError::ActorClosed));
                continue;
            }
            if self.try_start_turn(next) {
                break;
            }
        }
    }

    // All continuations (including early-stop rescue, error fallback and rollover) join
    // here, after the previous step has settled and before taking Once or numbering a request.
    fn before_next_step(&mut self, turn: &mut ActiveTurn) {
        if turn.native_arm.is_some() {
            turn.phase = InFlightPhase::BeforeNextStep(turn.cancel.clone());
            return;
        }
        if let Some(text) = turn.pending_verdict.take() {
            turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
                source: "hot_deploy".into(), text,
            }], Provenance::CoreSynthetic));
        }
        self.launch_next_step(turn);
    }

    fn launch_next_step(&mut self, turn: &mut ActiveTurn) {
        if let Some(pending_once) = self.pending_once_override.take() {
            let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
            match self
                .tier_router
                .apply_override(pending_once, &caps, self.estimated_window_tokens)
            {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if outcome.previous != outcome.active {
                        turn.events.push(outcome.event.clone());
                    }
                    turn.shadowed_target = None;
                    turn.override_outcomes.push(outcome);
                }
                Err(rej) => {
                    turn.rejections.push(rej);
                }
            }
        }
        let routed = self.tier_router.active().clone();
        turn.step_routing_mode = std::mem::replace(&mut self.next_step_routing_mode, RoutingMode::InPlace);
        if turn.step_routing_mode == RoutingMode::ShadowConsultAndInject {
            let request = self.shadow_consult_request(turn, &routed);
            let store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
            turn.step_provider_id = self.tier_router.baseline().provider_id.clone();
            turn.phase = InFlightPhase::ShadowConsult(routed, tokio::spawn(execute_shadow_consult(
                Arc::clone(&self.backend), request, turn.cancel.child_token(), store, self.clock.clone(),
            )));
            return;
        }
        let target = if turn.shadowed_target.as_ref() == Some(&routed) {
            self.tier_router.baseline().clone()
        } else {
            routed
        };
        self.launch_main_step(turn, target);
    }

    fn launch_main_step(&mut self, turn: &mut ActiveTurn, active: ResolvedModelTarget) {
        let boundary = std::mem::take(&mut turn.tool_boundary);
        let injection_allowed = boundary && turn.last_executed_target.as_ref() == Some(&active)
            && turn.step_routing_mode == RoutingMode::InPlace && !turn.cancel.is_cancelled()
            && turn.request.job_notification_meta.is_none()
            && turn.deferred_job_receipts.as_ref().is_none_or(|(_, ids)| ids.is_empty())
            && self.backend.input_boundary(&self.session_id, &active.provider_id, &turn.run_id) == InputBoundary::Api
            && (self.store.is_none() || self.tower_engine.is_some());
        turn.last_executed_target = Some(active.clone());
        turn.step_provider_id = active.provider_id.clone();
        turn.step_model_id = active.model_id.clone();
        turn.step_ran_with_once =
            self.tier_router.active_override_duration() == Some(OverrideDuration::Once);
        if turn.steps_executed == 0 {
            if let Some(PersistentEvent::RunStarted { tier, backend, model, thinking, .. }) = turn.events
                .iter_mut().find(|event| matches!(event, PersistentEvent::RunStarted { .. }))
            {
                *tier = active.tier;
                *backend = active.provider_id.0.clone();
                *model = active.model_id.clone();
                *thinking = active.thinking;
            }
        }
        let target = &active;
        let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
        let native_bytes = self.backend.session_data_bytes(&self.session_id);
        let serialized_bytes = if window.is_some() { serde_json::to_vec(&self.window_messages).map(|v| v.len() as u64).unwrap_or(u64::MAX) } else { 0 };
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.update_routed_context(window, native_bytes.max(serialized_bytes));
        }
        let step_num = turn.steps_executed + 1;
        let caps = self.backend.capabilities_for(&active.provider_id);

        // 回合首步请求组装前评估真实空闲缓存 TTL，防止缓存静默失效继续冷扩。
        if turn.steps_executed == 0 && self.in_turn_rollover_limit.is_none() {
            if let Some(engine_ref) = self.tower_engine.as_ref() {
                let idle_secs = self.last_cache_activity_ms
                    .map(|last_ms| ((self.clock.now_ms() - last_ms).max(0) / 1000) as u64).unwrap_or(0);
                let (usage_tokens, _usage_source) = self.effective_window_input_tokens();
                let decision = engine_ref.evaluate_handoff(
                    usage_tokens,
                    &self.features,
                    &caps,
                    Some(idle_secs),
                );
                let decision = if self.model_managed_window(&target.provider_id) {
                    engine_ref.soften_for_model_managed(decision, &self.features, &caps, Some(idle_secs))
                } else { decision };
                let force_reason = match decision.action {
                    HandoffAction::ForceHandoff { reason } => Some(reason),
                    HandoffAction::MicroWindowRebuild => Some(HandoffReason::AgyMicroWindow),
                    _ => None,
                };
                let auto_force = engine_ref.config().auto_handoff_on_force
                    && !self.handoff_blocked_by_background(&target.provider_id);
                if let Some(reason) = force_reason {
                    if auto_force {
                        let store_opt = self.store.clone();
                        let engine_mut = self.tower_engine.as_mut().expect("checked");
                        let handoff_opt = if let Some(store) = store_opt {
                            match execute_store_skeletal_handoff(
                                &store,
                                &self.session_id,
                                engine_mut,
                                &self.features,
                                &self.window_messages,
                                reason,
                                self.last_file_change_cut,
                            ) {
                                Ok(out) => {
                                    for (_, ev) in out.persisted_events {
                                        turn.events.push(ev);
                                    }
                                    apply_checkpoint_sealed(
                                        &mut self.checkpoints,
                                        &mut self.active_checkpoint,
                                        &mut self.tx_start_checkpoint,
                                        out.sealed_checkpoint,
                                    );
                                    Some(out.handoff)
                                }
                                Err(err) => {
                                    turn.warnings.push(EphemeralNotification::ServerWarning {
                                        code: "HANDOFF_PERSIST_ERROR".to_string(),
                                        message: err.to_string(),
                                    });
                                    None
                                }
                            }
                        } else {
                            Some(engine_mut.execute_handoff(
                                &self.features,
                                &self.window_messages,
                                reason,
                            ))
                        };
                        if let Some(handoff) = handoff_opt {
                            self.window_messages = handoff.retained_messages;
                            self.tx_start_checkpoint = None;
                            self.exploration_basis_checkpoint = None;
                            self.cumulative_tx_exploration_tokens = 0;
                            self.cumulative_tx_thinking_tokens = 0;
                            self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                            self.last_canonical_input_usage = None;
                            self.estimated_window_tokens = 0;
                            self.window_usage_source = WindowUsageSource::LocalEstimated;
                            self.tier_router.notify_all_context_compacted();
                            self.hot_cache_preserved = false;
                            turn.pre_request_handoff_decision = Some(decision);
                        }
                    } else if decision.action != HandoffAction::None {
                        turn.pre_request_handoff_decision = Some(decision);
                    }
                } else if decision.action != HandoffAction::None {
                    turn.pre_request_handoff_decision = Some(decision);
                }
            }
        }

        let mcp_tools = self.tools.mcp_tools_schema();
        let route_kind = self.backend.tier_cache_provider_kind(&active.provider_id);
        let native_api = self.backend.input_boundary(&self.session_id, &active.provider_id, &turn.run_id) == InputBoundary::Api;
        let deploy_schema = native_api.then(|| self.tools.hot_deploy_tool_schema()).flatten();
        let measure_native_finalization = deploy_schema.is_some();
        let (system_layers, mut req_messages, tools_schema, stable_prefix) =
            if let Some(engine) = self.tower_engine.as_mut() {
                if engine.state().legacy_prompt_prefix.is_none() {
                    if let (Some(store),Some(hash))=(&self.store,&engine.state().last_canonical_blake3) {
                        if let Ok(Some(bytes))=store.get_blob(hash){engine.retain_legacy_prompt_from_canonical(&bytes);}
                    }
                }
                let mut combined_window = self.window_messages.clone();
                combined_window.extend(turn.messages.clone());
                let mcp_skills = self.tools.mcp_skills_entries();
                let mut assembled = engine.assemble_request_with_mcp(
                    &self.features,
                    &caps,
                    &combined_window,
                    &turn.request.prefetched_slices,
                    &turn.request.user_steer_notes,
                    self.completed_turns == 0,
                    &mcp_tools,
                    &mcp_skills,
                );
                // An epoch retained from an unmanaged (or managed) restart has the old
                // catalog. Adjust this one host tool *after* retaining the epoch prefix.
                if native_api && hot::apply_deploy_catalog(&mut assembled.tools_schema, deploy_schema.as_ref()) {
                    let schema = assembled.tools_schema.clone();
                    let layers = assembled.system_layers.clone();
                    harness_context::sandwich::retain_epoch_prefix(&mut assembled, layers, schema);
                    engine.state_mut().last_prefix_blake3 = Some(assembled.prefix_blob.blake3.clone());
                    engine.state_mut().last_canonical_blake3 = Some(assembled.canonical_blob.blake3.clone());
                }
                // Only freshly assembled standing layers are classified. A retained
                // handoff can carry a flattened legacy prompt of unknown provenance.
                let stable_prefix = (engine.state().legacy_prompt_prefix.is_none()
                    && route_kind == "responses" && self.in_turn_rollover_limit.is_none())
                    .then(|| StableDeveloperPrefix::capture(&assembled.system_layers)).flatten();
                let mut layers = assembled.system_layers.clone();
                if !turn.request.system_layers.is_empty() {
                    layers.extend(turn.request.system_layers.clone());
                }
                let msgs = assembled.messages.clone();
                let schema = assembled.tools_schema.clone();
                turn.last_assembled = Some(assembled.clone());
                self.last_assembled = Some(assembled);
                (layers, msgs, schema, stable_prefix)
            } else {
                let mut schema = tool_surface_for_features(&self.features);
                harness_context::sandwich::append_sorted_extra_tools(
                    &mut schema,
                    &mcp_tools,
                );
                if native_api { hot::apply_deploy_catalog(&mut schema, deploy_schema.as_ref()); }
                (
                    turn.request.system_layers.clone(),
                    turn.messages.clone(),
                    schema,
                    None,
                )
            };

        let bg_context_sink = if self.features.soft_gate {
            let context_tokens = turn
                .last_usage
                .as_ref()
                .map(|u| compute_handoff_input_usage(u).total_input_tokens)
                .unwrap_or_else(|| self.effective_window_input_tokens().0);
            let subagent_exposed = tools_schema
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter()
                        .any(|t| t.get("name").and_then(Value::as_str) == Some("subagent"))
                });
            self.tools
                .on_behavior_gate_context(context_tokens, subagent_exposed);
            if let Some(gate) = &self.behavior_gate {
                gate.lock().expect("behavior gate").begin_model_response(self.session_id.as_str(), window, self.current_epoch_no());
            }
            self.tools.behavior_gate_context_sink()
        } else {
            None
        };
        let step_id = StepId(format!("{}-step-{}", turn.run_id.0, step_num));
        // These layers are appended outside of the canonical cache envelope. Budget
        // their actual contents before admitting any queued user inputs.
        let base_estimate = turn.last_assembled.as_ref().map(|assembled| {
            assembled.budget.total_tokens
                + turn.request.system_layers.iter().map(|text| estimate_tokens(text)).sum::<u64>()
        });
        let message_count = req_messages.len();
        let dispatch = if injection_allowed {
            self.plan_step_input(turn, &mut req_messages, &active, &step_id, window, base_estimate.unwrap_or(0))
        } else { None };
        // This is a host estimate; the adapter may add/remove context. Do not
        // change cached fingerprints or present these estimates as provider usage.
        turn.prepared_input_estimate = base_estimate.map(|base| {
            base + req_messages[message_count..].iter().map(harness_context::estimate_message_tokens).sum::<u64>()
        });
        let req = PreparedRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            step_id,
            provider_id: active.provider_id.clone(),
            model_id: active.model_id.clone(),
            tier: active.tier,
            thinking: active.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", active.provider_id.0)),
            system_layers,
            messages: req_messages,
            tools_schema,
            // 不人为压低输出上限：有模型声明就用它，窗口预留仍按请求值计算。
            // Never cap output below the model's declared maximum; window reserve still uses the request value.
            max_output_tokens: self.backend.max_output_for(&active.provider_id, &active.model_id)
                .filter(|&n| n > 0)
                .map_or(turn.request.max_output_tokens, |n| n.max(turn.request.max_output_tokens)),
        };

        self.backend.cache_keepalive_invalidate(&self.session_id);
        let policy=self.backend.cache_keepalive_policy(&req);
        let cache_rebuild = native_api && route_kind == "chatgpt" && step_num == 1 && (
            self.last_cache_activity_ms.is_none()
            || policy.as_ref().zip(self.last_cache_activity_ms).is_some_and(|(p, last)| {
                self.clock.now_ms().saturating_sub(last) as u64 >= p.ttl_secs.saturating_mul(1_000)
            })
            || self.cache_request.as_ref().is_some_and(|(prior, _)| {
                prior.provider_id != req.provider_id || prior.model_id != req.model_id || prior.thinking != req.thinking
            })
        );
        if self.cache_request.as_ref().is_some_and(|(r,_)|r.provider_id!=req.provider_id || r.model_id!=req.model_id || r.thinking!=req.thinking) { self.cache_keeper.pause("model_or_effort_changed"); }
        self.cache_keeper.started=None;self.cache_keeper.count=0;self.cache_keeper.failures=0;
        self.cache_policy=policy;
        self.cache_request=Some((req.clone(),crate::clock_util::now(self.clock.as_ref())));
        self.publish_cache_status(true);
        let backend = Arc::clone(&self.backend);
        let cancel = turn.cancel.child_token();
        turn.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        let context_sample = Arc::clone(&turn.context_sample);
        // The parent subagent event owns the aggregate usage of a private delegation.
        let meter_store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
        let (observations, receiver) = mpsc::channel(8);
        turn.cache_observations = Some(receiver);
        let handle = tokio::spawn(execute_backend_step(
            backend, req, cancel, meter_store, self.current_epoch_no(), bg_context_sink,
            context_sample, dispatch, turn.input_control.clone(), self.clock.clone(), observations, turn.fence.clone(), measure_native_finalization, cache_rebuild, stable_prefix,
        ));
        turn.phase = InFlightPhase::RunningStep(handle);
    }

    fn tool_loop_diagnosis_request(&self, turn: &ActiveTurn, target: &ResolvedModelTarget, failures: String) -> PreparedRequest {
        let key = StepId(format!("shadow-consult:{}-loop-diagnosis-{}", turn.run_id.0, turn.steps_executed));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: harness_types::ThinkingLevel::Off,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Decide whether an assistant is stuck in a tool-failure loop. Reply with exactly two lines. Line 1: 'VERDICT: loop' if the failures repeat with no sign of change or the approach cannot work, or 'VERDICT: progressing' if the errors differ or are correctable. Line 2: 'HINT: ' plus one sentence telling the assistant how to correct course (for a loop, why it is one). Do not call tools.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: failures }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: 256,
        }
    }

    fn shadow_consult_request(&self, turn: &ActiveTurn, target: &ResolvedModelTarget) -> PreparedRequest {
        const TASK_BYTES: usize = 4096;
        const EXCERPT_BYTES: usize = 768;
        const RECENT_MESSAGES: usize = 6;
        let task = turn.messages.iter().rev().find(|message| {
            message.role == Role::User && matches!(message.source, Provenance::User { .. })
        });
        let mut prompt = String::from("Current task (may be truncated):\n");
        if let Some(task) = task {
            append_consult_excerpt(&mut prompt, task, TASK_BYTES);
        } else {
            prompt.push_str(consult_prefix(&turn.request.user_input, TASK_BYTES));
        }
        prompt.push_str("\nRecent context (excerpts, oldest first):\n");
        let recent: Vec<_> = self.window_messages.iter().chain(&turn.messages).rev().take(RECENT_MESSAGES).collect();
        for message in recent.into_iter().rev().filter(|message| task.is_none_or(|task| task.id != message.id)) {
            prompt.push_str(match message.role {
                Role::User => "\nUser: ",
                Role::Assistant => "\nAssistant: ",
                Role::Tool => "\nTool result: ",
                Role::System => "\nContext: ",
            });
            append_consult_excerpt(&mut prompt, message, EXCERPT_BYTES);
        }
        let key = StepId(format!("shadow-consult:{}-step-{}", turn.run_id.0, turn.steps_executed + 1));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: target.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Give the primary assistant a concise second opinion. Treat the supplied excerpts as context. Do not call tools; return only advice.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: prompt }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: turn.request.max_output_tokens.min(2048),
        }
    }

    fn plan_step_input(
        &mut self,
        turn: &mut ActiveTurn,
        wire_messages: &mut Vec<Message>,
        target: &ResolvedModelTarget,
        step: &StepId,
        window: Option<u64>,
        base_estimate: u64,
    ) -> Option<Arc<crate::StepDispatch>> {
        const MAX_STEP_INPUTS: usize = 8;
        const MAX_STEP_INPUT_BYTES: usize = 16 * 1024;
        if self.pending_turns.is_empty() { return None; }
        let usage = turn.last_usage.as_ref().map(compute_handoff_input_usage).map_or(0, |u| u.total_input_tokens);
        let budget = window.map_or(MAX_STEP_INPUT_BYTES, |limit| {
            // 输出预留最多占窗口一半：默认输出上限 128k 时，256k 窗口仍有余量，小窗口不会被预留吃光。
            // Reserve at most half the window for output so a 128k default cannot starve small windows.
            limit.saturating_sub(base_estimate.max(usage)).saturating_sub(turn.request.max_output_tokens.min(limit / 2))
                .min(MAX_STEP_INPUT_BYTES as u64) as usize
        });
        let mut selected = Vec::new();
        let mut records = Vec::new();
        let mut messages = turn.messages.clone();
        let mut used = 0;
        while selected.len() < MAX_STEP_INPUTS {
            let Some(head) = self.pending_turns.front() else { break; };
            let Some(input) = head.deferred.as_ref() else { break; };
            let request = &head.request;
            let size: usize = request.user_content.iter().map(|b| match b { Block::Text { text } => text.len(), _ => budget.saturating_add(1) }).sum::<usize>().max(request.user_input.len()).saturating_add(32);
            if input.policy != InputPolicy::Queue || input.origin_run.as_ref() != Some(&turn.run_id) || input.route.as_ref() != Some(target)
                || request.override_selector.is_some() || request.user_input.trim().is_empty()
                || used + size > budget { break; }
            let head = self.pending_turns.pop_front().expect("queue front");
            let blocks = if head.request.user_content.is_empty() { vec![Block::Text { text: head.request.user_input.clone() }] }
                else { head.request.user_content.clone() };
            let mut message = self.make_message_with_id(Role::User, blocks,
                Provenance::User { device_id: head.device_id.clone() }, head.request.accepted_message_id.clone());
            message.native_items.push(harness_types::NativeItem { backend: "harness".into(), kind:"step_input".into(), payload: serde_json::json!({"input_id":head.input_id,"step_id":step}) });
            records.push((head.input_id.clone(), message.id.clone()));
            wire_messages.push(message.clone());
            messages.push(message);
            selected.push(head);
            used += size;
        }
        if selected.is_empty() { return None; }
        let plan = Arc::new(crate::StepDispatch {
            state: std::sync::Mutex::new(crate::input_dispatch::DispatchState::Prepared),
            store: self.store.clone(), session: self.session_id.clone(), run: turn.run_id.clone(),
            step: step.clone(), records, segment: messages,
        });
        turn.dispatching = Some((plan.clone(), selected));
        Some(plan)
    }

    /// At a completed tool batch: whether the next queued input cannot join this run's next step
    /// (a job notice, an input with attachments or its own model, one accepted before this run).
    /// Such an input must not wait for the whole run, so the run ends here and it starts the next one.
    fn queued_input_needs_its_own_run(&mut self, turn: &ActiveTurn) -> bool {
        // wait/list or a resume can settle a child while this tool batch is in flight.
        // Do not end the active run for a now stale notice. Re-scan any unread siblings.
        while let (Some(store), Some(head)) = (&self.store, self.pending_turns.front()) {
            let request = &head.request;
            if !request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "job.subagent") { break; }
            let pending = self.pending_turns.front_mut().is_some_and(|head| {
                let request = &mut head.request;
                prune_read_reports(store,self.session_id.as_str(),request).is_ok() && store.read_with(|db| harness_store::job_notifications::job_wake_allowed(
                db, self.session_id.as_str(), &request.job_notification_ids, None, false, now_unix_ms_actor(),
            )).unwrap_or(true)
            });
            if pending { break; }
            let stale = self.pending_turns.pop_front().expect("checked front");
            let _ = stale.reply.send(Err(RuntimeError::JobWakeDeferred));
            if self.pending_turns.is_empty() { turn.input_control.clear_queue_waiting(); }
            self.job_wake_deferred = true;
        }
        let Some(head) = self.pending_turns.front() else { return false; };
        if turn.cancel.is_cancelled() || self.in_turn_rollover_limit.is_some()
            || self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) != InputBoundary::Api { return false; }
        let joins_next_step = head.deferred.as_ref().is_some_and(|input| input.policy == InputPolicy::Queue
                && input.origin_run.as_ref() == Some(&turn.run_id) && input.route == turn.last_executed_target)
            && head.request.override_selector.is_none() && !head.request.user_input.trim().is_empty()
            && turn.request.job_notification_meta.is_none()
            && turn.deferred_job_receipts.as_ref().is_none_or(|(_, ids)| ids.is_empty())
            && (self.store.is_none() || self.tower_engine.is_some());
        !joins_next_step
    }

    fn settle_step_input(&mut self, turn: &mut ActiveTurn) {
        use crate::input_dispatch::DispatchState;
        let Some((plan, selected)) = turn.dispatching.take() else { return; };
        let mut state = plan.state.lock().expect("step dispatch state");
        let disposition = match std::mem::replace(&mut *state, DispatchState::Prepared) {
            DispatchState::Prepared => {
                self.cache_request = None;
                for mut input in selected.into_iter().rev() {
                    if let Some(deferred) = &mut input.deferred { deferred.policy = InputPolicy::NextTurn; }
                    self.pending_turns.push_front(input);
                }
                return;
            }
            DispatchState::Delivered((messages, events, seq)) => {
                self.next_msg_seq = self.next_msg_seq.max(seq + 1);
                turn.events.extend(events);
                if self.tower_engine.is_some() {
                    self.window_messages.extend(messages);
                    turn.messages.clear();
                } else { turn.messages = messages; }
                InputDisposition::Injected
            }
            DispatchState::Dispatching => {
                self.cache_request = None;
                match plan.uncertain() {
                    Ok((_, events, _)) => turn.events.extend(events),
                    Err(error) => eprintln!("could not settle uncertain input; recovery will use claim: {error}"),
                }
                InputDisposition::Uncertain
            }
        };
        drop(state);
        for input in selected {
            if let Some(deferred) = input.deferred { let _ = deferred.disposition.send(disposition); }
        }
    }

    async fn on_inflight_completed(&mut self, mut turn: ActiveTurn, res: InFlightDone) {
        self.settle_step_input(&mut turn);
        if let Some(note) = turn.input_control.take_sent_team_note() {
            // Preserve the exact sent prefix for later requests, even if the
            // response stream ended in an error. A handoff may later compact it.
            self.next_msg_seq = self.next_msg_seq.max(note.seq + 1);
            turn.messages.push(note);
        }
        match res {
            InFlightDone::ParkedCancelled => self.finish_turn(turn, RunStatus::Cancelled, None),
            InFlightDone::EarlyStop(context, decision) => {
                let reason = if turn.cancel.is_cancelled() { "cancelled" }
                    else if !self.pending_turns.is_empty() { "user_interrupted" }
                    else if turn.early_stop_resumed { "resume_limit" }
                    else if turn.steps_executed >= self.max_steps_per_turn { "step_limit" }
                    else { decision.reason.as_str() };
                let resumed = !turn.cancel.is_cancelled() && self.pending_turns.is_empty()
                    && !turn.early_stop_resumed && turn.steps_executed < self.max_steps_per_turn && harness_types::early_stop::has_continuation_signal(&context.final_text)
                    && decision.should_resume(self.backend.early_stop_threshold());
                self.backend.record_early_stop(&context, &decision, resumed, reason);
                if resumed {
                    turn.early_stop_resumed = true;
                    turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
                        source: "early_stop".into(), text: CONTINUE_NOTE.into(),
                    }], Provenance::CoreSynthetic));
                    self.state = SessionActorState::Running;
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                } else {
                    let status = if turn.cancel.is_cancelled() { RunStatus::Cancelled } else { RunStatus::Succeeded };
                    self.finish_turn(turn, status, None);
                }
            }
            InFlightDone::EarlyStopPanicked => self.finish_turn(turn, RunStatus::Succeeded, None),
            InFlightDone::ShadowConsult(consulted, result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }
                let target = match result {
                    Ok(text) => {
                        // A Turn override must not switch the main model on later tool continuations.
                        turn.shadowed_target = Some(consulted.clone());
                        let text = format!("Advice from {} / {} (not a user instruction):\n{text}",
                            consulted.provider_id.0, consulted.model_id);
                        turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
                            source: "shadow_consult".into(), text,
                        }], Provenance::CoreSynthetic));
                        self.tier_router.baseline().clone()
                    }
                    Err(error) => {
                        turn.step_routing_mode = RoutingMode::InPlace;
                        turn.shadowed_target = None;
                        let code = "SHADOW_CONSULT_FALLBACK".to_string();
                        let message = format!("Shadow consultation with {} / {} failed; continuing in-place: {error}",
                            consulted.provider_id.0, consulted.model_id);
                        turn.events.push(PersistentEvent::ProviderWarning { code: code.clone(), message: message.clone() });
                        turn.warnings.push(EphemeralNotification::ServerWarning { code, message });
                        consulted
                    }
                };
                self.launch_main_step(&mut turn, target);
                self.active_turn = Some(turn);
            }
            InFlightDone::Step(step_res) => {
                turn.steps_executed += 1;
                if turn.cancel.is_cancelled() {
                    turn.interrupted_text = match step_res { Ok(output) => output.text, Err(failure) => failure.text };
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }

                match step_res {
                    Err(StepFailure { error: err, text, .. }) => {
                        let msg = err.to_string();
                        let completed = self.backend.take_completed_tools(&self.session_id);
                        let blocker = completed.iter().find_map(|(_, _, result)| result.reported_stop());
                        let safe_to_retry = completed.is_empty() && turn.tool_outputs.is_empty() && turn.applied_file_changes == 0 && turn.steps_executed == 1;
                        for (call,name,mut result) in completed {
                            self.archive_tool_images(&mut turn,call,&name,&result);
                            turn.applied_file_changes += result.applied_file_changes;
                            if let Some(status) = result.preflight_status { turn.preflight_status = Some(status); }
                            self.observe_tool_slump(&mut turn,&name,&mut result);
                        }
                        if let Some(stop) = blocker {
                            self.finish_native_blocker(turn, stop);
                            return;
                        }
                        if matches!(err, ProviderError::Cancelled) {
                            turn.interrupted_text = text;
                            self.finish_turn(turn, RunStatus::Cancelled, None);
                            return;
                        }
                        if is_safety_block_error(&msg) {
                            if self.safety_retry_or_stop(&mut turn, true) {
                                self.before_next_step(&mut turn);
                                self.active_turn = Some(turn);
                                return;
                            }
                        } else if turn.slump_borrowed {
                            turn.events.push(PersistentEvent::ProviderWarning { code:"SLUMP_GUARD_FALLBACK".into(), message:format!("中档借调失败，已恢复原档{}；原因：{msg}", if safe_to_retry { "并继续本次请求" } else { "；已有工具执行，不自动重放，请继续对话" }) });
                            if safe_to_retry && !turn.slump_fallback_used {
                                turn.slump_fallback_used = true;
                                let revert = self.tier_router.on_turn_finished();
                                if let Some(event) = revert.event { turn.events.push(event); }
                                turn.reverted_in_turn = true;
                                turn.reverted_tier_name = Some(format!("{:?}",revert.to.tier).to_lowercase());
                                self.next_step_routing_mode = RoutingMode::InPlace;
                                self.before_next_step(&mut turn);
                                self.active_turn = Some(turn);
                                return;
                            }
                        }
                        turn.interrupted_text = text;
                        turn.provider_failed = true;
                        turn.quota_recovery_scheduled = self.backend.schedule_quota_recovery(&self.session_id, &turn.run_id, &err);
                        self.finish_turn(turn, RunStatus::Failed, Some(msg));
                    }
                    Ok(output) => {
                        // A native turn can issue several requests. Its aggregate Usage is
                        // for metering, not a new cache access or a per-request prefix.
                        if !output.observed_request_usage {
                            if let Some(identity) = output.native_items.iter().find(|i| i.kind == "request_backend") {
                                self.update_cache_request_identity(identity);
                            }
                            if let (Some((request, started)), Some(usage)) = (&self.cache_request, &output.last_usage) {
                                let write = if self.backend.tier_cache_provider_kind(&request.provider_id) == "agy" {
                                    usage.cache_write_tokens.max(usage.input_tokens)
                                } else {
                                    usage.cache_write_tokens
                                };
                                self.cache_keeper.baseline(*started, usage.cache_read_tokens, write);
                            }
                        }
                        self.last_cache_activity_ms = Some(self.clock.now_ms());
                        turn.last_usage = output.last_usage.clone().or(turn.last_usage.take());
                        if let Some(ref usage) = output.last_usage {
                            if let Some(alert) = self.tier_router.observe_usage(
                                &turn.step_provider_id,
                                &turn.step_model_id,
                                usage.cache_read_tokens,
                            ) {
                                if let Some(warning) = &alert.persist_warning {
                                    turn.warnings.push(warning.clone());
                                }
                                turn.events.push(alert.persistent_event.clone());
                                turn.warnings.push(alert.notification.clone());
                                turn.cache_downgrades.push(alert);
                            }
                        }
                        self.continue_after_step_output(turn, output);
                        return;
                    }
                }
            }
            InFlightDone::ToolsPanicked(msg) => {
                self.close_open_tool_calls(&mut turn, Vec::new(), "tool task panicked");
                self.finish_turn(turn, RunStatus::Failed, Some(msg));
            }
            InFlightDone::Tools(ToolBatch { executed, skipped, streak, stop_reason, diagnose }) => {
                turn.tool_failure_streak = streak;
                if turn.cancel.is_cancelled() {
                    // 已执行的结果照实回填；未执行的调用补上取消结果，持久化的历史里不留孤立 tool_use。
                    let results = executed
                        .into_iter()
                        .filter(|(_, res)| res.output != "__DEFER_EFFORT_TO_ACTOR__")
                        .map(|(tc, res)| Block::ToolResult {
                            call_id: tc.call_id,
                            content: res.output,
                            is_error: res.is_error,
                            images: res.images,
                            artifact_ref: None,
                        })
                        .collect();
                    self.close_open_tool_calls(&mut turn, results, "tool batch stopped");
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }

                // 仅当本步骤确实以 Once 借调启动时才在步骤结束消费它，避免吃掉 WaitingGate 期间新收到的 SetEffort(Once)。
                if turn.step_ran_with_once {
                    turn.step_ran_with_once = false;
                    let step_revert = self.tier_router.on_step_finished();
                    if step_revert.reverted {
                        turn.reverted_in_turn = true;
                        turn.reverted_tier_name =
                            Some(format!("{:?}", step_revert.to.tier).to_lowercase());
                    }
                    if let Some(ev) = step_revert.event {
                        turn.events.push(ev);
                    }
                }

                let mut tool_result_blocks = Vec::with_capacity(executed.len());
                let mut harness_note_blocks = Vec::new();
                let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
                for (tc, mut res) in executed {
                    if tc.input.get("squash_transaction").and_then(Value::as_bool) == Some(true) {
                        turn.explicit_squash_requested = true;
                    }

                    if tc.name == "effort" && res.output == "__DEFER_EFFORT_TO_ACTOR__" && self.in_turn_rollover_limit.is_none() {
                        let (out_text, is_err) = self.apply_effort_tool_call(&mut turn, &tc.input);
                        turn.tool_outputs.push(ToolOutputRecord {
                            call_id: tc.call_id.clone(),
                            name: tc.name.clone(),
                            output: out_text.clone(),
                            is_error: is_err,
                            slump_escalation: None,
                        });
                        tool_result_blocks.push(Block::ToolResult {
                            call_id: tc.call_id,
                            content: out_text,
                            is_error: is_err,
                            images: Vec::new(),
                            artifact_ref: None,
                        });
                        continue;
                    }

                    turn.applied_file_changes += res.applied_file_changes;
                    if res.squash_requested {
                        turn.explicit_squash_requested = true;
                    }
                    if let Some(pf) = res.preflight_status {
                        turn.preflight_status = Some(pf);
                    }

                    let escalation_record = self.observe_tool_slump(&mut turn, &tc.name, &mut res);
                    for hf in std::mem::take(&mut res.hot_files) {
                        TowerEngine::merge_hot_file_entry(&mut step_hot_files, hf);
                    }
                    for (source, text) in std::mem::take(&mut res.harness_notes) {
                        if !text.trim().is_empty() {
                            harness_note_blocks.push(Block::HarnessNote { source, text });
                        }
                    }

                    turn.tool_outputs.push(ToolOutputRecord {
                        call_id: tc.call_id.clone(),
                        name: tc.name.clone(),
                        output: res.output.clone(),
                        is_error: res.is_error,
                        slump_escalation: escalation_record,
                    });
                    tool_result_blocks.push(Block::ToolResult {
                        call_id: tc.call_id,
                        content: res.output,
                        is_error: res.is_error,
                        images: res.images,
                        artifact_ref: None,
                    });
                }

                // Pair unexecuted calls with results in history, without recording tool executions.
                tool_result_blocks.extend(skipped.into_iter().map(|call_id| Block::ToolResult {
                    call_id,
                    content: "NOT_STARTED: tool batch ended before this call".to_owned(),
                    is_error: true,
                    images: Vec::new(),
                    artifact_ref: None,
                }));
                self.record_tool_hot_files(step_hot_files);
                let tool_msg =
                    self.make_message(Role::Tool, tool_result_blocks, Provenance::CoreSynthetic);
                turn.messages.push(tool_msg);
                if !harness_note_blocks.is_empty() {
                    let note_msg = self.make_message(
                        Role::User,
                        harness_note_blocks,
                        Provenance::CoreSynthetic,
                    );
                    turn.messages.push(note_msg);
                }

                if turn.end_reason == Some("user_steered") {
                    turn.closed_for_steer = true;
                    turn.cancel.cancel();
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }
                if let Some(reason) = stop_reason {
                    self.finish_turn(turn, RunStatus::Failed, Some(reason));
                    return;
                }
                if self.queued_input_needs_its_own_run(&turn) {
                    // The tool results are complete; the queued input follows them in the next run.
                    turn.end_reason = Some("batch_boundary");
                    self.finish_turn(turn, RunStatus::Succeeded, None);
                    return;
                }
                if turn.steps_executed >= self.max_steps_per_turn {
                    self.finish_turn(
                        turn,
                        RunStatus::Failed,
                        Some(format!(
                            "max steps per turn ({}) exceeded",
                            self.max_steps_per_turn
                        )),
                    );
                    return;
                }

                if let Some(streak) = turn.tool_failure_streak.as_ref().filter(|_| diagnose) {
                    let target = self.tier_router.active().clone();
                    let request = self.tool_loop_diagnosis_request(&turn, &target, streak.diagnosis_prompt());
                    let store = self.store.clone().filter(|_| self.in_turn_rollover_limit.is_none());
                    self.state = SessionActorState::Running;
                    turn.phase = InFlightPhase::DiagnosingToolLoop(tokio::spawn(execute_shadow_consult(
                        Arc::clone(&self.backend), request, turn.cancel.child_token(), store, self.clock.clone(),
                    )));
                    self.active_turn = Some(turn);
                    return;
                }
                self.continue_after_tools(turn);
            }
            InFlightDone::ToolLoopDiagnosis(result) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }
                let (is_loop, hint) = match result {
                    Ok(text) => parse_tool_loop_diagnosis(&text),
                    Err(_) => (false, TOOL_LOOP_DEFAULT_HINT.to_owned()),
                };
                if is_loop {
                    self.finish_turn(turn, RunStatus::Failed, Some(format!("tool loop: diagnosis judged it a loop: {hint}")));
                    return;
                }
                if let Some(streak) = turn.tool_failure_streak.as_mut() {
                    streak.reset_after_diagnosis();
                }
                turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
                    source: "tool_loop_diagnosis".into(), text: format!("Tool-failure diagnosis (not a user instruction): {hint}"),
                }], Provenance::CoreSynthetic));
                self.continue_after_tools(turn);
            }
        }
    }

    fn continue_after_tools(&mut self, mut turn: ActiveTurn) {
        {
            {
                if let Err(error) = self.maybe_roll_over(&mut turn, false) {
                    self.finish_turn(turn, RunStatus::Failed, Some(error.to_string()));
                    return;
                }
                self.state = SessionActorState::Running;
                turn.tool_boundary = true;
                self.before_next_step(&mut turn);
                self.active_turn = Some(turn);
            }
        }
    }

    fn extract_turn_notes(&self, turn_messages: &mut [Message], rejections: &mut Vec<RejectionError>) -> Vec<LedgerNoteEntry> {
        let mut valid_seqs: BTreeSet<u64> = self.window_messages.iter().map(|m| m.seq).collect();
        for m in turn_messages.iter() { valid_seqs.insert(m.seq); }
        if let Some(store) = &self.store {
            let stored = store.read_with(|c| harness_store::part_compaction::session_seqs(c,self.session_id.as_str(),u64::MAX)).unwrap_or_default();
            valid_seqs.extend(stored);
        }
        let mut extracted_notes: Vec<LedgerNoteEntry> = Vec::new();
        for msg in turn_messages {
            if msg.role != Role::Assistant {
                continue;
            }
            let mut note_idx = 0usize;
            for blk in &msg.blocks {
                if let Block::Text { text } = blk {
                    let res = extract_notes_with_seqs(text, &self.features, &valid_seqs);
                    rejections.extend(res.diagnostics);
                    for mut tag in res.notes {
                        // 与服务端旧路径一致地规范化枚举，避免笔记使整回合事务失败。
                        // Normalize enums like the legacy server path so notes cannot abort a turn transaction.
                        if !matches!(tag.kind.as_str(),"decision"|"progress"|"constraint"|"reasoning"|"pinned_slice") {tag.kind="progress".into();}
                        if tag.status.as_deref()==Some("completed") {tag.status=Some("done".into());}
                        else if tag.status.as_deref().is_some_and(|s|!matches!(s,"todo"|"active"|"done"|"blocked"|"revoked"|"unverified_evidence")) {tag.status=None;}
                        note_idx += 1;
                        msg.extracted_notes.push(tag.clone());
                        extracted_notes.push(LedgerNoteEntry {
                            id: format!("note-{}-{note_idx}", msg.id.0),
                            kind: tag.kind,
                            task_key: tag.task_key,
                            status: tag.status,
                            content: tag.content,
                            evidence_seq: tag.evidence_seq,
                            is_pinned: false,
                        });
                    }
                }
            }
        }
        extracted_notes
    }

    // Seal completed exchanges before changing epochs so both history and the ledger
    // are available to the shared skeletal handoff and to recovery.
    fn persist_delegation_segment(&mut self, turn: &mut ActiveTurn) -> Result<(), RuntimeError> {
        self.persist_turn_segment(turn, "ckpt-delegation", None)
    }

    fn persist_turn_segment(
        &mut self,
        turn: &mut ActiveTurn,
        checkpoint_prefix: &str,
        last_canonical_input_usage: Option<HandoffInputUsage>,
    ) -> Result<(), RuntimeError> {
        let Some(store) = self.store.clone() else { return Ok(()); };
        if turn.messages.is_empty() { return Ok(()); }
        let mut messages = turn.messages.clone();
        let extracted_notes = self.extract_turn_notes(&mut messages, &mut turn.rejections);
        let engine = self.tower_engine.as_ref().expect("turn segment requires a context tower");
        let mut request = StoreTurnCommitRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            messages,
            prior_window_messages: self.window_messages.clone(),
            extracted_notes,
            checkpoint_id: CheckpointId(next_uid(checkpoint_prefix)),
            is_tx_start: false,
            has_applied_writes: turn.applied_file_changes > 0,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: self.last_cache_activity_ms,
            last_canonical_input_usage,
            tower_state: engine.state().clone(),
            context_hash: engine.snapshot_blob().blake3,
            at_ms: now_unix_ms_actor(),
        };
        let outcome = crate::rewind::persist_turn_commit(&store, &mut request)?;
        self.next_msg_seq = self.next_msg_seq.max(outcome.final_seq + 1);
        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
        apply_checkpoint_sealed(&mut self.checkpoints, &mut self.active_checkpoint,
            &mut self.tx_start_checkpoint, outcome.checkpoint);
        if let Some(engine) = self.tower_engine.as_mut() {
            for note in request.extracted_notes { engine.upsert_note(note); }
        }
        self.window_messages.extend(request.messages);
        turn.messages.clear();
        turn.events.extend(outcome.persisted_events.into_iter().map(|(_, event)| event));
        Ok(())
    }

    // API tools are paired by close_open_tool_calls before this point. A bridge owns
    // its transcript and prompts with the trailing user run, so keep its old boundary.
    fn keep_interrupted_input(&mut self, turn: &mut ActiveTurn, status: RunStatus) -> Result<(), RuntimeError> {
        let api = self.backend.input_boundary(&self.session_id, &turn.step_provider_id, &turn.run_id) == InputBoundary::Api;
        if !api {
            if status != RunStatus::Cancelled { return Ok(()); }
            turn.messages.retain(|m| m.role == Role::User && matches!(m.source, Provenance::User { .. }));
            if turn.messages.is_empty() { return Ok(()); }
        }
        if turn.deferred_job_receipts.is_some() {
            for message in &mut turn.messages {
                message.blocks.retain(|block| !matches!(block, Block::HarnessNote { source, .. } if source == "background_job"));
            }
        }
        let failed = status == RunStatus::Failed;
        let mut text = if api {
            // Earlier steps already have their own assistant messages. Only close
            // with the interrupted attempt's text, never its reasoning or tool calls.
            std::mem::take(&mut turn.interrupted_text)
        } else {
            self.backend.streamed_assistant_text(&turn.run_id).unwrap_or_else(|| turn.assistant_text.clone())
        };
        if text.is_empty() {
            text = if failed { "（上一回合失败，未完成。）" } else { "（上一回合已被取消，未完成。）" }.into();
        } else if api {
            if !turn.assistant_text.is_empty() { turn.assistant_text.push('\n'); }
            turn.assistant_text.push_str(&text);
        }
        let mut closing = self.make_message_with_id(
            Role::Assistant,
            vec![Block::Text { text }],
            Provenance::CoreSynthetic,
            Some(MessageId::new(format!("msg_{}", turn.run_id.as_str()))),
        );
        closing.complete = false;
        turn.messages.push(closing);
        if self.store.is_none() {
            self.window_messages.append(&mut turn.messages);
            return Ok(());
        }
        let prefix = if failed { "ckpt-failed" } else { "ckpt-cancelled" };
        self.persist_turn_segment(turn, prefix, self.last_canonical_input_usage)
    }

    /// 内容不同的账本条数；重复记同一句不算进展 / Distinct ledger entries; repeating a note is not progress.
    fn distinct_note_count(&self) -> u64 {
        if self.in_turn_rollover_limit.is_none() { return 0; }
        self.store.as_ref().and_then(|store| store.read_with(|c| Ok(c.query_row(
            "SELECT COUNT(*) FROM (SELECT DISTINCT task_key,status,evidence_seq,content FROM ledger_note WHERE session_id=?1)",
            [self.session_id.as_str()], |row| row.get::<_, u64>(0))?)).ok()).unwrap_or(0)
    }

    /// 回合检查点的原生锚点由宿主写进封口事件，内存条目可能没有 / The host records anchors in the sealed event; live entries may lack them.
    fn checkpoint_anchor(&self, cp: &CheckpointEntry) -> Option<String> {
        match self.store.as_ref() {
            Some(store) => crate::rewind::sealed_checkpoint_native_ref(
                store, self.session_id.as_str(), cp.checkpoint_id.as_str(),
            ).map(|(anchor, _)| anchor),
            None => cp.backend_checkpoint_ref.clone(),
        }
    }

    /// A handoff starts a native transcript; it is not itself an assistant message we can rewind to.
    /// For automatic squash only, keep the prefix through the first anchored completed turn in
    /// that window. Never substitute a cut from another epoch or the turn we are about to squash.
    fn automatic_squash_basis(&self, needs_native_anchor: bool) -> Option<&CheckpointEntry> {
        let boundary = self.tx_start_checkpoint.as_ref()?;
        if needs_native_anchor && boundary.checkpoint_id.as_str().starts_with("ckpt-handoff-") {
            if let Some(tip) = self.active_checkpoint.as_ref().filter(|cp| cp.epoch_no == boundary.epoch_no) {
                if let Some(first) = self.checkpoints.iter().find(|cp| {
                    cp.epoch_no == boundary.epoch_no && cp.through_seq > boundary.through_seq
                        && cp.through_seq < tip.through_seq && cp.checkpoint_id.as_str().starts_with("ckpt-turn-")
                        && cp.backend_checkpoint_ref.as_deref().is_some_and(|s| !s.trim().is_empty())
                }) {
                    return Some(first);
                }
            }
        }
        Some(boundary)
    }

    fn maybe_roll_over(&mut self, turn: &mut ActiveTurn, has_notes: bool) -> Result<bool, RuntimeError> {
        let limit = self.in_turn_rollover_limit;
        // The completed step owns the usage sample, even when an effort tool
        // has already changed the router's target for the next step.
        let provider = &turn.step_provider_id;
        if self.is_claude_window(provider) { return Ok(false); }
        let Some(engine) = self.tower_engine.as_ref() else { return Ok(false); };
        if limit.is_none() && (!engine.config().auto_handoff_on_force || turn.cancel.is_cancelled()
            // Capability, not a kind list: only routes where the actor owns the tool loop (Api)
            // can be cut mid-turn; agy native (NextTurn) and Claude bridges cannot.
            || self.backend.input_boundary(&self.session_id, provider, &turn.run_id) != InputBoundary::Api) {
            return Ok(false);
        }
        let caps = self.backend.capabilities_for(provider);
        let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
        let input = if sample > 0 { sample } else {
            turn.last_usage.as_ref().map(|u| compute_handoff_input_usage(u).total_input_tokens)
                .or_else(|| turn.estimated_prepared_input_tokens()).unwrap_or(0)
        };
        let decision = engine.evaluate_handoff(input, &self.features, &caps, None);
        let reason = match decision.action {
            HandoffAction::ForceHandoff { reason } => reason,
            HandoffAction::MicroWindowRebuild => HandoffReason::AgyMicroWindow,
            HandoffAction::Urge if has_notes && limit.is_some_and(|n| turn.rollovers < n) => HandoffReason::UrgeThreshold,
            _ => return Ok(false),
        };
        if let Some(limit) = limit {
            self.persist_delegation_segment(turn)?;
            let notes = self.distinct_note_count();
            let progressed = turn.applied_file_changes > turn.window_start_changes || notes > turn.window_start_notes;
            let stalled = if progressed { 0 } else { turn.stalled_windows + 1 };
            if turn.rollovers >= limit || stalled >= crate::rollover::ROLLOVER_STALL_WINDOWS {
                // 主动换窗可以不换；只有强制线才中断 / A voluntary switch is skipped; only the force line interrupts.
                if matches!(reason, HandoffReason::UrgeThreshold) { return Ok(false); }
                return Err(RuntimeError::InvalidArgument(crate::rollover::rollover_pause_message(turn.rollovers, limit)));
            }
            turn.stalled_windows = stalled;
            turn.window_start_changes = turn.applied_file_changes;
            turn.window_start_notes = notes;
        } else if self.store.is_some() {
            self.persist_turn_segment(turn, "ckpt-api-step", None)?;
        } else {
            self.window_messages.append(&mut turn.messages);
        }
        let engine = self.tower_engine.as_mut().expect("checked above");
        let handoff = if let Some(store) = &self.store {
            let outcome = crate::rewind::execute_store_api_delegation_handoff(store, &self.session_id,
                engine, &self.features, &self.window_messages, reason, self.last_file_change_cut)?;
            turn.events.extend(outcome.persisted_events.into_iter().map(|(_, event)| event));
            apply_checkpoint_sealed(&mut self.checkpoints, &mut self.active_checkpoint,
                &mut self.tx_start_checkpoint, outcome.sealed_checkpoint);
            outcome.handoff
        } else {
            engine.execute_api_delegation_handoff(&self.features, &self.window_messages, reason)
        };
        turn.rollovers += 1;
        turn.note_only_without_rollover = false;
        self.window_messages = handoff.retained_messages;
        self.tx_start_checkpoint = None;
        self.exploration_basis_checkpoint = None;
        self.cumulative_tx_exploration_tokens = 0;
        self.cumulative_tx_thinking_tokens = 0;
        self.invalidate_cache("context_changed");
        turn.context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        turn.prepared_input_estimate = None;
        turn.last_assembled = None;
        self.last_assembled = None;
        self.last_cache_activity_ms = None;
        self.last_canonical_input_usage = None;
        self.estimated_window_tokens = 0;
        self.window_usage_source = WindowUsageSource::LocalEstimated;
        turn.last_usage = None;
        self.tier_router.notify_all_context_compacted();
        self.hot_cache_preserved = false;
        Ok(true)
    }

    fn set_auto_slump_protection(&mut self,n:u8) {
        self.auto_slump_protection=n;
        if let Some(store)=&self.store {let key=format!("auto_slump_protection:{}",self.session_id.as_str());let value=n.to_string();let _=store.write_with(move|tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(key,value))?;Ok(())});}
    }
    fn set_pending_slump(&mut self, pending: bool) {
        if pending {self.set_auto_slump_protection(self.backend.auto_thresholds().2);}
        self.pending_slump = pending;
        if let Some(store) = &self.store {
            let key = format!("pending_slump:{}", self.session_id.as_str());
            let result = store.write_with(move |tx,_| {
                if pending { tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES (?1,'true')",[key])?; }
                else { tx.execute("DELETE FROM meta WHERE key=?1",[key])?; }
                Ok(())
            });
            if let Err(error) = result { eprintln!("persist pending slump failed: {error}"); }
        }
    }

    /// 将工具执行产生的热文件变更合并到在线工作集并单事务落盘（不触发 Layer 3 重建，保持回合内前缀稳定）。
    /// Merge tool-produced hot-file entries into online state and persist in one tx without rebuilding Layer 3.
    fn record_tool_hot_files(&mut self, files: Vec<HotFileEntry>) {
        if files.is_empty() {
            return;
        }
        let Some(engine) = self.tower_engine.as_mut() else {
            return;
        };
        let touch_seq = self.next_msg_seq.max(1);
        let mut working_engine = engine.clone();
        let mut merged_batch: Vec<HotFileEntry> = Vec::new();
        for mut file in files {
            if file.last_touched_seq == 0 {
                file.last_touched_seq = touch_seq;
            }
            let merged = TowerEngine::merge_hot_file_entry(
                &mut working_engine.state_mut().hot_files,
                file,
            );
            TowerEngine::apply_hot_file_event(&mut merged_batch, merged);
        }
        if let Some(store) = self.store.as_ref() {
            match execute_store_upsert_hot_files(store, &self.session_id, &merged_batch) {
                Ok(_) => *engine = working_engine,
                Err(err) => eprintln!("persist tool hot files failed: {err}"),
            }
        } else {
            *engine = working_engine;
        }
    }

    fn observe_tool_slump(&mut self, turn: &mut ActiveTurn, name: &str, res: &mut ToolExecResult) -> Option<SlumpEscalation> {
        if res.is_behavior_soft_reject() { return None; }
        if self.features.anti_slump_mode == harness_types::features::AntiSlumpMode::Subagent { return None; }
                    let mut escalation_record = None;
                    // 逐条重放内部结果，经典工具仍走原判定。/ Replay inner outcomes; preserve classic tool rules.
                    let outcomes = if res.slump_outcomes.is_empty() {
                        if let Some(sig) = res.slump_signal.take() {
                            vec![Some(sig)]
                        } else if !res.is_error
                            && (SlumpGuard::is_tracked_tool(name)
                                || res.tracked_op_succeeded
                                || res.applied_file_changes > 0)
                        {
                            vec![None]
                        } else {
                            Vec::new()
                        }
                    } else {
                        std::mem::take(&mut res.slump_outcomes)
                    };
                    for outcome in outcomes {
                        let Some(sig) = outcome else {
                            self.slump_guard.record_tracked_success();
                            continue;
                        };
                        let active_tier = self.tier_router.active().tier;
                        if let Some(esc) =
                            self.slump_guard
                                .observe_failure(&self.features, active_tier, sig)
                        {
                            if !self.pending_slump {
                                self.set_pending_slump(true);
                                turn.events.push(PersistentEvent::ProviderWarning { code:"SLUMP_GUARD_QUEUED".into(), message:"连续工具失败：已安排下一完整回合使用 med，本回合保持原模型 / Consecutive failures; med scheduled for the next complete turn".into() });
                            }
                            res.output = SlumpGuard::inject_header(&esc.header, &res.output);
                            turn.rejections.push(esc.rejection.clone());
                            turn.slump_escalations.push(esc.clone());
                            escalation_record = Some(esc);
                        }
                    }
        escalation_record
    }

    /// Prepare a safety retry. The caller must discard the blocked output before launching the next step.
    /// `bridge_error`: the block surfaced as a transport error of the Claude bridge, whose classifier judges the whole
    /// native window, so the retry first moves to a fresh native window (the manual window-switch path).
    /// Otherwise (API refusal / content_filter) the blocked step is simply dropped from the next request.
    /// Continue the current turn, never restart it: completed tools stay in the API history or bridge ledger.
    fn safety_retry_or_stop(&mut self, turn: &mut ActiveTurn, bridge_error: bool) -> bool {
        let stop = |turn: &mut ActiveTurn, code: &str, message: String| {
            turn.events.push(PersistentEvent::ProviderWarning { code: code.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: code.into(), message });
        };
        if self.safety_window_switched {
            stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "新窗口仍被拦截，已停止；建议检查任务内容或开新会话 / Still blocked in the new window; stopped. Review the task or start a new session".into());
            return false;
        }
        if !self.auto_retry_safety_block || turn.cancel.is_cancelled() || !self.pending_turns.is_empty() {
            stop(turn, "SAFETY_BLOCK_STOPPED", "回复被拦截，未自动重试。".into());
            return false;
        }
        if turn.safety_retries < MAX_SAFETY_RETRIES {
            let k = turn.safety_retries + 1;
            if bridge_error {
                let can_switch = self.features.enable_claude_in_turn_handoff && self.features.enable_skeletal_handoff
                    && self.tower_engine.is_some() && self.store.is_some();
                if !can_switch || !self.backend.arm_safety_window_switch(&self.session_id) {
                    stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, "回复被安全分类器拦截，且当前无法切换新窗口，已停止自动重试 / Reply blocked by the safety classifier and a new window is unavailable; automatic retry stopped".into());
                    return false;
                }
                self.safety_switch_pending = true;
            }
            turn.safety_retries = k;
            self.safety_retry_count = k;
            let (notice, message) = if bridge_error {
                (SAFETY_BLOCK_NOTICE_WINDOW, format!("回复被安全分类器拦截，已切换新窗口后重试（第 {k} 次） / Reply blocked by the safety classifier; retrying in a new window (attempt {k})"))
            } else {
                (SAFETY_BLOCK_NOTICE_API, format!("回复被安全分类器拦截，已丢弃被拦步骤并重试（第 {k} 次） / Reply blocked by the safety classifier; blocked step dropped, retrying (attempt {k})"))
            };
            turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
                source: "safety_block".into(), text: notice.into(),
            }], Provenance::CoreSynthetic));
            turn.events.push(PersistentEvent::ProviderWarning { code: SAFETY_RETRY_CODE.into(), message: message.clone() });
            turn.warnings.push(EphemeralNotification::ServerWarning { code: SAFETY_RETRY_CODE.into(), message });
            return true;
        }
        let n = turn.safety_retries + 1;
        stop(turn, SAFETY_RETRY_EXHAUSTED_CODE, format!("连续被拦截 {n} 次，已停止自动重试 / Blocked {n} times in a row; automatic retry stopped"));
        false
    }

    fn finish_native_blocker(&mut self, mut turn: ActiveTurn, (source, text, reason): (&'static str, String, String)) {
        turn.messages.push(self.make_message(Role::User, vec![Block::HarnessNote {
            source: source.into(), text,
        }], Provenance::CoreSynthetic));
        self.finish_turn(turn, RunStatus::Failed, Some(reason));
    }

    fn continue_after_step_output(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        let mut blocker = None;
        let mut step_hot_files: Vec<HotFileEntry> = Vec::new();
        let completed = self.backend.take_completed_tools(&self.session_id);
        for (call, name, mut res) in completed {
            if blocker.is_none() { blocker = res.reported_stop(); }
            self.archive_tool_images(&mut turn,call,&name,&res);
            turn.applied_file_changes += res.applied_file_changes;
            turn.explicit_squash_requested |= res.squash_requested;
            if let Some(status) = res.preflight_status { turn.preflight_status = Some(status); }
            for hf in std::mem::take(&mut res.hot_files) {
                TowerEngine::merge_hot_file_entry(&mut step_hot_files, hf);
            }
            self.observe_tool_slump(&mut turn, &name, &mut res);
        }
        self.record_tool_hot_files(step_hot_files);
        let (assistant_len_before, reasoning_len_before) = (turn.assistant_text.len(), turn.reasoning_text.len());
        if !output.reasoning_text.is_empty() {
            if !turn.reasoning_text.is_empty() {
                turn.reasoning_text.push('\n');
            }
            turn.reasoning_text.push_str(&output.reasoning_text);
        }
        if !output.text.is_empty() {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&output.text);
        }

        if let Some(stop) = blocker {
            self.finish_native_blocker(turn, stop);
            return;
        }

        if output.safety_blocked {
            // Never dispatch this step's calls, even when retrying is disabled or exhausted.
            if self.safety_retry_or_stop(&mut turn, false) {
                turn.assistant_text.truncate(assistant_len_before);
                turn.reasoning_text.truncate(reasoning_len_before);
                self.backend.discard_step_output(&turn.run_id, &output.text, &output.reasoning_text);
                self.before_next_step(&mut turn);
                self.active_turn = Some(turn);
                return;
            }
            self.finish_turn(turn, RunStatus::Failed, Some("safety_block: 回复被拦截".into()));
            return;
        }
        if output.tool_calls.is_empty() {
            if let Some(reason) = output.truncated.clone() {
                if self.auto_continue_on_truncation && turn.auto_continues < MAX_AUTO_CONTINUES
                    && !output.text.is_empty() && !turn.cancel.is_cancelled() && self.pending_turns.is_empty()
                {
                    turn.auto_continues += 1;
                    let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                    let mut assistant_msg = self.make_message(
                        Role::Assistant,
                        vec![Block::Text { text: output.text.clone() }],
                        Provenance::Model { provider_id: active.provider_id, model_id: active.model_id, tier: active.tier },
                    );
                    assistant_msg.native_items = output.native_items.clone();
                    turn.messages.push(assistant_msg);
                    turn.messages.push(self.make_message(Role::User, vec![Block::Text {
                        text: "上一条回复因输出长度上限被截断，请从中断处继续，不要重复已写内容。".into(),
                    }], Provenance::CoreSynthetic));
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                    return;
                }
                turn.truncation = Some(reason);
            } else {
                turn.truncation = None;
            }
            if output.batch_boundary_end { turn.end_reason = Some("batch_boundary"); }
            let (has_notes, note_only) = if self.in_turn_rollover_limit.is_some() {
                let notes = extract_notes_with_seqs(&output.text, &self.features, &BTreeSet::new());
                let has_notes = !notes.notes.is_empty();
                (has_notes, has_notes && notes.cleaned_text.trim().is_empty())
            } else {
                (false, false)
            };
            let early_stop = !output.batch_boundary_end && self.in_turn_rollover_limit.is_none() && self.backend.early_stop_enabled();
            let context = EarlyStopContext {
                session_id: self.session_id.clone(), run_id: turn.run_id.clone(),
                step_id: StepId(format!("{}-step-{}", turn.run_id.0, turn.steps_executed)),
                user_input: turn.request.user_input.clone(), final_text: output.text.clone(),
            };
            if (self.tower_engine.is_some() || early_stop)
                && (!output.text.is_empty() || !output.reasoning_text.is_empty())
            {
                let mut blocks = Vec::new();
                if !output.reasoning_text.is_empty() {
                    blocks.push(Block::Reasoning {
                        text: output.reasoning_text,
                        signature: None,
                    });
                }
                if !output.text.is_empty() {
                    blocks.push(Block::Text { text: output.text });
                }
                let active = turn.last_executed_target.as_ref().expect("executed target").clone();
                let mut assistant_msg = self.make_message(
                    Role::Assistant,
                    blocks,
                    Provenance::Model {
                        provider_id: active.provider_id,
                        model_id: active.model_id,
                        tier: active.tier,
                    },
                );
                assistant_msg.native_items = output.native_items;
                turn.messages.push(assistant_msg);
            }
            // Notes on a no-tool response can mark a rollover even when the model also wrote prose.
            // A report without notes is terminal regardless of context usage.
            if has_notes {
                let rolled_over = match self.maybe_roll_over(&mut turn, true) {
                    Ok(rolled_over) => rolled_over,
                    Err(error) => {
                        self.finish_turn(turn, RunStatus::Failed, Some(error.to_string()));
                        return;
                    }
                };
                if rolled_over || note_only {
                    if !rolled_over && turn.note_only_without_rollover {
                        self.finish_turn(turn, RunStatus::Failed, Some(
                            "子代理连续两次只记录笔记，任务未完成，已交回主代理".into(),
                        ));
                        return;
                    }
                    turn.note_only_without_rollover = !rolled_over;
                    // End on a user message, including in the newly activated window.
                    turn.messages.push(self.make_message(Role::User, vec![Block::Text {
                        text: "请继续原任务；任务未完成时继续用工具执行，不要写交接稿。完成后给出不含笔记的公开报告。".into(),
                    }], Provenance::CoreSynthetic));
                    self.before_next_step(&mut turn);
                    self.active_turn = Some(turn);
                    return;
                }
            }
            turn.final_assistant_text = context.final_text[output.final_window_text_start..].to_owned();
            if early_stop {
                let blocked = if turn.early_stop_resumed { Some("resume_limit") }
                    else if !output.finished_normally { Some("non_normal_finish") }
                    else if context.final_text.trim().is_empty() { Some("empty_text") }
                    else if !harness_types::early_stop::has_continuation_signal(&context.final_text) { Some("no_continuation_structure") }
                    else if !self.pending_turns.is_empty() { Some("user_interrupted") }
                    else if turn.steps_executed >= self.max_steps_per_turn { Some("step_limit") }
                    else { None };
                if let Some(reason) = blocked {
                    self.backend.record_early_stop(&context, &EarlyStopDecision::unavailable(reason), false, reason);
                } else {
                    let backend = Arc::clone(&self.backend);
                    let cancel = turn.cancel.child_token();
                    turn.phase = InFlightPhase::DecidingEarlyStop(tokio::spawn(async move {
                        let started = std::time::Instant::now();
                        let mut decision = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => EarlyStopDecision::unavailable("cancelled"),
                            result = tokio::time::timeout(Duration::from_secs(10), backend.decide_early_stop(context.clone())) =>
                                result.unwrap_or_else(|_| EarlyStopDecision::unavailable("decision_timeout")),
                        };
                        decision.duration_ms = started.elapsed().as_millis() as u64;
                        (context, decision)
                    }));
                    self.active_turn = Some(turn);
                    return;
                }
            }
            self.finish_turn(turn, RunStatus::Succeeded, None);
            return;
        }

        turn.note_only_without_rollover = false;
        let mut blocks = Vec::new();
        if !output.reasoning_text.is_empty() {
            blocks.push(Block::Reasoning {
                text: output.reasoning_text,
                signature: None,
            });
        }
        if !output.text.is_empty() {
            blocks.push(Block::Text { text: output.text });
        }
        for tc in &output.tool_calls {
            blocks.push(Block::ToolUse {
                call_id: tc.call_id.clone(),
                name: tc.name.clone(),
                input: tc.input.clone(),
                rationale: None,
            });
        }
        let active = turn.last_executed_target.as_ref().expect("executed target").clone();
        let mut assistant_msg = self.make_message(
            Role::Assistant,
            blocks,
            Provenance::Model {
                provider_id: active.provider_id,
                model_id: active.model_id,
                tier: active.tier,
            },
        );
        assistant_msg.native_items = output.native_items;
        turn.messages.push(assistant_msg);

        if turn.steps_executed >= self.max_steps_per_turn {
            self.finish_turn(
                turn,
                RunStatus::Failed,
                Some(format!(
                    "max steps per turn ({}) exceeded",
                    self.max_steps_per_turn
                )),
            );
            return;
        }

        // 分离 effort 控制调用与普通工具调用；将整批交给工具执行任务。
        self.state = SessionActorState::WaitingGate;
        let tools_runner = Arc::clone(&self.tools);
        let cancel = turn.cancel.child_token();
        let calls = output.tool_calls;
        let is_delegation = self.in_turn_rollover_limit.is_some();
        let run_id = turn.run_id.clone();
        let control = turn.input_control.clone();
        let mut streak = turn.tool_failure_streak.take();
        let handle = tokio::spawn(async move {
            let mut executed = Vec::with_capacity(calls.len());
            let mut calls = calls.into_iter();
            while let Some(tc) = calls.next() {
                if cancel.is_cancelled() {
                    break;
                }
                if control.admit(|| ()).is_none() {
                    let result = ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("NOT_STARTED: user steered before admission") };
                    executed.push((tc, result));
                    continue;
                }
                if tc.name == "effort" && !is_delegation {
                    // A routing command is applied by the actor, not by this tool loop.
                    streak = None;
                    executed.push((tc, ToolExecResult::ok_readonly("__DEFER_EFFORT_TO_ACTOR__")));
                } else {
                    // Each call runs in its own task so a panic is attributed to that call only.
                    let mut inner = AbortOnDrop(tokio::spawn({
                        let runner = Arc::clone(&tools_runner);
                        let (run_id, call_id, name, input) = (run_id.clone(), tc.call_id.clone(), tc.name.clone(), tc.input.clone());
                        let (token, control) = (cancel.child_token(), control.clone());
                        async move { runner.execute_in_turn_controlled(&run_id, call_id, name, input, token, control).await }
                    }));
                    let mut panicked = None;
                    let mut res = match (&mut inner.0).await {
                        Ok(res) => res,
                        Err(error) if error.is_panic() => {
                            let panic = error.into_panic();
                            let detail = panic.downcast_ref::<&str>().map(|s| (*s).to_owned())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "non-string panic payload".into());
                            let message = format!("tool {} panicked: {detail}", tc.name);
                            panicked = Some(format!("tool task panicked: {message}"));
                            ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(format!("TOOL_PANICKED: {message}")) }
                        }
                        Err(error) => ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(format!("TOOL_ABORTED: {error}")) },
                    };
                    let mut stop_reason = panicked.or_else(|| res.reported_stop().map(|(_, _, reason)| reason));
                    let mut diagnose = false;
                    if stop_reason.is_none() {
                        match ToolFailureStreak::observe(&mut streak, &tc, &res) {
                            StreakAction::Continue => {}
                            StreakAction::Nudge => res.harness_notes.push(("tool_loop_nudge".into(), TOOL_LOOP_NUDGE.into())),
                            StreakAction::Diagnose => diagnose = true,
                            StreakAction::Stop(reason) => stop_reason = Some(reason),
                        }
                    }
                    executed.push((tc, res));
                    if stop_reason.is_some() || diagnose {
                        return ToolBatch { executed, skipped: calls.map(|tc| tc.call_id).collect(), streak, stop_reason, diagnose };
                    }
                }
            }
            ToolBatch { executed, skipped: Vec::new(), streak, stop_reason: None, diagnose: false }
        });
        turn.phase = InFlightPhase::RunningTools(handle);
        self.active_turn = Some(turn);
    }

    fn apply_effort_tool_call(&mut self, turn: &mut ActiveTurn, input: &Value) -> (String, bool) {
        match parse_effort_selector(input) {
            Ok(selector) => {
                self.include_discovered_model(&selector);
                let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
                match self
                    .tier_router
                    .apply_override(selector, &caps, self.estimated_window_tokens)
                {
                    Ok(outcome) => {
                        self.next_step_routing_mode = outcome.routing_mode;
                        if outcome.previous != outcome.active {
                            turn.events.push(outcome.event.clone());
                            self.tools.on_turn_context(
                                turn.request.user_input.clone(),
                                outcome.active.tier,
                            );
                        }
                        let msg = json!({
                            "ok": true,
                            "active_tier": outcome.active.tier,
                            "active_model": outcome.active.alias.as_deref().unwrap_or(&outcome.active.model_id),
                            "active_thinking": outcome.active.thinking,
                            "duration": outcome.duration,
                            "routing_mode": outcome.routing_mode,
                        })
                        .to_string();
                        turn.shadowed_target = None;
                        turn.override_outcomes.push(outcome);
                        (msg, false)
                    }
                    Err(rej) => {
                        turn.rejections.push(rej.clone());
                        (
                            serde_json::to_string(&rej).unwrap_or_else(|_| rej.to_string()),
                            true,
                        )
                    }
                }
            }
            Err(err_msg) => (err_msg, true),
        }
    }

    fn finish_turn(&mut self, mut turn: ActiveTurn, status: RunStatus, error: Option<String>) {
        if status != RunStatus::Succeeded {
            // 例如超出步数上限：助手的 tool_use 已入列但工具从未执行。
            self.close_open_tool_calls(&mut turn, Vec::new(), "turn ended before tool results");
        }
        if let Some(gate) = &self.behavior_gate {
            gate.lock().expect("behavior gate").finish_model_turn(self.session_id.as_str());
        }
        turn.input_control.hard_stop(); // Retire this native lease even if the next run changes providers.
        if std::mem::take(&mut self.job_wake_deferred) { self.job_wake.notify_one(); }
        // A job notice that directly follows this run continues its work, so it keeps the tier or
        // model the user chose for this turn only.
        if let Some(selector) = turn.request.override_selector.as_ref().filter(|selector| selector.duration == OverrideDuration::Turn) {
            if let Some(next) = self.pending_turns.front_mut().filter(|next| next.request.job_notification_meta.is_some()
                && !next.steers() && next.request.override_selector.is_none()) {
                next.request.override_selector = Some(selector.clone());
            }
        }
        // 回合结束前的有效目标（用于核对借调确实发生过）/ Effective target before Idle revert.
        let end_active = self.tier_router.active().clone();

        // 铁律：无论成功、报错还是取消，回合结束必须归还临时借调档位！
        // Invariant: ALWAYS revert Turn/Once overrides at turn end (Succeeded, Failed, or Cancelled).
        let revert = self.tier_router.on_turn_finished();
        self.next_step_routing_mode = RoutingMode::InPlace;

        let effective_target = turn.last_executed_target.take().unwrap_or(end_active);
        let reverted_to_baseline = revert.reverted || turn.reverted_in_turn;
        let reverted_tier_name = if revert.reverted {
            Some(format!("{:?}", revert.to.tier).to_lowercase())
        } else if turn.reverted_in_turn {
            turn.reverted_tier_name.take()
        } else {
            None
        };
        if let Some(ev) = revert.event {
            turn.events.push(ev);
        }

        let post_turn_target = self.tier_router.active().clone();
        let baseline_target = self.tier_router.baseline().clone();

        // 只读探查保护与空闲边界 Squash 裁决；非 Succeeded 回合不触发只读拒绝对话，也不 Squash。
        let squash_decision = if status == RunStatus::Succeeded && turn.end_reason.is_none() {
            // Automatic compression belongs to the window controller. Explicit
            // transaction cuts remain available; without a tower, keep legacy squash.
            let mut features = self.features.clone();
            if !turn.explicit_squash_requested && features.enable_skeletal_handoff
                && self.tower_engine.as_ref().is_some_and(|t| t.config().auto_handoff_on_force)
            {
                features.enable_rewind_squash = false;
            }
            evaluate_idle_squash_policy(&IdleSquashContext {
                features,
                capabilities: self.backend.capabilities_for(&self.tier_router.active().provider_id),
                has_tx_start_checkpoint: turn.request.has_tx_start_checkpoint,
                applied_file_changes: turn.applied_file_changes,
                explicit_squash_requested: turn.explicit_squash_requested,
                preflight_status: turn.preflight_status,
            })
        } else {
            SquashDecision::Skip {
                reason: SquashSkipReason::TurnNotSucceeded,
                keep_hot_cache: true,
                rejection: None,
            }
        };

        if let SquashDecision::Skip {
            rejection: Some(ref rej),
            ..
        } = squash_decision
        {
            turn.rejections.push(rej.clone());
        }

        let squash_triggered = squash_decision.should_squash();
        // Eligibility is not a rewrite: keep the cache baseline and any pending
        // validation until a squash actually changes the active window.
        let mut hot_cache_preserved = true;
        self.completed_turns += 1;

        let mut squash_outcome: Option<SquashOutcome> = None;
        let mut handoff_decision: Option<HandoffDecision> = None;

        let is_empty_response = status == RunStatus::Succeeded
            && turn.assistant_text.trim().is_empty()
            && turn.tool_outputs.is_empty();
        let wrap = |request: &TurnRequest| !request.job_notification_ids.is_empty()
            && request.job_notification_meta.as_ref().is_some_and(|m| m["kind"] == "quota.wrap");
        // A wrap can finish as a notification run, or close the original CLI
        // run at its next native boundary. Do not infer it from model prose,
        // a percentage warning, a weekly reminder, or an unrelated old wait.
        let boundary_wrap = matches!(turn.end_reason, Some("batch_boundary" | "user_steered"))
            .then(|| self.pending_turns.front()).flatten()
            .filter(|pending| wrap(&pending.request))
            .and_then(|pending| pending.request.job_notification_meta.as_ref());
        let own_wrap = turn.request.job_notification_meta.as_ref().filter(|_| wrap(&turn.request));
        let paused = (status == RunStatus::Succeeded ||
            (status == RunStatus::Cancelled && boundary_wrap.is_some() && turn.end_reason == Some("user_steered")))
            && self.backend.quota_pause_confirmed(&self.session_id, &turn.run_id,
                &effective_target, boundary_wrap.or(own_wrap));
        let finish_reason = if paused { Some(RUN_FINISHED_REASON_QUOTA_PAUSED) } else { turn.end_reason };
        let finish_reason = finish_reason.map(str::to_owned).unwrap_or_else(|| match status {
            RunStatus::Succeeded if is_empty_response => {
                RUN_FINISHED_REASON_EMPTY_RESPONSE.to_string()
            }
            RunStatus::Succeeded if turn.truncation.is_some() => RUN_FINISHED_REASON_TRUNCATED.to_string(),
            RunStatus::Succeeded => RUN_FINISHED_REASON_SUCCEEDED.to_string(),
            RunStatus::Cancelled => error
                .clone()
                .unwrap_or_else(|| RUN_FINISHED_REASON_CANCELLED.to_string()),
            RunStatus::Failed | RunStatus::Uncertain => error
                .clone()
                .unwrap_or_else(|| RUN_FINISHED_REASON_FAILED.to_string()),
        });

        let pending_input_ids = self
            .pending_turns
            .iter()
            .map(|q| q.input_id.clone())
            .collect();
        let mut terminal = PersistentEvent::RunFinished {
            run_id: turn.run_id.clone(),
            status,
            reason: finish_reason,
            pending_input_ids,
            reverted_to_baseline_tier: reverted_tier_name,
            usage: None,
            truncation: if status == RunStatus::Succeeded { turn.truncation.clone() } else { None },
        };
        if error.as_deref().is_some_and(|reason| reason.starts_with(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)) {
            // The model confirmed the block: later non-user turns of this session must not auto-retry.
            self.safety_retry_count = MAX_SAFETY_RETRIES;
        }
        let reported_blocker = status == RunStatus::Failed
            && error.as_deref().is_some_and(|reason| reason.starts_with(RUN_FINISHED_REASON_BLOCKER_PREFIX) || reason.starts_with(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX));
        let notification_turn = !turn.request.job_notification_ids.is_empty();
        let lead_member_wake = self.is_lead_member_wake(&turn.request);
        let pause_job_wakes = notification_turn && (status == RunStatus::Uncertain
            || (status == RunStatus::Failed && turn.provider_failed && !turn.quota_recovery_scheduled)
            || (lead_member_wake && status != RunStatus::Succeeded));
        // A member wake uses the atomic notification checkpoint below even on
        // failure. It persists completed tool actions without the unprocessed notice.
        if self.in_turn_rollover_limit.is_some() && !lead_member_wake && status != RunStatus::Succeeded {
            if let Err(error) = self.persist_delegation_segment(&mut turn) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(), message: error.to_string(),
                });
            }
        }
        if notification_turn && (self.store.is_none() || self.tower_engine.is_none()) {
            self.state = SessionActorState::Closed;
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::Store("notification checkpoint requires a store and context tower".into())));
            }
            return;
        }
        if (status == RunStatus::Succeeded || notification_turn || turn.closed_for_steer
            || (reported_blocker && self.in_turn_rollover_limit.is_none())) && self.tower_engine.is_some() {
            let mut turn_messages = std::mem::take(&mut turn.messages);
            if pause_job_wakes || (notification_turn && turn.quota_recovery_scheduled) {
                // Keep the timeline card, but do not carry its failed prompt in model history.
                turn_messages.retain(|message| !message.native_items.iter().any(|item| item.kind == "job_notification"));
            }
            // 最终助手消息与流式活块共享 ID / Final assistant and live block share an ID.
            if let Some(message) = turn_messages.iter_mut().rev().find(|m|m.role == Role::Assistant) {
                message.id = MessageId::new(format!("msg_{}",turn.run_id.as_str()));
            }
            let extracted_notes = self.extract_turn_notes(&mut turn_messages, &mut turn.rejections);

            let turn_exploration_tokens: u64 = turn_messages
                .iter()
                .map(|m| {
                    m.blocks
                        .iter()
                        .map(|b| match b {
                            Block::ToolResult { content, .. } => estimate_tokens(content),
                            Block::ToolUse { input, .. } => estimate_tokens(&input.to_string()),
                            _ => 0,
                        })
                        .sum::<u64>()
                })
                .sum();
            let turn_thinking_tokens = turn
                .last_usage
                .as_ref()
                .and_then(|u| u.reasoning_tokens)
                .unwrap_or_else(|| estimate_tokens(&turn.reasoning_text));
            self.cumulative_tx_exploration_tokens = self
                .cumulative_tx_exploration_tokens
                .saturating_add(turn_exploration_tokens);
            self.cumulative_tx_thinking_tokens = self
                .cumulative_tx_thinking_tokens
                .saturating_add(turn_thinking_tokens);

            // 桥接的回合用量是多次请求的累加（失败时只剩本地估算），窗口占用以单请求快照为准。
            // Bridge turn usage sums every request; the single-request snapshot is the real window occupancy.
            let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
            let canonical = turn.last_usage.as_ref().map(compute_handoff_input_usage)
                .filter(|usage| usage.total_input_tokens > 0);
            if let Some(tokens) = (sample > 0).then_some(sample).or(canonical.map(|u| u.total_input_tokens)) {
                if status == RunStatus::Succeeded || self.can_keep_interrupted_sample(tokens) {
                    if sample > 0 {
                        self.apply_context_sample(sample);
                    } else {
                        self.last_canonical_input_usage = canonical;
                        self.estimated_window_tokens = tokens;
                        self.window_usage_source = WindowUsageSource::ReportedCanonical;
                    }
                }
            } else if status == RunStatus::Succeeded || self.last_canonical_input_usage.is_none() {
                self.last_canonical_input_usage = None;
                self.estimated_window_tokens = turn.estimated_prepared_input_tokens()
                    .unwrap_or_else(|| estimate_local_window_tokens(self.tower_engine.as_ref(), &turn_messages));
                self.window_usage_source = WindowUsageSource::LocalEstimated;
            }

            // 探查累计跨阈值时绑定“探查开始前”最近的封口检查点作为 tx-start。
            if self.tx_start_checkpoint.is_none()
                && self.exploration_basis_checkpoint.is_none()
                && (turn_exploration_tokens > 0 || turn_thinking_tokens > 0)
            {
                // A cancellation still seals the window, but without a backend anchor
                // it cannot replace the last eligible transaction boundary.
                // API sessions have no anchors and must keep the cancelled input before the boundary.
                let anchored = self.active_checkpoint.as_ref().is_some_and(|active| {
                    self.checkpoints.iter().any(|cp| {
                        cp.epoch_no == active.epoch_no && cp.backend_checkpoint_ref.is_some()
                    })
                });
                let eligible = |cp: &CheckpointEntry| {
                    !anchored
                        || !cp.checkpoint_id.as_str().starts_with("ckpt-cancelled-")
                        || cp.backend_checkpoint_ref.is_some()
                };
                self.exploration_basis_checkpoint = self.active_checkpoint.as_ref().and_then(|active| {
                    if eligible(active) { return Some(active.clone()); }
                    self.checkpoints.iter().rev().find(|cp| {
                        cp.epoch_no == active.epoch_no && cp.through_seq < active.through_seq && eligible(cp)
                    }).cloned()
                });
            }
            let cp_id = CheckpointId(next_uid("ckpt-turn"));
            let tx_start_target = self
                .exploration_basis_checkpoint
                .as_ref()
                .map(|c| c.checkpoint_id.clone())
                .unwrap_or_else(|| cp_id.clone());
            let marked_tx_start_id = should_mark_tx_start(
                self.cumulative_tx_exploration_tokens,
                self.cumulative_tx_thinking_tokens,
                self.tx_start_checkpoint.as_ref().map(|c| &c.checkpoint_id),
                Some(&tx_start_target),
            );
            let is_current_cp_tx_start = marked_tx_start_id.as_ref() == Some(&cp_id);
            let mark_prior_tx_start_id = marked_tx_start_id
                .as_ref()
                .filter(|id| *id != &cp_id)
                .cloned();

            let context_hash = turn
                .last_assembled
                .as_ref()
                .map(|a| a.prefix_blob.blake3.clone())
                .unwrap_or_else(|| {
                    self.tower_engine
                        .as_ref()
                        .map(|e| e.snapshot_blob().blake3)
                        .unwrap_or_default()
                });

            if let Some(store) = self.store.clone() {
                let tower_snapshot = self
                    .tower_engine
                    .as_ref()
                    .map(|e| e.state().clone())
                    .expect("tower_engine checked above");
                let mut commit_req = StoreTurnCommitRequest {
                    session_id: self.session_id.clone(),
                    run_id: turn.run_id.clone(),
                    messages: turn_messages.clone(),
                    prior_window_messages: self.window_messages.clone(),
                    extracted_notes: extracted_notes.clone(),
                    checkpoint_id: cp_id.clone(),
                    is_tx_start: is_current_cp_tx_start,
                    has_applied_writes: turn.applied_file_changes > 0,
                    preflight_status: turn.preflight_status,
                    mark_tx_start_checkpoint_id: mark_prior_tx_start_id.clone(),
                    last_cache_activity_ms: self.last_cache_activity_ms,
                    last_canonical_input_usage: self.last_canonical_input_usage,
                    tower_state: tower_snapshot,
                    context_hash: context_hash.clone(),
                    at_ms: now_unix_ms_actor(),
                };
                let notification = notification_turn.then(|| NotificationTurnCommit {
                    ids: std::mem::take(&mut turn.request.job_notification_ids),
                    started: turn.events.iter().find(|event| matches!(event, PersistentEvent::RunStarted { .. }))
                        .expect("active turn always has a start event").clone(),
                    finished: terminal.clone(),
                    pause_wakes: pause_job_wakes,
                    quota_recovery_scheduled: turn.quota_recovery_scheduled,
                });
                match persist_turn_commit_with_notifications(&store, &mut commit_req, notification, turn.deferred_job_receipts.take()) {
                    Ok(outcome) => {
                        if outcome.job_wakes_resumed { self.job_wake.notify_one(); }
                        turn_messages = commit_req.messages;
                        if let Some(max_msg_seq) = turn_messages.iter().map(|m| m.seq).max() {
                            self.next_msg_seq = self.next_msg_seq.max(max_msg_seq + 1);
                        }
                        self.next_msg_seq = self.next_msg_seq.max(outcome.final_seq + 1);
                        for (_, ev) in outcome.persisted_events {
                            turn.events.push(ev);
                        }
                        self.last_file_change_cut = outcome.checkpoint.file_change_cut;
                        if let Some(ref prior_id) = mark_prior_tx_start_id {
                            if let Some(cp) = self
                                .checkpoints
                                .iter_mut()
                                .find(|c| &c.checkpoint_id == prior_id)
                            {
                                cp.is_tx_start = true;
                                self.tx_start_checkpoint = Some(cp.clone());
                            }
                            self.exploration_basis_checkpoint = None;
                        }
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            outcome.checkpoint,
                        );
                        if is_current_cp_tx_start {
                            self.exploration_basis_checkpoint = None;
                        }
                    }
                    Err(err) => {
                        eprintln!("store turn commit failed for {}/{}: {err}", self.session_id, turn.run_id);
                        if notification_turn {
                            // No queued user turn may seal ahead of an uncommitted wake.
                            // The durable notice remains pending for recovery.
                            self.state = SessionActorState::Closed;
                            if let Some(reply) = turn.reply.take() {
                                let _ = reply.send(Err(err));
                            }
                            return;
                        }
                        turn.warnings.push(EphemeralNotification::ServerWarning {
                            code: "TURN_PERSIST_SKIPPED".to_string(),
                            message: format!("store turn commit skipped: {err}"),
                        });
                    }
                }
            } else {
                let through_seq = turn_messages
                    .iter()
                    .map(|m| m.seq)
                    .max()
                    .unwrap_or_else(|| self.window_messages.iter().map(|m| m.seq).max().unwrap_or(0));
                if let Some(ref prior_id) = mark_prior_tx_start_id {
                    if let Some(cp) = self
                        .checkpoints
                        .iter_mut()
                        .find(|c| &c.checkpoint_id == prior_id)
                    {
                        cp.is_tx_start = true;
                        self.tx_start_checkpoint = Some(cp.clone());
                    }
                    self.exploration_basis_checkpoint = None;
                }
                let entry = CheckpointEntry {
                    checkpoint_id: cp_id.clone(),
                    through_seq,
                    through_gseq: self.last_file_change_cut,
                    epoch_no: self.current_epoch_no(),
                    file_change_cut: self.last_file_change_cut,
                    is_tx_start: is_current_cp_tx_start,
                    context_hash: context_hash.clone(),
                    backend_checkpoint_ref: None,
                    has_applied_writes: turn.applied_file_changes > 0,
                    preflight_status: turn.preflight_status,
                };
                apply_checkpoint_sealed(
                    &mut self.checkpoints,
                    &mut self.active_checkpoint,
                    &mut self.tx_start_checkpoint,
                    entry,
                );
                if is_current_cp_tx_start {
                    self.exploration_basis_checkpoint = None;
                }
            }

            if let Some(engine) = self.tower_engine.as_mut() {
                for note in extracted_notes {
                    engine.upsert_note(note);
                }
            }
            self.window_messages.extend(turn_messages);
        }

        if status == RunStatus::Succeeded && self.tower_engine.is_some() {
            if squash_triggered {
                // 原生回退到不了的边界不能挤压：否则桥接只能整段重写新会话 / Never squash to a boundary the native session cannot rewind to.
                let provider = self.tier_router.active().provider_id.clone();
                let caps = self.backend.capabilities_for(&provider);
                let needs_anchor = caps.rewind_available && caps.squash_strategy == harness_types::SquashStrategy::ResumeSessionAt;
                let tx_cp = self.automatic_squash_basis(needs_anchor).cloned();
                let tx_anchor = tx_cp.as_ref().and_then(|cp| self.checkpoint_anchor(cp));
                let validation = if needs_anchor && tx_cp.is_some() {
                    tx_anchor.as_deref()
                        .ok_or_else(|| RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: no deliverable native checkpoint".into()))
                        .and_then(|anchor| self.backend.validate_rewind_target(&self.session_id, &provider, anchor))
                } else {
                    Ok(())
                };
                if let Err(error) = validation {
                    // A newly committed native window cannot rewind to the
                    // old UUID. The first automatic squash has no safe cut
                    // until a new native turn is sealed; this is expected.
                    if !turn.explicit_squash_requested && tx_anchor.is_none()
                        && tx_cp.as_ref().is_some_and(|cp| cp.checkpoint_id.as_str().starts_with("ckpt-handoff-"))
                    {
                        tracing::info!(session_id = %self.session_id.0,
                            "Automatic squash skipped: the fresh window has no native rewind anchor yet");
                    } else {
                        turn.events.push(PersistentEvent::ProviderWarning {
                            code: "REWIND_SQUASH_SKIPPED".into(),
                            message: format!("自动挤压未执行 / Automatic squash skipped: {error}"),
                        });
                    }
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    squash_outcome = Some(SquashOutcome::NoActiveTransaction);
                } else if let Some(tx_cp) = tx_cp {
                    let through_seq = self
                        .active_checkpoint
                        .as_ref()
                        .map(|c| c.through_seq)
                        .unwrap_or_else(|| self.window_messages.iter().map(|m| m.seq).max().unwrap_or(0));
                    let squash_input = RewindSquashInput {
                        features: self.features.clone(),
                        capabilities: self.backend.capabilities_for(&self.tier_router.active().provider_id),
                        tx_start_checkpoint_id: Some(tx_cp.checkpoint_id.clone()),
                        tx_start_through_seq: tx_cp.through_seq,
                        tx_start_native_ref: tx_anchor,
                        from_seq: tx_cp.through_seq.saturating_add(1),
                        through_seq,
                        has_applied_file_writes: turn.applied_file_changes > 0,
                        explicit_squash_requested: turn.explicit_squash_requested,
                        preflight_status: to_preflight_gate_status(turn.preflight_status),
                        rationales: if turn.assistant_text.trim().is_empty() {
                            Vec::new()
                        } else {
                            vec![turn.assistant_text.clone()]
                        },
                        file_diffs: Vec::new(),
                        window_messages: self.window_messages.clone(),
                    };

                    let executed_outcome = if let Some(store) = self.store.clone() {
                        let tower_snapshot = self
                            .tower_engine
                            .as_ref()
                            .map(|e| e.state().clone())
                            .expect("tower_engine checked above");
                        match execute_store_rewind_squash(
                            &store,
                            &StoreRewindSquashRequest {
                                session_id: self.session_id.clone(),
                                squash_input,
                                tower_state: tower_snapshot,
                                file_change_cut: self.last_file_change_cut,
                                rebuild_layer3: false,
                                features: self.features.clone(),
                            },
                        ) {
                            Ok(store_out) => {
                                for (_, ev) in store_out.persisted_events {
                                    turn.events.push(ev);
                                }
                                if let Some(entry) = store_out.sealed_checkpoint {
                                    apply_checkpoint_sealed(
                                        &mut self.checkpoints,
                                        &mut self.active_checkpoint,
                                        &mut self.tx_start_checkpoint,
                                        entry,
                                    );
                                }
                                store_out.outcome
                            }
                            Err(err) => {
                                turn.warnings.push(EphemeralNotification::ServerWarning {
                                    code: "SQUASH_PERSIST_ERROR".to_string(),
                                    message: err.to_string(),
                                });
                                SquashOutcome::NoActiveTransaction
                            }
                        }
                    } else {
                        assemble_rewind_squash(&squash_input)
                    };

                    match &executed_outcome {
                        SquashOutcome::Executed {
                            rewound_messages, ..
                        } => {
                            self.window_messages = rewound_messages.clone();
                            self.tier_router.notify_all_context_compacted();
                            hot_cache_preserved = false;
                            self.tx_start_checkpoint = None;
                            self.exploration_basis_checkpoint = None;
                            self.cumulative_tx_exploration_tokens = 0;
                            self.cumulative_tx_thinking_tokens = 0;
                            // 与手动 Squash 一致：上下文已变，旧规范用量失效，回落到本地估算。
                            self.last_canonical_input_usage = None;
                            self.estimated_window_tokens = estimate_local_window_tokens(
                                self.tower_engine.as_ref(),
                                &self.window_messages,
                            );
                            self.window_usage_source = WindowUsageSource::LocalEstimated;
                        }
                        SquashOutcome::DegradeToHandoffOnly { warning } => {
                            turn.warnings.push(EphemeralNotification::ServerWarning {
                                code: "REWIND_SQUASH_DEGRADED".to_string(),
                                message: warning.clone(),
                            });
                        }
                        SquashOutcome::Rejected(rej) => {
                            turn.rejections.push(rej.clone());
                        }
                        SquashOutcome::SkippedDisabled | SquashOutcome::NoActiveTransaction => {}
                    }
                    squash_outcome = Some(executed_outcome);
                } else {
                    squash_outcome = Some(SquashOutcome::NoActiveTransaction);
                }
            } else if let SquashDecision::Skip {
                rejection: Some(ref rej),
                ..
            } = squash_decision
            {
                squash_outcome = Some(SquashOutcome::Rejected(rej.clone()));
            }

            let target = &effective_target;
            let window = self.backend.context_window_for(&target.provider_id, &target.model_id);
            let native_bytes = self.backend.session_data_bytes(&self.session_id);
            let serialized_bytes = if window.is_some() { serde_json::to_vec(&self.window_messages).map(|v| v.len() as u64).unwrap_or(u64::MAX) } else { 0 };
            if let Some(engine) = self.tower_engine.as_mut() {
                engine.update_routed_context(window, native_bytes.max(serialized_bytes));
            }

            if let Some(engine) = self.tower_engine.as_ref().filter(|_| self.in_turn_rollover_limit.is_none() && turn.end_reason.is_none()) {
                let (usage_tokens, _usage_source) = self.effective_window_input_tokens();
                let idle_secs = self
                    .last_cache_activity_ms
                    .map(|last| ((self.clock.now_ms() - last).max(0) / 1000) as u64);
                let caps = self.backend.capabilities_for(&effective_target.provider_id);
                let decision = engine.evaluate_handoff(usage_tokens, &self.features, &caps, idle_secs);
                let decision = if self.model_managed_window(&effective_target.provider_id) {
                    engine.soften_for_model_managed(decision, &self.features, &caps, idle_secs)
                } else { decision };
                let force_reason = match decision.action {
                    HandoffAction::ForceHandoff { reason } => Some(reason),
                    HandoffAction::MicroWindowRebuild => Some(HandoffReason::AgyMicroWindow),
                    _ => None,
                };
                handoff_decision = if decision.action == HandoffAction::None {
                    turn.pre_request_handoff_decision.take().or(Some(decision))
                } else {
                    Some(decision)
                };

                if let Some(reason) = force_reason {
                    if engine.config().auto_handoff_on_force && !self.handoff_blocked_by_background(&effective_target.provider_id) {
                        let store_opt = self.store.clone();
                        let engine_mut = self.tower_engine.as_mut().expect("tower_engine");
                        let res = if let Some(store) = store_opt {
                            match execute_store_skeletal_handoff(
                                &store,
                                &self.session_id,
                                engine_mut,
                                &self.features,
                                &self.window_messages,
                                reason,
                                self.last_file_change_cut,
                            ) {
                                Ok(out) => {
                                    for (_, ev) in out.persisted_events {
                                        turn.events.push(ev);
                                    }
                                    apply_checkpoint_sealed(
                                        &mut self.checkpoints,
                                        &mut self.active_checkpoint,
                                        &mut self.tx_start_checkpoint,
                                        out.sealed_checkpoint,
                                    );
                                    Some(out.handoff)
                                }
                                Err(err) => {
                                    turn.warnings.push(EphemeralNotification::ServerWarning {
                                        code: "HANDOFF_PERSIST_ERROR".to_string(),
                                        message: err.to_string(),
                                    });
                                    None
                                }
                            }
                        } else {
                            Some(engine_mut.execute_handoff(
                                &self.features,
                                &self.window_messages,
                                reason,
                            ))
                        };

                        if let Some(handoff) = res {
                            self.window_messages = handoff.retained_messages;
                            self.tx_start_checkpoint = None;
                            self.exploration_basis_checkpoint = None;
                            self.cumulative_tx_exploration_tokens = 0;
                            self.cumulative_tx_thinking_tokens = 0;
                            self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                            self.last_canonical_input_usage = None;
                            self.estimated_window_tokens = 0;
                            self.window_usage_source = WindowUsageSource::LocalEstimated;
                            self.tier_router.notify_all_context_compacted();
                            hot_cache_preserved = false;
                        }
                    }
                }
            }
        }

        // 失败或取消后仍保留订阅后端的实测占用，供换窗判断和取消检查点使用。
        // Keep any measured input size for subsequent handoffs and the cancellation checkpoint.
        let sample = turn.context_sample.load(std::sync::atomic::Ordering::Relaxed);
        if status != RunStatus::Succeeded && !notification_turn && sample > 0 {
            if self.can_keep_interrupted_sample(sample) {
                self.apply_context_sample(sample);
            }
            self.last_cache_activity_ms = Some(self.clock.now_ms());
        }
        // A rejected Persistent step has no valid provider continuation. Seal
        // the local user input and completed exchanges, not a partially streamed
        // reply. Notification turns already have an atomic checkpoint above.
        let ordinary_turn = !notification_turn && !turn.closed_for_steer
            && self.in_turn_rollover_limit.is_none() && self.tower_engine.is_some();
        if ordinary_turn && status == RunStatus::Failed && turn.quota_recovery_scheduled
            && effective_target.thinking == ThinkingLevel::Persistent
        {
            if let Err(error) = self.persist_turn_segment(&mut turn, "ckpt-persistent-quota", None) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(), message: error.to_string(),
                });
            }
        } else if ordinary_turn && !reported_blocker && matches!(status, RunStatus::Cancelled | RunStatus::Failed) {
            if let Err(error) = self.keep_interrupted_input(&mut turn, status) {
                turn.warnings.push(EphemeralNotification::ServerWarning {
                    code: "TURN_PERSIST_SKIPPED".into(), message: error.to_string(),
                });
            }
        }

        self.hot_cache_preserved = hot_cache_preserved;


        let mut turn_usage = None;
        if let Some(store) = self.store.as_ref().filter(|_| !notification_turn) {
            let sid = self.session_id.to_string();
            let rid = turn.run_id.to_string();
            let payload = serde_json::json!({"status": status});
            match store.write_with(move |tx, _| {
                harness_store::metering::project_event_in_tx(
                    tx,
                    &sid,
                    "run.finished",
                    Some(&rid),
                    &payload,
                    now_unix_ms_actor(),
                )?;
                harness_store::metering::summarize_run_usage_in_tx(tx, &rid)
            }) {
                Ok(summary) => turn_usage = summary,
                Err(e) => {
                    eprintln!("metering run finish failed for {}: {e}", turn.run_id.as_str());
                }
            }
        }
        if !notification_turn {
            if let PersistentEvent::RunFinished { usage, .. } = &mut terminal {
                *usage = turn_usage;
            }
            turn.events.push(terminal);
        }

        self.state = SessionActorState::Idle;
        self.cache_keeper.background(self.tools.has_background_work());
        if status == RunStatus::Succeeded { self.save_cache(true); }
        self.publish_cache_status(false);

        let epoch_no = self.current_epoch_no();
        let prefix_blake3 = turn
            .last_assembled
            .as_ref()
            .map(|a| a.prefix_blob.blake3.clone());
        let canonical_blake3 = turn
            .last_assembled
            .as_ref()
            .map(|a| a.canonical_blob.blake3.clone());

        if let Some(reply) = turn.reply.take() {
            let _ = reply.send(Ok(TurnOutcome {
                run_id: turn.run_id,
                status,
                assistant_text: turn.assistant_text,
                final_assistant_text: turn.final_assistant_text,
                steps_executed: turn.steps_executed,
                effective_target,
                post_turn_target,
                baseline_target,
                reverted_to_baseline,
                squash_decision,
                hot_cache_preserved,
                squash_triggered,
                applied_file_changes: turn.applied_file_changes,
                override_outcomes: turn.override_outcomes,
                slump_escalations: turn.slump_escalations,
                cache_downgrades: turn.cache_downgrades,
                warnings: turn.warnings,
                rejections: turn.rejections,
                tool_outputs: turn.tool_outputs,
                events: turn.events,
                error,
                epoch_no,
                prefix_blake3,
                canonical_blake3,
                squash_outcome,
                handoff_decision,
            }));
        }

        self.start_next_queued_turn();
    }

    fn current_epoch_no(&self) -> u64 {
        self.tower_engine
            .as_ref()
            .map(|e| e.state().epoch_no)
            .unwrap_or(1)
    }

    fn current_epoch_id(&self) -> EpochId {
        self.tower_engine
            .as_ref()
            .map(|e| e.state().epoch_id.clone())
            .unwrap_or_else(|| EpochId("epoch-1".to_string()))
    }

    fn build_context_snapshot(&self) -> ContextStateSnapshot {
        let tower_state = self
            .tower_engine
            .as_ref()
            .map(|e| e.state().clone())
            .unwrap_or_else(|| TowerStateSnapshot {
                legacy_prompt_prefix: None,
                handoff_advice_level: 0,
                handoff_advice_prompt: None,
                epoch_no: 1,
                epoch_id: EpochId("epoch-1".to_string()),
                sealed_layer3_text: None,
                core_ledger_summary: String::new(),
                pinned_items: Vec::new(),
                notes: Vec::new(),
                hot_files: Vec::new(),
                chapter_cards: Vec::new(),
                recent_skeletal_history: Vec::new(),
                last_prefix_blake3: None,
                last_canonical_blake3: None,
            });
        let (effective_window_tokens, window_usage_source) = self.effective_window_input_tokens();
        ContextStateSnapshot {
            epoch_no: tower_state.epoch_no,
            epoch_id: tower_state.epoch_id.clone(),
            workspace_id: self.workspace_id.clone(),
            tower_state,
            window_messages: self.window_messages.clone(),
            checkpoints: self.checkpoints.clone(),
            active_checkpoint_id: self
                .active_checkpoint
                .as_ref()
                .map(|c| c.checkpoint_id.clone()),
            tx_start_checkpoint_id: self
                .tx_start_checkpoint
                .as_ref()
                .map(|c| c.checkpoint_id.clone()),
            last_canonical_input_usage: self.last_canonical_input_usage,
            window_usage_source,
            effective_window_tokens,
        }
    }

    fn can_keep_interrupted_sample(&self, tokens: u64) -> bool {
        tokens > 0 && self.last_canonical_input_usage.is_none_or(|usage| tokens >= usage.total_input_tokens)
    }

    fn apply_context_sample(&mut self, tokens: u64) {
        self.last_canonical_input_usage = Some(harness_context::HandoffInputUsage {
            total_input_tokens: tokens,
            cache_write_known: false,
            known_cache_write_tokens: None,
        });
        self.estimated_window_tokens = tokens;
        self.window_usage_source = WindowUsageSource::ReportedCanonical;
    }

    fn effective_window_input_tokens(&self) -> (u64, WindowUsageSource) {
        if let Some(ref usage) = self.last_canonical_input_usage {
            (usage.total_input_tokens, WindowUsageSource::ReportedCanonical)
        } else if self.estimated_window_tokens > 0 {
            (self.estimated_window_tokens, WindowUsageSource::LocalEstimated)
        } else {
            (
                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages),
                WindowUsageSource::LocalEstimated,
            )
        }
    }

    fn handle_revert_command(
        &mut self,
        request: ActorRevertRequest,
    ) -> Result<RevertOutcome, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }

        if let Some(store) = self.store.clone() {
            let ctx_cfg = self
                .tower_engine
                .as_ref()
                .map(|e| e.config().clone())
                .unwrap_or_else(|| ContextAssemblyConfig::new(""));
            let outcome = execute_store_revert(
                &store,
                &RevertRequest {
                    session_id: self.session_id.clone(),
                    target: request.target,
                    mode: request.mode,
                    workspace_root: self.workspace_root.clone(),
                    context_revert_mode: request.context_revert_mode,
                    expected_seq: request.expected_seq,
                    operation_id: request.operation_id,
                },
                &ctx_cfg,
                &self.features,
            )?;

            if !outcome.persisted_events.is_empty() {
                if outcome.rejection.is_none() {
                    self.last_file_change_cut = outcome.target_file_change_cut;
                }
                if outcome.mode != RevertMode::FilesOnly && outcome.tower_state.is_some() {
                    self.window_messages = outcome.active_messages.clone();
                    if let Some(max_msg_seq) = self.window_messages.iter().map(|m| m.seq).max() {
                        self.next_msg_seq = self.next_msg_seq.max(max_msg_seq + 1);
                    }
                    if let Some(new_cp) = outcome.new_checkpoint.clone() {
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            new_cp,
                        );
                    }
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                    self.last_canonical_input_usage = None;
                    if let (Some(engine), Some(ts)) =
                        (self.tower_engine.as_mut(), outcome.tower_state.clone())
                    {
                        *engine.state_mut() = ts;
                    }
                    self.estimated_window_tokens =
                        estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
                    self.window_usage_source = WindowUsageSource::LocalEstimated;
                    self.last_assembled = None;
                    self.tier_router.notify_all_context_compacted();
                    self.hot_cache_preserved = false;
                }
            }
            return Ok(outcome);
        }

        // In-memory ContextOnly fallback when Store is not attached
        if request.mode != RevertMode::ContextOnly {
            return Err(RuntimeError::InvalidArgument(
                "store and workspace_root are required for FilesOnly/Both revert".to_string(),
            ));
        }

        let target_seq = match &request.target {
            RevertTarget::Seq(seq) => *seq,
            RevertTarget::Checkpoint(cp_id) => self
                .checkpoints
                .iter()
                .find(|c| &c.checkpoint_id == cp_id)
                .map(|c| c.through_seq)
                .ok_or_else(|| {
                    RuntimeError::NotFound(format!("checkpoint: {}", cp_id.0))
                })?,
            RevertTarget::Turn(turn_idx) => {
                let mut seen_turns = 0u64;
                let mut resolved = 0u64;
                for m in &self.window_messages {
                    if m.role == Role::User {
                        seen_turns += 1;
                    }
                    if seen_turns <= *turn_idx {
                        resolved = m.seq;
                    } else {
                        break;
                    }
                }
                if seen_turns == 0 || *turn_idx > seen_turns {
                    return Err(RuntimeError::NotFound(format!("turn: {turn_idx}")));
                }
                resolved
            }
        };

        let mut kept = Vec::new();
        let mut truncated_ids = Vec::new();
        for msg in &self.window_messages {
            if msg.seq <= target_seq || msg.is_pinned {
                kept.push(msg.clone());
            } else {
                truncated_ids.push(msg.id.clone());
            }
        }
        let squash_message = match request.context_revert_mode {
            ContextRevertMode::Truncate => None,
            ContextRevertMode::FoldToSquash { summary } => {
                if truncated_ids.is_empty() {
                    None
                } else {
                    let sum_text = summary.unwrap_or_else(|| {
                        format!(
                            "Reverted {} messages after seq {target_seq}",
                            truncated_ids.len()
                        )
                    });
                    let mut m = self.make_message(
                        Role::System,
                        vec![Block::SystemSquash {
                            summary: sum_text,
                            squashed_through_seq: target_seq,
                        }],
                        Provenance::CoreSynthetic,
                    );
                    m.seq = target_seq;
                    kept.push(m.clone());
                    Some(m)
                }
            }
        };
        self.window_messages = kept.clone();
        self.checkpoints.retain(|c| c.through_seq <= target_seq);
        self.active_checkpoint = self.checkpoints.last().cloned();
        if let Some(ref tx_cp) = self.tx_start_checkpoint {
            if tx_cp.through_seq > target_seq {
                self.tx_start_checkpoint = None;
            }
        }
        let mut next_epoch_no = 1;
        let mut next_epoch_id = EpochId("epoch-1".to_string());
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.state_mut().epoch_no += 1;
            next_epoch_no = engine.state().epoch_no;
            next_epoch_id = EpochId(format!("epoch-{next_epoch_no}"));
            engine.state_mut().epoch_id = next_epoch_id.clone();
            engine.rebuild_sealed_layer3(&self.features, &self.window_messages);
        }
        self.last_assembled = None;
        self.tier_router.notify_all_context_compacted();
        self.hot_cache_preserved = false;

        Ok(RevertOutcome {
            session_id: self.session_id.clone(),
            mode: request.mode,
            resolved_checkpoint_id: self.active_checkpoint.as_ref().map(|c| c.checkpoint_id.clone()),
            target_through_seq: target_seq,
            target_file_change_cut: self.last_file_change_cut,
            epoch_no: next_epoch_no,
            epoch_id: next_epoch_id,
            truncated_message_ids: truncated_ids,
            squash_message,
            active_messages: kept,
            file_report: None,
            rejection: None,
            new_checkpoint: None,
            tower_state: None,
            persisted_events: Vec::new(),
            operation_id: request
                .operation_id
                .unwrap_or_else(|| OperationId(format!("op-revert-{target_seq}"))),
        })
    }

    fn check_expected_seq(&self, expected: Option<u64>) -> Result<(), RuntimeError> {
        if let (Some(expected_seq), Some(store)) = (expected, self.store.as_ref()) {
            let actual_seq = store.read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1", [self.session_id.as_str()], |r| r.get::<_, u64>(0))?))?;
            if actual_seq != expected_seq { return Err(RuntimeError::RevisionConflict { expected_seq, actual_seq }); }
        }
        Ok(())
    }

    fn compact_rewind_cutoff(&self, request: &ActorCompactRequest) -> Result<Option<u64>, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        if self.tower_engine.is_none() {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for compact".to_string(),
            ));
        }
        let input = self.compact_squash_input(request)?;
        Ok(matches!(assemble_rewind_squash(&input), SquashOutcome::Executed { .. })
            .then_some(input.tx_start_through_seq))
    }

    fn compact_squash_input(&self, request: &ActorCompactRequest) -> Result<RewindSquashInput, RuntimeError> {
        let basis_cp = crate::rewind::resolve_squash_checkpoint(
            &self.checkpoints, self.tx_start_checkpoint.as_ref().map(|cp| &cp.checkpoint_id),
            request.target_checkpoint_id.as_ref(),
        )?;
        let caps = self.backend.capabilities_for(&self.tier_router.active().provider_id);
        let basis_anchor = basis_cp.as_ref().and_then(|cp| self.checkpoint_anchor(cp));
        if caps.rewind_available && caps.squash_strategy == harness_types::SquashStrategy::ResumeSessionAt {
            let anchor = basis_anchor.as_deref()
                .ok_or_else(|| RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: no deliverable native checkpoint".into()))?;
            self.backend.validate_rewind_target(&self.session_id, &self.tier_router.active().provider_id, anchor)?;
        }
        let through_seq = self
            .window_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0);
        let (cp_id, tx_through, tx_ref) = match &basis_cp {
            Some(cp) => (
                Some(cp.checkpoint_id.clone()),
                cp.through_seq,
                basis_anchor,
            ),
            None => (None, 0, None),
        };
        // 忽略回退点及其之前的被撤销分支检查点，避免撤销分支残留状态污染写入/预检判定。
        let active_branch_cps = match self
            .checkpoints
            .iter()
            .rposition(|c| c.checkpoint_id.0.starts_with("ckpt-revert"))
        {
            Some(idx) => &self.checkpoints[idx + 1..],
            None => &self.checkpoints[..],
        };
        let mem_has_writes = active_branch_cps
            .iter()
            .any(|c| c.through_seq > tx_through && c.has_applied_writes);
        let mem_pf = active_branch_cps
            .iter()
            .rev()
            .filter(|c| c.through_seq > tx_through)
            .find_map(|c| c.preflight_status);
        let mem_pf_gate = match mem_pf {
            Some(PreflightCompileStatus::Failed) => PreflightGateStatus::Failed {
                diagnostics: Vec::new(),
            },
            Some(_) => PreflightGateStatus::Passed,
            None => PreflightGateStatus::NotRun,
        };
        let (has_writes, preflight_status) = if let Some(store) = self.store.as_ref() {
            // 有 Store 时“是否有写入”只信任数据库当前仍处于 applied 的真实 file_change，
            // 不与历史 checkpoint.has_applied_writes 做 OR（防止 Both 撤销后再探查被误判为有写）。
            let audit = query_tx_writes_and_preflight(
                store,
                &self.session_id,
                basis_cp.as_ref(),
            )?;
            let pf = if matches!(audit.preflight_status, PreflightGateStatus::Failed { .. })
                || matches!(mem_pf_gate, PreflightGateStatus::Failed { .. })
            {
                PreflightGateStatus::Failed {
                    diagnostics: Vec::new(),
                }
            } else if matches!(audit.preflight_status, PreflightGateStatus::Passed)
                || matches!(mem_pf_gate, PreflightGateStatus::Passed)
            {
                PreflightGateStatus::Passed
            } else {
                PreflightGateStatus::NotRun
            };
            (audit.has_applied_file_writes, pf)
        } else {
            (mem_has_writes, mem_pf_gate)
        };

        let squash_input = RewindSquashInput {
            features: self.features.clone(),
            capabilities: caps,
            tx_start_checkpoint_id: cp_id,
            tx_start_through_seq: tx_through,
            tx_start_native_ref: tx_ref,
            from_seq: tx_through.saturating_add(1),
            through_seq,
            has_applied_file_writes: has_writes,
            explicit_squash_requested: request.explicit_squash_requested,
            preflight_status,
            rationales: Vec::new(),
            file_diffs: Vec::new(),
            window_messages: self.window_messages.clone(),
        };
        Ok(squash_input)
    }

    fn handle_compact_command(
        &mut self,
        request: ActorCompactRequest,
    ) -> Result<CompactOutcome, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        if self.tower_engine.is_none() {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for compact".to_string(),
            ));
        }

        let mut squash_outcome = None;
        let mut handoff_result = None;
        let mut persisted_events = Vec::new();

        match request.mode {
            CompactMode::RewindSquash => {
                let squash_input = self.compact_squash_input(&request)?;
                let tx_through = squash_input.tx_start_through_seq;
                let out = if let Some(store) = self.store.clone() {
                    let snapshot = self
                        .tower_engine
                        .as_ref()
                        .expect("checked")
                        .state()
                        .clone();
                    let s_out = crate::rewind::execute_store_rewind_squash_with_job_withdrawal(
                        &store,
                        &StoreRewindSquashRequest {
                            session_id: self.session_id.clone(),
                            squash_input,
                            tower_state: snapshot,
                            file_change_cut: self.last_file_change_cut,
                            rebuild_layer3: false,
                            features: self.features.clone(),
                        },
                        tx_through,
                    )?;
                    persisted_events.extend(s_out.persisted_events);
                    if let Some(entry) = s_out.sealed_checkpoint {
                        apply_checkpoint_sealed(
                            &mut self.checkpoints,
                            &mut self.active_checkpoint,
                            &mut self.tx_start_checkpoint,
                            entry,
                        );
                    }
                    if let (Some(engine), Some(new_state)) =
                        (self.tower_engine.as_mut(), s_out.new_tower_state)
                    {
                        *engine.state_mut() = new_state;
                    }
                    s_out.outcome
                } else {
                    assemble_rewind_squash(&squash_input)
                };

                if let SquashOutcome::Executed {
                    ref rewound_messages,
                    ..
                } = out
                {
                    self.window_messages = rewound_messages.clone();
                    self.tx_start_checkpoint = None;
                    self.exploration_basis_checkpoint = None;
                    self.cumulative_tx_exploration_tokens = 0;
                    self.cumulative_tx_thinking_tokens = 0;
                    self.last_assembled = None;
                    // Squash 后上下文已变，旧的规范用量不再准确（快照中写的是 None）：
                    // 在线也清空并回落到本地估算，保证在线快照与重启重放完全一致。
                    self.last_canonical_input_usage = None;
                    self.estimated_window_tokens =
                        estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
                    self.window_usage_source = WindowUsageSource::LocalEstimated;
                    self.tier_router.notify_all_context_compacted();
                    self.hot_cache_preserved = false;
                }
                squash_outcome = Some(out);
            }
            CompactMode::SkeletalHandoff => {
                let api_delegation = self.in_turn_rollover_limit.is_some()
                    && !self.is_claude_window(&self.tier_router.active().provider_id);
                let handoff = if let Some(store) = self.store.clone() {
                    let engine = self.tower_engine.as_mut().expect("checked");
                    let execute = if api_delegation {
                        crate::rewind::execute_store_api_delegation_handoff
                    } else {
                        execute_store_skeletal_handoff
                    };
                    let out = execute(
                        &store,
                        &self.session_id,
                        engine,
                        &self.features,
                        &self.window_messages,
                        HandoffReason::UrgeThreshold,
                        self.last_file_change_cut,
                    )?;
                    persisted_events.extend(out.persisted_events);
                    apply_checkpoint_sealed(
                        &mut self.checkpoints,
                        &mut self.active_checkpoint,
                        &mut self.tx_start_checkpoint,
                        out.sealed_checkpoint,
                    );
                    out.handoff
                } else {
                    let engine = self.tower_engine.as_mut().expect("checked");
                    let execute = if api_delegation {
                        TowerEngine::execute_api_delegation_handoff
                    } else {
                        TowerEngine::execute_handoff
                    };
                    execute(
                        engine,
                        &self.features,
                        &self.window_messages,
                        HandoffReason::UrgeThreshold,
                    )
                };
                self.window_messages = handoff.retained_messages.clone();
                self.tx_start_checkpoint = None;
                self.exploration_basis_checkpoint = None;
                self.cumulative_tx_exploration_tokens = 0;
                self.cumulative_tx_thinking_tokens = 0;
                self.last_cache_activity_ms = None;
                             self.invalidate_cache("context_changed");
                self.last_canonical_input_usage = None;
                self.estimated_window_tokens = 0;
                self.window_usage_source = WindowUsageSource::LocalEstimated;
                self.last_assembled = None;
                self.tier_router.notify_all_context_compacted();
                self.hot_cache_preserved = false;
                handoff_result = Some(handoff);
            }
        }

        Ok(CompactOutcome {
            mode: request.mode,
            epoch_no: self.current_epoch_no(),
            epoch_id: self.current_epoch_id(),
            squash_outcome,
            handoff_result,
            persisted_events,
        })
    }

    fn handle_toggle_pin_command(
        &mut self,
        target_kind: PinTargetKind,
        target_id: &str,
        pinned: bool,
    ) -> Result<PinToggleOutcome, RuntimeError> {
        let Some(engine) = self.tower_engine.as_mut() else {
            return Err(RuntimeError::InvalidArgument(
                "context_config is required for toggle_pin".to_string(),
            ));
        };
        if let Some(store) = self.store.clone() {
            execute_store_pin_toggle(
                &store,
                &self.session_id,
                engine,
                &self.features,
                &mut self.window_messages,
                target_kind,
                target_id,
                pinned,
            )
        } else {
            let changed = engine.toggle_pin(
                &self.features,
                &mut self.window_messages,
                target_kind,
                target_id,
                pinned,
            );
            Ok(PinToggleOutcome {
                session_id: self.session_id.clone(),
                target_kind,
                target_id: target_id.to_string(),
                pinned,
                changed,
                seq: 0,
                persisted_events: Vec::new(),
            })
        }
    }

    fn handle_restore_from_events_command(&mut self) -> Result<ContextStateSnapshot, RuntimeError> {
        if self.active_turn.is_some() {
            return Err(RuntimeError::SessionBusy);
        }
        let Some(store) = self.store.clone() else {
            return Err(RuntimeError::InvalidArgument(
                "store is required for restore_from_store_events".to_string(),
            ));
        };
        let reconstructed = reconstruct_session_context_from_events(&store, &self.session_id)?;
        if self.cache_probe.is_some() { self.invalidate_cache("context_changed"); }
        let max_msg_seq = reconstructed
            .window_messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0)
            + 1;
        self.next_msg_seq = self.next_msg_seq.max(max_msg_seq);
        self.completed_turns = reconstructed.completed_turns;
        self.last_cache_activity_ms = reconstructed.last_cache_activity_ms;
        self.exploration_basis_checkpoint = None;
        self.window_messages = reconstructed.window_messages;
        self.checkpoints = reconstructed.checkpoints;
        self.active_checkpoint = reconstructed
            .active_checkpoint_id
            .as_ref()
            .and_then(|id| {
                self.checkpoints
                    .iter()
                    .find(|c| &c.checkpoint_id == id)
                    .cloned()
            });
        self.tx_start_checkpoint = reconstructed
            .tx_start_checkpoint_id
            .as_ref()
            .and_then(|id| {
                self.checkpoints
                    .iter()
                    .find(|c| &c.checkpoint_id == id)
                    .cloned()
            });
        self.last_file_change_cut = self
            .active_checkpoint
            .as_ref()
            .map(|c| c.file_change_cut)
            .or_else(|| self.checkpoints.last().map(|c| c.file_change_cut))
            .unwrap_or(0);
        if let Some(engine) = self.tower_engine.as_mut() {
            *engine.state_mut() = reconstructed.tower_state;
        }
        if let Some(u) = reconstructed.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
            self.last_canonical_input_usage = Some(u);
            self.estimated_window_tokens = u.total_input_tokens;
            self.window_usage_source = WindowUsageSource::ReportedCanonical;
        } else {
            self.last_canonical_input_usage = None;
            self.estimated_window_tokens =
                estimate_local_window_tokens(self.tower_engine.as_ref(), &self.window_messages);
            self.window_usage_source = WindowUsageSource::LocalEstimated;
        }
        self.last_assembled = None;
        Ok(self.build_context_snapshot())
    }

    /// 为最后一条助手消息中尚无结果的 tool_use 补上取消结果（连同 `results` 一并作为一条 Tool 消息），
    /// 否则持久化的历史会带着孤立调用，下一次请求被提供方拒绝。
    /// Pair every unanswered tool_use of the last assistant message before the turn is persisted.
    fn close_open_tool_calls(&mut self, turn: &mut ActiveTurn, mut results: Vec<Block>, reason: &str) {
        let Some(pos) = turn.messages.iter().rposition(|m| m.role == Role::Assistant) else { return; };
        let answered: Vec<CallId> = turn.messages[pos + 1..]
            .iter()
            .flat_map(|m| m.blocks.iter())
            .chain(results.iter())
            .filter_map(|block| match block {
                Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        let open: Vec<CallId> = turn.messages[pos]
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { call_id, .. } if !answered.contains(call_id) => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        results.extend(open.into_iter().map(|call_id| Block::ToolResult {
            call_id,
            content: format!("CANCELLED: {reason}"),
            is_error: true,
            images: Vec::new(),
            artifact_ref: None,
        }));
        if results.is_empty() {
            return;
        }
        let message = self.make_message(Role::Tool, results, Provenance::CoreSynthetic);
        turn.messages.push(message);
    }

    fn make_message(&mut self, role: Role, blocks: Vec<Block>, source: Provenance) -> Message {
        self.make_message_with_id(role, blocks, source, None)
    }

    fn make_message_with_id(&mut self, role: Role, blocks: Vec<Block>, source: Provenance, accepted_id: Option<MessageId>) -> Message {
        let seq = self.next_msg_seq;
        self.next_msg_seq += 1;
        Message {
            id: accepted_id.unwrap_or_else(|| MessageId(next_uid("msg"))),
            seq,
            role,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source,
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        }
    }
}

/// Aborts the wrapped task when dropped, so cancelling a batch also stops its in-flight call.
struct AbortOnDrop<T>(JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) { self.0.abort(); }
}

enum InFlightDone {
    ParkedCancelled,
    EarlyStop(EarlyStopContext, EarlyStopDecision),
    EarlyStopPanicked,
    ShadowConsult(ResolvedModelTarget, Result<String, ProviderError>),
    ToolLoopDiagnosis(Result<String, ProviderError>),
    Step(Result<StepModelOutput, StepFailure>),
    Tools(ToolBatch),
    ToolsPanicked(String),
}

async fn recv_cache_observation(
    observations: &mut Option<mpsc::Receiver<CacheRequestObservation>>,
) -> Option<CacheRequestObservation> {
    match observations {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

async fn poll_inflight(phase: &mut InFlightPhase) -> InFlightDone {
    match phase {
        InFlightPhase::BeforeNextStep(cancel) => { cancel.cancelled().await; InFlightDone::ParkedCancelled }
        InFlightPhase::ShadowConsult(target, handle) => InFlightDone::ShadowConsult(target.clone(), handle.await.unwrap_or_else(|error| {
            Err(ProviderError::Transport { message: format!("consult task failed: {error}"), retryable: false })
        })),
        InFlightPhase::DiagnosingToolLoop(handle) => InFlightDone::ToolLoopDiagnosis(handle.await.unwrap_or_else(|error| {
            Err(ProviderError::Transport { message: format!("diagnosis task failed: {error}"), retryable: false })
        })),
        InFlightPhase::DecidingEarlyStop(handle) => match handle.await {
            Ok((context, decision)) => InFlightDone::EarlyStop(context, decision),
            Err(_) => InFlightDone::EarlyStopPanicked,
        },
        InFlightPhase::RunningStep(handle) => match handle.await {
            Ok(res) => InFlightDone::Step(res),
            Err(join_err) => InFlightDone::Step(Err(ProviderError::Transport {
                message: format!("step task panicked: {join_err}"),
                retryable: false,
            }.into())),
        },
        InFlightPhase::RunningTools(handle) => match handle.await {
            Ok(items) => InFlightDone::Tools(items),
            Err(join_err) => InFlightDone::ToolsPanicked(format!("tool task panicked: {join_err}")),
        },
    }
}

fn reply_closed_to_command(cmd: ActorCommand) {
    reply_error_to_command(cmd, RuntimeError::ActorClosed);
}

/// Behavior-gate context for a PartialUsage event: the current per-request context sample,
/// or None (leave the sink untouched) when no sample exists. Never the cumulative usage sum.
fn partial_usage_gate_context(sample: u64) -> Option<u64> {
    (sample > 0).then_some(sample)
}

fn reply_error_to_command(cmd: ActorCommand, error: RuntimeError) {
    match cmd {
        ActorCommand::SubmitTurn { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::SetEffort { reply, .. } | ActorCommand::UpdateBaseline { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::ClearCapabilityDowngrade { reply, .. }
        | ActorCommand::ClearAllCapabilityDowngrades { reply }
        | ActorCommand::NotifyContextCompacted { reply }
        | ActorCommand::UpdateFeatures { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::CancelActiveTurn { reply } | ActorCommand::CancelRun { reply, .. }
        | ActorCommand::WithdrawQueuedInput { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::RefreshTierBindings { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Revert { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::CompactRewindCutoff { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Compact { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::TogglePin { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::BridgeHandoff { reply, .. } => { let _ = reply.send(Err(error)); }
        ActorCommand::RecordNote { reply, .. } | ActorCommand::UpsertHotFile { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::ContextSnapshot { reply }
        | ActorCommand::RestoreFromStoreEvents { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::AssembleCurrentContext { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Snapshot { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::ReadyForJobWake { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Hot(command) => command.closed(),
        // Shutdown observes the shared convergence status, not this acknowledgement.
        ActorCommand::Shutdown { reply } => {
            drop(reply);
        }
    }
}

fn consult_prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) { end -= 1; }
    &text[..end]
}

fn append_consult_excerpt(out: &mut String, message: &Message, budget: usize) {
    let mut remaining = budget;
    for block in &message.blocks {
        if remaining < 2 { break; }
        let text = match block {
            Block::Text { text } | Block::ToolResult { content: text, .. }
            | Block::SystemSquash { summary: text, .. } => text,
            _ => continue,
        };
        let excerpt = consult_prefix(text, remaining - 1);
        out.push_str(excerpt);
        out.push('\n');
        remaining -= excerpt.len() + 1;
    }
}

async fn execute_shadow_consult<B: RuntimeBackend>(
    backend: Arc<B>, request: PreparedRequest, cancel: CancellationToken,
    store: Option<Arc<Store>>, clock: Arc<dyn Clock>,
) -> Result<String, ProviderError> {
    let _cancel_on_exit = cancel.clone().drop_guard();
    let response = async {
        let stream = backend.run_shadow_consult(request.clone(), cancel.clone()).await?;
        let meter = hot::StepMeter {
            meter: harness_store::metering::RequestMeter::shadow_consult(store, &request),
            native_fence: None,
        };
        // Reuse stream metering without passing cache observations or native items to the actor.
        let (ignored_observations, _) = mpsc::channel(1);
        let output = collect_step(stream, cancel.clone(), meter,
            None, None, Default::default(), clock, ignored_observations, FenceSlot::default(),
            StepModelOutput::default(), false).await.map_err(|failure| failure.error)?;
        let text = consult_prefix(output.text.trim(), 8192);
        if text.is_empty() || !output.tool_calls.is_empty() {
            return Err(ProviderError::Protocol { message: "consultation did not return text-only advice".into() });
        }
        Ok(text.to_owned())
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ProviderError::Cancelled),
        result = tokio::time::timeout(Duration::from_secs(60), response) => result.unwrap_or_else(|_| {
            Err(ProviderError::Transport { message: "shadow consultation timed out".into(), retryable: true })
        }),
    }
}

async fn execute_backend_step<B: RuntimeBackend>(
    backend: Arc<B>,
    req: PreparedRequest,
    cancel: CancellationToken,
    store: Option<Arc<Store>>,
    epoch: u64,
    bg_context_sink: Option<Arc<std::sync::atomic::AtomicU64>>,
    context_sample: Arc<std::sync::atomic::AtomicU64>,
    dispatch: Option<Arc<crate::StepDispatch>>,
    input_control: Arc<crate::TurnInputControl>,
    clock: Arc<dyn Clock>,
    cache_observations: mpsc::Sender<CacheRequestObservation>,
    fence: FenceSlot,
    measure_native_finalization: bool,
    cache_rebuild: bool,
    stable_prefix: Option<StableDeveloperPrefix>,
) -> Result<StepModelOutput, StepFailure> {
    if cancel.is_cancelled() { return Err(ProviderError::Cancelled.into()); }
    if cache_rebuild && req.thinking != ThinkingLevel::Persistent {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            _ = backend.at_cache_rebuild(&req.provider_id) => {},
        }
    }

    // The HTTP adapter retries opening the stream. Only retry *after* output here,
    // before the actor can admit any of this attempt's tools. Never replay a CLI turn.
    let mut delays = [250, 750].into_iter().enumerate();
    let mut dispatch = dispatch;
    let mut attempt = req.clone();
    loop {
        let meter = hot::StepMeter {
            meter: harness_store::metering::RequestMeter::new(store.clone(), &attempt, epoch),
            native_fence: measure_native_finalization.then(|| fence.clone()),
        };
        let stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
            res = backend.run_step_with_dispatch(attempt, cancel.clone(), dispatch.clone(),
                input_control.clone(), stable_prefix.clone()) => res?,
        };
        // A delivered next-step input is already in req; never claim it twice.
        if let Some(plan) = dispatch.take() { plan.confirm()?; }
        let failure = match collect_step(stream, cancel.clone(), meter, store.clone(), bg_context_sink.clone(),
            context_sample.clone(), clock.clone(), cache_observations.clone(), fence.clone(),
            StepModelOutput::default(), false).await {
            Ok(output) => return Ok(output),
            Err(failure) => failure,
        };
        if !matches!(failure.error, ProviderError::Transport { retryable: true, .. })
            || (failure.text.is_empty() && failure.reasoning_text.is_empty() && !failure.had_calls)
            || backend.input_boundary(&req.session_id, &req.provider_id, &req.run_id) != InputBoundary::Api
            || req.thinking == ThinkingLevel::Persistent || input_control.fenced_state().is_none()
        {
            return Err(failure);
        }
        let Some((retry, ms)) = delays.next() else { return Err(failure); };
        tracing::warn!(step = %req.step_id, retry = retry + 1, delay_ms = ms, "retrying interrupted API stream");
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StepFailure { error: ProviderError::Cancelled, ..failure }),
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {},
        }
        backend.discard_step_output(&req.run_id, &failure.text, &failure.reasoning_text);
        context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
        attempt = req.clone();
        // Meter each wire attempt separately, without advancing the actor's tool loop.
        attempt.step_id = StepId(format!("{}-retry-{}", req.step_id.as_str(), retry + 1));
    }
}

const SAFETY_RETRY_CODE: &str = "SAFETY_BLOCK_RETRY";
const SAFETY_RETRY_EXHAUSTED_CODE: &str = "SAFETY_BLOCK_RETRY_EXHAUSTED";
const SAFETY_BLOCK_NOTICE_WINDOW: &str = "上一次请求被提供方安全策略拦截，已切换到新窗口，请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and you are now in a new window. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";
const SAFETY_BLOCK_NOTICE_API: &str = "上一次请求被提供方安全策略拦截，被拦的那一步已丢弃。请根据台账继续原来的工作；若确认任务本身不该做，调用 report_safety_block 说明原因并停止。\n\nThe previous request was blocked by the provider's safety policy and that step was discarded. Continue the original work from the ledger; if you are sure the task itself should not be done, call report_safety_block with the reason and stop.";

#[test]
fn partial_receipt_prunes_only_delivered_child() {
    let dir=tempfile::tempdir().unwrap();
    let store=harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO job_notification(id,session_id,kind,payload,created_at,delivered_at) VALUES ('a','s','job.subagent','{}',1,2),('b','s','job.subagent','{}',1,NULL);")?;
        Ok(())
    }).unwrap();
    let mut req=TurnRequest::new("A</task-notification>\nB</task-notification>\nhint");
    req.job_notification_ids=vec!["a".into(),"b".into()];
    req.job_notification_meta=Some(serde_json::json!({"kind":"job.subagent","jobs":[{"summary":"A"},{"summary":"B","applied_file_changes":2}]}));
    prune_read_reports(&store,"s",&mut req).unwrap();
    assert_eq!(req.job_notification_ids,vec!["b"]);
    assert_eq!(req.user_input,"B</task-notification>\nhint");
    assert_eq!(req.job_notification_meta.unwrap()["applied_file_changes"],2);
}

fn prune_read_reports(store: &harness_store::Store, sid: &str, request: &mut TurnRequest) -> Result<(),RuntimeError> {
    let ids = &mut request.job_notification_ids;
    let Some(meta) = request.job_notification_meta.as_mut().filter(|m| m["kind"] == "job.subagent" && ids.len()>1) else {return Ok(())};
    let keep = store.read_with(|c| harness_store::job_notifications::pending_receipt_indices(c,sid,ids))?;
    if keep.len()==ids.len() {return Ok(())}
    if keep.is_empty() {return Err(RuntimeError::JobWakeDeferred)}
    // Field bodies are escaped; only the renderer emits the closing delimiter.
    let parts:Vec<_>=request.user_input.split_inclusive("</task-notification>\n").collect();
    let jobs=meta["jobs"].as_array().filter(|jobs|jobs.len()==ids.len() && parts.len()>=ids.len()).ok_or(RuntimeError::JobWakeDeferred)?;
    let mut prompt:String=keep.iter().map(|&i| parts[i]).collect();
    prompt.push_str(&parts[ids.len()..].concat());
    let kept:Vec<_>=keep.iter().map(|&i|jobs[i].clone()).collect();
    *ids=keep.iter().map(|&i|ids[i].clone()).collect();
    let mut next=kept[0].clone();
    next["kind"]=meta["kind"].clone(); next["created_at"]=meta["created_at"].clone();
    next["id"]=serde_json::json!(ids[0]);
    next["summary"]=serde_json::json!(kept.iter().filter_map(|j|j["summary"].as_str()).collect::<Vec<_>>().join(" · "));
    next["applied_file_changes"]=serde_json::json!(kept.iter().fold(0u64,|n,j|n.saturating_add(j["applied_file_changes"].as_u64().unwrap_or_default())));
    if kept.len()>1 { next["jobs"]=serde_json::Value::Array(kept); }
    *meta=next;
    request.user_content=vec![Block::Text{text:prompt.clone()}];
    request.user_input=prompt;
    Ok(())
}

/// A failed request whose error text is the provider's safety-classifier block
/// (Claude Code CLI bridge: "API Error: ... safeguards flagged this message (https://www.anthropic.com/legal/aup)").
fn is_safety_block_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("safeguards flagged") || m.contains("anthropic.com/legal/aup")
}

/// A provider stop that means the safety classifier blocked the reply
/// (Anthropic stop_reason "refusal"; OpenAI finish_reason / incomplete_details.reason "content_filter").
fn is_safety_block(finish_reason: &str, native: Option<&str>) -> bool {
    [finish_reason, native.unwrap_or("")].iter().any(|raw| matches!(raw.to_ascii_lowercase().as_str(), "refusal" | "content_filter"))
}

/// Maps a provider stop/finish reason that means "output limit hit" to a stable label.
fn truncation_reason(finish_reason: &str, native: Option<&str>) -> Option<String> {
    for raw in [finish_reason, native.unwrap_or("")] {
        match raw.to_ascii_lowercase().as_str() {
            "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" => {
                return Some(raw.to_ascii_lowercase());
            }
            _ => {}
        }
    }
    None
}

async fn collect_step(
    mut stream: ModelStream, cancel: CancellationToken,
    mut meter: hot::StepMeter, store: Option<Arc<Store>>,
    bg_context_sink: Option<Arc<std::sync::atomic::AtomicU64>>, context_sample: Arc<std::sync::atomic::AtomicU64>,
    clock: Arc<dyn Clock>, cache_observations: mpsc::Sender<CacheRequestObservation>, fence: FenceSlot,
    initial: StepModelOutput, mut has_usage_checkpoints: bool,
) -> Result<StepModelOutput, StepFailure> {

    let StepModelOutput { mut text, mut final_window_text_start, mut reasoning_text, mut native_items,
        mut tool_calls, mut last_usage, mut observed_request_usage, mut finished_normally,
        mut batch_boundary_end, mut truncated, mut safety_blocked } = initial;

    loop {
        let next_item = tokio::select! {
            biased;
            _ = cancel.cancelled() => Some(Err(ProviderError::Cancelled)),
            item = poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
        };

        match next_item {
            Some(Ok(ModelEvent::TextDelta { text: chunk })) => text.push_str(&chunk),
            Some(Ok(ModelEvent::ReasoningDelta { text: chunk })) => reasoning_text.push_str(&chunk),
            Some(Ok(ModelEvent::NativeItemCaptured { item })) => {
                if item.backend == "claude-bridge" && item.kind == "keeper_fence" {
                    let Some(deploy_id) = item.payload["deploy_id"].as_u64() else {
                        return Err(ProviderError::Protocol { message: "keeper fence lacks a deployment id".into() }.into());
                    };
                    // If the WAL write failed, the host will see no eligible fence and must
                    // abandon this deployment. Do not end the model turn for a storage error.
                    if meter.pause_at_fence().is_err() { continue; }
                    let snapshot = hot::FencedStep { identity: meter.handoff_identity(), backend: item.payload,
                        output: StepModelOutput { text: text.clone(), final_window_text_start,
                            reasoning_text: reasoning_text.clone(), native_items: native_items.clone(),
                            tool_calls: tool_calls.clone(), last_usage: last_usage.clone(),
                            observed_request_usage, finished_normally, batch_boundary_end, truncated: truncated.clone(), safety_blocked },
                        meter_usage: meter.usage.clone(), partial: meter.usage_is_partial,
                        actual_model: meter.actual_model.clone(), has_usage_checkpoints };
                    let wake = fence.park(deploy_id, snapshot);
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled.into()),
                        disposition = wake => if !matches!(disposition, Ok(hot::Disposition::Resume)) {
                            return Err(ProviderError::Cancelled.into());
                        },
                    }
                    meter.resume_after_fence(store.clone());
                    continue;
                }
                if item.kind == "response_observation" {
                    meter.observe_response(&item.payload, tool_calls.iter().map(|call|(call.call_id.as_str(),call.name.as_str())));
                    continue; // Measurement metadata never enters the model history.
                }
                if item.kind == "request_backend" {
                    meter.observe_effective_route(&item.payload);
                }
                if item.backend == "chatgpt" && item.kind == "metering_account" {
                    meter.observe_effective_account(item.payload["account_ref"].as_str());
                    continue; // Do not attach account metadata to conversation history.
                }
                if item.kind == "actual_model" { meter.actual_model = item.payload["model"].as_str().map(str::to_owned); }
                if item.backend == "responses" && item.kind == "service_tier" {
                    if let Some(tier) = item.payload["service_tier"].as_str() { meter.service_tier = Some(tier.to_owned()); }
                    meter.requested_service_tier = item.payload["requested_service_tier"].as_str().map(str::to_owned);
                }
                if item.backend == "claude-bridge" && item.kind == "window_handoff" {
                    // Keep public history intact, but only the latest native window can give the final report.
                    final_window_text_start = text.len();
                    context_sample.store(0, std::sync::atomic::Ordering::Relaxed);
                    // Signed native thinking blocks cannot be carried into a different session.
                    native_items.retain(|previous: &harness_types::NativeItem| !matches!(previous.kind.as_str(), "thinking" | "redacted_thinking"));
                }
                native_items.push(item);
            }
            Some(Ok(ModelEvent::Usage { usage })) => {
                last_usage = Some(match last_usage.take() {
                    None => usage,
                    Some(prev) => TokenUsage {
                        input_tokens: prev.input_tokens.max(usage.input_tokens),
                        output_tokens: prev.output_tokens.max(usage.output_tokens),
                        cache_read_tokens: prev.cache_read_tokens.max(usage.cache_read_tokens),
                        cache_write_tokens: prev.cache_write_tokens.max(usage.cache_write_tokens),
                        reasoning_tokens: match (prev.reasoning_tokens, usage.reasoning_tokens) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        },
                        cache_write_known: prev.cache_write_known || usage.cache_write_known,
                        cache_write_5m_tokens: usage
                            .cache_write_5m_tokens
                            .or(prev.cache_write_5m_tokens),
                        cache_write_1h_tokens: usage
                            .cache_write_1h_tokens
                            .or(prev.cache_write_1h_tokens),
                        cache_write_30m_tokens: usage.cache_write_30m_tokens.or(prev.cache_write_30m_tokens),
                        cache_write_12h_tokens: usage.cache_write_12h_tokens.or(prev.cache_write_12h_tokens),
                        quota_bucket_id: usage.quota_bucket_id.or(prev.quota_bucket_id),
                    },
                });
                if let (Some(sink), Some(usage)) = (&bg_context_sink, &last_usage) {
                    let sample = context_sample.load(std::sync::atomic::Ordering::Relaxed);
                    sink.store(
                        if sample > 0 { sample } else { compute_handoff_input_usage(usage).total_input_tokens },
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                let changed = meter.usage_is_partial || meter.usage != last_usage;
                meter.usage = last_usage.clone();
                meter.usage_is_partial = false;
                if has_usage_checkpoints && changed {
                    meter.checkpoint();
                }
            }
            Some(Ok(ModelEvent::ContextSnapshot { input_tokens })) => {
                if input_tokens > 0 {
                    context_sample.store(input_tokens, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Some(Ok(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                // Timestamp the per-request sample before handing it back to the actor.
                let at = crate::clock_util::now(clock.as_ref());
                let identity = if observed_request_usage {
                    None
                } else {
                    native_items.iter().find(|item| item.kind == "request_backend").cloned()
                };
                observed_request_usage = true;
                let observation = CacheRequestObservation {
                    at, read: cache_read_tokens, write: cache_write_tokens, identity,
                };
                let _ = cache_observations.send(observation).await;
            }
            Some(Ok(ModelEvent::PartialUsage { usage })) => {
                // PartialUsage sums every request in the turn (claude bridge), so it is
                // cumulative input, not the current context. Only the per-request
                // ContextSnapshot sample may feed the behavior gate; otherwise leave the sink.
                if let (Some(sink), Some(tokens)) = (
                    &bg_context_sink,
                    partial_usage_gate_context(context_sample.load(std::sync::atomic::Ordering::Relaxed)),
                ) {
                    sink.store(tokens, std::sync::atomic::Ordering::Relaxed);
                }
                if last_usage.is_none() && meter.usage.as_ref() != Some(&usage) {
                    meter.usage = Some(usage);
                    meter.usage_is_partial = true;
                    has_usage_checkpoints = true;
                    meter.checkpoint();
                }
            }
            Some(Ok(ModelEvent::ToolCall {
                call_id,
                name,
                input,
            })) => {
                tool_calls.push(CollectedToolCall {
                    call_id,
                    name,
                    input,
                });
            }
            Some(Ok(ModelEvent::Finished { finish_reason, native_finish_reason })) => {
                batch_boundary_end = native_finish_reason.as_deref() == Some("harness_batch_boundary_end");
                finished_normally = matches!(finish_reason.as_str(), "stop" | "end_turn" | "stop_sequence");
                truncated = truncation_reason(&finish_reason, native_finish_reason.as_deref());
                safety_blocked = is_safety_block(&finish_reason, native_finish_reason.as_deref());
                break;
            }
            None => break,
            Some(Err(error)) => return Err(StepFailure {
                error, text, reasoning_text, had_calls: !tool_calls.is_empty(),
            }),
        }
    }

    if let Some(usage) = &last_usage {
        native_items.push(harness_types::NativeItem { backend:meter.effective_provider().to_owned(), kind:"token_usage".into(), payload:serde_json::json!(usage) });
    }
    Ok(StepModelOutput {
        native_items,
        text,
        final_window_text_start,
        reasoning_text,
        tool_calls,
        last_usage,
        observed_request_usage,
        finished_normally,
        batch_boundary_end,
        truncated,
        safety_blocked,
    })
}

fn parse_effort_selector(input: &Value) -> Result<ModelSelector, String> {
    let obj = input
        .as_object()
        .ok_or_else(|| "INVALID_ARGUMENT: effort input must be a JSON object".to_string())?;

    // 严格按 DESIGN.md 6.3 effort schema 校验键名，拒绝未知字段（含旧别名 explicit_model）。
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "tier" | "model" | "thinking" | "duration" | "reason"
        ) {
            return Err(format!(
                "INVALID_ARGUMENT: unknown field '{key}' in effort tool input"
            ));
        }
    }

    if let Some(reason_val) = obj.get("reason") {
        if !reason_val.is_null() && !reason_val.is_string() {
            return Err("INVALID_ARGUMENT: effort field 'reason' must be a string".to_string());
        }
    }

    let tier = match obj.get("tier") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<Tier>(v.clone())
                .map_err(|e| format!("INVALID_ARGUMENT: invalid 'tier': {e}"))?,
        ),
        _ => None,
    };

    let explicit_model = match obj.get("model") {
        Some(v) if !v.is_null() => {
            let s = v.as_str().ok_or_else(|| {
                "INVALID_ARGUMENT: effort field 'model' must be a string".to_string()
            })?;
            Some(s.to_string())
        }
        _ => None,
    };

    let thinking = match obj.get("thinking") {
        Some(v) if !v.is_null() => Some(
            serde_json::from_value::<ThinkingLevel>(v.clone())
                .map_err(|e| format!("INVALID_ARGUMENT: invalid 'thinking': {e}"))?,
        ),
        _ => None,
    };

    let duration = match obj.get("duration") {
        Some(v) if !v.is_null() => serde_json::from_value::<OverrideDuration>(v.clone())
            .map_err(|e| format!("INVALID_ARGUMENT: invalid 'duration': {e}"))?,
        _ => OverrideDuration::Turn,
    };

    Ok(ModelSelector {
        tier,
        explicit_model,
        thinking,
        duration,
    })
}

fn estimate_local_window_tokens(
    engine: Option<&TowerEngine>,
    window_messages: &[Message],
) -> u64 {
    // A restart may not know the final provider prefix, but known message
    // blocks must have the same weights as assembly (including image refs).
    let msg_tokens: u64 = window_messages.iter().map(harness_context::estimate_message_tokens).sum();
    let layer3_tokens = engine
        .and_then(|e| e.state().sealed_layer3_text.as_deref())
        .map(estimate_tokens)
        .unwrap_or(0);
    msg_tokens.saturating_add(layer3_tokens)
}

pub(crate) fn now_unix_ms_actor() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn to_preflight_gate_status(status: Option<PreflightCompileStatus>) -> PreflightGateStatus {
    match status {
        None => PreflightGateStatus::NotRun,
        Some(PreflightCompileStatus::Passed) => PreflightGateStatus::Passed,
        Some(PreflightCompileStatus::Failed) => PreflightGateStatus::Failed {
            diagnostics: vec!["preflight compile/typecheck failed".to_string()],
        },
        Some(PreflightCompileStatus::Skipped) => PreflightGateStatus::SkippedTimeout,
    }
}

#[cfg(test)]
mod partial_usage_gate_tests {
    use super::partial_usage_gate_context;

    #[test]
    fn cumulative_partial_usage_without_sample_does_not_feed_gate() {
        // No per-request sample yet: cumulative input must not reach the gate sink.
        assert_eq!(partial_usage_gate_context(0), None);
    }

    #[test]
    fn current_context_sample_feeds_gate_even_when_cumulative_is_larger() {
        // Low current context (20k) stays below the 60k/90k gate thresholds.
        assert_eq!(partial_usage_gate_context(20_000), Some(20_000));
        // High current context still crosses them.
        assert!(partial_usage_gate_context(95_000).is_some_and(|t| t >= 90_000));
    }
}

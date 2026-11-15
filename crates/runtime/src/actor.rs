//! 会话 Actor 状态机与单任务消息循环（SPEC 0, 1.4, 3.2, W05）。
//! Session Actor state machine and single-task message loop (SPEC 0, 1.4, 3.2, W05).
//!
//! - 单任务持有全部会话可变状态（`SessionActorState`、`TierRouter`、`SlumpGuard`、待处理队列），无锁串行化回合；
//! - `CancelActiveTurn` 与 `GetSnapshot` 通过 `tokio::select!` 立即响应，绝不被运行中步骤或门禁等待阻塞；
//! - 回合结束时（无论成功、失败或取消）100% 调用 `TierRouter::on_turn_finished` 归还临时借调档位，
//!   并在 `Succeeded` 路径按 `evaluate_idle_squash_policy` 保护只读探查热缓存。

use std::collections::VecDeque;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_core::Stream;
use harness_types::events::{PreflightCompileStatus, RunStatus};
use harness_types::features::tool_surface;
use harness_types::{
    BlobRef, Block, CallId, DeviceId, EphemeralNotification, EpochId, HarnessFeatures, InputId,
    Message, MessageId, ModelEvent, ModelSelector, OverrideDuration, PersistentEvent,
    PreparedRequest, Provenance, ProviderError, ProviderId, QuotaBucketId, RejectionError,
    RequestCapabilities, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cache_guard::{
    CacheDowngradeEvent, CacheInvalidationGuard, CapabilityDowngradeStore, Clock,
    PersistDowngradeTask,
};
use crate::persistence::{Dispatch, Operation, PersistenceWorker};
use crate::policy::{
    evaluate_idle_squash_policy, IdleSquashContext, SquashDecision, SquashSkipReason,
};
use crate::slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal};
use crate::tier_router::{
    OverrideOutcome, ResolvedModelTarget, RoutingMode, TierRouter, TierRouterConfig,
    TierRouterError,
};

/// `run.finished.reason` 常量：正常完成 / Standard `run.finished.reason` for normal completion.
pub const RUN_FINISHED_REASON_SUCCEEDED: &str = "succeeded";
/// `run.finished.reason` 常量：模型返回空响应（无有效文本且无工具调用）/ `run.finished.reason` for empty model response.
pub const RUN_FINISHED_REASON_EMPTY_RESPONSE: &str = "empty_model_response";
/// `run.finished.reason` 常量：回合被取消 / `run.finished.reason` for cancelled turn.
pub const RUN_FINISHED_REASON_CANCELLED: &str = "cancelled";
/// `run.finished.reason` 常量：回合失败默认原因 / Default `run.finished.reason` for failed turn.
pub const RUN_FINISHED_REASON_FAILED: &str = "failed";
/// 默认排队回合上限（防止无界队列内存增长）/ Default bounded queue capacity for pending turns.
pub const DEFAULT_MAX_PENDING_TURNS: usize = 64;
/// 关闭收敛截止时间（超时报告未收敛并继续监管）/ Shutdown deadline, not an I/O cancellation guarantee.
const SHUTDOWN_ABORT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_INITIALIZATION_BYTE_BUDGET: usize = 1024 * 1024;

/// 零生命周期异步 Future 别名（SPEC 3.2）/ Lifetime-free boxed future alias (SPEC 3.2).
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 无状态模型事件流（SPEC 3.2）/ Streaming model event stream (SPEC 3.2).
pub type ModelStream =
    Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// 运行时后端抽象（无 `'a` 生命周期）/ Runtime model backend trait (lifetime-free).
pub trait RuntimeBackend: Send + Sync + 'static {
    /// 声明后端能力 / Return capability flags for this backend.
    fn capabilities(&self) -> RequestCapabilities;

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
}

impl ToolExecResult {
    /// 构造成功的只读工具结果 / Construct a successful read-only tool result.
    pub fn ok_readonly(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            applied_file_changes: 0,
            squash_requested: false,
            tracked_op_succeeded: false,
            preflight_status: None,
            slump_signal: None,
        }
    }

    /// 标记本次调用（例如 `Compact2` 下的 `run_code`）内部执行了成功的 `h.edit`/`h.bash` 操作。
    /// Mark that this tool call executed a successful tracked op (`h.edit`/`h.bash`).
    // TODO(W12): W12 工具层接入 `Compact2` 时在此设置真实内部受追踪操作成功信号。
    // TODO(W12): W12 tool runner will populate `tracked_op_succeeded` from `run_code` inner ops.
    pub fn with_tracked_op_succeeded(mut self, succeeded: bool) -> Self {
        self.tracked_op_succeeded = succeeded;
        self
    }
}

/// 工具执行器抽象（无 `'a` 生命周期）/ Host tool runner trait (lifetime-free).
pub trait ToolRunner: Send + Sync + 'static {
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult>;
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
    /// Only successful shutdown guarantees zero subsequent persistence effects.
    /// Timeout retains supervision; already dispatched synchronous I/O may finish.
    #[error(
        "session shutdown has not converged; in-flight persistence may still have side effects"
    )]
    ShutdownNotConverged,
    #[error("rejected: {0}")]
    Rejected(#[from] RejectionError),
    #[error("max steps per turn ({0}) exceeded")]
    MaxStepsExceeded(usize),
    #[error("capability downgrade store i/o error: {0}")]
    DowngradeStoreIo(String),
    #[error("pending turn queue full (capacity {capacity})")]
    QueueFull { capacity: usize },
    #[error("effort override conflict on queued turn '{input_id}': request already specifies an override")]
    EffortOverrideConflict { input_id: String },
}

/// 会话 Actor 启动配置 / Configuration used to spawn a `SessionActor`.
#[derive(Clone)]
pub struct SessionActorConfig {
    pub session_id: SessionId,
    pub features: HarnessFeatures,
    pub router_config: TierRouterConfig,
    pub estimated_window_tokens: u64,
    pub max_steps_per_turn: usize,
    pub max_pending_turns: usize,
    initialization_byte_budget: usize,
    downgrade_store: Option<(Arc<dyn CapabilityDowngradeStore>, String, Arc<dyn Clock>)>,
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
            max_steps_per_turn: 32,
            max_pending_turns: DEFAULT_MAX_PENDING_TURNS,
            initialization_byte_budget: DEFAULT_INITIALIZATION_BYTE_BUDGET,
            downgrade_store: None,
        }
    }

    /// 设置排队回合上限（反压保护）/ Set max queued pending turns capacity.
    pub fn with_max_pending_turns(mut self, max_pending_turns: usize) -> Self {
        self.max_pending_turns = max_pending_turns;
        self
    }

    /// Bound retained initialization commands by owned allocation bytes (default 1 MiB).
    pub fn with_initialization_byte_budget(mut self, bytes: usize) -> Self {
        self.initialization_byte_budget = bytes;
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
}

/// 提交给会话 Actor 的回合请求 / Turn submission payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub user_input: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_selector: Option<ModelSelector>,
    pub explicit_squash_requested: bool,
    pub has_tx_start_checkpoint: bool,
    pub system_layers: Vec<String>,
    pub max_output_tokens: u64,
}

impl TurnRequest {
    /// 构造标准回合请求 / Construct a standard turn request.
    pub fn new(user_input: impl Into<String>) -> Self {
        Self {
            user_input: user_input.into(),
            override_selector: None,
            explicit_squash_requested: false,
            has_tx_start_checkpoint: true,
            system_layers: Vec::new(),
            max_output_tokens: 4096,
        }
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
}

enum ActorCommand {
    SubmitTurn {
        request: TurnRequest,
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
    CancelActiveTurn {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    ClearCapabilityDowngrade {
        provider_id: ProviderId,
        model_id: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ClearAllCapabilityDowngrades {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<SessionActorSnapshot, RuntimeError>>,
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

impl SessionActorHandle {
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
        let router = TierRouter::new_with_guard(
            config.router_config.clone(),
            CacheInvalidationGuard::new(),
        )?;
        let (tx, rx) = mpsc::channel(64);
        let (shutdown_status_tx, shutdown_status) = watch::channel(None);
        let persistence = config
            .downgrade_store
            .as_ref()
            .map(|(store, _, _)| PersistenceWorker::start(store))
            .transpose()?;
        let actor = SessionActor {
            session_id: config.session_id,
            state: SessionActorState::Idle,
            features: config.features,
            tier_router: router,
            slump_guard: SlumpGuard::new(),
            estimated_window_tokens: config.estimated_window_tokens,
            max_steps_per_turn: config.max_steps_per_turn,
            max_pending_turns: config.max_pending_turns,
            backend,
            tools,
            pending_store_init: config.downgrade_store,
            persistence,
            shutdown_status: shutdown_status_tx,
            initialization_byte_budget: config.initialization_byte_budget,
            pending_turns: VecDeque::new(),
            active_turn: None,
            hot_cache_preserved: true,
            completed_turns: 0,
            next_run_seq: 1,
            next_input_seq: 1,
            next_msg_seq: 1,
            startup_warnings_emitted: false,
            next_step_routing_mode: RoutingMode::InPlace,
            pending_once_override: None,
        };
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
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        Ok(reply_rx)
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
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::SetEffort {
                selector,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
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

    /// 获取当前 Actor 状态快照 / Fetch a point-in-time snapshot of the actor state.
    pub async fn snapshot(&self) -> Result<SessionActorSnapshot, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::Snapshot { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// Stop admission immediately and supervise all tasks to completion. Only Ok
    /// guarantees no subsequent persistence effects. ShutdownNotConverged means
    /// already dispatched synchronous I/O may finish later; repeated shutdown
    /// observes the shared status, never mistakes a closed mailbox for success.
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
    request: TurnRequest,
    reply: oneshot::Sender<Result<TurnOutcome, RuntimeError>>,
}

#[derive(Debug)]
struct StepModelOutput {
    text: String,
    tool_calls: Vec<CollectedToolCall>,
    last_usage: Option<TokenUsage>,
}

#[derive(Clone, Debug)]
struct CollectedToolCall {
    call_id: CallId,
    name: String,
    input: Value,
}

struct PendingDowngradeTurnState {
    output: StepModelOutput,
    event: CacheDowngradeEvent,
}

enum InFlightPhase {
    RunningStep(JoinHandle<Result<StepModelOutput, ProviderError>>),
    RunningTools(JoinHandle<Vec<(CollectedToolCall, ToolExecResult)>>),
    PersistingDowngrade(JoinHandle<(PendingDowngradeTurnState, Result<(), String>)>),
}

struct ActiveTurn {
    run_id: RunId,
    request: TurnRequest,
    reply: Option<oneshot::Sender<Result<TurnOutcome, RuntimeError>>>,
    cancel: CancellationToken,
    phase: InFlightPhase,
    messages: Vec<Message>,
    assistant_text: String,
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
    last_executed_target: Option<ResolvedModelTarget>,
    override_outcomes: Vec<OverrideOutcome>,
    slump_escalations: Vec<SlumpEscalation>,
    cache_downgrades: Vec<CacheDowngradeEvent>,
    warnings: Vec<EphemeralNotification>,
    rejections: Vec<RejectionError>,
    tool_outputs: Vec<ToolOutputRecord>,
    events: Vec<PersistentEvent>,
}

struct SessionActor<B, T> {
    session_id: SessionId,
    state: SessionActorState,
    features: HarnessFeatures,
    tier_router: TierRouter,
    slump_guard: SlumpGuard,
    estimated_window_tokens: u64,
    max_steps_per_turn: usize,
    max_pending_turns: usize,
    backend: Arc<B>,
    tools: Arc<T>,
    pending_store_init: Option<(Arc<dyn CapabilityDowngradeStore>, String, Arc<dyn Clock>)>,
    persistence: Option<PersistenceWorker>,
    shutdown_status: watch::Sender<Option<Result<(), RuntimeError>>>,
    initialization_byte_budget: usize,
    pending_turns: VecDeque<QueuedTurn>,
    active_turn: Option<ActiveTurn>,
    hot_cache_preserved: bool,
    completed_turns: u64,
    next_run_seq: u64,
    next_input_seq: u64,
    next_msg_seq: u64,
    startup_warnings_emitted: bool,
    next_step_routing_mode: RoutingMode,
    pending_once_override: Option<ModelSelector>,
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    async fn run_loop(mut self, mut rx: mpsc::Receiver<ActorCommand>) {
        let mut shutdown_reply: Option<oneshot::Sender<()>> = None;
        let mut early_cmds: VecDeque<ActorCommand> = VecDeque::new();

        // The same dedicated worker owns load/write/clear and its path reservation.
        if let Some((store, version, clock)) = self.pending_store_init.take() {
            let (loaded_tx, mut loaded_rx) = oneshot::channel();
            let load_store = Arc::clone(&store);
            let load_version = version.clone();
            let load_clock = Arc::clone(&clock);
            self.persistence
                .as_ref()
                .expect("persistence worker")
                .enqueue(Operation::Load, move |dispatch| {
                    if matches!(dispatch, Dispatch::Run) {
                        let _ = loaded_tx.send(load_store.load(&load_version, load_clock.now_ms()));
                    }
                });
            let mut early_bytes = 0usize;
            let mut early_turns = 0usize;
            let mut aborted_during_init = false;
            loop {
                tokio::select! {
                    res = &mut loaded_rx => {
                        match res {
                            Ok(loaded) => self.tier_router.cache_guard_mut().apply_loaded_state(
                                version, clock, store, loaded,
                            ),
                            Err(_) => aborted_during_init = true,
                        }
                        break;
                    }
                    maybe_cmd = rx.recv() => {
                        match maybe_cmd {
                            Some(ActorCommand::Shutdown { reply }) => {
                                // Close before any await, including a slow initialization load.
                                rx.close();
                                shutdown_reply = Some(reply);
                                aborted_during_init = true;
                                break;
                            }
                            Some(other) => {
                                let bytes = initialization_command_bytes(&other);
                                let is_turn = matches!(other, ActorCommand::SubmitTurn { .. });
                                if early_cmds.len() >= self.max_pending_turns.max(1)
                                    || (is_turn && early_turns >= self.max_pending_turns)
                                    || bytes > self.initialization_byte_budget.saturating_sub(early_bytes)
                                {
                                    reply_error_to_command(other, RuntimeError::QueueFull {
                                        capacity: self.max_pending_turns,
                                    });
                                } else {
                                    early_bytes += bytes;
                                    early_turns += usize::from(is_turn);
                                    early_cmds.push_back(other);
                                }
                            }
                            None => {
                                rx.close();
                                aborted_during_init = true;
                                break;
                            }
                        }
                    }
                }
            }
            if aborted_during_init {
                while let Some(early) = early_cmds.pop_front() {
                    reply_closed_to_command(early);
                }
                self.shutdown_and_drain(&mut rx).await;
                if let Some(tx) = shutdown_reply.take() {
                    let _ = tx.send(());
                }
                return;
            }
        }

        while let Some(early) = early_cmds.pop_front() {
            if let Some(sr) = self.handle_command(early).await {
                shutdown_reply = sr;
                self.shutdown_and_drain(&mut rx).await;
                if let Some(tx) = shutdown_reply.take() {
                    let _ = tx.send(());
                }
                return;
            }
        }

        loop {
            match self.active_turn.take() {
                None => match rx.recv().await {
                    Some(cmd) => {
                        if let Some(sr) = self.handle_command(cmd).await {
                            shutdown_reply = sr;
                            break;
                        }
                    }
                    None => break,
                },
                Some(mut turn) => {
                    tokio::select! {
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
                        res = poll_inflight(&mut turn.phase) => {
                            self.on_inflight_completed(turn, res).await;
                        }
                    }
                }
            }
        }

        self.shutdown_and_drain(&mut rx).await;
        if let Some(tx) = shutdown_reply {
            let _ = tx.send(());
        }
    }

    async fn shutdown_and_drain(&mut self, rx: &mut mpsc::Receiver<ActorCommand>) {
        rx.close();
        // Stop dispatch before waiting for anything. Queued jobs are rejected,
        // never flushed on shutdown. An already admitted synchronous job may finish.
        if let Some(worker) = self.persistence.as_mut() {
            worker.stop();
        }
        let mut phase = self.active_turn.take().map(|mut turn| {
            turn.cancel.cancel();
            let _ = self.tier_router.on_turn_finished();
            if let Some(reply) = turn.reply.take() {
                let _ = reply.send(Err(RuntimeError::ActorClosed));
            }
            turn.phase
        });
        self.pending_once_override = None;
        while let Some(queued) = self.pending_turns.pop_front() {
            let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
        }
        while let Some(rem) = rx.recv().await {
            reply_closed_to_command(rem);
        }
        self.state = SessionActorState::Closed;
        let persistence = &mut self.persistence;
        let converge = async {
            if let Some(phase) = phase.as_mut() {
                match phase {
                    InFlightPhase::RunningStep(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::RunningTools(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                    InFlightPhase::PersistingDowngrade(h) => {
                        h.abort();
                        let _ = h.await;
                    }
                }
            }
            if let Some(worker) = persistence.as_mut() {
                worker.join().await;
            }
        };
        tokio::pin!(converge);
        if tokio::time::timeout(SHUTDOWN_ABORT_TIMEOUT, &mut converge)
            .await
            .is_err()
        {
            self.shutdown_status
                .send_replace(Some(Err(RuntimeError::ShutdownNotConverged)));
            // Keep the future and every handle, rather than detach/forget them.
            // Only successful shutdown guarantees zero later persistence effects.
            converge.await;
        }
        self.shutdown_status.send_replace(Some(Ok(())));
    }

    async fn handle_command(&mut self, cmd: ActorCommand) -> Option<Option<oneshot::Sender<()>>> {
        match cmd {
            ActorCommand::SubmitTurn { request, reply } => {
                let input_id = InputId(format!("input-{}", self.next_input_seq));
                self.next_input_seq += 1;
                if self.active_turn.is_some() {
                    if self.pending_turns.len() >= self.max_pending_turns {
                        let _ = reply.send(Err(RuntimeError::QueueFull {
                            capacity: self.max_pending_turns,
                        }));
                    } else {
                        self.pending_turns.push_back(QueuedTurn {
                            input_id,
                            request,
                            reply,
                        });
                    }
                } else {
                    let _ = self.try_start_turn(QueuedTurn {
                        input_id,
                        request,
                        reply,
                    });
                }
                None
            }
            ActorCommand::SetEffort { selector, reply } => {
                let caps = self.backend.capabilities();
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
                        turn.override_outcomes.push(outcome.clone());
                    }
                }
                let _ = reply.send(res);
                None
            }
            ActorCommand::UpdateBaseline { selector, reply } => {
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
                self.tier_router.notify_all_context_compacted();
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::UpdateFeatures { features, reply } => {
                if !features.enable_anti_slump {
                    self.slump_guard.reset();
                }
                self.features = features;
                let _ = reply.send(Ok(()));
                None
            }
            ActorCommand::CancelActiveTurn { reply } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    self.state = SessionActorState::Cancelling;
                    turn.cancel.cancel();
                    let _ = reply.send(Ok(true));
                } else {
                    let _ = reply.send(Ok(false));
                }
                None
            }
            ActorCommand::ClearCapabilityDowngrade {
                provider_id,
                model_id,
                reply,
            } => {
                if self
                    .persistence
                    .as_ref()
                    .is_some_and(|worker| !worker.available())
                {
                    let _ = reply.send(Err(RuntimeError::QueueFull {
                        capacity: crate::persistence::CAPACITY,
                    }));
                } else if let Some((store, version, now_ms)) = self
                    .tier_router
                    .clear_capability_downgrade_in_memory(&provider_id, &model_id)
                {
                    let key =
                        crate::cache_guard::ModelChannelKey::new(provider_id.clone(), &model_id);
                    self.persistence
                        .as_ref()
                        .expect("persistence worker")
                        .enqueue(Operation::Clear(key), move |dispatch| {
                            let result = match dispatch {
                                Dispatch::Run => store
                                    .clear_channel(&provider_id, &model_id, &version, now_ms)
                                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string())),
                                Dispatch::Rejected(error) => Err(error),
                                Dispatch::Obsolete => unreachable!("clear cannot be obsolete"),
                            };
                            let _ = reply.send(result);
                        });
                } else {
                    let _ = reply.send(Ok(()));
                }
                None
            }
            ActorCommand::ClearAllCapabilityDowngrades { reply } => {
                if self
                    .persistence
                    .as_ref()
                    .is_some_and(|worker| !worker.available())
                {
                    let _ = reply.send(Err(RuntimeError::QueueFull {
                        capacity: crate::persistence::CAPACITY,
                    }));
                } else if let Some(store) =
                    self.tier_router.clear_all_capability_downgrades_in_memory()
                {
                    self.persistence
                        .as_ref()
                        .expect("persistence worker")
                        .enqueue(Operation::ClearAll, move |dispatch| {
                            let result = match dispatch {
                                Dispatch::Run => store
                                    .clear_all()
                                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string())),
                                Dispatch::Rejected(error) => Err(error),
                                Dispatch::Obsolete => unreachable!("clear cannot be obsolete"),
                            };
                            let _ = reply.send(result);
                        });
                } else {
                    let _ = reply.send(Ok(()));
                }
                None
            }
            ActorCommand::Snapshot { reply } => {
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
                }));
                None
            }
            ActorCommand::Shutdown { reply } => Some(Some(reply)),
        }
    }

    fn try_start_turn(&mut self, queued: QueuedTurn) -> bool {
        if queued.request.user_input.trim().is_empty() {
            // 空输入边界拒绝，同时清理任何孤立的临时借调 / Reject empty input & clear dangling temp overrides.
            let _ = self.tier_router.on_turn_finished();
            self.next_step_routing_mode = RoutingMode::InPlace;
            self.state = SessionActorState::Idle;
            let _ = queued.reply.send(Err(RuntimeError::EmptyTurnInput));
            return false;
        }

        let caps = self.backend.capabilities();
        let mut initial_events = Vec::new();
        let mut initial_overrides = Vec::new();
        let effective_selector = queued.request.override_selector.clone().or_else(|| {
            if self.tier_router.active_override_duration().is_none() {
                self.pending_once_override.take()
            } else {
                None
            }
        });
        if let Some(selector) = effective_selector {
            match self
                .tier_router
                .apply_override(selector, &caps, self.estimated_window_tokens)
            {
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

        let active = self.tier_router.active().clone();
        initial_events.push(PersistentEvent::RunStarted {
            run_id: run_id.clone(),
            input_ids: vec![queued.input_id.clone()],
            epoch_id: EpochId("epoch-1".to_string()),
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

        let user_msg = self.make_message(
            Role::User,
            vec![Block::Text {
                text: queued.request.user_input.clone(),
            }],
            Provenance::User {
                device_id: DeviceId("local-device".to_string()),
            },
        );

        let cancel = CancellationToken::new();
        let explicit_squash = queued.request.explicit_squash_requested;
        let mut turn = ActiveTurn {
            run_id,
            request: queued.request,
            reply: Some(queued.reply),
            cancel,
            phase: InFlightPhase::RunningStep(tokio::spawn(async {
                Err(ProviderError::Protocol {
                    message: "uninitialized".to_string(),
                })
            })),
            messages: vec![user_msg],
            assistant_text: String::new(),
            steps_executed: 0,
            applied_file_changes: 0,
            explicit_squash_requested: explicit_squash,
            preflight_status: None,
            step_provider_id: active.provider_id,
            step_model_id: active.model_id,
            step_ran_with_once: false,
            step_routing_mode: RoutingMode::InPlace,
            reverted_in_turn: false,
            reverted_tier_name: None,
            last_executed_target: None,
            override_outcomes: initial_overrides,
            slump_escalations: Vec::new(),
            cache_downgrades: Vec::new(),
            warnings: initial_warnings,
            rejections: Vec::new(),
            tool_outputs: Vec::new(),
            events: initial_events,
        };

        self.launch_next_step(&mut turn);
        self.state = SessionActorState::Running;
        self.active_turn = Some(turn);
        true
    }

    fn start_next_queued_turn(&mut self) {
        while let Some(next) = self.pending_turns.pop_front() {
            if self.try_start_turn(next) {
                break;
            }
        }
    }

    fn launch_next_step(&mut self, turn: &mut ActiveTurn) {
        if let Some(pending_once) = self.pending_once_override.take() {
            let caps = self.backend.capabilities();
            match self
                .tier_router
                .apply_override(pending_once, &caps, self.estimated_window_tokens)
            {
                Ok(outcome) => {
                    self.next_step_routing_mode = outcome.routing_mode;
                    if outcome.previous != outcome.active {
                        turn.events.push(outcome.event.clone());
                    }
                    turn.override_outcomes.push(outcome);
                }
                Err(rej) => {
                    turn.rejections.push(rej);
                }
            }
        }
        let active = self.tier_router.active().clone();
        turn.last_executed_target = Some(active.clone());
        turn.step_provider_id = active.provider_id.clone();
        turn.step_model_id = active.model_id.clone();
        turn.step_ran_with_once =
            self.tier_router.active_override_duration() == Some(OverrideDuration::Once);
        // TODO(W08): W08 实现 `ShadowConsultAndInject` 旁路会诊隔离（不携带全量主线历史并发注入结果）。
        // TODO(W08): W08 will isolate shadow-consult requests from full main messages and inject summaries.
        turn.step_routing_mode = self.next_step_routing_mode;
        self.next_step_routing_mode = RoutingMode::InPlace;
        let step_num = turn.steps_executed + 1;
        let req = PreparedRequest {
            session_id: self.session_id.clone(),
            run_id: turn.run_id.clone(),
            step_id: StepId(format!("{}-step-{}", turn.run_id.0, step_num)),
            provider_id: active.provider_id.clone(),
            model_id: active.model_id.clone(),
            tier: active.tier,
            thinking: active.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", active.provider_id.0)),
            system_layers: turn.request.system_layers.clone(),
            messages: turn.messages.clone(),
            tools_schema: tool_surface(self.features.tool_surface_mode),
            max_output_tokens: turn.request.max_output_tokens,
        };

        let backend = Arc::clone(&self.backend);
        let cancel = turn.cancel.child_token();
        let handle = tokio::spawn(execute_backend_step(backend, req, cancel));
        turn.phase = InFlightPhase::RunningStep(handle);
    }

    async fn on_inflight_completed(&mut self, mut turn: ActiveTurn, res: InFlightDone) {
        match res {
            InFlightDone::Step(step_res) => {
                turn.steps_executed += 1;

                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }

                match step_res {
                    Err(ProviderError::Cancelled) => {
                        self.finish_turn(turn, RunStatus::Cancelled, None);
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        self.finish_turn(turn, RunStatus::Failed, Some(msg));
                    }
                    Ok(output) => {
                        if turn.step_routing_mode != RoutingMode::ShadowConsultAndInject {
                            if let Some(ref usage) = output.last_usage {
                                if let Some((alert, maybe_task)) =
                                    self.tier_router.observe_usage_deferred(
                                        &turn.step_provider_id,
                                        &turn.step_model_id,
                                        usage.cache_read_tokens,
                                    )
                                {
                                    if let Some(task) = maybe_task {
                                        let pending_state = PendingDowngradeTurnState {
                                            output,
                                            event: alert,
                                        };
                                        let key = crate::cache_guard::ModelChannelKey::new(
                                            task.provider_id().clone(),
                                            task.model_id(),
                                        );
                                        let (reply, result) = oneshot::channel();
                                        self.persistence
                                            .as_ref()
                                            .expect("persistence worker")
                                            .enqueue(Operation::Write(key), move |dispatch| {
                                                let res = match dispatch {
                                                    Dispatch::Run => {
                                                        task.execute().map_err(|e| e.to_string())
                                                    }
                                                    Dispatch::Obsolete => Ok(()),
                                                    Dispatch::Rejected(error) => {
                                                        Err(error.to_string())
                                                    }
                                                };
                                                let _ = reply.send(res);
                                            });
                                        // This task only waits for a reply; aborting it cannot
                                        // detach disk I/O, which is owned by the worker above.
                                        let handle = tokio::spawn(async move {
                                            let res = result.await.unwrap_or_else(|_| {
                                                Err("persistence worker failed".into())
                                            });
                                            (pending_state, res)
                                        });
                                        turn.phase = InFlightPhase::PersistingDowngrade(handle);
                                        self.active_turn = Some(turn);
                                        return;
                                    }
                                    turn.events.push(alert.persistent_event.clone());
                                    turn.warnings.push(alert.notification.clone());
                                    turn.cache_downgrades.push(alert);
                                }
                            }
                        }
                        self.continue_after_step_output(turn, output);
                        return;
                    }
                }
            }
            InFlightDone::PersistedDowngrade { state, res } => {
                let Some(mut state) = state else {
                    let err_msg = res
                        .err()
                        .unwrap_or_else(|| "downgrade persist task panicked".into());
                    self.finish_turn(turn, RunStatus::Failed, Some(err_msg));
                    return;
                };
                if let Err(err_msg) = res {
                    let pw = PersistDowngradeTask::make_persist_failed_warning(
                        &state.event.key.provider_id,
                        &state.event.key.model_id,
                        &err_msg,
                    );
                    state.event.persist_warning = Some(pw.clone());
                    turn.warnings.push(pw);
                }
                turn.events.push(state.event.persistent_event.clone());
                turn.warnings.push(state.event.notification.clone());
                turn.cache_downgrades.push(state.event);
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }
                self.continue_after_step_output(turn, state.output);
            }
            InFlightDone::ToolsPanicked(msg) => {
                self.finish_turn(turn, RunStatus::Failed, Some(msg));
            }
            InFlightDone::Tools(executed) => {
                if turn.cancel.is_cancelled() {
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
                for (tc, mut res) in executed {
                    if tc.input.get("squash_transaction").and_then(Value::as_bool) == Some(true) {
                        turn.explicit_squash_requested = true;
                    }

                    if tc.name == "effort" {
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

                    let mut escalation_record = None;
                    if let Some(sig) = res.slump_signal.take() {
                        let active_tier = self.tier_router.active().tier;
                        if let Some(esc) =
                            self.slump_guard
                                .observe_failure(&self.features, active_tier, sig)
                        {
                            let caps = self.backend.capabilities();
                            if let Some(ov) = self
                                .tier_router
                                .escalate_from_slump(&caps, self.estimated_window_tokens)
                            {
                                self.next_step_routing_mode = ov.routing_mode;
                                turn.events.push(ov.event.clone());
                                turn.override_outcomes.push(ov);
                            }
                            res.output = SlumpGuard::inject_header(&esc.header, &res.output);
                            turn.rejections.push(esc.rejection.clone());
                            turn.slump_escalations.push(esc.clone());
                            escalation_record = Some(esc);
                        }
                    } else if !res.is_error {
                        // TODO(W12): W12 工具层接入 `Compact2` 时在此消费内部 `h.edit`/`h.bash` 成功信号。
                        // TODO(W12): W12 will populate `tracked_op_succeeded` from `Compact2`/`run_code`.
                        if SlumpGuard::is_tracked_tool(&tc.name)
                            || res.tracked_op_succeeded
                            || res.applied_file_changes > 0
                        {
                            self.slump_guard.record_tracked_success();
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
                        artifact_ref: None,
                    });
                }

                let tool_msg =
                    self.make_message(Role::Tool, tool_result_blocks, Provenance::CoreSynthetic);
                turn.messages.push(tool_msg);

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

                self.state = SessionActorState::Running;
                self.launch_next_step(&mut turn);
                self.active_turn = Some(turn);
            }
        }
    }

    fn continue_after_step_output(&mut self, mut turn: ActiveTurn, output: StepModelOutput) {
        if !output.text.is_empty() {
            if !turn.assistant_text.is_empty() {
                turn.assistant_text.push('\n');
            }
            turn.assistant_text.push_str(&output.text);
        }

        if output.tool_calls.is_empty() {
            self.finish_turn(turn, RunStatus::Succeeded, None);
            return;
        }

        let mut blocks = Vec::new();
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
        let active = self.tier_router.active().clone();
        let assistant_msg = self.make_message(
            Role::Assistant,
            blocks,
            Provenance::Model {
                provider_id: active.provider_id,
                model_id: active.model_id,
                tier: active.tier,
            },
        );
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
        let handle = tokio::spawn(async move {
            let mut executed = Vec::with_capacity(calls.len());
            for tc in calls {
                if cancel.is_cancelled() {
                    break;
                }
                if tc.name == "effort" {
                    executed.push((tc, ToolExecResult::ok_readonly("__DEFER_EFFORT_TO_ACTOR__")));
                } else {
                    let res = tools_runner
                        .execute(
                            tc.call_id.clone(),
                            tc.name.clone(),
                            tc.input.clone(),
                            cancel.child_token(),
                        )
                        .await;
                    executed.push((tc, res));
                }
            }
            executed
        });
        turn.phase = InFlightPhase::RunningTools(handle);
        self.active_turn = Some(turn);
    }

    fn apply_effort_tool_call(&mut self, turn: &mut ActiveTurn, input: &Value) -> (String, bool) {
        match parse_effort_selector(input) {
            Ok(selector) => {
                let caps = self.backend.capabilities();
                match self
                    .tier_router
                    .apply_override(selector, &caps, self.estimated_window_tokens)
                {
                    Ok(outcome) => {
                        self.next_step_routing_mode = outcome.routing_mode;
                        if outcome.previous != outcome.active {
                            turn.events.push(outcome.event.clone());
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
        let squash_decision = if status == RunStatus::Succeeded {
            evaluate_idle_squash_policy(&IdleSquashContext {
                features: self.features.clone(),
                capabilities: self.backend.capabilities(),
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

        let hot_cache_preserved = squash_decision.keep_hot_cache();
        let squash_triggered = squash_decision.should_squash();
        if squash_triggered {
            self.tier_router.notify_all_context_compacted();
        }
        self.hot_cache_preserved = hot_cache_preserved;
        self.completed_turns += 1;

        let is_empty_response = status == RunStatus::Succeeded
            && turn.assistant_text.trim().is_empty()
            && turn.tool_outputs.is_empty();
        let finish_reason = match status {
            RunStatus::Succeeded if is_empty_response => {
                RUN_FINISHED_REASON_EMPTY_RESPONSE.to_string()
            }
            RunStatus::Succeeded => RUN_FINISHED_REASON_SUCCEEDED.to_string(),
            RunStatus::Cancelled => error
                .clone()
                .unwrap_or_else(|| RUN_FINISHED_REASON_CANCELLED.to_string()),
            RunStatus::Failed | RunStatus::Uncertain => error
                .clone()
                .unwrap_or_else(|| RUN_FINISHED_REASON_FAILED.to_string()),
        };

        let pending_input_ids = self
            .pending_turns
            .iter()
            .map(|q| q.input_id.clone())
            .collect();

        turn.events.push(PersistentEvent::RunFinished {
            run_id: turn.run_id.clone(),
            status,
            reason: finish_reason,
            pending_input_ids,
            reverted_to_baseline_tier: reverted_tier_name,
        });

        self.state = SessionActorState::Idle;

        if let Some(reply) = turn.reply.take() {
            let _ = reply.send(Ok(TurnOutcome {
                run_id: turn.run_id,
                status,
                assistant_text: turn.assistant_text,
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
            }));
        }

        self.start_next_queued_turn();
    }

    fn make_message(&mut self, role: Role, blocks: Vec<Block>, source: Provenance) -> Message {
        let seq = self.next_msg_seq;
        self.next_msg_seq += 1;
        Message {
            id: MessageId(format!("{}-msg-{}", self.session_id.0, seq)),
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

enum InFlightDone {
    Step(Result<StepModelOutput, ProviderError>),
    Tools(Vec<(CollectedToolCall, ToolExecResult)>),
    ToolsPanicked(String),
    PersistedDowngrade {
        state: Option<PendingDowngradeTurnState>,
        res: Result<(), String>,
    },
}

async fn poll_inflight(phase: &mut InFlightPhase) -> InFlightDone {
    match phase {
        InFlightPhase::RunningStep(handle) => match handle.await {
            Ok(res) => InFlightDone::Step(res),
            Err(join_err) => InFlightDone::Step(Err(ProviderError::Transport {
                message: format!("step task panicked: {join_err}"),
                retryable: false,
            })),
        },
        InFlightPhase::RunningTools(handle) => match handle.await {
            Ok(items) => InFlightDone::Tools(items),
            Err(join_err) => InFlightDone::ToolsPanicked(format!("tool task panicked: {join_err}")),
        },
        InFlightPhase::PersistingDowngrade(handle) => match handle.await {
            Ok((state, res)) => InFlightDone::PersistedDowngrade {
                state: Some(state),
                res,
            },
            Err(join_err) => InFlightDone::PersistedDowngrade {
                state: None,
                res: Err(format!("downgrade persist task panicked: {join_err}")),
            },
        },
    }
}

fn reply_closed_to_command(cmd: ActorCommand) {
    reply_error_to_command(cmd, RuntimeError::ActorClosed);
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
        ActorCommand::CancelActiveTurn { reply } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Snapshot { reply } => {
            let _ = reply.send(Err(error));
        }
        // Shutdown observes the shared convergence status, not this acknowledgement.
        ActorCommand::Shutdown { reply } => {
            drop(reply);
        }
    }
}

fn initialization_command_bytes(cmd: &ActorCommand) -> usize {
    // Charge retained allocation CAPACITY, not just serialized length: an empty
    // String/Vec can own megabytes. Counting is allocation-free and never scans
    // input text, so rejection itself does not monopolize the Actor.
    fn selector_bytes(selector: &ModelSelector) -> usize {
        selector.explicit_model.as_ref().map_or(0, String::capacity)
    }
    let payload = match cmd {
        ActorCommand::SubmitTurn { request, .. } => {
            let mut bytes = request
                .user_input
                .capacity()
                .saturating_add(
                    request
                        .system_layers
                        .capacity()
                        .saturating_mul(std::mem::size_of::<String>()),
                )
                .saturating_add(request.override_selector.as_ref().map_or(0, selector_bytes));
            for layer in &request.system_layers {
                bytes = bytes.saturating_add(layer.capacity());
            }
            bytes
        }
        ActorCommand::SetEffort { selector, .. }
        | ActorCommand::UpdateBaseline { selector, .. } => selector_bytes(selector),
        ActorCommand::ClearCapabilityDowngrade {
            provider_id,
            model_id,
            ..
        } => provider_id.0.capacity().saturating_add(model_id.capacity()),
        _ => 0,
    };
    std::mem::size_of::<ActorCommand>().saturating_add(payload)
}

async fn execute_backend_step<B: RuntimeBackend>(
    backend: Arc<B>,
    req: PreparedRequest,
    cancel: CancellationToken,
) -> Result<StepModelOutput, ProviderError> {
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }

    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        res = backend.run_step(req, cancel.clone()) => res?,
    };

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut last_usage: Option<TokenUsage> = None;

    loop {
        let next_item = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            item = poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
        };

        match next_item {
            Some(Ok(ModelEvent::TextDelta { text: chunk })) => text.push_str(&chunk),
            Some(Ok(ModelEvent::ReasoningDelta { .. }))
            | Some(Ok(ModelEvent::NativeItemCaptured { .. })) => {}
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
                        quota_bucket_id: usage.quota_bucket_id.or(prev.quota_bucket_id),
                    },
                });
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
            Some(Ok(ModelEvent::Finished { .. })) | None => break,
            Some(Err(err)) => return Err(err),
        }
    }

    Ok(StepModelOutput {
        text,
        tool_calls,
        last_usage,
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

#[cfg(test)]
mod initialization_tests {
    use super::*;

    #[test]
    fn initialization_byte_accounting_includes_spare_allocations_and_command_overhead() {
        let (reply, _) = oneshot::channel();
        let mut request = TurnRequest::new(String::with_capacity(8192));
        request.system_layers = Vec::with_capacity(128);
        request.system_layers.push(String::with_capacity(4096));
        let dynamic = request.user_input.capacity()
            + request.system_layers.capacity() * std::mem::size_of::<String>()
            + request.system_layers[0].capacity();
        let command = ActorCommand::SubmitTurn { request, reply };
        let bytes = initialization_command_bytes(&command);
        assert_eq!(bytes, std::mem::size_of::<ActorCommand>() + dynamic);
        assert!(bytes > 8192 + 4096);
    }
}

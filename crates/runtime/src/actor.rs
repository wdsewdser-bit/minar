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

use futures_core::Stream;
use harness_types::events::{PreflightCompileStatus, RunStatus};
use harness_types::features::tool_surface;
use harness_types::{
    BlobRef, Block, CallId, DeviceId, EpochId, EphemeralNotification, HarnessFeatures, InputId,
    Message, MessageId, ModelEvent, ModelSelector, OverrideDuration, PersistentEvent,
    PreparedRequest, Provenance, ProviderId, ProviderError, QuotaBucketId, RejectionError,
    RequestCapabilities, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, TokenUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::cache_guard::{
    CacheDowngradeEvent, CacheInvalidationGuard, CapabilityDowngradeStore, Clock,
};
use crate::policy::{evaluate_idle_squash_policy, IdleSquashContext, SquashDecision};
use crate::slump_guard::{SlumpEscalation, SlumpGuard, SlumpSignal};
use crate::tier_router::{
    OverrideOutcome, ResolvedModelTarget, TierRouter, TierRouterConfig, TierRouterError,
};

/// `run.finished.reason` 常量：正常完成 / Standard `run.finished.reason` for normal completion.
pub const RUN_FINISHED_REASON_SUCCEEDED: &str = "succeeded";
/// `run.finished.reason` 常量：模型返回空响应（无有效文本且无工具调用）/ `run.finished.reason` for empty model response.
pub const RUN_FINISHED_REASON_EMPTY_RESPONSE: &str = "empty_model_response";
/// `run.finished.reason` 常量：回合被取消 / `run.finished.reason` for cancelled turn.
pub const RUN_FINISHED_REASON_CANCELLED: &str = "cancelled";
/// `run.finished.reason` 常量：回合失败默认原因 / Default `run.finished.reason` for failed turn.
pub const RUN_FINISHED_REASON_FAILED: &str = "failed";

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
            preflight_status: None,
            slump_signal: None,
        }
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
    #[error("rejected: {0}")]
    Rejected(#[from] RejectionError),
    #[error("max steps per turn ({0}) exceeded")]
    MaxStepsExceeded(usize),
    #[error("capability downgrade store i/o error: {0}")]
    DowngradeStoreIo(String),
}

/// 会话 Actor 启动配置 / Configuration used to spawn a `SessionActor`.
#[derive(Clone)]
pub struct SessionActorConfig {
    pub session_id: SessionId,
    pub features: HarnessFeatures,
    pub router_config: TierRouterConfig,
    pub estimated_window_tokens: u64,
    pub max_steps_per_turn: usize,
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
            downgrade_store: None,
        }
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
    UpdateFeatures {
        features: HarnessFeatures,
        reply: oneshot::Sender<()>,
    },
    CancelActiveTurn {
        reply: oneshot::Sender<bool>,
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
        reply: oneshot::Sender<SessionActorSnapshot>,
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
        let guard = match config.downgrade_store {
            Some((store, table_version, clock)) => {
                CacheInvalidationGuard::with_store(table_version, clock, store)
            }
            None => CacheInvalidationGuard::new(),
        };
        let router = TierRouter::new_with_guard(config.router_config.clone(), guard)?;
        let (tx, rx) = mpsc::channel(64);
        let actor = SessionActor {
            session_id: config.session_id,
            state: SessionActorState::Idle,
            features: config.features,
            tier_router: router,
            slump_guard: SlumpGuard::new(),
            estimated_window_tokens: config.estimated_window_tokens,
            max_steps_per_turn: config.max_steps_per_turn,
            backend,
            tools,
            pending_turns: VecDeque::new(),
            active_turn: None,
            hot_cache_preserved: true,
            completed_turns: 0,
            next_run_seq: 1,
            next_msg_seq: 1,
        };
        tokio::spawn(actor.run_loop(rx));
        Ok(Self { tx })
    }

    /// 提交一条回合消息（并发提交将由 Actor 严格按 FIFO 串行化执行）。
    /// Submit a turn; concurrent submissions are strictly serialized by the actor queue.
    pub async fn submit_turn(&self, request: TurnRequest) -> Result<TurnOutcome, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::SubmitTurn {
                request,
                reply: reply_tx,
            })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)?
    }

    /// 显式设置模型/思考越级（`Once` / `Turn` / `Pinned`）/ Apply an explicit effort override.
    pub async fn set_effort(&self, selector: ModelSelector) -> Result<OverrideOutcome, RuntimeError> {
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
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)
    }

    /// 立即取消当前正在运行的回合（不会阻塞在流/工具等待上）；返回是否有运行中回合被取消。
    /// Cancel the active turn immediately without blocking on pending turns or tool gates.
    pub async fn cancel_active_turn(&self) -> Result<bool, RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ActorCommand::CancelActiveTurn { reply: reply_tx })
            .await
            .map_err(|_| RuntimeError::ActorClosed)?;
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)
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
        reply_rx.await.map_err(|_| RuntimeError::ActorClosed)
    }

    /// 优雅关闭 Actor（先取消活跃回合、归还档位后退出消息循环）/ Shut down the actor cleanly.
    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(ActorCommand::Shutdown { reply: reply_tx })
            .await
            .is_err()
        {
            return Ok(());
        }
        let _ = reply_rx.await;
        Ok(())
    }
}

struct QueuedTurn {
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

enum InFlightPhase {
    RunningStep(JoinHandle<Result<StepModelOutput, ProviderError>>),
    RunningTools(JoinHandle<Vec<(CollectedToolCall, ToolExecResult)>>),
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
    backend: Arc<B>,
    tools: Arc<T>,
    pending_turns: VecDeque<QueuedTurn>,
    active_turn: Option<ActiveTurn>,
    hot_cache_preserved: bool,
    completed_turns: u64,
    next_run_seq: u64,
    next_msg_seq: u64,
}

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    async fn run_loop(mut self, mut rx: mpsc::Receiver<ActorCommand>) {
        loop {
            match self.active_turn.take() {
                None => match rx.recv().await {
                    Some(cmd) => {
                        if self.handle_command(cmd).await {
                            break;
                        }
                    }
                    None => break,
                },
                Some(mut turn) => {
                    tokio::select! {
                        biased;
                        maybe_cmd = rx.recv() => {
                            self.active_turn = Some(turn);
                            match maybe_cmd {
                                Some(cmd) => {
                                    if self.handle_command(cmd).await {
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
        self.state = SessionActorState::Closed;
    }

    async fn handle_command(&mut self, cmd: ActorCommand) -> bool {
        match cmd {
            ActorCommand::SubmitTurn { request, reply } => {
                if self.active_turn.is_some() {
                    self.pending_turns.push_back(QueuedTurn { request, reply });
                } else {
                    self.start_turn(QueuedTurn { request, reply });
                }
                false
            }
            ActorCommand::SetEffort { selector, reply } => {
                let caps = self.backend.capabilities();
                let res = self
                    .tier_router
                    .apply_override(selector, &caps, self.estimated_window_tokens)
                    .map_err(RuntimeError::Rejected);
                if let (Ok(outcome), Some(turn)) = (&res, self.active_turn.as_mut()) {
                    turn.events.push(outcome.event.clone());
                }
                let _ = reply.send(res);
                false
            }
            ActorCommand::UpdateFeatures { features, reply } => {
                if !features.enable_anti_slump {
                    self.slump_guard.reset();
                }
                self.features = features;
                let _ = reply.send(());
                false
            }
            ActorCommand::CancelActiveTurn { reply } => {
                if let Some(turn) = self.active_turn.as_mut() {
                    self.state = SessionActorState::Cancelling;
                    turn.cancel.cancel();
                    let _ = reply.send(true);
                } else {
                    let _ = reply.send(false);
                }
                false
            }
            ActorCommand::ClearCapabilityDowngrade {
                provider_id,
                model_id,
                reply,
            } => {
                let res = self
                    .tier_router
                    .clear_capability_downgrade(&provider_id, &model_id)
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(res);
                false
            }
            ActorCommand::ClearAllCapabilityDowngrades { reply } => {
                let res = self
                    .tier_router
                    .clear_all_capability_downgrades()
                    .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()));
                let _ = reply.send(res);
                false
            }
            ActorCommand::Snapshot { reply } => {
                let _ = reply.send(SessionActorSnapshot {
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
                    startup_warnings: self
                        .tier_router
                        .cache_guard()
                        .startup_warnings()
                        .to_vec(),
                });
                false
            }
            ActorCommand::Shutdown { reply } => {
                if let Some(mut turn) = self.active_turn.take() {
                    turn.cancel.cancel();
                    let _ = self.tier_router.on_turn_finished();
                    if let Some(tx) = turn.reply.take() {
                        let _ = tx.send(Err(RuntimeError::ActorClosed));
                    }
                }
                while let Some(queued) = self.pending_turns.pop_front() {
                    let _ = queued.reply.send(Err(RuntimeError::ActorClosed));
                }
                self.state = SessionActorState::Closed;
                let _ = reply.send(());
                true
            }
        }
    }

    fn start_turn(&mut self, queued: QueuedTurn) {
        if queued.request.user_input.trim().is_empty() {
            // 空输入边界拒绝，同时清理任何孤立的临时借调 / Reject empty input & clear dangling temp overrides.
            let _ = self.tier_router.on_turn_finished();
            self.state = SessionActorState::Idle;
            let _ = queued.reply.send(Err(RuntimeError::EmptyTurnInput));
            self.start_next_queued_turn();
            return;
        }

        let caps = self.backend.capabilities();
        let mut initial_events = Vec::new();
        let mut initial_overrides = Vec::new();
        if let Some(selector) = queued.request.override_selector.clone() {
            match self.tier_router.apply_override(
                selector,
                &caps,
                self.estimated_window_tokens,
            ) {
                Ok(outcome) => {
                    initial_events.push(outcome.event.clone());
                    initial_overrides.push(outcome);
                }
                Err(rej) => {
                    let _ = self.tier_router.on_turn_finished();
                    self.state = SessionActorState::Idle;
                    let _ = queued.reply.send(Err(RuntimeError::Rejected(rej)));
                    self.start_next_queued_turn();
                    return;
                }
            }
        }

        let run_id = RunId(format!("{}-run-{}", self.session_id.0, self.next_run_seq));
        self.next_run_seq += 1;

        let active = self.tier_router.active().clone();
        initial_events.push(PersistentEvent::RunStarted {
            run_id: run_id.clone(),
            input_ids: vec![InputId(format!("input-{}", run_id.0))],
            epoch_id: EpochId("epoch-1".to_string()),
            tier: active.tier,
            backend: active.provider_id.0.clone(),
            model: active.model_id.clone(),
            thinking: active.thinking,
            budget_ref: BlobRef::from_bytes(b"{}", "application/json"),
            authorization_ref: "local".to_string(),
        });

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
            override_outcomes: initial_overrides,
            slump_escalations: Vec::new(),
            cache_downgrades: Vec::new(),
            warnings: Vec::new(),
            rejections: Vec::new(),
            tool_outputs: Vec::new(),
            events: initial_events,
        };

        self.launch_next_step(&mut turn);
        self.state = SessionActorState::Running;
        self.active_turn = Some(turn);
    }

    fn start_next_queued_turn(&mut self) {
        while let Some(next) = self.pending_turns.pop_front() {
            self.start_turn(next);
            if self.active_turn.is_some() {
                break;
            }
        }
    }

    fn launch_next_step(&mut self, turn: &mut ActiveTurn) {
        let active = self.tier_router.active().clone();
        turn.step_provider_id = active.provider_id.clone();
        turn.step_model_id = active.model_id.clone();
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
                        if let Some(usage) = output.last_usage {
                            if let Some(alert) = self.tier_router.observe_usage(
                                &turn.step_provider_id,
                                &turn.step_model_id,
                                usage.cache_read_tokens,
                            ) {
                                turn.events.push(alert.persistent_event.clone());
                                turn.warnings.push(alert.notification.clone());
                                if let Some(pw) = alert.persist_warning.clone() {
                                    turn.warnings.push(pw);
                                }
                                turn.cache_downgrades.push(alert);
                            }
                        }

                        if !output.text.is_empty() {
                            if !turn.assistant_text.is_empty() {
                                turn.assistant_text.push('\n');
                            }
                            turn.assistant_text.push_str(&output.text);
                        }

                        if output.tool_calls.is_empty() {
                            let _ = self.tier_router.on_step_finished();
                            self.finish_turn(turn, RunStatus::Succeeded, None);
                            return;
                        }

                        // 记录助手消息（包含文本与工具调用）/ Record assistant message before executing tools.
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
                                    // effort 由 Actor 主任务直接处理 / Handled directly on actor task.
                                    executed.push((
                                        tc,
                                        ToolExecResult::ok_readonly("__DEFER_EFFORT_TO_ACTOR__"),
                                    ));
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
                }
            }
            InFlightDone::Tools(executed) => {
                if turn.cancel.is_cancelled() {
                    self.finish_turn(turn, RunStatus::Cancelled, None);
                    return;
                }

                // 消费单步 Once 越级（若工具自身又触发 effort，则在下面覆盖）/ Consume Once before applying new overrides.
                let step_revert = self.tier_router.on_step_finished();
                if let Some(ev) = step_revert.event {
                    turn.events.push(ev);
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
                            if let Some(ov) = self.tier_router.escalate_from_slump() {
                                turn.events.push(ov.event);
                            }
                            res.output = SlumpGuard::inject_header(&esc.header, &res.output);
                            turn.rejections.push(esc.rejection.clone());
                            turn.slump_escalations.push(esc.clone());
                            escalation_record = Some(esc);
                        }
                    } else if !res.is_error {
                        self.slump_guard.record_tool_success(&tc.name);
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

    fn apply_effort_tool_call(&mut self, turn: &mut ActiveTurn, input: &Value) -> (String, bool) {
        match parse_effort_selector(input) {
            Ok(selector) => {
                let caps = self.backend.capabilities();
                match self.tier_router.apply_override(
                    selector,
                    &caps,
                    self.estimated_window_tokens,
                ) {
                    Ok(outcome) => {
                        turn.events.push(outcome.event.clone());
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
                        (serde_json::to_string(&rej).unwrap_or_else(|_| rej.to_string()), true)
                    }
                }
            }
            Err(err_msg) => (err_msg, true),
        }
    }

    fn finish_turn(&mut self, mut turn: ActiveTurn, status: RunStatus, error: Option<String>) {
        // 回合结束前的有效目标（用于核对借调确实发生过）/ Effective target before Idle revert.
        let effective_target = self.tier_router.active().clone();

        // 铁律：无论成功、报错还是取消，回合结束必须归还临时借调档位！
        // Invariant: ALWAYS revert Turn/Once overrides at turn end (Succeeded, Failed, or Cancelled).
        let revert = self.tier_router.on_turn_finished();
        let reverted_to_baseline = revert.reverted;
        let reverted_tier_name = if revert.reverted {
            Some(format!("{:?}", revert.to.tier).to_lowercase())
        } else {
            None
        };
        if let Some(ev) = revert.event {
            turn.events.push(ev);
        }

        let post_turn_target = self.tier_router.active().clone();
        let baseline_target = self.tier_router.baseline().clone();

        // 只读探查保护与空闲边界 Squash 裁决 / Evaluate Idle squash policy.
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
            evaluate_idle_squash_policy(&IdleSquashContext {
                features: self.features.clone(),
                capabilities: self.backend.capabilities(),
                has_tx_start_checkpoint: false,
                applied_file_changes: 0,
                explicit_squash_requested: false,
                preflight_status: None,
            })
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

        turn.events.push(PersistentEvent::RunFinished {
            run_id: turn.run_id.clone(),
            status,
            reason: finish_reason,
            pending_input_ids: Vec::new(),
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

    fn make_message(
        &mut self,
        role: Role,
        blocks: Vec<Block>,
        source: Provenance,
    ) -> Message {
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
            Err(_) => InFlightDone::Tools(Vec::new()),
        },
    }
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
    let mut last_usage = None;

    loop {
        let next_item = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            item = poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
        };

        match next_item {
            Some(Ok(ModelEvent::TextDelta { text: chunk })) => text.push_str(&chunk),
            Some(Ok(ModelEvent::ReasoningDelta { .. })) => {}
            Some(Ok(ModelEvent::Usage { usage })) => {
                last_usage = Some(usage);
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

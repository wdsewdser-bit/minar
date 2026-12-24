use super::*;

/// `run.finished.reason` 常量：正常完成 / Standard `run.finished.reason` for normal completion.
/// Upper bound for automatic continuations of a truncated reply within one turn.
pub(super) const MAX_AUTO_CONTINUES: u32 = 3;
/// Consecutive automatic retries after a provider safety-classifier block, per user message (turn).
pub const MAX_SAFETY_RETRIES: u32 = 3;
/// How long a cancelled turn may take to wind down before the actor force-finishes it.
pub(super) const CANCEL_GRACE: Duration = Duration::from_secs(30);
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
pub(super) const SHUTDOWN_ABORT_TIMEOUT: Duration = Duration::from_secs(2);

/// 零生命周期异步 Future 别名（SPEC 3.2）/ Lifetime-free boxed future alias (SPEC 3.2).
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 无状态模型事件流（SPEC 3.2）/ Streaming model event stream (SPEC 3.2).
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, ProviderError>> + Send + 'static>>;

/// 运行时后端抽象（无 `'a` 生命周期）/ Runtime model backend trait (lifetime-free).
pub trait RuntimeBackend: Send + Sync + 'static {
    /// 声明后端能力 / Return capability flags for this backend.
    fn capabilities(&self) -> RequestCapabilities;

    /// 路由后按目标供应商查询能力 / Resolve capabilities for the routed provider.
    fn capabilities_for(&self, _provider_id: &ProviderId) -> RequestCapabilities {
        self.capabilities()
    }

    /// A host may publish new local catalog entries after actor construction.
    /// This is a local lookup, not an invitation to probe the provider.
    fn discovered_models_for_explicit_lookup(&self) -> Option<Vec<harness_types::ModelPoolItem>> {
        None
    }

    /// 提交前验证原生锚点；纯数组后端无需外部预检 / Validate native anchors before commit; array backends need none.
    fn validate_rewind_target(
        &self,
        _session: &SessionId,
        _provider: &ProviderId,
        _anchor: &str,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// 模型特定容量，None 保留原策略 / Model-specific capacity; None preserves the existing policy.
    fn context_window_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// 模型声明的最大输出，None 沿用请求值 / Model-declared max output; None keeps the request value.
    fn max_output_for(&self, _provider: &ProviderId, _model: &str) -> Option<u64> {
        None
    }
    /// 后端本地会话文件量 / Backend-local conversation data size.
    fn session_data_bytes(&self, _session: &SessionId) -> u64 {
        0
    }

    /// Snapshot the public text already streamed for a run, including any unfinished step.
    fn streamed_assistant_text(&self, _run: &RunId) -> Option<String> {
        None
    }

    /// Remove only the abandoned attempt from the live preview before replaying an API step.
    fn discard_step_output(&self, _run: &RunId, _text: &str, _reasoning: &str) {}

    /// Results already executed inside a CLI turn; consuming these must never execute them again.
    fn take_completed_tools(&self, _session: &SessionId) -> Vec<(CallId, String, ToolExecResult)> {
        Vec::new()
    }

    /// Persist routing changes before the next complete turn starts executing.
    fn on_turn_start(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _events: &[PersistentEvent],
        _user_turn: bool,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Confirm a host-issued wrap against its still-live route and recovery receipt.
    fn quota_pause_confirmed(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _target: &ResolvedModelTarget,
        _wrap: Option<&Value>,
    ) -> bool {
        false
    }

    /// Return true only after the host durably schedules recovery from a known quota reset.
    fn schedule_quota_recovery(&self, _session: &SessionId, _run: &RunId, _error: &ProviderError) -> bool {
        false
    }

    /// Disabled by default; semantic classification belongs to the shared host decision backend.
    /// Host supplies trusted backend kind; provider names and model IDs cannot imply subscription.
    fn tier_cache_provider_kind(&self, _provider: &ProviderId) -> String {
        "unknown".into()
    }
    fn auto_thresholds(&self) -> (f64, f64, u8) {
        (0.6, 0.85, 3)
    }
    fn map_auto_effort(&self, _provider: &ProviderId, _model: &str, effort: ThinkingLevel) -> Option<ThinkingLevel> {
        Some(effort)
    }
    fn auto_selection_still_enabled(
        &self,
        _session: &SessionId,
        _mode: harness_types::auto_tier::AutoTierMode,
    ) -> bool {
        true
    }
    fn record_tier_decision(
        &self,
        _session: &SessionId,
        _run: &RunId,
        _message: Option<&MessageId>,
        _target: &ResolvedModelTarget,
        _decision: &harness_types::auto_tier::TierDecision,
    ) {
    }
    /// Arm a one-shot switch to a fresh native window for the next request of this session (safety block).
    /// Returns false when the host cannot switch windows for this route.
    fn arm_safety_window_switch(&self, _session: &SessionId) -> bool {
        false
    }
    fn early_stop_enabled(&self) -> bool {
        false
    }
    fn early_stop_threshold(&self) -> f64 {
        harness_types::early_stop::DEFAULT_THRESHOLD
    }
    fn decide_early_stop(&self, _context: EarlyStopContext) -> BoxFuture<EarlyStopDecision> {
        Box::pin(async { EarlyStopDecision::unavailable("unconfigured") })
    }
    /// Host persists an event with run/step keys matching usage. Never changes routing.
    fn record_early_stop(
        &self,
        _context: &EarlyStopContext,
        _decision: &EarlyStopDecision,
        _resumed: bool,
        _reason: &str,
    ) {
    }

    fn at_cache_rebuild(&self, _provider: &ProviderId) -> BoxFuture<()> {
        Box::pin(async {})
    }

    fn cache_keepalive_policy(&self, _request: &PreparedRequest) -> Option<crate::cache_keepalive::Policy> {
        None
    }
    fn cache_keepalive_quota(&self, _request: &PreparedRequest) -> Option<f64> {
        None
    }
    /// Seconds until a pending subscription quota wake for this session (reset + resume delay).
    fn cache_keepalive_quota_wake(&self, _request: &PreparedRequest) -> Option<u64> {
        None
    }
    fn cache_keepalive(
        &self,
        _request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<crate::cache_keepalive::Probe, ProviderError>> {
        Box::pin(async { Err(ProviderError::Protocol { message: "cache keepalive unsupported".into() }) })
    }
    fn cache_keepalive_status(&self, _session: &SessionId, _status: Value) {}
    fn cache_keepalive_restore(
        &self,
        _session: &SessionId,
    ) -> Option<(PreparedRequest, crate::cache_keepalive::SavedKeeper)> {
        None
    }
    fn cache_keepalive_save(
        &self,
        _request: &PreparedRequest,
        _keeper: crate::cache_keepalive::SavedKeeper,
        _fresh: bool,
    ) {
    }
    fn cache_keepalive_invalidate(&self, _session: &SessionId) {}

    /// Whether the actor or the native backend owns the tool loop for this route.
    fn input_boundary(&self, _session: &SessionId, _provider: &ProviderId, _run: &RunId) -> InputBoundary {
        InputBoundary::Api
    }

    fn run_step_with_dispatch(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
        dispatch: Option<Arc<crate::StepDispatch>>,
        _input_control: Arc<crate::TurnInputControl>,
        _stable_prefix: Option<StableDeveloperPrefix>,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        if let Some(dispatch) = dispatch {
            if let Err(error) = dispatch.begin() {
                return Box::pin(async { Err(error) });
            }
        }
        self.run_step(request, cancel)
    }

    /// Text-only consultation without touching the main live stream, tools or cache.
    fn run_shadow_consult(
        &self,
        _request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        Box::pin(async {
            Err(ProviderError::CapabilityUnsupported { capability: "isolated shadow consultation".into() })
        })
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
        self.harness_notes
            .iter()
            .find_map(|(source, text)| (!self.is_error && source == "report_blocker").then_some(text.as_str()))
    }

    /// A successful report_blocker / report_safety_block result: (tool name, text, durable run.finished reason).
    pub fn reported_stop(&self) -> Option<(&'static str, String, String)> {
        self.harness_notes.iter().find_map(|(source, text)| {
            if self.is_error {
                return None;
            }
            match source.as_str() {
                "report_blocker" => {
                    Some(("report_blocker", text.clone(), format!("{RUN_FINISHED_REASON_BLOCKER_PREFIX}{text}")))
                }
                "report_safety_block" => Some((
                    "report_safety_block",
                    text.clone(),
                    format!("{RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX}{text}"),
                )),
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
        Self::ok_readonly(payload.to_string()).with_harness_note("behavior_gate_soft_reject", reject.code.clone())
    }

    /// 判断是否为 D4 行为软拒绝结果。
    pub fn is_behavior_soft_reject(&self) -> bool {
        self.harness_notes.iter().any(|(src, _)| src == "behavior_gate_soft_reject")
    }

    /// 标记本次调用（例如 `Compact2` 下的 `run_code`）内部执行了成功的 `h.edit`/`h.bash` 操作。
    /// Mark that this tool call executed a successful tracked op (`h.edit`/`h.bash`).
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

/// 判断内置工具名称是否为无副作用的只读查询工具（可在单步工具批次内并发执行）。
/// Whether a built-in tool name is side-effect-free read-only and safe to run concurrently in a batch.
pub fn is_builtin_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "read_many"
            | "grep"
            | "glob"
            | "history"
            | "ledger"
            | "evidence_slice"
            | "session_logs"
            | "h.read"
            | "h.read_many"
            | "h.grep"
            | "h.glob"
            | "h.history"
            | "h.ledger"
            | "h.evidence_slice"
    )
}

/// State of one tool boundary, measured by the actor.
#[derive(Clone, Debug, Default)]
pub struct WindowBoundary {
    pub input_tokens: u64,
    /// The force line (or another mandatory trigger) was reached.
    pub forced: bool,
    /// No room to wait for another step.
    pub hard: bool,
    pub has_steer: bool,
    /// Why a voluntary switch cannot be taken now.
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowVerdict {
    /// Keep the window, optionally telling the model why.
    Stay(Option<String>),
    Switch,
}

/// 工具执行器抽象（无 `'a` 生命周期）/ Host tool runner trait (lifetime-free).
pub trait ToolRunner: Send + Sync + 'static {
    /// Reset per-logical-call parameter repair budgets at a complete turn boundary.
    fn on_turn_start(&self) {}
    /// Whether this tool call is side-effect-free read-only and safe to execute concurrently
    /// with adjacent read-only calls in the same step batch while preserving deterministic order.
    fn is_read_only_tool(&self, name: &str, _input: &Value) -> bool {
        is_builtin_read_only_tool(name)
    }
    /// Called by the owner of a paused MCP execution future, while permission replies are fenced.
    fn hot_wait_ref(&self, _call: &CallId) -> Option<Value> {
        None
    }
    fn restore_hot_wait(&self, _call: &CallId, _wait: &Value) -> Result<(), String> {
        Err("runner cannot restore this wait".into())
    }
    fn has_background_work(&self) -> bool {
        false
    }
    fn blocks_window_handoff(&self) -> bool {
        self.has_background_work() || self.bridge_job_registry().is_some_and(|jobs| jobs.blocks_handoff())
    }
    fn window_handoff_block_reason(&self) -> Option<String> {
        self.blocks_window_handoff().then(|| "background work is still active".to_owned())
    }
    /// Asked after each complete tool batch on a route where the actor owns the loop.
    /// `None`: this runner has no window controller for the run.
    fn window_boundary(&self, _run: &RunId, _boundary: WindowBoundary) -> BoxFuture<Option<WindowVerdict>> {
        Box::pin(async { None })
    }
    /// The window was sealed; returns the first message of the new one.
    fn window_switched(&self, _run: &RunId, _retained_calls: Vec<(String, Value)>) -> BoxFuture<Option<String>> {
        Box::pin(async { None })
    }
    fn on_turn_context(&self, _user_input: String, _tier: Tier) {}
    /// 返回已连接 MCP 服务器的工具定义（已规范化）。
    fn mcp_tools_schema(&self) -> Vec<Value> {
        Vec::new()
    }
    /// Available only for a managed native deployment. Absent on the cold path.
    fn hot_deploy_tool_schema(&self) -> Option<Value> {
        None
    }
    /// Some(allow_session_logs) denotes a readonly tool runner; None permits normal policy checks.
    fn readonly_tool_access(&self) -> Option<bool> {
        None
    }
    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
        None
    }
    fn execute_in_turn_controlled(
        &self,
        run: &RunId,
        call: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
        _control: Arc<crate::TurnInputControl>,
    ) -> BoxFuture<ToolExecResult> {
        self.execute_in_turn(run, call, name, input, cancel)
    }
    /// 返回已连接 MCP 服务器的指令摘要（写入 Layer 2 静态锚点）。
    fn mcp_skills_entries(&self) -> Vec<String> {
        Vec::new()
    }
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
            StoreError::RevisionConflict { expected_seq, actual_seq, .. } => {
                Self::RevisionConflict { expected_seq, actual_seq }
            }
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
    pub(super) in_turn_rollover_limit: Option<u64>,
    pub(super) initial_prompt_prefix: Option<(Vec<String>, Value)>,
    pub(super) delegation_tools_schema: Option<Value>,
    pub(super) downgrade_store: Option<(Arc<dyn CapabilityDowngradeStore>, String, Arc<dyn Clock>)>,
    /// 跨重启单调起始回合序号（默认 1）/ Initial monotonic run sequence across restarts (default: 1).
    pub initial_run_seq: u64,
    pub initial_baseline: Option<ModelSelector>,
    pub(super) store: Option<Arc<Store>>,
    pub(super) workspace_id: Option<WorkspaceId>,
    pub(super) workspace_root: Option<PathBuf>,
    pub(super) context_config: Option<ContextAssemblyConfig>,
    pub(super) reconstructed_context: Option<ReconstructedSessionContext>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) job_wake: Arc<Notify>,
    pub(super) idle_wake_tx: Option<mpsc::Sender<()>>,
    pub(super) busy_wake_tx: Option<mpsc::Sender<()>>,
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
    pub fn new(session_id: SessionId, features: HarnessFeatures, router_config: TierRouterConfig) -> Self {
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
    pub fn with_workspace(mut self, workspace_id: WorkspaceId, workspace_root: PathBuf) -> Self {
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
    pub fn with_reconstructed_context(mut self, reconstructed: ReconstructedSessionContext) -> Self {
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
    pub job_notification_meta: Option<Value>,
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
pub enum InputPolicy {
    NextTurn,
    Queue,
    Steer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoundary {
    Api,
    ClaudeSdk,
    NextTurn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputDisposition {
    Prepare,
    Injected,
    Uncertain,
}

pub(super) type TurnReply = oneshot::Receiver<Result<TurnOutcome, RuntimeError>>;
pub(super) type PendingInputFence = Box<dyn FnOnce(&MessageId) -> Result<bool, RuntimeError> + Send>;
pub type AcceptedInputChannels = (oneshot::Receiver<InputDisposition>, oneshot::Sender<TurnRequest>, TurnReply);

pub(super) struct DeferredInput {
    pub(super) policy: InputPolicy,
    pub(super) route: Option<ResolvedModelTarget>,
    pub(super) origin_run: Option<RunId>,
    pub(super) device_id: DeviceId,
    pub(super) disposition: oneshot::Sender<InputDisposition>,
    pub(super) prepared: oneshot::Receiver<TurnRequest>,
}

pub(super) enum ActorCommand {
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
    /// A native run is at a tool-batch boundary: forget queued notices it has already read.
    DropReadReports {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ReadyForJobWake {
        reply: oneshot::Sender<Result<bool, RuntimeError>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

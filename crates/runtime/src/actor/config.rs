//! Settings a session starts with.

use super::*;

/// 默认排队回合上限（防止无界队列内存增长）/ Default bounded queue capacity for pending turns.
pub const DEFAULT_MAX_PENDING_TURNS: usize = 64;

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
    /// The store that holds the session. Without one the actor does not start.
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

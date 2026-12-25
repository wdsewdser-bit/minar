//! Settings a session starts with.

use super::*;

/// How many turns may wait in the queue unless the host sets another number.
pub const DEFAULT_MAX_PENDING_TURNS: usize = 64;

/// What a session starts with.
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
    /// Initial monotonic run sequence across restarts (default: 1).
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
            .finish()
    }
}

impl SessionActorConfig {
    pub fn new(session_id: SessionId, features: HarnessFeatures, router_config: TierRouterConfig) -> Self {
        Self {
            session_id,
            features,
            router_config,
            estimated_window_tokens: 0,
            // Only stops a runaway loop: long turns of a native tool loop often take more than 32 steps.
            max_steps_per_turn: 1000,
            auto_continue_on_truncation: false,
            auto_retry_safety_block: false,
            max_pending_turns: DEFAULT_MAX_PENDING_TURNS,
            in_turn_rollover_limit: None,
            initial_prompt_prefix: None,
            delegation_tools_schema: None,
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

    /// Continue a private API delegation across skeletal context windows. The first window of a fork begins with
    /// `initial_prompt_prefix`, the prompt and the tools of its parent.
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

    /// Tests pass a clock of their own.
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Notified when a background job ends: an idle session then looks for its notice.
    pub fn with_job_wake(mut self, job_wake: Arc<Notify>) -> Self {
        self.job_wake = job_wake;
        self
    }

    /// Tells the host that a job ended while the session is idle, so that it can start a turn.
    pub fn with_idle_wake_tx(mut self, tx: mpsc::Sender<()>) -> Self {
        self.idle_wake_tx = Some(tx);
        self
    }

    /// Tells the host that a job ended while a turn runs, so that it can queue the notice now.
    pub fn with_busy_wake_tx(mut self, tx: mpsc::Sender<()>) -> Self {
        self.busy_wake_tx = Some(tx);
        self
    }

    pub fn with_initial_run_seq(mut self, seq: u64) -> Self {
        self.initial_run_seq = seq.max(1);
        self
    }

    pub fn with_max_pending_turns(mut self, max_pending_turns: usize) -> Self {
        self.max_pending_turns = max_pending_turns;
        self
    }

    pub fn with_estimated_window_tokens(mut self, tokens: u64) -> Self {
        self.estimated_window_tokens = tokens;
        self
    }

    /// The store that holds the session. Without one the actor does not start.
    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_workspace(mut self, workspace_id: WorkspaceId, workspace_root: PathBuf) -> Self {
        self.workspace_id = Some(workspace_id);
        self.workspace_root = Some(workspace_root);
        self
    }

    /// Needed for everything that changes the window: the standing layers, a handoff, a squash, pins and notes.
    pub fn with_context_config(mut self, config: ContextAssemblyConfig) -> Self {
        self.context_config = Some(config);
        self
    }

    /// Continues a stored session from the context rebuilt from its events.
    pub fn with_reconstructed_context(mut self, reconstructed: ReconstructedSessionContext) -> Self {
        self.reconstructed_context = Some(reconstructed);
        self
    }
}

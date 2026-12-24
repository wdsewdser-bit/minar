//! 运行时与供应商桥接层（W11）/ Runtime & provider bridge for harness-server (W11).
//!
//! 负责将 P1a 业务 RPC 连接到 SessionActorHandle、TierRouter、SmartSlicePrefetcher、
//! ToolGateway、crates/context 笔记/rationale 校验与 RequestProvider，
//! 并将流式活块与持久事件写入 harness-store 并经 Dispatcher 下发。
//! Bridges P1a business RPCs to SessionActorHandle, TierRouter, SmartSlicePrefetcher,
//! ToolGateway, crates/context extractors, and RequestProvider, persisting events and
//! streaming live/finalized updates via Dispatcher.

#[path = "tool_images.rs"]
pub(crate) mod tool_images;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{Stream, StreamExt};
use harness_context::extract_notes_with_seqs;
use harness_providers::{
    AgyBridge, AgyMcpSessionEnv, BackendStream, ClaudeBridge, ClaudeMcpSessionEnv, ClaudeTurnOptions, RequestProvider,
};
use harness_runtime::{
    actor::{
        BoxFuture, ModelStream, RuntimeBackend, SessionActorConfig, SessionActorHandle, ToolExecResult, ToolRunner,
        TurnRequest,
    },
    prefetch::{
        HotFile, PrefetchDecision, PrefetchEvents, PrefetchInput, PrefetchModel, PrefetchPrompt, SliceCoordinate,
        SmartSlicePrefetcher,
    },
    reconstruct_session_context_from_events, ActorCompactRequest, ActorRevertRequest, ContextAssemblyConfig,
    ContextRevertMode, RevertTarget, RuntimeError, TierRouter, TierRouterConfig,
};
use harness_store::{IdempotentCommand, Store};
use harness_tools::{
    encode_tools_error_info, BatchOptions, BatchReport, CancelToken, PreflightStatus, RunCodeConfig, RunCodeErrorInfo,
    RunCodeHost, RunCodeRunner, ToolGateway, ToolsError,
};
use harness_types::{
    events::{Block, PreflightCompileStatus, RunStatus},
    features::FeaturePreset,
    ids::{CallId, CommandId, DeviceId, InputId, ProviderId, QuotaBucketId, RunId, SessionId, StepId, WorkspaceId},
    tiers::{ModelPoolItem, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
    BackendEvent, HarnessFeatures, HarnessFeaturesPatch, Message, ModelEvent, PersistentEvent, PreparedRequest,
    Provenance, ProviderError, RequestCapabilities, Role,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    auth::{self, Device},
    replay::{decimal, Dispatcher, LiveBlock},
    Error, Result,
};

mod backend_streams;
mod checkpoints;
mod ready_deltas;
use checkpoints::acknowledge_backend_context;
use checkpoints::checkpoint_native_ref;
use checkpoints::load_backend_resume;
use checkpoints::pending_backend_context;
mod provider_backend;
use provider_backend::message_text;
mod keeper_run_code;
mod keeper_tools;
mod prefetch_model;
mod provider_registry;
pub use keeper_tools::KeeperToolHandoff;
#[cfg(test)]
use prefetch_model::build_prefetch_agent_brief;
#[cfg(test)]
use prefetch_model::prefetch_skip_reason;
use prefetch_model::prefetch_stack_seeds;
#[cfg(test)]
use prefetch_model::resolved_prefetch_path;
use prefetch_model::NoopPrefetchEvents;
mod prefetch_context;
use prefetch_context::collect_prefetch_bounded;
#[cfg(test)]
pub(crate) use prefetch_context::collect_prefetch_candidates;
#[cfg(test)]
use prefetch_context::collect_prefetch_context;
use prefetch_context::normalize_candidate_path;
#[cfg(test)]
use prefetch_context::prefetch_output_excerpt;
use prefetch_context::query_session_logs;
#[cfg(test)]
use prefetch_context::write_prefetch_outcome;
use prefetch_context::write_prefetch_outcome_with_meta;
mod permission_inbox;
mod permissions;
mod tool_dispatch;

pub(crate) const HIGH_CONTEXT_STALL_MESSAGE: &str = "上下文占用较高，连续多轮没有新增读取得到的证据或文件修改。若在重复探索，请收敛范围或验证已有结论；不要为了提示而改文件。";
use tool_dispatch::canonical_permission_action;
use tool_dispatch::gateway_slump_signal;
use tool_dispatch::is_file_write_tool;
use tool_dispatch::is_mutating_tool;
use tool_dispatch::is_supported_gateway_tool;
use tool_dispatch::tool_permission_preview;
mod image_gen;
mod run_code_host;
use harness_server_export::{makefun_atif, makefun_deliver};
mod team_receipts;
use run_code_host::format_run_code_failure_json;
#[cfg(all(test, any(windows, target_os = "linux")))]
mod background_tests;
#[cfg(test)]
mod drain_wait_tests;
mod session_actor;
mod sessions;
use sessions::derive_session_title;
use sessions::is_placeholder_session_title;
mod session_constraint;
mod session_settings;
use session_settings::parse_session_selector;
use session_settings::parse_thinking;
use session_settings::parse_tier;
use session_settings::thinking_to_str;
use session_settings::tier_to_str;
pub(crate) mod ledger_nudge;
mod metering;
mod pending_input;
pub(crate) mod turn_quota;
mod turns;
mod usage_receipt;
#[cfg(test)]
use turns::cancel_with_agy_fallback;
mod persistence;
pub(crate) use persistence::append_internal_event;
pub(crate) use persistence::append_observed_event;
use persistence::commit_persistent_event;
use persistence::insert_dedupe_in_tx;
use persistence::lookup_dedupe;
use persistence::parse_idempotent_command;
use persistence::query_dedupe_in_tx;
use persistence::record_runtime_error;
use persistence::runtime_rpc_error;
pub(crate) use sessions::build_child_history_fallback_summary;
/// 供应商公开元数据（不含密钥）/ Public provider metadata (no secrets).
#[derive(Clone)]
pub struct ProviderEntry {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    pub models: Vec<String>,
    pub has_key: bool,
    pub provider: Option<Arc<dyn RequestProvider>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct TurnLiveState {
    session_id: String,
    agy_gateway_route: Option<bool>,
    message_id: String,
    last_step_id: String,
    step_has_emitted: bool,
    run_started_emitted: bool,
    #[serde(default)]
    hot_persist_failed: bool,
    rev: u64,
    text: String,
    reasoning: String,
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

/// 包装 ModelStream，整回合共用同一 message_id 与单调 revision 推送 LiveBlock，确保回合结束时一次性退役。
/// Wraps ModelStream using one message_id and monotonic rev per turn so turn finalization retires all live state.
struct LiveBridgeStream {
    inner: ModelStream,
    dispatcher: Dispatcher,
    session_id: String,
    step_id: String,
    live_state: Arc<Mutex<TurnLiveState>>,
    provider_id: String,
    model_id: String,
    context_window: Option<u64>,
    context_window_source: Option<String>,
    physical_window: Option<u64>,
    clamped: bool,
    run_id: String,
    has_context_snapshot: bool,
    hot_durable: bool,
    part_failure: Option<Arc<Mutex<Option<String>>>>,
    pending_event: Option<tokio::task::JoinHandle<(ModelEvent, bool)>>,
    stream_open: Arc<AtomicBool>,
}

/// 把后端原生会话引用写回 store，供重启后按会话续接。
/// Sink persisting backend-native resume refs so a restarted process resumes the same conversation.
#[derive(Clone)]
struct BackendCheckpointSink {
    store: Store,
    session_id: String,
    backend_kind: String,
}

/// 多供应商运行时后端 / Multi-provider RuntimeBackend backed by RequestProviders.
struct AgyModelStreamAdapter {
    inner: BackendStream,
    dispatcher: Dispatcher,
    session_id: String,
    run_id: String,
    /// 重启后期望续接的原生引用；用于检测后端静默另起新会话。
    expected_resume_ref: Option<String>,
    /// 事件中的 checkpoint 引用 -> 可用于续接的原生会话引用
    /// （agy: conversation_id；claude: claude_session_id）。
    resume_ref_of: Arc<dyn Fn(&str) -> Option<String> + Send + Sync>,
    checkpoint_sink: Option<BackendCheckpointSink>,
    persisted_ref: Option<String>,
    warned_divergence: bool,
    checkpoints_committed: bool,
    pending_context_ack: Option<u64>,
}

struct RegisteredProvider {
    entry: ProviderEntry,
    keeper: Arc<crate::cache_keepalive::ProviderRegistration>,
}

pub struct ProviderRegistry {
    pub(crate) chatgpt: Arc<harness_providers::chatgpt::session::ChatGptSession>,
    pub(crate) agy_accounts: Arc<harness_providers::agy_accounts::AgyAccountSession>,
    pub(crate) catalog: Arc<crate::provider_catalog::Catalog>,
    pub(crate) decision: Arc<harness_providers::decision::DecisionBackend>,
    pub(crate) cache_keepalive: Arc<crate::cache_keepalive::State>,
    providers: Mutex<BTreeMap<String, RegisteredProvider>>,
    pub(crate) dispatcher: Dispatcher,
    run_live_states: Arc<Mutex<HashMap<String, Arc<Mutex<TurnLiveState>>>>>,
    /// Sessions whose next Claude bridge request must open a fresh native window first (safety-classifier block).
    safety_window_switch: Arc<Mutex<std::collections::HashSet<String>>>,
    agy_bridge: Mutex<Option<Arc<AgyBridge>>>,
    agy_gateway_config: Mutex<harness_providers::GeminiNativeConfig>,
    agy_gateway: Mutex<Option<Arc<harness_providers::GeminiNativeProvider>>>,
    agy_gateway_sidecar: Option<Arc<harness_providers::agy_gateway_sidecar::AgyGatewaySidecar>>,
    keeper_http: Mutex<Option<Arc<dyn harness_providers::keeper_http::KeeperHttpClient>>>,
    native_stream_tracker: Arc<harness_providers::keeper_http::NativeStreamTracker>,
    claude_bridge: Mutex<Option<Arc<ClaudeBridge>>>,
    claude_channel_write: Mutex<()>,
    agy_mcp: Arc<crate::agy_mcp::AgyMcpServer>,
    pub(crate) mcp_host: Arc<harness_tools::mcp::McpHost>,
    keeper_tools: Mutex<Option<keeper_tools::KeeperToolServices>>,
    background_on_session_end: Mutex<harness_tools::BackgroundOnSessionEnd>,
    background_breakaway: AtomicBool,
    pub(crate) mcp_settings_write: Mutex<()>,
    /// 由 RuntimeService 注入，用于持久化后端原生会话引用。
    /// Injected by RuntimeService to persist backend-native resume refs.
    store: Mutex<Option<Store>>,
    config_model_overrides: Mutex<BTreeMap<String, BTreeMap<String, harness_providers::ModelCapabilityOverride>>>,
    prefetch_controls: Arc<Mutex<HashMap<String, (String, CancellationToken)>>>,
    makefun: automation::AutomationEngine,
    subagent_runs: Mutex<HashMap<String, subagent_background::LiveRun>>,
    subagent_projections: Mutex<HashMap<String, sessions::SubagentEventProjection>>,
    pending_submissions: Mutex<std::sync::Weak<Mutex<HashMap<String, usize>>>>,
    pub clock: Arc<dyn harness_types::Clock>,
}

/// 各会话能力按实际选中的供应商取值，不从 HashMap 任取。
/// Resolve capabilities from this session's selected provider, not arbitrary map order.
struct SessionBackend {
    registry: Arc<ProviderRegistry>,
    session_id: String,
    provider: Mutex<String>,
    api_child: Option<Arc<subagent::api::Execution>>,
}
/// Real prefetch decision adapter calling the low-tier RequestProvider and parsing JSON slice decisions.
#[derive(Default, Clone, Debug, serde::Serialize)]
struct PrefetchStageTimings {
    collect_fs_ms: u64,
    collect_db_ms: u64,
    collect_total_ms: u64,
    rules_ms: u64,
    decision_api_ms: u64,
    low_prepare_ms: u64,
    low_start_ms: u64,
    low_stream_ms: u64,
    low_locate_ms: u64,
    locate_ms: u64,
    locate_candidates: u64,
    locate_slices: u64,
    locate_diagnostics: u64,
    materialize_ms: u64,
    prefetch_run_ms: u64,
    total_ms: u64,
    backend: String,
    prefetch_mode: String,
    resolved_path: String,
    subagent_duration_ms: u64,
    subagent_timed_out: bool,
    subagent_partial: bool,
    action: String,
    input_id: String,
    main_model: String,
    #[serde(skip)]
    turn_decision: Option<harness_providers::decision::DecisionResult<harness_providers::decision::TurnDecision>>,
    #[serde(skip)]
    prefetch_stages: harness_types::events::PrefetchStages,
    #[serde(skip)]
    prefetch_recommended: bool,
    #[serde(skip)]
    auto_mode: Option<harness_types::auto_tier::AutoTierMode>,
    #[serde(skip)]
    skip_decision_reason: Option<String>,
    #[serde(skip)]
    auto_off_checked: bool,
}

mod auto_makefun;
mod auto_selection;
mod automation;
mod prefetch_next;
mod workbench;

struct ProviderPrefetchModel {
    registry: Arc<ProviderRegistry>,
    session_id: String,
    workspace_root: PathBuf,
    timings: Arc<Mutex<PrefetchStageTimings>>,
    tool_runner: Option<Arc<SessionToolRunner>>,
}

/// 权限决议 / Permission decision outcome.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PermissionDecisionKind {
    Once,
    Always,
    Reject,
}

struct PendingPermission {
    call_id: String,
    session_id: String,
    background_child: Option<String>,
    action: String,
    waiter: Option<oneshot::Sender<PermissionDecisionKind>>,
    resolved_decision: Option<PermissionDecisionKind>,
    expires_at_ms: i64,
    seq: u64,
}

/// 权限门禁管理器 / In-flight permission request manager backed by Dispatcher.
pub struct PermissionManager {
    dispatcher: Dispatcher,
    entries: Arc<Mutex<HashMap<String, PendingPermission>>>,
    // Populated only for detached executions. Regular tools must not scan historical approvals.
    hot_resends: Arc<Mutex<HashMap<String, String>>>,
    always_rules: Arc<Mutex<BTreeSet<(String, String)>>>,
    /// Rules restricted to a directory or a command prefix: (session, action, directory, command_prefix).
    scoped_rules: Arc<Mutex<BTreeSet<(String, String, String, String)>>>,
    store: Option<Store>,
    background_child: Option<(String, String)>,
    clock: Arc<dyn harness_types::Clock>,
}

/// 真实会话工具执行器：接入 ToolGateway、rationale 校验、权限门禁与静默预检。
/// Real per-session ToolRunner backed by ToolGateway, rationale check, permission gate, and preflight.
#[derive(Clone)]
pub struct SessionToolRunner {
    session_id: String,
    workspace_id: String,
    features: Arc<Mutex<HarnessFeatures>>,
    policy_id: Arc<Mutex<String>>,
    dispatcher: Dispatcher,
    permissions: Arc<PermissionManager>,
    gateway: Arc<Mutex<ToolGateway>>,
    browser: harness_tools::browser::BrowserSession,
    jobs: harness_tools::JobRegistry,
    execution_slot: tool_dispatch::ToolLane,
    background_shell: Arc<tokio::sync::Mutex<()>>,
    keeper_bash_enabled: Arc<AtomicBool>,
    script_lane: tool_dispatch::ToolLane,
    keeper_run_code: keeper_run_code::RunCodeSlot,
    run_code_runner: Arc<Mutex<RunCodeRunner>>,
    readonly_tool_access: Option<bool>,
    is_subagent: bool,
    api_parent_id: Option<String>,
    team_job: Option<String>,
    api_child: Option<Arc<subagent::api::Execution>>,
    child_event_session_id: Option<String>,
    /// 仅子代理：待随工具结果送达的额度收尾通知 / Subagents only: quota notices to hand over with a tool result.
    quota_notes: Option<Arc<Mutex<HashMap<String, String>>>>,
    window_server: std::sync::Weak<crate::agy_mcp::AgyMcpServer>,
    subagent_registry: Option<std::sync::Weak<ProviderRegistry>>,
    child_slots: Option<Arc<tokio::sync::Semaphore>>,
    child_override: Option<automation::ChildRouteOverride>,
    hot_child_replies: Arc<Mutex<HashMap<String, tokio::sync::watch::Sender<Option<ToolExecResult>>>>>,
    mcp_host: Option<Arc<harness_tools::mcp::McpHost>>,
    workspace_root: PathBuf,
    store: Store,
    slump_context: Arc<Mutex<subagent::SlumpContext>>,
    /// 本回合的读取与工具入参观察，用于预取效果判定；由真实会话挂接共享实例。
    /// This turn's read and tool-argument observations, used for the prefetch outcome event.
    observations: crate::prefetch_outcome::TurnObservations,
    /// 本会话读写过的文件相对路径列表（去重保序），供预取递归候选收集使用。
    touched_files: Arc<Mutex<Vec<String>>>,
    behavior_gate: Arc<Mutex<Option<Arc<Mutex<harness_runtime::BehaviorGate>>>>>,
    behavior_gate_clock: Arc<Mutex<Option<Arc<dyn harness_runtime::Clock>>>>,
    behavior_gate_context_tokens: Arc<std::sync::atomic::AtomicU64>,
    behavior_gate_subagent_exposed: Arc<AtomicBool>,
    behavior_gate_forbids_delegation: Arc<AtomicBool>,
    behavior_gate_readonly_intent: Arc<AtomicBool>,
    #[cfg(test)]
    subagent_timeout_override_ms: Arc<Mutex<Option<u64>>>,
}

struct SessionRunCodeHost {
    child_runner: Option<SessionToolRunner>,
    /// Accounts for h.image_gen.
    chatgpt: Option<Arc<harness_providers::chatgpt::session::ChatGptSession>>,
    job_execution: Option<harness_tools::jobs::JobExecution>,
    pinned_policy: Option<String>,
    readonly_tool_access: Option<bool>,
    managed_timeout_ms: Option<u64>,
    images: Vec<harness_types::ToolImage>,
    session_id: String,
    /// 审批挂靠的会话：API 子代理是父会话，其余同 session_id / Session approvals belong to: the parent for an API child, otherwise session_id.
    permission_session: String,
    call_id: String,
    policy: Arc<Mutex<String>>,
    permissions: Arc<PermissionManager>,
    gateway: Arc<Mutex<ToolGateway>>,
    browser: harness_tools::browser::BrowserSession,
    store: Store,
    tokio_handle: tokio::runtime::Handle,
    async_cancel: CancellationToken,
    tracked_op_succeeded: bool,
    slump_outcomes: Vec<Option<harness_runtime::SlumpSignal>>,
    observations: crate::prefetch_outcome::TurnObservations,
    pub(super) h_summary: run_code_host::HSummaryTracker,
}

struct RpcCancelHookGuard {
    cancel: Option<CancelToken>,
    hook_id: Option<u64>,
}

struct ActiveSessionState {
    handle: SessionActorHandle,
    workspace_id: String,
    workspace_root: PathBuf,
    features: Arc<Mutex<HarnessFeatures>>,
    policy_id: Arc<Mutex<String>>,
    /// 保留工具执行器，取消归档时可原样重新注册 MCP 凭证。
    /// Kept so un-archiving can re-register the MCP credentials for this session.
    tool_runner: Arc<dyn ToolRunner>,
    session_tool_runner: Arc<SessionToolRunner>,
    /// 与执行器共享的观察缓冲，回合结束时被取走统计。
    /// Observation buffers shared with the runner; drained at turn end for the outcome event.
    observations: crate::prefetch_outcome::TurnObservations,
    _job_notifications: job_notifications::NotificationWorker,
}

/// 已装配的运行时服务（挂载于 Server）/ Wired runtime service attached to Server.
#[derive(Clone)]
pub struct RuntimeService {
    pub store: Store,
    pub dispatcher: Dispatcher,
    pub registry: Arc<ProviderRegistry>,
    pub permissions: Arc<PermissionManager>,
    pub default_bindings: Arc<Mutex<Vec<TierBindingInfo>>>,
    sessions: Arc<Mutex<HashMap<String, ActiveSessionState>>>,
    /// Per-session initialisation locks so one session's cold start never blocks the others.
    session_init_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    workspaces_base_dir: PathBuf,
    prefetch_slots: Arc<tokio::sync::Semaphore>,
    update_gate: Arc<tokio::sync::Mutex<()>>,
    /// Per-session admission/mutation locks so concurrent sessions do not serialize on one global mutex.
    session_gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pending_submissions: Arc<Mutex<HashMap<String, usize>>>,
    rewinding: Arc<Mutex<std::collections::HashSet<String>>>,
    startup_warnings: Vec<String>,
    hot_drain: Arc<AtomicBool>,
    /// Woken when a drain attempt is abandoned; admission waits on it instead of failing at once.
    hot_drain_notify: Arc<tokio::sync::Notify>,
    /// Woken when a drain begins so blocked job waits return early (hot_drain_notify fires on release only).
    hot_drain_started: Arc<tokio::sync::Notify>,
    /// Upper bound (ms) a send waits for the drain to end before HOT_DEPLOY_DRAINING.
    hot_drain_wait_ms: Arc<std::sync::atomic::AtomicU64>,
    hot_user_turns: Arc<Mutex<HashMap<(String, String), turns::TrackedUserTurn>>>,
    hot_native_prepared: Arc<Mutex<Option<(u64, Vec<hot::NativePrepared>)>>>,
    hot_prepared: Arc<Mutex<Option<(u64, Vec<hot::Prepared>)>>>,
    hot_detached_tools: Arc<Mutex<Option<KeeperToolHandoff>>>,
    hot_deployer: Arc<Mutex<Option<(u64, String)>>>,
    usage_projections: Arc<Mutex<HashMap<String, metering::UsageProjection>>>,
}

mod hot;
pub use hot::{HotDetachError, HOT_HANDOFF_VERSION};
mod config_tiers;
mod context_usage;
mod data_controls;
#[cfg(test)]
mod data_controls_tests;
mod job_notifications;
mod quota_automation;
pub(crate) use quota_automation::CHILD_HOLD_GRACE_MS;
mod recovery;
mod subagent_background;

impl RuntimeService {
    pub fn new(
        store: Store,
        dispatcher: Dispatcher,
        registry: Arc<ProviderRegistry>,
        default_bindings: Vec<TierBindingInfo>,
    ) -> Result<Self> {
        let svc = Self::assemble_pre_resume(store, dispatcher, registry, default_bindings);
        let _ = std::fs::create_dir_all(&svc.workspaces_base_dir);
        svc.seed_tiers_if_empty()?;
        svc.backfill_legacy_session_titles()?;
        svc.recover_interrupted(None, "宿主重启中断，可重试")?;
        // Each call below releases the writer transaction and dispatcher gate before the next run.
        for (sid, run) in svc.store.read_with(harness_store::part_compaction::pending_runs)? {
            if let Err(error) = persistence::compact_turn_parts(&svc.dispatcher, &sid, &run) {
                eprintln!("startup part compaction failed for {sid}/{run}: {error}");
            }
        }
        job_notifications::recover_bridge_jobs(&svc.store, &svc.dispatcher)?;
        subagent_background::recover(&svc.dispatcher)?;
        if tokio::runtime::Handle::try_current().is_ok() {
            svc.resume_cache_keepers()?;
            svc.resume_pending_inputs()?;
            svc.resume_pending_job_notifications()?;
        }
        Ok(svc)
    }

    /// Assemble runtime state without cold recovery or waking any actors.
    /// A hot adopter must hydrate continuations before opening admission.
    pub fn assemble_pre_resume(
        store: Store,
        dispatcher: Dispatcher,
        registry: Arc<ProviderRegistry>,
        default_bindings: Vec<TierBindingInfo>,
    ) -> Self {
        let workspaces_base_dir = store.root_dir().join("workspaces");
        let permissions = Arc::new(
            PermissionManager::with_clock(dispatcher.clone(), Arc::clone(&registry.clock)).with_store(store.clone()),
        );
        // 让后端桥接层能持久化/恢复原生会话引用（重启续接）。
        registry.set_store(store.clone());
        let registry_ref = Arc::downgrade(&registry);
        let builtin_prices = harness_providers::prefetch_cost::default_prices();
        registry.decision.set_model_price_source(Arc::new(move || {
            registry_ref.upgrade().map_or_else(BTreeMap::new, |registry| {
                registry
                    .capability_table()
                    .default_prices()
                    .into_iter()
                    .filter(|(key, price)| builtin_prices.get(key) != Some(price))
                    .collect()
            })
        }));
        let mut startup_warnings = Vec::new();
        if let Some(claude) = registry.claude_bridge() {
            if let Some(warning) = claude.check_dependencies() {
                eprintln!("Warning: {warning}");
                startup_warnings.push(warning);
            }
        }
        let svc = Self {
            store,
            dispatcher,
            registry,
            permissions,
            default_bindings: Arc::new(Mutex::new(default_bindings)),
            sessions: Arc::default(),
            session_init_locks: Arc::default(),
            workspaces_base_dir,
            prefetch_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            update_gate: Arc::new(tokio::sync::Mutex::new(())),
            session_gates: Arc::default(),
            pending_submissions: Arc::new(Mutex::new(HashMap::new())),
            rewinding: Default::default(),
            startup_warnings,
            hot_drain: Arc::new(AtomicBool::new(false)),
            hot_drain_notify: Default::default(),
            hot_drain_started: Default::default(),
            hot_drain_wait_ms: Arc::new(std::sync::atomic::AtomicU64::new(90_000)),
            hot_deployer: Default::default(),
            hot_detached_tools: Default::default(),
            hot_user_turns: Default::default(),
            hot_native_prepared: Default::default(),
            hot_prepared: Default::default(),
            usage_projections: Default::default(),
        };
        *svc.registry.pending_submissions.lock().expect("pending submissions host") =
            Arc::downgrade(&svc.pending_submissions);
        svc
    }

    /// 服务退出时关闭 AGY / Claude 两个桥接的全部会话与子进程，并等待清理完成（带超时）。
    /// 返回 (agy 会话数, claude 会话数)。
    /// Shut down both backend bridges and their child processes on service exit, bounded by timeout.
    pub fn startup_warnings(&self) -> &[String] {
        &self.startup_warnings
    }

    fn background_owner(&self, session: &str) -> harness_tools::BackgroundOwner {
        harness_tools::BackgroundOwner {
            root: self.store.root_dir().to_owned(),
            session: session.to_owned(),
            policy: *self.registry.background_on_session_end.lock().unwrap(),
            breakaway: false,
        }
    }

    fn close_background_session(&self, session: &str) {
        if let Err(error) = self.background_owner(session).close() {
            eprintln!("background session cleanup failed: {error}");
        }
    }

    fn delete_background_session(&self, session: &str) {
        self.close_background_session(session);
        #[cfg(target_os = "linux")]
        if let Err(error) = self.background_owner(session).delete_session_daemons() {
            eprintln!("deleted session daemon cleanup failed: {error}");
        }
    }

    pub(crate) fn close_background_sessions(&self) {
        // A hot handoff replaces the brain, not the session. Policy applies only on real close.
        if self.hot_drain.load(Ordering::Acquire) {
            return;
        }
        let ids: Vec<_> = self.sessions.lock().expect("sessions").keys().cloned().collect();
        for id in ids {
            self.close_background_session(&id);
        }
    }

    pub async fn shutdown(&self) {
        self.registry.stop_child_keepers();
        let sessions: Vec<_> = {
            let mut map = self.sessions.lock().expect("sessions");
            map.drain().map(|(_, st)| st).collect()
        };
        for st in sessions {
            st._job_notifications.shutdown().await;
            let _ = st.handle.shutdown().await;
            self.close_background_session(&st.session_tool_runner.session_id);
        }
        if let Err(error) = subagent_background::recover(&self.dispatcher) {
            eprintln!("background subagent shutdown recovery failed: {error}");
        }
        let _ = self.registry.cancel_subagents(None, None).await;
        let _ = self.shutdown_backends(Duration::from_secs(2)).await;
        // Mark jobs interrupted before process teardown so cancellation cannot overwrite restart recovery.
        if let Err(error) = job_notifications::recover_bridge_jobs(&self.store, &self.dispatcher) {
            eprintln!("bridge job shutdown recovery failed: {error}");
        }
        self.registry.agy_mcp.shutdown();
        self.registry.mcp_host.shutdown();
    }

    pub async fn shutdown_backends(&self, timeout: Duration) -> (usize, usize) {
        if let Some(sidecar) = &self.registry.agy_gateway_sidecar {
            sidecar.shutdown(timeout).await;
        }
        let mut agy_sessions = 0usize;
        let mut claude_sessions = 0usize;
        if let Some(agy) = self.registry.agy_bridge() {
            agy_sessions = agy.shutdown(timeout).await;
        }
        if let Some(claude) = self.registry.claude_bridge() {
            claude_sessions = claude.shutdown(timeout).await;
        }
        (agy_sessions, claude_sessions)
    }
}

#[cfg(test)]
mod review_feature_signal_tests {
    use super::*;
    #[test]
    fn anti_slump_ignores_permissions_cancellation_and_timeout() {
        let failed = json!({"status":"failed","exit_code":7});
        assert!(matches!(
            gateway_slump_signal("bash", Ok(&failed)),
            Some(harness_runtime::SlumpSignal::BashNonZeroExit { exit_code: 7 })
        ));
        for status in ["cancelled", "timed_out", "succeeded"] {
            assert!(gateway_slump_signal("bash", Ok(&json!({"status":status,"exit_code":7}))).is_none());
        }
        assert!(gateway_slump_signal("bash", Err(&ToolsError::PermissionDenied("denied".into()))).is_none());
        assert!(gateway_slump_signal("bash", Err(&ToolsError::Cancelled("cancelled".into()))).is_none());
        assert!(gateway_slump_signal("read", Ok(&failed)).is_none());
    }
}
#[cfg(test)]
#[path = "runtime_bridge/attachment_tests.rs"]
mod attachment_tests;
#[path = "runtime_bridge/browser.rs"]
mod browser;
#[cfg(test)]
#[path = "runtime_bridge/cache_keepalive_off_tests.rs"]
mod cache_keepalive_off_tests;
#[cfg(test)]
#[path = "runtime_bridge/cache_keepalive_tests.rs"]
mod cache_keepalive_tests;
#[cfg(test)]
mod chatgpt_tests;
#[path = "runtime_bridge/tool_display.rs"]
pub(crate) mod tool_display;

#[cfg(test)]
#[path = "runtime_bridge/claude_channel_tests.rs"]
mod claude_channel_tests;
#[cfg(test)]
mod d4_behavior_gate_tests;
#[cfg(test)]
#[path = "decision_settings_tests.rs"]
mod decision_settings_tests;
#[cfg(test)]
mod history_search_tests;
#[cfg(test)]
mod input_delivery_tests;
#[cfg(test)]
mod ledger_evidence_tests;
#[cfg(test)]
mod mcp_host_tests;
#[cfg(test)]
mod metering_tests;
#[cfg(test)]
mod model_pool_tests;
#[cfg(test)]
mod native_tool_tests;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod prefetch_next_tests;
#[cfg(test)]
mod prefetch_tests;
#[cfg(test)]
mod provider_switch_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod revert_preview_tests;
#[cfg(test)]
mod revert_target_tests;
#[cfg(test)]
mod session_list_tests;
#[path = "runtime_bridge/subagent.rs"]
mod subagent;
#[cfg(test)]
mod subagent_tests;
#[cfg(test)]
mod thinking_tests;
#[cfg(test)]
#[path = "runtime_bridge/tool_image_tests.rs"]
mod tool_image_tests;
#[cfg(test)]
pub(crate) mod w11_review_tests;
#[cfg(test)]
mod w16d_tests;
#[cfg(test)]
mod workbuddy_migration_tests;

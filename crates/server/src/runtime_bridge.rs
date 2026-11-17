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
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{Stream, StreamExt};
use harness_context::{extract_notes_with_seqs, validate_rationale};
use harness_providers::{
    AgyBridge, AgyMcpSessionEnv, BackendStream, ClaudeBridge, ClaudeMcpSessionEnv,
    ClaudeTurnOptions, RequestProvider,
};
use harness_runtime::{
    actor::{
        BoxFuture, ModelStream, RuntimeBackend, SessionActorConfig, SessionActorHandle,
        ToolExecResult, ToolRunner, TurnRequest,
    },
    prefetch::{
        HotFile, PrefetchDecision, PrefetchEvents, PrefetchInput, PrefetchModel, PrefetchPrompt,
        SliceCoordinate, SmartSlicePrefetcher,
    },
    TierRouter, TierRouterConfig, ContextAssemblyConfig, reconstruct_session_context_from_events,
    ActorRevertRequest, ActorCompactRequest, RevertTarget, ContextRevertMode, RuntimeError,
};
use harness_store::{IdempotentCommand, Store};
use harness_tools::{
    encode_tools_error_info, BatchOptions, BatchReport, CancelToken, PreflightStatus,
    RunCodeConfig, RunCodeErrorInfo, RunCodeHost, RunCodeRunner, ToolGateway, ToolsError,
};
use harness_types::{
    events::{Block, PreflightCompileStatus, RunStatus},
    features::FeaturePreset,
    ids::{
        CallId, CommandId, DeviceId, InputId, ProviderId, QuotaBucketId, RunId, SessionId,
        StepId, WorkspaceId,
    },
    tiers::{ModelPoolItem, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
    BackendEvent, HarnessFeatures, HarnessFeaturesPatch, Message, ModelEvent, PersistentEvent,
    PreparedRequest, Provenance, ProviderError, RequestCapabilities, Role,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    auth::{self, Device},
    replay::{decimal, Dispatcher, LiveBlock},
    Error, Result,
};

macro_rules! query_dedupe_in_tx {
    ($tx:expr, $cmd:expr) => {{
        let cmd: &IdempotentCommand = $cmd;
        let mut q = $tx.prepare(
            "SELECT accepted_result_json FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
        )?;
        let mut rows = q.query((cmd.device_id.as_str(), cmd.command_id.as_str()))?;
        let out: std::result::Result<Option<Value>, harness_store::StoreError> =
            if let Some(r) = rows.next()? {
                let s: String = r.get(0)?;
                let val: Value = serde_json::from_str(&s)?;
                Ok(Some(val))
            } else {
                Ok(None)
            };
        out
    }};
}

macro_rules! insert_dedupe_in_tx {
    ($tx:expr, $cmd:expr, $gseq:expr, $accepted_result_json:expr) => {{
        let cmd: &IdempotentCommand = $cmd;
        let gseq_u64: u64 = $gseq;
        let acc_str: &str = $accepted_result_json;
        $tx.execute(
            "INSERT OR IGNORE INTO command_dedupe (
                device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            (
                cmd.device_id.as_str(),
                cmd.command_id.as_str(),
                &cmd.method,
                &cmd.params_hash,
                acc_str,
                gseq_u64 as i64,
                cmd.created_at_ms,
            ),
        )
    }};
}

mod backend_streams;
mod checkpoints;
use checkpoints::load_backend_resume;
use checkpoints::pending_backend_context;
use checkpoints::acknowledge_backend_context;
use checkpoints::checkpoint_native_ref;
mod provider_backend;
use provider_backend::message_text;
mod provider_registry;
mod prefetch_model;
#[cfg(test)]
use prefetch_model::resolved_prefetch_path;
#[cfg(test)]
use prefetch_model::prefetch_skip_reason;
#[cfg(test)]
use prefetch_model::prefetch_stack_seeds;
#[cfg(test)]
use prefetch_model::build_prefetch_agent_brief;
use prefetch_model::NoopPrefetchEvents;
mod prefetch_context;
use prefetch_context::normalize_candidate_path;
#[cfg(test)]
pub(crate) use prefetch_context::collect_prefetch_candidates;
use prefetch_context::collect_prefetch_bounded;
#[cfg(test)]
use prefetch_context::collect_prefetch_context;
#[cfg(test)]
use prefetch_context::prefetch_output_excerpt;
#[cfg(test)]
use prefetch_context::write_prefetch_outcome;
use prefetch_context::write_prefetch_outcome_with_meta;
use prefetch_context::query_session_logs;
mod permissions;
mod tool_dispatch;
use tool_dispatch::is_supported_gateway_tool;
use tool_dispatch::is_mutating_tool;
use tool_dispatch::is_file_write_tool;
use tool_dispatch::canonical_permission_action;
use tool_dispatch::tool_permission_preview;
use tool_dispatch::gateway_slump_signal;
mod run_code_host;
use run_code_host::format_run_code_failure_json;
mod session_actor;
mod sessions;
use sessions::is_placeholder_session_title;
use sessions::derive_session_title;
mod session_settings;
use session_settings::parse_tier;
use session_settings::tier_to_str;
use session_settings::parse_thinking;
use session_settings::thinking_to_str;
use session_settings::parse_session_selector;
mod metering;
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

struct TurnLiveState {
    message_id: String,
    last_step_id: String,
    step_has_emitted: bool,
    run_started_emitted: bool,
    rev: u64,
    text: String,
    reasoning: String,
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
    run_id: String,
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
    pending_context_ack: Option<u64>,
}

pub struct ProviderRegistry {
    pub(crate) chatgpt: Arc<harness_providers::chatgpt::session::ChatGptSession>,
    pub(crate) catalog: Arc<crate::provider_catalog::Catalog>,
    pub(crate) decision: Arc<harness_providers::decision::DecisionBackend>,
    pub(crate) cache_keepalive: Arc<crate::cache_keepalive::State>,
    providers: Mutex<BTreeMap<String, ProviderEntry>>,
    pub(crate) dispatcher: Dispatcher,
    run_live_states: Arc<Mutex<HashMap<String, Arc<Mutex<TurnLiveState>>>>>,
    agy_bridge: Mutex<Option<Arc<AgyBridge>>>,
    claude_bridge: Mutex<Option<Arc<ClaudeBridge>>>,
    agy_mcp: Arc<crate::agy_mcp::AgyMcpServer>,
    /// 由 RuntimeService 注入，用于持久化后端原生会话引用。
    /// Injected by RuntimeService to persist backend-native resume refs.
    store: Mutex<Option<Store>>,
    prefetch_controls: Arc<Mutex<HashMap<String,(String,CancellationToken)>>> ,
}

/// 各会话能力按实际选中的供应商取值，不从 HashMap 任取。
/// Resolve capabilities from this session's selected provider, not arbitrary map order.
struct SessionBackend { registry: Arc<ProviderRegistry>, provider: Mutex<String> }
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
}

mod prefetch_next;
mod auto_selection;

struct ProviderPrefetchModel {
    registry: Arc<ProviderRegistry>,
    session_id: String,
    workspace_root: PathBuf,
    timings: Arc<Mutex<PrefetchStageTimings>>,
    tool_runner: Option<Arc<SessionToolRunner>>,
}

/// 权限决议 / Permission decision outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecisionKind {
    Once,
    Always,
    Reject,
}

struct PendingPermission {
    session_id: String,
    action: String,
    waiter: Option<oneshot::Sender<PermissionDecisionKind>>,
    resolved_decision: Option<PermissionDecisionKind>,
    expires_at_ms: i64,
    seq: u64,
}

/// 权限门禁管理器 / In-flight permission request manager backed by Dispatcher.
pub struct PermissionManager {
    dispatcher: Dispatcher,
    entries: Mutex<HashMap<String, PendingPermission>>,
    always_rules: Mutex<BTreeSet<(String, String)>>,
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
    run_code_runner: Arc<Mutex<RunCodeRunner>>,
    rationale_repairs: Arc<Mutex<HashMap<String, Option<ToolExecResult>>>>,
    subagent_registry: Option<std::sync::Weak<ProviderRegistry>>,
    workspace_root: PathBuf,
    store: Store,
    slump_context: Arc<Mutex<subagent::SlumpContext>>,
    /// 本回合的读取与工具入参观察，用于预取效果判定；由真实会话挂接共享实例。
    /// This turn's read and tool-argument observations, used for the prefetch outcome event.
    observations: crate::prefetch_outcome::TurnObservations,
    /// 本会话读写过的文件相对路径列表（去重保序），供预取递归候选收集使用。
    touched_files: Arc<Mutex<Vec<String>>>,
    #[cfg(test)]
    subagent_timeout_override_ms: Arc<Mutex<Option<u64>>>,
}

struct SessionRunCodeHost {
    images: Vec<harness_types::ToolImage>,
    session_id: String,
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
}

/// 已装配的运行时服务（挂载于 Server）/ Wired runtime service attached to Server.
// 预取期间的已接收输入也阻止回退，Drop 在所有失败路径归还计数。
// Accepted inputs awaiting prefetch also block rewinds; Drop releases every failure path.
struct PendingSubmission { counts: Arc<Mutex<HashMap<String,usize>>>, sid:String }
impl PendingSubmission {
    fn new(counts:Arc<Mutex<HashMap<String,usize>>>,sid:String)->Self {
        *counts.lock().expect("pending").entry(sid.clone()).or_default()+=1;
        Self{counts,sid}
    }
}
impl Drop for PendingSubmission {
    fn drop(&mut self) {
        let mut counts=self.counts.lock().expect("pending");
        if let Some(n)=counts.get_mut(&self.sid) { *n-=1; if *n==0 {counts.remove(&self.sid);} }
    }
}

pub struct RuntimeService {
    pub store: Store,
    pub dispatcher: Dispatcher,
    pub registry: Arc<ProviderRegistry>,
    pub permissions: Arc<PermissionManager>,
    pub default_bindings: Mutex<Vec<TierBindingInfo>>,
    sessions: Mutex<HashMap<String, ActiveSessionState>>,
    workspaces_base_dir: PathBuf,
    prefetch_slots: Arc<tokio::sync::Semaphore>,
    update_gate: tokio::sync::Mutex<()>,
    pending_submissions: Arc<Mutex<HashMap<String,usize>>>,
}

mod recovery;
mod config_tiers;
mod data_controls;
mod context_usage;
#[cfg(test)]
mod data_controls_tests;

impl RuntimeService {
    pub fn new(
        store: Store,
        dispatcher: Dispatcher,
        registry: Arc<ProviderRegistry>,
        default_bindings: Vec<TierBindingInfo>,
    ) -> Result<Self> {
        let workspaces_base_dir = store.root_dir().join("workspaces");
        let _ = std::fs::create_dir_all(&workspaces_base_dir);
        let permissions = Arc::new(PermissionManager::new(dispatcher.clone()));
        // 让后端桥接层能持久化/恢复原生会话引用（重启续接）。
        registry.set_store(store.clone());
        let svc = Self {
            store,
            dispatcher,
            registry,
            permissions,
            default_bindings: Mutex::new(default_bindings),
            sessions: Mutex::new(HashMap::new()),
            workspaces_base_dir,
            prefetch_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            update_gate: tokio::sync::Mutex::new(()),
            pending_submissions: Arc::new(Mutex::new(HashMap::new())),
        };
        svc.seed_tiers_if_empty()?;
        svc.backfill_legacy_session_titles()?;
        svc.recover_interrupted(None)?;
        Ok(svc)
    }

    /// 服务退出时关闭 AGY / Claude 两个桥接的全部会话与子进程，并等待清理完成（带超时）。
    /// 返回 (agy 会话数, claude 会话数)。
    /// Shut down both backend bridges and their child processes on service exit, bounded by timeout.
    pub async fn shutdown(&self) {
        self.registry.stop_child_keepers();
        let handles: Vec<_> = {
            let mut map = self.sessions.lock().expect("sessions");
            map.drain().map(|(_, st)| st.handle).collect()
        };
        for handle in handles {
            let _ = handle.shutdown().await;
        }
        let _ = self.shutdown_backends(Duration::from_secs(2)).await;
        self.registry.agy_mcp.shutdown();
    }

    pub async fn shutdown_backends(&self, timeout: Duration) -> (usize, usize) {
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

    pub async fn turn_send(&self, device: &Device, params: Value) -> Result<Value> {
        let _update_guard = self.update_gate.lock().await;
        let cmd = parse_idempotent_command(device, "turn.send", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let (blocks, attachments) = crate::attachments::resolve(&self.store,&session_id,&params,auth::now_ms())?;
        let display_blocks:Vec<Block>=serde_json::from_value(params["content"].clone())?;
        let user_text = crate::attachments::plain_text(&display_blocks);
        let skip_prefetch = params
            .get("skip_prefetch")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let delivery = params
            .get("delivery")
            .and_then(Value::as_str)
            .unwrap_or("queue")
            .to_owned();

        let tier_ov = params
            .get("tier_override")
            .and_then(Value::as_str)
            .map(parse_tier)
            .transpose()?;
        let model_ov = params
            .get("model_override")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let thinking_ov = params
            .get("thinking_override")
            .and_then(Value::as_str)
            .map(parse_thinking)
            .transpose()?;

        let handle = self.ensure_session(&session_id)?;
        self.validate_selected_provider(&handle,&session_id,tier_ov,model_ov.as_deref()).await?;
        let attachment_delivery=crate::attachments::validate_model(self,&handle,&session_id,tier_ov,model_ov.as_deref(),&blocks).await?;
        let (workspace_id, workspace_root, prefetch_observations, session_tool_runner) = {
            let map = self.sessions.lock().expect("sessions");
            let st = map.get(&session_id).ok_or_else(Error::not_found)?;
            (
                st.workspace_id.clone(),
                st.workspace_root.clone(),
                st.observations.clone(),
                Arc::clone(&st.session_tool_runner),
            )
        };

        let input_id = format!("inp_{}", auth::random_secret()?);
        let now = auth::now_ms();
        let content_ref = self.store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
        let display_content_ref=self.store.put_blob(&serde_json::to_vec(&display_blocks)?,"application/json")?;
        let attachment_ids:Vec<String>=attachments.iter().map(|a|a.id.clone()).collect();
        let evt_id = format!("evt_{}", auth::random_secret()?);
        let user_msg_id = format!("umsg_{}", auth::random_secret()?);

        // 在单写事务中写入 input.enqueued、user message 与 command_dedupe（含完整 acceptance）
        // Commit input.enqueued, user message row, and full acceptance in command_dedupe atomically.
        let sid_tx = session_id.clone();
        let inp_tx = input_id.clone();
        let dev_tx = device.id.clone();
        let auto_title_text = user_text.clone();
        let title_evt_id = format!("evt_{}", auth::random_secret()?);
        let payload_str = serde_json::to_string(&json!({
            "input_id": inp_tx,
            "message_id": user_msg_id,
            "text": user_text.chars().take(4000).collect::<String>(),
            "content_deferred": user_text.chars().count()>4000,
            "content_ref": content_ref,
            "model_content_ref": content_ref,
            "display_content_ref": display_content_ref,
            "requested_delivery": delivery,
            "device_id": dev_tx,
            "attachments": attachments,
            "attachment_delivery": attachment_delivery,
        }))?;
        let body_hash = content_ref.blake3.clone();
        let accepted_message_id=harness_types::MessageId::new(&user_msg_id);
        let u_summary: String = user_text.chars().take(160).collect();
        let cmd_clone = cmd.clone();

        let (acceptance, was_replayed) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok((prev, true));
                    }
                    harness_store::attachments::claim_in_tx(tx,&sid_tx,&attachment_ids)?;
                    let current_seq: i64 = tx.query_row(
                        "SELECT last_seq FROM stream WHERE id = ?1",
                        [&sid_tx],
                        |r| r.get(0),
                    )?;
                    let next_seq = current_seq + 1;
                    tx.execute(
                        "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                        (next_seq, &sid_tx),
                    )?;
                    tx.execute(
                        "INSERT INTO event (
                            event_id, stream_id, seq, type, event_version, at_ms, payload_json
                         ) VALUES (?1, ?2, ?3, 'input.enqueued', 1, ?4, ?5)",
                        (&evt_id, &sid_tx, next_seq, now, &payload_str),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    tx.execute(
                        "INSERT INTO message (
                            id, session_id, run_id, role, finalized_seq, body_hash,
                            skeletal_summary, is_pinned, complete, source_event_id
                         ) VALUES (?1, ?2, NULL, 'user', ?3, ?4, ?5, 0, 1, ?6)",
                        (&user_msg_id, &sid_tx, next_seq, &body_hash, &u_summary, &evt_id),
                    )?;
                    // 首条用户消息把占位标题固化为规范标题；标题只由服务端决定。
                    // The first user message replaces a placeholder title; only the server decides titles.
                    let prev_title: String = tx.query_row(
                        "SELECT title FROM session WHERE id=?1",
                        [&sid_tx],
                        |r| r.get(0),
                    )?;
                    let auto_title = if is_placeholder_session_title(&prev_title) {
                        derive_session_title(&auto_title_text)
                    } else {
                        None
                    };
                    let mut final_seq = next_seq;
                    if let Some(title) = auto_title {
                        final_seq = next_seq + 1;
                        tx.execute(
                            "UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3",
                            (&title, now, &sid_tx),
                        )?;
                        tx.execute(
                            "UPDATE stream SET last_seq=?1 WHERE id=?2",
                            (final_seq, &sid_tx),
                        )?;
                        let payload = serde_json::to_string(&json!({
                            "session_id": sid_tx,
                            "patch": { "title": title },
                            "revision_reason": "first_user_message",
                        }))?;
                        tx.execute(
                            "INSERT INTO event (
                                event_id, stream_id, seq, type, event_version, at_ms, payload_json
                             ) VALUES (?1, ?2, ?3, 'session.changed', 1, ?4, ?5)",
                            (&title_evt_id, &sid_tx, final_seq, now, &payload),
                        )?;
                    }
                    let acc = json!({
                        "input_id": inp_tx,
                        "seq": final_seq.to_string(),
                        "status": "queued",
                        "effective_at": "next_turn",
                    });
                    let acc_str = serde_json::to_string(&acc)?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acc_str)?;
                    Ok((acc, false))
                })
                .map_err(Error::from)
        })?;

        if !was_replayed {
            if delivery == "steer" {
                let agy_run_before = self
                    .registry
                    .agy_bridge()
                    .and_then(|agy| agy.active_turn_run_id(&session_id));
                let was_cancelling = self
                    .registry
                    .agy_bridge()
                    .is_some_and(|agy| agy.is_turn_cancelling(&session_id));
                let claude_run_before = self
                    .registry
                    .claude_bridge()
                    .and_then(|claude| claude.active_turn_run_id(&session_id));
                let agy = self.registry.agy_bridge();
                let (actor_cancelled, _) = cancel_with_agy_fallback(
                    agy.as_deref(), &session_id, agy_run_before.as_deref(), was_cancelling,
                    async { Ok::<_, Error>(handle.cancel_active_turn().await.unwrap_or(false)) },
                ).await?;
                if !actor_cancelled {
                    if let (Some(claude), Some(run_id)) =
                        (self.registry.claude_bridge(), claude_run_before.as_deref())
                    {
                        signal_claude_run_cancel(&claude, run_id).await;
                    }
                }
            }
            let override_sel = if tier_ov.is_some() || model_ov.is_some() || thinking_ov.is_some() {
                Some(harness_types::ModelSelector {
                    tier: tier_ov,
                    explicit_model: model_ov,
                    thinking: thinking_ov,
                    duration: harness_types::OverrideDuration::Turn,
                })
            } else {
                None
            };

            let dispatcher = self.dispatcher.clone();
            let store = self.store.clone();
            let registry = Arc::clone(&self.registry);
            let tier_cfg = self.load_tier_config(&session_id, Tier::Med, Some(&workspace_id))?;
            // Read the actual active target; never assume main == med or change the main router.
            let snapshot = handle.snapshot().await.map_err(|_|Error::internal())?;
            let mut main_price_key=format!("{}/{}",snapshot.active.provider_id,snapshot.active.model_id);
            if let Some(sel)=&override_sel {
                if let Some(model)=&sel.explicit_model { main_price_key=if model.contains('/') {model.clone()} else {String::new()}; }
                else if let Some(tier)=sel.tier {
                    if let Ok(r)=TierRouter::new(self.load_tier_config(&session_id,tier,Some(&workspace_id))?) { main_price_key=format!("{}/{}",r.active().provider_id,r.active().model_id); }
                }
            }
            let sid = session_id.clone();
            let inp_id = input_id.clone();
            let features = self.load_features("session", &session_id)?;
            let prefetch_slots = Arc::clone(&self.prefetch_slots);
            let pending = PendingSubmission::new(Arc::clone(&self.pending_submissions),sid.clone());

            tokio::spawn(async move {
                let pending = pending;
                // 1. 真实预取决策与上下文采集（热文件、账本、近期消息）
                // 1. Real prefetch decision with workspace hot files, ledger notes, and recent turns.
                let pf_total_start = std::time::Instant::now();
                let timings = Arc::new(Mutex::new(PrefetchStageTimings { input_id: inp_id.clone(), main_model: main_price_key, ..Default::default() }));
                let decision_config=registry.decision.config();
                let selection=auto_selection::load(&store,&sid).unwrap_or_else(||harness_types::auto_tier::AutoSelection::manual(snapshot.active.tier,snapshot.active.thinking));
                let selection_enabled=decision_config.auto_tier&&selection.enabled(decision_config.auto_tier_mode)&&override_sel.is_none();
                let shadow=decision_config.auto_tier_shadow&&!selection_enabled;
                let auto_mode=(selection_enabled||shadow).then_some(decision_config.auto_tier_mode);
                timings.lock().expect("timings").auto_mode=auto_mode;
                let decision_model = Arc::new(ProviderPrefetchModel {
                        registry: Arc::clone(&registry),
                        session_id: sid.clone(),
                        workspace_root: workspace_root.clone(),
                        timings: Arc::clone(&timings),
                        tool_runner: Some(Arc::clone(&session_tool_runner)),
                    });
                let prefetcher = SmartSlicePrefetcher::new(decision_model.clone(),Arc::new(NoopPrefetchEvents));
                let touched_snapshot = session_tool_runner.touched_files_snapshot();
                let collect_start = std::time::Instant::now();
                let (hot_files, ledger_text, recent_turns, recent_tool_outputs, collect_fs_ms, collect_db_ms) = collect_prefetch_bounded(
                    &features, skip_prefetch, store.clone(), sid.clone(), workspace_root.clone(), touched_snapshot, prefetch_slots,
                ).await;
                let collect_total_ms = collect_start.elapsed().as_millis() as u64;
                {
                    let mut t = timings.lock().expect("timings");
                    t.collect_fs_ms = collect_fs_ms;
                    t.collect_db_ms = collect_db_ms;
                    t.collect_total_ms = collect_total_ms;
                }
                // Exactly one logical pre-turn API call. It runs even for first turns, skip_prefetch,
                // disabled prefetch; manual selection adds no question unless shadow mode is enabled.
                if auto_mode.is_some() {
                    let tail=auto_selection::assistant_tail(&store,&sid);
                    let decision_text=harness_types::auto_tier::decision_input(snapshot.active.tier,snapshot.active.thinking,&user_text,&tail);
                    let prompt=PrefetchPrompt {target:snapshot.active.clone(),user_text:decision_text,ledger_and_notes:ledger_text.clone(),hot_files:hot_files.clone(),recent_text_turns:recent_turns.clone(),recent_tool_outputs:recent_tool_outputs.clone()};
                    let start=std::time::Instant::now();
                    let result=decision_model.request_merged(&prompt).await;
                    let mut t=timings.lock().expect("timings");
                    t.decision_api_ms=start.elapsed().as_millis() as u64;
                    t.turn_decision=Some(result);
                }
                let prefetch_mode_name = registry.decision.config().prefetch_mode;
                let mut prefetched_slices = Vec::new();
                let mut outcome_slices = Vec::new();
                let mut prefetch_harness_notes = Vec::new();
                let mut prefetch_agent_meta = None;
                if let Ok(router) = TierRouter::new(tier_cfg) {
                    let run_start = std::time::Instant::now();
                    let pre_out = prefetcher
                        .run(
                            &features,
                            &router,
                            PrefetchInput {
                                input_id: InputId::new(&inp_id),
                                skip_prefetch,
                                workspace_root,
                                ledger_and_notes: ledger_text,
                                hot_files,
                                recent_text_turns: recent_turns,
                                recent_tool_outputs,
                                user_text: user_text.clone(),
                                screenshots: vec![],
                                main_supports_vision: false,
                            },
                        );
                    // Auto tier does not add another pre-turn latency window.
                    let pre_out=if auto_mode.is_some() {
                        tokio::time::timeout(harness_runtime::prefetch::HARD_TIMEOUT.saturating_sub(pf_total_start.elapsed()),pre_out).await.ok()
                    } else {Some(pre_out.await)};
                    if let Some(mut pre_out)=pre_out {
                    let run_ms = run_start.elapsed().as_millis() as u64;
                    prefetch_next::annotate_completion(&timings, &mut pre_out.event);
                    if let Err(e) = commit_persistent_event(&dispatcher, &sid, None, &pre_out.event) {
                        record_runtime_error(&dispatcher, &sid, None, "prefetch.event", &e.to_string());
                    }
                    if features.enable_prefetch && !skip_prefetch {
                        let mut t = timings.lock().expect("timings").clone();
                        t.prefetch_run_ms = run_ms;
                        t.materialize_ms = run_ms.saturating_sub(t.rules_ms + t.decision_api_ms + t.low_locate_ms + t.locate_ms + t.subagent_duration_ms);
                        t.total_ms = pf_total_start.elapsed().as_millis() as u64;
                        t.action = format!("{:?}", pre_out.action).to_lowercase();
                        if t.resolved_path.is_empty() { t.resolved_path = if t.action == "skipped" { "skipped" } else { "fallback" }.into(); }
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "prefetch.timing",
                            None,
                            serde_json::to_value(&t).unwrap_or(Value::Null),
                            None,
                            auth::now_ms(),
                        );
                    }
                    prefetched_slices = pre_out.slices;
                    outcome_slices = pre_out.outcome_slices;
                    prefetch_harness_notes = pre_out.harness_notes;
                    prefetch_agent_meta = pre_out.agent_meta;
                    } else {
                        append_observed_event(&dispatcher,&sid,"prefetch.timeout",None,json!({"input_id":inp_id,"reason":"shared_pre_turn_deadline"}),None,auth::now_ms());
                    }
                }
                let mut req = TurnRequest::new(crate::attachments::plain_text(&blocks)).with_input_id(inp_id.clone()).with_content(blocks);
                if auto_mode.is_some() {
                    let result=timings.lock().expect("timings").turn_decision.clone();
                    let (direction,confidence,reason)=match result {
                        Some(harness_providers::decision::DecisionResult::Available(d))=>{let reason=match d.direction.as_deref(){Some("up")=>"持续任务需要更深入推理",Some("down")=>"难任务已结束且后续更简单",_=>"保持当前，避免短跟进误降"};(d.direction,d.confidence,reason.to_owned())},
                        Some(harness_providers::decision::DecisionResult::Unavailable(r))=>(None,None,r),
                        None=>(None,None,"decision_not_run".into()),
                    };
                    req.tier_advice=Some(harness_types::auto_tier::TierAdvice{input_id:inp_id.clone(),mode:auto_mode.unwrap(),suggested:None,suggested_effort:None,baseline_tier:selection.baseline_tier,baseline_effort:selection.baseline_effort,score:confidence,reason,downgrade_confirmations:decision_config.tier_downgrade_confirmations,shadow,direction,confidence});
                }
                req.accepted_message_id=Some(accepted_message_id);
                if let Some(sel) = override_sel {
                    req = req.with_override(sel);
                }
                // 保留本回合实际注入的切片，回合结束时与读取观察对照。
                // Keep this turn's injected slices for the outcome comparison at turn end.
                req.prefetched_slices = prefetched_slices.clone();
                if !prefetch_harness_notes.is_empty() {
                    req = req.with_harness_notes(prefetch_harness_notes);
                }
                // 清空上一回合遗留的观察，保证统计只覆盖本回合。
                // Clear stale observations so the stats cover this turn only.
                prefetch_observations.clear();

                // 2. 向 SessionActor 提交回合，若 QueueFull 或关闭则显式落盘终态 input.cancelled
                // 2. Submit turn to SessionActor; commit terminal input.cancelled if QueueFull/closed.
                let reply_rx = match handle.submit_turn_channel(req).await {
                    Ok(rx) => rx,
                    Err(err) => {
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "input.cancelled",
                            None,
                            json!({"input_id": inp_id, "reason": err.to_string()}),
                            None,
                            auth::now_ms(),
                        );
                        return;
                    }
                };
                // 保留可回退屏障直到正文、笔记和终态全部落盘 / Keep the revert barrier through all finalization writes.
                let mut outcome = match reply_rx.await {
                    Ok(Ok(o)) => o,
                    Ok(Err(err)) => {
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "input.cancelled",
                            None,
                            json!({"input_id": inp_id, "reason": err.to_string()}),
                            None,
                            auth::now_ms(),
                        );
                        return;
                    }
                    Err(_) => {
                        append_observed_event(
                            &dispatcher,
                            &sid,
                            "input.cancelled",
                            None,
                            json!({"input_id": inp_id, "reason": "actor_closed"}),
                            None,
                            auth::now_ms(),
                        );
                        return;
                    }
                };

                if let (Ok(ctx),Ok(snap))=(handle.context_snapshot().await,handle.snapshot().await) {
                    let source=serde_json::to_value(ctx.window_usage_source).ok().and_then(|v|v.as_str().map(str::to_owned)).unwrap_or_else(||"local_estimated".into());
                    let value=registry.context_usage_value(snap.active.provider_id.as_str(),&snap.active.model_id,ctx.effective_window_tokens,&source);
                    append_observed_event(&dispatcher,&sid,"context.usage",Some(outcome.run_id.as_str()),value,None,auth::now_ms());
                }
                if let Some(harness_context::SquashOutcome::DegradeToHandoffOnly { warning }) = &outcome.squash_outcome {
                    append_observed_event(&dispatcher,&sid,"provider.warning",None,json!({"code":"SQUASH_HANDOFF_ONLY","message":warning}),None,auth::now_ms());
                }
                let run_id_str = outcome.run_id.as_str().to_owned();
                if registry.decision.config().prefetch_next { append_observed_event(&dispatcher,&sid,"prefetch.turn_link",None,json!({"input_id":inp_id,"run_id":run_id_str}),None,auth::now_ms()); }
                // 回合结束：取走本回合的观察并写判定事件（agent 模式也记录耗时、token 与超时）。
                // Turn end: drain this turn's observations and write the verdict event.
                if !outcome_slices.is_empty() || prefetch_agent_meta.is_some() {
                    let (reads, tool_inputs) = prefetch_observations.drain();
                    let status_str = serde_json::to_value(outcome.status)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let meta = crate::prefetch_outcome::PrefetchOutcomeMeta {
                        prefetch_mode: prefetch_mode_name.clone(),
                        subagent: prefetch_agent_meta.clone(),
                    };
                    write_prefetch_outcome_with_meta(
                        &dispatcher, &sid, &inp_id, &run_id_str, &status_str,
                        &outcome_slices, &reads,
                        crate::prefetch_outcome::TurnSignals {
                            final_text: &outcome.assistant_text,
                            tool_inputs: &tool_inputs,
                        },
                        Some(&meta),
                    );
                }
                let (msg_id, already_started, partial_text) = registry
                    .take_message_id(&run_id_str)
                    .unwrap_or_else(|| (format!("msg_{run_id_str}"), false, String::new()));
                // 取消/失败不能丢失已经展示的流式正文 / Preserve text already displayed before cancellation or failure.
                if outcome.status != RunStatus::Succeeded && !partial_text.is_empty() { outcome.assistant_text = partial_text; }

                for ev in &outcome.events {
                    if matches!(ev,PersistentEvent::EffortChanged{reason,..} if reason=="SLUMP_GUARD_ESCALATED") { continue; } // Already persisted before RunStarted.
                    if matches!(ev, PersistentEvent::MessageFinalized { .. } | PersistentEvent::NoteRecorded { .. } | PersistentEvent::CheckpointSealed { .. } | PersistentEvent::ContextActivated { .. } | PersistentEvent::RunFinished { .. }) { continue; }
                    if already_started && matches!(ev, PersistentEvent::RunStarted { .. }) {
                        continue;
                    }
                    if let Err(e) = commit_persistent_event(&dispatcher, &sid, Some(&run_id_str), ev) {
                        record_runtime_error(&dispatcher, &sid, Some(&run_id_str), "run.event", &e.to_string());
                    }
                }

                // 成功回合由 runtime 唯一落盘；失败保留部分正文收尾。
                // Runtime is the sole writer for successful turns; retain partial finalization on failure.
                if outcome.status == RunStatus::Succeeded && outcome.events.iter().any(|e|matches!(e,PersistentEvent::MessageFinalized{role:Role::Assistant,..})) {
                    let _ = dispatcher.clear_live_message(&sid, &msg_id);
                    drop(pending);
                    persist_terminal(&dispatcher, &sid, &run_id_str, &outcome.events);
                    return;
                }
                // 3. 正文 <note> 提取、evidence_seq 校验、ledger_note 持久化与消息定稿
                // 3. Extract inline <note>, validate evidence_seq, persist ledger_note, and finalize message.
                let valid_seqs = load_session_seqs(&store, &sid);
                let mut note_res =
                    extract_notes_with_seqs(&outcome.assistant_text, &features, &valid_seqs);
                let mut attribute_diagnostics = Vec::new();
                for note in &mut note_res.notes {
                    if !matches!(note.kind.as_str(), "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice") {
                        attribute_diagnostics.push(format!("INVALID_NOTE_KIND: {} -> progress", note.kind));
                        note.kind = "progress".to_owned();
                    }
                    if let Some(status) = note.status.as_deref() {
                        if status == "completed" {
                            attribute_diagnostics.push("NORMALIZED_NOTE_STATUS: completed -> done".to_owned());
                            note.status = Some("done".to_owned());
                        } else if !matches!(status, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence") {
                            attribute_diagnostics.push(format!("INVALID_NOTE_STATUS: {status} discarded"));
                            note.status = None;
                        }
                    }
                }
                let finalized_text = note_res.cleaned_text.clone();
                let body_ref = match store.put_blob(finalized_text.as_bytes(), "text/plain") {
                    Ok(blob) => Some(blob),
                    Err(e) => {
                        record_runtime_error(&dispatcher, &sid, Some(&run_id_str), "message.blob", &e.to_string());
                        None
                    }
                };
                let fin_evt_id = format!(
                    "evt_{}",
                    auth::random_secret().unwrap_or_else(|_| run_id_str.clone())
                );
                let now_fin = auth::now_ms();
                let complete = outcome.status == RunStatus::Succeeded && body_ref.is_some();

                let mut note_ids = Vec::new();
                let mut note_records = Vec::new();
                for n in &note_res.notes {
                    let nid = format!(
                        "note_{}",
                        auth::random_secret().unwrap_or_else(|_| format!("{now_fin}"))
                    );
                    note_ids.push(nid.clone());
                    note_records.push((nid, n.clone()));
                }

                let payload = json!({
                    "message_id": msg_id,
                    "role": "assistant",
                    "content_ref": body_ref,
                    "text": finalized_text,
                    "extracted_notes": note_ids,
                    "note_diagnostics": note_res.diagnostics,
                    "note_attribute_diagnostics": attribute_diagnostics,
                    "finish": if body_ref.is_none() { "error" } else if complete { "stop" } else { "cancelled" },
                    "complete": complete,
                });
                let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
                let body_hash = body_ref.as_ref().map(|b| b.blake3.clone());
                let summary: String = finalized_text.chars().take(160).collect();

                let error_sid = sid.clone();
                let error_run = run_id_str.clone();
                let error_message = msg_id.clone();
                let error_text = finalized_text.clone();
                let finalized_commit = dispatcher.commit(move |s| {
                    s.write_with(move |tx, _| {
                        let cur: i64 = tx.query_row(
                            "SELECT last_seq FROM stream WHERE id = ?1",
                            [&sid],
                            |r| r.get(0),
                        )?;
                        let mut next_seq = cur;
                        for (nid, note) in &note_records {
                            next_seq += 1;
                            let n_evt_id = format!(
                                "evt_{}",
                                auth::random_secret().unwrap_or_else(|_| nid.clone())
                            );
                            let n_payload = serde_json::to_string(&json!({
                                "note_id": nid,
                                "session_id": sid,
                                "kind": note.kind,
                                "task_key": note.task_key,
                                "status": note.status,
                                "content": note.content,
                                "evidence_seq": note.evidence_seq,
                                "evidence_status": note.evidence_status,
                                "is_pinned": false,
                                "source": "inline_note",
                            }))?;
                            tx.execute(
                                "INSERT INTO event (
                                    event_id, stream_id, seq, type, event_version, at_ms,
                                    operation_id, run_id, payload_json
                                 ) VALUES (?1, ?2, ?3, 'note.recorded', 1, ?4, NULL, ?5, ?6)",
                                (&n_evt_id, &sid, next_seq, now_fin, &run_id_str, &n_payload),
                            )?;
                            tx.execute(
                                "INSERT INTO ledger_note (
                                    id, session_id, kind, task_key, status, content,
                                    evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?9)",
                                (
                                    nid,
                                    &sid,
                                    &note.kind,
                                    &note.task_key,
                                    &note.status,
                                    &note.content,
                                    note.evidence_seq.map(|v| v as i64),
                                    &n_evt_id,
                                    now_fin,
                                ),
                            )?;
                        }
                        next_seq += 1;
                        tx.execute(
                            "INSERT INTO event (
                                event_id, stream_id, seq, type, event_version, at_ms,
                                operation_id, run_id, payload_json
                             ) VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, NULL, ?5, ?6)",
                            (&fin_evt_id, &sid, next_seq, now_fin, &run_id_str, &payload_str),
                        )?;
                        if let Some(bh) = &body_hash {
                            tx.execute(
                                "INSERT INTO message (
                                    id, session_id, run_id, role, finalized_seq, body_hash,
                                    skeletal_summary, is_pinned, complete, source_event_id
                                 ) VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6, 0, ?7, ?8)",
                                (
                                    &msg_id,
                                    &sid,
                                    &run_id_str,
                                    next_seq,
                                    bh,
                                    &summary,
                                    if complete { 1i64 } else { 0i64 },
                                    &fin_evt_id,
                                ),
                            )?;
                        }
                        tx.execute(
                            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                            (next_seq, &sid),
                        )?;
                        Ok(())
                    })
                    .map_err(|e| { eprintln!("message finalization transaction failed: {e}"); Error::from(e) })
                });
                if let Err(e) = finalized_commit {
                    record_runtime_error(&dispatcher, &error_sid, Some(&error_run), "message.finalize", &e.to_string());
                    if let Err(fallback) = append_internal_event(&dispatcher, &error_sid, "message.finalized", Some(&error_run),
                        json!({"message_id": error_message, "role": "assistant", "text": error_text,
                            "complete": false, "finish": "error", "error": "FINALIZATION_FAILED"}), None, auth::now_ms()) {
                        eprintln!("failed to persist finalization failure: {fallback}");
                    }
                }
                let _ = dispatcher.clear_live_message(&error_sid, &error_message);
                drop(pending);
                persist_terminal(&dispatcher, &error_sid, &error_run, &outcome.events);
            });
        }

        Ok(acceptance)
    }

    pub async fn turn_interrupt(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "turn.interrupt", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let run_id = params
            .get("run_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(Error::invalid)?
            .to_owned();

        // Stopping a historical run must not instantiate its backend/model: that
        // configuration may no longer exist, and its process-local actor is gone.
        let _update_guard = self.update_gate.lock().await;
        let exists: bool = self.store.read_with(|c| Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state<>'deleted')",[&session_id],|r|r.get(0))?))?;
        if !exists { return Err(Error::not_found()); }
        let live = self.sessions.lock().expect("sessions").get(&session_id).map(|s|s.handle.clone());
        let agy = self.registry.agy_bridge();
        let was_cancelling = agy.as_ref().is_some_and(|agy| agy.is_turn_cancelling(&session_id));
        let (cancelled, _) = cancel_with_agy_fallback(
            agy.as_deref(), &session_id, Some(&run_id), was_cancelling,
            async {
                match &live {
                    Some(handle) => handle.cancel_run(RunId::new(&run_id)).await.map_err(|_| Error::internal()),
                    None => Ok(false),
                }
            },
        ).await?;
        if cancelled {
            let ids:Vec<String>=self.permissions.entries.lock().expect("permissions").iter()
                .filter(|(_,p)|p.session_id==session_id && p.resolved_decision.is_none()).map(|(id,_)|id.clone()).collect();
            for id in ids { self.permissions.resolve_cancelled(&id); }
        }
        if !cancelled {
            if let Some(claude) = self.registry.claude_bridge() {
                signal_claude_run_cancel(&claude, &run_id).await;
            }
        }
        if !cancelled {
            let idle = match &live {
                None => true,
                Some(handle) => matches!(handle.snapshot().await.map_err(|_|Error::internal())?.state, harness_runtime::actor::SessionActorState::Idle),
            };
            let pending = self.pending_submissions.lock().expect("pending").get(&session_id).copied().unwrap_or(0);
            if idle && pending == 0 { self.recover_interrupted(Some(&session_id))?; }
        }
        let op_id = format!("op_{}", auth::random_secret()?);
        let status = if cancelled {
            "requested"
        } else {
            "already_terminal"
        };
        let acceptance = json!({
            "operation_id": op_id,
            "status": status,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                return Ok(prev);
            }
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?;
        Ok(out)
    }

}

/// Await the actor, then atomically bind escalation to the original run's receiver.
/// A snapshot, even after await, cannot authorize a session-level cancel.
/// Returns (actor_cancelled, backend_signalled) so callers can observe escalation.
async fn cancel_with_agy_fallback<E>(
    agy: Option<&AgyBridge>,
    session_id: &str,
    expected_run_id: Option<&str>,
    was_cancelling: bool,
    cancel: impl std::future::Future<Output = std::result::Result<bool, E>>,
) -> std::result::Result<(bool, bool), E> {
    let cancelled = cancel.await?;
    let signalled = if was_cancelling || !cancelled {
        match (agy, expected_run_id) {
            (Some(agy), Some(run_id)) => agy.signal_run_cancel(session_id, run_id),
            _ => false,
        }
    } else {
        false
    };
    Ok((cancelled, signalled))
}

/// Claude already binds CancelStep's receiver to run_id under the active-turns lock.
async fn signal_claude_run_cancel(claude: &ClaudeBridge, run_id: &str) {
    use harness_providers::BackendControl;
    let _ = claude.command(harness_types::BackendCommand::CancelStep {
        run_id: RunId::new(run_id),
        step_id: StepId::new(""),
    }).await;
}

fn record_runtime_error(dispatcher: &Dispatcher, session_id: &str, run_id: Option<&str>, phase: &str, error: &str) {
    eprintln!("runtime {phase} failed for {session_id}: {error}");
    if let Err(e) = append_internal_event(dispatcher, session_id, "error.recorded", run_id,
        json!({"code": "RUNTIME_COMMIT_FAILED", "scope": phase, "session_id": session_id, "run_id": run_id, "message_key": error, "retryable": false, "terminal": true}), None, auth::now_ms()) {
        eprintln!("runtime error event commit failed: {e}");
    }
}

fn load_session_seqs(store: &Store, session_id: &str) -> BTreeSet<u64> {
    let sid = session_id.to_owned();
    store
        .read_with(move |c| {
            let mut q = c.prepare("SELECT seq FROM event WHERE stream_id = ?1")?;
            let mut rows = q.query([&sid])?;
            let mut set = BTreeSet::new();
            while let Some(r) = rows.next()? {
                set.insert(r.get::<_, i64>(0)? as u64);
            }
            Ok(set)
        })
        .unwrap_or_default()
}


/// 运行时错误映射保留协议错误类别 / Preserve protocol rejection classes.
fn runtime_rpc_error(e: RuntimeError) -> Error {
    match e {
        RuntimeError::NotFound(_) => Error::not_found(),
        RuntimeError::RevisionConflict { .. } => Error::rpc(-32005, "REVISION_CONFLICT"),
        RuntimeError::SessionBusy => Error::rpc(-32006, "SESSION_BUSY"),
        RuntimeError::InvalidArgument(message) if message.starts_with("NOTHING_TO_REVERT") => Error::rpc(-32019, "NOTHING_TO_REVERT"),
        RuntimeError::InvalidArgument(message) if message.starts_with("UNSAFE_REWIND_ANCHOR") => Error::rpc(-32019, "UNSAFE_REWIND_ANCHOR"),
        RuntimeError::InvalidArgument(message) if message.starts_with("UNREACHABLE_FILE_CHECKPOINT") => Error::rpc(-32019, "UNREACHABLE_FILE_CHECKPOINT"),
        RuntimeError::InvalidArgument(_) => Error::invalid(),
        RuntimeError::Rejected(_) => Error::rpc(-32019, "VALIDATION_FAILED"),
        _ => Error::internal(),
    }
}

fn lookup_dedupe(store: &Store, cmd: &IdempotentCommand) -> Result<Option<Value>> {
    let dev = cmd.device_id.as_str().to_owned();
    let cid = cmd.command_id.as_str().to_owned();
    let found: Option<(String,String,String)> = store.read_with(move |c| {
        let mut q = c.prepare(
            "SELECT accepted_result_json,params_hash,method FROM command_dedupe WHERE device_id=?1 AND command_id=?2",
        )?;
        let mut rows = q.query((&dev, &cid))?;
        Ok(if let Some(r) = rows.next()? {
            Some((r.get(0)?,r.get(1)?,r.get(2)?))
        } else {
            None
        })
    })?;
    if let Some((accepted,hash,method))=found {
        if hash!=cmd.params_hash || method!=cmd.method {return Err(Error::rpc(-32009,"COMMAND_CONFLICT"));}
        Ok(Some(serde_json::from_str(&accepted)?))
    } else {Ok(None)}
}



// Best-effort events must still leave a diagnostic when persistence fails.
pub(crate) fn append_observed_event(
    dispatcher: &Dispatcher, stream_id: &str, event_type: &str, run_id: Option<&str>,
    payload: Value, event_id: Option<String>, at_ms: i64,
) {
    if let Err(e) = append_internal_event(dispatcher, stream_id, event_type, run_id, payload, event_id, at_ms) {
        record_runtime_error(dispatcher, stream_id, run_id, event_type, &e.to_string());
    }
}

fn append_internal_event(
    dispatcher: &Dispatcher,
    stream_id: &str,
    event_type: &str,
    run_id: Option<&str>,
    payload: Value,
    event_id: Option<String>,
    at_ms: i64,
) -> Result<u64> {
    let evt_id = match event_id {
        Some(id) => id,
        None => format!("evt_{}", auth::random_secret()?),
    };
    let sid = stream_id.to_owned();
    let etype = event_type.to_owned();
    let rid = run_id.map(str::to_owned);
    let payload_str = serde_json::to_string(&payload)?;
    dispatcher.commit(move |store| {
        store
            .write_with(move |tx, _| {
                let current_seq: i64 = tx.query_row(
                    "SELECT last_seq FROM stream WHERE id = ?1",
                    [&sid],
                    |r| r.get(0),
                )?;
                let next_seq = current_seq + 1;
                tx.execute(
                    "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                    (next_seq, &sid),
                )?;
                tx.execute(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms,
                        operation_id, run_id, payload_json
                     ) VALUES (?1, ?2, ?3, ?4, 1, ?5, NULL, ?6, ?7)",
                    (&evt_id, &sid, next_seq, &etype, at_ms, &rid, &payload_str),
                )?;
                if let Err(e) = harness_store::metering::project_event_in_tx(tx, &sid, &etype, rid.as_deref(), &payload, at_ms) {
                    eprintln!("metering {etype} transaction failed for {sid}: {e}");
                    return Err(e);
                }
                if etype == "run.started" {
                    tx.execute("UPDATE session SET state='running',active_tier=COALESCE(json_extract(?3,'$.tier'),active_tier),updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid,&payload_str))?;
                } else if etype == "run.finished" {
                    tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e WHERE e.stream_id=?2 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,updated_at_ms=?1 WHERE id=?2 AND state IN ('idle','running')",(at_ms,&sid))?;
                }
                Ok(next_seq as u64)
            })
            .map_err(Error::from)
    })
}

/// 终态通知是收尾屏障的最后一步 / Terminal notification is the final step of the persistence barrier.
fn persist_terminal(dispatcher: &Dispatcher, sid: &str, run: &str, events: &[PersistentEvent]) {
    for event in events.iter().filter(|e| matches!(e, PersistentEvent::RunFinished { .. })) {
        if let Err(error) = commit_persistent_event(dispatcher, sid, Some(run), event) {
            record_runtime_error(dispatcher, sid, Some(run), "run.terminal", &error.to_string());
        }
    }
}

fn commit_persistent_event(
    dispatcher: &Dispatcher,
    session_id: &str,
    run_id: Option<&str>,
    ev: &PersistentEvent,
) -> Result<()> {
    let val = serde_json::to_value(ev)?;
    let event_type = val
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let payload_json = val.get("data").cloned().unwrap_or_else(|| json!({}));
    append_internal_event(
        dispatcher,
        session_id,
        &event_type,
        run_id,
        payload_json,
        None,
        auth::now_ms(),
    )?;
    Ok(())
}

fn parse_idempotent_command(
    device: &Device,
    method: &str,
    params: &Value,
) -> Result<IdempotentCommand> {
    let command = params.get("command").ok_or_else(Error::invalid)?;
    let id = command
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(Error::invalid)?;
    let at = command
        .get("created_at_ms")
        .and_then(Value::as_i64)
        .ok_or_else(Error::invalid)?;
    let now = auth::now_ms();
    if at > now + 60_000 || at < now - 24 * 3600 * 1000 {
        return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
    }
    let expected_seq = params
        .get("expected_seq")
        .and_then(Value::as_str)
        .map(decimal)
        .transpose()?;
    // command 的时间戳是重试元数据，不属于业务参数 / Retry timestamps are not business parameters.
    let mut business_params=params.clone();
    if let Some(object)=business_params.as_object_mut() {object.remove("command");}
    let hash = blake3::hash(serde_json::to_string(&business_params)?.as_bytes())
        .to_hex()
        .to_string();
    Ok(IdempotentCommand {
        device_id: DeviceId::new(&device.id),
        command_id: CommandId::new(id),
        method: method.to_owned(),
        params_hash: hash,
        expected_seq,
        created_at_ms: at,
    })
}

#[cfg(test)]
mod review_feature_signal_tests {
    use super::*;
    #[test]
    fn anti_slump_ignores_permissions_cancellation_and_timeout() {
        let failed=json!({"status":"failed","exit_code":7});
        assert!(matches!(gateway_slump_signal("bash",Ok(&failed)),Some(harness_runtime::SlumpSignal::BashNonZeroExit{exit_code:7})));
        for status in ["cancelled","timed_out","succeeded"] {
            assert!(gateway_slump_signal("bash",Ok(&json!({"status":status,"exit_code":7}))).is_none());
        }
        assert!(gateway_slump_signal("bash",Err(&ToolsError::PermissionDenied("denied".into()))).is_none());
        assert!(gateway_slump_signal("bash",Err(&ToolsError::Cancelled("cancelled".into()))).is_none());
        assert!(gateway_slump_signal("read",Ok(&failed)).is_none());
    }
}
#[cfg(test)]
mod chatgpt_tests;
#[cfg(test)]
mod w11_review_tests;
#[path="runtime_bridge/browser.rs"]
mod browser;
#[path="runtime_bridge/subagent.rs"]
mod subagent;
#[cfg(test)]
mod subagent_tests;
#[cfg(test)]
mod metering_tests;
#[cfg(test)]
#[path="runtime_bridge/cache_keepalive_tests.rs"]
mod cache_keepalive_tests;
#[cfg(test)]
#[path="runtime_bridge/cache_keepalive_off_tests.rs"]
mod cache_keepalive_off_tests;
#[cfg(test)]
#[path="decision_settings_tests.rs"]
mod decision_settings_tests;
#[cfg(test)]
mod w16d_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod thinking_tests;
#[cfg(test)]
mod revert_target_tests;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod workbuddy_migration_tests;
#[cfg(test)]
mod model_pool_tests;
#[cfg(test)]
mod prefetch_tests;
#[cfg(test)]
mod prefetch_next_tests;
#[cfg(test)]
mod native_tool_tests;
#[cfg(test)]
mod session_list_tests;
#[cfg(test)]
#[path = "runtime_bridge/attachment_tests.rs"]
mod attachment_tests;
#[cfg(test)]
#[path="runtime_bridge/tool_image_tests.rs"]
mod tool_image_tests;

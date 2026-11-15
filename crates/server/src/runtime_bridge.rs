//! 运行时与供应商桥接层（W11）/ Runtime & provider bridge for harness-server (W11).
//!
//! 负责将 P1a 业务 RPC 连接到 `SessionActorHandle`、`TierRouter`、`SmartSlicePrefetcher` 与 `RequestProvider`，
//! 并将流式活块与持久事件写入 `harness-store` 并经 `Dispatcher` 下发。
//! Bridges P1a business RPCs to `SessionActorHandle`, `TierRouter`, `SmartSlicePrefetcher`, and `RequestProvider`,
//! persisting events to `harness-store` and delivering live/finalized updates via `Dispatcher`.

use std::{
    collections::{BTreeMap, HashMap},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};

use futures_util::Stream;
use harness_providers::RequestProvider;
use harness_runtime::{
    actor::{
        BoxFuture, ModelStream, RuntimeBackend, SessionActorConfig, SessionActorHandle,
        ToolExecResult, ToolRunner, TurnRequest,
    },
    prefetch::{
        PrefetchDecision, PrefetchEvents, PrefetchInput, PrefetchModel, PrefetchPrompt,
        SmartSlicePrefetcher,
    },
    TierRouter, TierRouterConfig,
};
use harness_store::{
    AppendEventRequest, CreateSessionRequest, IdempotentCommand, Store,
};
use harness_types::{
    events::{Block, RunStatus},
    features::FeaturePreset,
    ids::{
        CallId, CommandId, DeviceId, EventId, InputId, ProviderId, SessionId, StreamId,
        WorkspaceId,
    },
    tiers::{ModelPoolItem, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
    HarnessFeatures, HarnessFeaturesPatch, ModelEvent, PersistentEvent, PreparedRequest,
    ProviderError, RequestCapabilities,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    auth::{self, Device},
    replay::{Dispatcher, LiveBlock},
    Error, Result,
};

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

/// 包装 `ModelStream`，在 `TextDelta` 到达时同步推送 `LiveBlock` / Wraps `ModelStream` to push `LiveBlock` updates on `TextDelta`.
struct LiveBridgeStream {
    inner: ModelStream,
    dispatcher: Dispatcher,
    session_id: String,
    message_id: String,
    rev: u64,
    accumulated: String,
}

impl Stream for LiveBridgeStream {
    type Item = std::result::Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = Pin::new(&mut self.inner).poll_next(cx);
        if let Poll::Ready(Some(Ok(ModelEvent::TextDelta { ref text }))) = poll {
            self.accumulated.push_str(text);
            self.rev += 1;
            let _ = self.dispatcher.set_live(LiveBlock {
                session_id: self.session_id.clone(),
                message_id: self.message_id.clone(),
                rev: self.rev.to_string(),
                text: self.accumulated.clone(),
            });
        }
        poll
    }
}

/// 多供应商运行时后端 / Multi-provider `RuntimeBackend` backed by `RequestProvider`s.
pub struct ProviderRegistry {
    providers: Mutex<BTreeMap<String, ProviderEntry>>,
    dispatcher: Dispatcher,
    /// 记录 `run_id -> 最后一步生成的 message_id`，用于回合结束时精确提交 `message.finalized`。
    /// Tracks `run_id -> last step message_id` so turn completion commits matching `message.finalized`.
    run_message_ids: Arc<Mutex<HashMap<String, String>>>,
}

impl ProviderRegistry {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self {
            providers: Mutex::new(BTreeMap::new()),
            dispatcher,
            run_message_ids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn register(&self, entry: ProviderEntry) {
        let mut map = self.providers.lock().expect("providers");
        map.insert(entry.id.clone(), entry);
    }

    pub fn list_entries(&self) -> Vec<ProviderEntry> {
        self.providers
            .lock()
            .expect("providers")
            .values()
            .cloned()
            .collect()
    }

    pub fn available_models(&self) -> Vec<ModelPoolItem> {
        let map = self.providers.lock().expect("providers");
        let mut items = Vec::new();
        for entry in map.values() {
            let caps = entry
                .provider
                .as_ref()
                .map(|p| p.capabilities())
                .unwrap_or_default();
            for m in &entry.models {
                items.push(ModelPoolItem {
                    provider_id: ProviderId::new(&entry.id),
                    model_id: m.clone(),
                    alias: format!("{}/{}", entry.id, m),
                    default_thinking: ThinkingLevel::Medium,
                    supports_vision: caps.supports_vision,
                    context_window: 128_000,
                    max_output_tokens: 8_192,
                });
            }
        }
        items
    }

    pub fn take_message_id(&self, run_id: &str) -> Option<String> {
        self.run_message_ids.lock().expect("run_msgs").remove(run_id)
    }
}

impl RuntimeBackend for ProviderRegistry {
    fn capabilities(&self) -> RequestCapabilities {
        let map = self.providers.lock().expect("providers");
        map.values()
            .find_map(|e| e.provider.as_ref().map(|p| p.capabilities()))
            .unwrap_or_default()
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
        let provider = {
            let map = self.providers.lock().expect("providers");
            map.get(request.provider_id.as_str()).cloned()
        };
        let dispatcher = self.dispatcher.clone();
        let run_message_ids = Arc::clone(&self.run_message_ids);

        Box::pin(async move {
            let entry = provider.ok_or_else(|| ProviderError::CapabilityUnsupported {
                capability: format!("provider:{}", request.provider_id.as_str()),
            })?;
            let provider = entry.provider.ok_or_else(|| ProviderError::AuthRequired {
                message: format!("API key missing for provider {}", entry.id),
            })?;
            let session_id = request.session_id.as_str().to_owned();
            let message_id = format!("msg_{}_{}", request.run_id.as_str(), request.step_id.as_str());
            {
                let mut map = run_message_ids.lock().expect("run_msgs");
                map.insert(request.run_id.as_str().to_owned(), message_id.clone());
            }
            let wire = provider.prepare(request)?;
            let inner = provider.start(wire, cancel).await?;
            let wrapped: ModelStream = Box::pin(LiveBridgeStream {
                inner,
                dispatcher,
                session_id,
                message_id,
                rev: 0,
                accumulated: String::new(),
            });
            Ok(wrapped)
        })
    }
}

/// 轻量级预取模型适配器 / Lightweight prefetch model adapter for `SmartSlicePrefetcher`.
struct PassThroughPrefetchModel;

impl PrefetchModel for PassThroughPrefetchModel {
    fn decide(
        &self,
        _prompt: PrefetchPrompt,
    ) -> BoxFuture<std::result::Result<PrefetchDecision, String>> {
        Box::pin(async { Ok(PrefetchDecision::Pass) })
    }
}

struct NoopPrefetchEvents;

impl PrefetchEvents for NoopPrefetchEvents {
    fn emit(&self, _event: PersistentEvent) {}
}

/// 权限决议 / Permission decision outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecisionKind {
    Once,
    Always,
    Reject,
}

impl PermissionDecisionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
            Self::Reject => "reject",
        }
    }
}

struct PendingPermission {
    session_id: String,
    waiter: Option<oneshot::Sender<PermissionDecisionKind>>,
    resolved_decision: Option<PermissionDecisionKind>,
    seq: u64,
}

/// 权限门禁管理器 / In-flight permission request manager backed by `Dispatcher`.
pub struct PermissionManager {
    dispatcher: Dispatcher,
    entries: Mutex<HashMap<String, PendingPermission>>,
}

impl PermissionManager {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self {
            dispatcher,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn register_for_test(
        &self,
        permission_id: String,
        session_id: String,
        call_id: String,
    ) -> Result<oneshot::Receiver<PermissionDecisionKind>> {
        let (tx, rx) = oneshot::channel();
        let now = auth::now_ms();
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "permission_id": permission_id,
            "call_id": call_id,
            "action": "tool.execute",
            "resources": [],
            "rule_matches": [],
            "expires_at_ms": now + 300_000,
        });
        let seq = append_internal_event(
            &self.dispatcher,
            &session_id,
            "permission.requested",
            None,
            payload,
            Some(event_id),
            now,
        )?;
        let mut guard = self.entries.lock().expect("permissions");
        guard.insert(
            permission_id,
            PendingPermission {
                session_id,
                waiter: Some(tx),
                resolved_decision: None,
                seq,
            },
        );
        Ok(rx)
    }

    pub fn reply(
        &self,
        device: &Device,
        permission_id: &str,
        decision: PermissionDecisionKind,
    ) -> Result<Value> {
        let (session_id, waiter) = {
            let mut guard = self.entries.lock().expect("permissions");
            let entry = guard.get_mut(permission_id).ok_or_else(Error::not_found)?;
            if let Some(prev) = &entry.resolved_decision {
                return Ok(json!({
                    "status": "already_resolved",
                    "decision": prev.as_str(),
                    "seq": entry.seq.to_string(),
                }));
            }
            entry.resolved_decision = Some(decision.clone());
            (entry.session_id.clone(), entry.waiter.take())
        };
        if let Some(tx) = waiter {
            let _ = tx.send(decision.clone());
        }
        let now = auth::now_ms();
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "permission_id": permission_id,
            "decision": decision.as_str(),
            "by_device_id": device.id,
            "reason": "user_reply",
        });
        let seq = append_internal_event(
            &self.dispatcher,
            &session_id,
            "permission.resolved",
            None,
            payload,
            Some(event_id),
            now,
        )?;
        {
            let mut guard = self.entries.lock().expect("permissions");
            if let Some(entry) = guard.get_mut(permission_id) {
                entry.seq = seq;
            }
        }
        Ok(json!({
            "status": "applied",
            "decision": decision.as_str(),
            "seq": seq.to_string(),
        }))
    }
}

/// 基础工具执行器（W11 装配用）/ Basic tool runner for W11 P1a assembly.
pub struct BasicToolRunner;

impl ToolRunner for BasicToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        name: String,
        _input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        Box::pin(async move { ToolExecResult::ok_readonly(format!("tool {name} executed")) })
    }
}

/// 已装配的运行时服务（挂载于 `Server`）/ Wired runtime service attached to `Server`.
pub struct RuntimeService {
    pub store: Store,
    pub dispatcher: Dispatcher,
    pub registry: Arc<ProviderRegistry>,
    pub tools: Arc<BasicToolRunner>,
    pub permissions: Arc<PermissionManager>,
    pub default_bindings: Mutex<Vec<TierBindingInfo>>,
    actors: Mutex<HashMap<String, SessionActorHandle>>,
}

impl RuntimeService {
    pub fn new(
        store: Store,
        dispatcher: Dispatcher,
        registry: Arc<ProviderRegistry>,
        default_bindings: Vec<TierBindingInfo>,
    ) -> Result<Self> {
        let permissions = Arc::new(PermissionManager::new(dispatcher.clone()));
        let svc = Self {
            store,
            dispatcher,
            registry,
            tools: Arc::new(BasicToolRunner),
            permissions,
            default_bindings: Mutex::new(default_bindings),
            actors: Mutex::new(HashMap::new()),
        };
        svc.seed_tiers_if_empty()?;
        Ok(svc)
    }

    fn seed_tiers_if_empty(&self) -> Result<()> {
        let count: i64 = self.store.read_with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM tier_binding WHERE scope='machine' AND owner_id='default'",
                [],
                |r| r.get(0),
            )?)
        })?;
        if count > 0 {
            return Ok(());
        }
        let bindings = self.default_bindings.lock().expect("tiers").clone();
        let now = auth::now_ms();
        self.store.write_with(move |tx, _| {
            for binding in &bindings {
                tx.execute(
                    "INSERT OR IGNORE INTO tier_binding (
                        scope, owner_id, tier, primary_provider_id, primary_model_id,
                        default_thinking, fallback_provider_id, fallback_model_id,
                        fallback_thinking, updated_at_ms
                    ) VALUES ('machine', 'default', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    (
                        tier_to_str(binding.tier),
                        binding.primary.provider_id.as_str(),
                        &binding.primary.model_id,
                        thinking_to_str(binding.primary.default_thinking),
                        binding.fallback.as_ref().map(|f| f.provider_id.as_str()),
                        binding.fallback.as_ref().map(|f| f.model_id.as_str()),
                        binding
                            .fallback
                            .as_ref()
                            .map(|f| thinking_to_str(f.default_thinking)),
                        now,
                    ),
                )?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn load_tier_config(
        &self,
        session_id: &str,
        baseline_tier: Tier,
        workspace_id: Option<&str>,
    ) -> Result<TierRouterConfig> {
        let base_bindings = self.default_bindings.lock().expect("tiers").clone();
        let ws = workspace_id.map(str::to_owned);
        let rows: Vec<(
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = self.store.read_with(move |c| {
            let mut out = Vec::new();
            let mut q = c.prepare(
                "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                        fallback_provider_id, fallback_model_id, fallback_thinking
                 FROM tier_binding WHERE scope='machine' AND owner_id='default'",
            )?;
            let mut r = q.query([])?;
            while let Some(row) = r.next()? {
                out.push((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ));
            }
            if let Some(ws_id) = ws {
                let mut qp = c.prepare(
                    "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                            fallback_provider_id, fallback_model_id, fallback_thinking
                     FROM tier_binding WHERE scope='project' AND owner_id=?1",
                )?;
                let mut rp = qp.query([ws_id])?;
                while let Some(row) = rp.next()? {
                    out.push((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ));
                }
            }
            Ok(out)
        })?;

        let mut map: BTreeMap<Tier, TierBindingInfo> = base_bindings
            .into_iter()
            .map(|b| (b.tier, b))
            .collect();
        for (tier_s, p_prov, p_mod, p_th, f_prov, f_mod, f_th) in rows {
            let primary = TierBindingTarget {
                provider_id: ProviderId::new(p_prov),
                model_id: p_mod,
                default_thinking: parse_thinking(&p_th)?,
            };
            let fallback = match (f_prov, f_mod, f_th) {
                (Some(fp), Some(fm), Some(ft)) => Some(TierBindingTarget {
                    provider_id: ProviderId::new(fp),
                    model_id: fm,
                    default_thinking: parse_thinking(&ft)?,
                }),
                _ => None,
            };
            let tier = parse_tier(&tier_s)?;
            map.insert(
                tier,
                TierBindingInfo {
                    tier,
                    primary,
                    fallback,
                },
            );
        }
        Ok(TierRouterConfig {
            session_id: SessionId::new(session_id),
            baseline_tier,
            tier_bindings: map.into_values().collect(),
            enabled_pool: self.registry.available_models(),
        })
    }

    fn load_features(&self, scope: &str, owner_id: &str) -> Result<HarnessFeatures> {
        if scope == "session" {
            let s: Option<String> = self.store.read_with(|c| {
                let mut q = c.prepare("SELECT features_json FROM session WHERE id=?1")?;
                let mut r = q.query([owner_id])?;
                Ok(if let Some(row) = r.next()? {
                    Some(row.get(0)?)
                } else {
                    None
                })
            })?;
            let json_str = s.ok_or_else(Error::not_found)?;
            return Ok(serde_json::from_str(&json_str)?);
        }
        let s: Option<String> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT json_extract(body_json, '$.features') FROM config_entry WHERE scope=?1 AND owner_id=?2",
            )?;
            let mut r = q.query((scope, owner_id))?;
            Ok(if let Some(row) = r.next()? {
                row.get(0)?
            } else {
                None
            })
        })?;
        match s {
            Some(j) => Ok(serde_json::from_str(&j)?),
            None => Ok(HarnessFeatures::ultra_saver()),
        }
    }

    fn ensure_actor(&self, session_id: &str) -> Result<SessionActorHandle> {
        if let Some(h) = self.actors.lock().expect("actors").get(session_id).cloned() {
            return Ok(h);
        }
        let row: Option<(String, String, String)> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT workspace_id, baseline_tier, features_json FROM session WHERE id=?1 AND state<>'deleted'",
            )?;
            let mut r = q.query([session_id])?;
            Ok(if let Some(row) = r.next()? {
                Some((row.get(0)?, row.get(1)?, row.get(2)?))
            } else {
                None
            })
        })?;
        let (workspace_id, tier_s, features_s) = row.ok_or_else(Error::not_found)?;
        let baseline_tier = parse_tier(&tier_s)?;
        let features: HarnessFeatures = serde_json::from_str(&features_s)?;
        let router_config = self.load_tier_config(session_id, baseline_tier, Some(&workspace_id))?;
        let cfg = SessionActorConfig::new(SessionId::new(session_id), features, router_config);
        let handle = SessionActorHandle::spawn(
            cfg,
            Arc::clone(&self.registry),
            Arc::clone(&self.tools),
        )
        .map_err(|_| Error::internal())?;
        self.actors
            .lock()
            .expect("actors")
            .insert(session_id.to_owned(), handle.clone());
        Ok(handle)
    }

    pub fn session_create(&self, device: &Device, params: Value) -> Result<Value> {
        let workspace_id = params
            .get("workspace_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(Error::invalid)?
            .to_owned();
        let title = params
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("New Session")
            .to_owned();
        let baseline_tier_str = params
            .get("baseline_tier")
            .and_then(Value::as_str)
            .unwrap_or("med");
        let baseline_tier = parse_tier(baseline_tier_str)?;
        let policy_id = params
            .get("policy_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();

        let mut features = self.load_features("machine", "default")?;
        if let Some(ov) = params.get("features_override").filter(|v| !v.is_null()) {
            let patch: HarnessFeaturesPatch = serde_json::from_value(ov.clone())?;
            features.apply_patch(&patch);
        }

        let cmd = parse_idempotent_command(device, "session.create", &params)?;
        let session_id = format!("ses_{}", auth::random_secret()?);
        let event_id = format!("evt_{}", auth::random_secret()?);
        let operation_id = format!("op_{}", auth::random_secret()?);
        let now = auth::now_ms();

        let router_config = self.load_tier_config(&session_id, baseline_tier, Some(&workspace_id))?;
        let router = TierRouter::new(router_config).map_err(|_| Error::invalid())?;
        let resolved = router.baseline().clone();

        // 确保 workspace 行存在（SPEC 1.3 无 workspace.create RPC）
        // Ensure workspace row exists (SPEC 1.3 defines no workspace.create RPC).
        let ws_clone = workspace_id.clone();
        self.store.write_with(move |tx, _| {
            tx.execute(
                "INSERT OR IGNORE INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?1, ?1, ?2)",
                (&ws_clone, now),
            )?;
            Ok(())
        })?;

        let features_json = serde_json::to_value(&features)?;
        let outcome = self.dispatcher.commit(|store| {
            store
                .create_session(CreateSessionRequest {
                    session_id: SessionId::new(&session_id),
                    workspace_id: WorkspaceId::new(&workspace_id),
                    title: title.clone(),
                    baseline_tier,
                    backend_id: resolved.provider_id.as_str().to_owned(),
                    model_id: resolved.model_id.clone(),
                    features_json,
                    policy_json: json!({"policy_id": policy_id}),
                    settings_json: json!({}),
                    created_at_ms: now,
                    event_id: EventId::new(event_id),
                    command: Some(cmd),
                })
                .map_err(Error::from)
        })?;

        let actual_sid = outcome.result.session_id.as_str().to_owned();
        let _ = self.ensure_actor(&actual_sid)?;
        Ok(json!({
            "session_id": actual_sid,
            "seq": outcome.result.seq.to_string(),
            "operation_id": operation_id,
        }))
    }

    pub fn session_list(&self, params: Value) -> Result<Value> {
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(500);
        let workspace_id = params
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let archived = params.get("archived").and_then(Value::as_bool);

        let items = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, workspace_id, title, baseline_tier, active_tier, backend_id, model_id, state, created_at_ms, updated_at_ms
                 FROM session
                 WHERE state <> 'deleted'
                   AND (?1 IS NULL OR workspace_id = ?1)
                   AND (?2 IS NULL OR (?2 = 1 AND state = 'archived') OR (?2 = 0 AND state <> 'archived'))
                 ORDER BY updated_at_ms DESC, id DESC
                 LIMIT ?3",
            )?;
            let arch_flag: Option<i64> = archived.map(|b| if b { 1 } else { 0 });
            let mut rows = q.query((workspace_id, arch_flag, limit as i64))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                out.push(json!({
                    "session_id": r.get::<_, String>(0)?,
                    "workspace_id": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "baseline_tier": r.get::<_, String>(3)?,
                    "active_tier": r.get::<_, String>(4)?,
                    "backend": r.get::<_, String>(5)?,
                    "model": r.get::<_, String>(6)?,
                    "state": r.get::<_, String>(7)?,
                    "created_at_ms": r.get::<_, i64>(8)?,
                    "updated_at_ms": r.get::<_, i64>(9)?,
                }));
            }
            Ok(out)
        })?;
        Ok(json!({ "items": items }))
    }

    pub fn session_get(&self, params: Value) -> Result<Value> {
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let row: Option<Value> = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT s.id, s.workspace_id, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id,
                        s.current_thinking, s.features_json, s.state, s.created_at_ms, s.updated_at_ms, st.last_seq
                 FROM session s JOIN stream st ON st.id = s.id
                 WHERE s.id = ?1 AND s.state <> 'deleted'",
            )?;
            let mut r = q.query([session_id])?;
            Ok(if let Some(row) = r.next()? {
                let features: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
                let last_seq: i64 = row.get(12)?;
                Some(json!({
                    "summary": {
                        "session_id": row.get::<_, String>(0)?,
                        "workspace_id": row.get::<_, String>(1)?,
                        "title": row.get::<_, String>(2)?,
                        "baseline_tier": row.get::<_, String>(3)?,
                        "active_tier": row.get::<_, String>(4)?,
                        "backend": row.get::<_, String>(5)?,
                        "model": row.get::<_, String>(6)?,
                        "thinking": row.get::<_, String>(7)?,
                        "features": features,
                        "state": row.get::<_, String>(9)?,
                        "created_at_ms": row.get::<_, i64>(10)?,
                        "updated_at_ms": row.get::<_, i64>(11)?,
                    },
                    "view_revision": last_seq.to_string(),
                }))
            } else {
                None
            })
        })?;
        row.ok_or_else(Error::not_found)
    }

    pub fn tier_list(&self) -> Result<Value> {
        let cfg = self.load_tier_config("_list", Tier::Med, None)?;
        Ok(json!({
            "tiers": cfg.tier_bindings,
            "available_models": cfg.enabled_pool,
        }))
    }

    pub async fn tier_set(&self, device: &Device, params: Value) -> Result<Value> {
        let _cmd = parse_idempotent_command(device, "tier.set", &params)?;
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| *s == "machine" || *s == "project")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let owner_id = if scope == "machine" {
            "default".to_owned()
        } else {
            params
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned()
        };
        let tier_s = params
            .get("tier")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let tier = parse_tier(&tier_s)?;
        let primary: TierBindingTarget = serde_json::from_value(
            params.get("primary").cloned().ok_or_else(Error::invalid)?,
        )?;
        let fallback: Option<TierBindingTarget> = params
            .get("fallback")
            .filter(|v| !v.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()?;

        let now = auth::now_ms();
        let p_prov = primary.provider_id.as_str().to_owned();
        let p_mod = primary.model_id.clone();
        let p_th = thinking_to_str(primary.default_thinking).to_owned();
        let f_prov = fallback.as_ref().map(|f| f.provider_id.as_str().to_owned());
        let f_mod = fallback.as_ref().map(|f| f.model_id.clone());
        let f_th = fallback
            .as_ref()
            .map(|f| thinking_to_str(f.default_thinking).to_owned());
        let tier_col = tier_s.clone();

        self.store.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO tier_binding (
                    scope, owner_id, tier, primary_provider_id, primary_model_id,
                    default_thinking, fallback_provider_id, fallback_model_id,
                    fallback_thinking, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(scope, owner_id, tier) DO UPDATE SET
                    primary_provider_id = excluded.primary_provider_id,
                    primary_model_id = excluded.primary_model_id,
                    default_thinking = excluded.default_thinking,
                    fallback_provider_id = excluded.fallback_provider_id,
                    fallback_model_id = excluded.fallback_model_id,
                    fallback_thinking = excluded.fallback_thinking,
                    updated_at_ms = excluded.updated_at_ms",
                (
                    &scope,
                    &owner_id,
                    &tier_col,
                    &p_prov,
                    &p_mod,
                    &p_th,
                    &f_prov,
                    &f_mod,
                    &f_th,
                    now,
                ),
            )?;
            Ok(())
        })?;

        // 同步更新内存中活跃且基准档位匹配的 SessionActor
        // Update active SessionActors whose baseline tier matches the rebound tier.
        let handles: Vec<SessionActorHandle> =
            self.actors.lock().expect("actors").values().cloned().collect();
        for h in handles {
            if let Ok(snap) = h.snapshot().await {
                if snap.baseline.tier == tier {
                    let sel = harness_types::ModelSelector {
                        tier: Some(tier),
                        explicit_model: Some(format!(
                            "{}/{}",
                            primary.provider_id.as_str(),
                            primary.model_id
                        )),
                        thinking: Some(primary.default_thinking),
                        duration: harness_types::OverrideDuration::Pinned,
                    };
                    let _ = h.update_baseline(sel).await;
                }
            }
        }

        Ok(json!({ "revision": now.to_string() }))
    }

    pub fn features_get(&self, params: Value) -> Result<Value> {
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "machine" | "project" | "session"))
            .unwrap_or("machine");
        let owner_id = if scope == "machine" {
            "default"
        } else {
            params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(Error::invalid)?
        };
        let features = self.load_features(scope, owner_id)?;
        let active_preset = features.matching_preset();
        Ok(json!({
            "features": features,
            "active_preset": active_preset,
        }))
    }

    pub async fn features_set(&self, device: &Device, params: Value) -> Result<Value> {
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "machine" | "project" | "session"))
            .ok_or_else(Error::invalid)?
            .to_owned();
        if scope == "session" {
            device.require(harness_types::DeviceScope::Send)?;
        } else {
            device.require(harness_types::DeviceScope::Manage)?;
        }
        let _cmd = parse_idempotent_command(device, "features.set", &params)?;
        let owner_id = if scope == "machine" {
            "default".to_owned()
        } else {
            params
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned()
        };

        let mut features = self.load_features(&scope, &owner_id)?;
        if let Some(preset_val) = params.get("preset").filter(|v| !v.is_null()) {
            let preset: FeaturePreset = serde_json::from_value(preset_val.clone())?;
            features = HarnessFeatures::from_preset(preset);
        }
        if let Some(patch_val) = params.get("patch").filter(|v| !v.is_null()) {
            let patch: HarnessFeaturesPatch = serde_json::from_value(patch_val.clone())?;
            features.apply_patch(&patch);
        }

        let now = auth::now_ms();
        let features_str = serde_json::to_string(&features)?;
        if scope == "session" {
            let sid = owner_id.clone();
            let f_str = features_str.clone();
            self.store.write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3",
                    (&f_str, now, &sid),
                )?;
                Ok(())
            })?;
            let evt_id = format!("evt_{}", auth::random_secret()?);
            let f_val = serde_json::to_value(&features)?;
            let payload = json!({
                "session_id": owner_id,
                "patch": { "features": f_val },
                "revision_reason": "features.set",
            });
            let _ = append_internal_event(
                &self.dispatcher,
                &owner_id,
                "session.changed",
                None,
                payload,
                Some(evt_id),
                now,
            )?;
            let actor = { self.actors.lock().expect("actors").get(&owner_id).cloned() };
            if let Some(h) = actor {
                let _ = h.update_features(features).await;
            }
        } else {
            let sc = scope.clone();
            let oid = owner_id.clone();
            let f_val = serde_json::to_value(&features)?;
            self.store.write_with(move |tx, _| {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT body_json FROM config_entry WHERE scope=?1 AND owner_id=?2",
                        (&sc, &oid),
                        |r| r.get(0),
                    )
                    .ok();
                let mut body: Value = existing
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("features".to_owned(), f_val);
                }
                let body_str = serde_json::to_string(&body)?;
                tx.execute(
                    "INSERT INTO config_entry (scope, owner_id, revision, body_json)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(scope, owner_id) DO UPDATE SET
                        revision = config_entry.revision + 1,
                        body_json = excluded.body_json",
                    (&sc, &oid, &body_str),
                )?;
                Ok(())
            })?;
        }
        Ok(json!({
            "revision": now.to_string(),
            "next_epoch_required": false,
        }))
    }

    pub async fn session_update(&self, device: &Device, params: Value) -> Result<Value> {
        let _cmd = parse_idempotent_command(device, "session.update", &params)?;
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let patch = params.get("patch").cloned().ok_or_else(Error::invalid)?;
        let handle = self.ensure_actor(&session_id)?;
        let now = auth::now_ms();

        if let Some(bt) = patch.get("baseline_tier").and_then(Value::as_str) {
            let tier = parse_tier(bt)?;
            let sel = harness_types::ModelSelector {
                tier: Some(tier),
                explicit_model: patch
                    .get("explicit_model")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                thinking: patch
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(parse_thinking)
                    .transpose()?,
                duration: harness_types::OverrideDuration::Pinned,
            };
            let _ = handle.update_baseline(sel).await.map_err(|_| Error::internal())?;
            let sid = session_id.clone();
            let bt_owned = bt.to_owned();
            self.store.write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET baseline_tier=?1, updated_at_ms=?2 WHERE id=?3",
                    (&bt_owned, now, &sid),
                )?;
                Ok(())
            })?;
        }
        if let Some(fp) = patch.get("features_patch") {
            let mut features = self.load_features("session", &session_id)?;
            let parsed: HarnessFeaturesPatch = serde_json::from_value(fp.clone())?;
            features.apply_patch(&parsed);
            let _ = handle.update_features(features.clone()).await;
            let f_str = serde_json::to_string(&features)?;
            let sid = session_id.clone();
            self.store.write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3",
                    (&f_str, now, &sid),
                )?;
                Ok(())
            })?;
        }
        if let Some(title) = patch.get("title").and_then(Value::as_str) {
            let t = title.to_owned();
            let sid = session_id.clone();
            self.store.write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3",
                    (&t, now, &sid),
                )?;
                Ok(())
            })?;
        }
        let evt_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "session_id": session_id,
            "patch": patch,
            "revision_reason": "session.update",
        });
        let seq = append_internal_event(
            &self.dispatcher,
            &session_id,
            "session.changed",
            None,
            payload,
            Some(evt_id),
            now,
        )?;
        Ok(json!({
            "seq": seq.to_string(),
            "effective_at": "next_turn",
            "next_epoch_required": false,
        }))
    }

    pub async fn turn_send(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "turn.send", &params)?;
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let blocks: Vec<Block> = serde_json::from_value(
            params.get("content").cloned().ok_or_else(Error::invalid)?,
        )?;
        let user_text = blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let skip_prefetch = params
            .get("skip_prefetch")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let handle = self.ensure_actor(&session_id)?;
        let input_id = format!("inp_{}", auth::random_secret()?);
        let now = auth::now_ms();
        let content_ref = self.store.put_blob(user_text.as_bytes(), "text/plain")?;
        let evt_id = format!("evt_{}", auth::random_secret()?);

        let enq_res = self.dispatcher.commit(|store| {
            store
                .append_event_idempotent(
                    cmd,
                    AppendEventRequest {
                        event_id: EventId::new(evt_id),
                        stream_id: StreamId::new(&session_id),
                        event_type: "input.enqueued".to_owned(),
                        event_version: 1,
                        at_ms: now,
                        operation_id: None,
                        run_id: None,
                        payload_json: json!({
                            "input_id": input_id,
                            "content_ref": content_ref,
                            "requested_delivery": "queue",
                            "device_id": device.id,
                        }),
                    },
                )
                .map_err(Error::from)
        })?;

        if !enq_res.replayed {
            let mut req = TurnRequest::new(user_text.clone());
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
            if tier_ov.is_some() || model_ov.is_some() || thinking_ov.is_some() {
                req = req.with_override(harness_types::ModelSelector {
                    tier: tier_ov,
                    explicit_model: model_ov,
                    thinking: thinking_ov,
                    duration: harness_types::OverrideDuration::Turn,
                });
            }

            let dispatcher = self.dispatcher.clone();
            let store = self.store.clone();
            let registry = Arc::clone(&self.registry);
            let tier_cfg = self.load_tier_config(&session_id, Tier::Med, None)?;
            let sid = session_id.clone();
            let inp_id = input_id.clone();
            let features = self.load_features("session", &session_id)?;

            // 在后台执行预取与回合，确保 turn.send 立即返回 accepted 回执，流式活块与事件经 Replay 下发。
            // Run prefetch + turn in background so turn.send returns immediately while live/persisted events stream.
            tokio::spawn(async move {
                let prefetcher = SmartSlicePrefetcher::new(
                    Arc::new(PassThroughPrefetchModel),
                    Arc::new(NoopPrefetchEvents),
                );
                if let Ok(router) = TierRouter::new(tier_cfg) {
                    let pre_out = prefetcher
                        .run(
                            &features,
                            &router,
                            PrefetchInput {
                                input_id: InputId::new(&inp_id),
                                skip_prefetch,
                                workspace_root: std::path::PathBuf::from("."),
                                ledger_and_notes: String::new(),
                                hot_files: vec![],
                                recent_text_turns: vec![],
                                user_text,
                                screenshots: vec![],
                                main_supports_vision: false,
                            },
                        )
                        .await;
                    let _ = commit_persistent_event(&dispatcher, &sid, None, &pre_out.event);
                }

                let Ok(reply_rx) = handle.submit_turn_channel(req).await else {
                    return;
                };
                let Ok(Ok(outcome)) = reply_rx.await else {
                    return;
                };
                let run_id_str = outcome.run_id.as_str().to_owned();
                let msg_id = registry
                    .take_message_id(&run_id_str)
                    .unwrap_or_else(|| format!("msg_{run_id_str}"));

                for ev in &outcome.events {
                    let _ = commit_persistent_event(&dispatcher, &sid, Some(&run_id_str), ev);
                }

                let body_ref = store
                    .put_blob(outcome.assistant_text.as_bytes(), "text/plain")
                    .ok();
                let fin_evt_id = format!(
                    "evt_{}",
                    auth::random_secret().unwrap_or_else(|_| run_id_str.clone())
                );
                let now_fin = auth::now_ms();
                let complete = outcome.status == RunStatus::Succeeded;
                let payload = json!({
                    "message_id": msg_id,
                    "role": "assistant",
                    "content_ref": body_ref,
                    "text": outcome.assistant_text,
                    "extracted_notes": [],
                    "finish": if complete { "stop" } else { "cancelled" },
                    "complete": complete,
                });
                let _ = append_internal_event(
                    &dispatcher,
                    &sid,
                    "message.finalized",
                    Some(&run_id_str),
                    payload,
                    Some(fin_evt_id),
                    now_fin,
                );
            });
        }

        Ok(json!({
            "input_id": input_id,
            "seq": enq_res.result.seq.to_string(),
            "status": "queued",
            "effective_at": "next_turn",
        }))
    }

    pub async fn turn_interrupt(&self, device: &Device, params: Value) -> Result<Value> {
        let _cmd = parse_idempotent_command(device, "turn.interrupt", &params)?;
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let handle = self.ensure_actor(session_id)?;
        let _ = handle.cancel_active_turn().await.map_err(|_| Error::internal())?;
        let op_id = format!("op_{}", auth::random_secret()?);
        Ok(json!({
            "operation_id": op_id,
            "status": "requested",
        }))
    }

    pub fn permission_reply(&self, device: &Device, params: Value) -> Result<Value> {
        let _cmd = parse_idempotent_command(device, "permission.reply", &params)?;
        let permission_id = params
            .get("permission_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let decision_s = params
            .get("decision")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let decision = match decision_s {
            "once" => PermissionDecisionKind::Once,
            "always" => {
                device.require(harness_types::DeviceScope::Manage)?;
                PermissionDecisionKind::Always
            }
            "reject" => PermissionDecisionKind::Reject,
            _ => return Err(Error::invalid()),
        };
        self.permissions.reply(device, permission_id, decision)
    }

    pub fn provider_list(&self) -> Value {
        let items: Vec<Value> = self
            .registry
            .list_entries()
            .into_iter()
            .map(|e| {
                json!({
                    "provider_id": e.id,
                    "kind": e.kind,
                    "base_url": e.base_url,
                    "models": e.models,
                    "configured": e.has_key,
                })
            })
            .collect();
        json!({ "items": items })
    }

    pub fn model_list(&self, params: Value) -> Value {
        let filter_provider = params.get("provider_id").and_then(Value::as_str);
        let items: Vec<Value> = self
            .registry
            .available_models()
            .into_iter()
            .filter(|m| filter_provider.is_none_or(|p| m.provider_id.as_str() == p))
            .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
            .collect();
        json!({
            "items": items,
            "source": "config",
            "stale": false,
        })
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
                Ok(next_seq as u64)
            })
            .map_err(Error::from)
    })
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
    let _ = append_internal_event(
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

fn parse_idempotent_command(device: &Device, method: &str, params: &Value) -> Result<IdempotentCommand> {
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
        .map(crate::replay::decimal)
        .transpose()?;
    let hash = blake3::hash(serde_json::to_string(params)?.as_bytes())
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

fn parse_tier(s: &str) -> Result<Tier> {
    match s {
        "low" => Ok(Tier::Low),
        "med" => Ok(Tier::Med),
        "high" => Ok(Tier::High),
        "xhigh" => Ok(Tier::XHigh),
        _ => Err(Error::invalid()),
    }
}

fn tier_to_str(t: Tier) -> &'static str {
    match t {
        Tier::Low => "low",
        Tier::Med => "med",
        Tier::High => "high",
        Tier::XHigh => "xhigh",
    }
}

fn parse_thinking(s: &str) -> Result<ThinkingLevel> {
    match s {
        "off" => Ok(ThinkingLevel::Off),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::XHigh),
        _ => Err(Error::invalid()),
    }
}

fn thinking_to_str(t: ThinkingLevel) -> &'static str {
    match t {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
    }
}

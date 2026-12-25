//! Shared server-owned cache protection settings and isolated provider requests.
use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};
use futures_util::StreamExt;
use harness_providers::claude_bridge::{ClaudeCacheBaseline, CACHE_PREFIX_CHANGED};
use harness_providers::{BoxFuture, ModelStream, RequestProvider};
use harness_runtime::cache_keepalive::{Keeper, Policy, Probe, SavedKeeper, Settings};
use harness_store::{
    queries::{cache_keeper_session, CacheKeeperSession},
    Store,
};
use harness_types::{ModelEvent, PreparedRequest, ProviderError, SessionId, TokenUsage, WireRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

/// How long past a quota wake the keeper still treats the session as waiting.
const QUOTA_WAKE_GRACE_MS: i64 = 300_000;
#[derive(Clone)]
pub(crate) struct ParentTurnSnapshot {
    pub provider_id: String,
    pub model_id: String,
    pub tier: harness_types::Tier,
    pub thinking: harness_types::ThinkingLevel,
    pub system_layers: Vec<String>,
    pub tools_schema: Value,
    pub sealed_at_ms: i64,
    pub supports_fork: bool,
    pub fallback_reason: Option<String>,
    pub supports_effort: bool,
    /// 父回合实际发给 Claude 桥的工具目录；其他通道为空 / Catalog actually sent on the Claude bridge.
    pub catalog: Option<crate::agy_mcp::PinnedBridgeCatalog>,
}
#[derive(Clone)]
pub(crate) struct ChildBaseline {
    pub request: PreparedRequest,
    pub started: tokio::time::Instant,
    pub usage: Option<TokenUsage>,
    request_usage: bool,
}
// Identity of the exact in-memory adapter that prepared the wire. It is never
// serialized, and carries no credential or endpoint metadata.
#[derive(Default)]
pub(crate) struct ProviderRegistration {
    revoked: CancellationToken,
    admission: Mutex<()>,
}

fn registration_changed() -> ProviderError {
    ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() }
}

impl ProviderRegistration {
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.is_cancelled()
    }

    pub(crate) fn revoke(&self) {
        let _admission = self.admission.lock().expect("keeper admission");
        self.revoked.cancel();
    }

    fn start(
        &self,
        provider: &dyn RequestProvider,
        wire: WireRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<BoxFuture<std::result::Result<ModelStream, ProviderError>>, ProviderError> {
        // Linearize admission with revocation. Never hold the lock while
        // polling the provider future or consuming the stream.
        let _admission = self.admission.lock().expect("keeper admission");
        if self.is_revoked() {
            return Err(registration_changed());
        }
        Ok(provider.start(wire, cancel))
    }
}

#[derive(Clone)]
pub(crate) struct NativeBaseline {
    registration: Arc<ProviderRegistration>,
    wire: WireRequest,
}

pub(crate) struct State {
    pub(crate) hot_probes: crate::HotWriteGate,
    pub parents: Mutex<HashMap<String, ParentTurnSnapshot>>,
    pub children: Mutex<HashMap<String, ChildBaseline>>,
    pub child_parents: Mutex<HashMap<String, String>>,
    /// Running subagents whose quota wrap-up notice is being delivered right now.
    pub child_notices: Mutex<HashSet<String>>,
    pub child_tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    pub child_task_gens: Mutex<HashMap<String, u64>>,
    pub settings: Mutex<Settings>,
    pub native: Mutex<HashMap<String, NativeBaseline>>,
    pub status: Mutex<HashMap<String, Value>>,
    pub subagents: Mutex<HashMap<String, usize>>,
    pub active_subagents: Mutex<HashSet<String>>,
    pub claude_verified: std::sync::atomic::AtomicBool,
}
impl State {
    pub(crate) fn remember_native(&self, sid: String, registration: Arc<ProviderRegistration>, wire: WireRequest) {
        // Insertion happens under the same lock as eviction. A late real
        // response from a revoked adapter cannot recreate its baseline.
        let mut native = self.native.lock().expect("cache native");
        if !registration.is_revoked() {
            native.insert(sid, NativeBaseline { registration, wire });
        }
    }

    pub(crate) fn evict_native_provider(&self, id: &str) {
        self.native.lock().expect("cache native").retain(|_, baseline| baseline.wire.provider_id.as_str() != id);
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            hot_probes: Default::default(),
            settings: Default::default(),
            native: Default::default(),
            status: Default::default(),
            subagents: Default::default(),
            active_subagents: Default::default(),
            parents: Default::default(),
            children: Default::default(),
            child_parents: Default::default(),
            child_notices: Default::default(),
            child_tasks: Default::default(),
            child_task_gens: Default::default(),
            // Haiku 5.5 acceptance 2026-11-17: original unchanged, read=43873/write=0,
            // next real read=43877. No private interface or original-session writes.
            claude_verified: std::sync::atomic::AtomicBool::new(true),
        }
    }
}
/// Rewrite only Anthropic wire cache markers, never nested application data.
pub(crate) fn set_wire_ttl(kind: &str, payload: &mut Value, ttl: u64) {
    if kind != "anthropic" || !matches!(ttl, 300 | 3600) {
        return;
    }
    let rewrite = |block: &mut Value| {
        let Some(marker) = block.get_mut("cache_control").and_then(Value::as_object_mut) else {
            return;
        };
        if marker.get("type").and_then(Value::as_str) != Some("ephemeral") {
            return;
        }
        if ttl == 3600 {
            marker.insert("ttl".into(), json!("1h"));
        } else {
            marker.remove("ttl");
        }
    };
    rewrite(payload);
    for key in ["tools", "system"] {
        if let Some(blocks) = payload.get_mut(key).and_then(Value::as_array_mut) {
            blocks.iter_mut().for_each(&rewrite);
        }
    }
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                blocks.iter_mut().for_each(&rewrite);
            }
        }
    }
}
pub(crate) fn minimum_output(payload: &Value) -> u64 {
    // Anthropic budgeted thinking requires max_tokens strictly greater than the unchanged budget.
    payload.pointer("/thinking/budget_tokens").and_then(Value::as_u64).map(|n| n.saturating_add(1)).unwrap_or(1)
}
/// Observation, not the scheduler's legacy positive-read flag. A valid probe
/// can read some cache and still pay to write most of its input. Without
/// telemetry (or on failure), we cannot infer a miss from zero defaults.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum CacheProbeOutcome {
    Unknown,
    // A read was reported; without write telemetry this does not assert zero writes.
    WarmRead,
    // Both counters are positive; this alone does not locate the rewritten tokens.
    PartialRead,
    ColdWrite,
}

impl CacheProbeOutcome {
    fn observe(succeeded: bool, usage: Option<&TokenUsage>) -> Self {
        let Some(usage) = usage.filter(|_| succeeded) else {
            return Self::Unknown;
        };
        let has_read = usage.cache_read_tokens > 0;
        let has_write = usage.cache_write_known && usage.cache_write_tokens > 0;
        match (has_read, has_write) {
            (true, true) => Self::PartialRead,
            (true, false) => Self::WarmRead,
            (false, true) => Self::ColdWrite,
            (false, false) => Self::Unknown,
        }
    }
}

fn limit_output(payload: &mut Value) {
    let n = if payload.get("max_output_tokens").is_some() { 16 } else { minimum_output(payload) };
    if payload.get("max_output_tokens").is_some() {
        payload["max_output_tokens"] = json!(n);
        payload["store"] = json!(false);
    } else if payload.get("max_completion_tokens").is_some() {
        payload["max_completion_tokens"] = json!(n);
    } else {
        payload["max_tokens"] = json!(n);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_cap_preserves_prefix_and_thinking() {
        for body in [
            json!({"model":"m","system":[{"type":"text","text":"prefix","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"x"}],"thinking":{"type":"enabled","budget_tokens":1024},"messages":[{"role":"user","content":"unchanged"}],"max_tokens":8192}),
            json!({"model":"gpt","instructions":"same","tools":[],"reasoning":{"effort":"high"},"input":[{"role":"user","content":"same"}],"max_output_tokens":8192,"store":false}),
        ] {
            let mut after = body.clone();
            limit_output(&mut after);
            for key in ["model", "system", "tools", "thinking", "messages", "reasoning", "input", "instructions"] {
                assert_eq!(body.get(key), after.get(key), "{key}");
            }
            if after.get("max_tokens").is_some() {
                assert_eq!(after["max_tokens"], 1025);
            } else {
                assert_eq!(after["max_output_tokens"], 16);
                assert_eq!(after["store"], false);
            }
        }
    }
    #[test]
    fn ttl_does_not_rewrite_application_data() {
        let application_data = json!({"cache_control":{"type":"ephemeral","ttl":"user-value"}});
        let inert_control = json!({"type":"custom","ttl":"custom-value"});
        let mut wire = json!({
            "cache_control":{"type":"ephemeral"},
            "tools":[
                {"name":"sample","cache_control":{"type":"ephemeral","ttl":"1h"},
                 "input_schema":{"type":"object","examples":[application_data.clone()]}},
                {"name":"custom","cache_control":inert_control.clone()}
            ],
            "system":[{"type":"text","text":"prefix","cache_control":{"type":"ephemeral"}}],
            "messages":[{"role":"assistant","content":[
                {"type":"tool_use","input":application_data.clone(),"cache_control":{"type":"ephemeral"}},
                {"type":"tool_result","content":[application_data.clone()]}
            ]}]
        });

        for ttl in [300, 3600] {
            set_wire_ttl("anthropic", &mut wire, ttl);
            let long = json!("1h");
            let expected = (ttl == 3600).then_some(&long);
            for marker in [
                "/cache_control",
                "/tools/0/cache_control",
                "/system/0/cache_control",
                "/messages/0/content/0/cache_control",
            ] {
                assert_eq!(wire.pointer(marker).unwrap().get("ttl"), expected);
            }
            assert_eq!(wire["tools"][0]["input_schema"]["examples"][0], application_data);
            assert_eq!(wire["tools"][1]["cache_control"], inert_control);
            assert_eq!(wire["messages"][0]["content"][0]["input"], application_data);
            assert_eq!(wire["messages"][0]["content"][1]["content"][0], application_data);
        }
    }

    #[test]
    fn ttl_leaves_compatible_wires_and_unsupported_settings_unchanged() {
        let orig = json!({"tools":[{"cache_control":{"type":"ephemeral","ttl":"1h"}}]});
        for (kind, ttl) in [("openai", 300), ("chatgpt", 300), ("anthropic", 301)] {
            let mut copy = orig.clone();
            set_wire_ttl(kind, &mut copy, ttl);
            assert_eq!(copy, orig);
        }
    }

    #[test]
    fn ttl_applies_identically_without_moving_breakpoints() {
        let mut v = json!({"system":[{"text":"prefix","cache_control":{"type":"ephemeral"}}],"messages":[{"content":[{"text":"stable","cache_control":{"type":"ephemeral"}}]}]});
        set_wire_ttl("anthropic", &mut v, 3600);
        assert_eq!(v["system"][0]["cache_control"]["ttl"], "1h");
        set_wire_ttl("anthropic", &mut v, 300);
        assert!(v["system"][0]["cache_control"].get("ttl").is_none());
        assert_eq!(v["messages"][0]["content"][0]["text"], "stable");
    }
}
const BASELINE_KEY: &str = "cache_keepalive_baseline_v1:";

#[derive(Serialize, Deserialize)]
struct DurableBaseline {
    backend: String,
    provider: String,
    model: String,
    tier: harness_types::Tier,
    thinking: harness_types::ThinkingLevel,
    native: ClaudeCacheBaseline,
    ttl_secs: u64,
    guard: String,
    keeper: SavedKeeper,
}

impl DurableBaseline {
    fn request(&self, sid: &str) -> PreparedRequest {
        PreparedRequest {
            session_id: SessionId::new(sid),
            run_id: harness_types::RunId::new(sid),
            step_id: harness_types::StepId::new(format!("{sid}:restored-claude")),
            provider_id: harness_types::ProviderId::new(&self.provider),
            model_id: self.model.clone(),
            tier: self.tier,
            thinking: self.thinking,
            quota_bucket_id: harness_types::QuotaBucketId::new("claude:weekly"),
            system_layers: Vec::new(),
            messages: Vec::new(),
            tools_schema: Value::Null,
            max_output_tokens: 0,
        }
    }
}

fn load_durable(store: &Store, sid: &str) -> Option<(DurableBaseline, Option<CacheKeeperSession>)> {
    store
        .read_with(|db| {
            let mut query = db.prepare("SELECT value_json FROM meta WHERE key=?1")?;
            let mut rows = query.query([format!("{BASELINE_KEY}{sid}")])?;
            let raw: Option<String> = rows.next()?.map(|r| r.get(0)).transpose()?;
            let Some(record) = raw.and_then(|v| serde_json::from_str::<DurableBaseline>(&v).ok()) else {
                return Ok(None);
            };
            let session = cache_keeper_session(db, sid, &record.backend)?;
            Ok(Some((record, session)))
        })
        .ok()
        .flatten()
}

impl ProviderRegistry {
    pub(crate) fn invalidate_keeper(&self, sid: &str) {
        let Some(store) = self.store() else {
            return;
        };
        let key = format!("{BASELINE_KEY}{sid}");
        if let Err(error) = store.write_with(move |tx, _| {
            tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
            Ok(())
        }) {
            eprintln!("cache baseline invalidation {sid}: {error}");
        }
    }

    pub(crate) fn save_keeper(&self, request: &PreparedRequest, keeper: SavedKeeper, fresh: bool) {
        let Some(store) = self.store() else {
            return;
        };
        let sid = request.session_id.as_str();
        let Some(entry) = self.get_provider(request.provider_id.as_str()).filter(|e| e.kind.starts_with("claude"))
        else {
            return;
        };
        let key = format!("{BASELINE_KEY}{sid}");
        let record = if fresh {
            let Some(native) = self.claude_bridge().and_then(|b| b.cache_baseline(sid)) else {
                return;
            };
            let p = self.keeper_policy(request);
            if !p.enabled || p.blocked_reason.is_some() {
                return;
            }
            let Ok(Some(session)) = store.read_with(|db| cache_keeper_session(db, sid, &entry.kind)) else {
                return;
            };
            if session.native_id.as_deref() != Some(&native.native_id) {
                return;
            }
            DurableBaseline {
                backend: entry.kind,
                provider: request.provider_id.to_string(),
                model: request.model_id.clone(),
                tier: request.tier,
                thinking: request.thinking,
                native,
                ttl_secs: p.ttl_secs,
                guard: session.guard,
                keeper,
            }
        } else {
            let Some((mut old, _)) = load_durable(&store, sid) else {
                return;
            };
            old.keeper = keeper;
            old
        };
        let sid_owned = sid.to_owned();
        if let Err(error) = store.write_with(move |tx,_| {
            if fresh && cache_keeper_session(tx, &sid_owned, &record.backend)?.is_none_or(|s| s.guard != record.guard || s.native_id.as_deref() != Some(record.native.native_id.as_str())) { return Ok(()); }
            if let Ok(raw) = serde_json::to_string(&record) {
                let sql = if fresh { "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json" }
                    else { "UPDATE meta SET value_json=?2 WHERE key=?1 AND json_extract(value_json,'$.guard')=json_extract(?2,'$.guard')" };
                tx.execute(sql, (key, raw))?;
            }
            Ok(())
        }) { eprintln!("cache baseline save {sid}: {error}"); }
    }

    pub(crate) fn load_keeper(&self, sid: &str) -> Option<(PreparedRequest, SavedKeeper)> {
        let store = self.store()?;
        let (mut record, session) = load_durable(&store, sid)?;
        let session = session?;
        let request = record.request(sid);
        let policy = self.keeper_policy(&request);
        if !session.idle
            || session.guard != record.guard
            || session.native_id.as_deref() != Some(&record.native.native_id)
            || self.get_provider(&record.provider).is_none_or(|p| p.kind != record.backend)
            || self.claude_bridge().is_none_or(|b| b.channel() != record.native.channel)
        {
            record.keeper.stop(CACHE_PREFIX_CHANGED);
        } else if policy.ttl_secs != record.ttl_secs {
            record.keeper.stop("ttl_configuration_changed");
        }
        Some((request, record.keeper))
    }

    pub(crate) fn durable_keeper_ids(&self) -> Result<Vec<(String, Option<String>)>> {
        let Some(store) = self.store() else {
            return Ok(Vec::new());
        };
        Ok(store.read_with(|db| {
            let mut q = db.prepare(
                "SELECT s.id,s.parent_session_id FROM meta m JOIN session s ON s.id=substr(m.key,?1)
              WHERE m.key >= ?2 AND m.key < ?3 AND s.state NOT IN ('deleted','archived')",
            )?;
            let rows = q.query_map((BASELINE_KEY.len() + 1, BASELINE_KEY, "cache_keepalive_baseline_v1;"), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?)
    }

    pub(crate) fn stop_child_keepers(&self) {
        for (_, h) in self.cache_keepalive.child_tasks.lock().expect("child tasks").drain() {
            h.abort();
        }
        self.cache_keepalive.child_task_gens.lock().expect("child task gens").clear();
        self.cache_keepalive.children.lock().expect("children").clear();
    }
    pub(crate) fn clear_child_cache(&self, id: &str) {
        self.invalidate_keeper(id);
        let state = &self.cache_keepalive;
        if let Some(task) = state.child_tasks.lock().expect("child tasks").remove(id) {
            task.abort();
        }
        state.child_task_gens.lock().expect("child task gens").remove(id);
        state.children.lock().expect("children").remove(id);
        state.child_parents.lock().expect("child parents").remove(id);
        state.native.lock().expect("native").remove(id);
        state.parents.lock().expect("cache parents").remove(id);
        state.status.lock().expect("cache status").remove(id);
    }

    pub(crate) fn stop_child_keeper_for_request(&self, id: &str) {
        self.invalidate_keeper(id);
        // 续用的子代理由新的真实请求接管，上一轮的保活任务不能再关掉它的会话。
        // A resumed child takes over; the previous keeper must not close its session later.
        if let Some(task) = self.cache_keepalive.child_tasks.lock().expect("child tasks").remove(id) {
            task.abort();
        }
        self.cache_keepalive.child_task_gens.lock().expect("child task gens").remove(id);
    }

    pub(crate) fn child_cache_start(&self, request: PreparedRequest) {
        let started = harness_runtime::clock_util::now(self.clock.as_ref());
        self.stop_child_keeper_for_request(request.session_id.as_str());
        self.child_cache_baseline(request, started);
    }

    pub(crate) fn child_cache_baseline(&self, request: PreparedRequest, started: tokio::time::Instant) {
        self.cache_keepalive.children.lock().expect("child baselines").insert(
            request.session_id.as_str().into(),
            ChildBaseline { request, started, usage: None, request_usage: false },
        );
    }
    pub(crate) fn child_cache_usage(&self, id: &str, usage: &TokenUsage) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            if !b.request_usage {
                b.usage = Some(usage.clone());
            }
        }
    }

    pub(crate) fn child_cache_new_window(&self, id: &str) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            b.started = harness_runtime::clock_util::now(self.clock.as_ref());
            b.usage = None;
            // Do not use turn-wide usage (which still includes the old prefix).
            b.request_usage = true;
        }
    }

    pub(crate) fn child_cache_request_usage(&self, id: &str, read: u64, write: u64) {
        if let Some(b) = self.cache_keepalive.children.lock().expect("child baselines").get_mut(id) {
            b.started = harness_runtime::clock_util::now(self.clock.as_ref());
            b.request_usage = true;
            b.usage = Some(TokenUsage { cache_read_tokens: read, cache_write_tokens: write, ..Default::default() });
        }
    }
    pub(crate) fn child_has_reusable_cache(&self, id: &str) -> bool {
        self.cache_keepalive
            .children
            .lock()
            .expect("child baselines")
            .get(id)
            .and_then(|baseline| baseline.usage.as_ref())
            .is_some_and(|usage| usage.cache_read_tokens > 0 || usage.cache_write_tokens > 0)
    }

    pub(crate) fn finish_child_cache(self: &Arc<Self>, id: &str) -> bool {
        let baseline = self.cache_keepalive.children.lock().expect("child baselines").remove(id);
        let Some(b) = baseline else {
            return false;
        };
        let Some(u) = b.usage else {
            return false;
        };
        let baseline_policy = self.keeper_policy(&b.request);
        let estimate_prefix = self.get_provider(b.request.provider_id.as_str()).is_some_and(|p| p.kind == "agy");
        if !baseline_policy.enabled {
            return false;
        }
        let mut keeper = Keeper::default();
        keeper.baseline(
            b.started,
            u.cache_read_tokens,
            u.cache_write_tokens.max(if estimate_prefix { u.input_tokens } else { 0 }),
        );
        if let Some(saved) = keeper.snapshot(self.clock.as_ref()) {
            self.save_keeper(&b.request, saved, true);
        }
        self.spawn_child_keeper(b.request, keeper);
        true
    }

    pub(crate) fn resume_child_keeper(self: &Arc<Self>, id: &str, parent: String) {
        let Some((request, saved)) = self.load_keeper(id) else {
            return;
        };
        let p = self.keeper_policy(&request);
        let keeper = Keeper::restore(saved, self.clock.as_ref(), p.ttl_secs);
        self.cache_keepalive.child_parents.lock().expect("child parents").insert(id.into(), parent);
        let kind = self
            .store()
            .and_then(|store| store.read_with(|db| harness_store::team::kind_for_card(db, id)).ok().flatten());
        let not_eligible = match kind {
            Some(harness_store::team::TeamKind::OneShot | harness_store::team::TeamKind::Review) => true,
            Some(harness_store::team::TeamKind::Resident) => self.keeper_quota_wake(&request).is_none(),
            _ => false,
        };
        if not_eligible {
            self.clear_child_cache(id);
            return;
        }
        self.spawn_child_keeper(request, keeper);
    }

    fn publish_child_keeper(&self, request: &PreparedRequest, keeper: &mut Keeper, p: &Policy) -> bool {
        let clock = self.clock.as_ref();
        keeper.set_quota_wake(self.keeper_quota_wake(request));
        let elapsed = |t| harness_runtime::clock_util::elapsed(clock, t);
        let reason = keeper.reason_with(p, false, self.keeper_quota(request), elapsed);
        let interval = p.effective_interval_secs();
        let now_ms = clock.now_ms();
        let ttl_ms = (p.ttl_secs as i64).saturating_mul(1000);
        let age = keeper.started.map(|t| elapsed(t).as_millis() as i64);
        let last_activity_ms = age.map(|ms| now_ms.saturating_sub(ms));
        let expires_at_ms = last_activity_ms.map(|at| at.saturating_add(ttl_ms));
        let remaining_ms = expires_at_ms.map(|exp| exp.saturating_sub(now_ms).max(0));
        let cache_status = match remaining_ms {
            Some(ms) if ms > 0 => "warm",
            Some(_) => "expired",
            None => "unknown",
        };
        self.keeper_status(&request.session_id, json!({
            "state":if reason.is_none(){"keeping_alive"}else{"stopped"},"reason":reason,
            "turn_running":false,
            "cache_status":cache_status,
            "last_activity_ms":last_activity_ms,
            "ttl_ms":ttl_ms,
            "remaining_ms":remaining_ms,
            "expires_at_ms":expires_at_ms,
            "ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"interval_secs":interval,"interval_source":p.interval_source,
            "cache_metrics_note":p.cache_metrics_note,"count":keeper.count,"failures":keeper.failures,"max_idle_keepalives":p.max_idle,
            "max_idle_source":p.max_idle_source,"quota_wake_in_secs":keeper.quota_wake_in_secs,
            "next_at_ms":if reason.is_none(){keeper.next_probe_in_ms(p, elapsed)
                .map(|ms|now_ms.saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)))}else{None}
        }));
        reason.is_none()
    }

    fn child_keeper_policy(&self, request: &PreparedRequest) -> Policy {
        let mut p = self.keeper_policy(request);
        let settings = self.cache_keepalive.settings.lock().expect("cache settings");
        p.max_idle = settings
            .model_max_idle_keepalives
            .get(request.provider_id.as_str())
            .and_then(|m| m.get(&request.model_id))
            .copied()
            .or_else(|| settings.provider_max_idle_keepalives.get(request.provider_id.as_str()).copied())
            .unwrap_or(settings.subagent_max_idle_keepalives);
        p
    }

    fn spawn_child_keeper(self: &Arc<Self>, request: PreparedRequest, mut keeper: Keeper) {
        static CHILD_KEEPER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let gen = CHILD_KEEPER_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let quota_only = self.store().is_some_and(|store| {
            store.read_with(|db| harness_store::team::kind_for_card(db, request.session_id.as_str())).ok().flatten()
                == Some(harness_store::team::TeamKind::Resident)
        });
        let baseline_policy = self.child_keeper_policy(&request);
        self.publish_child_keeper(&request, &mut keeper, &baseline_policy);
        let weak = Arc::downgrade(self);
        let id = request.session_id.to_string();
        let task_id = id.clone();
        let (go, ready) = tokio::sync::oneshot::channel();
        let h = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            while let Some(registry) = weak.upgrade() {
                let Ok(permit) = registry.cache_keepalive.hot_probes.enter().await else {
                    let clock = registry.clock.clone();
                    drop(registry);
                    harness_runtime::clock_util::sleep_for(clock.as_ref(), Duration::from_secs(1)).await;
                    continue;
                };
                // Offload synchronous SQLite reads/writes from the 1s keeper loop off Tokio async workers.
                let tick_reg = Arc::clone(&registry);
                let tick_req = request.clone();
                let tick_base_ttl = baseline_policy.ttl_secs;
                let tick_base_enabled = baseline_policy.enabled;
                let Ok((returned_keeper, keep_running, due_probe)) = tokio::task::spawn_blocking(move || {
                    let mut keeper = keeper;
                    let p = tick_reg.child_keeper_policy(&tick_req);
                    if p.ttl_secs != tick_base_ttl || p.enabled != tick_base_enabled {
                        keeper.stop("ttl_configuration_changed");
                        if let Some(saved) = keeper.snapshot(tick_reg.clock.as_ref()) {
                            tick_reg.save_keeper(&tick_req, saved, false);
                        }
                    }
                    if quota_only && tick_reg.keeper_quota_wake(&tick_req).is_none() {
                        keeper.stop("quota_pause_ended");
                    }
                    if !tick_reg.publish_child_keeper(&tick_req, &mut keeper, &p) {
                        return (keeper, false, false);
                    }
                    let elapsed = |t| harness_runtime::clock_util::elapsed(tick_reg.clock.as_ref(), t);
                    let due = keeper.due_with(&p, false, tick_reg.keeper_quota(&tick_req), elapsed);
                    (keeper, true, due)
                })
                .await
                else {
                    break;
                };
                keeper = returned_keeper;
                if !keep_running {
                    break;
                }
                let clock = Arc::clone(&registry.clock);
                if due_probe {
                    let started = harness_runtime::clock_util::now(clock.as_ref());
                    let claude = registry
                        .get_provider(request.provider_id.as_str())
                        .is_some_and(|e| e.kind.starts_with("claude"));
                    let result = registry.keeper_probe(request.clone(), CancellationToken::new()).await;
                    let finished = harness_runtime::clock_util::now(clock.as_ref());
                    keeper.apply_probe(started, finished, &result, claude);
                    if let Some(saved) = keeper.snapshot(clock.as_ref()) {
                        let save_reg = Arc::clone(&registry);
                        let save_req = request.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            save_reg.save_keeper(&save_req, saved, false);
                        })
                        .await;
                    }
                }
                drop(permit);
                drop(registry);
                harness_runtime::clock_util::sleep_for(clock.as_ref(), Duration::from_secs(1)).await;
            }
            if let Some(r) = weak.upgrade() {
                // Only clean up if this generation is still the registered keeper for `id`
                // (never clobber a newer resumed run or replacement keeper).
                let is_current = {
                    let mut gens = r.cache_keepalive.child_task_gens.lock().expect("child task gens");
                    if gens.get(&id).copied() == Some(gen) {
                        gens.remove(&id);
                        r.cache_keepalive.child_tasks.lock().expect("tasks").remove(&id);
                        true
                    } else {
                        false
                    }
                };
                if is_current {
                    // A real resumed run owns its newly registered bridge; never close it here.
                    if !r.cache_keepalive.active_subagents.lock().expect("active subagents").contains(&id) {
                        r.agy_mcp().unregister_session(&id);
                        if let Some(b) = r.claude_bridge() {
                            b.close_session(&id);
                        }
                        if let Some(b) = r.agy_bridge() {
                            b.close_session(&id);
                        }
                    }
                    r.cache_keepalive.native.lock().expect("native").remove(&id);
                    r.cache_keepalive.parents.lock().expect("cache parents").remove(&id);
                    r.cache_keepalive.children.lock().expect("children").remove(&id);
                    r.cache_keepalive.child_parents.lock().expect("child parents").remove(&id);
                }
            }
        });
        {
            let mut gens = self.cache_keepalive.child_task_gens.lock().expect("child task gens");
            let mut tasks = self.cache_keepalive.child_tasks.lock().expect("child tasks");
            tasks.retain(|k, existing| {
                let keep = !existing.is_finished();
                if !keep {
                    gens.remove(k);
                }
                keep
            });
            gens.insert(task_id.clone(), gen);
            if let Some(prev) = tasks.insert(task_id, h) {
                prev.abort();
            }
        }
        let _ = go.send(());
    }
    pub fn cache_keepalive_get(&self) -> Value {
        json!({"config":self.cache_keepalive.settings.lock().expect("cache settings").clone()})
    }
    pub fn cache_keepalive_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let mut guard = self.cache_keepalive.settings.lock().expect("cache settings");
        let mut value = serde_json::to_value(&*guard)?;
        for (k, v) in params["config"].as_object().ok_or_else(Error::invalid)? {
            if value.get(k).is_none() {
                return Err(Error::invalid());
            }
            value[k] = v.clone();
        }
        let config: Settings = serde_json::from_value(value)?;
        if let Err(msg) = config.validate() {
            return Err(Error::rpc(-32602, msg));
        }
        let raw = serde_json::to_string(&config)?;
        self.store().ok_or_else(Error::internal)?.write_with(move|tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES ('cache_keepalive_settings',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[raw])?;Ok(())})?;
        *guard = config;
        drop(guard);
        Ok(self.cache_keepalive_get())
    }
    /// Effective prompt-cache TTL in seconds for `(provider_id, model_id)` matching `keeper_policy`.
    pub(crate) fn effective_cache_ttl_secs(&self, provider_id: &str, model_id: &str) -> u64 {
        let entry = self.get_provider(provider_id);
        let kind = entry.as_ref().map(|e| e.kind.as_str()).unwrap_or("unknown");
        let table = self.capability_table();
        let table_ttl =
            table.resolve(provider_id, kind, model_id).map(|e| e.default_cache_ttl_secs()).filter(|&t| t > 0);
        let explicit = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .filter(|p| p.capabilities().supports_explicit_cache_breakpoints)
            .map(|p| p.capabilities().cache_ttl_secs)
            .filter(|t| *t == 3600)
            .or_else(|| table_ttl.filter(|t| *t == 3600));
        let mut p = self.cache_keepalive.settings.lock().expect("cache settings").resolve(
            provider_id,
            model_id,
            kind,
            table_ttl.or(explicit),
        );
        if matches!(kind, "claude" | "claude-bridge") && harness_providers::claude_bridge::claude_api_key_mode() {
            p.ttl_secs = 300;
        }
        let explicit_protocol = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .is_some_and(|v| v.capabilities().supports_explicit_cache_breakpoints);
        if p.ttl_secs == 0 || ((kind.starts_with("claude") || explicit_protocol) && !matches!(p.ttl_secs, 300 | 3600)) {
            table_ttl
                .filter(|t| !kind.starts_with("claude") && !explicit_protocol || matches!(t, 300 | 3600))
                .or(explicit)
                .unwrap_or(if matches!(kind, "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge") {
                    3600
                } else {
                    300
                })
        } else {
            p.ttl_secs
        }
    }

    pub(crate) fn keeper_policy(&self, req: &PreparedRequest) -> Policy {
        self.keeper_policy_with(&self.capability_table(), req)
    }

    pub(crate) fn keeper_policy_with(
        &self,
        table: &harness_providers::CapabilityTable,
        req: &PreparedRequest,
    ) -> Policy {
        let entry = self.get_provider(req.provider_id.as_str());
        let kind = entry.as_ref().map(|e| e.kind.as_str()).unwrap_or("unknown");
        let table_ttl = table
            .resolve(req.provider_id.as_str(), kind, &req.model_id)
            .map(|e| e.default_cache_ttl_secs())
            .filter(|&t| t > 0);
        let explicit = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .filter(|p| p.capabilities().supports_explicit_cache_breakpoints)
            .map(|p| p.capabilities().cache_ttl_secs)
            .filter(|t| *t == 3600)
            .or_else(|| table_ttl.filter(|t| *t == 3600));
        let mut p = self.cache_keepalive.settings.lock().expect("cache settings").resolve(
            req.provider_id.as_str(),
            &req.model_id,
            kind,
            table_ttl.or(explicit),
        );
        if matches!(kind, "claude" | "claude-bridge") && harness_providers::claude_bridge::claude_api_key_mode() {
            p.ttl_secs = 300;
            p.ttl_source = "api_key".into();
        }
        if kind == "chatgpt" {
            p.cache_metrics_note = Some(
                "cache_read 仅在上游返回 cached_tokens 时可验证，未返回则无法验证命中；cache_write 未提供，费用未知"
                    .into(),
            );
        }
        if kind == "agy" {
            p.enabled = false;
            p.blocked_reason = Some("AGY 不支持已验证的无历史续期，已停用保活；禁止向原会话追加保活问答".into());
        }
        if kind.starts_with("claude") && !matches!(p.ttl_secs, 0 | 300 | 3600) {
            p.blocked_reason = Some("Claude SDK 仅支持 5m/1h 请求 TTL".into());
        }
        if kind.starts_with("claude")
            && !self.cache_keepalive.claude_verified.load(std::sync::atomic::Ordering::Acquire)
        {
            p.blocked_reason = Some("Claude 分叉保活尚未通过三项真实验收".into());
        }
        if kind.starts_with("claude")
            && self
                .claude_bridge()
                .is_some_and(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli)
        {
            p.enabled = false;
            p.blocked_reason = Some("交互式 Claude CLI 无可验证的分叉保活，已停用".into());
        }
        if entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .is_some_and(|p| p.capabilities().supports_explicit_cache_breakpoints)
            && !matches!(p.ttl_secs, 0 | 300 | 3600)
        {
            p.blocked_reason = Some("Anthropic cache_control 仅支持 5m/1h TTL".into());
        }
        // Off disables protection, not the provider's normal prompt cache. Unsupported
        // wire TTLs also retain the real provider default while the keeper stays blocked.
        let explicit_protocol = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .is_some_and(|v| v.capabilities().supports_explicit_cache_breakpoints);
        if p.ttl_secs == 0 || ((kind.starts_with("claude") || explicit_protocol) && !matches!(p.ttl_secs, 300 | 3600)) {
            p.ttl_secs = table_ttl
                .filter(|t| !kind.starts_with("claude") && !explicit_protocol || matches!(t, 300 | 3600))
                .or(explicit)
                .unwrap_or(if matches!(kind, "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge") {
                    3600
                } else {
                    300
                });
            p.ttl_source = "default".into();
            if p.interval_secs < 30 || p.interval_secs >= p.ttl_secs {
                p.interval_secs = harness_runtime::cache_keepalive::threshold_secs(p.ttl_secs);
                p.interval_source = "auto".into();
            }
        }
        p
    }
    /// The view of a finished child shows why its keeper stopped. That answer goes when there are too many of them.
    pub(crate) fn keeper_status(&self, session: &SessionId, status: Value) {
        const KEPT: usize = 1_000;
        let mut states = self.cache_keepalive.status.lock().expect("cache status");
        if states.len() >= KEPT {
            states.retain(|_, state| state["state"] != "stopped");
        }
        states.insert(session.as_str().into(), status);
    }
    /// 订阅通道且会话有待唤醒 quota_wait 时，返回距唤醒（重置+90s）的秒数；按量通道恒为 None。
    /// Seconds until the session's pending subscription quota wake; always None for metered API providers.
    pub(crate) fn keeper_quota_wake(&self, req: &PreparedRequest) -> Option<u64> {
        let id = req.session_id.as_str();
        let parent = self.cache_keepalive.child_parents.lock().expect("child parents").get(id).cloned();
        match parent {
            Some(parent) => self.keeper_wake_secs(
                req.provider_id.as_str(),
                self.child_quota_wake_at_ms(id, &parent, req.provider_id.as_str(), &req.model_id),
                crate::runtime_bridge::CHILD_HOLD_GRACE_MS,
            ),
            None => self.keeper_quota_wake_for(req.provider_id.as_str(), id),
        }
    }
    /// 子代理是否要为额度重置保留缓存（即使它是后台派发的）。
    /// Whether a finished child's cache must be held for a quota reset, even for a background dispatch.
    pub(crate) fn child_quota_held(&self, id: &str) -> bool {
        let request = self.cache_keepalive.children.lock().expect("children").get(id).map(|b| b.request.clone());
        request.is_some_and(|req| self.keeper_quota_wake(&req).is_some())
    }
    pub(crate) fn keeper_quota_wake_for(&self, provider: &str, sid: &str) -> Option<u64> {
        self.keeper_wake_secs(provider, self.quota_wake_at_ms(sid), QUOTA_WAKE_GRACE_MS)
    }
    fn keeper_wake_secs(&self, provider: &str, wake: Option<i64>, grace_ms: i64) -> Option<u64> {
        let kind = self.get_provider(provider)?.kind;
        if !matches!(kind.as_str(), "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge" | "agy") {
            return None;
        }
        let wake = wake?;
        let now = self.clock.now_ms();
        // An overdue wait that was never released (account switch, paused wakes) must not exempt forever.
        if now > wake.saturating_add(grace_ms) {
            return None;
        }
        Some((wake.saturating_sub(self.clock.now_ms()).max(0) as u64).div_ceil(1000))
    }
    pub(crate) fn keeper_probe(
        &self,
        req: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<Probe, ProviderError>> {
        let p = self.keeper_policy(&req);
        let registered = self.provider_registration(req.provider_id.as_str());
        let kind = registered.as_ref().map(|(entry, _)| entry.kind.clone()).unwrap_or_default();
        let native = self.cache_keepalive.native.lock().expect("cache native").get(req.session_id.as_str()).cloned();
        let parent =
            self.cache_keepalive.child_parents.lock().expect("child parents").get(req.session_id.as_str()).cloned();
        let claude = self.claude_bridge();
        let store_for_durable = kind.starts_with("claude").then(|| self.store()).flatten();
        let clock = self.clock.clone();
        let wall_now = clock.now_ms();
        // The retained SDK baseline must match the current bridge channel.
        // An OAuth request may have pinned an account different from the globally active one;
        // on that route trust only the error from this probe itself.
        let known_reset = kind
            .starts_with("claude")
            .then(|| {
                self.keeper_reported_reset_at_ms(
                    req.session_id.as_str(),
                    parent.as_deref(),
                    req.provider_id.as_str(),
                    &req.model_id,
                    wall_now,
                )
            })
            .flatten();

        let dispatcher = self.dispatcher.clone();
        Box::pin(async move {
            let durable = match store_for_durable {
                Some(store) => {
                    let sid = req.session_id.as_str().to_owned();
                    tokio::task::spawn_blocking(move || load_durable(&store, &sid)).await.ok().flatten()
                }
                None => None,
            };
            let started = crate::auth::now_ms();
            let key = format!("{}:keepalive:{started}", req.step_id.as_str());
            let mut usage = None;
            let mut cost = None;
            let mut output_limit = None;
            let work = async {
                let (entry, registration) = registered.ok_or_else(registration_changed)?;
                if registration.is_revoked() {
                    return Err(registration_changed());
                }
                if !p.enabled || p.blocked_reason.is_some() {
                    return Err(ProviderError::Protocol {
                        message: p.blocked_reason.clone().unwrap_or_else(|| "disabled".into()),
                    });
                }
                if kind == "agy" {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "AGY 不支持已验证的无历史续期，已停用保活".into(),
                    });
                }
                if kind.starts_with("claude") {
                    output_limit = Some(4);
                    let claude = claude
                        .ok_or_else(|| ProviderError::Protocol { message: "Claude bridge unavailable".into() })?;
                    let (u, c, cap) = if let Some((record, session)) = durable {
                        let mismatch =
                            || ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() };
                        let session = session.ok_or_else(mismatch)?;
                        let age = wall_now.saturating_sub(record.keeper.started_ms);
                        if !session.idle
                            || session.guard != record.guard
                            || session.native_id.as_deref() != Some(record.native.native_id.as_str())
                            || record.backend != kind
                            || record.provider != req.provider_id.as_str()
                            || record.model != req.model_id
                            || p.ttl_secs != record.ttl_secs
                            || age < 0
                            || age as u64 >= p.ttl_secs.saturating_mul(1000)
                        {
                            return Err(mismatch());
                        }
                        let cwd = tokio::fs::canonicalize(&session.cwd).await.unwrap_or(session.cwd);
                        let remaining =
                            Duration::from_millis(p.ttl_secs.saturating_mul(1000).saturating_sub(age as u64));
                        claude
                            .restored_cache_keepalive(
                                req.session_id.as_str(),
                                cwd,
                                record.native,
                                remaining,
                                cancel.clone(),
                            )
                            .await?
                    } else if req.step_id.as_str().ends_with(":restored-claude") {
                        return Err(ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() });
                    } else {
                        claude.cache_keepalive(req.session_id.as_str()).await?
                    };
                    usage = Some(u);
                    cost = c;
                    output_limit = cap;
                } else {
                    let NativeBaseline { registration: captured, mut wire } =
                        native.ok_or_else(registration_changed)?;
                    if !Arc::ptr_eq(&registration, &captured) {
                        return Err(registration_changed());
                    }
                    let provider = entry.provider.ok_or_else(registration_changed)?;
                    if wire.provider_id != req.provider_id || wire.model_id != req.model_id {
                        return Err(ProviderError::Protocol {
                            message: "Backend changed: awaiting real request".into(),
                        });
                    }
                    if kind == "chatgpt" {
                        wire.payload["max_output_tokens"] = json!(1);
                        wire.payload["store"] = json!(false);
                    } else {
                        limit_output(&mut wire.payload);
                    }
                    output_limit = wire
                        .payload
                        .get("max_output_tokens")
                        .or_else(|| wire.payload.get("max_tokens"))
                        .or_else(|| wire.payload.get("max_completion_tokens"))
                        .and_then(Value::as_u64);
                    // Keep model/system/tools/thinking/messages/cache breakpoints byte-for-byte.
                    let probe_cancel = registration.revoked.child_token();
                    let _cancel_on_drop = probe_cancel.clone().drop_guard();
                    tokio::select! {
                        biased;
                        _ = registration.revoked.cancelled() => return Err(registration_changed()),
                        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                        result = async {
                            let mut stream = registration.start(provider.as_ref(), wire, probe_cancel)?.await?;
                            while let Some(event) = stream.next().await {
                                if let ModelEvent::Usage { usage: u } = event? {
                                    usage = Some(u);
                                }
                            }
                            Ok::<(), ProviderError>(())
                        } => result?,
                    }
                }
                Ok::<(), ProviderError>(())
            };
            let result = match tokio::time::timeout(Duration::from_secs(75), work).await {
                Ok(r) => r,
                Err(_) => {
                    cancel.cancel();
                    Err(ProviderError::Protocol { message: "keepalive deadline exceeded".into() })
                }
            };
            // Keep the public legacy flag and scheduler behavior unchanged.
            let hit = Some(usage.as_ref().is_some_and(|u| u.cache_read_tokens > 0));
            let cache_outcome = CacheProbeOutcome::observe(result.is_ok(), usage.as_ref());
            let payload = json!({"request_key":key,"provider":req.provider_id,"model":req.model_id,"thinking":req.thinking,"usage":usage,"cost_usd":cost,"cost_basis":if cost.is_some(){"provider_reported"}else{"unknown"},"ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"cache_metrics_note":p.cache_metrics_note,"child_session_id":if parent.is_some(){Some(req.session_id.as_str())}else{None},"hit":hit,"cache_outcome":cache_outcome,"max_output_tokens":output_limit,"duration_ms":crate::auth::now_ms()-started,"status":if result.is_ok(){"succeeded"}else{"failed"},"error":result.as_ref().err().map(ToString::to_string)});
            let target_stream = parent.unwrap_or_else(|| req.session_id.as_str().to_owned());
            let observed_at = crate::auth::now_ms();
            let _ = tokio::task::spawn_blocking(move || {
                crate::runtime_bridge::observe_event(
                    &dispatcher,
                    &target_stream,
                    "cache.keepalive",
                    None,
                    payload,
                    None,
                    observed_at,
                );
            })
            .await;
            result
                .map(|_| Probe { usage, cost_usd: cost, hit })
                .map_err(|error| keeper_retry_hint(error, known_reset, clock.now_ms()))
        })
    }
}

/// Feed the already known deadline to the keeper only. Logged provider errors and quota wakes
/// keep their original meanings; an unknown/transport error never becomes a rate limit here.
fn keeper_retry_hint(mut error: ProviderError, known_reset: Option<i64>, now: i64) -> ProviderError {
    if let ProviderError::RateLimited { message, retry_after_ms } = &mut error {
        *retry_after_ms = (*retry_after_ms)
            .into_iter()
            .chain(
                harness_providers::quota_reset_from_message(message, now)
                    .into_iter()
                    .chain(known_reset)
                    .filter(|at| *at > now)
                    .map(|at| at.saturating_sub(now) as u64),
            )
            .max();
    }
    error
}

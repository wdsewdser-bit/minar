//! Shared server-owned cache protection settings and isolated provider requests.
use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};
use futures_util::StreamExt;
use harness_providers::{BoxFuture, RequestProvider};
use harness_runtime::cache_keepalive::{Policy, Probe, Settings};
use harness_types::{
    ModelEvent, PreparedRequest, ProviderError, SessionId, TokenUsage, WireRequest,
};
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
}
pub(crate) struct State {
    pub parents: Mutex<HashMap<String, ParentTurnSnapshot>>,
    pub children: Mutex<HashMap<String, ChildBaseline>>,
    pub child_parents: Mutex<HashMap<String, String>>,
    /// 待随下一个工具结果交给运行中子代理的额度收尾通知。
    /// Quota wrap-up notices waiting for a running subagent's next tool result.
    pub child_quota_notes: Arc<Mutex<HashMap<String, String>>>,
    pub child_tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    pub settings: Mutex<Settings>,
    pub native: Mutex<HashMap<String, (Arc<dyn RequestProvider>, WireRequest)>>,
    pub status: Mutex<HashMap<String, Value>>,
    pub subagents: Mutex<HashMap<String, usize>>,
    pub active_subagents: Mutex<HashSet<String>>,
    pub claude_verified: std::sync::atomic::AtomicBool,
}
impl Default for State {
    fn default() -> Self {
        Self {
            settings: Default::default(),
            native: Default::default(),
            status: Default::default(),
            subagents: Default::default(),
            active_subagents: Default::default(),
            parents: Default::default(),
            children: Default::default(),
            child_parents: Default::default(),
            child_quota_notes: Default::default(),
            child_tasks: Default::default(),
            // Haiku 5.5 acceptance 2026-11-17: original unchanged, read=43873/write=0,
            // next real read=43877. No private interface or original-session writes.
            claude_verified: std::sync::atomic::AtomicBool::new(true),
        }
    }
}
/// Cache control is applied to REAL and keepalive requests alike. Unsupported custom TTLs
/// are not silently encoded as 5m: policy blocks those Anthropic requests for protection.
pub(crate) fn set_wire_ttl(value: &mut Value, ttl: u64) {
    match value {
        Value::Object(obj) => {
            if let Some(cc) = obj.get_mut("cache_control").and_then(Value::as_object_mut) {
                if ttl == 3600 {
                    cc.insert("ttl".into(), json!("1h"));
                } else {
                    cc.remove("ttl");
                }
            }
            for v in obj.values_mut() {
                set_wire_ttl(v, ttl);
            }
        }
        Value::Array(a) => {
            for v in a {
                set_wire_ttl(v, ttl);
            }
        }
        _ => {}
    }
}
pub(crate) fn minimum_output(payload: &Value) -> u64 {
    // Anthropic budgeted thinking requires max_tokens strictly greater than the unchanged budget.
    payload
        .pointer("/thinking/budget_tokens")
        .and_then(Value::as_u64)
        .map(|n| n.saturating_add(1))
        .unwrap_or(1)
}
fn limit_output(payload: &mut Value) {
    let n = if payload.get("max_output_tokens").is_some() {
        16
    } else {
        minimum_output(payload)
    };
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
            for key in [
                "model",
                "system",
                "tools",
                "thinking",
                "messages",
                "reasoning",
                "input",
                "instructions",
            ] {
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
    fn ttl_applies_identically_without_moving_breakpoints() {
        let mut v = json!({"system":[{"text":"prefix","cache_control":{"type":"ephemeral"}}],"messages":[{"content":[{"text":"stable","cache_control":{"type":"ephemeral"}}]}]});
        set_wire_ttl(&mut v, 3600);
        assert_eq!(v["system"][0]["cache_control"]["ttl"], "1h");
        set_wire_ttl(&mut v, 300);
        assert!(v["system"][0]["cache_control"].get("ttl").is_none());
        assert_eq!(v["messages"][0]["content"][0]["text"], "stable");
    }
}
impl ProviderRegistry {
    pub(crate) fn stop_child_keepers(&self) {
        for (_, h) in self
            .cache_keepalive
            .child_tasks
            .lock()
            .expect("child tasks")
            .drain()
        {
            h.abort();
        }
        self.cache_keepalive
            .children
            .lock()
            .expect("children")
            .clear();
    }
    pub(crate) fn clear_child_cache(&self, id: &str) {
        let state = &self.cache_keepalive;
        if let Some(task) = state.child_tasks.lock().expect("child tasks").remove(id) { task.abort(); }
        state.children.lock().expect("children").remove(id);
        state.child_parents.lock().expect("child parents").remove(id);
        state.native.lock().expect("native").remove(id);
        state.child_quota_notes.lock().expect("child quota notes").remove(id);
        state.parents.lock().expect("cache parents").remove(id);
        state.status.lock().expect("cache status").remove(id);
    }

    pub(crate) fn child_cache_start(&self, request: PreparedRequest) {
        // 续用的子代理由新的真实请求接管，上一轮的保活任务不能再关掉它的会话。
        // A resumed child takes over; the previous keeper must not close its session later.
        if let Some(task) = self.cache_keepalive.child_tasks.lock().expect("child tasks").remove(request.session_id.as_str()) {
            task.abort();
        }
        self.cache_keepalive
            .children
            .lock()
            .expect("child baselines")
            .insert(
                request.session_id.as_str().into(),
                ChildBaseline {
                    request,
                    started: harness_runtime::clock_util::now(self.clock.as_ref()),
                    usage: None,
                },
            );
    }
    pub(crate) fn child_cache_usage(&self, id: &str, usage: &TokenUsage) {
        if let Some(b) = self
            .cache_keepalive
            .children
            .lock()
            .expect("child baselines")
            .get_mut(id)
        {
            b.usage = Some(usage.clone());
        }
    }
    pub(crate) fn finish_child_cache(self: &Arc<Self>, id: &str) -> bool {
        let baseline = self
            .cache_keepalive
            .children
            .lock()
            .expect("child baselines")
            .remove(id);
        let Some(b) = baseline else {
            return false;
        };
        let Some(u) = b.usage else {
            return false;
        };
        let baseline_policy = self.keeper_policy(&b.request);
        let estimate_prefix = self
            .get_provider(b.request.provider_id.as_str())
            .is_some_and(|p| p.kind == "agy");
        if !baseline_policy.enabled {
            return false;
        }
        let weak = Arc::downgrade(self);
        let id = id.to_owned();
        let task_id = id.clone();
        let (go, ready) = tokio::sync::oneshot::channel();
        let h = tokio::spawn(async move {
            if ready.await.is_err() {
                return;
            }
            let mut keeper = harness_runtime::cache_keepalive::Keeper::default();
            keeper.baseline(
                b.started,
                u.cache_read_tokens,
                u.cache_write_tokens
                    .max(if estimate_prefix { u.input_tokens } else { 0 }),
            );
            loop {
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                let mut p = registry.keeper_policy(&b.request);
                if p.ttl_secs != baseline_policy.ttl_secs || p.enabled != baseline_policy.enabled {
                    keeper.pause("ttl_configuration_changed");
                }
                let settings = registry
                    .cache_keepalive
                    .settings
                    .lock()
                    .expect("cache settings")
                    .clone();
                p.max_idle = settings
                    .model_max_idle_keepalives
                    .get(b.request.provider_id.as_str())
                    .and_then(|m| m.get(&b.request.model_id))
                    .copied()
                    .or_else(|| {
                        settings
                            .provider_max_idle_keepalives
                            .get(b.request.provider_id.as_str())
                            .copied()
                    })
                    .unwrap_or(settings.subagent_max_idle_keepalives);
                let clock = Arc::clone(&registry.clock);
                let elapsed = |t| harness_runtime::clock_util::elapsed(clock.as_ref(), t);
                keeper.set_quota_wake(registry.keeper_quota_wake(&b.request));
                let reason = keeper.reason_with(&p, false, registry.keeper_quota(&b.request), elapsed);
                let interval=p.effective_interval_secs();
                registry.keeper_status(&b.request.session_id,json!({"state":if reason.is_none(){"keeping_alive"}else{"stopped"},"reason":reason,"ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"interval_secs":interval,"interval_source":p.interval_source,"cache_metrics_note":p.cache_metrics_note,"count":keeper.count,"max_idle_keepalives":p.max_idle,"max_idle_source":p.max_idle_source,"next_at_ms":if reason.is_none(){keeper.started.map(|t|clock.now_ms()+(interval as i64*1000)-(elapsed(t).as_millis() as i64))}else{None}}));
                if reason.is_some() {
                    break;
                }
                if keeper.due_with(&p, false, registry.keeper_quota(&b.request), elapsed) {
                    let started = harness_runtime::clock_util::now(clock.as_ref());
                    let r = registry
                        .keeper_probe(b.request.clone(), CancellationToken::new())
                        .await;
                    keeper.probe_finished(started, r.as_ref().is_ok_and(|p| p.hit.unwrap_or(true)));
                }
                drop(registry);
                harness_runtime::clock_util::sleep_for(clock.as_ref(), Duration::from_secs(1)).await;
            }
            if let Some(r) = weak.upgrade() {
                r.agy_mcp().unregister_session(&id);
                if let Some(b) = r.claude_bridge() {
                    b.close_session(&id);
                }
                if let Some(b) = r.agy_bridge() {
                    b.close_session(&id);
                }
                r.cache_keepalive.native.lock().expect("native").remove(&id);
                r.cache_keepalive.parents.lock().expect("cache parents").remove(&id);
                r.cache_keepalive
                    .child_parents
                    .lock()
                    .expect("parents")
                    .remove(&id);
                r.cache_keepalive
                    .child_tasks
                    .lock()
                    .expect("tasks")
                    .remove(&id);
            }
        });
        self.cache_keepalive
            .child_tasks
            .lock()
            .expect("child tasks")
            .insert(task_id, h);
        let _ = go.send(());
        true
    }
    pub fn cache_keepalive_get(&self) -> Value {
        json!({"config":self.cache_keepalive.settings.lock().expect("cache settings").clone()})
    }
    pub fn cache_keepalive_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let mut guard = self
            .cache_keepalive
            .settings
            .lock()
            .expect("cache settings");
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
    pub(crate) fn keeper_policy(&self, req: &PreparedRequest) -> Policy {
        let entry = self.get_provider(req.provider_id.as_str());
        let kind = entry.as_ref().map(|e| e.kind.as_str()).unwrap_or("unknown");
        let table = self.capability_table();
        let table_ttl = table
            .resolve(req.provider_id.as_str(), kind, &req.model_id)
            .map(|e| e.default_cache_ttl_secs());
        let explicit = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .filter(|p| p.capabilities().supports_explicit_cache_breakpoints)
            .map(|p| p.capabilities().cache_ttl_secs)
            .filter(|t| *t == 3600)
            .or_else(|| table_ttl.filter(|t| *t == 3600));
        let mut p = self
            .cache_keepalive
            .settings
            .lock()
            .expect("cache settings")
            .resolve(req.provider_id.as_str(), &req.model_id, kind, table_ttl.or(explicit));
        if kind == "chatgpt" {
            p.cache_metrics_note=Some("cache_read 仅在上游返回 cached_tokens 时可验证，未返回则无法验证命中；cache_write 未提供，费用未知".into());
        }
        if kind == "agy" {
            p.enabled = false;
            p.blocked_reason =
                Some("AGY 不支持已验证的无历史续期，已停用保活；禁止向原会话追加保活问答".into());
        }
        if kind.starts_with("claude") && !matches!(p.ttl_secs, 0 | 300 | 3600) {
            p.blocked_reason = Some("Claude SDK 仅支持 5m/1h 请求 TTL".into());
        }
        if kind.starts_with("claude")
            && !self
                .cache_keepalive
                .claude_verified
                .load(std::sync::atomic::Ordering::Acquire)
        {
            p.blocked_reason = Some("Claude 分叉保活尚未通过三项真实验收".into());
        }
        if kind.starts_with("claude") && self.claude_bridge().is_some_and(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli) {
            p.enabled = false;
            p.blocked_reason = Some("交互式 Claude CLI 无可验证的分叉保活，已停用".into());
        }
        if entry
                .as_ref()
                .and_then(|e| e.provider.as_ref())
                .is_some_and(|p| p.capabilities().supports_explicit_cache_breakpoints)
        {
            if !matches!(p.ttl_secs, 0 | 300 | 3600) {
                p.blocked_reason = Some("Anthropic cache_control 仅支持 5m/1h TTL".into());
            }
        }
        // Off disables protection, not the provider's normal prompt cache. Unsupported
        // wire TTLs also retain the real provider default while the keeper stays blocked.
        let explicit_protocol = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .is_some_and(|v| v.capabilities().supports_explicit_cache_breakpoints);
        if p.ttl_secs == 0
            || ((kind.starts_with("claude") || explicit_protocol)
                && !matches!(p.ttl_secs, 300 | 3600))
        {
            p.ttl_secs = table_ttl.filter(|t| {
                !kind.starts_with("claude") && !explicit_protocol || matches!(t, 300 | 3600)
            }).or(explicit).unwrap_or(
                if matches!(
                    kind,
                    "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge"
                ) {
                    3600
                } else {
                    300
                },
            );
            p.ttl_source = "default".into();
            if p.interval_secs < 30 || p.interval_secs >= p.ttl_secs {
                p.interval_secs = harness_runtime::cache_keepalive::threshold_secs(p.ttl_secs);
                p.interval_source = "auto".into();
            }
        }
        p
    }
    pub(crate) fn keeper_status(&self, session: &SessionId, status: Value) {
        self.cache_keepalive
            .status
            .lock()
            .expect("cache status")
            .insert(session.as_str().into(), status);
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
        if now > wake.saturating_add(grace_ms) { return None; }
        Some((wake.saturating_sub(self.clock.now_ms()).max(0) as u64).div_ceil(1000))
    }
    pub(crate) fn keeper_quota(&self, req: &PreparedRequest) -> Option<f64> {
        let kind = self.get_provider(req.provider_id.as_str())?.kind;
        if !matches!(
            kind.as_str(),
            "claude" | "claude-bridge" | "chatgpt" | "codex" | "codex-bridge" | "agy"
        ) {
            return None;
        }
        // Only an actually reported five-hour window participates, never infer weekly utilization.
        let report = crate::usage::get(self);
        report["quota_buckets"]
            .as_array()?
            .iter()
            .filter(|b| {
                b["provider_id"] == req.provider_id.as_str()
                    || b["provider_class"] == crate::usage::provider_class(&kind)
            })
            .flat_map(|b| b["windows"].as_array().into_iter().flatten())
            .filter(|w| {
                w["kind"] == "five_hour"
                    || w["window_seconds"] == 18000
                    || w["window_minutes"] == 300
                    || w["id"].as_str().is_some_and(|id| id.contains("5h"))
            })
            .filter_map(|w| w["used_percent"].as_f64())
            .reduce(f64::max)
    }
    pub(crate) fn keeper_probe(
        &self,
        req: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<std::result::Result<Probe, ProviderError>> {
        let p = self.keeper_policy(&req);
        let kind = self
            .get_provider(req.provider_id.as_str())
            .map(|e| e.kind)
            .unwrap_or_default();
        let native = self
            .cache_keepalive
            .native
            .lock()
            .expect("cache native")
            .get(req.session_id.as_str())
            .cloned();
        let parent = self
            .cache_keepalive
            .child_parents
            .lock()
            .expect("child parents")
            .get(req.session_id.as_str())
            .cloned();
        let claude = self.claude_bridge();

        let dispatcher = self.dispatcher.clone();
        Box::pin(async move {
            let started = crate::auth::now_ms();
            let key = format!("{}:keepalive:{started}", req.step_id.as_str());
            let mut usage = None;
            let mut cost = None;
            let mut output_limit = None;
            let work = async {
                if !p.enabled || p.blocked_reason.is_some() {
                    return Err(ProviderError::Protocol {
                        message: p
                            .blocked_reason
                            .clone()
                            .unwrap_or_else(|| "disabled".into()),
                    });
                }
                if kind == "agy" {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "AGY 不支持已验证的无历史续期，已停用保活".into(),
                    });
                }
                if kind.starts_with("claude") {
                    output_limit = Some(4);
                    let (u, c, cap) = claude
                        .ok_or_else(|| ProviderError::Protocol {
                            message: "Claude bridge unavailable".into(),
                        })?
                        .cache_keepalive(req.session_id.as_str())
                        .await?;
                    usage = Some(u);
                    cost = c;
                    output_limit = cap;
                } else {
                    let (provider, mut wire) = native.ok_or_else(|| ProviderError::Protocol {
                        message: "No exact native request baseline".into(),
                    })?;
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
                    let mut stream = provider.start(wire, cancel.clone()).await?;
                    while let Some(event) = stream.next().await {
                        if let ModelEvent::Usage { usage: u } = event? {
                            usage = Some(u);
                        }
                    }
                }
                Ok::<(), ProviderError>(())
            };
            let result = match tokio::time::timeout(Duration::from_secs(75), work).await {
                Ok(r) => r,
                Err(_) => {
                    cancel.cancel();
                    Err(ProviderError::Protocol {
                        message: "keepalive deadline exceeded".into(),
                    })
                }
            };
            let hit = Some(usage.as_ref().is_some_and(|u| u.cache_read_tokens > 0));
            let payload = json!({"request_key":key,"provider":req.provider_id,"model":req.model_id,"thinking":req.thinking,"usage":usage,"cost_usd":cost,"cost_basis":if cost.is_some(){"provider_reported"}else{"unknown"},"ttl_secs":p.ttl_secs,"ttl_source":p.ttl_source,"cache_metrics_note":p.cache_metrics_note,"child_session_id":if parent.is_some(){Some(req.session_id.as_str())}else{None},"hit":hit,"max_output_tokens":output_limit,"duration_ms":crate::auth::now_ms()-started,"status":if result.is_ok(){"succeeded"}else{"failed"},"error":result.as_ref().err().map(ToString::to_string)});
            crate::runtime_bridge::append_observed_event(
                &dispatcher,
                parent.as_deref().unwrap_or(req.session_id.as_str()),
                "cache.keepalive",
                None,
                payload,
                None,
                crate::auth::now_ms(),
            );
            result.map(|_| Probe {
                usage,
                cost_usd: cost,
                hit,
            })
        })
    }
}

//! 供应商管理持久化与运行时检测 / Persistent provider management and runtime health checks.
use crate::{
    auth::Device,
    runtime_bridge::{ProviderEntry, ProviderRegistry},
    Error, Result,
};
use harness_providers::{
    catalog::{assemble_with_images, inspect_with_key, user_key, ProviderConfig},
    chatgpt::keyring::ProviderKeySlot,
};
use serde_json::{json, Value};
use std::time::Duration;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

// Long enough for the existing Claude auth + discovery pair; a stalled catalog
// must not hold even a *selected* route in the boot state indefinitely.
const INITIAL_CHECK_LIMIT: Duration = Duration::from_secs(35);

fn log_claude_self_check(report: harness_providers::claude_bridge::ClaudeSelfCheckReport) {
    if !report.available {
        eprintln!(
            "Warning: claude-bridge unavailable/degraded: {}",
            report.error.as_deref().unwrap_or("unknown error")
        );
    } else if !report.rewind_available {
        eprintln!(
            "Warning: claude-bridge rewind_available=false (degraded to window-handoff only): {}",
            report.error.as_deref().unwrap_or("self-check failed")
        );
    }
    for w in &report.warnings {
        eprintln!("Warning: claude-bridge [{}]: {}", w.code, w.message);
    }
}

#[derive(Default)]
pub struct Catalog {
    specs: Mutex<BTreeMap<String, ProviderConfig>>,
    // Mirror of ids whose discovery is off. Read without the specs lock: startup primes the
    // ChatGPT route (which lists runtime models) while holding specs.
    discovery_off: Mutex<std::collections::BTreeSet<String>>,
    states: Mutex<BTreeMap<String, Value>>,
    pub(crate) path: Mutex<Option<PathBuf>>,
    pub(crate) save_lock: Mutex<ConfigGenerations>,
    auth_failures: Mutex<BTreeMap<String, Value>>,
    initial_checks: Mutex<Option<BTreeMap<String, watch::Receiver<()>>>>,
}
#[derive(Default)]
pub(crate) struct ConfigGenerations {
    next: u64,
    by_id: BTreeMap<String, u64>,
}
impl ConfigGenerations {
    fn advance(&mut self, id: &str) {
        self.next += 1;
        self.by_id.insert(id.to_owned(), self.next);
    }
}

// Only compare configured names; checking values would miss temporarily unavailable keys.
// Windows environment variables (both User and process) are case-insensitive.
fn shared_provider_key<'a>(name: &str, decision_prefix: &str, mut other_refs: impl Iterator<Item = &'a str>) -> bool {
    let matches = |candidate: &str| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(candidate)
        } else {
            name == candidate
        }
    };
    let prefix = if decision_prefix.is_empty() { "GEMINI_API_KEY" } else { decision_prefix };
    // DecisionConfig::keys uses the bare prefix for slot 1, then _2 through _32.
    other_refs.any(matches) || matches(prefix) || (2..=32).any(|i| matches(&format!("{prefix}_{i}")))
}

fn native(p: &ProviderConfig) -> bool {
    matches!(p.kind.as_str(), "responses" | "chat_completions" | "deepseek" | "anthropic")
}

// Only the empty environment reference is persisted for direct credentials.
fn direct(p: &ProviderConfig) -> bool {
    native(p) && p.api_key_env.is_empty()
}

// 靠账号登录、没有密钥：登录失效由用户重新登录解决，不是换密钥 / Signed in with an account: a lapsed sign-in is not an expired key.
fn signs_in(p: &ProviderConfig) -> bool {
    p.kind == "chatgpt" || (!native(p) && p.api_key_env.is_empty())
}

fn keyring_error(_: harness_providers::chatgpt::AuthError) -> Error {
    Error::rpc(-32000, "本机凭据库不可用，请检查系统凭据管理器或改用环境变量")
}

impl ProviderRegistry {
    pub(crate) fn delete_catalog_provider(&self, id: &str) -> Result<()> {
        if id == "chatgpt" {
            return Err(Error::rpc(-32019, "BUILTIN_CHATGPT_PROVIDER_USE_CHATGPT_LOGOUT"));
        }
        let mut save = self.catalog.save_lock.lock().unwrap();
        let mut specs = self.catalog.specs.lock().unwrap();
        let p = specs.get(id).cloned().ok_or_else(Error::not_found)?;
        // References and selections are deliberately retained; a tombstone prevents fallback.
        let path = self.catalog.path.lock().unwrap().clone().ok_or_else(Error::internal)?;
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path).map_err(|_| Error::internal())?)?;
        value["providers"] = json!(specs.values().filter(|p| p.id != id && p.id != "chatgpt").collect::<Vec<_>>());
        let tmp = path.with_extension("json.provider-delete-tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&value)?).map_err(|_| Error::internal())?;
        // Remove stored user credentials, not any upstream OAuth account/subscription login.
        // A key still read by another provider or by the decision backend stays.
        let decision_prefix = self.decision.stored_config().api_key_env;
        let other_refs = specs.values().filter(|other| other.id != id).map(|other| other.api_key_env.as_str());
        if direct(&p) {
            ProviderKeySlot::new(&path, id)
                .and_then(|slot| slot.update(None))
                .map_err(|_| Error::rpc(-32000, "KEY_DELETE_FAILED"))?;
        } else if !p.api_key_env.is_empty() && !shared_provider_key(&p.api_key_env, &decision_prefix, other_refs) {
            harness_providers::catalog::delete_user_key(&p.api_key_env)
                .map_err(|_| Error::rpc(-32000, "KEY_DELETE_FAILED"))?;
        }
        let key = format!("provider_deleted:{id}");
        let auth_key = format!("provider_auth:{id}");
        self.store().ok_or_else(Error::internal)?.write_with(move |tx, _| {
            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,'true')", [key])?;
            tx.execute("DELETE FROM meta WHERE key=?1", [auth_key])?;
            Ok(())
        })?;
        // The database tombstone has committed even if the following file rename fails.
        self.revoke_provider_keeper(id);
        std::fs::rename(&tmp, &path).map_err(|_| Error::internal())?;
        specs.remove(id);
        self.catalog.mirror_discovery(&specs);
        save.by_id.remove(id);
        self.catalog.states.lock().unwrap().remove(id);
        self.catalog.auth_failures.lock().unwrap().remove(id);
        Ok(())
    }

    /// 原生适配器发送图片要用 Store 取图 / Native adapters resolve image blobs from the store.
    fn image_resolver(&self) -> Option<Arc<dyn harness_providers::ImageResolver>> {
        self.store().map(|s| {
            Arc::new(crate::image_resolver::StoreImageResolver(s)) as Arc<dyn harness_providers::ImageResolver>
        })
    }

    pub fn configure_catalog(&self, path: PathBuf, mut specs: Vec<ProviderConfig>) {
        specs.retain(|p| p.id != "chatgpt");
        specs.push(ProviderConfig {
            id: "chatgpt".into(),
            kind: "chatgpt".into(),
            base_url: harness_providers::chatgpt::native::BASE_URL.into(),
            api_key_env: String::new(),
            models: vec![],
            ..Default::default()
        });
        let mut save = self.catalog.save_lock.lock().unwrap();
        save.by_id.clear();
        for p in &specs {
            save.advance(&p.id);
        }
        *self.catalog.path.lock().unwrap() = Some(path);
        // The CLI has already registered environment-backed adapters. Restore direct
        // ones before asynchronous discovery so initial turns need not wait for it.
        for p in specs.iter().filter(|p| direct(p)) {
            let key = self.catalog.key(p);
            self.register(ProviderEntry {
                id: p.id.clone(),
                kind: p.kind.clone(),
                base_url: p.base_url.clone(),
                models: p.with_custom_models(&p.models),
                has_key: key.is_some(),
                provider: key.and_then(|key| assemble_with_images(p, key, self.image_resolver())),
            });
        }
        let mut current = self.catalog.specs.lock().unwrap();
        *current = specs.into_iter().map(|p| (p.id.clone(), p)).collect();
        self.catalog.mirror_discovery(&current);
        self.catalog.states.lock().unwrap().clear();
    }
    pub(crate) fn runtime_model_ids(
        &self,
        id: &str,
        kind: &str,
        configured: &[String],
        discovered: &[String],
    ) -> Vec<String> {
        // Configured and already-used models survive incomplete discovery for every provider.
        let discovery_off = self.catalog.discovery_off.lock().unwrap().contains(id);
        let mut ids: std::collections::BTreeSet<String> = configured.iter().chain(discovered).cloned().collect();
        if let Some(store) = self.store().filter(|_| !discovery_off) {
            if let Ok(saved)=store.read_with(|c|{
                let mut q=c.prepare("SELECT model_id FROM session WHERE backend_id=?1 UNION SELECT substr(json_extract(settings_json,'$.explicit_model'),length(?1)+2) FROM session WHERE substr(json_extract(settings_json,'$.explicit_model'),1,length(?1)+1)=?1||'/' UNION SELECT primary_model_id FROM tier_binding WHERE primary_provider_id=?1 UNION SELECT fallback_model_id FROM tier_binding WHERE fallback_provider_id=?1")?;
                let rows=q.query_map([id],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;Ok(rows)
            }) {ids.extend(saved.into_iter().filter(|s|!s.is_empty() && !foreign_saved_model(kind,s)));}
        }
        ids.into_iter().collect()
    }

    #[cfg(test)]
    pub(crate) fn set_test_availability(&self, id: &str, available: bool) {
        self.catalog.states.lock().unwrap().insert(id.into(), json!({"available":available}));
    }

    pub(crate) fn thinking_capability(&self, provider: &str, model: &str) -> Option<Value> {
        self.catalog.states.lock().ok()?.get(provider)?.get("thinking_capabilities")?.get(model).cloned()
    }
    /// Whether this id is configured at all, working or not.
    pub(crate) fn provider_exists(&self, id: &str) -> bool {
        self.catalog.specs.lock().unwrap().contains_key(id) || self.get_provider(id).is_some()
    }
    /// True only for a confirmed outage; an inconclusive (transient) check is not one. A provider
    /// nobody configured never answers either: a tier may still name one that was deleted.
    pub fn catalog_definitely_unavailable(&self, id: &str) -> bool {
        let verdict =
            self.catalog.states.lock().unwrap().get(id).map(|v| v["available"] == false && v["transient"] != true);
        verdict.unwrap_or_else(|| !self.provider_exists(id))
    }
    pub fn catalog_available(&self, id: &str) -> Option<bool> {
        self.catalog.states.lock().unwrap().get(id).and_then(|v| v["available"].as_bool())
    }
    pub fn catalog_list(&self) -> Value {
        let specs = self.catalog.specs.lock().unwrap();
        let states = self.catalog.states.lock().unwrap();
        let initial = self.catalog.initial_checks.lock().unwrap();
        let mut items: Vec<_> = specs
            .values()
            .filter(|p| p.id != "chatgpt")
            .chain(specs.values().filter(|p| p.id == "chatgpt"))
            .map(|p| {
                states.get(&p.id).cloned().unwrap_or_else(|| {
                    // Keep older clients' Boolean field, but never publish a false
                    // catalog verdict to the route selector before a check completes.
                    let checking = initial
                        .as_ref()
                        .is_none_or(|checks| checks.get(&p.id).is_some_and(|done| done.has_changed().is_ok()));
                    json!({
                        "provider_id": p.id, "kind": p.kind, "base_url": p.base_url,
                        "api_key_env": p.api_key_env, "models": p.models,
                        "key_source": if direct(p) { Some("direct") } else if native(p) { Some("env") } else { None },
                        "key_set": self.get_provider(&p.id).is_some_and(|entry| entry.has_key),
                        "available": false, "connectivity": "unchecked",
                        "conversation_status": if checking { "checking" } else { "unknown" },
                        "reason": if checking { "检测中 / Checking" } else { "尚未确认 / Unconfirmed" },
                        "checked_at_ms": null, "models_source": "fallback",
                        "models_supplemental": p.models.iter().filter(|id|
                            p.kind.starts_with("claude") &&
                            harness_providers::catalog::CLAUDE_KNOWN_AVAILABLE.contains(&id.as_str())
                        ).collect::<Vec<_>>()
                    })
                })
            })
            .collect();
        // The catalog can be reachable before SDK startup finishes. Publish
        // only a tri-state verdict, never raw diagnostic strings from the SDK.
        for item in &mut items {
            if item["kind"].as_str().is_some_and(|k| k.starts_with("claude")) {
                item["claude_self_check"] = json!(match self.claude_bridge() {
                    Some(bridge) => bridge.cached_self_check().map(|report| report.available),
                    None => Some(false),
                });
            }
        }
        json!({"items": items})
    }

    /// Start cold-launch probes once, without making the listener depend on
    /// their completion. Waiters share completion, never start another probe.
    pub fn start_initial_provider_checks(self: &Arc<Self>) {
        let specs = self.catalog.specs.lock().unwrap();
        let mut initial = self.catalog.initial_checks.lock().unwrap();
        if initial.is_some() {
            return;
        }
        self.prime_chatgpt_route();
        self.watch_chatgpt_rotations();
        let claude_done =
            specs.values().any(|p| p.kind.starts_with("claude")).then(|| self.claude_bridge()).flatten().map(
                |bridge| {
                    let (done, completion) = watch::channel(());
                    tokio::spawn(async move {
                        let _done = done;
                        match tokio::time::timeout(INITIAL_CHECK_LIMIT, bridge.startup_self_check()).await {
                            Ok(report) => log_claude_self_check(report),
                            Err(_) => eprintln!("Warning: Claude startup self-check did not finish in time"),
                        }
                    });
                    completion
                },
            );
        let mut checks = BTreeMap::new();
        for p in specs.values() {
            let (done, completion) = watch::channel(());
            let registry = Arc::clone(self);
            let id = p.id.clone();
            checks.insert(id.clone(), completion);
            let self_check = claude_done.clone().filter(|_| p.kind.starts_with("claude"));
            tokio::spawn(async move {
                let _done = done;
                let work = async {
                    let _ = registry.check_provider(&id).await;
                    if let Some(mut self_check) = self_check {
                        let _ = self_check.changed().await;
                    }
                };
                let _ = tokio::time::timeout(INITIAL_CHECK_LIMIT, work).await;
            });
        }
        *initial = Some(checks);
    }

    pub(crate) fn initial_provider_check(&self, id: &str) -> Option<watch::Receiver<()>> {
        let checks = self.catalog.initial_checks.lock().unwrap();
        let done = checks.as_ref()?.get(id)?;
        done.has_changed().ok().map(|_| done.clone())
    }

    pub(crate) fn initial_catalog_discovery_started(&self) -> bool {
        self.catalog.initial_checks.lock().unwrap().is_some()
    }
    // Caller holds save_lock from generation validation through publication.
    fn persist_provider_models_locked(&self, id: &str, models: &[String]) -> Result<()> {
        let mut specs = self.catalog.specs.lock().unwrap();
        let mut next = specs.clone();
        next.get_mut(id).ok_or_else(Error::not_found)?.models = models.to_vec();
        let path = self.catalog.path.lock().unwrap().clone();
        if let Some(path) = path.filter(|p| p.is_file()) {
            let mut value: Value = serde_json::from_slice(&std::fs::read(&path).map_err(|_| Error::internal())?)?;
            value["providers"] = json!(next.values().filter(|p| p.id != "chatgpt").collect::<Vec<_>>());
            let tmp = path.with_extension("json.provider-models-tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&value)?).map_err(|_| Error::internal())?;
            std::fs::rename(&tmp, &path).map_err(|_| Error::internal())?;
        }
        *specs = next;
        self.catalog.mirror_discovery(&specs);
        Ok(())
    }

    pub(crate) async fn refresh_claude_catalog(&self) {
        let ids: Vec<_> = self
            .catalog
            .specs
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.kind.starts_with("claude"))
            .map(|p| p.id.clone())
            .collect();
        for id in ids {
            let _ = self.check_provider(&id).await;
        }
    }

    pub async fn check_provider(&self, id: &str) -> Result<Value> {
        self.check_provider_inner(id, false).await
    }

    async fn check_provider_inner(&self, id: &str, recheck: bool) -> Result<Value> {
        let (mut p, generation, direct_key) = {
            let save = self.catalog.save_lock.lock().unwrap();
            let p = self.catalog.specs.lock().unwrap().get(id).cloned().ok_or_else(Error::not_found)?;
            let key = if direct(&p) { self.catalog.key(&p) } else { None };
            (p, save.by_id.get(id).copied().ok_or_else(Error::not_found)?, key)
        };
        if p.kind == "chatgpt" {
            return Ok(self.check_chatgpt().await);
        }
        let channel = self.claude_bridge().map(|bridge| bridge.channel()).unwrap_or_default();
        let key = direct_key.or_else(|| user_key(&p.api_key_env));
        let mut state = inspect_with_key(&p, self.clock.as_ref(), recheck, channel, key.clone()).await;
        let mut save = self.catalog.save_lock.lock().unwrap();
        if save.by_id.get(id) != Some(&generation) {
            return self.catalog.state_of(id).ok_or_else(|| Error::rpc(-32000, "PROVIDER_CONFIG_CHANGED"));
        }
        if p.kind.starts_with("claude") && self.claude_bridge().is_some_and(|bridge| bridge.channel() != channel) {
            return Ok(state);
        }
        let fingerprint = key.as_ref().map(|k| blake3::hash(k.as_bytes()).to_hex().to_string()).unwrap_or_default();
        let failure = if signs_in(&p) {
            None
        } else {
            self.catalog.auth_failures.lock().unwrap().get(id).cloned().or_else(|| {
                self.store().and_then(|s| {
                    s.read_with(|c| {
                        let mut q = c.prepare("SELECT value_json FROM meta WHERE key=?1")?;
                        let mut rows = q.query([format!("provider_auth:{id}")])?;
                        Ok(if let Some(r) = rows.next()? { Some(r.get::<_, String>(0)?) } else { None })
                    })
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::from_str(&v).ok())
                })
            })
        };
        if let Some(failure) = failure.filter(|v| v["fingerprint"].as_str() == Some(fingerprint.as_str())) {
            state["available"] = json!(false);
            state["conversation_status"] = json!("auth_invalid");
            state["reason"] = failure["reason"].clone();
            state["last_error"] = failure["detail"].clone();
        }
        let discovered: Vec<String> = serde_json::from_value(state["models"].clone()).unwrap_or_default();
        if recheck
            && p.kind == "agy"
            && state["models_error"].is_null()
            && !discovered.is_empty()
            && discovered != p.models
        {
            self.persist_provider_models_locked(id, &discovered)?;
            save.advance(id);
            p.models = discovered.clone();
        }
        let mut entry = self.get_provider(id).unwrap_or(ProviderEntry {
            id: p.id.clone(),
            kind: p.kind.clone(),
            base_url: p.base_url.clone(),
            models: p.models.clone(),
            has_key: false,
            provider: None,
        });
        // Keep the registry metadata and the assembled adapter on the same protocol.
        // In particular provider.save may change the kind of an existing API provider.
        entry.kind = p.kind.clone();
        entry.base_url = p.base_url.clone();
        // Runtime picker = discovered ∪ configured ∪ manual custom_models; custom ids are never refreshed away.
        entry.models = self.runtime_model_ids(&entry.id, &entry.kind, &p.with_custom_models(&p.models), &discovered);
        entry.has_key = state["key_set"] == true;
        entry.provider = key.and_then(|key| assemble_with_images(&p, key, self.image_resolver()));
        self.register(entry);
        let mut state = state;
        if state["transient"] == true {
            // Inconclusive check (e.g. timeout): never replace a known-good state with available=false.
            if let Some(prev) = self.catalog.state_of(id).filter(|v| v["available"] == true) {
                state = prev;
            }
        }
        self.catalog.states.lock().unwrap().insert(id.into(), state.clone());
        Ok(state)
    }
    pub async fn recheck_provider(&self, id: &str) -> Result<Value> {
        self.catalog.auth_failures.lock().unwrap().remove(id);
        if let Some(store) = self.store() {
            let key = format!("provider_auth:{id}");
            store.write_with(move |tx, _| {
                tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
                Ok(())
            })?;
        }
        self.check_provider_inner(id, true).await
    }
    pub async fn check_all(self: &Arc<Self>) {
        let ids: Vec<_> = self.catalog.specs.lock().unwrap().keys().cloned().collect();
        let jobs = ids
            .into_iter()
            .map(|id| {
                let registry = Arc::clone(self);
                tokio::spawn(async move { registry.check_provider(&id).await })
            })
            .collect::<Vec<_>>();
        for job in jobs {
            let _ = job.await;
        }
    }
    pub async fn provider_save(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        // api_key is write-only: never part of ProviderConfig or a serialized response.
        let mut p: ProviderConfig = serde_json::from_value(params["provider"].clone()).map_err(|_| Error::invalid())?;
        let supplied = match params["provider"].get("api_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) if s.trim().bytes().all(|b| b.is_ascii_graphic()) => Some(s.trim()),
            _ => return Err(Error::invalid()),
        };
        if supplied.is_some() {
            p.api_key_env.clear();
        }
        if p.id == "chatgpt"
            || p.id.is_empty()
            || p.id.len() > 80
            || !p.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            || !native(&p)
            || !p.api_key_env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            || !(p.base_url.starts_with("http://") || p.base_url.starts_with("https://"))
            || p.base_url.contains('@')
            || p.base_url.contains('?')
            || p.base_url.contains('#')
        {
            return Err(Error::invalid());
        }
        if !p.discover_models && p.custom_models.is_empty() && p.models.is_empty() {
            return Err(Error::rpc(
                -32602,
                "已关闭自动获取模型列表，请至少手动添加一个模型 ID，否则该渠道没有可用模型",
            ));
        }
        if p.custom_models.len() > 200 || p.model_extra_body.len() > 200 || !p.validate_custom() {
            return Err(Error::rpc(-32602, "自定义模型 ID 或请求参数无效：参数必须是 JSON 对象，且不能含 model/messages/input/tools/stream/stream_options/tool_choice 等受保护键"));
        }
        {
            let mut save = self.catalog.save_lock.lock().unwrap();
            let path = self.catalog.path.lock().unwrap().clone().ok_or_else(Error::internal)?;
            let mut value: Value = if path.is_file() {
                serde_json::from_str(&std::fs::read_to_string(&path).map_err(|_| Error::internal())?)?
            } else {
                json!({"schema_version":17})
            };
            let mut providers = self.catalog.specs.lock().unwrap().clone();
            if providers
                .get(&p.id)
                .is_some_and(|v| v.kind == "chatgpt" || v.kind == "agy" || v.kind.starts_with("claude"))
            {
                return Err(Error::invalid());
            }
            let old = providers.get(&p.id);
            let was_direct = old.is_some_and(direct);
            let credential = if direct(&p) || was_direct {
                let slot = ProviderKeySlot::new(&path, &p.id).map_err(keyring_error)?;
                let previous = slot.load().map_err(keyring_error)?;
                if direct(&p) && supplied.is_none() {
                    if !was_direct || previous.is_none() {
                        return Err(Error::rpc(-32602, "请填写密钥或环境变量名"));
                    }
                    if old.is_some_and(|old| !old.same_origin(&p)) {
                        return Err(Error::rpc(-32602, "更换供应商主机或端口时请重新填写密钥"));
                    }
                    None // Blank on edit: do not rotate or rewrite the credential.
                } else {
                    Some((slot, previous))
                }
            } else {
                None
            };
            providers.insert(p.id.clone(), p.clone());
            value["providers"] = json!(providers.values().filter(|p| p.id != "chatgpt").collect::<Vec<_>>());
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|_| Error::internal())?;
            }
            let tmp = path.with_extension("json.provider-save-tmp");
            std::fs::write(&tmp, serde_json::to_string_pretty(&value)?).map_err(|_| Error::internal())?;
            if let Some((slot, _)) = &credential {
                slot.update(supplied).map_err(keyring_error)?;
            }
            if std::fs::rename(&tmp, &path).is_err() {
                if let Some((slot, previous)) = credential {
                    slot.update(previous.as_deref()).map_err(keyring_error)?;
                }
                return Err(Error::internal());
            }
            // Don't replay the previous route while discovery is in flight. Even
            // saving the same key reference can replace its freshly loaded value.
            self.revoke_provider_keeper(&p.id);
            {
                let mut specs = self.catalog.specs.lock().unwrap();
                *specs = providers;
                self.catalog.mirror_discovery(&specs);
                self.catalog.states.lock().unwrap().remove(&p.id);
                save.advance(&p.id);
            }
            if let Some(store) = self.store() {
                let key = format!("provider_deleted:{}", p.id);
                store.write_with(move |tx, _| {
                    tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
                    Ok(())
                })?;
            }
        }
        // 添加后立即检测与拉取，不等待首条消息失败 / Check and discover immediately, before the first message.
        self.check_provider(&p.id).await
    }
}

/// 已注册的密钥来源（弱引用）：脱敏用，makefun_deliver 从这里取供应商 key。
/// Registered secret sources (weak): used for redaction by makefun_deliver.
static SECRET_SOURCES: Mutex<
    Vec<(std::sync::Weak<Catalog>, std::sync::Weak<harness_providers::decision::DecisionBackend>)>,
> = Mutex::new(Vec::new());

pub(crate) fn register_secret_source(
    catalog: &Arc<Catalog>,
    decision: &Arc<harness_providers::decision::DecisionBackend>,
) {
    if let Ok(mut v) = SECRET_SOURCES.lock() {
        v.retain(|(c, _)| c.strong_count() > 0);
        v.push((Arc::downgrade(catalog), Arc::downgrade(decision)));
    }
}

/// Minar 已知的全部密钥值：供应商配置（直存或环境引用）、决策 key 槽、进程里名字带 KEY/TOKEN/SECRET 的变量。
/// Every secret value Minar knows: provider keys (stored or env-referenced), decision key slots, and key-like process env vars.
pub(crate) fn known_secrets() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let sources: Vec<_> = SECRET_SOURCES
        .lock()
        .map(|v| v.iter().filter_map(|(c, d)| Some((c.upgrade()?, d.upgrade()))).collect())
        .unwrap_or_default();
    for (catalog, decision) in sources {
        let specs: Vec<ProviderConfig> =
            catalog.specs.lock().map(|s| s.values().cloned().collect()).unwrap_or_default();
        out.extend(specs.iter().filter_map(|p| catalog.key(p)));
        if let Some(d) = decision {
            let prefix = d.stored_config().api_key_env;
            let prefix = if prefix.is_empty() { "GEMINI_API_KEY".to_owned() } else { prefix };
            out.extend(harness_providers::catalog::user_key_names(&prefix).iter().filter_map(|n| user_key(n)));
        }
    }
    for (name, value) in std::env::vars() {
        let n = name.to_ascii_uppercase();
        if n.contains("API_KEY") || n.contains("TOKEN") || n.contains("SECRET") || n.ends_with("_KEY") {
            out.push(value);
        }
    }
    out.retain(|s| !s.trim().is_empty());
    out.sort();
    out.dedup();
    out
}

impl Catalog {
    fn mirror_discovery(&self, specs: &BTreeMap<String, ProviderConfig>) {
        *self.discovery_off.lock().unwrap() =
            specs.values().filter(|p| !p.discover_models).map(|p| p.id.clone()).collect();
    }
    fn key(&self, p: &ProviderConfig) -> Option<String> {
        if direct(p) {
            let path = self.path.lock().ok()?.clone()?;
            ProviderKeySlot::new(&path, &p.id).ok()?.load().ok().flatten()
        } else {
            user_key(&p.api_key_env)
        }
    }
    pub(crate) fn state_of(&self, id: &str) -> Option<Value> {
        self.states.lock().ok()?.get(id).cloned()
    }
    #[cfg(test)]
    pub(crate) fn set_test_state(&self, id: &str, state: Value) {
        self.states.lock().unwrap().insert(id.into(), state);
    }
    pub(crate) fn set_chatgpt_state(&self, state: Value) {
        self.states.lock().unwrap().insert("chatgpt".into(), state);
    }
    pub(crate) fn fingerprint(&self, id: &str) -> String {
        if id == "chatgpt" {
            return String::new();
        }
        let spec = self.specs.lock().unwrap().get(id).cloned();
        spec.and_then(|p| self.key(&p)).map(|key| blake3::hash(key.as_bytes()).to_hex().to_string()).unwrap_or_default()
    }
    // 仅实际回合更新对话权限，不额外消耗对话额度 / Only real turns update chat authorization; no probe conversations.
    pub(crate) fn observe(
        &self,
        id: &str,
        fingerprint: &str,
        result: &std::result::Result<harness_types::ModelEvent, harness_types::ProviderError>,
        store: Option<&harness_store::Store>,
        dispatcher: &crate::replay::Dispatcher,
        session: &str,
    ) {
        if let Err(harness_types::ProviderError::AuthRequired { message }) = result {
            if self.fingerprint(id) != fingerprint {
                return;
            }
            let p = self.specs.lock().unwrap().get(id).cloned();
            let Some(p) = p else {
                return;
            };
            // A subscription request is bound to one account, which may no
            // longer even be selected. Its failure must not disable the pool
            // or create a sticky API-key failure with an empty fingerprint:
            // no new sign-in would ever clear that one.
            if signs_in(&p) {
                let notice = if p.kind == "chatgpt" {
                    "本次请求使用的 ChatGPT 账号需要重新登录，请在账号列表中检查。未切换账号重试。".to_owned()
                } else {
                    format!("{} 登录已失效，请重新登录后再试：{}", p.id, message.chars().take(600).collect::<String>())
                };
                crate::runtime_bridge::append_observed_event(
                    dispatcher,
                    session,
                    "provider.warning",
                    None,
                    json!({"code":"PROVIDER_AUTH_INVALID","provider_id":id,"message":notice}),
                    None,
                    crate::auth::now_ms(),
                );
                return;
            }
            let key = self.key(&p).unwrap_or_default();
            let detail: String = if key.is_empty() { message.clone() } else { message.replace(&key, "[REDACTED]") }
                .chars()
                .take(600)
                .collect();
            let reason = if direct(&p) {
                format!("不可用：{} 密钥无效或过期，请编辑供应商并替换密钥后重新检测", p.id)
            } else if p.base_url.contains("commandcode.ai") {
                format!("不可用：{} 密钥已过期，请到 commandcode 控制台重新生成密钥，更新导入源并运行 node scripts/import-w16d-keys.mjs --only command 后点重新检测 / Invalid or expired key: regenerate in commandcode, update import source, run the importer, then recheck",p.id)
            } else {
                format!("不可用：{} 密钥无效或过期，请到供应商控制台重新生成密钥，更新用户级环境变量后点重新检测 / Invalid or expired key: regenerate it, update the user environment variable and recheck",p.id)
            };
            let failure = json!({"fingerprint":fingerprint,"reason":reason,"detail":detail});
            self.auth_failures.lock().unwrap().insert(id.into(), failure.clone());
            if let Some(state) = self.states.lock().unwrap().get_mut(id) {
                state["available"] = json!(false);
                state["conversation_status"] = json!("auth_invalid");
                state["reason"] = json!(reason);
                state["last_error"] = json!(detail);
            }
            if let Some(store) = store {
                let k = format!("provider_auth:{id}");
                let v = failure.to_string();
                let _=store.write_with(move|tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(k,v))?;Ok(())});
            }
            crate::runtime_bridge::append_observed_event(
                dispatcher,
                session,
                "provider.warning",
                None,
                json!({"code":"PROVIDER_AUTH_INVALID","provider_id":id,"message":reason}),
                None,
                crate::auth::now_ms(),
            );
        } else if matches!(result, Ok(harness_types::ModelEvent::Finished { .. })) {
            if let Some(state) = self.states.lock().unwrap().get_mut(id) {
                if state["conversation_status"] != "auth_invalid" {
                    state["conversation_status"] = json!("ready");
                    state["reason"] = json!("可连通，真实对话已验证 / Reachable; actual conversation verified");
                }
            }
        }
    }
}

pub(crate) struct HealthStream {
    pub inner: harness_providers::ModelStream,
    pub catalog: Arc<Catalog>,
    pub provider_id: String,
    pub fingerprint: String,
    pub store: Option<harness_store::Store>,
    pub dispatcher: crate::replay::Dispatcher,
    pub session_id: String,
}
impl futures_util::Stream for HealthStream {
    type Item = std::result::Result<harness_types::ModelEvent, harness_types::ProviderError>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        if let std::task::Poll::Ready(Some(item)) = &result {
            self.catalog.observe(
                &self.provider_id,
                &self.fingerprint,
                item,
                self.store.as_ref(),
                &self.dispatcher,
                &self.session_id,
            );
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_provider_key_respects_platform_and_decision_slots() {
        let shared = |name: &str| shared_provider_key(name, "DECISION_KEY", ["OTHER_KEY"].into_iter());
        for name in ["OTHER_KEY", "DECISION_KEY", "DECISION_KEY_2", "DECISION_KEY_32"] {
            assert!(shared(name), "{name}");
            assert_eq!(shared(&name.to_ascii_lowercase()), cfg!(windows), "{name}");
        }
        for name in ["DECISION_KEY_1", "DECISION_KEY_33", "DECISION_KEY_02", "OTHER_KEY_2"] {
            assert!(!shared(name), "{name}");
        }
        assert!(shared_provider_key("GEMINI_API_KEY_2", "", std::iter::empty()));
    }
    use harness_providers::catalog::{merge_agy_models, parse_agy_models_output};

    #[test]
    fn transient_check_failure_is_not_a_definite_outage() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        registry.catalog.set_test_state("agy", json!({"available":false,"transient":true,"reason":"AGY 版本检测超时"}));
        assert_eq!(registry.catalog_available("agy"), Some(false));
        assert!(!registry.catalog_definitely_unavailable("agy"));
        registry.catalog.set_test_state("agy", json!({"available":false,"reason":"AGY 登录凭证不存在"}));
        assert!(registry.catalog_definitely_unavailable("agy"));
        registry.catalog.set_test_state("agy", json!({"available":true}));
        assert!(!registry.catalog_definitely_unavailable("agy"));
    }

    #[test]
    fn a_provider_nobody_configured_is_a_definite_outage() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap());
        let configured =
            ProviderConfig { id: "configured".into(), kind: "chat_completions".into(), ..Default::default() };
        registry.configure_catalog(dir.path().join("config.json"), vec![configured]);
        assert!(registry.catalog_definitely_unavailable("deleted"));
        assert!(!registry.catalog_definitely_unavailable("configured"), "nobody has checked it yet");
    }

    #[tokio::test]
    async fn account_bound_auth_failure_never_invalidates_entire_subscription_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let dispatcher = crate::replay::Dispatcher::new(store.clone()).unwrap();
        let registry = ProviderRegistry::new(dispatcher.clone());
        registry.configure_catalog(dir.path().join("fixture.json"), vec![]);
        let catalog = &registry.catalog;
        let state = json!({"provider_id":"chatgpt","available":true,"models":["current"]});
        catalog.set_chatgpt_state(state.clone());
        catalog.observe(
            "chatgpt",
            "",
            &Err(harness_types::ProviderError::AuthRequired { message: "a previously bound account expired".into() }),
            Some(&store),
            &dispatcher,
            "fixture",
        );
        assert_eq!(catalog.state_of("chatgpt"), Some(state));
        assert!(catalog.auth_failures.lock().unwrap().is_empty());
        assert_eq!(
            store
                .read_with(|db| Ok(db.query_row(
                    "SELECT COUNT(*) FROM meta WHERE key='provider_auth:chatgpt'",
                    [],
                    |row| row.get::<_, i64>(0)
                )?))
                .unwrap(),
            0
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_detection_cannot_publish_a_previous_provider_generation() {
        use axum::{routing::get, Json, Router};
        use std::time::Duration;
        use tokio::sync::Notify;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
        let device = Device {
            id: "fixture".into(),
            label: "fixture".into(),
            scopes: vec![harness_types::DeviceScope::Manage],
            auth_revision: 1,
            created_at_ms: 1,
            expires_at_ms: None,
            revoked_at_ms: None,
        };
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (started_server, release_server) = (started.clone(), release.clone());
        let old_endpoint = Router::new().route(
            "/v1/models",
            get(move || async move {
                started_server.notify_one();
                release_server.notified().await;
                Json(json!({"data":[{"id":"old-model"}]}))
            }),
        );
        let new_endpoint = Router::new().route(
            "/v1/models",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers["x-api-key"], "catalog-race-fixture-key");
                Json(json!({"data":[{"id":"new-model"}]}))
            }),
        );
        let mut servers = Vec::new();
        let mut urls = Vec::new();
        for router in [old_endpoint, new_endpoint] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            urls.push(format!("http://{}", listener.local_addr().unwrap()));
            servers.push(tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }));
        }
        let key = "HARNESS_FIXTURE_GENERATION_RACE_KEY";
        std::env::set_var(key, "catalog-race-fixture-key");
        let mut spec = ProviderConfig {
            id: "example".into(),
            kind: "responses".into(),
            base_url: urls[0].clone(),
            api_key_env: key.into(),
            models: vec![],
            ..Default::default()
        };
        registry.configure_catalog(path.clone(), vec![spec.clone()]);
        let pending = tokio::spawn({
            let registry = registry.clone();
            async move { registry.recheck_provider("example").await }
        });
        tokio::time::timeout(Duration::from_secs(10), started.notified()).await.unwrap();
        spec.base_url = urls[1].clone();
        spec.kind = "anthropic".into();
        let saved = registry.provider_save(&device, json!({"provider":spec})).await.unwrap();
        assert_eq!(saved["models"], json!(["new-model"]));
        let adapter = registry.get_provider("example").unwrap().provider.unwrap();
        release.notify_one();
        assert_eq!(pending.await.unwrap().unwrap(), saved);
        let live = registry.get_provider("example").unwrap();
        assert_eq!(live.base_url, urls[1]);
        assert_eq!(live.kind, "anthropic");
        assert!(Arc::ptr_eq(&live.provider.unwrap(), &adapter));
        assert_eq!(registry.catalog_list()["items"][0]["models"], json!(["new-model"]));
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["providers"][0]["base_url"], urls[1]);
        assert_eq!(saved["providers"][0]["kind"], "anthropic");
        std::env::remove_var(key);
        for job in servers {
            job.abort();
            let _ = job.await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn custom_models_and_extra_body_persist_survive_recheck_and_validate() {
        use axum::{routing::get, Json, Router};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
        let device = Device {
            id: "fixture".into(),
            label: "fixture".into(),
            scopes: vec![harness_types::DeviceScope::Manage],
            auth_revision: 1,
            created_at_ms: 1,
            expires_at_ms: None,
            revoked_at_ms: None,
        };
        let app = Router::new().route("/v1/models", get(|| async { Json(json!({"data":[{"id":"api-a"}]})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = "HARNESS_FIXTURE_CUSTOM_MODELS_KEY";
        std::env::set_var(key, "custom-models-fixture-key");
        registry.configure_catalog(path.clone(), vec![]);
        let provider = json!({
            "id":"or","kind":"responses","base_url":url,"api_key_env":key,
            "custom_models":["@preset/dsk","deepseek/deepseek-v4:floor"],
            "extra_body":{"provider":{"order":["fireworks"],"allow_fallbacks":false}},
            "model_extra_body":{"@preset/dsk":{"service_tier":"flex"}}
        });
        let saved = registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
        let models = |r: &ProviderRegistry| r.get_provider("or").unwrap().models;
        for m in ["api-a", "@preset/dsk", "deepseek/deepseek-v4:floor"] {
            assert!(models(&registry).contains(&m.to_owned()), "{m}");
        }
        assert!(saved["models"].as_array().unwrap().contains(&json!("@preset/dsk")));
        registry.recheck_provider("or").await.unwrap();
        registry.check_provider("or").await.unwrap();
        assert!(models(&registry).contains(&"@preset/dsk".to_owned()));
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["providers"][0]["custom_models"], json!(["@preset/dsk", "deepseek/deepseek-v4:floor"]));
        assert_eq!(file["providers"][0]["extra_body"]["provider"]["order"], json!(["fireworks"]));
        assert_eq!(file["providers"][0]["model_extra_body"]["@preset/dsk"]["service_tier"], "flex");
        // Validation: non-object body, protected key, bad ids.
        for bad in [
            json!({"extra_body":[1]}),
            json!({"extra_body":{"tools":[]}}),
            json!({"model_extra_body":{"m":{"stream":false}}}),
            json!({"custom_models":["a b"]}),
            json!({"custom_models":["x".repeat(201)]}),
            json!({"custom_models":[""]}),
        ] {
            let mut p = provider.clone();
            for (k, v) in bad.as_object().unwrap() {
                p[k] = v.clone();
            }
            assert!(registry.provider_save(&device, json!({"provider":p})).await.is_err(), "{bad}");
        }
        std::env::remove_var(key);
        server.abort();
    }

    #[test]
    fn runtime_model_ids_does_not_take_the_specs_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
        registry.configure_catalog(dir.path().join("config.json"), vec![]);
        // Startup primes the ChatGPT route while holding specs; this must not self-deadlock.
        let _held = registry.catalog.specs.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let r = registry.clone();
        std::thread::spawn(move || {
            let _ = tx.send(r.runtime_model_ids("chatgpt", "chatgpt", &[], &[]));
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok(), "runtime_model_ids blocked on the specs lock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discovery_off_never_requests_models_and_lists_only_custom() {
        use axum::{routing::get, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let registry = Arc::new(ProviderRegistry::new(crate::replay::Dispatcher::new(store).unwrap()));
        let device = Device {
            id: "fixture".into(),
            label: "fixture".into(),
            scopes: vec![harness_types::DeviceScope::Manage],
            auth_revision: 1,
            created_at_ms: 1,
            expires_at_ms: None,
            revoked_at_ms: None,
        };
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let app = Router::new().route(
            "/v1/models",
            get(move || {
                let h = h.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"data":[{"id":"api-a"},{"id":"api-b"}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let key = "HARNESS_FIXTURE_NO_DISCOVER_KEY";
        std::env::set_var(key, "no-discover-fixture-key");
        registry.configure_catalog(path.clone(), vec![]);
        let mut provider =
            json!({"id":"or","kind":"responses","base_url":url,"api_key_env":key,"custom_models":["@preset/dsk"]});
        // Discovery on: api models are listed.
        registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
        assert!(hits.load(Ordering::SeqCst) >= 1);
        let models = |r: &ProviderRegistry| {
            let mut m = r.get_provider("or").unwrap().models;
            m.sort();
            m
        };
        assert_eq!(models(&registry), vec!["@preset/dsk", "api-a", "api-b"]);
        // Turn discovery off: cached models disappear and /models is never hit again.
        provider["discover_models"] = json!(false);
        let before = hits.load(Ordering::SeqCst);
        let saved = registry.provider_save(&device, json!({"provider":provider})).await.unwrap();
        registry.recheck_provider("or").await.unwrap();
        registry.check_provider("or").await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), before);
        assert_eq!(models(&registry), vec!["@preset/dsk"]);
        assert_eq!(saved["models"], json!(["@preset/dsk"]));
        assert_eq!(saved["available"], true);
        assert_eq!(registry.catalog_list()["items"][0]["models"], json!(["@preset/dsk"]));
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["providers"][0]["discover_models"], false);
        // Nothing usable left: rejected.
        provider["custom_models"] = json!([]);
        assert!(registry.provider_save(&device, json!({"provider":provider})).await.is_err());
        std::env::remove_var(key);
        server.abort();
    }

    #[test]
    fn agy_merge_and_persist_updates_config_json_and_preserves_existing_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        let agy = ProviderConfig {
            id: "agy".into(),
            kind: "agy".into(),
            base_url: "agy://cli".into(),
            api_key_env: String::new(),
            models: vec!["gemini-4-hydrogen-low".into(), "gemini-4-argon-low".into()],
            ..Default::default()
        };
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&json!({ "providers": [agy] })).unwrap()).unwrap();

        let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let dispatcher = crate::replay::Dispatcher::new(store).unwrap();
        let registry = ProviderRegistry::new(dispatcher);
        registry.configure_catalog(cfg_path.clone(), vec![agy.clone()]);

        // 1. 假 agy models 输出：仅保留 gemini-4-* 并合并持久化 / Fake agy models output merges & persists gemini-4-* only.
        let fake_output = "gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-argon-medium	Gemini 4 Argon (Medium)
gemini-3.8-flash-high	Gemini 3.8 Flash (High)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
";
        let discovered = parse_agy_models_output(fake_output);
        let merged = merge_agy_models(&agy.models, &discovered);
        {
            let mut save = registry.catalog.save_lock.lock().unwrap();
            registry.persist_provider_models_locked("agy", &merged).unwrap();
            save.advance("agy");
        }

        let saved: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
        let saved_models: Vec<String> = serde_json::from_value(saved["providers"][0]["models"].clone()).unwrap();
        assert!(saved_models.iter().all(|id| !id.starts_with("gemini-4-argon-")));
        assert_eq!(saved_models, vec!["gemini-4-hydrogen-low", "gemini-4-neon-high", "gemini-4-carbon-medium",]);

        // 2. 失败（解析为空）时不调用 persist_provider_models，现有列表不清空 / Failure does not clear existing list.
        let empty = parse_agy_models_output(
            "claude-opus-5-5-low	Claude
",
        );
        assert!(empty.is_empty());
        let after_fail: Value = serde_json::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
        let after_models: Vec<String> = serde_json::from_value(after_fail["providers"][0]["models"].clone()).unwrap();
        assert_eq!(after_models, saved_models);
    }
}

/// A session row can carry a model its backend never served (a misrouted dispatch); the official
/// ChatGPT channel only offers OpenAI models, so such a row must not resurface in the pool.
fn foreign_saved_model(kind: &str, model: &str) -> bool {
    kind == "chatgpt" && model.starts_with("claude-")
}

#[cfg(test)]
#[test]
fn foreign_saved_model_only_drops_claude_on_chatgpt() {
    assert!(foreign_saved_model("chatgpt", "claude-opus-5-5"));
    assert!(!foreign_saved_model("chatgpt", "gpt-6.3-astra"));
    assert!(!foreign_saved_model("responses", "claude-opus-5-5"));
    assert!(!foreign_saved_model("claude-bridge", "claude-opus-5-5"));
}

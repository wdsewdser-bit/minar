//! 供应商管理持久化与运行时检测 / Persistent provider management and runtime health checks.
use crate::{
    auth::Device,
    config_file::ConfigFile,
    runtime_bridge::{ProviderEntry, ProviderRegistry},
    Error, Result,
};
use harness_providers::{
    catalog::{assemble_with_images, inspect_with_key, ProviderConfig},
    key_store::{KeyStoreError, ProviderKeySlot},
    user_env::{self, DeleteKeyError},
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

/// A session row can carry a model its backend never served (a misrouted dispatch); the official
/// ChatGPT channel only offers OpenAI models, so such a row must not resurface in the pool.
fn foreign_saved_model(kind: &str, model: &str) -> bool {
    kind == "chatgpt" && model.starts_with("claude-")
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

/// The providers that the config file lists: all but the built-in ChatGPT login.
fn configurable(specs: &BTreeMap<String, ProviderConfig>) -> impl Iterator<Item = &ProviderConfig> {
    specs.values().filter(|p| p.id != "chatgpt")
}

fn keyring_error(error: KeyStoreError) -> Error {
    eprintln!("[providers] a key is not available: {error}");
    Error::rpc(
        -32000,
        "This computer cannot read or store the key; the log of the server says why. An environment variable works too",
    )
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
        let path = self.catalog.config_path()?;
        let mut config = ConfigFile::read(&path)?;
        config.value["providers"] = json!(configurable(&specs).filter(|p| p.id != id).collect::<Vec<_>>());
        // Remove stored user credentials, not any upstream OAuth account/subscription login.
        // A key still read by another provider or by the decision backend stays.
        let decision_prefix = self.decision.stored_config().api_key_env;
        let other_refs = specs.values().filter(|other| other.id != id).map(|other| other.api_key_env.as_str());
        if direct(&p) {
            ProviderKeySlot::new(&path, id)
                .and_then(|slot| slot.update(None))
                .map_err(|_| Error::rpc(-32000, "KEY_DELETE_FAILED"))?;
        } else if !p.api_key_env.is_empty() && !shared_provider_key(&p.api_key_env, &decision_prefix, other_refs) {
            match user_env::delete_key(&p.api_key_env) {
                // The variable is not ours to delete, and the provider goes without it.
                Ok(()) | Err(DeleteKeyError::Inherited(_)) => {}
                Err(_) => return Err(Error::rpc(-32000, "KEY_DELETE_FAILED")),
            }
        }
        let key = format!("provider_deleted:{id}");
        let auth_key = format!("provider_auth:{id}");
        self.store().ok_or_else(Error::internal)?.write_with(move |tx, _| {
            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,'true')", [key])?;
            tx.execute("DELETE FROM meta WHERE key=?1", [auth_key])?;
            Ok(())
        })?;
        // The database tombstone has committed even if the file cannot be written.
        self.revoke_provider_keeper(id);
        config.save()?;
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
        let mut ids = self.runtime_models(id, kind, configured, self.saved_models().of(id));
        ids.extend(discovered.iter().cloned());
        ids.into_iter().collect()
    }
    /// Configured and already-used models survive incomplete discovery for every provider.
    pub(crate) fn runtime_models<'a>(
        &self,
        id: &str,
        kind: &str,
        configured: &[String],
        saved: impl Iterator<Item = &'a str>,
    ) -> std::collections::BTreeSet<String> {
        let mut ids: std::collections::BTreeSet<String> = configured.iter().cloned().collect();
        if !self.catalog.discovery_off.lock().unwrap().contains(id) {
            ids.extend(saved.filter(|s| !s.is_empty() && !foreign_saved_model(kind, s)).map(str::to_owned));
        }
        ids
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
                        "reason": if checking { "Checking" } else { "Not confirmed yet" },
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
            let mut config = ConfigFile::read(&path)?;
            config.value["providers"] = json!(configurable(&next).collect::<Vec<_>>());
            config.save()?;
        }
        *specs = next;
        self.catalog.mirror_discovery(&specs);
        Ok(())
    }

    pub(crate) async fn refresh_claude_catalog(self: &Arc<Self>) {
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

    pub async fn check_provider(self: &Arc<Self>, id: &str) -> Result<Value> {
        self.check_provider_inner(id, false).await
    }

    async fn check_provider_inner(self: &Arc<Self>, id: &str, recheck: bool) -> Result<Value> {
        let (registry, wanted) = (Arc::clone(self), id.to_owned());
        let (p, generation, key) = crate::blocking(move || {
            let save = registry.catalog.save_lock.lock().unwrap();
            let p = registry.catalog.specs.lock().unwrap().get(&wanted).cloned().ok_or_else(Error::not_found)?;
            let generation = save.by_id.get(&wanted).copied().ok_or_else(Error::not_found)?;
            let key = registry.catalog.key(&p);
            Ok((p, generation, key))
        })
        .await?;
        if p.kind == "chatgpt" {
            return Ok(self.check_chatgpt().await);
        }
        let channel = self.claude_bridge().map(|bridge| bridge.channel()).unwrap_or_default();
        let state = inspect_with_key(&p, self.clock.as_ref(), recheck, channel, key.clone()).await;
        let registry = Arc::clone(self);
        crate::blocking(move || registry.publish_check(Checked { p, generation, key, channel, state, recheck })).await
    }

    /// Makes the result of a check visible, unless the provider was saved meanwhile.
    fn publish_check(&self, checked: Checked) -> Result<Value> {
        let Checked { mut p, generation, key, channel, mut state, recheck } = checked;
        let id = p.id.clone();
        let id = id.as_str();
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
                let stored = self.store()?.read_with(|c| harness_store::meta::get(c, &format!("provider_auth:{id}")));
                stored.ok().flatten()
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
        if state["transient"] == true {
            // Inconclusive check (e.g. timeout): never replace a known-good state with available=false.
            if let Some(prev) = self.catalog.state_of(id).filter(|v| v["available"] == true) {
                state = prev;
            }
        }
        self.catalog.states.lock().unwrap().insert(id.into(), state.clone());
        Ok(state)
    }
    pub async fn recheck_provider(self: &Arc<Self>, id: &str) -> Result<Value> {
        self.catalog.auth_failures.lock().unwrap().remove(id);
        if let Some(store) = self.store() {
            let key = format!("provider_auth:{id}");
            crate::blocking(move || Ok(store.write_with(move |tx, _| harness_store::meta::delete(tx, &key))?)).await?;
        }
        self.check_provider_inner(id, true).await
    }

    pub async fn provider_save(self: &Arc<Self>, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        // api_key is write-only: never part of ProviderConfig or a serialized response.
        let mut p: ProviderConfig = serde_json::from_value(params["provider"].clone()).map_err(|_| Error::invalid())?;
        let supplied = match params["provider"].get("api_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) if s.trim().bytes().all(|b| b.is_ascii_graphic()) => Some(s.trim()),
            _ => return Err(Error::invalid()),
        }
        .map(str::to_owned);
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
                "Models are not listed automatically. Add at least one model ID by hand, otherwise this provider has no model",
            ));
        }
        if p.custom_models.len() > 200 || p.model_extra_body.len() > 200 || !p.validate_custom() {
            return Err(Error::rpc(-32602, "The ID of a custom model or its request parameters are not valid: the parameters must be a JSON object without protected keys such as model/messages/input/tools/stream/stream_options/tool_choice"));
        }
        let (registry, id) = (Arc::clone(self), p.id.clone());
        crate::blocking(move || registry.store_provider(p, supplied)).await?;
        // 添加后立即检测与拉取，不等待首条消息失败 / Check and discover immediately, before the first message.
        self.check_provider(&id).await
    }

    /// Writes a provider into the config file and its key into the keyring of the system.
    fn store_provider(&self, p: ProviderConfig, supplied: Option<String>) -> Result<()> {
        let mut save = self.catalog.save_lock.lock().unwrap();
        let path = self.catalog.config_path()?;
        let mut config = ConfigFile::read(&path)?;
        let mut providers = self.catalog.specs.lock().unwrap().clone();
        let old = providers.get(&p.id);
        if old.is_some_and(|v| v.kind == "chatgpt" || v.kind == "agy" || v.kind.starts_with("claude")) {
            return Err(Error::invalid());
        }
        let was_direct = old.is_some_and(direct);
        let credential = if direct(&p) || was_direct {
            let slot = ProviderKeySlot::new(&path, &p.id).map_err(keyring_error)?;
            let previous = slot.load().map_err(keyring_error)?;
            if direct(&p) && supplied.is_none() {
                if !was_direct || previous.is_none() {
                    return Err(Error::rpc(-32602, "Enter a key or the name of an environment variable"));
                }
                if old.is_some_and(|old| !old.same_origin(&p)) {
                    return Err(Error::rpc(
                        -32602,
                        "Enter the key again when the host or the port of a provider changes",
                    ));
                }
                None // Blank on edit: do not rotate or rewrite the credential.
            } else {
                Some((slot, previous))
            }
        } else {
            None
        };
        providers.insert(p.id.clone(), p.clone());
        config.value["providers"] = json!(configurable(&providers).collect::<Vec<_>>());
        if let Some((slot, _)) = &credential {
            slot.update(supplied.as_deref()).map_err(keyring_error)?;
        }
        if let Err(error) = config.save() {
            if let Some((slot, previous)) = credential {
                slot.update(previous.as_deref()).map_err(keyring_error)?;
            }
            return Err(error);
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
            store.write_with(move |tx, _| harness_store::meta::delete(tx, &key))?;
        }
        Ok(())
    }
}

/// What a check of a provider found, and what it was made with.
struct Checked {
    p: ProviderConfig,
    generation: u64,
    key: Option<String>,
    channel: harness_providers::claude_bridge::ClaudeChannel,
    state: Value,
    recheck: bool,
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
            out.extend(user_env::key_names(&prefix).iter().filter_map(|n| user_env::key(n)));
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
    pub(crate) fn config_path(&self) -> Result<PathBuf> {
        self.path.lock().unwrap().clone().ok_or_else(Error::internal)
    }
    fn mirror_discovery(&self, specs: &BTreeMap<String, ProviderConfig>) {
        *self.discovery_off.lock().unwrap() =
            specs.values().filter(|p| !p.discover_models).map(|p| p.id.clone()).collect();
    }
    fn key(&self, p: &ProviderConfig) -> Option<String> {
        if direct(p) {
            let path = self.path.lock().ok()?.clone()?;
            ProviderKeySlot::new(&path, &p.id).ok()?.load().ok().flatten()
        } else {
            user_env::key(&p.api_key_env)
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
                    "The ChatGPT account of this request must log in again; see the list of accounts. The request was not repeated with another account.".to_owned()
                } else {
                    format!(
                        "The login of {} has expired; log in again and retry: {}",
                        p.id,
                        message.chars().take(600).collect::<String>()
                    )
                };
                crate::runtime_bridge::observe_event(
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
                format!("Not available: the key of {} is not valid or has expired; edit the provider, replace the key and check again", p.id)
            } else {
                format!("Not available: the key of {} is not valid or has expired; create a new one at the provider, update the user environment variable and check again",p.id)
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
            crate::runtime_bridge::observe_event(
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
                    state["reason"] = json!("Reachable; a real conversation has worked");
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
mod tests;

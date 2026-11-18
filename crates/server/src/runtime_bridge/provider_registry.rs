//! Provider registration, discovery, and catalog synchronization.

use super::*;

impl ProviderRegistry {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self {
            chatgpt: Default::default(),
            catalog: Default::default(),
            decision: Default::default(),
            cache_keepalive: Default::default(),
            providers: Mutex::new(BTreeMap::new()),
            dispatcher,
            run_live_states: Arc::new(Mutex::new(HashMap::new())),
            agy_bridge: Mutex::new(None),
            claude_bridge: Mutex::new(None),
            agy_mcp: Arc::new(crate::agy_mcp::AgyMcpServer::new()),
            mcp_host: Arc::new(harness_tools::mcp::McpHost::new()),
            store: Mutex::new(None),
            prefetch_controls: Default::default(),
        }
    }

    pub fn set_agy_bridge(&self, bridge: Arc<AgyBridge>) {
        *self.agy_bridge.lock().expect("agy_bridge") = Some(bridge);
    }

    pub fn agy_bridge(&self) -> Option<Arc<AgyBridge>> {
        self.agy_bridge.lock().expect("agy_bridge").clone()
    }

    pub fn set_claude_bridge(&self, bridge: Arc<ClaudeBridge>) {
        *self.claude_bridge.lock().expect("claude_bridge") = Some(bridge);
    }

    pub fn claude_bridge(&self) -> Option<Arc<ClaudeBridge>> {
        self.claude_bridge.lock().expect("claude_bridge").clone()
    }

    pub fn agy_mcp(&self) -> Arc<crate::agy_mcp::AgyMcpServer> {
        Arc::clone(&self.agy_mcp)
    }

    /// 注入 store（由 RuntimeService 装配），用于持久化后端原生会话引用。
    /// Attach the store so backend-native resume refs can be persisted and restored.
    pub fn set_store(&self, store: Store) {
        let states = store
            .read_with(|c| {
                let raw = c.query_row(
                    "SELECT value_json FROM meta WHERE key='decision_key_state'",
                    [],
                    |r| r.get::<_, String>(0),
                );
                Ok(raw
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default())
            })
            .unwrap_or_default();
        let state_store = store.clone();
        self.decision.set_key_state_store(states,Arc::new(move|states|{
            let value=serde_json::to_string(states).map_err(|_|"key state serialization".to_owned())?;
            state_store.write_with(move|tx,_|{tx.execute("INSERT INTO meta(key,value_json) VALUES ('decision_key_state',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[value])?;Ok(())}).map_err(|_|"key state persistence".to_owned())
        }));
        let keeper = store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT value_json FROM meta WHERE key='cache_keepalive_settings'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .ok())
            })
            .ok()
            .flatten()
            .and_then(|s| {
                serde_json::from_str::<harness_runtime::cache_keepalive::Settings>(&s).ok()
            })
            .filter(|s| s.valid())
            .unwrap_or_default();
        *self
            .cache_keepalive
            .settings
            .lock()
            .expect("cache settings") = keeper;
        let mcp_cfg = crate::mcp_settings::load_mcp_config_from_store(&store);
        *self.store.lock().expect("registry_store") = Some(store);
        self.mcp_host.apply_config_sync(mcp_cfg);
    }

    pub(crate) fn store(&self) -> Option<Store> {
        self.store.lock().expect("registry_store").clone()
    }

    pub fn register(&self, entry: ProviderEntry) {
        let mut map = self.providers.lock().expect("providers");
        map.insert(entry.id.clone(), entry);
    }

    pub fn get_provider(&self, id: &str) -> Option<ProviderEntry> {
        if self.provider_deleted(id) {
            return None;
        }
        self.providers.lock().expect("providers").get(id).cloned()
    }

    pub fn list_entries(&self) -> Vec<ProviderEntry> {
        self.providers
            .lock()
            .expect("providers")
            .values()
            .filter(|entry| !self.provider_deleted(&entry.id))
            .cloned()
            .collect()
    }

    pub(crate) fn all_available_models(&self) -> Vec<ModelPoolItem> {
        let map = self.providers.lock().expect("providers").clone();
        let mut items = Vec::new();
        for entry in map.values() {
            let caps = if let Some(p) = entry.provider.as_ref() {
                p.capabilities()
            } else if entry.kind == "claude-bridge" || entry.kind == "claude" {
                self.claude_bridge()
                    .map(|cb| cb.capabilities())
                    .unwrap_or_else(RequestCapabilities::claude_subscription)
            } else if entry.kind == "agy" {
                RequestCapabilities::agy_cli()
            } else {
                RequestCapabilities::default()
            };
            let models: std::collections::BTreeSet<String> = entry
                .models
                .iter()
                .map(|m| {
                    if entry.kind == "agy" {
                        m.rsplit_once('-')
                            .filter(|(_, s)| {
                                matches!(*s, "off" | "low" | "medium" | "high" | "xhigh")
                            })
                            .map(|(b, _)| b)
                            .unwrap_or(m)
                            .to_owned()
                    } else {
                        m.clone()
                    }
                })
                .collect();
            let runtime_models =
                self.runtime_model_ids(&entry.id, &entry.kind, &entry.models, &entry.models);
            let models: std::collections::BTreeSet<String> =
                models.into_iter().chain(runtime_models).collect();
            for m in &models {
                items.push(ModelPoolItem {
                    provider_id: ProviderId::new(&entry.id),
                    model_id: m.clone(),
                    alias: format!("{}/{}", entry.id, m),
                    default_thinking: ThinkingLevel::Medium,
                    supports_vision: caps.supports_vision,
                    context_window: if entry.kind == "agy" {
                        self.agy_bridge()
                            .map(|b| b.context_window(m))
                            .unwrap_or_else(|| {
                                harness_providers::agy_bridge::model_context_window(m)
                            })
                    } else {
                        128_000
                    },
                    max_output_tokens: 8_192,
                });
            }
        }
        items
    }

    pub fn take_message_id(&self, run_id: &str) -> Option<(String, bool, String)> {
        self.run_live_states
            .lock()
            .expect("run_live")
            .remove(run_id)
            .map(|st| {
                let g = st.lock().expect("live_state");
                (g.message_id.clone(), g.run_started_emitted, g.text.clone())
            })
    }
}

impl RuntimeService {
    pub fn provider_list(&self) -> Value {
        if !self.registry.catalog_list()["items"]
            .as_array()
            .is_none_or(|v| v.is_empty())
        {
            let mut v = self.registry.catalog_list();
            for p in v["items"].as_array_mut().into_iter().flatten() {
                p["provider_class"] = json!(crate::usage::provider_class(
                    p["kind"].as_str().unwrap_or("")
                ));
            }
            return v;
        }
        let items: Vec<Value> = self
            .registry
            .list_entries()
            .into_iter()
            .map(|e| {
                json!({
                    "provider_id": e.id,
                    "kind": e.kind,
                    "provider_class":crate::usage::provider_class(&e.kind),
                    "base_url": e.base_url,
                    "models": e.models,
                    "configured": e.has_key,
                })
            })
            .collect();
        json!({ "items": items })
    }

    pub(crate) async fn refresh_catalog_sessions(&self) -> Result<()> {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .expect("sessions")
            .iter()
            .map(|(sid, s)| (sid.clone(), s.workspace_id.clone(), s.handle.clone()))
            .collect();
        for (sid, ws, handle) in sessions {
            let snap = handle.snapshot().await.map_err(|_| Error::internal())?;
            let cfg = self.load_tier_config(&sid, snap.baseline.tier, Some(&ws))?;
            handle
                .refresh_tier_bindings(cfg.tier_bindings, cfg.enabled_pool)
                .await
                .map_err(|_| Error::internal())?;
        }
        Ok(())
    }
    pub async fn provider_save(&self, device: &Device, params: Value) -> Result<Value> {
        let result = self.registry.provider_save(device, params).await?;
        self.refresh_catalog_sessions().await?;
        Ok(result)
    }
    pub async fn provider_check(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let result = self
            .registry
            .recheck_provider(params["provider_id"].as_str().ok_or_else(Error::invalid)?)
            .await?;
        self.refresh_catalog_sessions().await?;
        Ok(result)
    }

    pub fn model_list(&self, params: Value) -> Value {
        let filter_provider = params.get("provider_id").and_then(Value::as_str);
        let items: Vec<Value> = self
            .registry
            .all_available_models()
            .into_iter()
            .filter(|m| !self.registry.provider_deleted(m.provider_id.as_str()))
            .filter(|m| {
                params["include_disabled"].as_bool() == Some(true)
                    || self
                        .registry
                        .model_enabled(m.provider_id.as_str(), &m.model_id)
            })
            .filter(|m| filter_provider.is_none_or(|p| m.provider_id.as_str() == p))
            .map(|m| {
                let enabled = self
                    .registry
                    .model_enabled(m.provider_id.as_str(), &m.model_id);
                let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
                v["enabled"] = json!(enabled);
                v
            })
            .collect();
        json!({
            "items": items,
            "source": "config",
            "stale": false,
        })
    }
}

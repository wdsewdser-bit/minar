//! Provider registration, discovery, and catalog synchronization.

use super::*;
use harness_providers::{
    fold_model_id, split_effort_variant, CapabilityTable, DynamicModelCapabilities,
    ModelCapabilityOverride,
};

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
            store: Mutex::new(None),
            config_model_overrides: Mutex::new(BTreeMap::new()),
            prefetch_controls: Default::default(),
        }
    }

    pub fn set_config_model_overrides(
        &self,
        overrides: BTreeMap<String, BTreeMap<String, ModelCapabilityOverride>>,
    ) {
        *self
            .config_model_overrides
            .lock()
            .expect("config_model_overrides") = overrides;
    }

    pub fn set_agy_context_windows(&self, windows: BTreeMap<String, u64>) {
        if windows.is_empty() {
            return;
        }
        let mut guard = self
            .config_model_overrides
            .lock()
            .expect("config_model_overrides");
        let agy_map = guard.entry("agy".to_owned()).or_default();
        for (model, cw) in windows {
            if cw > 0 {
                let entry = agy_map.entry(fold_model_id(&model).to_owned()).or_default();
                if entry.context_window.is_none() {
                    entry.context_window = Some(cw);
                }
            }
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
        *self.store.lock().expect("registry_store") = Some(store);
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

    pub(crate) fn dynamic_provider_capabilities(
        &self,
        provider_id: &str,
    ) -> BTreeMap<String, DynamicModelCapabilities> {
        let mut out: BTreeMap<String, DynamicModelCapabilities> = BTreeMap::new();
        let Some(state) = self.catalog.state_of(provider_id).or_else(|| {
            self.catalog_list()["items"]
                .as_array()
                .and_then(|items| items.iter().find(|p| p["provider_id"] == provider_id))
                .cloned()
        }) else {
            return out;
        };

        if let Some(map) = state.get("model_capabilities").and_then(Value::as_object) {
            for (model_id, val) in map {
                if let Ok(parsed) = serde_json::from_value::<DynamicModelCapabilities>(val.clone()) {
                    out.insert(model_id.clone(), parsed);
                }
            }
        }

        if let Some(tmap) = state.get("thinking_capabilities").and_then(Value::as_object) {
            for (model_id, val) in tmap {
                let entry = out.entry(model_id.clone()).or_default();
                if let Some(levels) = val.get("effort_levels").and_then(Value::as_array) {
                    let parsed: Vec<ThinkingLevel> = levels
                        .iter()
                        .filter_map(|v| {
                            let s = v.as_str()?;
                            serde_json::from_value::<ThinkingLevel>(json!(match s {
                                "none" => "off",
                                "max" => "xhigh",
                                other => other,
                            }))
                            .ok()
                        })
                        .collect();
                    if !parsed.is_empty() {
                        entry.supported_thinking_levels = Some(parsed);
                    }
                }
                if let Some(vis) = val.get("supports_vision").and_then(Value::as_bool) {
                    entry.supports_vision = Some(vis);
                } else if let Some(mods) = val.get("input_modalities").and_then(Value::as_array) {
                    entry.supports_vision =
                        Some(mods.iter().any(|m| m.as_str() == Some("image")));
                }
                if let Some(name) = val.get("display_name").and_then(Value::as_str) {
                    if !name.trim().is_empty() {
                        entry.display_name = Some(name.to_owned());
                    }
                }
                if let Some(cw) = val.get("context_window").and_then(Value::as_u64).filter(|&n| n > 0) {
                    entry.context_window = Some(cw);
                }
                if let Some(mot) = val
                    .get("max_output_tokens")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0)
                {
                    entry.max_output_tokens = Some(mot);
                }
                if let Some(dt) = val
                    .get("default_thinking")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_value::<ThinkingLevel>(json!(s)).ok())
                {
                    entry.default_thinking = Some(dt);
                }
            }
        }
        out
    }

    pub(crate) fn meta_model_overrides(
        &self,
    ) -> BTreeMap<String, BTreeMap<String, ModelCapabilityOverride>> {
        let mut out: BTreeMap<String, BTreeMap<String, ModelCapabilityOverride>> = BTreeMap::new();
        let Some(store) = self.store() else {
            return out;
        };
        let rows: Vec<(String, String)> = store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT key, value_json FROM meta WHERE key LIKE 'model_capability_override:%'",
                )?;
                let mut rows = q.query([])?;
                let mut vec = Vec::new();
                while let Some(r) = rows.next()? {
                    vec.push((r.get::<_, String>(0)?, r.get::<_, String>(1)?));
                }
                Ok(vec)
            })
            .unwrap_or_default();
        for (key, value_json) in rows {
            let Some(rest) = key.strip_prefix("model_capability_override:") else {
                continue;
            };
            let Some((provider, model)) = rest.split_once('/') else {
                continue;
            };
            if let Ok(patch) = serde_json::from_str::<ModelCapabilityOverride>(&value_json) {
                out.entry(provider.to_owned())
                    .or_default()
                    .insert(fold_model_id(model).to_owned(), patch);
            }
        }
        out
    }

    /// 统一能力表快照（优先级：Meta Override > Config Override > Dynamic > Builtin）。
    /// Build unified capability table snapshot combining Builtin + Dynamic + Local Overrides.
    pub fn capability_table(&self) -> CapabilityTable {
        let mut table = CapabilityTable::default();
        let entries = self.list_entries();
        let keepalive_providers = self
            .cache_keepalive
            .settings
            .lock()
            .expect("cache settings")
            .providers
            .clone();

        for entry in &entries {
            let mut dyn_caps = self.dynamic_provider_capabilities(&entry.id);
            let runtime_models =
                self.runtime_model_ids(&entry.id, &entry.kind, &entry.models, &entry.models);
            let mut all_raw: BTreeSet<String> = entry.models.iter().cloned().collect();
            all_raw.extend(runtime_models);

            if let Some(provider) = entry.provider.as_ref() {
                let p_caps = provider.capabilities();
                for raw in &all_raw {
                    let base = fold_model_id(raw);
                    if table.resolve(&entry.id, &entry.kind, base).is_none() {
                        let c = dyn_caps.entry(base.to_owned()).or_default();
                        if c.supports_vision.is_none() {
                            c.supports_vision = Some(p_caps.supports_vision);
                        }
                        if c.default_cache_ttl_secs.is_none() {
                            c.default_cache_ttl_secs = Some(p_caps.cache_ttl_secs);
                        }
                    }
                }
            }
            if entry.kind == "agy" {
                if let Some(agy) = self.agy_bridge() {
                    for raw in &all_raw {
                        let base = fold_model_id(raw);
                        let cw_map = &agy.config().context_windows;
                        if !cw_map.is_empty() {
                            if let Some(&cw) = cw_map
                                .get(raw)
                                .or_else(|| cw_map.get(base))
                                .filter(|&&n| n > 0)
                            {
                                let c = dyn_caps.entry(base.to_owned()).or_default();
                                if c.context_window.is_none() {
                                    c.context_window = Some(cw);
                                }
                            }
                        }
                    }
                }
            }

            let raw_vec: Vec<String> = all_raw.into_iter().collect();
            let ttl_override = keepalive_providers.get(&entry.id).copied();
            table.register_or_fold_provider_models(
                &entry.id,
                &entry.kind,
                &raw_vec,
                &dyn_caps,
                ttl_override,
            );
        }

        // Layer 3a: Config overrides (agy_context_windows / model_overrides)
        let cfg_overrides = self
            .config_model_overrides
            .lock()
            .expect("config_model_overrides")
            .clone();
        for (provider_id, models) in cfg_overrides {
            let kind = entries
                .iter()
                .find(|e| e.id == provider_id)
                .map(|e| e.kind.as_str())
                .unwrap_or("");
            for (model_id, patch) in models {
                table.apply_override(&provider_id, kind, &model_id, &patch);
            }
        }

        // Layer 3b: Meta table overrides (highest priority)
        let meta_overrides = self.meta_model_overrides();
        for (provider_id, models) in meta_overrides {
            let kind = entries
                .iter()
                .find(|e| e.id == provider_id)
                .map(|e| e.kind.as_str())
                .unwrap_or("");
            for (model_id, patch) in models {
                table.apply_override(&provider_id, kind, &model_id, &patch);
            }
        }

        table
    }

    pub(crate) fn expand_wire_model(
        &self,
        provider_id: &str,
        provider_kind: &str,
        model_id: &str,
        thinking: ThinkingLevel,
    ) -> String {
        self.capability_table()
            .expand_model(provider_id, provider_kind, model_id, thinking)
    }

    pub(crate) fn all_available_models(&self) -> Vec<ModelPoolItem> {
        let map = self.providers.lock().expect("providers").clone();
        let table = self.capability_table();
        let mut items = Vec::new();
        for entry in map.values() {
            let fallback_caps = if let Some(p) = entry.provider.as_ref() {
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

            let runtime_models =
                self.runtime_model_ids(&entry.id, &entry.kind, &entry.models, &entry.models);
            let mut variant_groups: BTreeMap<String, BTreeMap<ThinkingLevel, String>> =
                BTreeMap::new();
            let mut folded_models: BTreeSet<String> = BTreeSet::new();
            for raw in entry.models.iter().chain(runtime_models.iter()) {
                if let Some((base, lvl)) = split_effort_variant(raw) {
                    variant_groups
                        .entry(base.to_owned())
                        .or_default()
                        .insert(lvl, raw.clone());
                } else {
                    folded_models.insert(raw.clone());
                }
            }
            for (base, variants) in variant_groups {
                if harness_providers::capabilities::should_fold_variants(&entry.kind, &variants)
                    || table
                        .get(&entry.id, &base)
                        .is_some_and(|e| !e.effort_variants.is_empty())
                {
                    folded_models.insert(base);
                } else {
                    for wire in variants.into_values() {
                        folded_models.insert(wire);
                    }
                }
            }
            if folded_models.is_empty() {
                continue;
            }
            let _ = &mut folded_models;
            for m in &folded_models {
                let cap_entry = table.resolve(&entry.id, &entry.kind, m);
                let default_thinking = cap_entry
                    .map(|c| c.default_thinking)
                    .unwrap_or(ThinkingLevel::Medium);
                let supports_vision = cap_entry
                    .map(|c| c.supports_vision())
                    .unwrap_or(fallback_caps.supports_vision);
                let context_window = cap_entry
                    .and_then(|c| (c.context_window > 0).then_some(c.context_window))
                    .unwrap_or_else(|| if entry.kind == "agy" { 256_000 } else { 128_000 });
                let max_output_tokens = cap_entry
                    .map(|c| c.max_output_tokens)
                    .unwrap_or(8_192);
                items.push(ModelPoolItem {
                    provider_id: ProviderId::new(&entry.id),
                    model_id: m.clone(),
                    alias: format!("{}/{}", entry.id, m),
                    default_thinking,
                    supports_vision,
                    context_window,
                    max_output_tokens,
                });
            }
        }
        items
    }

    pub(crate) fn model_pool_item_json(&self, item: &ModelPoolItem, table: &CapabilityTable) -> Value {
        let mut v = serde_json::to_value(item).unwrap_or(Value::Null);
        let kind = self
            .get_provider(item.provider_id.as_str())
            .map(|e| e.kind)
            .unwrap_or_default();
        if let Some(cap) = table.resolve(item.provider_id.as_str(), &kind, &item.model_id) {
            v["display_name"] = json!(cap.display_name);
            v["supported_thinking_levels"] = json!(cap.supported_thinking_levels);
            v["default_cache_ttl_secs"] = json!(cap.default_cache_ttl_secs());
            v["source"] = json!(cap.source);
            if let Some(prices) = &cap.prices {
                v["prices"] = json!(prices);
            }
        }
        v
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
        let table = self.registry.capability_table();
        let enrich = |item: &mut Value| {
            let pid = item["provider_id"].as_str().unwrap_or("").to_owned();
            let kind = item["kind"].as_str().unwrap_or("").to_owned();
            item["provider_class"] = json!(crate::usage::provider_class(&kind));
            let mut tc = item
                .get("thinking_capabilities")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let models: Vec<String> = item["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|m| fold_model_id(m).to_owned())
                .collect();
            for m in models {
                if !tc.contains_key(&m) {
                    if let Some(cap) = table.resolve(&pid, &kind, &m) {
                        tc.insert(
                            m,
                            json!({
                                "supports_effort": cap.supported_thinking_levels.len() > 1,
                                "effort_levels": cap.supported_thinking_levels,
                                "supports_vision": cap.supports_vision(),
                                "display_name": cap.display_name,
                                "context_window": cap.context_window,
                                "default_cache_ttl_secs": cap.default_cache_ttl_secs(),
                            }),
                        );
                    }
                }
            }
            if !tc.is_empty() {
                item["thinking_capabilities"] = Value::Object(tc);
            }
            let _ = split_effort_variant;
        };

        if !self.registry.catalog_list()["items"]
            .as_array()
            .is_none_or(|v| v.is_empty())
        {
            let mut v = self.registry.catalog_list();
            for p in v["items"].as_array_mut().into_iter().flatten() {
                enrich(p);
            }
            return v;
        }
        let items: Vec<Value> = self
            .registry
            .list_entries()
            .into_iter()
            .map(|e| {
                let mut obj = json!({
                    "provider_id": e.id,
                    "kind": e.kind,
                    "provider_class":crate::usage::provider_class(&e.kind),
                    "base_url": e.base_url,
                    "models": e.models,
                    "configured": e.has_key,
                });
                enrich(&mut obj);
                obj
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
        let table = self.registry.capability_table();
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
                let mut v = self.registry.model_pool_item_json(&m, &table);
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

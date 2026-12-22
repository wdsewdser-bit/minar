//! Provider registration, discovery, and catalog synchronization.

use super::*;
use harness_providers::{
    fold_model_id, CapabilityTable, DynamicModelCapabilities,
    ModelCapabilityOverride,
};

pub(crate) fn session_agy_gateway_from_store(store: &Store, session_id: &str) -> bool {
    let session_enabled = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT features_json FROM session WHERE id=?1",
                [session_id],
                |r| r.get::<_, String>(0),
            )?)
        })
        .ok()
        .and_then(|raw| serde_json::from_str::<HarnessFeatures>(&raw).ok())
        .is_some_and(|f| f.agy_gateway);
    if session_enabled {
        return true;
    }
    store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(body_json, '$.features') FROM config_entry WHERE scope='machine' AND owner_id='default'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )?)
        })
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<HarnessFeatures>(&raw).ok())
        .is_some_and(|f| f.agy_gateway)
}

impl ProviderRegistry {
    pub fn new(dispatcher: Dispatcher) -> Self {
        let catalog: Arc<crate::provider_catalog::Catalog> = Default::default();
        let decision: Arc<harness_providers::decision::DecisionBackend> = Default::default();
        crate::provider_catalog::register_secret_source(&catalog, &decision);
        Self {
            chatgpt: Default::default(),
            #[cfg(not(test))]
            agy_accounts: Default::default(),
            // 测试不读本机真实的账号表 / Tests never read the real account list of this machine.
            #[cfg(test)]
            agy_accounts: {
                static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Arc::new(harness_providers::agy_accounts::AgyAccountSession::with_root(
                    std::env::temp_dir().join(format!("harness-test-agy-accounts-{}-{n}", std::process::id())), None))
            },
            catalog,
            decision,
            cache_keepalive: Default::default(),
            providers: Mutex::new(BTreeMap::new()),
            dispatcher,
            run_live_states: Arc::new(Mutex::new(HashMap::new())),
            safety_window_switch: Arc::new(Mutex::new(std::collections::HashSet::new())),
            agy_bridge: Mutex::new(None),
            agy_gateway_config: Mutex::new(
                harness_providers::GeminiNativeConfig::agy_gateway_from_env(),
            ),
            agy_gateway: Mutex::new(None),
            agy_gateway_sidecar: None,
            keeper_http: Mutex::new(None),
            native_stream_tracker: Arc::new(
                harness_providers::keeper_http::NativeStreamTracker::new(),
            ),
            claude_bridge: Mutex::new(None),
            claude_channel_write: Mutex::new(()),
            agy_mcp: Arc::new(crate::agy_mcp::AgyMcpServer::new()),
            mcp_host: Arc::new(harness_tools::mcp::McpHost::new()),
            keeper_tools: Mutex::new(None),
            background_on_session_end: Default::default(),
            background_breakaway: Default::default(),
            store: Mutex::new(None),
            mcp_settings_write: Mutex::new(()),
            config_model_overrides: Mutex::new(BTreeMap::new()),
            prefetch_controls: Default::default(),
            makefun: Default::default(),
            subagent_runs: Default::default(),
            subagent_projections: Default::default(),
            pending_submissions: Default::default(),
            clock: Arc::new(harness_types::SystemClock),
        }
    }

    pub fn with_agy_gateway_autostart(mut self) -> Self {
        self.agy_gateway_sidecar = Some(Arc::new(Default::default()));
        self
    }

    pub fn set_keeper_http(
        &self,
        client: Arc<dyn harness_providers::keeper_http::KeeperHttpClient>,
    ) {
        *self.keeper_http.lock().expect("keeper_http") = Some(client);
    }

    pub fn keeper_http(
        &self,
    ) -> Option<Arc<dyn harness_providers::keeper_http::KeeperHttpClient>> {
        self.keeper_http.lock().expect("keeper_http").clone()
    }

    pub fn set_keeper_agy_gateway(
        &self,
        client: Arc<dyn harness_providers::keeper_http::KeeperAgyGatewayClient>,
    ) {
        if let Some(sidecar) = &self.agy_gateway_sidecar {
            sidecar.set_keeper_client(client);
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn harness_types::Clock>) -> Self {
        self.clock = clock;
        self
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

    pub fn set_agy_bridge(&self, bridge: Arc<AgyBridge>) {
        *self.agy_bridge.lock().expect("agy_bridge") = Some(bridge);
    }

    pub fn agy_bridge(&self) -> Option<Arc<AgyBridge>> {
        self.agy_bridge.lock().expect("agy_bridge").clone()
    }

    /// 在用 AGY 账号的额度样本：立即返回缓存，过期时在后台重查；`refresh` 不等过期就重查。
    /// 账号表读不出时为 `None`，不拿默认登录的额度顶替。
    /// Quota sample of the AGY account in use: returns the cache at once and probes again in the
    /// background when it is old, or right away with `refresh`. `None` when the account list cannot
    /// be read, never the quota of the default login instead.
    pub(crate) fn agy_usage(&self, refresh: bool) -> Option<harness_providers::agy_usage::UsageSnapshot> {
        let bridge = self.agy_bridge()?;
        let dir = self.agy_accounts.current_account().ok()?
            .map(|account| self.agy_accounts.account_dir(&account.slot));
        Some(if refresh { bridge.refresh_usage_for(dir.as_deref()) } else { bridge.cached_usage_for(dir.as_deref()) })
    }

    pub fn set_agy_gateway(&self, provider: Arc<harness_providers::GeminiNativeProvider>) {
        *self.agy_gateway_config.lock().expect("agy_gateway_config") = provider.config().clone();
        *self.agy_gateway.lock().expect("agy_gateway") = Some(provider);
    }

    pub fn set_agy_gateway_url(&self, base_url: impl Into<String>) {
        self.agy_gateway_config
            .lock()
            .expect("agy_gateway_config")
            .base_url = base_url.into();
        *self.agy_gateway.lock().expect("agy_gateway") = None;
    }

    pub fn agy_gateway(&self) -> Arc<harness_providers::GeminiNativeProvider> {
        if let Some(existing) = self.agy_gateway.lock().expect("agy_gateway").clone() {
            return existing;
        }
        let cfg = self
            .agy_gateway_config
            .lock()
            .expect("agy_gateway_config")
            .clone();
        let mut provider = harness_providers::GeminiNativeProvider::new(cfg)
            .with_agy_accounts(Arc::clone(&self.agy_accounts));
        if let Some(sidecar) = &self.agy_gateway_sidecar {
            provider = provider.with_agy_gateway_sidecar(Arc::clone(sidecar));
        }
        if let Some(store) = self.store() {
            provider = provider
                .with_image_resolver(Arc::new(crate::image_resolver::StoreImageResolver(store)));
        }
        let arc = Arc::new(provider);
        let mut slot = self.agy_gateway.lock().expect("agy_gateway");
        Arc::clone(slot.get_or_insert(arc))
    }

    pub fn session_agy_gateway_enabled(&self, session_id: &str) -> bool {
        {
            let live = self.run_live_states.lock().expect("run_live");
            for st in live.values() {
                let guard = st.lock().expect("live_state");
                if guard.session_id == session_id {
                    if let Some(pinned) = guard.agy_gateway_route {
                        return pinned;
                    }
                }
            }
        }
        let Some(store) = self.store() else {
            return false;
        };
        session_agy_gateway_from_store(&store, session_id)
    }

    pub fn set_claude_bridge(&self, bridge: Arc<ClaudeBridge>) {
        *self.claude_bridge.lock().expect("claude_bridge") = Some(bridge);
    }

    pub fn claude_bridge(&self) -> Option<Arc<ClaudeBridge>> {
        self.claude_bridge.lock().expect("claude_bridge").clone()
    }

    pub fn claude_channel_get(&self) -> Value {
        json!({"channel": self.claude_bridge().map(|bridge| bridge.channel()).unwrap_or_default()})
    }

    pub fn claude_channel_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let channel: harness_providers::ClaudeChannel = serde_json::from_value(params["channel"].clone()).map_err(|_| Error::invalid())?;
        let _write = self.claude_channel_write.lock().expect("Claude channel settings");
        let bridge = self.claude_bridge().ok_or_else(|| Error::rpc(-32007, "CAPABILITY_UNSUPPORTED"))?;
        let raw = serde_json::to_string(&channel)?;
        self.store().ok_or_else(Error::internal)?.write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES ('claude_channel',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", [raw])?;
            Ok(())
        })?;
        bridge.set_channel(channel);
        Ok(json!({"channel": channel}))
    }

    pub fn agy_mcp(&self) -> Arc<crate::agy_mcp::AgyMcpServer> {
        Arc::clone(&self.agy_mcp)
    }

    /// 注入 store（由 RuntimeService 装配），用于持久化后端原生会话引用。
    /// Attach the store so backend-native resume refs can be persisted and restored.
    pub fn set_store(&self, store: Store) {
        let _channel_write = self.claude_channel_write.lock().expect("Claude channel settings");
        if let Some(bridge) = self.claude_bridge() {
            let channel = store.read_with(|c| {
                let raw = c.query_row("SELECT value_json FROM meta WHERE key='claude_channel'", [], |r| r.get::<_, String>(0));
                Ok(raw.ok().and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default())
            }).unwrap_or_default();
            bridge.set_channel(channel);
        }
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
        let _write = self.mcp_settings_write.lock().expect("MCP settings write");
        let mcp_cfg = crate::mcp_settings::load_mcp_config_from_store(&store);
        *self.store.lock().expect("registry_store") = Some(store);
        // Reset lazy agy_gateway so next access binds StoreImageResolver with the newly attached store.
        *self.agy_gateway.lock().expect("agy_gateway") = None;
        self.mcp_host.apply_config_background(mcp_cfg);
    }

    pub(crate) fn store(&self) -> Option<Store> {
        self.store.lock().expect("registry_store").clone()
    }

    pub fn register(&self, entry: ProviderEntry) {
        let mut map = self.providers.lock().expect("providers");
        let id = entry.id.clone();
        if let Some(previous) = map.get_mut(&id) {
            let same_adapter = match (&previous.entry.provider, &entry.provider) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            };
            if same_adapter
                && previous.entry.kind == entry.kind
                && previous.entry.base_url == entry.base_url
                && previous.entry.has_key == entry.has_key
                && !previous.keeper.is_revoked()
            {
                previous.entry = entry;
                return;
            }
            previous.keeper.revoke();
            self.cache_keepalive.evict_native_provider(&id);
        }
        map.insert(id, RegisteredProvider { entry, keeper: Default::default() });
    }

    // Revoke before an asynchronous catalog check can republish the new adapter.
    // Existing legitimate real requests are not cancelled.
    pub(crate) fn revoke_provider_keeper(&self, id: &str) {
        let map = self.providers.lock().expect("providers");
        if let Some(current) = map.get(id) {
            current.keeper.revoke();
        }
        self.cache_keepalive.evict_native_provider(id);
    }

    pub(crate) fn provider_registration(
        &self,
        id: &str,
    ) -> Option<(ProviderEntry, Arc<crate::cache_keepalive::ProviderRegistration>)> {
        if self.provider_deleted(id) {
            return None;
        }
        self.providers.lock().expect("providers").get(id)
            .map(|p| (p.entry.clone(), Arc::clone(&p.keeper)))
    }

    pub fn get_provider(&self, id: &str) -> Option<ProviderEntry> {
        self.provider_registration(id).map(|(entry, _)| entry)
    }

    pub fn list_entries(&self) -> Vec<ProviderEntry> {
        self.providers
            .lock()
            .expect("providers")
            .values()
            .map(|p| &p.entry)
            .filter(|entry| !self.provider_deleted(&entry.id))
            .cloned()
            .collect()
    }

    pub(crate) fn dynamic_provider_capabilities(
        &self,
        provider_id: &str,
    ) -> BTreeMap<String, DynamicModelCapabilities> {
        let mut out: BTreeMap<String, DynamicModelCapabilities> = BTreeMap::new();
        let Some(state) = self.catalog.state_of(provider_id) else {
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
                    .insert(model.to_owned(), patch);
            }
        }
        out
    }

    /// 物理能力表快照（仅 Builtin + Dynamic，不含用户覆盖）。
    pub fn physical_capability_table(&self) -> CapabilityTable {
        let mut table = CapabilityTable::default();
        table.set_default_max_output_tokens(self.global_default_max_output_tokens());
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
            let mut all_raw: BTreeSet<String> = runtime_models.into_iter().collect();
            if let Some(state) = self.catalog.state_of(&entry.id) {
                all_raw.extend(state["models"].as_array().into_iter().flatten()
                    .filter_map(Value::as_str).map(str::to_owned));
            }

            if let Some(provider) = entry.provider.as_ref() {
                let p_caps = provider.capabilities();
                for raw in &all_raw {
                    if table.resolve(&entry.id, &entry.kind, raw).is_none() {
                        let c = dyn_caps.entry(raw.clone()).or_default();
                        if c.supports_vision.is_none() {
                            c.supports_vision = Some(p_caps.supports_vision);
                        }
                        if c.default_cache_ttl_secs.is_none() && p_caps.cache_ttl_secs > 0 {
                            c.default_cache_ttl_secs = Some(p_caps.cache_ttl_secs);
                        }
                    }
                }
            }
            let raw_vec: Vec<String> = all_raw.into_iter().collect();
            let ttl_override = keepalive_providers.get(&entry.id).copied().filter(|&ttl| ttl > 0);
            table.register_or_fold_provider_models(
                &entry.id,
                &entry.kind,
                &raw_vec,
                &dyn_caps,
                ttl_override,
            );
        }

        table
    }

    /// 统一能力表快照（优先级：Meta Override > Config Override > Dynamic > Builtin）。
    /// Build unified capability table snapshot combining Builtin + Dynamic + Local Overrides.
    pub fn capability_table(&self) -> CapabilityTable {
        let mut table = self.physical_capability_table();
        let builtin_prices = table.default_prices();
        let entries = self.list_entries();

        // Legacy decision prices are user settings too. Ignore generated builtin
        // values so that they don't mask newer dynamic metadata.
        for (key, price) in self.decision.stored_config().prefetch_prices {
            if builtin_prices.get(&key) == Some(&price) { continue; }
            if let Some((provider, model)) = key.split_once('/') {
                let kind = entries.iter().find(|e| e.id == provider).map_or("", |e| e.kind.as_str());
                table.apply_override(provider, kind, model, &ModelCapabilityOverride {
                    prices: Some(price), ..Default::default()
                });
            }
        }

        // Layer 3a: Legacy AGY capacity overrides, followed by general config overrides.
        if let Some(agy) = self.agy_bridge() {
            let windows = &agy.config().context_windows;
            // Base rows first, then explicit wire IDs so variant-specific config wins.
            for wire in [false, true] {
                for (model, &window) in windows {
                    if (fold_model_id(model) != model) != wire || window == 0 { continue; }
                    if wire {
                        table.apply_wire_context_window("agy", model, window);
                    } else {
                        table.apply_override("agy", "agy", model, &ModelCapabilityOverride {
                            context_window: Some(window), ..Default::default()
                        });
                    }
                }
            }
        }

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
        self.available_models_from(&self.capability_table())
    }

    fn available_models_from(&self, table: &CapabilityTable) -> Vec<ModelPoolItem> {
        let mut items = Vec::new();
        for entry in self.list_entries() {
            let mut raw = self.runtime_model_ids(&entry.id, &entry.kind, &entry.models, &entry.models);
            if let Some(state) = self.catalog.state_of(&entry.id) {
                raw.extend(state["models"].as_array().into_iter().flatten()
                    .filter_map(Value::as_str).map(str::to_owned));
            }
            let caps: BTreeMap<_, _> = raw.iter()
                .filter_map(|m| table.get(&entry.id, m).map(|cap| (&cap.model_id, cap)))
                .collect();
            items.extend(caps.into_values().map(|cap| ModelPoolItem {
                provider_id: cap.provider_id.clone(),
                model_id: cap.model_id.clone(),
                alias: format!("{}/{}", cap.provider_id, cap.model_id),
                default_thinking: cap.default_thinking,
                supports_vision: cap.supports_vision(),
                context_window: if cap.context_window == 0 { 128_000 } else { cap.context_window },
                max_output_tokens: cap.max_output_tokens,
            }));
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
            // 输出上限：按模型覆盖 > 已知能力 > 全局默认 / Output cap: per-model override > known capability > global default.
            let ovr = self.model_max_output_override_for_canonical(
                item.provider_id.as_str(),
                &item.model_id,
                &cap.model_id,
            );
            v["max_output_tokens"] = json!(cap.max_output_tokens);
            if let Some(ovr) = ovr {
                v["max_output_override"] = json!(ovr);
            }
            v["max_output_source"] = json!(if ovr.is_some() {
                "override"
            } else if table.max_output_is_default(item.provider_id.as_str(), &item.model_id) {
                "default"
            } else {
                "known"
            });
            if let Some(prices) = &cap.prices {
                v["prices"] = json!(prices);
            }
        }
        let resolved = self.resolve_context_window(item.provider_id.as_str(), &item.model_id);
        v["context_window"] = json!(resolved.tokens);
        v["context_window_source"] = json!(resolved.source.as_str());
        if let Some(pw) = resolved.physical_window {
            v["physical_window"] = json!(pw);
        }
        if resolved.clamped {
            v["clamped"] = json!(true);
        }
        if let Some(ovr) = self.model_context_window_override(item.provider_id.as_str(), &item.model_id) {
            v["context_window_override"] = json!(ovr);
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
            let mut resolved = serde_json::Map::new();
            let mut folded = BTreeSet::new();
            for m in item["models"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                if let Some(cap) = table.resolve(&pid, &kind, m) {
                    folded.insert(cap.model_id.clone());
                    let checked_effort = tc.get(m).and_then(|v| v["supports_effort"].as_bool());
                    let mut info = json!({
                        "effort_levels": cap.supported_thinking_levels,
                        "default_thinking": cap.default_thinking,
                        "supports_vision": cap.supports_vision(),
                        "display_name": cap.display_name,
                        "context_window": cap.context_window,
                        "max_output_tokens": cap.max_output_tokens,
                        "default_cache_ttl_secs": cap.default_cache_ttl_secs(),
                    });
                    if let Some(se) = checked_effort {
                        info["supports_effort"] = json!(se);
                    }
                    if let Some(prices) = &cap.prices {
                        info["prices"] = json!(prices);
                    }
                    if !cap.effort_variants.is_empty() {
                        info["effort_variants"] = json!(cap.effort_variants);
                    }
                    if !cap.model_aliases.is_empty() {
                        info["model_aliases"] = json!(cap.model_aliases);
                    }
                    resolved.insert(cap.model_id.clone(), info.clone());
                    // Retain the discovery data and existing provider.list fields for older clients.
                    tc.entry(cap.model_id.clone()).or_insert_with(|| {
                        let mut legacy = info;
                        legacy["supports_effort"] = json!(cap.supported_thinking_levels.len() > 1);
                        legacy
                    });
                } else {
                    folded.insert(m.to_owned());
                }
            }
            item["folded_models"] = json!(folded);
            item["resolved_model_capabilities"] = json!(resolved);
            if !tc.is_empty() {
                item["thinking_capabilities"] = Value::Object(tc);
            }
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
            // An actor that has ended reads the new catalog when its session is opened again.
            let Ok(snap) = handle.snapshot().await else { continue };
            let mut cfg = self.load_tier_config(&sid, snap.baseline.tier, Some(&ws))?;
            self.keep_selected_model(&self.session_selector(&sid, snap.baseline.tier, None)?, &mut cfg.enabled_pool);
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
            .available_models_from(&table)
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
        let global_window = self.registry.global_context_window();
        let mut provider_windows = serde_json::Map::new();
        for entry in self.registry.list_entries() {
            if self.registry.provider_deleted(&entry.id) {
                continue;
            }
            if filter_provider.is_some_and(|p| p != entry.id) {
                continue;
            }
            let p_override = self.registry.provider_context_window_override(&entry.id);
            let (effective, source) = match p_override {
                Some(w) => (w, "provider"),
                None => (global_window, "global"),
            };
            provider_windows.insert(
                entry.id,
                json!({
                    "context_window": p_override,
                    "effective_window": effective,
                    "source": source,
                }),
            );
        }
        json!({
            "items": items,
            "source": "config",
            "stale": false,
            "global_context_window": global_window,
            "global_max_output_tokens": self.registry.global_default_max_output_tokens(),
            "provider_windows": provider_windows,
        })
    }
}

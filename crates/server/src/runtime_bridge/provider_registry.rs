//! Provider registration, discovery, and catalog synchronization.

use super::*;
use harness_providers::{fold_model_id, CapabilityTable, DynamicModelCapabilities, ModelCapabilityOverride};
use harness_store::meta;
use harness_types::{is_agy_kind, is_claude_kind, ChannelKind, ChannelSwitches};
use stored_settings::{machine_features, session_features, stored_setting};

mod capabilities;
pub(in crate::runtime_bridge) use capabilities::CapabilitySnapshot;

/// Whether AGY turns of this session go through the gateway. The switch of the machine applies to every session.
pub(crate) fn session_agy_gateway_from_store(store: &Store, session_id: &str) -> bool {
    let enabled = |features: Option<HarnessFeatures>| features.is_some_and(|f| f.agy_gateway);
    enabled(session_features(store, session_id).ok().flatten()) || enabled(machine_features(store).ok().flatten())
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
            // Tests never read the real account list of this machine.
            #[cfg(test)]
            agy_accounts: {
                static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                Arc::new(harness_providers::agy_accounts::AgyAccountSession::with_root(
                    std::env::temp_dir().join(format!("harness-test-agy-accounts-{}-{n}", std::process::id())),
                    None,
                ))
            },
            catalog,
            decision,
            cache_keepalive: Default::default(),
            providers: Mutex::new(BTreeMap::new()),
            dispatcher,
            run_live_states: Arc::new(Mutex::new(HashMap::new())),
            safety_window_switch: Arc::new(Mutex::new(std::collections::HashSet::new())),
            agy_bridge: Mutex::new(None),
            agy_gateway_config: Mutex::new(harness_providers::GeminiNativeConfig::agy_gateway_from_env()),
            agy_gateway: Mutex::new(None),
            agy_gateway_sidecar: None,
            keeper_http: Mutex::new(None),
            native_stream_tracker: Arc::new(harness_providers::keeper_http::NativeStreamTracker::new()),
            claude_bridge: Mutex::new(None),
            claude_channel_write: Mutex::new(()),
            bridge_mcp: Arc::new(crate::bridge_mcp::BridgeMcpServer::new()),
            mcp_host: Arc::new(harness_tools::mcp::McpHost::new()),
            keeper_tools: Mutex::new(None),
            background_on_session_end: Default::default(),
            background_breakaway: Default::default(),
            store: Mutex::new(None),
            mcp_settings_error: Mutex::new(None),
            config_model_overrides: Mutex::new(BTreeMap::new()),
            prefetch_controls: Default::default(),
            automation: Default::default(),
            subagent_runs: Default::default(),
            child_messages: Default::default(),
            waiting_daemons: Default::default(),
            subagent_projections: Default::default(),
            pending_submissions: Default::default(),
            clock: Arc::new(harness_types::SystemClock),
        }
    }

    pub fn with_agy_gateway_autostart(mut self) -> Self {
        self.agy_gateway_sidecar = Some(Arc::new(Default::default()));
        self
    }

    pub fn set_keeper_http(&self, client: Arc<dyn harness_providers::keeper_http::KeeperHttpClient>) {
        *self.keeper_http.lock().expect("keeper_http") = Some(client);
    }

    pub fn keeper_http(&self) -> Option<Arc<dyn harness_providers::keeper_http::KeeperHttpClient>> {
        self.keeper_http.lock().expect("keeper_http").clone()
    }

    pub fn set_keeper_agy_gateway(&self, client: Arc<dyn harness_providers::keeper_http::KeeperAgyGatewayClient>) {
        if let Some(sidecar) = &self.agy_gateway_sidecar {
            sidecar.set_keeper_client(client);
        }
    }

    pub fn with_clock(mut self, clock: Arc<dyn harness_types::Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn set_config_model_overrides(&self, overrides: BTreeMap<String, BTreeMap<String, ModelCapabilityOverride>>) {
        *self.config_model_overrides.lock().expect("config_model_overrides") = overrides;
    }

    pub fn set_agy_bridge(&self, bridge: Arc<AgyBridge>) {
        *self.agy_bridge.lock().expect("agy_bridge") = Some(bridge);
    }

    pub fn agy_bridge(&self) -> Option<Arc<AgyBridge>> {
        self.agy_bridge.lock().expect("agy_bridge").clone()
    }

    /// Quota sample of the AGY account in use: returns the cache at once and probes again in the
    /// background when it is old, or right away with `refresh`. `None` when the account list cannot
    /// be read, never the quota of the default login instead.
    pub(crate) fn agy_usage(&self, refresh: bool) -> Option<harness_providers::agy_usage::UsageSnapshot> {
        let bridge = self.agy_bridge()?;
        let dir = self.agy_accounts.current_account().ok()?.map(|account| self.agy_accounts.account_dir(&account.slot));
        Some(if refresh { bridge.refresh_usage_for(dir.as_deref()) } else { bridge.cached_usage_for(dir.as_deref()) })
    }

    pub fn set_agy_gateway(&self, provider: Arc<harness_providers::GeminiNativeProvider>) {
        *self.agy_gateway_config.lock().expect("agy_gateway_config") = provider.config().clone();
        *self.agy_gateway.lock().expect("agy_gateway") = Some(provider);
    }

    pub fn set_agy_gateway_url(&self, base_url: impl Into<String>) {
        self.agy_gateway_config.lock().expect("agy_gateway_config").base_url = base_url.into();
        *self.agy_gateway.lock().expect("agy_gateway") = None;
    }

    pub fn agy_gateway(&self) -> Arc<harness_providers::GeminiNativeProvider> {
        if let Some(existing) = self.agy_gateway.lock().expect("agy_gateway").clone() {
            return existing;
        }
        let cfg = self.agy_gateway_config.lock().expect("agy_gateway_config").clone();
        let mut provider =
            harness_providers::GeminiNativeProvider::new(cfg).with_agy_accounts(Arc::clone(&self.agy_accounts));
        if let Some(sidecar) = &self.agy_gateway_sidecar {
            provider = provider.with_agy_gateway_sidecar(Arc::clone(sidecar));
        }
        if let Some(store) = self.store() {
            provider = provider.with_image_resolver(Arc::new(crate::image_resolver::StoreImageResolver(store)));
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

    /// The channel of a provider of this kind, as the switches are now. The switch for the gateway of AGY can belong to
    /// a session: without one, AGY counts as its command line.
    pub(crate) fn channel_of(&self, kind: &str, session: Option<&str>) -> ChannelKind {
        let switches = ChannelSwitches {
            claude_interactive: is_claude_kind(kind) && self.claude_is_interactive(),
            agy_gateway: is_agy_kind(kind) && session.is_some_and(|session| self.session_agy_gateway_enabled(session)),
        };
        ChannelKind::of(kind, switches)
    }

    /// The channel of a registered provider.
    pub(crate) fn channel(&self, provider: &str, session: Option<&str>) -> Option<ChannelKind> {
        self.get_provider(provider).map(|entry| self.channel_of(&entry.kind, session))
    }

    pub(crate) fn claude_is_interactive(&self) -> bool {
        self.claude_bridge().is_some_and(|bridge| bridge.channel() == harness_providers::ClaudeChannel::InteractiveCli)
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
        let channel: harness_providers::ClaudeChannel =
            serde_json::from_value(params["channel"].clone()).map_err(|_| Error::invalid())?;
        let _write = self.claude_channel_write.lock().expect("Claude channel settings");
        let bridge = self.claude_bridge().ok_or_else(|| Error::rpc(-32007, "CAPABILITY_UNSUPPORTED"))?;
        self.store().ok_or_else(Error::internal)?.write_with(move |tx, _| meta::set(tx, "claude_channel", &channel))?;
        bridge.set_channel(channel);
        Ok(json!({"channel": channel}))
    }

    pub fn bridge_mcp(&self) -> Arc<crate::bridge_mcp::BridgeMcpServer> {
        Arc::clone(&self.bridge_mcp)
    }

    /// Attach the store so backend-native resume refs can be persisted and restored.
    pub fn set_store(&self, store: Store) {
        let _channel_write = self.claude_channel_write.lock().expect("Claude channel settings");
        if let Some(bridge) = self.claude_bridge() {
            bridge.set_channel(stored_setting(&store, "claude_channel").unwrap_or_default());
        }
        let states = stored_setting(&store, "decision_key_state").unwrap_or_default();
        let state_store = store.clone();
        self.decision.set_key_state_store(
            states,
            Arc::new(move |states| {
                let value = serde_json::to_string(states).map_err(|_| "key state serialization".to_owned())?;
                state_store
                    .write_with(move |tx, _| meta::set_raw(tx, "decision_key_state", &value))
                    .map_err(|_| "key state persistence".to_owned())
            }),
        );
        let keeper = stored_setting(&store, "cache_keepalive_settings")
            .filter(harness_runtime::cache_keepalive::Settings::valid)
            .unwrap_or_default();
        *self.cache_keepalive.settings.lock().expect("cache settings") = keeper;
        *self.store.lock().expect("registry_store") = Some(store.clone());
        // Reset lazy agy_gateway so next access binds StoreImageResolver with the newly attached store.
        *self.agy_gateway.lock().expect("agy_gateway") = None;
        self.start_stored_mcp_servers(&store);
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
        self.providers.lock().expect("providers").get(id).map(|p| (p.entry.clone(), Arc::clone(&p.keeper)))
    }

    pub fn get_provider(&self, id: &str) -> Option<ProviderEntry> {
        self.provider_registration(id).map(|(entry, _)| entry)
    }

    /// Explicit Persistent selection for the user-configured Responses adapter.
    /// This is a relay/API effort, not the native subscription account protocol.
    pub(super) fn responses_persistent(&self, provider: &str, model: &str) -> bool {
        model == harness_providers::chatgpt::persistent::MODEL
            && provider != "chatgpt"
            && self.get_provider(provider).is_some_and(|entry| entry.kind == "responses")
    }

    pub fn list_entries(&self) -> Vec<ProviderEntry> {
        let switches = self.switches();
        self.providers
            .lock()
            .expect("providers")
            .values()
            .map(|p| &p.entry)
            .filter(|entry| !switches.provider_deleted(&entry.id))
            .cloned()
            .collect()
    }

    pub fn take_message_id(&self, run_id: &str) -> Option<(String, bool, String)> {
        self.run_live_states.lock().expect("run_live").remove(run_id).map(|st| {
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
            let mut tc = item.get("thinking_capabilities").and_then(Value::as_object).cloned().unwrap_or_default();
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
                    if kind == "responses" && pid != "chatgpt" && m == harness_providers::chatgpt::persistent::MODEL {
                        info["responses_persistent"] = json!(true);
                    }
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
                    let legacy = tc.entry(cap.model_id.clone()).or_insert_with(|| {
                        let mut legacy = info;
                        legacy["supports_effort"] = json!(cap.supported_thinking_levels.len() > 1);
                        legacy
                    });
                    if kind == "responses" && pid != "chatgpt" && m == harness_providers::chatgpt::persistent::MODEL {
                        legacy["responses_persistent"] = json!(true);
                    }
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

        if !self.registry.catalog_list()["items"].as_array().is_none_or(|v| v.is_empty()) {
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

    /// Gives every running session the current models. One session must not keep the others from them, nor turn a
    /// change that is already saved into an error.
    pub(crate) async fn refresh_catalog_sessions(&self) {
        let sessions: Vec<_> = self
            .sessions
            .lock()
            .expect("sessions")
            .iter()
            .map(|(sid, s)| (sid.clone(), s.workspace_id.clone(), s.handle.clone()))
            .collect();
        for (sid, workspace_id, actor) in sessions {
            // An actor that has ended reads the new models when its session is opened again.
            let Ok(snapshot) = actor.snapshot().await else { continue };
            let tier = snapshot.baseline.tier;
            let config = self.load_tier_config(&sid, tier, Some(&workspace_id));
            match config.and_then(|config| Ok((config, self.session_selector(&sid, tier)?))) {
                Ok((mut config, selector)) => {
                    self.keep_selected_model(&selector, &mut config.enabled_pool);
                    let _ = actor.refresh_tier_bindings(config.tier_bindings, config.enabled_pool).await;
                }
                Err(error) => eprintln!("session {sid} keeps its old models: {error}"),
            }
        }
    }
    pub async fn provider_save(&self, device: &Device, params: Value) -> Result<Value> {
        let result = self.registry.provider_save(device, params).await?;
        self.refresh_catalog_sessions().await;
        Ok(result)
    }
    pub async fn provider_check(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let result = self.registry.recheck_provider(params["provider_id"].as_str().ok_or_else(Error::invalid)?).await?;
        self.refresh_catalog_sessions().await;
        Ok(result)
    }

    pub fn model_list(&self, params: Value) -> Value {
        let filter_provider = params.get("provider_id").and_then(Value::as_str);
        let capabilities = self.registry.capabilities();
        let switches = self.registry.switches();
        let items: Vec<Value> = capabilities
            .available_models()
            .into_iter()
            .filter(|m| !switches.provider_deleted(m.provider_id.as_str()))
            .filter(|m| {
                params["include_disabled"].as_bool() == Some(true)
                    || switches.model_enabled(m.provider_id.as_str(), &m.model_id)
            })
            .filter(|m| filter_provider.is_none_or(|p| m.provider_id.as_str() == p))
            .map(|m| {
                let enabled = switches.model_enabled(m.provider_id.as_str(), &m.model_id);
                let mut v = capabilities.pool_item_json(&m);
                v["enabled"] = json!(enabled);
                v
            })
            .collect();
        let global_window = self.registry.global_context_window();
        let mut provider_windows = serde_json::Map::new();
        for entry in self.registry.list_entries() {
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

//! Shared CLI/web model visibility and explicit provider tombstones.
use super::*;
use std::collections::HashSet;

/// Deleted providers and switched-off models. A list reads them once and asks for each of its entries.
#[derive(Default)]
pub(crate) struct Switches {
    deleted_providers: HashSet<String>,
    /// `provider/model`
    disabled_models: HashSet<String>,
}

impl Switches {
    fn load(c: &rusqlite::Connection) -> std::result::Result<Self, harness_store::StoreError> {
        let mut switches = Self::default();
        let mut q = c.prepare_cached(
            "SELECT key, value_json FROM meta WHERE key GLOB 'provider_deleted:*' OR key GLOB 'model_enabled:*'",
        )?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let (key, value): (String, String) = (row.get(0)?, row.get(1)?);
            if let Some(provider) = key.strip_prefix("provider_deleted:") {
                switches.deleted_providers.insert(provider.to_owned());
            } else if let Some(model) = key.strip_prefix("model_enabled:").filter(|_| value == "false") {
                switches.disabled_models.insert(model.to_owned());
            }
        }
        Ok(switches)
    }

    pub(crate) fn provider_deleted(&self, id: &str) -> bool {
        self.deleted_providers.contains(id)
    }

    /// A model is off when its own name or the name of its family is switched off.
    pub(crate) fn model_enabled(&self, provider: &str, model: &str) -> bool {
        let off = |id: &str| self.disabled_models.contains(&format!("{provider}/{id}"));
        !off(model) && !off(harness_providers::fold_model_id(model))
    }

    pub(crate) fn selection_status(&self, provider: &str) -> &'static str {
        if self.provider_deleted(provider) {
            "provider_deleted"
        } else {
            "valid"
        }
    }
}

impl ProviderRegistry {
    pub(crate) fn switches(&self) -> Switches {
        self.store().and_then(|store| store.read_with(Switches::load).ok()).unwrap_or_default()
    }

    pub(crate) fn provider_deleted(&self, id: &str) -> bool {
        self.switches().provider_deleted(id)
    }

    pub(crate) fn model_enabled(&self, provider: &str, model: &str) -> bool {
        self.switches().model_enabled(provider, model)
    }

    pub(crate) fn selection_status(&self, provider: &str) -> &'static str {
        self.switches().selection_status(provider)
    }

    pub fn available_models(&self) -> Vec<ModelPoolItem> {
        let switches = self.switches();
        let mut models = self.all_available_models();
        models.retain(|m| {
            !switches.provider_deleted(m.provider_id.as_str())
                && switches.model_enabled(m.provider_id.as_str(), &m.model_id)
        });
        models
    }
}

impl RuntimeService {
    pub async fn model_set_enabled(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let _guard = self.update_gate.lock().await;
        let provider = params["provider_id"].as_str().ok_or_else(Error::invalid)?;
        let raw_model = params["model_id"].as_str().ok_or_else(Error::invalid)?;
        let table = self.registry.capability_table();
        let canonical = table.get(provider, raw_model).map_or(raw_model, |e| e.model_id.as_str());
        let enabled_param = params.get("enabled").and_then(Value::as_bool);
        let override_param = params.get("override").or_else(|| params.get("capabilities"));
        if params.get("enabled").is_some() && enabled_param.is_none() {
            return Err(Error::invalid());
        }
        if enabled_param.is_none() && override_param.is_none() {
            return Err(Error::invalid());
        }
        let matched = self
            .registry
            .all_available_models()
            .into_iter()
            .find(|m| m.provider_id.as_str() == provider && m.model_id == canonical);
        let model = matched.map(|m| m.model_id).ok_or_else(Error::not_found)?;
        let existing_override = self.registry.meta_model_overrides().get(provider).and_then(|m| m.get(&model)).cloned();
        let override_json = override_param
            .map(|value| -> Result<Option<String>> {
                if value.is_null() {
                    return Ok(None);
                }
                let obj = value.as_object().ok_or_else(Error::invalid)?;
                let mut patch: harness_providers::ModelCapabilityOverride =
                    serde_json::from_value(value.clone()).map_err(|_| Error::invalid())?;
                if let Some(cw) = patch.context_window {
                    context_usage::validate_context_window(cw)?;
                }
                if patch.max_output_tokens.is_some_and(|n| context_usage::validate_output_tokens(n).is_err())
                    || patch.prices.as_ref().is_some_and(|p| !p.valid())
                {
                    return Err(Error::invalid());
                }
                if let Some(prev) = existing_override.as_ref() {
                    if !obj.contains_key("context_window") {
                        patch.context_window = prev.context_window;
                    }
                    if !obj.contains_key("max_output_tokens") {
                        patch.max_output_tokens = prev.max_output_tokens;
                    }
                    if !obj.contains_key("supports_vision") {
                        patch.supports_vision = prev.supports_vision;
                    }
                    if !obj.contains_key("supported_thinking_levels") {
                        patch.supported_thinking_levels = prev.supported_thinking_levels.clone();
                    }
                    if !obj.contains_key("default_thinking") {
                        patch.default_thinking = prev.default_thinking;
                    }
                    if !obj.contains_key("prices") {
                        patch.prices = prev.prices.clone();
                    }
                    if !obj.contains_key("default_cache_ttl_secs") {
                        patch.default_cache_ttl_secs = prev.default_cache_ttl_secs;
                    }
                }
                if patch == harness_providers::ModelCapabilityOverride::default() {
                    return Ok(None);
                }
                Ok(Some(serde_json::to_string(&patch)?))
            })
            .transpose()?;
        let enable_key = format!("model_enabled:{provider}/{model}");
        let override_key = format!("model_capability_override:{provider}/{model}");
        if enabled_param == Some(false) {
            let bound = self.store.read_with(|c| {
                let mut stmt = c.prepare(
                    "SELECT tb.scope, tb.owner_id, w.path_display, tb.primary_model_id                      FROM tier_binding tb LEFT JOIN workspace w ON w.id = tb.owner_id                      WHERE tb.primary_provider_id=?1                      UNION ALL                      SELECT tb.scope, tb.owner_id, w.path_display, tb.fallback_model_id                      FROM tier_binding tb LEFT JOIN workspace w ON w.id = tb.owner_id                      WHERE tb.fallback_provider_id=?1",
                )?;
                let rows = stmt.query_map([provider], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                for row in rows {
                    let (scope, owner_id, path_display, id) = row?;
                    if scope == "project" {
                        let fs_path = path_display
                            .as_deref()
                            .filter(|p| !p.is_empty())
                            .or_else(|| Path::new(&owner_id).is_absolute().then_some(owner_id.as_str()));
                        if let Some(p) = fs_path {
                            if !Path::new(p).is_dir() {
                                continue;
                            }
                        }
                    }
                    if id == model || table.get(provider, &id).is_some_and(|e| e.model_id == model) {
                        return Ok(true);
                    }
                }
                Ok(false)
            })?;
            if bound {
                return Err(Error::rpc(-32019, "MODEL_TIER_BOUND"));
            }
        }
        self.store.write_with(move |tx, _| {
            if let Some(enabled) = enabled_param {
                tx.execute("INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (enable_key, enabled.to_string()))?;
            }
            if let Some(patch) = override_json {
                if let Some(patch) = patch {
                    tx.execute("INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (override_key, patch))?;
                } else {
                    tx.execute("DELETE FROM meta WHERE key=?1", [override_key])?;
                }
            }
            Ok(())
        })?;
        self.refresh_catalog_sessions().await;
        let enabled_now = self.registry.model_enabled(provider, &model);
        let capabilities = self.registry.capabilities();
        let cap = capabilities.table.resolve(provider, capabilities.kind(provider), &model);
        let resolved = capabilities.resolve_context_window(provider, &model);
        Ok(json!({
            "provider_id": provider,
            "model_id": model,
            "enabled": enabled_now,
            "capability": cap,
            "context_window": resolved.tokens,
            "context_window_source": resolved.source.as_str(),
            "context_window_override": capabilities.model_context_window_override(provider, &model),
            "max_output_tokens": cap.map(|c| c.max_output_tokens),
            "max_output_override": capabilities.model_max_output_override(provider, &model),
            "max_output_source": capabilities.max_output_source(provider, &model),
        }))
    }
    pub async fn provider_set_context_window(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let _guard = self.update_gate.lock().await;
        let provider = params["provider_id"].as_str().filter(|s| !s.is_empty()).ok_or_else(Error::invalid)?;
        if self.registry.provider_deleted(provider) {
            return Err(Error::not_found());
        }
        let exists = self.registry.list_entries().into_iter().any(|p| p.id == provider);
        if !exists {
            return Err(Error::not_found());
        }
        let cw_val = params.get("context_window").ok_or_else(Error::invalid)?;
        let stored = if cw_val.is_null() {
            "null".to_owned()
        } else {
            let tokens = cw_val.as_u64().ok_or_else(Error::invalid)?;
            context_usage::validate_context_window(tokens)?.to_string()
        };
        let key = format!("provider_context_window:{provider}");
        self.store.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                (key, stored),
            )?;
            Ok(())
        })?;
        let provider_override = self.registry.provider_context_window_override(provider);
        let global = self.registry.global_context_window();
        let (effective, source) = match provider_override {
            Some(w) => (w, "provider"),
            None => (global, "global"),
        };
        Ok(json!({
            "provider_id": provider,
            "context_window": provider_override,
            "effective_window": effective,
            "source": source
        }))
    }
    pub async fn provider_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let guard = self.update_gate.clone().lock_owned().await;
        let id = params["provider_id"].as_str().ok_or_else(Error::invalid)?.to_owned();
        if id == "chatgpt" {
            return Err(Error::rpc(-32019, "BUILTIN_CHATGPT_PROVIDER_USE_CHATGPT_LOGOUT"));
        }
        // Running/pending actors are checked under the same gate as turn.send, even for force.
        let handles: Vec<_> =
            self.sessions.lock().unwrap().values().map(|s| s.handle.clone()).filter(|h| !h.is_closed()).collect();
        for handle in handles {
            let snap = handle.snapshot().await.map_err(runtime_rpc_error)?;
            if snap.state != harness_runtime::SessionActorState::Idle || snap.pending_turns > 0 {
                return Err(Error::rpc(-32006, "PROVIDER_BUSY"));
            }
        }
        if self.pending_submissions.lock().unwrap().values().any(|n| *n > 0) {
            return Err(Error::rpc(-32006, "PROVIDER_BUSY"));
        }
        if self.store.read_with(|c| {
            Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE state='running')", [], |r| r.get::<_, bool>(0))?)
        })? {
            return Err(Error::rpc(-32006, "PROVIDER_BUSY"));
        }
        let refs=self.store.read_with(|c|{
            let mut out=Vec::new();
            let mut q=c.prepare("SELECT scope,owner_id,tier,primary_provider_id,fallback_provider_id FROM tier_binding WHERE primary_provider_id=?1 OR fallback_provider_id=?1 ORDER BY scope,owner_id,tier")?;
            for r in q.query_map([&id],|r|Ok(json!({"kind":"tier","scope":r.get::<_,String>(0)?,"owner_id":r.get::<_,String>(1)?,"tier":r.get::<_,String>(2)?,"primary":r.get::<_,String>(3)?==id,"fallback":r.get::<_,Option<String>>(4)?.as_deref()==Some(id.as_str())})))? {out.push(r?);}
            let mut q=c.prepare("SELECT id,title FROM session WHERE state<>'deleted' AND (backend_id=?1 OR substr(json_extract(settings_json,'$.explicit_model'),1,length(?1)+1)=?1||'/') ORDER BY id")?;
            for r in q.query_map([&id],|r|Ok(json!({"kind":"session","session_id":r.get::<_,String>(0)?,"title":r.get::<_,String>(1)?})))? {out.push(r?);}
            Ok(out)
        })?;
        if !refs.is_empty() && params["force"].as_bool() != Some(true) {
            return Ok(json!({"deleted":false,"confirmation_required":true,"references":refs}));
        }
        // Key deletion may start a process and holds std mutexes; keep it off the async worker.
        // The gate moves with it, so a dropped request cannot release it while the delete still runs.
        let registry = Arc::clone(&self.registry);
        let delete_id = id.clone();
        crate::blocking(move || {
            let _guard = guard;
            registry.delete_catalog_provider(&delete_id)
        })
        .await?;
        // Do not refresh/re-resolve actors here: their dangling selection must remain visible.
        Ok(
            json!({"deleted":true,"confirmation_required":false,"references":refs,"selection_status":"provider_deleted"}),
        )
    }
    pub(crate) async fn validate_selected_provider(
        &self,
        handle: &SessionActorHandle,
        sid: &str,
        tier: Option<Tier>,
        model: Option<&str>,
    ) -> Result<()> {
        let mut provider = handle.snapshot().await.map_err(runtime_rpc_error)?.active.provider_id.to_string();
        if let Some(tier) = tier {
            let service = self.clone();
            let sid = sid.to_owned();
            let config = crate::blocking(move || service.load_tier_config(&sid, tier, None)).await?;
            if let Some(binding) = config.tier_bindings.iter().find(|binding| binding.tier == tier) {
                provider = binding.primary.provider_id.to_string();
            }
        }
        if let Some((p, _)) = model.and_then(|m| m.split_once('/')) {
            provider = p.into();
        }
        if self.registry.provider_deleted(&provider) {
            return Err(Error::rpc(-32019, "PROVIDER_DELETED_RESELECT"));
        }
        Ok(())
    }
}

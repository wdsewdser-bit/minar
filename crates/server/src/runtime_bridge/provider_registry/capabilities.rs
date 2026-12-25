//! What the models can do, merged from every layer of settings.

use super::*;

type Overrides = BTreeMap<String, BTreeMap<String, ModelCapabilityOverride>>;

/// The capability tables and the overrides behind them. Building them reads the database and copies every model,
/// so an operation takes one snapshot and asks it about as many models as it needs.
pub(crate) struct CapabilitySnapshot<'a> {
    pub(in crate::runtime_bridge) registry: &'a ProviderRegistry,
    providers: Vec<ProviderModels>,
    /// Built-in and discovered data only.
    pub(in crate::runtime_bridge) physical: CapabilityTable,
    /// `physical` with the settings of the user on top: the settings dialog beats the config file.
    pub(crate) table: CapabilityTable,
    stored_overrides: Overrides,
    config_overrides: Overrides,
}

/// A provider that is not deleted, with the models it offers under their own names.
struct ProviderModels {
    id: String,
    kind: String,
    models: BTreeSet<String>,
}

fn kind_of<'a>(providers: &'a [ProviderModels], id: &str) -> &'a str {
    providers.iter().find(|p| p.id == id).map_or("", |p| p.kind.as_str())
}

/// The models that sessions and tiers use already.
pub(crate) struct SavedModels {
    /// Provider and model.
    pairs: Vec<(String, String)>,
    /// `provider/model`. A provider id may contain a slash, so these are matched by prefix.
    explicit: Vec<String>,
}

impl SavedModels {
    pub(crate) fn of<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = &'a str> {
        let pairs = self.pairs.iter().filter(move |(id, _)| id == provider).map(|(_, model)| model.as_str());
        let explicit = self.explicit.iter().filter_map(move |id| id.strip_prefix(provider)?.strip_prefix('/'));
        pairs.chain(explicit)
    }
}

impl ProviderRegistry {
    pub(crate) fn capabilities(&self) -> CapabilitySnapshot<'_> {
        let saved = self.saved_models();
        let ttls = self.cache_keepalive.settings.lock().expect("cache settings").providers.clone();
        let mut physical = CapabilityTable::default();
        physical.set_default_max_output_tokens(self.global_default_max_output_tokens());
        let mut providers = Vec::new();
        for entry in self.list_entries() {
            let state = self.catalog.state_of(&entry.id).unwrap_or_default();
            let mut models = self.runtime_models(&entry.id, &entry.kind, &entry.models, saved.of(&entry.id));
            models
                .extend(state["models"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
            let mut discovered = discovered_capabilities(&state);
            if let Some(adapter) = entry.provider.as_ref().map(|provider| provider.capabilities()) {
                for model in &models {
                    if physical.resolve(&entry.id, &entry.kind, model).is_none() {
                        let caps = discovered.entry(model.clone()).or_default();
                        if caps.supports_vision.is_none() {
                            caps.supports_vision = Some(adapter.supports_vision);
                        }
                        if caps.default_cache_ttl_secs.is_none() && adapter.cache_ttl_secs > 0 {
                            caps.default_cache_ttl_secs = Some(adapter.cache_ttl_secs);
                        }
                    }
                }
            }
            let raw: Vec<String> = models.iter().cloned().collect();
            let ttl = ttls.get(&entry.id).copied().filter(|&ttl| ttl > 0);
            physical.register_or_fold_provider_models(&entry.id, &entry.kind, &raw, &discovered, ttl);
            providers.push(ProviderModels { id: entry.id, kind: entry.kind, models });
        }
        let mut snapshot = CapabilitySnapshot {
            registry: self,
            providers,
            table: physical.clone(),
            physical,
            stored_overrides: self.meta_model_overrides(),
            config_overrides: self.config_model_overrides.lock().expect("config_model_overrides").clone(),
        };
        snapshot.apply_user_settings();
        snapshot
    }

    /// The table with every layer of settings, for a caller that asks nothing else.
    pub fn capability_table(&self) -> CapabilityTable {
        self.capabilities().table
    }

    pub(crate) fn all_available_models(&self) -> Vec<ModelPoolItem> {
        self.capabilities().available_models()
    }

    pub(crate) fn saved_models(&self) -> SavedModels {
        let rows = self.store().and_then(|store| {
            let rows = store.read_with(|c| {
                let mut q = c.prepare(
                    "SELECT backend_id, model_id, CAST(json_extract(settings_json,'$.explicit_model') AS TEXT) FROM session
                     UNION SELECT primary_provider_id, primary_model_id, NULL FROM tier_binding
                     UNION SELECT fallback_provider_id, fallback_model_id, NULL FROM tier_binding",
                )?;
                let text = |row: &rusqlite::Row<'_>, column| row.get::<_, Option<String>>(column);
                let rows = q.query_map([], |row| Ok((text(row, 0)?, text(row, 1)?, text(row, 2)?)))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            });
            rows.ok()
        });
        let mut saved = SavedModels { pairs: Vec::new(), explicit: Vec::new() };
        for (provider, model, explicit) in rows.unwrap_or_default() {
            saved.pairs.extend(provider.zip(model));
            saved.explicit.extend(explicit);
        }
        saved
    }

    /// What the user changed in the settings dialog, by provider and model.
    pub(crate) fn meta_model_overrides(&self) -> Overrides {
        const PREFIX: &str = "model_capability_override:";
        // The key range uses the index. A LIKE pattern reads every row of the table.
        let rows = self.store().and_then(|store| {
            let rows = store.read_with(|c| {
                let mut q = c.prepare("SELECT key, value_json FROM meta WHERE key >= ?1 AND key < ?2")?;
                let rows = q.query_map([PREFIX, "model_capability_override;"], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            });
            rows.ok()
        });
        let mut out = Overrides::new();
        for (key, value) in rows.unwrap_or_default() {
            let Some((provider, model)) = key.strip_prefix(PREFIX).and_then(|rest| rest.split_once('/')) else {
                continue;
            };
            if let Ok(patch) = serde_json::from_str(&value) {
                out.entry(provider.to_owned()).or_default().insert(model.to_owned(), patch);
            }
        }
        out
    }
}

impl CapabilitySnapshot<'_> {
    /// Empty for a provider that is unknown or deleted.
    pub(in crate::runtime_bridge) fn kind(&self, provider: &str) -> &str {
        kind_of(&self.providers, provider)
    }

    fn apply_user_settings(&mut self) {
        let Self { registry, providers, table, stored_overrides, config_overrides, .. } = self;
        let builtin_prices = table.default_prices();

        // Prices of the old decision settings are user settings too. The generated ones are not: they would hide
        // what was discovered later.
        for (key, price) in registry.decision.stored_config().prefetch_prices {
            if builtin_prices.get(&key) == Some(&price) {
                continue;
            }
            if let Some((provider, model)) = key.split_once('/') {
                let patch = ModelCapabilityOverride { prices: Some(price), ..Default::default() };
                table.apply_override(provider, kind_of(providers, provider), model, &patch);
            }
        }

        if let Some(agy) = registry.agy_bridge() {
            // Base rows first, then the wire ids, so that the setting of a single variant wins.
            for wire in [false, true] {
                for (model, &window) in &agy.config().context_windows {
                    if (fold_model_id(model) != model) != wire || window == 0 {
                        continue;
                    }
                    if wire {
                        table.apply_wire_context_window("agy", model, window);
                    } else {
                        let patch = ModelCapabilityOverride { context_window: Some(window), ..Default::default() };
                        table.apply_override("agy", "agy", model, &patch);
                    }
                }
            }
        }

        for layer in [&*config_overrides, &*stored_overrides] {
            for (provider, models) in layer {
                for (model, patch) in models {
                    table.apply_override(provider, kind_of(providers, provider), model, patch);
                }
            }
        }
    }

    /// The name of the model that the settings are stored under.
    pub(in crate::runtime_bridge) fn canonical<'a>(&'a self, provider: &str, model: &'a str) -> &'a str {
        self.table.resolve(provider, self.kind(provider), model).map_or(model, |cap| cap.model_id.as_str())
    }

    /// A number that the user set for one model, under the name in use or the canonical one.
    pub(in crate::runtime_bridge) fn override_of(
        &self,
        provider: &str,
        model: &str,
        field: fn(&ModelCapabilityOverride) -> Option<u64>,
    ) -> Option<u64> {
        let canonical = self.canonical(provider, model);
        [&self.stored_overrides, &self.config_overrides].into_iter().find_map(|layer| {
            let models = layer.get(provider)?;
            let of = |id: &str| models.get(id).and_then(field);
            of(model).or_else(|| of(canonical)).filter(|n| *n > 0)
        })
    }

    pub(crate) fn model_max_output_override(&self, provider: &str, model: &str) -> Option<u64> {
        self.override_of(provider, model, |patch| patch.max_output_tokens)
    }

    pub(crate) fn available_models(&self) -> Vec<ModelPoolItem> {
        let mut items = Vec::new();
        for provider in &self.providers {
            let caps: BTreeMap<_, _> = provider
                .models
                .iter()
                .filter_map(|model| self.table.get(&provider.id, model).map(|cap| (&cap.model_id, cap)))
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

    /// The model as the web UI lists it: every value with the setting it comes from.
    pub(crate) fn pool_item_json(&self, item: &ModelPoolItem) -> Value {
        let (provider, model) = (item.provider_id.as_str(), item.model_id.as_str());
        let mut v = serde_json::to_value(item).unwrap_or(Value::Null);
        if let Some(cap) = self.table.resolve(provider, self.kind(provider), model) {
            v["display_name"] = json!(cap.display_name);
            v["supported_thinking_levels"] = json!(cap.supported_thinking_levels);
            v["default_cache_ttl_secs"] = json!(cap.default_cache_ttl_secs());
            v["source"] = json!(cap.source);
            v["max_output_tokens"] = json!(cap.max_output_tokens);
            v["max_output_source"] = json!(self.max_output_source(provider, model));
            if let Some(tokens) = self.model_max_output_override(provider, model) {
                v["max_output_override"] = json!(tokens);
            }
            if let Some(prices) = &cap.prices {
                v["prices"] = json!(prices);
            }
        }
        let window = self.resolve_context_window(provider, model);
        v["context_window"] = json!(window.tokens);
        v["context_window_source"] = json!(window.source.as_str());
        if let Some(physical) = window.physical_window {
            v["physical_window"] = json!(physical);
        }
        if window.clamped {
            v["clamped"] = json!(true);
        }
        if let Some(tokens) = self.model_context_window_override(provider, model) {
            v["context_window_override"] = json!(tokens);
        }
        v
    }

    /// Where the output limit of a model comes from.
    pub(crate) fn max_output_source(&self, provider: &str, model: &str) -> &'static str {
        if self.model_max_output_override(provider, model).is_some() {
            "override"
        } else if self.table.max_output_is_default(provider, model) {
            "default"
        } else {
            "known"
        }
    }
}

/// What the model lists of a provider say about its models.
fn discovered_capabilities(state: &Value) -> BTreeMap<String, DynamicModelCapabilities> {
    let mut out: BTreeMap<String, DynamicModelCapabilities> = BTreeMap::new();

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
                entry.supports_vision = Some(mods.iter().any(|m| m.as_str() == Some("image")));
            }
            if let Some(name) = val.get("display_name").and_then(Value::as_str) {
                if !name.trim().is_empty() {
                    entry.display_name = Some(name.to_owned());
                }
            }
            if let Some(cw) = val.get("context_window").and_then(Value::as_u64).filter(|&n| n > 0) {
                entry.context_window = Some(cw);
            }
            if let Some(mot) = val.get("max_output_tokens").and_then(Value::as_u64).filter(|&n| n > 0) {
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

//! Tier, feature, and per-session model settings and updates.

use super::*;
use harness_types::tiers::UltraDefaultTiers;

pub(super) fn ultra_default_tiers(store: &Store) -> Result<UltraDefaultTiers> {
    let saved: Option<String> = store.read_with(|c| {
        Ok(c.query_row(
            "SELECT (SELECT json_extract(body_json, '$.ultra_default_tiers') FROM config_entry
                 WHERE scope='machine' AND owner_id='default')",
            [],
            |row| row.get(0),
        )?)
    })?;
    Ok(saved.map(|s| serde_json::from_str(&s)).transpose()?.unwrap_or_default())
}

impl RuntimeService {
    /// Drops a session's runtime after a settings apply failure, stopping it first so the
    /// old actor and its job worker do not keep running detached. The next use rebuilds it
    /// from the persisted settings.
    async fn stop_and_drop_session(&self, session_id: &str) {
        let removed = self.sessions.lock().expect("sessions").remove(session_id);
        if let Some(state) = removed {
            state._job_notifications.shutdown().await;
            let _ = state.handle.shutdown().await;
        }
    }

    pub(super) fn seed_tiers_if_empty(&self) -> Result<()> {
        let count: i64 = self.store.read_with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM tier_binding WHERE scope='machine' AND owner_id='default'",
                [],
                |r| r.get(0),
            )?)
        })?;
        let workbuddy_ready = self.registry.catalog_list()["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|p| p["provider_id"] == "workbuddy"));
        if workbuddy_ready {
            self.store.write_with(|tx,_| {
                let done:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key='w16d_workbuddy_low_v18')",[],|r|r.get(0))?;
                if !done {
                    let backup:String=tx.query_row("SELECT COALESCE(json_group_array(json_object('provider',primary_provider_id,'model',primary_model_id)),'[]') FROM tier_binding WHERE tier='low'",[],|r|r.get(0))?;
                    tx.execute("INSERT INTO meta VALUES ('w16d_workbuddy_low_v18',?1)",[backup])?;
                    tx.execute("UPDATE tier_binding SET primary_provider_id='workbuddy',primary_model_id='deepseek-v4.1-flash',default_thinking='off',fallback_provider_id=NULL,fallback_model_id=NULL,fallback_thinking=NULL WHERE scope='machine' AND owner_id='default' AND tier='low' AND primary_provider_id='command' AND primary_model_id='deepseek/deepseek-v4.1-flash' AND default_thinking='off' AND fallback_provider_id IS NULL AND fallback_model_id IS NULL AND fallback_thinking IS NULL",[])?;
                }
                Ok(())
            })?;
        }
        let catalog_ready = self.registry.catalog_list()["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|p| p["provider_id"] == "command"));
        let migrated: bool = self.store.read_with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key='w16d_machine_tiers' AND value_json='17')",
                [],
                |r| r.get(0),
            )?)
        })?;
        let migrate = catalog_ready && !migrated;
        if count > 0 && !migrate {
            return Ok(());
        }
        let bindings = self.default_bindings.lock().expect("tiers").clone();
        let now = auth::now_ms();
        self.store.write_with(move |tx, _| {
            if migrate {
                // 保存旧档位快照再迁移，避免 DB 缓存盖住已迁移的 config.json / Back up bindings before migration so DB cache cannot mask migrated config.
                let backup:String=tx.query_row("SELECT COALESCE(json_group_array(json_object('scope',scope,'owner_id',owner_id,'tier',tier,'primary_provider_id',primary_provider_id,'primary_model_id',primary_model_id,'default_thinking',default_thinking,'fallback_provider_id',fallback_provider_id,'fallback_model_id',fallback_model_id,'fallback_thinking',fallback_thinking)), '[]') FROM tier_binding WHERE scope='machine' AND owner_id='default'",[],|r|r.get(0))?;
                tx.execute("INSERT INTO meta(key,value_json) VALUES ('w16d_machine_tiers_backup',?1) ON CONFLICT(key) DO NOTHING",[backup])?;
                // Preserve user bindings; fill only missing tiers below.
                tx.execute("INSERT INTO meta(key,value_json) VALUES ('w16d_machine_tiers','17') ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[])?;
            }
            for binding in &bindings {
                tx.execute(
                    "INSERT OR IGNORE INTO tier_binding (
                        scope, owner_id, tier, primary_provider_id, primary_model_id,
                        default_thinking, fallback_provider_id, fallback_model_id,
                        fallback_thinking, updated_at_ms
                    ) VALUES ('machine', 'default', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    (
                        tier_to_str(binding.tier),
                        binding.primary.provider_id.as_str(),
                        &binding.primary.model_id,
                        thinking_to_str(binding.primary.default_thinking),
                        binding.fallback.as_ref().map(|f| f.provider_id.as_str()),
                        binding.fallback.as_ref().map(|f| f.model_id.as_str()),
                        binding
                            .fallback
                            .as_ref()
                            .map(|f| thinking_to_str(f.default_thinking)),
                        now,
                    ),
                )?;
                if migrate {tx.execute("UPDATE tier_binding SET primary_provider_id=?1,primary_model_id=?2,default_thinking=?3,fallback_provider_id=?4,fallback_model_id=?5,fallback_thinking=?6 WHERE scope='project' AND tier=?7 AND (primary_provider_id='workbuddy' OR fallback_provider_id='workbuddy')",(binding.primary.provider_id.as_str(),&binding.primary.model_id,thinking_to_str(binding.primary.default_thinking),binding.fallback.as_ref().map(|f|f.provider_id.as_str()),binding.fallback.as_ref().map(|f|f.model_id.as_str()),binding.fallback.as_ref().map(|f|thinking_to_str(f.default_thinking)),tier_to_str(binding.tier)))?;}
            }
            Ok(())
        })?;
        Ok(())
    }

    pub(crate) fn load_tier_config(
        &self,
        session_id: &str,
        baseline_tier: Tier,
        workspace_id: Option<&str>,
    ) -> Result<TierRouterConfig> {
        let base_bindings = self.default_bindings.lock().expect("tiers").clone();
        let ws = workspace_id.map(str::to_owned);
        let rows: Vec<(String, String, String, String, Option<String>, Option<String>, Option<String>)> =
            self.store.read_with(move |c| {
                let mut out = Vec::new();
                let mut q = c.prepare(
                    "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                        fallback_provider_id, fallback_model_id, fallback_thinking
                 FROM tier_binding WHERE scope='machine' AND owner_id='default'",
                )?;
                let mut r = q.query([])?;
                while let Some(row) = r.next()? {
                    out.push((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ));
                }
                if let Some(ws_id) = ws {
                    let mut qp = c.prepare(
                        "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                            fallback_provider_id, fallback_model_id, fallback_thinking
                     FROM tier_binding WHERE scope='project' AND owner_id=?1",
                    )?;
                    let mut rp = qp.query([ws_id])?;
                    while let Some(row) = rp.next()? {
                        out.push((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ));
                    }
                }
                Ok(out)
            })?;

        let mut map: BTreeMap<Tier, TierBindingInfo> = base_bindings.into_iter().map(|b| (b.tier, b)).collect();
        for row in rows {
            let binding = Self::decode_tier_binding(row)?;
            map.insert(binding.tier, binding);
        }
        Ok(TierRouterConfig {
            session_id: SessionId::new(session_id),
            baseline_tier,
            tier_bindings: map.into_values().collect(),
            enabled_pool: self.registry.available_models(),
        })
    }

    pub(super) fn load_features(&self, scope: &str, owner_id: &str) -> Result<HarnessFeatures> {
        if scope == "session" {
            let s: Option<String> = self.store.read_with(|c| {
                let mut q = c.prepare("SELECT features_json FROM session WHERE id=?1")?;
                let mut r = q.query([owner_id])?;
                Ok(if let Some(row) = r.next()? { Some(row.get(0)?) } else { None })
            })?;
            let json_str = s.ok_or_else(Error::not_found)?;
            let mut features: HarnessFeatures = serde_json::from_str(&json_str)?;
            let machine = self.load_features("machine", "default")?;
            // `enable_mistake_notes` is a single universal global switch across all sessions/channels.
            features.enable_mistake_notes = machine.enable_mistake_notes;
            // Machine-level `agy_gateway` applies to existing sessions as well as newly created ones.
            features.agy_gateway |= machine.agy_gateway;
            return Ok(features);
        }
        let s: Option<String> = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT json_extract(body_json, '$.features') FROM config_entry WHERE scope=?1 AND owner_id=?2",
            )?;
            let mut r = q.query((scope, owner_id))?;
            Ok(if let Some(row) = r.next()? { row.get(0)? } else { None })
        })?;
        match s {
            Some(j) => Ok(serde_json::from_str(&j)?),
            None => Ok(HarnessFeatures::ultra_saver()),
        }
    }

    pub(super) fn session_selector(
        &self,
        session_id: &str,
        tier: Tier,
        patch: Option<&Value>,
    ) -> Result<harness_types::ModelSelector> {
        let settings: String = self.store.read_with(|c| {
            Ok(c.query_row("SELECT settings_json FROM session WHERE id=?1", [session_id], |r| r.get(0))?)
        })?;
        let mut settings: Value = serde_json::from_str(&settings)?;
        if let Some(patch) = patch {
            for key in ["explicit_model", "thinking"] {
                if let Some(value) = patch.get(key) {
                    settings[key] = value.clone();
                }
            }
        }
        parse_session_selector(&settings, tier)
    }

    fn decode_tier_binding(
        row: (String, String, String, String, Option<String>, Option<String>, Option<String>),
    ) -> Result<TierBindingInfo> {
        let (tier, p_prov, p_mod, p_th, f_prov, f_mod, f_th) = row;
        let primary = TierBindingTarget {
            provider_id: ProviderId::new(p_prov),
            model_id: p_mod,
            default_thinking: parse_thinking(&p_th)?,
        };
        let fallback = match (f_prov, f_mod, f_th) {
            (Some(fp), Some(fm), Some(ft)) => Some(TierBindingTarget {
                provider_id: ProviderId::new(fp),
                model_id: fm,
                default_thinking: parse_thinking(&ft)?,
            }),
            _ => None,
        };
        Ok(TierBindingInfo { tier: parse_tier(&tier)?, primary, fallback })
    }

    pub fn tier_list(&self) -> Result<Value> {
        self.tier_list_for_workspace(None)
    }

    pub fn tier_list_for_workspace(&self, workspace: Option<&str>) -> Result<Value> {
        let cfg = self.load_tier_config("_list", Tier::Med, None)?;
        let mut tiers = serde_json::to_value(cfg.tier_bindings)?;
        let mut project_tiers = serde_json::to_value(if let Some(workspace) = workspace {
            let rows = self.store.read_with(|c| {
                let mut q = c.prepare(
                    "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                            fallback_provider_id, fallback_model_id, fallback_thinking
                     FROM tier_binding WHERE scope='project' AND owner_id=?1 ORDER BY tier",
                )?;
                let rows = q.query_map([workspace], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })?;
            rows.into_iter().map(Self::decode_tier_binding).collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        })?;
        for tier in tiers.as_array_mut().into_iter().flatten().chain(project_tiers.as_array_mut().into_iter().flatten())
        {
            for key in ["primary", "fallback"] {
                if let Some(id) = tier[key]["provider_id"].as_str().map(str::to_owned) {
                    tier[key]["selection_status"] = json!(self.registry.selection_status(&id));
                }
            }
        }
        let table = self.registry.capability_table();
        let available_models: Vec<Value> =
            cfg.enabled_pool.iter().map(|m| self.registry.model_pool_item_json(m, &table)).collect();
        let mut result = json!({"tiers":tiers,"available_models":available_models});
        if workspace.is_some() {
            result["project_tiers"] = project_tiers;
        }
        Ok(result)
    }

    pub async fn tier_set(&self, device: &Device, params: Value) -> Result<Value> {
        let _guard = self.update_gate.lock().await;
        let cmd = parse_idempotent_command(device, "tier.set", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| *s == "machine" || *s == "project")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let owner_id = if scope == "machine" {
            "default".to_owned()
        } else {
            params
                .get("id")
                .or_else(|| params.get("owner_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned()
        };
        let tier_s = params.get("tier").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let _tier = parse_tier(&tier_s)?;
        let primary: TierBindingTarget =
            serde_json::from_value(params.get("primary").cloned().ok_or_else(Error::invalid)?)?;
        let fallback: Option<TierBindingTarget> =
            params.get("fallback").filter(|v| !v.is_null()).cloned().map(serde_json::from_value).transpose()?;

        for target in std::iter::once(&primary).chain(fallback.iter()) {
            if target.default_thinking == ThinkingLevel::Persistent {
                return Err(Error::rpc(-32019, "PERSISTENT_IS_SESSION_ONLY"));
            }
            if self.registry.provider_deleted(target.provider_id.as_str()) {
                return Err(Error::rpc(-32016, "PROVIDER_DELETED_RESELECT"));
            }
            if !self.registry.model_enabled(target.provider_id.as_str(), &target.model_id) {
                return Err(Error::rpc(-32017, "MODEL_DISABLED"));
            }
        }
        let now = auth::now_ms();
        let p_prov = primary.provider_id.as_str().to_owned();
        let p_mod = primary.model_id.clone();
        let p_th = thinking_to_str(primary.default_thinking).to_owned();
        let f_prov = fallback.as_ref().map(|f| f.provider_id.as_str().to_owned());
        let f_mod = fallback.as_ref().map(|f| f.model_id.clone());
        let f_th = fallback.as_ref().map(|f| thinking_to_str(f.default_thinking).to_owned());

        let acceptance = json!({ "revision": now.to_string() });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let sc = scope.clone();
        let oid = owner_id.clone();
        let tier_col = tier_s.clone();

        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                return Ok(prev);
            }
            tx.execute(
                "INSERT INTO tier_binding (
                    scope, owner_id, tier, primary_provider_id, primary_model_id,
                    default_thinking, fallback_provider_id, fallback_model_id,
                    fallback_thinking, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(scope, owner_id, tier) DO UPDATE SET
                    primary_provider_id = excluded.primary_provider_id,
                    primary_model_id = excluded.primary_model_id,
                    default_thinking = excluded.default_thinking,
                    fallback_provider_id = excluded.fallback_provider_id,
                    fallback_model_id = excluded.fallback_model_id,
                    fallback_thinking = excluded.fallback_thinking,
                    updated_at_ms = excluded.updated_at_ms",
                (&sc, &oid, &tier_col, &p_prov, &p_mod, &p_th, &f_prov, &f_mod, &f_th, now),
            )?;
            let gseq: u64 =
                tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                    r.get(0)
                })?;
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?;

        // 按作用域与继承关系刷新受影响存活 Actor 的完整四档绑定表
        // Refresh full 4-tier bindings for affected active SessionActors respecting scope inheritance.
        let targets: Vec<(String, String, SessionActorHandle)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(_, st)| scope == "machine" || st.workspace_id == owner_id)
                .map(|(sid, st)| (sid.clone(), st.workspace_id.clone(), st.handle.clone()))
                .collect()
        };
        for (sid, ws_id, handle) in targets {
            if let Ok(snap) = handle.snapshot().await {
                if let Ok(mut cfg) = self.load_tier_config(&sid, snap.baseline.tier, Some(&ws_id)) {
                    // 刷新绑定后按会话持久选择（explicit_model/thinking）重新解析，避免被档位默认值覆盖。
                    // Re-apply the session's persisted selector after refreshing bindings so explicit
                    // model/thinking survive an unrelated tier rebinding.
                    let applied = match self.session_selector(&sid, snap.baseline.tier, None) {
                        Ok(selector) => {
                            self.keep_selected_model(&selector, &mut cfg.enabled_pool);
                            match handle.refresh_tier_bindings(cfg.tier_bindings, cfg.enabled_pool).await {
                                Ok(()) => handle.update_baseline(selector).await.map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            }
                        }
                        Err(e) => Err(e.to_string()),
                    };
                    if let Err(e) = applied {
                        record_runtime_error(&self.dispatcher, &sid, None, "tier.set.apply", &e);
                        self.stop_and_drop_session(&sid).await;
                    }
                }
            }
        }

        Ok(out)
    }

    pub fn features_get(&self, params: Value) -> Result<Value> {
        // Switches live on the machine or on one session. Nothing reads a project layer, so it is refused instead of pretended.
        let scope = match params.get("scope") {
            None | Some(Value::Null) => "machine",
            Some(v) => v.as_str().filter(|s| matches!(*s, "machine" | "session")).ok_or_else(Error::invalid)?,
        };
        let owner_id = if scope == "machine" {
            "default"
        } else {
            params.get("id").and_then(Value::as_str).ok_or_else(Error::invalid)?
        };
        let features = self.load_features(scope, owner_id)?;
        let active_preset = features.matching_preset();
        let mut out = json!({
            "features": features,
            "active_preset": active_preset,
        });
        if scope == "machine" {
            let makefun = auto_makefun::settings(&self.store)?;
            out["auto_makefun"] = json!(makefun);
            out["auto_makefun"]["effective_root"] = json!(makefun.effective_root()?);
            self.makefun_status(&mut out["auto_makefun"])?;
            out["ultra_default_tiers"] = json!(ultra_default_tiers(&self.store)?);
            out["model_overrides"] = json!(self.registry.meta_model_overrides());
            out["global_context_window"] = json!(self.registry.global_context_window());
            out["default_max_output_tokens"] = json!(self.registry.global_default_max_output_tokens());
        }
        Ok(out)
    }

    pub async fn features_set(&self, device: &Device, params: Value) -> Result<Value> {
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "machine" | "session"))
            .ok_or_else(Error::invalid)?
            .to_owned();
        if scope == "session" {
            device.require(harness_types::DeviceScope::Send)?;
        } else {
            device.require(harness_types::DeviceScope::Manage)?;
        }
        // Serialize with session.update through commit and live application; a machine change also rewrites session features.
        let _update_guard = self.update_gate.lock().await;
        let cmd = parse_idempotent_command(device, "features.set", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let owner_id = if scope == "machine" {
            "default".to_owned()
        } else {
            params
                .get("id")
                .or_else(|| params.get("owner_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned()
        };

        let makefun = params
            .get("auto_makefun")
            .map(|value| {
                if scope != "machine" {
                    return Err(Error::invalid());
                }
                device.require(harness_types::DeviceScope::Send)?;
                let config = auto_makefun::Settings::parse(value)?;
                self.validate_makefun(&config)?;
                Ok(config)
            })
            .transpose()?;
        let makefun_changed = makefun.is_some();
        let ultra_tiers = params
            .get("ultra_default_tiers")
            .map(|value| {
                if scope != "machine" {
                    return Err(Error::invalid());
                }
                serde_json::from_value::<UltraDefaultTiers>(value.clone()).map_err(|_| Error::invalid())
            })
            .transpose()?;
        let mut features = self.load_features(&scope, &owner_id)?;
        let initial_browser = features.enable_browser;
        let initial = features.clone();
        if let Some(preset_val) = params.get("preset").filter(|v| !v.is_null()) {
            let preset: FeaturePreset = serde_json::from_value(preset_val.clone())?;
            features = HarnessFeatures::from_preset(preset);
        }
        if let Some(patch_val) = params.get("patch").filter(|v| !v.is_null()) {
            let patch: HarnessFeaturesPatch = serde_json::from_value(patch_val.clone())?;
            features.apply_patch(&patch);
        }
        let mut next_global_window: Option<Option<u64>> = None;
        let mut next_default_output: Option<Option<u64>> = None;
        if scope == "machine" {
            if let Some(v) = params.get("default_max_output_tokens") {
                if v.is_null() {
                    next_default_output = Some(None);
                } else {
                    let tokens = v.as_u64().ok_or_else(Error::invalid)?;
                    next_default_output = Some(Some(context_usage::validate_output_tokens(tokens)?));
                }
            }
            if let Some(gw) = params.get("global_context_window") {
                if gw.is_null() {
                    next_global_window = Some(None);
                } else {
                    let tokens = gw.as_u64().ok_or_else(Error::invalid)?;
                    next_global_window = Some(Some(context_usage::validate_context_window(tokens)?));
                }
            }
        }

        let mut model_override_ops: Vec<(String, Option<String>)> = Vec::new();
        if scope == "machine" {
            if let Some(overrides) = params.get("model_overrides").and_then(Value::as_object) {
                let table = self.registry.capability_table();
                for (key_pair, val) in overrides {
                    let Some((prov, mod_id)) = key_pair.split_once('/') else {
                        return Err(Error::invalid());
                    };
                    let canonical = table.get(prov, mod_id).map_or(mod_id, |e| e.model_id.as_str());
                    let meta_key = format!("model_capability_override:{prov}/{canonical}");
                    if val.is_null() {
                        model_override_ops.push((meta_key, None));
                    } else {
                        let patch: harness_providers::ModelCapabilityOverride =
                            serde_json::from_value(val.clone()).map_err(|_| Error::invalid())?;
                        if patch.context_window == Some(0)
                            || patch.max_output_tokens == Some(0)
                            || patch.prices.as_ref().is_some_and(|p| !p.valid())
                        {
                            return Err(Error::invalid());
                        }
                        model_override_ops.push((meta_key, Some(serde_json::to_string(&patch)?)));
                    }
                }
            }
        }
        let has_model_overrides = !model_override_ops.is_empty();

        if scope == "session" {
            browser::validate_feature_change(initial_browser, &features)?;
        }

        let now = auth::now_ms();
        let acceptance = json!({
            "revision": now.to_string(),
            "next_epoch_required": false,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();

        let out = if scope == "session" {
            let sid = owner_id.clone();
            let f_str = serde_json::to_string(&features)?;
            let f_val = serde_json::to_value(&features)?;
            let evt_id = format!("evt_{}", auth::random_secret()?);
            let payload_str = serde_json::to_string(&json!({
                "session_id": sid,
                "patch": { "features": f_val },
                "revision_reason": "features.set",
            }))?;
            self.dispatcher.commit(move |store| {
                store
                    .write_with(move |tx, _| {
                        if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                            return Ok(prev);
                        }
                        let current_seq: i64 =
                            tx.query_row("SELECT last_seq FROM stream WHERE id = ?1", [&sid], |r| r.get(0))?;
                        let next_seq = current_seq + 1;
                        tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", (next_seq, &sid))?;
                        tx.execute(
                            "UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3",
                            (&f_str, now, &sid),
                        )?;
                        tx.execute(
                            "INSERT INTO event (
                                event_id, stream_id, seq, type, event_version, at_ms, payload_json
                             ) VALUES (?1, ?2, ?3, 'session.changed', 1, ?4, ?5)",
                            (&evt_id, &sid, next_seq, now, &payload_str),
                        )?;
                        let gseq = tx.last_insert_rowid() as u64;
                        insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                        Ok(acceptance)
                    })
                    .map_err(Error::from)
            })?
        } else {
            let sc = scope.clone();
            let oid = owner_id.clone();
            let f_val = serde_json::to_value(&features)?;
            let sync_agy_gateway_off = scope == "machine" && initial.agy_gateway && !features.agy_gateway;
            let (follow, old, new) = (scope == "machine" && initial != features, initial.clone(), features.clone());
            self.store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                    return Ok(prev);
                }
                if let Some(gw_opt) = next_global_window {
                    match gw_opt {
                        Some(valid) => {
                            tx.execute(
                                "INSERT INTO meta(key,value_json) VALUES('global_context_window',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                                [valid.to_string()],
                            )?;
                        }
                        None => {
                            tx.execute("DELETE FROM meta WHERE key='global_context_window'", [])?;
                        }
                    }
                }
                if let Some(out_opt) = next_default_output {
                    match out_opt {
                        Some(valid) => {
                            tx.execute(
                                "INSERT INTO meta(key,value_json) VALUES('default_max_output_tokens',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                                [valid.to_string()],
                            )?;
                        }
                        None => {
                            tx.execute("DELETE FROM meta WHERE key='default_max_output_tokens'", [])?;
                        }
                    }
                }
                for (meta_key, raw_opt) in model_override_ops {
                    match raw_opt {
                        Some(raw_json) => {
                            tx.execute(
                                "INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                                (meta_key, raw_json),
                            )?;
                        }
                        None => {
                            tx.execute("DELETE FROM meta WHERE key=?1", [meta_key])?;
                        }
                    }
                }
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT body_json FROM config_entry WHERE scope=?1 AND owner_id=?2",
                        (&sc, &oid),
                        |r| r.get(0),
                    )
                    .ok();
                let mut body: Value = existing
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("features".to_owned(), f_val);
                    if let Some(config) = makefun {
                        if config.enabled && !obj.get("auto_makefun").is_some_and(|v| v["enabled"] == true) {
                            // Durable one-shot request, consumed once even across hot GO.
                            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES ('makefun:slot','-1')", [])?;
                        }
                        obj.insert("makefun_owner".into(), json!(cmd_clone.device_id.as_str()));
                        obj.insert("auto_makefun".into(), json!(config));
                        automation::sync_legacy_makefun_in_tx(
                            tx,
                            &config,
                            Some(cmd_clone.device_id.as_str().to_owned()),
                        )?;
                    }
                    if let Some(tiers) = ultra_tiers {
                        obj.insert("ultra_default_tiers".to_owned(), json!(tiers));
                    }
                }
                let body_str = serde_json::to_string(&body)?;
                tx.execute(
                    "INSERT INTO config_entry (scope, owner_id, revision, body_json)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(scope, owner_id) DO UPDATE SET
                        revision = config_entry.revision + 1,
                        body_json = excluded.body_json",
                    (&sc, &oid, &body_str),
                )?;
                if follow {
                    // 子代理的开关由父会话派发时定下，不跟随 / Subagents keep what their parent dispatched them with.
                    let sessions = tx.prepare("SELECT id, features_json FROM session WHERE parent_session_id IS NULL AND state<>'deleted'")?
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                        .collect::<std::result::Result<Vec<_>, _>>()?;
                    for (id, stored) in sessions {
                        let Ok(mut mine) = serde_json::from_str::<HarnessFeatures>(&stored) else { continue };
                        let before = mine.clone();
                        mine.follow_machine(&old, &new);
                        if mine != before {
                            tx.execute("UPDATE session SET features_json=?1 WHERE id=?2", (serde_json::to_string(&mine)?, id))?;
                        }
                    }
                }
                if sync_agy_gateway_off {
                    tx.execute(
                        "UPDATE session SET features_json = json_remove(features_json, '$.agy_gateway')
                         WHERE json_extract(features_json, '$.agy_gateway') IS NOT NULL",
                        [],
                    )?;
                }
                let gseq: u64 = tx.query_row(
                    "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                    [],
                    |r| r.get(0),
                )?;
                insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                Ok(acceptance)
            })?
        };

        if scope == "machine" {
            if makefun_changed {
                self.registry.makefun.wake.notify_one();
            }
            if features != initial {
                let live: Vec<(String, HarnessFeatures)> = self
                    .sessions
                    .lock()
                    .expect("sessions")
                    .iter()
                    .map(|(id, st)| {
                        let mut mine = st.features.lock().expect("features").clone();
                        if st.session_tool_runner.api_child.is_none() {
                            mine.follow_machine(&initial, &features);
                        } else if features.agy_gateway != initial.agy_gateway {
                            mine.agy_gateway = features.agy_gateway;
                        }
                        (id.clone(), mine)
                    })
                    .collect();
                for (id, mine) in live {
                    self.apply_live_features(&id, mine).await;
                }
            }
            if has_model_overrides {
                self.refresh_catalog_sessions().await?;
            }
        }
        if scope == "session" {
            self.apply_live_features(&owner_id, features).await;
        }

        Ok(out)
    }

    /// 已提交的开关送到运行中的会话 / Push committed features into a live session.
    async fn apply_live_features(&self, session_id: &str, features: HarnessFeatures) {
        self.apply_agy_resident_setting(session_id, &features);
        let mcp = self.registry.agy_mcp();
        mcp.set_subagents_enabled(session_id, features.enable_subagents);
        mcp.set_skeletal_handoff_enabled(session_id, features.enable_skeletal_handoff);
        let actor = self.sessions.lock().expect("sessions").get(session_id).map(|st| {
            *st.features.lock().expect("features") = features.clone();
            st.handle.clone()
        });
        if let Some(actor) = actor {
            let _ = actor.update_features(features).await;
        }
    }

    fn apply_agy_resident_setting(&self, session_id: &str, features: &HarnessFeatures) {
        if let Some(agy) = self.registry.agy_bridge() {
            agy.set_resident_enabled(session_id, features.agy_resident);
        }
    }

    pub async fn session_update(&self, device: &Device, params: Value) -> Result<Value> {
        let _update_guard = self.update_gate.lock().await;
        if params.get("patch").and_then(|p| p.get(session_constraint::KEY)).is_some() {
            // A model, read/view device, or send-only device cannot promote text into an active rule.
            device.require(harness_types::DeviceScope::Send)?;
            device.require(harness_types::DeviceScope::Manage)?;
        }
        let cmd = parse_idempotent_command(device, "session.update", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let expected_seq =
            params.get("expected_seq").and_then(Value::as_str).map(decimal).transpose()?.ok_or_else(Error::invalid)?;
        self.reject_while_rewinding(&session_id)?;
        let mut patch = params.get("patch").cloned().ok_or_else(Error::invalid)?;
        let patch_obj = patch.as_object().ok_or_else(Error::invalid)?;
        let constraint_upd = patch_obj
            .get(session_constraint::KEY)
            .map(|raw| {
                if patch_obj.len() != 1 {
                    return Err(Error::invalid());
                }
                session_constraint::parse_patch(raw)
            })
            .transpose()?;
        let constraint_touched = constraint_upd.is_some();
        let ultra_upd = patch_obj.get("ultra").map(|v| v.as_bool().ok_or_else(Error::invalid)).transpose()?;
        let selector_patch =
            ["baseline_tier", "explicit_model", "thinking"].iter().any(|key| patch_obj.contains_key(*key));
        let (selection_json, selection_changed) = if selector_patch || patch_obj.contains_key("auto_tier_selection") {
            let previous = auto_selection::load(&self.store, &session_id).ok_or_else(Error::not_found)?;
            let mut selection = patch
                .get("auto_tier_selection")
                .cloned()
                .map(serde_json::from_value::<harness_types::auto_tier::AutoSelection>)
                .transpose()?
                .unwrap_or_else(|| previous.clone());
            // Concrete selector changes explicitly lock that dimension and remember its fallback baseline.
            if let Some(t) = patch.get("baseline_tier").and_then(Value::as_str) {
                selection.tier_auto = false;
                selection.effort_auto = false;
                selection.baseline_tier = parse_tier(t)?;
            }
            if let Some(e) = patch.get("thinking").and_then(Value::as_str) {
                selection.effort_auto = false;
                selection.tier_auto = false;
                selection.baseline_effort = parse_thinking(e)?;
            }
            if patch.get("explicit_model").is_some_and(|v| !v.is_null()) {
                selection.tier_auto = false;
            }
            patch["auto_tier_selection"] = serde_json::to_value(&selection)?;
            let changed = selection != previous;
            (Some(serde_json::to_string(&selection)?), changed)
        } else {
            (None, false)
        };
        let patch_obj = patch.as_object().ok_or_else(Error::invalid)?;

        // 检查未装配字段：凡不支持的字段直接拒绝，不伪造 session.changed；-32007 只留给没有装配的方法
        // Reject unimplemented patch keys instead of emitting a fake session.changed event; -32007 is only for unwired methods.
        for key in patch_obj.keys() {
            if !matches!(
                key.as_str(),
                "title"
                    | "baseline_tier"
                    | "explicit_model"
                    | "thinking"
                    | "features_patch"
                    | "policy_id"
                    | "archived"
                    | "auto_tier_selection"
                    | "ultra"
                    | session_constraint::KEY
            ) {
                return Err(Error::rpc(-32019, "PATCH_FIELD_UNSUPPORTED"));
            }
        }

        if sessions::is_child_session(&self.store, &session_id)? {
            return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
        }
        let handle =
            if selector_patch { Some(self.ensure_session(&session_id)?) } else { self.live_handle(&session_id) };
        let now = auth::now_ms();

        let title_upd = patch_obj.get("title").and_then(Value::as_str).map(str::to_owned);
        let tier_upd = patch_obj
            .get("baseline_tier")
            .and_then(Value::as_str)
            .map(|s| parse_tier(s).map(|t| (s.to_owned(), t)))
            .transpose()?;
        let features_upd = if let Some(fp) = patch_obj.get("features_patch") {
            let mut f = self.load_features("session", &session_id)?;
            let parsed: HarnessFeaturesPatch = serde_json::from_value(fp.clone())?;
            let initial_browser = f.enable_browser;
            f.apply_patch(&parsed);
            browser::validate_feature_change(initial_browser, &f)?;
            Some(f)
        } else {
            None
        };
        let policy_upd = patch_obj.get("policy_id").and_then(Value::as_str).map(str::to_owned);
        require_policy_scope(device, policy_upd.as_deref())?;
        let (selector, model_write, agy_prewarm_model, selector_changed) = if !selector_patch {
            (None, None, None, false)
        } else {
            let (baseline, workspace_id): (String, String) = self.store.read_with(|c| {
                Ok(c.query_row("SELECT baseline_tier, workspace_id FROM session WHERE id=?1", [&session_id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?)
            })?;
            let previous = self.session_selector(&session_id, parse_tier(&baseline)?, None)?;
            let tier = tier_upd.as_ref().map(|(_, t)| *t).unwrap_or(parse_tier(&baseline)?);
            let selector = self.session_selector(&session_id, tier, Some(&patch))?;
            let changed = selector.tier != previous.tier
                || selector.explicit_model != previous.explicit_model
                || selector.thinking != previous.thinking;
            let mut validation_router =
                TierRouter::new(self.load_tier_config(&session_id, tier, Some(&workspace_id))?)
                    .map_err(|_| Error::invalid())?;
            validation_router.update_baseline(selector.clone()).map_err(|_| Error::invalid())?;
            let settings_str = serde_json::to_string(&selector)?;
            let selected = validation_router.baseline().clone();
            let agy_prewarm_model = (selected.provider_id.as_str() == "agy").then(|| {
                self.registry.capability_table().expand_model(
                    selected.provider_id.as_str(),
                    "agy",
                    &selected.model_id,
                    selected.thinking,
                )
            });
            if self.registry.provider_deleted(selected.provider_id.as_str()) {
                return Err(Error::rpc(-32016, "PROVIDER_DELETED_RESELECT"));
            }
            (Some(selector), Some((settings_str, selected)), agy_prewarm_model, changed)
        };
        let archived_upd = patch_obj.get("archived").and_then(Value::as_bool);
        if constraint_touched && sessions::is_archived(&self.store, &session_id)? {
            return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
        }
        let require_idle = constraint_touched || archived_upd == Some(true);
        if require_idle {
            if self.pending_submissions.lock().expect("pending").get(&session_id).copied().unwrap_or(0) > 0 {
                return Err(Error::rpc(-32006, "SESSION_BUSY"));
            }
            if let Some(handle) = &handle {
                let snap = handle.snapshot().await.map_err(runtime_rpc_error)?;
                if snap.state != harness_runtime::SessionActorState::Idle || snap.pending_turns > 0 {
                    return Err(Error::rpc(-32006, "SESSION_BUSY"));
                }
            }
        }

        // 先在单写事务内做 expected_seq CAS 校验 + 落盘更新 + session.changed + command_dedupe
        // Check expected_seq CAS, apply DB updates, insert session.changed, and record dedupe atomically.
        let sid = session_id.clone();
        let evt_id = format!("evt_{}", auth::random_secret()?);
        let confirmation_device = constraint_touched.then(|| device.clone());
        let f_str_opt = features_upd.as_ref().map(serde_json::to_string).transpose()?;
        let t_upd_str = tier_upd.as_ref().map(|(s, _)| s.clone());
        let title_clone = title_upd.clone();
        let policy_clone = policy_upd.clone();
        let cmd_clone = cmd.clone();

        let out = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    let actual_seq: Option<i64> = tx
                        .query_row(
                            "SELECT stream.last_seq FROM stream JOIN session ON session.id=stream.id
                             WHERE session.id=?1 AND session.state<>'deleted'",
                            [&sid],
                            |r| r.get(0),
                        )
                        .ok();
                    let Some(actual_seq_i64) = actual_seq else {
                        return Err(harness_store::StoreError::NotFound {
                            entity: "session",
                            id: sid,
                        });
                    };
                    let actual_seq = actual_seq_i64 as u64;
                    if actual_seq != expected_seq {
                        return Err(harness_store::StoreError::RevisionConflict {
                            stream_id: sid,
                            expected_seq,
                            actual_seq,
                        });
                    }
                    if require_idle {
                        let has_active_run: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM run WHERE session_id=?1 AND state IN ('starting','running','gated','stopping'))",
                            [&sid],
                            |r| r.get(0),
                        )?;
                        if has_active_run {
                            return Err(harness_store::StoreError::SessionBusy { session_id: sid });
                        }
                    }
                    if let Some(selection_json) = selection_json {
                        tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(format!("auto_selection:{sid}"),&selection_json))?;
                        if selection_changed || selector_changed {
                            tx.execute("INSERT INTO meta(key,value_json) VALUES ('auto_selection:last',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[&selection_json])?;
                        }
                    }
                    if let Some((settings_str, selected)) = model_write {
                        tx.execute("UPDATE session SET settings_json=json_patch(json_remove(settings_json,'$.tier','$.explicit_model','$.thinking','$.duration'),?1), model_id=?2, backend_id=?3, current_thinking=?4 WHERE id=?5",
                            (&settings_str, &selected.model_id, selected.provider_id.as_str(), thinking_to_str(selected.thinking), &sid))?;
                    }
                    if let Some(ultra) = ultra_upd {
                        tx.execute(
                            "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json(?1)), updated_at_ms=?2 WHERE id=?3",
                            (if ultra { "true" } else { "false" }, now, &sid),
                        )?;
                    }
                    if let Some(t) = &title_clone {
                        tx.execute(
                            "UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3",
                            (t, now, &sid),
                        )?;
                    }
                    if let Some(bt) = &t_upd_str {
                        tx.execute(
                            "UPDATE session SET baseline_tier=?1, active_tier=CASE WHEN state='idle' THEN ?1 ELSE active_tier END, updated_at_ms=?2 WHERE id=?3",
                            (bt, now, &sid),
                        )?;
                    }
                    if let Some(fs) = &f_str_opt {
                        tx.execute(
                            "UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3",
                            (fs, now, &sid),
                        )?;
                    }
                    if let Some(pid) = &policy_clone {
                        let pjson = serde_json::to_string(&json!({"policy_id": pid}))?;
                        tx.execute(
                            "UPDATE session SET policy_json=?1, updated_at_ms=?2 WHERE id=?3",
                            (&pjson, now, &sid),
                        )?;
                    }
                    if let Some(arch) = archived_upd {
                        let st = if arch { "archived" } else { "idle" };
                        tx.execute(
                            "UPDATE session SET state=?1, updated_at_ms=?2 WHERE id=?3",
                            (st, now, &sid),
                        )?;
                        tx.execute(
                            "WITH RECURSIVE descendants(id) AS (
                                SELECT id FROM session WHERE parent_session_id=?3
                                UNION ALL
                                SELECT s.id FROM session s JOIN descendants d ON s.parent_session_id=d.id
                             )
                             UPDATE session SET state=?1, updated_at_ms=?2
                             WHERE id IN (SELECT id FROM descendants) AND state<>'deleted'",
                            (st, now, &sid),
                        )?;
                    }
                    let next_seq = actual_seq + 1;
                    let revision_reason = if let (Some(text), Some(device)) =
                        (constraint_upd, confirmation_device)
                    {
                        patch[session_constraint::KEY] = serde_json::to_value(text.map(|text| {
                            session_constraint::SessionConstraint::from_confirmation(text, &device, next_seq, now)
                        }))?;
                        session_constraint::REVISION_REASON
                    } else {
                        "session.update"
                    };
                    let payload_str = serde_json::to_string(&json!({
                        "session_id": sid,
                        "patch": patch,
                        "revision_reason": revision_reason,
                    }))?;
                    tx.execute(
                        "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                        (next_seq as i64, &sid),
                    )?;
                    tx.execute(
                        "INSERT INTO event (
                            event_id, stream_id, seq, type, event_version, at_ms, payload_json
                         ) VALUES (?1, ?2, ?3, 'session.changed', 1, ?4, ?5)",
                        (&evt_id, &sid, next_seq as i64, now, &payload_str),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    let acceptance = json!({
                        "seq": next_seq.to_string(),
                        "effective_at": "next_turn",
                        "next_epoch_required": false,
                    });
                    let acceptance_str = serde_json::to_string(&acceptance)?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })?;

        if constraint_touched {
            // A prior exact wire no longer represents the next approved prompt.
            self.registry.cache_keepalive.native.lock().expect("cache native").remove(&session_id);
        }
        if let Some(features) = &features_upd {
            self.apply_agy_resident_setting(&session_id, features);
            self.registry.agy_mcp().set_subagents_enabled(&session_id, features.enable_subagents);
            self.registry.agy_mcp().set_skeletal_handoff_enabled(&session_id, features.enable_skeletal_handoff);
        }

        // 同步更新存活 Actor 状态 / Sync live SessionActor state after CAS commit.
        if let (Some(selector), Some(handle)) = (selector, &handle) {
            if let Err(e) = handle.update_baseline(selector).await {
                record_runtime_error(&self.dispatcher, &session_id, None, "session.update.apply", &e.to_string());
                self.stop_and_drop_session(&session_id).await;
                return Err(Error::internal());
            }
            if let Some(model) = agy_prewarm_model.as_deref() {
                if let Some(agy) = self.registry.agy_bridge() {
                    agy.prewarm_resident_model(&session_id, model);
                }
            }
        }
        if let Some(f) = features_upd {
            {
                let map = self.sessions.lock().expect("sessions");
                if let Some(st) = map.get(&session_id) {
                    *st.features.lock().expect("features") = f.clone();
                }
            }
            if let Some(handle) = &handle {
                if let Err(e) = handle.update_features(f).await {
                    record_runtime_error(
                        &self.dispatcher,
                        &session_id,
                        None,
                        "session.update.features",
                        &e.to_string(),
                    );
                    self.stop_and_drop_session(&session_id).await;
                    return Err(Error::internal());
                }
            }
        }
        if let Some(pid) = policy_upd {
            let map = self.sessions.lock().expect("sessions");
            if let Some(st) = map.get(&session_id) {
                *st.policy_id.lock().expect("policy") = pid;
            }
        }
        if archived_upd == Some(true) {
            self.registry.agy_mcp().cancel_background(&session_id, None).await;
            let _ = self.registry.cancel_subagents(Some(&session_id), None).await;
            self.stop_and_drop_session(&session_id).await;
            self.registry.clear_child_cache(&session_id);
            self.registry.agy_mcp().unregister_session(&session_id);
            if let Some(agy) = self.registry.agy_bridge() {
                agy.close_session(&session_id);
            }
            if let Some(claude) = self.registry.claude_bridge() {
                claude.close_session(&session_id);
            }
            self.dispatcher.remove_session_live(&session_id);
            let children: Vec<String> = self
                .store
                .read_with(|c| {
                    let mut q = c.prepare("SELECT id FROM session WHERE parent_session_id=?1 AND state<>'deleted'")?;
                    let rows = q.query_map([&session_id], |r| r.get(0))?;
                    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .unwrap_or_default();
            for child in children {
                self.stop_and_drop_session(&child).await;
                self.registry.clear_child_cache(&child);
                self.registry.agy_mcp().unregister_session(&child);
                if let Some(agy) = self.registry.agy_bridge() {
                    agy.close_session(&child);
                }
                if let Some(claude) = self.registry.claude_bridge() {
                    claude.close_session(&child);
                }
                self.dispatcher.remove_session_live(&child);
            }
        } else if archived_upd == Some(false) {
            // 取消归档：MCP 凭证在归档时被注销，而 Actor 仍在 sessions 中，
            // 若不重新注册，下一回合会在 session_env 处报 "MCP session not registered"。
            // Un-archiving must re-register the MCP credentials (or rebuild the runtime state),
            // otherwise the next turn cannot even start AGY.
            let live = {
                let sessions = self.sessions.lock().expect("sessions");
                sessions.get(&session_id).map(|st| {
                    (
                        st.workspace_root.clone(),
                        Arc::clone(&st.tool_runner),
                        st.handle.clone(),
                        st.session_tool_runner.keeper_bash_enabled.load(Ordering::Acquire),
                    )
                })
            };
            match live {
                Some((workspace_root, tool_runner, handle, keeper_bash)) => {
                    self.registry.agy_mcp().register_session(&session_id, workspace_root, tool_runner);
                    self.registry.agy_mcp().attach_actor(&session_id, &handle);
                    let features = self.load_features("session", &session_id)?;
                    self.registry.agy_mcp().set_browser_enabled(&session_id, features.enable_browser);
                    self.registry.agy_mcp().set_subagents_enabled(&session_id, features.enable_subagents);
                    self.registry.agy_mcp().set_skeletal_handoff_enabled(&session_id, features.enable_skeletal_handoff);
                    self.registry.agy_mcp().set_keeper_bash_enabled(&session_id, keeper_bash);
                }
                None => {
                    // 运行态已被销毁：走完整初始化（会重新注册 MCP）。
                    let _ = self.ensure_session(&session_id)?;
                }
            }
            self.registry.agy_mcp().wake_jobs(&session_id);
        }

        Ok(out)
    }
}

/// Auto-approve skips every later prompt, so turning it on takes the same scope as an "always" answer.
pub(super) fn require_policy_scope(device: &Device, policy_id: Option<&str>) -> Result<()> {
    if policy_id == Some("auto_approve") {
        device.require(harness_types::DeviceScope::Manage)?;
    }
    Ok(())
}

pub(super) fn parse_session_selector(value: &Value, tier: Tier) -> Result<harness_types::ModelSelector> {
    let explicit_model = match value.get("explicit_model") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => return Err(Error::invalid()),
    };
    let thinking = match value.get("thinking") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(parse_thinking(s)?),
        _ => return Err(Error::invalid()),
    };
    Ok(harness_types::ModelSelector {
        tier: Some(tier),
        explicit_model,
        thinking,
        duration: harness_types::OverrideDuration::Pinned,
    })
}

pub(super) fn parse_tier(s: &str) -> Result<Tier> {
    match s {
        "low" => Ok(Tier::Low),
        "med" => Ok(Tier::Med),
        "high" => Ok(Tier::High),
        "xhigh" => Ok(Tier::XHigh),
        _ => Err(Error::invalid()),
    }
}

pub(super) fn tier_to_str(t: Tier) -> &'static str {
    match t {
        Tier::Low => "low",
        Tier::Med => "med",
        Tier::High => "high",
        Tier::XHigh => "xhigh",
    }
}

pub(super) fn parse_thinking(s: &str) -> Result<ThinkingLevel> {
    match s {
        "off" => Ok(ThinkingLevel::Off),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::XHigh),
        "max" => Ok(ThinkingLevel::Max),
        "persistent" => Ok(ThinkingLevel::Persistent),
        _ => Err(Error::invalid()),
    }
}

pub(super) fn thinking_to_str(t: ThinkingLevel) -> &'static str {
    match t {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::XHigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Persistent => "persistent",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::{command, Fixture};
    use futures_util::StreamExt;
    use harness_providers::{AgyBridge, AgyBridgeConfig, AgyCommandRunner, AgyTurnOptions, SpawnedAgyTurn};
    use harness_types::{BackendEvent, ProviderError};

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn switches_for_a_project_are_refused_because_nothing_reads_them() {
        let f = Fixture::new();
        let set = f
            .service
            .features_set(
                &f.admin,
                command(
                    "project-switch",
                    json!({
                        "scope": "project", "id": "isolated", "patch": {"enable_browser": false}
                    }),
                ),
            )
            .await;
        assert_eq!(set.unwrap_err().code, Error::invalid().code);
        let get = f.service.features_get(json!({"scope": "project", "id": "isolated"}));
        assert_eq!(get.unwrap_err().code, Error::invalid().code);
        assert!(f.service.features_get(json!({})).is_ok(), "no scope still means this machine");
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn turning_on_auto_approve_needs_a_managing_device() {
        let f = Fixture::new();
        let sid = f.create();
        let mut phone = f.admin.clone();
        phone.scopes.retain(|scope| *scope != harness_types::DeviceScope::Manage);
        let set = |id: &str, policy: &str| {
            command(
                id,
                json!({
                    "session_id": sid, "expected_seq": f.seq(&sid), "patch": {"policy_id": policy}
                }),
            )
        };

        let denied = f.service.session_update(&phone, set("raise-phone", "auto_approve")).await.unwrap_err();
        assert_eq!(denied.code, -32002);
        let denied = f
            .service
            .session_create(
                &phone,
                command(
                    "create-phone",
                    json!({
                        "workspace_id": "isolated", "policy_id": "auto_approve"
                    }),
                ),
            )
            .unwrap_err();
        assert_eq!(denied.code, -32002);

        f.service.session_update(&f.admin, set("raise-admin", "auto_approve")).await.unwrap();
        // Asking for more confirmation is never an escalation.
        f.service.session_update(&phone, set("lower-phone", "default")).await.unwrap();
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changing_the_model_keeps_settings_the_selector_does_not_own() {
        let f = Fixture::new();
        let sid = f.create();
        let target = sid.clone();
        f.service.store.write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.origin','automation','$.automation_id','nightly',
                 '$.completion_markers',json('[\"[done]\"]'),'$.forked_from','ses_parent') WHERE id=?1",
                [&target],
            )?;
            Ok(())
        }).unwrap();
        for (id, patch) in [
            ("pick", json!({"explicit_model":"test/two","thinking":"high"})),
            ("clear", json!({"explicit_model":null,"thinking":null})),
        ] {
            f.service
                .session_update(
                    &f.admin,
                    command(
                        id,
                        json!({
                            "session_id": sid, "expected_seq": f.seq(&sid), "patch": patch
                        }),
                    ),
                )
                .await
                .unwrap();
        }
        let settings: String = f
            .service
            .store
            .read_with(|c| Ok(c.query_row("SELECT settings_json FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
            .unwrap();
        let settings: Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(settings["origin"], "automation");
        assert_eq!(settings["automation_id"], "nightly");
        assert_eq!(settings["completion_markers"], json!(["[done]"]));
        assert_eq!(settings["forked_from"], "ses_parent");
        // The selector's own keys are replaced, not merged with the earlier choice.
        assert!(settings["explicit_model"].is_null() && settings["thinking"].is_null(), "{settings}");
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ultra_role_defaults_are_five_independent_machine_settings() {
        let f = Fixture::new();
        let read = |service: &RuntimeService| service.features_get(json!({"scope":"machine"})).unwrap();
        let mut expected = json!({
            "main":"high", "lead":"med", "one_shot":"low", "resident":"med", "review":"high"
        });
        let before = read(&f.service);
        assert_eq!(before["ultra_default_tiers"], expected);
        for (role, tier) in
            [("main", "med"), ("lead", "xhigh"), ("one_shot", "high"), ("resident", "low"), ("review", "med")]
        {
            expected[role] = json!(tier);
            f.service
                .features_set(
                    &f.admin,
                    command(
                        role,
                        json!({
                            "scope":"machine", "ultra_default_tiers":expected
                        }),
                    ),
                )
                .await
                .unwrap();
            let updated = read(&f.service);
            assert_eq!(updated["ultra_default_tiers"], expected);
            assert_eq!(updated["features"], before["features"]);
        }
        let mut bad = expected.clone();
        bad["review"] = json!("max");
        assert!(f
            .service
            .features_set(
                &f.admin,
                command(
                    "bad-tier",
                    json!({
                        "scope":"machine", "ultra_default_tiers":bad
                    })
                )
            )
            .await
            .is_err());
        f.service
            .features_set(
                &f.admin,
                command(
                    "preset",
                    json!({
                        "scope":"machine","preset":"balanced"
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(read(&f.restart())["ultra_default_tiers"], expected);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ultra_main_uses_role_only_at_creation_without_explicit_tier() {
        let f = Fixture::new();
        let create = |id: &str, mut params: Value| {
            params["workspace_id"] = json!("isolated");
            f.service.session_create(&f.admin, command(id, params)).unwrap()["session_id"].as_str().unwrap().to_owned()
        };
        let tier = |sid: &str| auto_selection::load(&f.service.store, sid).unwrap().baseline_tier;
        create("ordinary-selection", json!({"baseline_tier":"low"}));
        let root = create("ultra-root", json!({"ultra":true,"inherit_auto_selection":true}));
        assert_eq!(tier(&root), Tier::High);
        // Automatically starting Ultra shouldn't become the user's last manual selection.
        assert_eq!(tier(&create("ordinary-next", json!({}))), Tier::Low);

        let gate = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate);
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "working".into() }]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    "run",
                    json!({
                        "session_id":root,"skip_prefetch":true,"content":[{"type":"text","text":"synthetic task"}]
                    }),
                ),
            )
            .await
            .unwrap();
        let run = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(id) = f.model.started_requests.lock().unwrap().first().cloned() {
                    break id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut changed = UltraDefaultTiers::default();
        changed.main = Tier::XHigh;
        f.service
            .features_set(
                &f.admin,
                command(
                    "change-main",
                    json!({
                        "scope":"machine","ultra_default_tiers":changed
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(f.service.ensure_session(&root).unwrap().snapshot().await.unwrap().baseline.tier, Tier::High);
        assert_eq!(tier(&root), Tier::High);
        assert_eq!(tier(&create("future-root", json!({"ultra":true}))), Tier::XHigh);
        assert_eq!(
            tier(&create(
                "explicit-root",
                json!({
                    "ultra":true,"inherit_auto_selection":true,"baseline_tier":"med"
                })
            )),
            Tier::Med
        );
        f.service.turn_interrupt(&f.admin, command("finish", json!({"session_id":root,"run_id":run}))).await.unwrap();
    }

    struct PrintOnly;

    impl AgyCommandRunner for PrintOnly {
        fn version(&self, _: &Path) -> std::result::Result<String, ProviderError> {
            Ok("agy test".to_owned())
        }

        fn usage(&self, _: &Path) -> std::result::Result<String, ProviderError> {
            unreachable!("no usage request in this test")
        }

        fn mcp_add(&self, _: &Path, _: &str) -> std::result::Result<(), ProviderError> {
            unreachable!("registration disabled")
        }

        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> std::result::Result<SpawnedAgyTurn, ProviderError> {
            Err(ProviderError::Transport { message: "print path fixture".to_owned(), retryable: false })
        }
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_committed_session_feature_updates_retire_agy_but_rejected_cas_does_not() {
        let f = Fixture::new();
        let sid = f.create();
        let bridge = Arc::new(AgyBridge::with_runner(
            AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, brain_dir: None, ..Default::default() },
            Arc::new(PrintOnly),
        ));
        f.service.registry.set_agy_bridge(bridge.clone());

        for disable_with_patch in [false, true] {
            let set = |id: &str, enabled: bool| {
                command(
                    id,
                    json!({
                        "scope": "session", "id": sid, "patch": {"agy_resident": enabled}
                    }),
                )
            };
            let update = |id: &str, seq: String| {
                command(
                    id,
                    json!({
                        "session_id": sid, "expected_seq": seq,
                        "patch": {"features_patch": {"agy_resident": false}}
                    }),
                )
            };
            // Pass a stale resident=true option deliberately. A committed off
            // setting must still bypass the resident attempt in the provider.
            let attempted_resident = |run: String| async {
                let mut stream = bridge
                    .run_turn_with_options(
                        &sid,
                        run,
                        "gemini-4-hydrogen-low",
                        "",
                        vec![],
                        "hi",
                        AgyTurnOptions { resident: true, ..Default::default() },
                        CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                let mut attempted = false;
                while let Some(event) = stream.next().await {
                    attempted |= matches!(event, Ok(BackendEvent::Warning { message }) if message.contains("AGY_RESIDENT_FALLBACK"));
                }
                attempted
            };

            f.service.features_set(&f.admin, set(&format!("enable-{disable_with_patch}"), true)).await.unwrap();
            assert!(f
                .service
                .session_update(&f.admin, update(&format!("stale-{disable_with_patch}"), "0".to_owned()))
                .await
                .is_err());
            assert!(attempted_resident(format!("after-rejected-{disable_with_patch}")).await);
            if disable_with_patch {
                f.service.session_update(&f.admin, update("disable-with-patch", f.seq(&sid))).await.unwrap();
            } else {
                f.service.features_set(&f.admin, set("disable-with-set", false)).await.unwrap();
            }
            assert!(!attempted_resident(format!("after-commit-{disable_with_patch}")).await);
        }
    }
}

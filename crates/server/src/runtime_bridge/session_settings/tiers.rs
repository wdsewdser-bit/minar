//! Which model each tier stands for, on this machine and in a project.

use super::*;
use harness_types::tiers::UltraDefaultTiers;

pub(in crate::runtime_bridge) fn ultra_default_tiers(store: &Store) -> Result<UltraDefaultTiers> {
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
    pub(in crate::runtime_bridge) fn seed_tiers_if_empty(&self) -> Result<()> {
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
        let rows = self.store.read_with(|c| {
            let mut rows = tier_rows(c, "machine", "default")?;
            if let Some(workspace) = workspace_id {
                rows.extend(tier_rows(c, "project", workspace)?);
            }
            Ok(rows)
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

    fn decode_tier_binding(row: TierRow) -> Result<TierBindingInfo> {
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
            let rows = self.store.read_with(|c| tier_rows(c, "project", workspace))?;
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
        let capabilities = self.registry.capabilities();
        let available_models: Vec<Value> = cfg.enabled_pool.iter().map(|m| capabilities.pool_item_json(m)).collect();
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
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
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
            insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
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
                        self.stop_actor(&sid).await;
                    }
                }
            }
        }

        Ok(out)
    }
}

type TierRow = (String, String, String, String, Option<String>, Option<String>, Option<String>);

/// The stored tier bindings of the machine or of one project.
fn tier_rows(
    conn: &rusqlite::Connection,
    scope: &str,
    owner_id: &str,
) -> std::result::Result<Vec<TierRow>, harness_store::StoreError> {
    let mut query = conn.prepare(
        "SELECT tier, primary_provider_id, primary_model_id, default_thinking,
                fallback_provider_id, fallback_model_id, fallback_thinking
         FROM tier_binding WHERE scope = ?1 AND owner_id = ?2 ORDER BY tier",
    )?;
    let rows = query.query_map([scope, owner_id], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The model a tier stands for in a project: the project's own binding, else the machine's.
pub(in crate::runtime_bridge) fn tier_target(
    store: &Store,
    tier: Tier,
    workspace_id: &str,
) -> Result<Option<TierBindingTarget>> {
    let name = tier_to_str(tier);
    let row = store.read_with(|c| {
        for (scope, owner) in [("project", workspace_id), ("machine", "default")] {
            if let Some(row) = tier_rows(c, scope, owner)?.into_iter().find(|row| row.0 == name) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    })?;
    Ok(row.map(RuntimeService::decode_tier_binding).transpose()?.map(|binding| binding.primary))
}

pub(in crate::runtime_bridge) fn parse_tier(s: &str) -> Result<Tier> {
    match s {
        "low" => Ok(Tier::Low),
        "med" => Ok(Tier::Med),
        "high" => Ok(Tier::High),
        "xhigh" => Ok(Tier::XHigh),
        _ => Err(Error::invalid()),
    }
}

pub(in crate::runtime_bridge) fn tier_to_str(t: Tier) -> &'static str {
    match t {
        Tier::Low => "low",
        Tier::Med => "med",
        Tier::High => "high",
        Tier::XHigh => "xhigh",
    }
}

pub(in crate::runtime_bridge) fn parse_thinking(s: &str) -> Result<ThinkingLevel> {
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

pub(in crate::runtime_bridge) fn thinking_to_str(t: ThinkingLevel) -> &'static str {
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

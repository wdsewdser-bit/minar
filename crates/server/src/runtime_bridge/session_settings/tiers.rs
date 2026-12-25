//! Which model each tier stands for, on this machine and in a project.

use super::*;
use harness_store::StoreError;
use harness_types::tiers::UltraDefaultTiers;
use rusqlite::Transaction;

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
    /// On the first start of an installation every tier gets its binding from the configuration.
    pub(in crate::runtime_bridge) fn seed_tiers_if_empty(&self) -> Result<()> {
        if !self.store.read_with(|c| Ok(tier_rows(c, "machine", "default")?.is_empty()))? {
            return Ok(());
        }
        let bindings = self.default_bindings.lock().expect("tiers").clone();
        let now = auth::now_ms();
        self.store.write_with(move |tx, _| {
            bindings.iter().try_for_each(|binding| write_tier_in_tx(tx, "machine", "default", binding, now))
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
        let tier = parse_tier(params.get("tier").and_then(Value::as_str).ok_or_else(Error::invalid)?)?;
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
        let binding = TierBindingInfo { tier, primary, fallback };
        let owner = (scope.clone(), owner_id.clone());
        let reply = self.store.write_with(move |tx, _| {
            persistence::accept_in_tx(tx, &cmd, |tx| {
                write_tier_in_tx(tx, &owner.0, &owner.1, &binding, now)?;
                Ok(json!({ "revision": now.to_string() }))
            })
        })?;
        self.refresh_live_tiers((scope == "project").then_some(owner_id.as_str())).await;
        Ok(reply)
    }

    /// Gives the running sessions the tier table again: those of one project, or all of them.
    async fn refresh_live_tiers(&self, workspace_id: Option<&str>) {
        let live: Vec<(String, String, SessionActorHandle)> = {
            let sessions = self.sessions.lock().expect("sessions");
            sessions
                .iter()
                .filter(|(_, state)| workspace_id.is_none_or(|id| state.workspace_id == id))
                .map(|(sid, state)| (sid.clone(), state.workspace_id.clone(), state.handle.clone()))
                .collect()
        };
        for (sid, workspace_id, actor) in live {
            let Ok(snapshot) = actor.snapshot().await else { continue };
            let tier = snapshot.baseline.tier;
            let Ok(mut config) = self.load_tier_config(&sid, tier, Some(&workspace_id)) else { continue };
            // The stored choice of the session goes on top again: a new binding does not undo an explicit model.
            let applied = match self.session_selector(&sid, tier) {
                Ok(selector) => {
                    self.keep_selected_model(&selector, &mut config.enabled_pool);
                    match actor.refresh_tier_bindings(config.tier_bindings, config.enabled_pool).await {
                        Ok(()) => actor.update_baseline(selector).await.map(|_| ()).map_err(|e| e.to_string()),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = applied {
                record_runtime_error(&self.dispatcher, &sid, None, "tier.set.apply", &error);
                self.stop_actor(&sid).await;
            }
        }
    }
}

/// Sets what a tier stands for on this machine or in one project.
pub(in crate::runtime_bridge) fn write_tier_in_tx(
    tx: &Transaction<'_>,
    scope: &str,
    owner_id: &str,
    binding: &TierBindingInfo,
    now: i64,
) -> std::result::Result<(), StoreError> {
    let TierBindingInfo { tier, primary, fallback } = binding;
    tx.execute(
        "INSERT INTO tier_binding (
            scope, owner_id, tier, primary_provider_id, primary_model_id, default_thinking,
            fallback_provider_id, fallback_model_id, fallback_thinking, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(scope, owner_id, tier) DO UPDATE SET
            primary_provider_id = excluded.primary_provider_id,
            primary_model_id = excluded.primary_model_id,
            default_thinking = excluded.default_thinking,
            fallback_provider_id = excluded.fallback_provider_id,
            fallback_model_id = excluded.fallback_model_id,
            fallback_thinking = excluded.fallback_thinking,
            updated_at_ms = excluded.updated_at_ms",
        (
            scope,
            owner_id,
            tier_to_str(*tier),
            primary.provider_id.as_str(),
            &primary.model_id,
            thinking_to_str(primary.default_thinking),
            fallback.as_ref().map(|f| f.provider_id.as_str()),
            fallback.as_ref().map(|f| f.model_id.as_str()),
            fallback.as_ref().map(|f| thinking_to_str(f.default_thinking)),
            now,
        ),
    )?;
    Ok(())
}

type TierRow = (String, String, String, String, Option<String>, Option<String>, Option<String>);

/// The stored tier bindings of the machine or of one project.
fn tier_rows(
    conn: &rusqlite::Connection,
    scope: &str,
    owner_id: &str,
) -> std::result::Result<Vec<TierRow>, StoreError> {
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

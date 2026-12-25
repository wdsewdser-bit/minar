//! The feature switches of the machine and of one session.

use super::*;
use harness_types::tiers::UltraDefaultTiers;

impl RuntimeService {
    pub(in crate::runtime_bridge) fn load_features(&self, scope: &str, owner_id: &str) -> Result<HarnessFeatures> {
        if scope == "session" {
            let mut features =
                stored_settings::session_features(&self.store, owner_id)?.ok_or_else(Error::not_found)?;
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
                        if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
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
                        insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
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
                if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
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
                stored_settings::update_config_in_tx(tx, &sc, &oid, |settings| {
                    settings.insert("features".to_owned(), f_val);
                    if let Some(config) = makefun {
                        if config.enabled && !settings.get("auto_makefun").is_some_and(|v| v["enabled"] == true) {
                            auto_makefun::run_soon(tx)?;
                        }
                        let owner = cmd_clone.device_id.as_str();
                        settings.insert("makefun_owner".into(), json!(owner));
                        settings.insert("auto_makefun".into(), json!(config));
                        automation::sync_legacy_makefun_in_tx(tx, &config, Some(owner.to_owned()))?;
                    }
                    if let Some(tiers) = ultra_tiers {
                        settings.insert("ultra_default_tiers".to_owned(), json!(tiers));
                    }
                    Ok(())
                })?;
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
                persistence::insert_dedupe_only_in_tx(tx, &cmd_clone, &acceptance_str)?;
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
                    let _ = self.apply_live_features(&id, mine, "features.set").await;
                }
            }
            if has_model_overrides {
                self.refresh_catalog_sessions().await?;
            }
        }
        if scope == "session" {
            let _ = self.apply_live_features(&owner_id, features, "features.set").await;
        }

        Ok(out)
    }

    /// Brings committed switches to a running session. An actor that does not take them is dropped: the next turn builds
    /// it again from the store.
    pub(super) async fn apply_live_features(
        &self,
        session_id: &str,
        features: HarnessFeatures,
        change: &'static str,
    ) -> Result<()> {
        if let Some(agy) = self.registry.agy_bridge() {
            agy.set_resident_enabled(session_id, features.agy_resident);
        }
        let mcp = self.registry.agy_mcp();
        mcp.set_subagents_enabled(session_id, features.enable_subagents);
        mcp.set_skeletal_handoff_enabled(session_id, features.enable_skeletal_handoff);
        let actor = self.sessions.lock().expect("sessions").get(session_id).map(|st| {
            *st.features.lock().expect("features") = features.clone();
            st.handle.clone()
        });
        if let Some(actor) = actor {
            if let Err(error) = actor.update_features(features).await {
                return Err(self.drop_failed_actor(session_id, change, &error).await);
            }
        }
        Ok(())
    }

    /// Ends the actor of a session that could not take a committed change.
    pub(super) async fn drop_failed_actor(
        &self,
        session_id: &str,
        change: &'static str,
        error: &RuntimeError,
    ) -> Error {
        record_runtime_error(&self.dispatcher, session_id, None, change, &error.to_string());
        self.stop_actor(session_id).await;
        Error::internal()
    }
}

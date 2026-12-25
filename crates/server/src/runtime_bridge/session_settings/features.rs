//! The feature switches of the machine and of one session.

use super::*;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::{meta, StoreError};
use harness_types::tiers::UltraDefaultTiers;
use harness_types::DeviceScope;
use rusqlite::Transaction;

/// What features.set changes on the machine besides the switches.
struct MachineOptions {
    makefun: Option<auto_makefun::Settings>,
    ultra_tiers: Option<UltraDefaultTiers>,
    /// Rows of the meta table. `None` removes the row, and the default is back.
    limits: Vec<(&'static str, Option<u64>)>,
    /// The same for the overrides of single models.
    models: Vec<(String, Option<harness_providers::ModelCapabilityOverride>)>,
}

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
        let on_session = match params.get("scope").and_then(Value::as_str) {
            Some("session") => true,
            Some("machine") => false,
            _ => return Err(Error::invalid()),
        };
        device.require(if on_session { DeviceScope::Send } else { DeviceScope::Manage })?;
        // Serialize with session.update through commit and live application; a machine change also rewrites session features.
        let _update_guard = self.update_gate.lock().await;
        let cmd = parse_idempotent_command(device, "features.set", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        if on_session {
            self.set_session_features(cmd, &params).await
        } else {
            self.set_machine_features(device, cmd, &params).await
        }
    }

    async fn set_session_features(&self, cmd: IdempotentCommand, params: &Value) -> Result<Value> {
        if params.get("auto_makefun").is_some() || params.get("ultra_default_tiers").is_some() {
            return Err(Error::invalid());
        }
        let session_id = params
            .get("id")
            .or_else(|| params.get("owner_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(Error::invalid)?
            .to_owned();
        let before = self.load_features("session", &session_id)?;
        let features = requested_features(&before, params)?;
        browser::validate_feature_change(before.enable_browser, &features)?;

        let now = auth::now_ms();
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload =
            json!({"session_id": session_id, "patch": {"features": features}, "revision_reason": "features.set"});
        let (id, stored) = (session_id.clone(), serde_json::to_string(&features)?);
        let write = move |tx: &Transaction<'_>| {
            if let Some(reply) = query_dedupe_in_tx(tx, &cmd)? {
                return Ok(reply);
            }
            tx.execute("UPDATE session SET features_json=?1, updated_at_ms=?2 WHERE id=?3", (&stored, now, &id))?;
            let event = append_in_tx(
                tx,
                &NewEvent {
                    event_id: &event_id,
                    stream_id: &id,
                    kind: "session.changed",
                    at_ms: now,
                    operation_id: None,
                    run_id: None,
                    payload: &payload,
                },
            )?;
            let reply = json!({"revision": now.to_string()});
            insert_dedupe_in_tx(tx, &cmd, event.gseq, &reply.to_string())?;
            Ok(reply)
        };
        let reply =
            self.dispatcher.commit(move |store| store.write_with(move |tx, _| write(tx)).map_err(Error::from))?;
        let _ = self.apply_live_features(&session_id, features, "features.set").await;
        Ok(reply)
    }

    async fn set_machine_features(&self, device: &Device, cmd: IdempotentCommand, params: &Value) -> Result<Value> {
        let options = self.machine_options(device, params)?;
        let (new_makefun, new_models) = (options.makefun.is_some(), !options.models.is_empty());
        let before = self.load_features("machine", "default")?;
        let features = requested_features(&before, params)?;

        let (old, new) = (before.clone(), features.clone());
        let reply = self.store.write_with(move |tx, _| {
            persistence::accept_in_tx(tx, &cmd, |tx| {
                options.write(tx, &new, cmd.device_id.as_str())?;
                follow_in_store(tx, &old, &new)?;
                Ok(json!({"revision": auth::now_ms().to_string()}))
            })
        })?;

        if new_makefun {
            self.registry.automation.wake.notify_one();
        }
        if features != before {
            self.follow_live(&before, &features).await;
        }
        if new_models {
            self.refresh_catalog_sessions().await;
        }
        Ok(reply)
    }

    fn machine_options(&self, device: &Device, params: &Value) -> Result<MachineOptions> {
        let mut options = MachineOptions { makefun: None, ultra_tiers: None, limits: Vec::new(), models: Vec::new() };
        if let Some(value) = params.get("auto_makefun") {
            device.require(DeviceScope::Send)?;
            let config = auto_makefun::Settings::parse(value)?;
            self.validate_makefun(&config)?;
            options.makefun = Some(config);
        }
        if let Some(value) = params.get("ultra_default_tiers") {
            options.ultra_tiers = Some(serde_json::from_value(value.clone()).map_err(|_| Error::invalid())?);
        }
        let check_limit = |key: &str, tokens: u64| match key {
            "global_context_window" => context_usage::validate_context_window(tokens),
            _ => context_usage::validate_output_tokens(tokens),
        };
        for key in ["default_max_output_tokens", "global_context_window"] {
            let Some(value) = params.get(key) else { continue };
            let tokens = if value.is_null() { None } else { Some(value.as_u64().ok_or_else(Error::invalid)?) };
            options.limits.push((key, tokens.map(|tokens| check_limit(key, tokens)).transpose()?));
        }
        if let Some(changes) = params.get("model_overrides").and_then(Value::as_object) {
            let table = self.registry.capability_table();
            for (model, change) in changes {
                let (provider, name) = model.split_once('/').ok_or_else(Error::invalid)?;
                // A model has one row, whichever of its names the client uses.
                let id = table.get(provider, name).map_or(name, |entry| entry.model_id.as_str());
                let change = if change.is_null() { None } else { Some(checked_override(change)?) };
                options.models.push((format!("{provider}/{id}"), change));
            }
        }
        Ok(options)
    }

    /// Brings a change of the machine to the running sessions, like `follow_in_store` to the stored ones.
    async fn follow_live(&self, old: &HarnessFeatures, new: &HarnessFeatures) {
        let live: Vec<(String, HarnessFeatures)> = self
            .sessions
            .lock()
            .expect("sessions")
            .iter()
            .map(|(id, session)| {
                let mut mine = session.features.lock().expect("features").clone();
                if session.session_tool_runner.api_child.is_none() {
                    mine.follow_machine(old, new);
                } else if new.agy_gateway != old.agy_gateway {
                    mine.agy_gateway = new.agy_gateway;
                }
                (id.clone(), mine)
            })
            .collect();
        for (id, mine) in live {
            let _ = self.apply_live_features(&id, mine, "features.set").await;
        }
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
        let mcp = self.registry.bridge_mcp();
        mcp.update_access(session_id, |access| {
            access.subagents_off = !features.enable_subagents;
            access.skeletal_handoff = features.enable_skeletal_handoff;
        });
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

impl MachineOptions {
    fn write(
        self,
        tx: &Transaction<'_>,
        features: &HarnessFeatures,
        device_id: &str,
    ) -> std::result::Result<(), StoreError> {
        for (key, tokens) in self.limits {
            write_or_remove(tx, key, tokens.as_ref())?;
        }
        for (model, change) in &self.models {
            write_or_remove(tx, &format!("model_capability_override:{model}"), change.as_ref())?;
        }
        let features = serde_json::to_value(features)?;
        stored_settings::update_config_in_tx(tx, "machine", "default", |settings| {
            settings.insert("features".to_owned(), features);
            if let Some(config) = self.makefun {
                if config.enabled && !settings.get("auto_makefun").is_some_and(|v| v["enabled"] == true) {
                    auto_makefun::run_soon(tx)?;
                }
                settings.insert("makefun_owner".into(), json!(device_id));
                settings.insert("auto_makefun".into(), json!(config));
                automation::sync_legacy_makefun_in_tx(tx, &config, Some(device_id.to_owned()))?;
            }
            if let Some(tiers) = self.ultra_tiers {
                settings.insert("ultra_default_tiers".to_owned(), json!(tiers));
            }
            Ok(())
        })
    }
}

fn write_or_remove(
    tx: &Transaction<'_>,
    key: &str,
    value: Option<&impl serde::Serialize>,
) -> std::result::Result<(), StoreError> {
    match value {
        Some(value) => meta::set(tx, key, value),
        None => meta::delete(tx, key).map(|_| ()),
    }
}

/// The switches that a request asks for: a preset, then single changes.
fn requested_features(before: &HarnessFeatures, params: &Value) -> Result<HarnessFeatures> {
    let given = |key: &str| params.get(key).filter(|value| !value.is_null()).cloned();
    let mut features = match given("preset") {
        Some(preset) => HarnessFeatures::from_preset(serde_json::from_value(preset)?),
        None => before.clone(),
    };
    if let Some(patch) = given("patch") {
        features.apply_patch(&serde_json::from_value(patch)?);
    }
    Ok(features)
}

fn checked_override(value: &Value) -> Result<harness_providers::ModelCapabilityOverride> {
    let change: harness_providers::ModelCapabilityOverride =
        serde_json::from_value(value.clone()).map_err(|_| Error::invalid())?;
    let wrong = change.context_window == Some(0)
        || change.max_output_tokens == Some(0)
        || change.prices.as_ref().is_some_and(|prices| !prices.valid());
    if wrong {
        return Err(Error::invalid());
    }
    Ok(change)
}

/// A switch that a session has in common with the machine follows it. Subagents keep what their parent has dispatched
/// them with.
fn follow_in_store(
    tx: &Transaction<'_>,
    old: &HarnessFeatures,
    new: &HarnessFeatures,
) -> std::result::Result<(), StoreError> {
    if old == new {
        return Ok(());
    }
    let sessions = tx
        .prepare("SELECT id, features_json FROM session WHERE parent_session_id IS NULL AND state<>'deleted'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, stored) in sessions {
        let Ok(mut mine) = serde_json::from_str::<HarnessFeatures>(&stored) else { continue };
        let before = mine.clone();
        mine.follow_machine(old, new);
        if mine != before {
            tx.execute("UPDATE session SET features_json=?1 WHERE id=?2", (serde_json::to_string(&mine)?, id))?;
        }
    }
    if old.agy_gateway && !new.agy_gateway {
        // On the machine the gateway is on for every session, so turning it off has to reach them all.
        tx.execute(
            "UPDATE session SET features_json = json_remove(features_json, '$.agy_gateway')
             WHERE json_extract(features_json, '$.agy_gateway') IS NOT NULL",
            [],
        )?;
    }
    Ok(())
}

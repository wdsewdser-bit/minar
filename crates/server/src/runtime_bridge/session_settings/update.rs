//! session.update: changes the title, model, policy, features or archive state of one session.

use super::*;

impl RuntimeService {
    pub(in crate::runtime_bridge) fn session_selector(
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

    pub async fn session_update(&self, device: &Device, params: Value) -> Result<Value> {
        if params.get("patch").and_then(|p| p.get(session_constraint::KEY)).is_some() {
            // A model, read/view device, or send-only device cannot promote text into an active rule.
            device.require(harness_types::DeviceScope::Send)?;
            device.require(harness_types::DeviceScope::Manage)?;
        }
        let cmd = parse_idempotent_command(device, "session.update", &params)?;
        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        let expected_seq =
            params.get("expected_seq").and_then(Value::as_str).map(decimal).transpose()?.ok_or_else(Error::invalid)?;
        let mut patch = params.get("patch").cloned().ok_or_else(Error::invalid)?;
        let patch_obj = patch.as_object().ok_or_else(Error::invalid)?;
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

        let hold = if patch["archived"] == true {
            self.bring_to_rest(&session_id, Some(expected_seq)).await
        } else {
            self.hold_settings(&session_id, expected_seq).await
        };
        // A repeated request finds the session changed, and gets the answer of the first one.
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let hold = hold?;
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
        if constraint_touched {
            self.require_idle(&session_id).await?;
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
        let expected_seq = hold.expected_seq;

        let (out, family) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok((prev, Vec::new()));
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
                    if let Some(expected_seq) = expected_seq.filter(|seen| *seen != actual_seq) {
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
                    let mut family = Vec::new();
                    if let Some(arch) = archived_upd {
                        let st = if arch { "archived" } else { "idle" };
                        let mut change = tx.prepare(
                            "WITH RECURSIVE family(id) AS (
                                VALUES (?3)
                                UNION ALL
                                SELECT s.id FROM session s JOIN family f ON s.parent_session_id=f.id
                             )
                             UPDATE session SET state=?1, updated_at_ms=?2
                             WHERE id IN (SELECT id FROM family) AND state<>'deleted' RETURNING id",
                        )?;
                        let ids = change.query_map((st, now, &sid), |r| r.get(0))?;
                        family = ids.collect::<rusqlite::Result<Vec<String>>>()?;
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
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok((acceptance, family))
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
                self.stop_actor(&session_id).await;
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
                    self.stop_actor(&session_id).await;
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
            for id in &family {
                self.retire_session_runtime(id).await;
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
pub(in crate::runtime_bridge) fn require_policy_scope(device: &Device, policy_id: Option<&str>) -> Result<()> {
    if policy_id == Some("auto_approve") {
        device.require(harness_types::DeviceScope::Manage)?;
    }
    Ok(())
}

pub(in crate::runtime_bridge) fn parse_session_selector(
    value: &Value,
    tier: Tier,
) -> Result<harness_types::ModelSelector> {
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

//! session.create, and the title a session gets from its first message.

use super::*;

impl RuntimeService {
    pub fn session_create(&self, device: &Device, params: Value) -> Result<Value> {
        self.create_session(device, params, None)
    }

    /// Creates a session, for an automation with its routes, its markers and its slots for subagents.
    pub(in crate::runtime_bridge) fn create_session(
        &self,
        device: &Device,
        mut params: Value,
        automation_cfg: Option<&automation::WorkflowAutomation>,
    ) -> Result<Value> {
        let origin = automation_cfg.map(automation::WorkflowAutomation::origin_tag);
        let cmd = parse_idempotent_command(device, "session.create", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let explicit_ws_path = params
            .get("workspace_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let (requested_ws_id, workspace_root) = if let Some(ref wp) = explicit_ws_path {
            let root = Self::validate_explicit_workspace_dir(wp)?;
            (Self::display_workspace_path(&root), root)
        } else {
            let ws_id = params
                .get("workspace_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned();
            let root = self.resolve_workspace_path(&ws_id)?;
            (ws_id, root)
        };
        let ws_display = Self::display_workspace_path(&workspace_root);
        let ws_key = workspace_root.to_string_lossy().to_lowercase();
        let ws_key_q = ws_key.clone();
        let req_id_q = requested_ws_id.clone();
        let existing_ws_id: Option<String> = self.store.read_with(move |c| {
            let mut q = c.prepare("SELECT id FROM workspace WHERE path_key = ?1 OR id = ?2 LIMIT 1")?;
            let mut rows = q.query((&ws_key_q, &req_id_q))?;
            Ok(if let Some(r) = rows.next()? { Some(r.get(0)?) } else { None })
        })?;
        let workspace_id = existing_ws_id.unwrap_or(requested_ws_id);

        let title = params.get("title").and_then(Value::as_str).unwrap_or("New Session").to_owned();
        let ultra = automation_cfg.is_none()
            && params.get("ultra").map(|v| v.as_bool().ok_or_else(Error::invalid)).transpose()?.unwrap_or(false);
        let inherited_selection = params
            .get("auto_tier_selection")
            .filter(|_| automation_cfg.is_none())
            .cloned()
            .map(serde_json::from_value::<harness_types::auto_tier::AutoSelection>)
            .transpose()?
            .or_else(|| {
                // Ordinary sessions inherit the last choice; a new Ultra root uses its own default.
                if automation_cfg.is_none()
                    && !ultra
                    && (params["inherit_auto_selection"].as_bool() == Some(true)
                        || ["baseline_tier", "thinking", "explicit_model"].iter().all(|k| params.get(*k).is_none()))
                {
                    auto_selection::last(&self.store)
                } else {
                    None
                }
            });
        let use_ultra_default = ultra && inherited_selection.is_none() && params["baseline_tier"].is_null();
        if let Some(s) = &inherited_selection {
            params["baseline_tier"] = json!(s.baseline_tier);
            params["thinking"] = json!(s.baseline_thinking);
        } else if use_ultra_default {
            params["baseline_tier"] = json!(session_settings::ultra_default_tiers(&self.store)?.main);
        }
        let baseline_tier = parse_tier(params["baseline_tier"].as_str().unwrap_or("med"))?;
        let policy_id = match params.get("policy_id") {
            None | Some(Value::Null) => "default",
            Some(name) => name.as_str().ok_or_else(Error::invalid)?,
        }
        .to_owned();
        session_settings::known_policy(&policy_id)?;
        // A configured automation carries its owner's Manage grant; running it only takes Send.
        if automation_cfg.is_none() {
            session_settings::require_policy_scope(device, Some(&policy_id))?;
        }

        let mut features = self.load_features("machine", "default")?;
        // The machine kill switch is evaluated live, not copied into a new session opt-out.
        features.enable_turn_quota = true;
        if let Some(ov) = params.get("features_override").filter(|v| !v.is_null()) {
            let patch: HarnessFeaturesPatch = serde_json::from_value(ov.clone())?;
            features.apply_patch(&patch);
        }

        let session_id = format!("ses_{}", auth::random_secret()?);
        let event_id = format!("evt_{}", auth::random_secret()?);
        // A session that an automation starts is not announced: nobody waits for it on a phone.
        let listed_event = match automation_cfg {
            Some(_) => None,
            None => Some(format!("evt_{}", auth::random_secret()?)),
        };
        let operation_id = format!("op_{}", auth::random_secret()?);
        let now = auth::now_ms();

        let mut router_config = self.load_tier_config(&session_id, baseline_tier, Some(&workspace_id))?;
        let child_target = if let Some(config) = automation_cfg {
            let (main, child) = self.resolve_automation_routes(config, &mut router_config)?;
            params["explicit_model"] = json!(format!("{}/{}", main.provider_id, main.model_id));
            params["thinking"] = json!(main.default_thinking);
            Some(child)
        } else {
            None
        };
        let baseline_tier = router_config.baseline_tier;
        let baseline_tier_str = tier_to_str(baseline_tier);
        let mut router = TierRouter::new(router_config).map_err(|_| Error::invalid())?;
        let selector = parse_session_selector(&params, baseline_tier)?;
        router.update_baseline(selector.clone()).map_err(|_| Error::invalid())?;
        let mut settings = serde_json::to_value(&selector)?;
        settings["ultra"] = json!(ultra);
        if let (Some(origin), Some(cfg)) = (origin, automation_cfg) {
            settings["origin"] = json!(origin);
            settings["automation_id"] = json!(cfg.id);
            settings["completion_markers"] = json!(cfg.completion_markers);
            if let Some(target) = child_target {
                let ov = automation::ChildRouteOverride {
                    target: target.clone(),
                    slots: cfg.subagent_slots.map(usize::from),
                    label: Some(cfg.name.clone()),
                };
                settings["child_override"] = json!(ov);
                if origin == "auto_makefun" {
                    // Backwards-compatible legacy field for older inspection tools.
                    settings["makefun_child"] = json!(target);
                }
            }
        }
        let settings_str = serde_json::to_string(&settings)?;
        let resolved = router.baseline().clone();
        let selection = inherited_selection
            .unwrap_or_else(|| harness_types::auto_tier::AutoSelection::manual(baseline_tier, resolved.thinking));
        let selection_json = serde_json::to_string(&selection)?;
        let features_json = serde_json::to_value(&features)?;

        // 原子写入 workspace + stream + session + session.created + command_dedupe
        // Atomically commit workspace + stream + session + session.created + command_dedupe.
        let features_str = serde_json::to_string(&features_json)?;
        let policy_str = serde_json::to_string(&json!({"policy_id": policy_id}))?;
        let created_payload = serde_json::to_string(&json!({
            "session_id": session_id,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "title": title,
            "baseline_tier": baseline_tier_str,
            "active_tier": baseline_tier_str,
            "backend": resolved.provider_id.as_str(),
            "model": resolved.model_id,
            "explicit_model": selector.explicit_model,
            "thinking": thinking_to_str(resolved.thinking),
            "features": features_json,
            "auto_tier_selection":selection,
            "ultra": ultra,
            "origin": origin,
            "policy_id": policy_id,
        }))?;
        let acceptance = json!({
            "session_id": session_id,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "seq": "1",
            "operation_id": operation_id,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let ws_id = workspace_id.clone();
        let sid = session_id.clone();

        let out = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    tx.execute(
                        "INSERT OR IGNORE INTO workspace (id, path_display, path_key, created_at_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        (&ws_id, &ws_display, &ws_key, now),
                    )?;
                    tx.execute(
                        "INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 1)",
                        [&sid],
                    )?;
                    tx.execute(
                        "INSERT INTO session (
                            id, workspace_id, title, baseline_tier, active_tier,
                            backend_id, model_id, features_json, policy_json, settings_json, current_thinking,
                            state, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?10, ?11, 'idle', ?9, ?9)",
                        (
                            &sid,
                            &ws_id,
                            &title,
                            baseline_tier_str,
                            resolved.provider_id.as_str(),
                            &resolved.model_id,
                            &features_str,
                            &policy_str,
                            now,
                            &settings_str,
                            thinking_to_str(resolved.thinking),
                        ),
                    )?;
                    tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(format!("auto_selection:{sid}"),&selection_json))?;
                    // Neither an Ultra role default nor a scheduled run is a new user preference.
                    if !use_ultra_default && origin.is_none() {
                        tx.execute("INSERT INTO meta(key,value_json) VALUES ('auto_selection:last',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[&selection_json])?;
                    }
                    tx.execute(
                        "INSERT INTO event (
                            event_id, stream_id, seq, type, event_version, at_ms, payload_json
                         ) VALUES (?1, ?2, 1, 'session.created', 1, ?3, ?4)",
                        (&event_id, &sid, now, &created_payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    if let Some(event_id) = &listed_event {
                        crate::replay::list_session_in_tx(tx, event_id, &sid, &title, now)?;
                    }
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })?;

        if let Some(sid_str) = out.get("session_id").and_then(Value::as_str) {
            let _ = self.ensure_session(sid_str)?;
        }
        Ok(out)
    }
}

/// 标题是否仍是创建时的占位符（服务端统一判定，避免各端各自猜测）。
/// Whether a title is still the creation-time placeholder; one server-side rule for every client.
pub(in crate::runtime_bridge) fn is_placeholder_session_title(raw: &str) -> bool {
    let title = raw.trim();
    if title.is_empty() || title.eq_ignore_ascii_case("new session") || title == "新会话" {
        return true;
    }
    let rest = title.strip_prefix("会话").unwrap_or(title);
    let rest = rest.trim_start_matches(|c: char| c == '/' || c.is_whitespace());
    let rest = rest.strip_prefix("Session").unwrap_or(rest).trim();
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// 用首条用户消息的首行生成规范标题（折叠空白，最多 36 个字符）。
/// Build the canonical title from the first non-empty line of the first user message.
pub(in crate::runtime_bridge) fn derive_session_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(36).collect();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

//! The automation.* commands of the web UI.

use super::*;

impl RuntimeService {
    fn automation_status(&self, automation: &WorkflowAutomation) -> Result<Value> {
        let now = auth::now_ms();
        let next_run = if automation.enabled { next_run_ms(&self.store, &automation.schedule, now)? } else { None };
        let aid = automation.id.clone();
        let is_makefun = aid == AUTO_MAKEFUN_ID;
        let auto_clone = automation.clone();
        let (running, latest, last_error, last_run) = self.store.read_with(move |db| {
            let running = automation_running_count(db, &self.pending_submissions, &auto_clone)?;
            let latest_sql = if is_makefun {
                "SELECT (SELECT json_object('id',id,'title',title,'at',created_at_ms)
                 FROM session WHERE parent_session_id IS NULL AND state!='deleted'
                 AND (json_extract(settings_json,'$.automation_id')=?1 OR json_extract(settings_json,'$.origin')='auto_makefun')
                 ORDER BY created_at_ms DESC LIMIT 1)"
            } else {
                "SELECT (SELECT json_object('id',id,'title',title,'at',created_at_ms)
                 FROM session WHERE parent_session_id IS NULL AND state!='deleted'
                 AND json_extract(settings_json,'$.automation_id')=?1
                 ORDER BY created_at_ms DESC LIMIT 1)"
            };
            let latest: Option<String> = db.query_row(latest_sql, [&aid], |r| r.get(0))?;
            let err_key = if is_makefun {
                "makefun:last_failure".to_owned()
            } else {
                format!("automation:last_failure:{aid}")
            };
            let err: Option<String> = db.query_row(
                "SELECT (SELECT value_json FROM meta WHERE key=?1)",
                [&err_key],
                |r| r.get(0),
            )?;
            let last_key = format!("automation:last_run:{aid}");
            let last_run: Option<String> = db.query_row(
                "SELECT (SELECT value_json FROM meta WHERE key=?1)",
                [&last_key],
                |r| r.get(0),
            )?;
            Ok((running, latest, err, last_run))
        })?;
        let mut status = json!({
            "running": running,
            "next_run_at_ms": next_run,
            "last_error": last_error.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        });
        if let Some(last_run_ms) = last_run.as_deref().and_then(|s| s.parse::<i64>().ok()) {
            status["last_run_at_ms"] = json!(last_run_ms);
        }
        if let Some(raw) = latest {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if status.get("last_run_at_ms").is_none() {
                    if let Some(at) = val["at"].as_i64() {
                        status["last_run_at_ms"] = json!(at);
                    }
                }
                status["latest_session"] = val;
            }
        }
        Ok(status)
    }

    /// `automation.list` — list all configured workflow automations with live status.
    pub fn automation_list(&self) -> Result<Value> {
        let automations = load_automations(&self.store)?;
        let mut out = Vec::with_capacity(automations.len());
        for a in automations {
            let status = self.automation_status(&a)?;
            out.push(a.to_public_json(status));
        }
        Ok(json!({ "automations": out }))
    }

    /// `automation.save` — create or update a workflow automation definition.
    pub fn automation_save(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let cmd = parse_idempotent_command(device, "automation.save", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let mut input = params.get("automation").cloned().ok_or_else(Error::invalid)?;
        if !input.is_object() {
            return Err(Error::invalid());
        }
        if input.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
            input["id"] = json!(format!("auto_{}", &auth::random_secret()?[..12]));
        }
        let mut automation: WorkflowAutomation = serde_json::from_value(input).map_err(|_| Error::invalid())?;
        automation.owner_device_id = Some(device.id.clone());
        automation.validate()?;

        // Validate routes if explicit model/effort overrides are provided.
        if automation.main_model.is_some()
            || automation.main_effort.is_some()
            || automation.subagent_model.is_some()
            || automation.subagent_effort.is_some()
        {
            let mut router = self.load_tier_config("_automation", Tier::Med, None)?;
            self.resolve_automation_routes(&automation, &mut router)?;
        }

        // If `.auto/prompt.md` exists inside the automation workspace, keep it synced with UI edits
        // while refusing to clobber a real workspace prompt with the short fallback string.
        if let Some((prompt_path, current_disk_text)) = automation.workspace_prompt_file() {
            let incoming = automation.prompt_template.as_str();
            if !incoming.trim().is_empty()
                && incoming.trim() != auto_makefun::DEFAULT_PROMPT.trim()
                && incoming.trim() != current_disk_text.trim()
            {
                std::fs::write(&prompt_path, incoming).map_err(|_| Error::rpc(-32603, "AUTOMATION_PROMPT_WRITE"))?;
            }
        }

        let mut list = load_automations(&self.store)?;
        let enabled_transition = if let Some(existing) = list.iter_mut().find(|a| a.id == automation.id) {
            let trans = automation.enabled && !existing.enabled;
            *existing = automation.clone();
            trans
        } else {
            let trans = automation.enabled;
            list.push(automation.clone());
            trans
        };

        let saved_for_sync = automation.clone();
        let saved_at = auth::now_ms();
        let owner_id = device.id.clone();
        let cmd_clone = cmd.clone();
        let status = self.automation_status(&automation)?;
        let acceptance = json!({
            "automation": automation.to_public_json(status),
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;

        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                return Ok(prev);
            }
            save_automations_in_tx(tx, &list)?;
            if matches!(saved_for_sync.schedule, ScheduleSpec::Cron { .. }) {
                // Catch-up starts here: a slot that passed before this save was not missed.
                tx.execute(
                    "INSERT INTO meta(key,value_json) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json
                     WHERE CAST(meta.value_json AS INTEGER) < CAST(excluded.value_json AS INTEGER)",
                    (format!("automation:slot:{}", saved_for_sync.id), (saved_at / MINUTE_MS * MINUTE_MS - 1).to_string()),
                )?;
            }
            // Keep legacy `config_entry.auto_makefun` synchronized when saving the auto_makefun template.
            if saved_for_sync.id == AUTO_MAKEFUN_ID {
                let legacy = auto_makefun::Settings::from_automation(&saved_for_sync);
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT body_json FROM config_entry WHERE scope='machine' AND owner_id='default'",
                        [],
                        |r| r.get(0),
                    )
                    .ok();
                let mut body: Value = existing
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("auto_makefun".into(), json!(legacy));
                    obj.insert("makefun_owner".into(), json!(owner_id));
                }
                let body_str = serde_json::to_string(&body)?;
                tx.execute(
                    "INSERT INTO config_entry (scope, owner_id, revision, body_json)
                     VALUES ('machine', 'default', 1, ?1)
                     ON CONFLICT(scope, owner_id) DO UPDATE SET
                        revision = config_entry.revision + 1,
                        body_json = excluded.body_json",
                    [&body_str],
                )?;
                if enabled_transition {
                    tx.execute(
                        "INSERT OR REPLACE INTO meta(key,value_json) VALUES('makefun:slot','-1')",
                        [],
                    )?;
                }
            }
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?;

        self.registry.makefun.wake.notify_one();
        Ok(out)
    }

    /// `automation.delete` — delete a workflow automation by id.
    pub fn automation_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let cmd = parse_idempotent_command(device, "automation.delete", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let mut list = load_automations(&self.store)?;
        let before = list.len();
        list.retain(|a| a.id != id);
        let deleted = list.len() < before;

        let acceptance = json!({
            "id": id,
            "deleted": deleted,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let id_tx = id.clone();

        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                return Ok(prev);
            }
            save_automations_in_tx(tx, &list)?;
            if id_tx == AUTO_MAKEFUN_ID {
                // Disable legacy auto_makefun config entry if present.
                if let Ok(raw) = tx.query_row(
                    "SELECT body_json FROM config_entry WHERE scope='machine' AND owner_id='default'",
                    [],
                    |r| r.get::<_, String>(0),
                ) {
                    if let Ok(mut body) = serde_json::from_str::<Value>(&raw) {
                        if let Some(obj) = body.as_object_mut() {
                            obj.remove("auto_makefun");
                        }
                        let updated = serde_json::to_string(&body)?;
                        tx.execute(
                            "UPDATE config_entry SET revision=revision+1, body_json=?1 WHERE scope='machine' AND owner_id='default'",
                            [&updated],
                        )?;
                    }
                }
            }
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?;
        self.registry.makefun.wake.notify_one();
        Ok(out)
    }

    /// `automation.run` — immediately trigger one run of a configured workflow automation.
    pub async fn automation_run(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Send)?;
        let cmd = parse_idempotent_command(device, "automation.run", &params)?;
        let _one_at_a_time = self.registry.makefun.manual_run.lock().await;
        if let Some(replayed) = persistence::lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let id = params
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let prompt_override = params
            .get("prompt_override")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let list = load_automations(&self.store)?;
        let automation = list.into_iter().find(|a| a.id == id).ok_or_else(Error::not_found)?;

        let (session_id, input_id) = self.launch_automation(device, &automation, prompt_override.as_deref()).await?;

        let acceptance = json!({
            "id": id,
            "session_id": session_id,
            "input_id": input_id,
            "status": "started",
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        Ok(self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                return Ok(prev);
            }
            let gseq: u64 =
                tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                    r.get(0)
                })?;
            insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?)
    }
}

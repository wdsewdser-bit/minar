//! The automation.* commands of the web UI.

use super::*;
use harness_store::{meta, StoreError};
use persistence::insert_dedupe_only_in_tx;

/// What the web UI shows about the runs of an automation.
fn run_status(
    db: &rusqlite::Connection,
    pending: &Mutex<HashMap<String, usize>>,
    automation: &WorkflowAutomation,
    now_ms: i64,
) -> std::result::Result<Value, StoreError> {
    let next_run = if automation.enabled { automation.schedule.next_run(db, now_ms)? } else { None };
    let mut status = json!({
        "running": running_count(db, pending, &automation.id)?,
        "next_run_at_ms": next_run,
        "last_error": meta::get::<Value>(db, &failure_key(&automation.id))?,
    });
    let last_run: Option<Value> = meta::get(db, &last_run_key(&automation.id))?;
    let latest = latest_session(db, &automation.id)?;
    if let Some(at) = last_run.or_else(|| latest.as_ref().map(|session| session["at"].clone())) {
        status["last_run_at_ms"] = at;
    }
    if let Some(latest) = latest {
        status["latest_session"] = latest;
    }
    Ok(status)
}

/// The automation that a command names.
fn named_automation(params: &Value) -> Result<String> {
    let id = params["id"].as_str().map(str::trim).filter(|id| !id.is_empty() && id.len() <= 64);
    id.map(str::to_owned).ok_or_else(Error::invalid)
}

/// Writes the prompt to the `.auto/prompt.md` of the workspace, if there is one: that file is what a run reads. The short
/// default prompt never replaces it.
fn update_prompt_file(automation: &WorkflowAutomation) -> Result<()> {
    let Some((path, on_disk)) = automation.workspace_prompt_file() else { return Ok(()) };
    let prompt = automation.prompt_template.trim();
    if prompt.is_empty() || prompt == auto_makefun::DEFAULT_PROMPT.trim() || prompt == on_disk.trim() {
        return Ok(());
    }
    std::fs::write(path, &automation.prompt_template).map_err(|_| Error::rpc(-32603, "AUTOMATION_PROMPT_WRITE"))
}

/// Puts an automation into the stored list and into what else depends on it.
fn save_in_tx(
    tx: &rusqlite::Transaction<'_>,
    automation: &WorkflowAutomation,
    now_ms: i64,
) -> std::result::Result<(), StoreError> {
    let (mut list, _) = read_automations(tx)?;
    let before = list.iter_mut().find(|a| a.id == automation.id);
    let was_enabled = before.as_ref().is_some_and(|old| old.enabled);
    let same_schedule = before.as_ref().is_some_and(|old| old.schedule == automation.schedule);
    match before {
        Some(before) => *before = automation.clone(),
        None => list.push(automation.clone()),
    }
    save_automations(tx, &list)?;
    if automation.enabled && !(was_enabled && same_schedule) {
        // The schedule starts now, so its first run is the next one that the web UI shows. The slot around now is over.
        if let Some(slot) = automation.schedule.current_slot(tx, now_ms)? {
            claim_slot(tx, &automation.id, slot)?;
        }
    }
    if automation.id != AUTO_MAKEFUN_ID {
        return Ok(());
    }
    stored_settings::update_config_in_tx(tx, "machine", "default", |settings| {
        settings.insert("auto_makefun".into(), json!(auto_makefun::Settings::from_automation(automation)));
        settings.insert("makefun_owner".into(), json!(automation.owner_device_id));
        Ok(())
    })?;
    if automation.enabled && !was_enabled && automation.schedule == ScheduleSpec::Hourly {
        auto_makefun::run_soon(tx)?;
    }
    Ok(())
}

impl RuntimeService {
    /// All automations with their live status.
    pub fn automation_list(&self) -> Result<Value> {
        let automations = load_automations(&self.store)?;
        let now = auth::now_ms();
        let statuses = self.store.read_with(|db| {
            let status = |a| run_status(db, &self.pending_submissions, a, now);
            automations.iter().map(status).collect::<std::result::Result<Vec<_>, _>>()
        })?;
        let shown: Vec<Value> = automations.iter().zip(statuses).map(|(a, status)| a.to_public_json(status)).collect();
        Ok(json!({ "automations": shown }))
    }

    /// Creates an automation or replaces the one with the same id.
    pub fn automation_save(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let cmd = parse_idempotent_command(device, "automation.save", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let mut input = params.get("automation").cloned().filter(Value::is_object).ok_or_else(Error::invalid)?;
        if input["id"].as_str().is_none_or(|id| id.trim().is_empty()) {
            input["id"] = json!(format!("auto_{}", &auth::random_secret()?[..12]));
        }
        let mut automation: WorkflowAutomation = serde_json::from_value(input).map_err(|_| Error::invalid())?;
        automation.owner_device_id = Some(device.id.clone());
        automation.validate()?;
        if automation.names_a_route() {
            let mut router = self.load_tier_config("_automation", Tier::Med, None)?;
            self.resolve_automation_routes(&automation, &mut router)?;
        }
        update_prompt_file(&automation)?;

        let mut shown = automation.to_public_json(Value::Null);
        let pending = self.pending_submissions.clone();
        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                return Ok(prev);
            }
            let now = auth::now_ms();
            save_in_tx(tx, &automation, now)?;
            shown["status"] = run_status(tx, &pending, &automation, now)?;
            let acceptance = json!({ "automation": shown });
            insert_dedupe_only_in_tx(tx, &cmd, &acceptance.to_string())?;
            Ok(acceptance)
        })?;
        self.registry.makefun.wake.notify_one();
        Ok(out)
    }

    pub fn automation_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let cmd = parse_idempotent_command(device, "automation.delete", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let id = named_automation(&params)?;
        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                return Ok(prev);
            }
            let (mut list, _) = read_automations(tx)?;
            let before = list.len();
            list.retain(|a| a.id != id);
            let deleted = list.len() < before;
            save_automations(tx, &list)?;
            if deleted && id == AUTO_MAKEFUN_ID {
                // Settings that stay in the machine config would bring it back.
                stored_settings::update_config_in_tx(tx, "machine", "default", |settings| {
                    settings.remove("auto_makefun");
                    Ok(())
                })?;
            }
            let acceptance = json!({ "id": id, "deleted": deleted });
            insert_dedupe_only_in_tx(tx, &cmd, &acceptance.to_string())?;
            Ok(acceptance)
        })?;
        self.registry.makefun.wake.notify_one();
        Ok(out)
    }

    /// Starts one run now, whatever the schedule says.
    pub async fn automation_run(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Send)?;
        let cmd = parse_idempotent_command(device, "automation.run", &params)?;
        let _one_at_a_time = self.registry.makefun.manual_run.lock().await;
        if let Some(replayed) = persistence::lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        let id = named_automation(&params)?;
        let prompt = params["prompt_override"].as_str().map(str::trim).filter(|prompt| !prompt.is_empty());
        let automation =
            load_automations(&self.store)?.into_iter().find(|a| a.id == id).ok_or_else(Error::not_found)?;
        let (session_id, input_id) = self.launch_automation(device, &automation, prompt).await?;
        let acceptance = json!({
            "id": id,
            "session_id": session_id,
            "input_id": input_id,
            "status": "started",
        });
        Ok(self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                return Ok(prev);
            }
            insert_dedupe_only_in_tx(tx, &cmd, &acceptance.to_string())?;
            Ok(acceptance)
        })?)
    }
}

//! The stored list of automations and what the database knows about their runs.

use super::*;

/// Sync legacy `config_entry.auto_makefun` changes into `meta['workflow_automations:v1']`
/// inside an existing SQLite write transaction so legacy RPC clients and `automation.*` stay aligned.
pub(in crate::runtime_bridge) fn sync_legacy_makefun_in_tx(
    tx: &rusqlite::Transaction<'_>,
    cfg: &auto_makefun::Settings,
    owner: Option<String>,
) -> std::result::Result<(), harness_store::StoreError> {
    let raw_list: Option<String> =
        tx.query_row("SELECT (SELECT value_json FROM meta WHERE key = ?1)", [META_AUTOMATIONS_KEY], |r| r.get(0))?;
    let mut automations: Vec<WorkflowAutomation> =
        raw_list.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    let migrated = WorkflowAutomation::from_makefun_settings(cfg, owner);
    if let Some(existing) = automations.iter_mut().find(|a| a.id == AUTO_MAKEFUN_ID) {
        existing.enabled = migrated.enabled;
        existing.concurrency_limit = migrated.concurrency_limit;
        existing.workspace_root = migrated.workspace_root;
        existing.main_model = migrated.main_model;
        existing.main_effort = migrated.main_effort;
        existing.subagent_model = migrated.subagent_model;
        existing.subagent_effort = migrated.subagent_effort;
        if existing.name == "Auto Make.fun" {
            existing.name = "定时自动任务".to_owned();
        }
        if migrated.owner_device_id.is_some() {
            existing.owner_device_id = migrated.owner_device_id;
        }
    } else {
        automations.insert(0, migrated);
    }
    save_automations_in_tx(tx, &automations)
}

/// Load all persisted workflow automations, transparently auto-migrating any legacy `auto_makefun`
/// machine config into `workflow_automations:v1` without synthesizing phantom defaults on fresh installs.
pub(crate) fn load_automations(store: &Store) -> Result<Vec<WorkflowAutomation>> {
    let (raw_list, legacy_cfg, legacy_owner) = store.read_with(|db| {
        let list: Option<String> =
            db.query_row("SELECT (SELECT value_json FROM meta WHERE key = ?1)", [META_AUTOMATIONS_KEY], |r| r.get(0))?;
        let legacy: Option<(Option<String>, Option<String>)> = db
            .query_row(
                "SELECT json_extract(body_json,'$.auto_makefun'), json_extract(body_json,'$.makefun_owner')
                 FROM config_entry WHERE scope='machine' AND owner_id='default'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        Ok((list, legacy.as_ref().and_then(|x| x.0.clone()), legacy.and_then(|x| x.1)))
    })?;

    let had_persisted_list = raw_list.is_some();
    let mut automations: Vec<WorkflowAutomation> =
        raw_list.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();

    let mut needs_persist = false;
    for item in &mut automations {
        if item.id == AUTO_MAKEFUN_ID && item.name == "Auto Make.fun" {
            item.name = "定时自动任务".to_owned();
            needs_persist = true;
        }
    }

    // Backwards-compatible migration / sync with legacy `config_entry.auto_makefun`.
    if let Some(raw_legacy) = legacy_cfg {
        if let Ok(cfg) = serde_json::from_str::<auto_makefun::Settings>(&raw_legacy) {
            let migrated = WorkflowAutomation::from_makefun_settings(&cfg, legacy_owner);
            if let Some(existing) = automations.iter_mut().find(|a| a.id == AUTO_MAKEFUN_ID) {
                existing.enabled = migrated.enabled;
                existing.concurrency_limit = migrated.concurrency_limit;
                existing.workspace_root = migrated.workspace_root;
                existing.main_model = migrated.main_model;
                existing.main_effort = migrated.main_effort;
                existing.subagent_model = migrated.subagent_model;
                existing.subagent_effort = migrated.subagent_effort;
                if migrated.owner_device_id.is_some() {
                    existing.owner_device_id = migrated.owner_device_id;
                }
            } else {
                automations.insert(0, migrated);
                needs_persist = true;
            }
            if !had_persisted_list {
                needs_persist = true;
            }
        }
    }

    if needs_persist {
        let to_save = automations.clone();
        let _ = store.write_with(move |tx, _| save_automations_in_tx(tx, &to_save));
    }

    Ok(automations)
}

pub(super) fn save_automations_in_tx(
    tx: &rusqlite::Transaction<'_>,
    automations: &[WorkflowAutomation],
) -> std::result::Result<(), harness_store::StoreError> {
    let raw = serde_json::to_string(automations)?;
    tx.execute(
        "INSERT INTO meta(key, value_json) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        (META_AUTOMATIONS_KEY, raw),
    )?;
    Ok(())
}

pub(super) fn automation_running_count(
    tx: &rusqlite::Connection,
    pending: &Mutex<HashMap<String, usize>>,
    automation: &WorkflowAutomation,
) -> std::result::Result<usize, rusqlite::Error> {
    let sql = if automation.id == AUTO_MAKEFUN_ID {
        "SELECT s.id, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
                AND r.state IN ('starting','running','gated','stopping')) FROM session s
                WHERE s.parent_session_id IS NULL AND s.state NOT IN ('archived','deleted')
                AND (json_extract(s.settings_json,'$.automation_id')=?1
                     OR json_extract(s.settings_json,'$.origin')='auto_makefun')"
    } else {
        "SELECT s.id, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
                AND r.state IN ('starting','running','gated','stopping')) FROM session s
                WHERE s.parent_session_id IS NULL AND s.state NOT IN ('archived','deleted')
                AND json_extract(s.settings_json,'$.automation_id')=?1"
    };
    let mut stmt = tx.prepare(sql)?;
    let mut rows = stmt.query([&automation.id])?;
    let pending = pending.lock().expect("pending");
    let mut running = 0;
    while let Some(row) = rows.next()? {
        if row.get::<_, bool>(1)? || pending.contains_key(&row.get::<_, String>(0)?) {
            running += 1;
        }
    }
    Ok(running)
}

pub(super) fn record_automation_error(store: &Store, automation_id: &str, reason: &str) {
    let key = if automation_id == AUTO_MAKEFUN_ID {
        "makefun:last_failure".to_owned()
    } else {
        format!("automation:last_failure:{automation_id}")
    };
    let raw = json!(reason).to_string();
    let _ = store.write_with(move |tx, _| {
        tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)", (&key, &raw))?;
        Ok(())
    });
}

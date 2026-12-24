//! The stored list of automations and what the database knows about their runs.

use super::*;
use harness_store::{meta, StoreError};
use rusqlite::{Connection, OptionalExtension, Transaction};

/// Puts the make.fun settings that `features.set` has just received into the list of automations.
pub(in crate::runtime_bridge) fn sync_legacy_makefun_in_tx(
    tx: &Transaction<'_>,
    settings: &auto_makefun::Settings,
    owner: Option<String>,
) -> std::result::Result<(), StoreError> {
    let (mut automations, _) = read_automations(tx)?;
    merge_makefun(&mut automations, settings, owner);
    save_automations(tx, &automations)
}

/// Takes over the settings that the machine config keeps for make.fun. True when that adds an entry to the list.
fn merge_makefun(
    automations: &mut Vec<WorkflowAutomation>,
    settings: &auto_makefun::Settings,
    owner: Option<String>,
) -> bool {
    let machine = WorkflowAutomation::from_makefun_settings(settings, owner);
    let Some(entry) = automations.iter_mut().find(|a| a.id == AUTO_MAKEFUN_ID) else {
        automations.insert(0, machine);
        return true;
    };
    entry.enabled = machine.enabled;
    entry.concurrency_limit = machine.concurrency_limit;
    entry.workspace_root = machine.workspace_root;
    entry.main_model = machine.main_model;
    entry.main_effort = machine.main_effort;
    entry.subagent_model = machine.subagent_model;
    entry.subagent_effort = machine.subagent_effort;
    if machine.owner_device_id.is_some() {
        entry.owner_device_id = machine.owner_device_id;
    }
    false
}

/// All automations, with the make.fun settings of the machine config taken over. The flag is true when the stored list
/// does not have that entry yet.
pub(in crate::runtime_bridge) fn read_automations(
    db: &Connection,
) -> std::result::Result<(Vec<WorkflowAutomation>, bool), StoreError> {
    let mut automations: Vec<WorkflowAutomation> = meta::get(db, META_AUTOMATIONS_KEY)?.unwrap_or_default();
    let config: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT json_extract(body_json,'$.auto_makefun'), json_extract(body_json,'$.makefun_owner')
             FROM config_entry WHERE scope='machine' AND owner_id='default'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut added = false;
    if let Some((Some(settings), owner)) = config {
        if let Ok(settings) = serde_json::from_str(&settings) {
            added = merge_makefun(&mut automations, &settings, owner);
        }
    }
    Ok((automations, added))
}

pub(in crate::runtime_bridge) fn load_automations(store: &Store) -> Result<Vec<WorkflowAutomation>> {
    let (automations, added) = store.read_with(read_automations)?;
    if added {
        // Read again inside the write: another command may have changed the list in between.
        let _ = store.write_with(|tx, _| save_automations(tx, &read_automations(tx)?.0));
    }
    Ok(automations)
}

pub(super) fn save_automations(
    tx: &Transaction<'_>,
    automations: &[WorkflowAutomation],
) -> std::result::Result<(), StoreError> {
    meta::set(tx, META_AUTOMATIONS_KEY, automations)
}

fn slot_key(automation_id: &str) -> String {
    format!("automation:slot:{automation_id}")
}

/// The last slot that ran, or that was skipped.
pub(super) fn claimed_slot(db: &Connection, automation_id: &str) -> std::result::Result<Option<i64>, StoreError> {
    Ok(meta::get_raw(db, &slot_key(automation_id))?.and_then(|slot| slot.parse().ok()))
}

/// Marks a slot and all before it as done. False when that is so already.
pub(super) fn claim_slot(
    tx: &Transaction<'_>,
    automation_id: &str,
    slot: i64,
) -> std::result::Result<bool, StoreError> {
    if claimed_slot(tx, automation_id)?.is_some_and(|claimed| claimed >= slot) {
        return Ok(false);
    }
    meta::set(tx, &slot_key(automation_id), &slot)?;
    Ok(true)
}

/// The sessions `s` that automation `?1` started. The first make.fun sessions do not name their automation.
const OWN_SESSIONS: &str = "s.parent_session_id IS NULL AND (json_extract(s.settings_json,'$.automation_id')=?1
    OR (?1='auto-makefun' AND json_extract(s.settings_json,'$.origin')='auto_makefun'))";

/// How many sessions of an automation have a turn that runs or is about to.
pub(in crate::runtime_bridge) fn running_count(
    db: &Connection,
    pending: &Mutex<HashMap<String, usize>>,
    automation_id: &str,
) -> std::result::Result<usize, StoreError> {
    let mut stmt = db.prepare(&format!(
        "SELECT s.id, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
            AND r.state IN ('starting','running','gated','stopping'))
         FROM session s WHERE s.state NOT IN ('archived','deleted') AND {OWN_SESSIONS}"
    ))?;
    let mut rows = stmt.query([automation_id])?;
    let pending = pending.lock().expect("pending");
    let mut running = 0;
    while let Some(row) = rows.next()? {
        if row.get::<_, bool>(1)? || pending.contains_key(&row.get::<_, String>(0)?) {
            running += 1;
        }
    }
    Ok(running)
}

/// Id, title and start of the newest session of an automation.
pub(in crate::runtime_bridge) fn latest_session(
    db: &Connection,
    automation_id: &str,
) -> std::result::Result<Option<Value>, StoreError> {
    let newest = format!(
        "SELECT json_object('id',s.id,'title',s.title,'at',s.created_at_ms) FROM session s
         WHERE s.state!='deleted' AND {OWN_SESSIONS} ORDER BY s.created_at_ms DESC LIMIT 1"
    );
    let session: Option<String> = db.query_row(&newest, [automation_id], |r| r.get(0)).optional()?;
    Ok(session.map(|session| serde_json::from_str(&session)).transpose()?)
}

/// Where the time of the last start is kept.
pub(super) fn last_run_key(automation_id: &str) -> String {
    format!("automation:last_run:{automation_id}")
}

/// Where the reason of the last failed start is kept.
pub(super) fn failure_key(automation_id: &str) -> String {
    match automation_id {
        AUTO_MAKEFUN_ID => "makefun:last_failure".to_owned(),
        id => format!("automation:last_failure:{id}"),
    }
}

pub(in crate::runtime_bridge) fn record_failed_start(store: &Store, automation_id: &str, reason: &str) {
    eprintln!("automation {automation_id} did not start: {reason}");
    let (key, reason) = (failure_key(automation_id), reason.to_owned());
    if let Err(error) = store.write_with(move |tx, _| meta::set(tx, &key, &reason)) {
        eprintln!("could not keep the reason: {error}");
    }
}

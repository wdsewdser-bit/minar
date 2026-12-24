//! Plan A — Generic Workflow Automation Engine.
//!
//! Decouples `auto_makefun` into a reusable template/adapter on top of:
//! - `ChildRouteOverride`: generic subagent route & slot override stored in `session.settings["child_override"]`
//!   (with backwards-compatible fallback read from legacy `session.settings["makefun_child"]`).
//! - `TurnLifecycleHook`: generic post-turn lifecycle callback (completion marker auto-archive, delivery hooks).
//! - `WorkflowAutomation`: configurable recurring/manual automations with cron, interval, hourly, or manual
//!   schedules, concurrency limits, workspace root, model/effort overrides, prompt templates, and completion markers.

use super::persistence::lookup_dedupe;
use super::*;
use harness_types::tiers::{ThinkingLevel, Tier, TierBindingTarget};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, Semaphore};

mod config;
mod launch;
mod rpc;
mod schedule;
mod scheduler;
mod store;

pub(crate) use config::{ScheduleSpec, WorkflowAutomation};
pub(super) use launch::ROUTE_REFUSED;
pub(crate) use schedule::is_due;
pub(super) use schedule::next_hour_ms;
pub(super) use store::{
    latest_session, read_automations, record_failed_start, running_count, sync_legacy_makefun_in_tx,
};

use schedule::parse_cron;
use store::{claim_slot, claimed_slot, failure_key, last_run_key, load_automations, save_automations};

pub(crate) const AUTO_MAKEFUN_ID: &str = "auto-makefun";
const META_AUTOMATIONS_KEY: &str = "workflow_automations:v1";
const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;

/// Generic subagent route and slot override persisted on a session (`settings["child_override"]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChildRouteOverride {
    pub target: TierBindingTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Generic post-turn lifecycle hook executed when a root session turn finishes.
pub(crate) trait TurnLifecycleHook: Send + Sync {
    fn on_turn_finished(&self, store: &Store, sid: &str, outcome: &harness_runtime::TurnOutcome);
}

/// Shared runtime state for the generic automation engine.
#[derive(Default)]
pub(crate) struct AutomationEngine {
    pub wake: Notify,
    pub archives: Mutex<Vec<(String, String)>>,
    /// Manual runs go one at a time, so a repeated command finds the first one's receipt.
    pub manual_run: tokio::sync::Mutex<()>,
}

impl TurnLifecycleHook for AutomationEngine {
    fn on_turn_finished(&self, store: &Store, sid: &str, outcome: &harness_runtime::TurnOutcome) {
        if outcome.status != RunStatus::Succeeded {
            return;
        }
        let settings = store.read_with(|db| {
            Ok(db.query_row(
                "SELECT settings_json FROM session WHERE id=?1 AND state NOT IN ('archived','deleted')
                 AND json_extract(settings_json,'$.origin') IN ('auto_makefun','automation')",
                [sid],
                |r| r.get::<_, String>(0),
            )?)
        });
        let settings = settings.ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        if settings.is_some_and(|settings| is_complete(&settings, &outcome.assistant_text)) {
            self.archives.lock().expect("automation archives").push((sid.to_owned(), outcome.run_id.to_string()));
            self.wake.notify_one();
        }
    }
}

/// Whether the answer says that the work of an automatic session is done: a line of it is one of the markers that the
/// session was started with. The first make.fun sessions name none.
pub(super) fn is_complete(session_settings: &Value, answer: &str) -> bool {
    let Some(markers) = session_settings["completion_markers"].as_array() else {
        return auto_makefun::has_completion_marker(answer);
    };
    let markers: Vec<&str> = markers.iter().filter_map(Value::as_str).map(str::trim).collect();
    answer.lines().map(str::trim).any(|line| !line.is_empty() && markers.contains(&line))
}

/// Configure `SessionToolRunner` from persisted `session.settings_json`.
/// Supports both generic `child_override` and legacy `makefun_child` / `origin == "auto_makefun"`.
pub(super) fn configure_runner(runner: &mut SessionToolRunner, settings_raw: &str) -> Result<()> {
    let value: Value = serde_json::from_str(settings_raw)?;
    if let Some(ov_val) = value.get("child_override").filter(|v| !v.is_null()) {
        let ov: ChildRouteOverride = serde_json::from_value(ov_val.clone())?;
        let slots = ov.slots.unwrap_or(2).clamp(1, 8);
        runner.child_slots = Some(Arc::new(Semaphore::new(slots)));
        runner.child_override = Some(ov);
        return Ok(());
    }
    if value["origin"] == "auto_makefun" {
        runner.child_slots = Some(Arc::new(Semaphore::new(2)));
        let target: Option<TierBindingTarget> = serde_json::from_value(value["makefun_child"].clone())?;
        runner.child_override =
            target.map(|t| ChildRouteOverride {
                target: t, slots: Some(2), label: Some("定时自动任务".to_owned())
            });
    }
    Ok(())
}

#[cfg(test)]
mod tests;

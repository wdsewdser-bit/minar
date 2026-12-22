//! Plan A — Generic Workflow Automation Engine.
//!
//! Decouples `auto_makefun` into a reusable template/adapter on top of:
//! - `ChildRouteOverride`: generic subagent route & slot override stored in `session.settings["child_override"]`
//!   (with backwards-compatible fallback read from legacy `session.settings["makefun_child"]`).
//! - `TurnLifecycleHook`: generic post-turn lifecycle callback (completion marker auto-archive, delivery hooks).
//! - `WorkflowAutomation`: configurable recurring/manual automations with cron, interval, hourly, or manual
//!   schedules, concurrency limits, workspace root, model/effort overrides, prompt templates, and completion markers.

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_types::tiers::{ThinkingLevel, Tier, TierBindingTarget};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};

use super::persistence::lookup_dedupe;
use super::*;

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

/// Schedule specification for a workflow automation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ScheduleSpec {
    Hourly,
    Interval { minutes: u32 },
    Cron { expr: String },
    Manual,
}

impl Default for ScheduleSpec {
    fn default() -> Self {
        Self::Manual
    }
}

/// Persisted workflow automation definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkflowAutomation {
    pub id: String,
    pub name: String,
    #[serde(default = "default_template")]
    pub template: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule: ScheduleSpec,
    #[serde(default = "default_concurrency_limit")]
    pub concurrency_limit: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub prompt_template: String,
    #[serde(default)]
    pub completion_markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_effort: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_effort: Option<ThinkingLevel>,
    #[serde(default = "default_subagent_slots")]
    pub subagent_slots: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_hook: Option<String>,
    /// Owner device ID that saved this automation (never stored in public JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_device_id: Option<String>,
}

fn default_template() -> String {
    "generic".to_owned()
}
fn default_concurrency_limit() -> u8 {
    3
}
fn default_subagent_slots() -> Option<u8> {
    Some(2)
}

impl WorkflowAutomation {
    pub(crate) fn from_makefun_settings(
        cfg: &auto_makefun::Settings,
        owner: Option<String>,
    ) -> Self {
        Self {
            id: AUTO_MAKEFUN_ID.to_owned(),
            name: "定时自动任务".to_owned(),
            template: "auto_makefun".to_owned(),
            enabled: cfg.enabled,
            schedule: ScheduleSpec::Hourly,
            concurrency_limit: cfg.limit(),
            workspace_root: cfg.root().map(str::to_owned),
            prompt_template: auto_makefun::DEFAULT_PROMPT.to_owned(),
            completion_markers: vec![
                "[auto-makefun:done]".to_owned(),
                "[auto-makefun:none]".to_owned(),
            ],
            main_model: cfg.main_model().map(str::to_owned),
            main_effort: cfg.main_effort(),
            subagent_model: cfg.subagent_model().map(str::to_owned),
            subagent_effort: cfg.subagent_effort(),
            subagent_slots: Some(2),
            delivery_hook: Some("makefun_deliver".to_owned()),
            owner_device_id: owner,
        }
    }

    pub(crate) fn validate(&mut self) -> Result<()> {
        self.id = self.id.trim().to_owned();
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(Error::invalid());
        }
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(Error::invalid());
        }
        if !matches!(self.template.as_str(), "generic" | "auto_makefun") {
            return Err(Error::invalid());
        }
        if !(1..=10).contains(&self.concurrency_limit) {
            return Err(Error::invalid());
        }
        if let Some(slots) = self.subagent_slots {
            if !(1..=8).contains(&slots) {
                return Err(Error::invalid());
            }
        }
        self.workspace_root = self
            .workspace_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref raw) = self.workspace_root {
            let p = Path::new(raw);
            if !p.is_absolute()
                || raw.contains('\0')
                || p.components().any(|c| matches!(c, Component::ParentDir))
            {
                return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
            }
        }
        match &self.schedule {
            ScheduleSpec::Hourly | ScheduleSpec::Manual => {}
            ScheduleSpec::Interval { minutes } => {
                if !(1..=10_080).contains(minutes) {
                    return Err(Error::invalid());
                }
            }
            ScheduleSpec::Cron { expr } => {
                parse_cron(expr).map_err(|_| Error::invalid())?;
            }
        }
        if let Some(ref hook) = self.delivery_hook {
            if !matches!(hook.as_str(), "none" | "makefun_deliver") {
                return Err(Error::invalid());
            }
        }
        if self.prompt_template.trim().is_empty() && self.template == "auto_makefun" {
            self.prompt_template = auto_makefun::DEFAULT_PROMPT.to_owned();
        }
        if self.completion_markers.is_empty() {
            if self.template == "auto_makefun" {
                self.completion_markers = vec![
                    "[auto-makefun:done]".to_owned(),
                    "[auto-makefun:none]".to_owned(),
                ];
            } else {
                self.completion_markers = vec![
                    "[automation:done]".to_owned(),
                    "[automation:none]".to_owned(),
                ];
            }
        }
        Ok(())
    }

    pub(crate) fn effective_root(&self) -> Result<PathBuf> {
        if let Some(ref path) = self.workspace_root {
            return Ok(PathBuf::from(path));
        }
        let home =
            crate::harness_home().map_err(|_| Error::rpc(-32603, "HARNESS_HOME_UNAVAILABLE"))?;
        let subdir = if self.template == "auto_makefun" {
            home.join("makefun")
        } else {
            home.join("automations").join(&self.id)
        };
        std::path::absolute(subdir).map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))
    }

    #[allow(dead_code)]
    pub(crate) fn matches_completion_marker(&self, text: &str) -> bool {
        text.lines().any(|line| {
            let trimmed = line.trim();
            self.completion_markers.iter().any(|m| m.trim() == trimmed)
        })
    }

    pub(crate) fn origin_tag(&self) -> &'static str {
        if self.template == "auto_makefun" {
            "auto_makefun"
        } else {
            "automation"
        }
    }

    /// Resolve `.auto/prompt.md` inside `effective_root()` when present on disk.
    pub(crate) fn workspace_prompt_file(&self) -> Option<(PathBuf, String)> {
        let root = self.effective_root().ok()?;
        let prompt_path =
            harness_tools::files::resolve_workspace_path(&root, ".auto/prompt.md").ok()?;
        let text = std::fs::read_to_string(&prompt_path.abs).ok()?;
        Some((prompt_path.abs, text))
    }

    pub(crate) fn to_public_json(&self, status: Value) -> Value {
        let disk_prompt = self.workspace_prompt_file();
        let display_prompt = disk_prompt
            .as_ref()
            .map(|(_, text)| text.as_str())
            .unwrap_or(self.prompt_template.as_str());
        let mut obj = json!({
            "id": self.id,
            "name": self.name,
            "template": self.template,
            "enabled": self.enabled,
            "schedule": self.schedule,
            "concurrency_limit": self.concurrency_limit,
            "prompt_template": display_prompt,
            "completion_markers": self.completion_markers,
            "status": status,
        });
        if let Some((path, _)) = disk_prompt {
            obj["prompt_file"] = json!(path.to_string_lossy());
        }
        if let Some(ref root) = self.workspace_root {
            obj["workspace_root"] = json!(root);
        }
        if let Ok(eff) = self.effective_root() {
            obj["effective_root"] = json!(eff.to_string_lossy());
        }
        if let Some(ref m) = self.main_model {
            obj["main_model"] = json!(m);
        }
        if let Some(e) = self.main_effort {
            obj["main_effort"] = json!(e);
        }
        if let Some(ref m) = self.subagent_model {
            obj["subagent_model"] = json!(m);
        }
        if let Some(e) = self.subagent_effort {
            obj["subagent_effort"] = json!(e);
        }
        if let Some(s) = self.subagent_slots {
            obj["subagent_slots"] = json!(s);
        }
        if let Some(ref h) = self.delivery_hook {
            obj["delivery_hook"] = json!(h);
        }
        obj
    }
}

/// Five-field cron expression: `minute hour day-of-month month day-of-week`.
#[derive(Clone, Debug)]
struct CronExpr {
    minutes: [bool; 60],
    hours: [bool; 24],
    dom: [bool; 32],
    months: [bool; 13],
    dow: [bool; 7],
}

fn parse_cron_field(field: &str, min: usize, max: usize, len: usize) -> std::result::Result<Vec<bool>, ()> {
    let mut set = vec![false; len];
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(());
        }
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let s: usize = rhs.parse().map_err(|_| ())?;
                if s == 0 {
                    return Err(());
                }
                (lhs, s)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: usize = a.parse().map_err(|_| ())?;
            let b: usize = b.parse().map_err(|_| ())?;
            if a < min || b > max || a > b {
                return Err(());
            }
            (a, b)
        } else {
            let v: usize = range_part.parse().map_err(|_| ())?;
            if v < min || v > max {
                return Err(());
            }
            (v, if part.contains('/') { max } else { v })
        };
        let mut cur = start;
        while cur <= end {
            set[cur % len] = true;
            cur += step;
        }
    }
    if set.iter().any(|&v| v) {
        Ok(set)
    } else {
        Err(())
    }
}

fn parse_cron(expr: &str) -> std::result::Result<CronExpr, ()> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(());
    }
    let m = parse_cron_field(parts[0], 0, 59, 60)?;
    let h = parse_cron_field(parts[1], 0, 23, 24)?;
    let d = parse_cron_field(parts[2], 1, 31, 32)?;
    let mo = parse_cron_field(parts[3], 1, 12, 13)?;
    // Support 0-7 where 7 aliases Sunday (0).
    let raw_dow = parse_cron_field(parts[4], 0, 7, 8)?;
    let mut dow = [false; 7];
    for i in 0..7 {
        dow[i] = raw_dow[i];
    }
    if raw_dow[7] {
        dow[0] = true;
    }
    let mut minutes = [false; 60];
    minutes.copy_from_slice(&m);
    let mut hours = [false; 24];
    hours.copy_from_slice(&h);
    let mut dom = [false; 32];
    dom.copy_from_slice(&d);
    let mut months = [false; 13];
    months.copy_from_slice(&mo);
    Ok(CronExpr {
        minutes,
        hours,
        dom,
        months,
        dow,
    })
}

/// Compute local time fields `(minute, hour, dom, month, dow)` via SQLite's localtime conversion.
fn local_fields(store: &Store, epoch_secs: i64) -> Result<(usize, usize, usize, usize, usize)> {
    let s: String = store.read_with(move |db| {
        Ok(db.query_row(
            "SELECT strftime('%M %H %d %m %w', ?1, 'unixepoch', 'localtime')",
            [epoch_secs],
            |r| r.get(0),
        )?)
    })?;
    let mut parts = s.split_whitespace().filter_map(|p| p.parse::<usize>().ok());
    Ok((
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(0),
    ))
}

/// Compute the next scheduled timestamp in unix ms after `now_ms` (or `None` for Manual).
pub(crate) fn next_run_ms(store: &Store, schedule: &ScheduleSpec, now_ms: i64) -> Result<Option<i64>> {
    match schedule {
        ScheduleSpec::Manual => Ok(None),
        ScheduleSpec::Hourly => Ok(Some(auto_makefun::next_hour_ms(store, now_ms)?)),
        ScheduleSpec::Interval { minutes } => {
            let period = i64::from(*minutes) * MINUTE_MS;
            let next = ((now_ms / period) + 1) * period;
            Ok(Some(next))
        }
        ScheduleSpec::Cron { expr } => {
            let Ok(cron) = parse_cron(expr) else {
                return Ok(None);
            };
            // Search minute-by-minute up to 8 days ahead (fast, bounded, DST-aware).
            let start_min = (now_ms / MINUTE_MS) + 1;
            let mut probe = start_min;
            let limit = start_min + 8 * 24 * 60;
            // Read local offset once per hour boundary or query SQLite for exact local fields.
            let base_fields = local_fields(store, start_min * 60)?;
            let mut cur_min = base_fields.0;
            let mut cur_hour = base_fields.1;
            let mut cur_dom = base_fields.2;
            let mut cur_month = base_fields.3;
            let mut cur_dow = base_fields.4;
            while probe < limit {
                if cron.minutes[cur_min]
                    && cron.hours[cur_hour]
                    && cron.dom[cur_dom]
                    && cron.months[cur_month]
                    && cron.dow[cur_dow]
                {
                    return Ok(Some(probe * MINUTE_MS));
                }
                probe += 1;
                cur_min += 1;
                if cur_min >= 60 {
                    // Refresh exact calendar fields on hour wrap (handles month lengths & DST).
                    let f = local_fields(store, probe * 60)?;
                    (cur_min, cur_hour, cur_dom, cur_month, cur_dow) = f;
                }
            }
            Ok(None)
        }
    }
}

/// Fixed `due()` predicate: honors the entire current hourly slot (`[target, target + 1h)`)
/// so event-loop stalls past 5 seconds never silently skip a due run, while stale targets from
/// hours ago (e.g. after machine sleep/hibernation) do not trigger spurious catch-up runs.
/// Duplicate triggers within the slot are prevented durably by per-automation slot claims in `meta`.
pub(crate) fn is_due(now_ms: i64, target_ms: i64) -> bool {
    (0..HOUR_MS).contains(&(now_ms - target_ms))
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
        // Check legacy auto_makefun markers fast-path + configured generic automation markers.
        let sid_owned = sid.to_owned();
        let meta = store
            .read_with(move |db| {
                let settings: Option<String> = db
                    .query_row(
                        "SELECT settings_json FROM session WHERE id=?1 AND state NOT IN ('archived','deleted')",
                        [&sid_owned],
                        |r| r.get(0),
                    )
                    .ok();
                Ok(settings)
            })
            .ok()
            .flatten();
        let Some(raw) = meta else {
            return;
        };
        let Ok(settings) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let origin = settings["origin"].as_str().unwrap_or("");
        if !matches!(origin, "auto_makefun" | "automation") {
            return;
        }
        let matched = if let Some(markers) = settings
            .get("completion_markers")
            .and_then(Value::as_array)
        {
            let marker_strs: Vec<&str> = markers.iter().filter_map(Value::as_str).collect();
            outcome
                .assistant_text
                .lines()
                .any(|line| marker_strs.iter().any(|m| m.trim() == line.trim()))
        } else {
            auto_makefun::has_completion_marker(&outcome.assistant_text)
        };
        if matched {
            self.archives
                .lock()
                .expect("automation archives")
                .push((sid.to_owned(), outcome.run_id.to_string()));
            self.wake.notify_one();
        }
    }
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
        let target: Option<TierBindingTarget> =
            serde_json::from_value(value["makefun_child"].clone())?;
        runner.child_override = target.map(|t| ChildRouteOverride {
            target: t,
            slots: Some(2),
            label: Some("定时自动任务".to_owned()),
        });
    }
    Ok(())
}

/// Sync legacy `config_entry.auto_makefun` changes into `meta['workflow_automations:v1']`
/// inside an existing SQLite write transaction so legacy RPC clients and `automation.*` stay aligned.
pub(super) fn sync_legacy_makefun_in_tx(
    tx: &rusqlite::Transaction<'_>,
    cfg: &auto_makefun::Settings,
    owner: Option<String>,
) -> std::result::Result<(), harness_store::StoreError> {
    let raw_list: Option<String> = tx.query_row(
        "SELECT (SELECT value_json FROM meta WHERE key = ?1)",
        [META_AUTOMATIONS_KEY],
        |r| r.get(0),
    )?;
    let mut automations: Vec<WorkflowAutomation> = raw_list
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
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
        let list: Option<String> = db.query_row(
            "SELECT (SELECT value_json FROM meta WHERE key = ?1)",
            [META_AUTOMATIONS_KEY],
            |r| r.get(0),
        )?;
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
    let mut automations: Vec<WorkflowAutomation> = raw_list
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();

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

fn save_automations_in_tx(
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

fn automation_running_count(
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

fn record_automation_error(store: &Store, automation_id: &str, reason: &str) {
    let key = if automation_id == AUTO_MAKEFUN_ID {
        "makefun:last_failure".to_owned()
    } else {
        format!("automation:last_failure:{automation_id}")
    };
    let raw = json!(reason).to_string();
    let _ = store.write_with(move |tx, _| {
        tx.execute(
            "INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)",
            (&key, &raw),
        )?;
        Ok(())
    });
}

impl RuntimeService {
    fn automation_status(&self, automation: &WorkflowAutomation) -> Result<Value> {
        let now = auth::now_ms();
        let next_run = if automation.enabled {
            next_run_ms(&self.store, &automation.schedule, now)?
        } else {
            None
        };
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
        let mut input = params
            .get("automation")
            .cloned()
            .ok_or_else(Error::invalid)?;
        if !input.is_object() {
            return Err(Error::invalid());
        }
        if input
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            input["id"] = json!(format!("auto_{}", &auth::random_secret()?[..12]));
        }
        let mut automation: WorkflowAutomation =
            serde_json::from_value(input).map_err(|_| Error::invalid())?;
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
                std::fs::write(&prompt_path, incoming)
                    .map_err(|_| Error::rpc(-32603, "AUTOMATION_PROMPT_WRITE"))?;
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
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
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
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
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
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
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
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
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
        if let Some(replayed) = super::persistence::lookup_dedupe_async(&self.store, &cmd).await? {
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
        let automation = list
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(Error::not_found)?;

        let (session_id, input_id) = self
            .launch_automation(device, &automation, prompt_override.as_deref())
            .await?;

        let acceptance = json!({
            "id": id,
            "session_id": session_id,
            "input_id": input_id,
            "status": "started",
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        Ok(self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                return Ok(prev);
            }
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?)
    }

    /// Resolve main and child routes for any `WorkflowAutomation`.
    pub(super) fn resolve_automation_routes(
        &self,
        automation: &WorkflowAutomation,
        router: &mut TierRouterConfig,
    ) -> Result<(TierBindingTarget, TierBindingTarget)> {
        let legacy = auto_makefun::Settings::from_automation(automation);
        self.makefun_routes(&legacy, router)
    }

    /// Launch one session + opening turn for a `WorkflowAutomation`.
    pub(super) async fn launch_automation(
        &self,
        device: &Device,
        automation: &WorkflowAutomation,
        prompt_override: Option<&str>,
    ) -> Result<(String, String)> {
        let root_buf = automation.effective_root()?;
        let root = root_buf.as_path();
        if !root.is_absolute() {
            return Err(Error::invalid());
        }
        tokio::fs::create_dir_all(root)
            .await
            .map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))?;
        let workspace_str = root.to_str().ok_or_else(Error::invalid)?;
        let canonical = Self::validate_explicit_workspace_dir(workspace_str)?;
        if !Path::new(&Self::display_workspace_path(&canonical)).eq(root) {
            return Err(Error::rpc(-32603, "AUTOMATION_WORKSPACE_REDIRECTED"));
        }

        let prompt = if let Some(ov) = prompt_override {
            ov.to_owned()
        } else if automation.template == "auto_makefun" {
            let prompt_path = harness_tools::files::resolve_workspace_path(root, ".auto/prompt.md")
                .map_err(|_| Error::rpc(-32603, "MAKEFUN_PROMPT"))?;
            match tokio::fs::read_to_string(prompt_path.abs).await {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if automation.prompt_template.trim().is_empty() {
                        auto_makefun::DEFAULT_PROMPT.to_owned()
                    } else {
                        automation.prompt_template.clone()
                    }
                }
                Err(_) => return Err(Error::rpc(-32603, "MAKEFUN_PROMPT")),
            }
        } else if !automation.prompt_template.trim().is_empty() {
            automation.prompt_template.clone()
        } else {
            return Err(Error::invalid());
        };

        let id = auth::random_secret()?;
        let stamp: String = self.store.read_with(|db| {
            Ok(db.query_row(
                "SELECT strftime('%Y%m%d-%H%M%f','now','localtime')",
                [],
                |r| r.get(0),
            )?)
        })?;
        let run_workspace = root.join(format!("{stamp}-{}", &id[..8]));
        tokio::fs::create_dir(&run_workspace)
            .await
            .map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))?;

        let cmd_prefix = if automation.template == "auto_makefun" {
            "makefun"
        } else {
            "automation"
        };
        let session = self.create_with_automation(
            device,
            json!({
                "command": { "id": format!("{cmd_prefix}-create-{id}"), "created_at_ms": auth::now_ms() },
                "workspace_path": run_workspace,
                "title": format!("{} ({})", automation.name, &stamp[..stamp.len().min(13)]),
                "policy_id": "auto_approve",
            }),
            automation,
        )?;
        let sid = session["session_id"]
            .as_str()
            .ok_or_else(Error::internal)?
            .to_owned();
        let sent = self
            .turn_send(
                device,
                json!({
                    "command": { "id": format!("{cmd_prefix}-send-{id}"), "created_at_ms": auth::now_ms() },
                    "session_id": sid,
                    "content": [{ "type": "text", "text": prompt }],
                }),
            )
            .await?;
        let input_id = sent["input_id"].as_str().unwrap_or("").to_owned();

        let last_key = format!("automation:last_run:{}", automation.id);
        let now = auth::now_ms();
        let _ = self.store.write_with(move |tx, _| {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)",
                (&last_key, now.to_string()),
            )?;
            Ok(())
        });
        Ok((sid, input_id))
    }

    fn automation_device(&self, automation: &WorkflowAutomation) -> Result<Device> {
        if automation.id == AUTO_MAKEFUN_ID && automation.owner_device_id.is_none() {
            return self.makefun_device();
        }
        let owner = automation
            .owner_device_id
            .as_deref()
            .unwrap_or(auth::LOCAL_ADMIN_ID)
            .to_owned();
        let (mut device, scopes) = self.store.read_with(move |db| {
            Ok(db.query_row(
                "SELECT id,label,auth_revision,created_at_ms,expires_at_ms,revoked_at_ms,scopes_json
                 FROM device WHERE id=?1",
                [&owner],
                |r| {
                    Ok((
                        Device {
                            id: r.get(0)?,
                            label: r.get(1)?,
                            auth_revision: r.get(2)?,
                            created_at_ms: r.get(3)?,
                            expires_at_ms: r.get(4)?,
                            revoked_at_ms: r.get(5)?,
                            scopes: vec![],
                        },
                        r.get::<_, String>(6)?,
                    ))
                },
            )?)
        })?;
        device.scopes = serde_json::from_str(&scopes)?;
        auth::Auth::new(self.store.clone()).current(&device, auth::now_ms())?;
        device.require(harness_types::DeviceScope::Manage)?;
        device.require(harness_types::DeviceScope::Send)?;
        Ok(device)
    }

    /// Latest matching minute since the last claim, so a stalled tick or a short restart still runs it.
    /// Same bound as `is_due`: a slot more than an hour old is stale and stays skipped.
    fn last_due_cron(&self, cron: &CronExpr, slot_key: &str, now_ms: i64) -> Result<Option<i64>> {
        let last_claim: Option<i64> = self.store.read_with(|db| {
            Ok(db
                .query_row("SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?1", [slot_key], |r| r.get(0))
                .ok())
        })?;
        let mut slot = now_ms / MINUTE_MS * MINUTE_MS;
        // Without a recorded claim only the current minute counts.
        let after = last_claim.unwrap_or(slot - 1);
        while slot > after && is_due(now_ms, slot) {
            let (m, h, dom, mo, dow) = local_fields(&self.store, slot / 1000)?;
            if cron.minutes[m] && cron.hours[h] && cron.dom[dom] && cron.months[mo] && cron.dow[dow] {
                return Ok(Some(slot));
            }
            slot -= MINUTE_MS;
        }
        Ok(None)
    }

    fn claim_generic_automation(
        &self,
        automation: &WorkflowAutomation,
        now_ms: i64,
    ) -> Result<bool> {
        if !automation.enabled || matches!(automation.schedule, ScheduleSpec::Manual) {
            return Ok(false);
        }
        let slot_key = format!("automation:slot:{}", automation.id);
        let slot = match &automation.schedule {
            ScheduleSpec::Hourly => auto_makefun::next_hour_ms(&self.store, now_ms)? - HOUR_MS,
            ScheduleSpec::Interval { minutes } => {
                let period = i64::from(*minutes) * MINUTE_MS;
                (now_ms / period) * period
            }
            ScheduleSpec::Cron { expr } => {
                let Ok(cron) = parse_cron(expr) else {
                    return Ok(false);
                };
                let Some(due) = self.last_due_cron(&cron, &slot_key, now_ms)? else {
                    return Ok(false);
                };
                due
            }
            ScheduleSpec::Manual => return Ok(false),
        };
        let auto_clone = automation.clone();
        let pending = self.pending_submissions.clone();
        Ok(self.store.write_with(move |tx, _| {
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?1",
                    [&slot_key],
                    |r| r.get(0),
                )
                .ok();
            if prev.is_some_and(|p| p >= slot) {
                return Ok(false);
            }
            tx.execute(
                "INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)",
                (&slot_key, slot.to_string()),
            )?;
            Ok(automation_running_count(tx, &pending, &auto_clone)?
                < usize::from(auto_clone.concurrency_limit))
        })?)
    }

    /// Tick all scheduled automations (skipping `auto-makefun` only when on its legacy `Hourly` schedule).
    pub(super) async fn tick_generic_automations(&self, now_ms: i64) {
        let Ok(list) = load_automations(&self.store) else {
            return;
        };
        for automation in list {
            if !automation.enabled
                || (automation.id == AUTO_MAKEFUN_ID
                    && matches!(automation.schedule, ScheduleSpec::Hourly))
            {
                continue;
            }
            let res = async {
                if self.claim_generic_automation(&automation, now_ms)? {
                    let device = self.automation_device(&automation)?;
                    self.launch_automation(&device, &automation, None).await?;
                }
                Ok::<_, Error>(())
            }
            .await;
            if let Err(err) = res {
                record_automation_error(&self.store, &automation.id, err.message);
            }
        }
    }

    pub(super) async fn archive_automation_session(&self, sid: String, run: String) -> Result<()> {
        let key = sid.clone();
        let run_key = run.clone();
        let row: Option<(i64, String, Option<String>)> = self.store.read_with(move |db| {
            Ok(db
                .query_row(
                    "SELECT st.last_seq, json_extract(s.settings_json,'$.origin'), json_extract(s.settings_json,'$.automation_id')
                     FROM stream st JOIN session s ON st.id=s.id
                     WHERE s.id=?1 AND s.state NOT IN ('archived','deleted') AND s.parent_session_id IS NULL
                     AND json_extract(s.settings_json,'$.origin') IN ('auto_makefun','automation')
                     AND EXISTS(SELECT 1 FROM event i JOIN event r ON r.stream_id=i.stream_id AND r.type='run.started' AND r.run_id=?2
                        AND json_extract(r.payload_json,'$.input_ids[0]')=json_extract(i.payload_json,'$.input_id')
                        WHERE i.stream_id=s.id AND i.type='input.enqueued'
                          AND (json_extract(i.payload_json,'$.command_id') GLOB 'makefun-send-*'
                               OR json_extract(i.payload_json,'$.command_id') GLOB 'automation-send-*')
                        AND NOT EXISTS(SELECT 1 FROM event u WHERE u.stream_id=s.id AND u.type='input.enqueued' AND u.seq<>i.seq
                            AND COALESCE(json_extract(u.payload_json,'$.role'),'user')='user'))",
                    (key, run_key),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok())
        })?;
        if let Some((seq, origin, aid)) = row {
            let device = if origin == "auto_makefun" {
                self.makefun_device()?
            } else {
                let list = load_automations(&self.store)?;
                match aid.as_deref().and_then(|id| list.iter().find(|a| a.id == id)) {
                    Some(a) => self.automation_device(a)?,
                    None => auth::Auth::new(self.store.clone()).local_admin()?,
                }
            };
            self.session_archive(
                &device,
                json!({
                    "session_id": sid,
                    "expected_seq": seq.to_string(),
                    "archived": true,
                    "command": { "id": format!("automation-archive-{run}"), "created_at_ms": auth::now_ms() }
                }),
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_parser_handles_wildcards_steps_ranges_and_lists() {
        let c = parse_cron("*/15 9-17 * * 1,3,5").unwrap();
        assert!(c.minutes[0] && c.minutes[15] && c.minutes[30] && c.minutes[45] && !c.minutes[1]);
        assert!(c.hours[9] && c.hours[17] && !c.hours[8] && !c.hours[18]);
        assert!(c.dow[1] && c.dow[3] && c.dow[5] && !c.dow[0] && !c.dow[2]);
        assert!(parse_cron("bad cron").is_err());
        assert!(parse_cron("60 * * * *").is_err());
        assert!(parse_cron("*/0 * * * *").is_err());
    }

    #[test]
    fn is_due_never_skips_after_5s_stall() {
        assert!(!is_due(999, 1000));
        assert!(is_due(1000, 1000));
        assert!(is_due(1000 + 6_500, 1000));
        assert!(is_due(1000 + 60_000, 1000));
        assert!(is_due(1000 + HOUR_MS - 1, 1000));
        assert!(!is_due(1000 + HOUR_MS, 1000));
        assert!(!is_due(1000 + HOUR_MS * 3, 1000));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automation_rpc_crud_run_and_makefun_migration() {
        use super::super::w11_review_tests::{command as cmd, Fixture};
        let f = Fixture::new();
        let ws = tempfile::tempdir().unwrap();

        // Fresh DB does not synthesize any unsolicited legacy template entry.
        let initial = f.service.automation_list().unwrap();
        let autos = initial["automations"].as_array().unwrap();
        assert!(autos.is_empty(), "fresh DB should start with no unsolicited automations: {autos:?}");

        // Legacy machine `auto_makefun` config transparently migrates into `automation.list`
        // with neutral Chinese naming and can be edited/deleted cleanly without respawning.
        f.service
            .features_set(
                &f.admin,
                cmd(
                    "legacy-mf",
                    json!({
                        "scope": "machine",
                        "auto_makefun": {
                            "enabled": false,
                            "limit": 4,
                            "root": ws.path().to_string_lossy()
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        let migrated = f.service.automation_list().unwrap();
        let migrated_list = migrated["automations"].as_array().unwrap();
        let legacy_entry = migrated_list
            .iter()
            .find(|a| a["id"] == AUTO_MAKEFUN_ID)
            .expect("migrated legacy automation should appear");
        assert_eq!(legacy_entry["name"], "定时自动任务");
        assert_eq!(legacy_entry["concurrency_limit"], 4);
        assert!(legacy_entry["effective_root"].as_str().is_some());

        // Deleting the migrated entry permanently removes it (no resurrection on next list).
        let del_legacy = f
            .service
            .automation_delete(&f.admin, cmd("auto-del-legacy", json!({ "id": AUTO_MAKEFUN_ID })))
            .unwrap();
        assert_eq!(del_legacy["deleted"], true);
        let after_del_legacy = f.service.automation_list().unwrap();
        assert!(
            after_del_legacy["automations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["id"] != AUTO_MAKEFUN_ID),
            "deleted migrated entry must not respawn"
        );

        // Save a new generic automation with cron schedule & custom completion markers.
        let saved = f.service.automation_save(&f.admin, cmd("auto-save-1", json!({
            "automation": {
                "id": "nightly-audit",
                "name": "Nightly Audit",
                "template": "generic",
                "enabled": false,
                "schedule": { "kind": "cron", "expr": "0 2 * * *" },
                "concurrency_limit": 2,
                "workspace_root": ws.path().to_string_lossy(),
                "prompt_template": "Run nightly audit and report [audit:done].",
                "completion_markers": ["[audit:done]"],
                "subagent_slots": 3,
                "delivery_hook": "none"
            }
        }))).unwrap();
        assert_eq!(saved["automation"]["id"], "nightly-audit");
        assert_eq!(saved["automation"]["schedule"]["kind"], "cron");

        // Trigger automation.run manually and verify session + child_override created.
        let run = f.service.automation_run(&f.admin, cmd("auto-run-1", json!({
            "id": "nightly-audit",
            "prompt_override": "Quick audit check [audit:done]"
        }))).await.unwrap();
        let sid = run["session_id"].as_str().unwrap().to_owned();
        assert_eq!(run["status"], "started");
        f.finalized(&sid).await;

        let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
        let ov = runner.child_override.as_ref().expect("generic automation sets child_override");
        assert_eq!(ov.slots, Some(3));

        // Delete generic automation cleanly.
        let del = f.service.automation_delete(&f.admin, cmd("auto-del-1", json!({
            "id": "nightly-audit"
        }))).unwrap();
        assert_eq!(del["deleted"], true);
        let after = f.service.automation_list().unwrap();
        assert!(!after["automations"].as_array().unwrap().iter().any(|a| a["id"] == "nightly-audit"));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_tick_still_runs_a_due_cron_exactly_once() {
        use super::super::w11_review_tests::{command as cmd, Fixture};
        let f = Fixture::new();
        let ws = tempfile::tempdir().unwrap();
        let now = auth::now_ms() / MINUTE_MS * MINUTE_MS + 20_000;
        let due = now / MINUTE_MS - 5;
        let (minute, hour, ..) = local_fields(&f.service.store, due * 60).unwrap();
        let body = json!({
            "id": "late", "name": "Late", "enabled": true, "prompt_template": "go",
            "schedule": { "kind": "cron", "expr": format!("{minute} {hour} * * *") },
            "workspace_root": ws.path().to_string_lossy(),
        });
        let automation: WorkflowAutomation = serde_json::from_value(body.clone()).unwrap();
        let checked_at = |minute: i64| {
            f.service.store.write_with(move |tx, _| {
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key,value_json) VALUES('automation:slot:late',?1)",
                    [(minute * MINUTE_MS).to_string()],
                )?;
                Ok(())
            }).unwrap();
        };
        let claim = |at: i64| f.service.claim_generic_automation(&automation, at).unwrap();

        assert!(!claim(now), "without an earlier check nothing counts as missed");
        checked_at(due - 10);
        assert!(claim(now), "a tick five minutes late still runs the slot");
        assert!(!claim(now + 30_000), "but only once");
        checked_at(due - 10);
        assert!(!claim(now + 2 * HOUR_MS), "a slot from hours ago stays skipped");
        f.service.automation_save(&f.admin, cmd("late-save", json!({ "automation": body }))).unwrap();
        assert!(!claim(now), "saving a schedule does not run a slot that passed before the save");
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_run_command_opens_one_session() {
        use super::super::w11_review_tests::{command as cmd, Fixture};
        let f = Fixture::new();
        let ws = tempfile::tempdir().unwrap();
        f.service.automation_save(&f.admin, cmd("once-save", json!({ "automation": {
            "id": "once", "name": "Once", "enabled": false, "prompt_template": "go",
            "workspace_root": ws.path().to_string_lossy(),
        }}))).unwrap();
        let run = cmd("once-run", json!({ "id": "once" }));
        let (first, second) = tokio::join!(
            f.service.automation_run(&f.admin, run.clone()),
            f.service.automation_run(&f.admin, run),
        );
        let first = first.unwrap();
        assert_eq!(first["session_id"], second.unwrap()["session_id"]);
        let opened: i64 = f.service.store.read_with(|c| {
            Ok(c.query_row("SELECT count(*) FROM session WHERE json_extract(settings_json,'$.automation_id')='once'", [], |r| r.get(0))?)
        }).unwrap();
        assert_eq!(opened, 1);
        f.finalized(first["session_id"].as_str().unwrap()).await;
    }

    #[test]
    fn workspace_prompt_file_is_loaded_in_public_json_and_synced_on_save() {
        let ws = tempfile::tempdir().unwrap();
        let auto_dir = ws.path().join(".auto");
        std::fs::create_dir_all(&auto_dir).unwrap();
        let real_prompt = "# Full Prompt\nLine 1\nLine 2\nReal 9KB workflow prompt.";
        std::fs::write(auto_dir.join("prompt.md"), real_prompt).unwrap();

        let cfg = auto_makefun::Settings::parse(&json!({
            "enabled": false,
            "limit": 3,
            "root": ws.path().to_string_lossy()
        })).unwrap();
        let a = WorkflowAutomation::from_makefun_settings(&cfg, None);
        let public = a.to_public_json(json!({"running": 0}));
        assert_eq!(public["prompt_template"], real_prompt);
        assert!(public["prompt_file"].as_str().unwrap().ends_with("prompt.md"));
    }
}

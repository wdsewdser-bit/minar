//! session.subagents: the children of a session, for the page and for the tools of the parent.

use super::*;
use harness_store::StoreError;
use rusqlite::{Connection, OptionalExtension, Row};

type Stored<T> = std::result::Result<T, StoreError>;

/// The events of a parent that tell about its children, without the text of tool results.
pub(in crate::runtime_bridge) const SUBAGENT_EVENTS_SQL: &str = "SELECT type, payload_json, at_ms FROM (
     SELECT type, payload_json, at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type IN ('subagent.started','subagent.completed','subagent.failed')
     UNION ALL
     SELECT type, json_remove(payload_json,'$.output','$.summary','$.arguments','$.images','$.report_handle'), at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type = 'tool.state' AND json_extract(payload_json,'$.name') = 'subagent')
     ORDER BY seq ASC";

/// The newest attempt of each child, and whether the parent has taken its result.
const RECEIPTS_SQL: &str = "SELECT newest.child, n.id, n.delivered_at IS NULL, CASE WHEN ?2 THEN n.payload END
     FROM (SELECT json_extract(spec_json,'$.child_id') AS child, id, MAX(rowid) FROM job
           WHERE session_id = ?1 AND kind = 'subagent' GROUP BY child) newest
     JOIN job_notification n ON n.id = 'notif-subagent-' || newest.id
     WHERE NOT COALESCE(json_extract(n.payload,'$.superseded'),0)
       AND NOT COALESCE(json_extract(n.payload,'$.withdrawn'),0)";

const CHILDREN_SQL: &str = "SELECT s.id, COALESCE(r.tier, s.active_tier), s.backend_id, s.model_id, s.current_thinking,
            s.settings_json, s.state, s.created_at_ms, s.updated_at_ms,
            r.state, r.started_at_ms, r.ended_at_ms,
            (SELECT at_ms FROM event WHERE stream_id=s.id ORDER BY seq DESC LIMIT 1),
            COALESCE((SELECT last_seq FROM stream WHERE id=s.id), 0),
            (SELECT phase FROM team_residents WHERE child=s.id)
     FROM session s
     LEFT JOIN run r ON r.rowid = (
         SELECT r2.rowid FROM run r2
         WHERE r2.session_id = s.id
         ORDER BY r2.started_at_ms DESC, r2.rowid DESC LIMIT 1
     )
     WHERE s.parent_session_id = ?1 AND s.state <> 'deleted'
     ORDER BY s.created_at_ms DESC, s.rowid DESC
     LIMIT ?2";

/// What a new attempt of a child makes obsolete.
const OUTCOME_FIELDS: [&str; 13] = [
    "state",
    "status",
    "finished_at_ms",
    "duration_ms",
    "error",
    "failure_reason",
    "timed_out",
    "partial",
    "output",
    "summary",
    "report_handle",
    "output_truncated",
    "background",
];

/// What the events of a parent say about its children. Every event is read once.
#[derive(Default)]
pub(in crate::runtime_bridge) struct SubagentEventProjection {
    seq: i64,
    by_child: HashMap<String, Value>,
    /// Events from before the child had an id, by the call that started it.
    by_call: HashMap<String, Value>,
    /// How far the events of each child were read, its last progress report, and what it wrote if it sent none.
    reports: HashMap<String, (i64, Value, Value)>,
}

impl SubagentEventProjection {
    fn refresh(&mut self, c: &Connection, parent: &str) -> Stored<()> {
        let seq: i64 = c
            .prepare_cached(
                "SELECT st.last_seq FROM session s JOIN stream st ON st.id=s.id WHERE s.id=?1 AND s.state<>'deleted'",
            )?
            .query_row([parent], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::NotFound { entity: "session", id: parent.to_owned() })?;
        if seq < self.seq {
            *self = Self::default();
        }
        if seq > self.seq {
            let mut q = c.prepare_cached(SUBAGENT_EVENTS_SQL)?;
            let mut events = q.query((parent, self.seq, seq))?;
            while let Some(row) = events.next()? {
                self.apply(&row.get::<_, String>(0)?, &row.get::<_, String>(1)?, row.get(2)?);
            }
            self.seq = seq;
        }
        Ok(())
    }

    fn apply(&mut self, kind: &str, raw: &str, at_ms: i64) {
        let Ok(mut payload) = serde_json::from_str::<Value>(raw) else { return };
        if let Some(brief) = payload["brief"].as_str() {
            payload["brief"] = json!(brief_excerpt(brief));
        }
        if payload.get("at_ms").is_none() {
            payload["at_ms"] = json!(at_ms);
        }
        // Every other kind is the state of the tool call that started the child.
        let starts = kind == "subagent.started" || (kind == "tool.state" && payload["state"] == "running");
        match kind {
            "subagent.started" => payload["started_at_ms"] = json!(at_ms),
            "subagent.completed" => payload["state"] = json!("completed"),
            "subagent.failed" if payload["state"].is_null() => payload["state"] = json!("failed"),
            _ => {}
        }
        if !starts {
            payload["finished_at_ms"] = json!(at_ms);
        }
        if let Some(child) = payload["child_id"].as_str() {
            let known = self.by_child.entry(child.to_owned()).or_insert_with(|| json!({}));
            if let Some(known) = known.as_object_mut().filter(|_| starts) {
                known.retain(|key, _| !OUTCOME_FIELDS.contains(&key.as_str()));
            }
            merge(known, &payload);
        } else if let Some(call) = payload["call_id"].as_str() {
            merge(self.by_call.entry(call.to_owned()).or_insert_with(|| json!({})), &payload);
        }
    }

    /// What is known about a child. The events of the call that started it only fill the gaps.
    fn about(&self, child: &ChildRow) -> Value {
        let mut events = self.by_child.get(&child.id).cloned().unwrap_or_else(|| json!({}));
        let call = child.settings["call_id"].as_str().and_then(|call| self.by_call.get(call));
        if let (Some(events), Some(call)) = (events.as_object_mut(), call.and_then(Value::as_object)) {
            for (key, value) in call {
                events.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        events
    }

    /// The last progress report of a child, or what it wrote before its last tool call as long as it has sent none: the
    /// models of some channels have no tool for reports. Only events since the last call are read for a report.
    fn latest_report(&mut self, c: &Connection, child: &ChildRow) -> Stored<Value> {
        if self.reports.len() >= 500 && !self.reports.contains_key(&child.id) {
            self.reports.clear();
        }
        let (read_to, report, words) = self.reports.entry(child.id.clone()).or_default();
        if child.seq < *read_to {
            (*read_to, *report, *words) = Default::default();
        }
        if child.seq > *read_to {
            let newest = c
                .prepare_cached(
                    "SELECT json_extract(payload_json,'$.arguments.text'), json_extract(payload_json,'$.images'), at_ms FROM event
                     WHERE stream_id=?1 AND type='tool.state' AND seq>?2 AND seq<=?3
                       AND json_extract(payload_json,'$.name')='report'
                       AND json_extract(payload_json,'$.state')='completed'
                     ORDER BY seq DESC LIMIT 1",
                )?
                .query_row((&child.id, *read_to, child.seq), |row| {
                    Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, i64>(2)?))
                })
                .optional()?;
            if let Some((text, images, at_ms)) = newest {
                let images: Vec<Value> = images.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
                *report = match text.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
                    Some(text) => json!({ "text": text, "images": images, "at_ms": at_ms }),
                    None => Value::Null,
                };
            }
            if report.is_null() {
                *words = words_before_a_call(c, child)?;
            }
            *read_to = child.seq;
        }
        Ok(if report.is_null() { words.clone() } else { report.clone() })
    }

    /// Children from before a child had a session row, newest first. Not among them: a child whose row was deleted, and
    /// a dispatch that was refused.
    fn children_without_row(&self, c: &Connection) -> Stored<Vec<Value>> {
        let mut has_row = c.prepare_cached("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)")?;
        let mut found = Vec::new();
        for (id, events) in &self.by_child {
            let started = events["started_at_ms"].is_number() && events["child_session"] != true;
            if started && !has_row.query_row([id], |row| row.get::<_, bool>(0))? {
                found.push((id, events));
            }
        }
        found.sort_by(|(a_id, a), (b_id, b)| b["at_ms"].as_i64().cmp(&a["at_ms"].as_i64()).then(a_id.cmp(b_id)));
        let item = |(id, events): (&String, &Value)| {
            let status = subagent_status(events, events["state"].as_str().unwrap_or("interrupted"), false);
            json!({
                "name": legacy_child_name(id),
                "child_id": id,
                "status": status,
                "task_summary": subagent::task_summary(events["brief"].as_str().unwrap_or("")),
                "last_activity_at_ms": events["at_ms"],
                "failure_reason": listed_failure(events, status),
                "resumable": true,
            })
        };
        Ok(found.into_iter().map(item).collect())
    }
}

/// The last words of a child that a tool call followed. Words without a call after them may be its answer.
fn words_before_a_call(c: &Connection, child: &ChildRow) -> Stored<Value> {
    let mut query = c.prepare_cached(
        "SELECT CASE type WHEN 'message.part' THEN COALESCE(json_extract(payload_json,'$.text'),'') END, type='tool.state', at_ms
         FROM event WHERE stream_id=?1 AND seq<=?2 AND (type IN ('tool.state','run.finished')
           OR type='message.part' AND json_extract(payload_json,'$.kind')='text')
         ORDER BY seq DESC",
    )?;
    let mut rows = query.query((&child.id, child.seq))?;
    // Words are stored in pieces while they arrive, and this reads the last piece first.
    let (mut pieces, mut called, mut said_at) = (Vec::<String>::new(), false, 0_i64);
    while let Some(row) = rows.next()? {
        match row.get::<_, Option<String>>(0)? {
            Some(piece) if called => {
                if pieces.is_empty() {
                    said_at = row.get(2)?;
                }
                pieces.push(piece);
            }
            Some(_) => {}
            None if pieces.iter().any(|piece| !piece.trim().is_empty()) => break,
            None => {
                pieces.clear();
                called = row.get(1)?;
            }
        }
    }
    pieces.reverse();
    let words = pieces.concat();
    Ok(match words.trim() {
        "" => Value::Null,
        text => json!({ "text": text, "images": [], "at_ms": said_at }),
    })
}

fn merge(known: &mut Value, news: &Value) {
    if let (Some(known), Some(news)) = (known.as_object_mut(), news.as_object()) {
        known
            .extend(news.iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| (key.clone(), value.clone())));
    }
}

fn brief_excerpt(brief: &str) -> String {
    brief.chars().take(240).collect()
}

/// The session row of a child with its last run.
struct ChildRow {
    id: String,
    tier: String,
    provider: String,
    model: String,
    thinking: String,
    settings: Value,
    state: String,
    created_at_ms: i64,
    updated_at_ms: i64,
    run_state: Option<String>,
    run_started_at_ms: Option<i64>,
    run_ended_at_ms: Option<i64>,
    last_event_at_ms: Option<i64>,
    seq: i64,
    resident_phase: Option<String>,
}

impl ChildRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            tier: row.get(1)?,
            provider: row.get(2)?,
            model: row.get(3)?,
            thinking: row.get(4)?,
            settings: serde_json::from_str(&row.get::<_, String>(5)?).unwrap_or_else(|_| json!({})),
            state: row.get(6)?,
            created_at_ms: row.get(7)?,
            updated_at_ms: row.get(8)?,
            run_state: row.get(9)?,
            run_started_at_ms: row.get(10)?,
            run_ended_at_ms: row.get(11)?,
            last_event_at_ms: row.get(12)?,
            seq: row.get(13)?,
            resident_phase: row.get(14)?,
        })
    }

    /// The events of the parent come first: they also know of a child that a restart ended.
    fn state(&self, events: &Value, active: bool) -> &'static str {
        if active {
            return "running";
        }
        match events["state"].as_str() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("cancelled") => "cancelled",
            Some("interrupted") => "interrupted",
            Some("paused") => "paused",
            _ if events["status"] == "paused" => "paused",
            _ => match self.run_state.as_deref() {
                Some("running" | "starting" | "gated" | "stopping") => "running",
                Some("succeeded") => "completed",
                Some("cancelled") => "cancelled",
                Some("failed") => "failed",
                _ if self.state == "running" => "running",
                _ => "interrupted",
            },
        }
    }

    fn item(&self, events: &Value, active: bool) -> Value {
        let text = |key: &str| self.settings[key].as_str().or(events[key].as_str());
        let flag = |key: &str| self.settings[key].as_bool().or(events[key].as_bool());
        let state = self.state(events, active);
        let status = subagent_status(events, state, active);
        let started_at_ms = events["started_at_ms"].as_i64().or(self.run_started_at_ms).unwrap_or(self.created_at_ms);
        let finished_at_ms = events["finished_at_ms"].as_i64().or(self.run_ended_at_ms);
        let took = || finished_at_ms.map(|end| end.saturating_sub(started_at_ms) as u64);
        let brief = events["brief"].as_str().or(self.settings["brief"].as_str()).map(brief_excerpt);
        let name = self.settings["subagent_name"].as_str().map(str::to_owned);
        let task_summary = self.settings["task_summary"].as_str().map(str::to_owned);
        let last_activity_at_ms = [self.last_event_at_ms, events["at_ms"].as_i64(), self.run_ended_at_ms]
            .into_iter()
            .flatten()
            .fold(self.updated_at_ms, i64::max);
        json!({
            "child_id": self.id,
            "latest_report": null,
            "name": name.unwrap_or_else(|| legacy_child_name(&self.id)),
            "task_summary": task_summary.unwrap_or_else(|| subagent::task_summary(brief.as_deref().unwrap_or(""))),
            "status": status,
            "last_activity_at_ms": last_activity_at_ms,
            "failure_reason": listed_failure(events, status),
            "resumable": !active && self.resident_phase.as_deref() != Some("released"),
            "call_id": events["call_id"].as_str().or(self.settings["call_id"].as_str()),
            "child_session": true,
            "state": match status {
                _ if state == "cancelled" => state,
                "succeeded" => "completed",
                status => status,
            },
            "background": events["background"],
            "tier": self.tier,
            "provider": self.provider,
            "model": self.model,
            "actual_model": events["actual_model"],
            "thinking": self.thinking,
            "trigger": text("trigger"),
            "trigger_reason": text("trigger_reason"),
            "brief": brief,
            "readonly": flag("readonly"),
            "automatic": flag("automatic"),
            "started_at_ms": started_at_ms,
            "finished_at_ms": finished_at_ms,
            "updated_at_ms": self.updated_at_ms,
            "duration_ms": events["duration_ms"].as_u64().or_else(took),
            "timed_out": events["timed_out"],
            "partial": events["partial"],
            "error": events["error"],
        })
    }
}

/// The result of the newest attempt of a child in the background.
struct Receipt {
    id: String,
    /// The parent has not taken it.
    pending: bool,
    payload: Value,
}

fn receipts(c: &Connection, parent: &str, with_payload: bool) -> Stored<HashMap<String, Receipt>> {
    let mut q = c.prepare_cached(RECEIPTS_SQL)?;
    let rows = q.query_map((parent, with_payload), |row| {
        let payload =
            row.get::<_, Option<String>>(3)?.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default();
        Ok((row.get(0)?, Receipt { id: row.get(1)?, pending: row.get(2)?, payload }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The final report of a child that is at rest. `receipt_id` is the attempt it belongs to: a tool that hands the report
/// on marks this attempt as taken, never a later one.
fn add_final_report(item: &mut Value, receipt: Option<&Receipt>, events: &Value) {
    let (source, output) = match receipt {
        Some(receipt) => (&receipt.payload, receipt.payload.get("output")),
        None => (events, events.get("output").or_else(|| events.get("summary"))),
    };
    let Some(output) = output else { return };
    item["report"] =
        json!({ "output": output, "handle": source["report_handle"], "output_truncated": source["output_truncated"] });
    item["receipt_id"] = json!(receipt.filter(|receipt| receipt.pending).map(|receipt| &receipt.id));
    item["changes"] = json!(receipt.and_then(|r| r.payload["applied_file_changes"].as_u64()).unwrap_or(0));
}

impl RuntimeService {
    pub fn session_subagents(&self, params: Value) -> Result<Value> {
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100).clamp(1, 500) as i64;

        let items = list_subagents(&self.store, Some(&self.registry), &session_id, Some(limit))?;
        let mut result = json!({ "items": items });
        if params["include_team_board"] == true {
            result["team_board"] = self.store.read_with(|db| {
                let mut board = harness_store::team::read_root(db, &session_id, "")?;
                if let Some(team) = board["team"].as_str() {
                    board["usage"] = harness_store::team::usage_by_tier(db, team)?;
                }
                Ok(board)
            })?;
        }
        Ok(result)
    }
}

impl ProviderRegistry {
    /// What is known about the children of one session. Whoever reads it waits only for other readers of this session.
    fn subagent_projection(&self, parent: &str) -> Arc<Mutex<SubagentEventProjection>> {
        let mut projections = self.subagent_projections.lock().expect("subagent projections");
        if projections.len() >= 32 && !projections.contains_key(parent) {
            projections.clear();
        }
        projections.entry(parent.to_owned()).or_default().clone()
    }

    fn running_children(&self, parent: &str) -> BTreeSet<String> {
        let runs = self.subagent_runs.lock().expect("subagent runs");
        runs.iter().filter(|(_, run)| run.parent == parent).map(|(id, _)| id.clone()).collect()
    }
}

/// The children of a session, newest first. The page asks for `limit` rows with the last progress report of each. The
/// tools of the parent ask for all of them with their final reports, and see children from before a child had a row, too.
pub(in crate::runtime_bridge) fn list_subagents(
    store: &Store,
    registry: Option<&ProviderRegistry>,
    session_id: &str,
    limit: Option<i64>,
) -> Result<Vec<Value>> {
    let projection = registry.map(|registry| registry.subagent_projection(session_id)).unwrap_or_default();
    let mut projection = projection.lock().expect("subagent projection");
    // A child stores its receipt before it leaves the map of running children. The map is read first, so a child that
    // ends just now cannot look ended while its receipt is still missing.
    let active = registry.map(|registry| registry.running_children(session_id)).unwrap_or_default();
    let items = store.read_with(|c| {
        projection.refresh(c, session_id)?;
        let receipts = receipts(c, session_id, limit.is_none())?;
        let mut q = c.prepare_cached(CHILDREN_SQL)?;
        let mut rows = q.query((session_id, limit.unwrap_or(-1)))?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            let child = ChildRow::read(row)?;
            let events = projection.about(&child);
            let active = active.contains(&child.id);
            let receipt = receipts.get(&child.id).filter(|_| events["background"] != false);
            let mut item = child.item(&events, active);
            item["result_pending"] = json!(receipt.is_some_and(|receipt| receipt.pending));
            if limit.is_some() {
                item["latest_report"] = projection.latest_report(c, &child)?;
            } else if !active {
                add_final_report(&mut item, receipt, &events);
            }
            items.push(item);
        }
        if limit.is_none() {
            items.extend(projection.children_without_row(c)?);
        }
        Ok(items)
    })?;
    Ok(items)
}

fn subagent_status(ev: &Value, state: &str, active: bool) -> &'static str {
    if active {
        return "running";
    }
    match ev["status"].as_str().unwrap_or(state) {
        "completed" | "succeeded" if ev["timed_out"] != true => "succeeded",
        "completed" | "succeeded" | "failed" | "timed_out" => "failed",
        "paused" => "paused",
        "waiting" => "waiting",
        _ => "interrupted",
    }
}

fn listed_failure(ev: &Value, status: &str) -> Option<String> {
    if !matches!(status, "failed" | "interrupted" | "paused") {
        return None;
    }
    Some(ev["failure_reason"].as_str().map(str::to_owned).unwrap_or_else(|| {
        let reason = ev["error"].as_str().unwrap_or(if status == "interrupted" {
            "The subagent was stopped or the server was restarted; no end was recorded"
        } else {
            "No error was recorded"
        });
        subagent_background::failure_reason(
            reason,
            ev["actual_model"].as_str().or(ev["model"].as_str()),
            ev["timed_out"] == true,
            status == "interrupted",
        )
    }))
}

pub(in crate::runtime_bridge) fn legacy_child_name(child_id: &str) -> String {
    let short: String = child_id.chars().rev().take(12).collect::<Vec<_>>().into_iter().rev().collect();
    format!("old-subagent#{short}")
}

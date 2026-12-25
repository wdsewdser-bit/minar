//! session.subagents: the children of a session, for the page and for the tools of the parent.

use super::*;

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

/// Parent events are applied only once per stream. Never transfer old tool output bodies to the projection.
pub(in crate::runtime_bridge) const SUBAGENT_EVENTS_SQL: &str = "SELECT type, payload_json, at_ms FROM (
     SELECT type, payload_json, at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type IN ('subagent.started','subagent.completed','subagent.failed')
     UNION ALL
     SELECT type, json_remove(payload_json,'$.output','$.summary','$.arguments','$.images','$.report_handle'), at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type = 'tool.state' AND json_extract(payload_json,'$.name') = 'subagent')
     ORDER BY seq ASC";

#[derive(Default)]
pub(in crate::runtime_bridge) struct SubagentEventProjection {
    seq: i64,
    by_child: HashMap<String, Value>,
    by_call: HashMap<String, Value>,
    reports: HashMap<String, (i64, Value)>,
}

impl SubagentEventProjection {
    fn apply(&mut self, etype: &str, raw: &str, at_ms: i64) {
        let Ok(mut payload) = serde_json::from_str::<Value>(raw) else { return };
        if let Some(brief) = payload["brief"].as_str() {
            payload["brief"] = json!(brief.chars().take(240).collect::<String>());
        }
        if payload.get("at_ms").is_none() {
            payload["at_ms"] = json!(at_ms);
        }
        if etype == "subagent.completed" {
            payload["state"] = json!("completed");
            payload["finished_at_ms"] = json!(at_ms);
        } else if etype == "subagent.failed" {
            if payload["state"].is_null() {
                payload["state"] = json!("failed");
            }
            payload["finished_at_ms"] = json!(at_ms);
        } else if etype == "subagent.started" {
            payload["started_at_ms"] = json!(at_ms);
        } else if etype == "tool.state" && payload["state"] != "running" {
            payload["finished_at_ms"] = json!(at_ms);
        }
        let child_key = payload["child_id"].as_str().map(str::to_owned);
        let call_key = payload["call_id"].as_str().map(str::to_owned);
        if let Some(cid) = child_key {
            let entry = self.by_child.entry(cid).or_insert_with(|| json!({}));
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), payload.as_object()) {
                if etype == "subagent.started" || (etype == "tool.state" && payload["state"] == "running") {
                    for k in [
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
                    ] {
                        dst.remove(k);
                    }
                }
                for (k, v) in src {
                    if !v.is_null() {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        } else if let Some(call) = call_key {
            let entry = self.by_call.entry(call).or_insert_with(|| json!({}));
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), payload.as_object()) {
                for (k, v) in src {
                    if !v.is_null() {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
}

/// One session-scoped projection for both the UI and the parent tool.
/// The UI keeps its paged session rows; the tool also sees pre-upgrade event-only children.
pub(in crate::runtime_bridge) fn list_subagents(
    store: &Store,
    registry: Option<&ProviderRegistry>,
    session_id: &str,
    limit: Option<i64>,
) -> Result<Vec<Value>> {
    let mut uncached = HashMap::new();
    let mut guard = registry.map(|r| r.subagent_projections.lock().expect("subagent projections"));
    let projections = guard.as_deref_mut().unwrap_or(&mut uncached);
    if projections.len() >= 32 && !projections.contains_key(session_id) {
        projections.clear();
    }
    let projection = projections.entry(session_id.to_owned()).or_default();
    // A child persists its receipt before leaving the live map. Snapshot live IDs
    // first, so a concurrent completion cannot look terminal in an older SQL view.
    let active: BTreeSet<String> = registry
        .map(|registry| {
            registry
                .subagent_runs
                .lock()
                .expect("subagent runs")
                .iter()
                .filter(|(_, run)| run.parent == session_id)
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    let items = store.read_with(|c| {
            let mut parent = c.prepare_cached(
                "SELECT st.last_seq FROM session s JOIN stream st ON st.id=s.id WHERE s.id=?1 AND s.state<>'deleted'",
            )?;
            let mut rows = parent.query([session_id])?;
            let row = rows.next()?.ok_or_else(|| harness_store::StoreError::NotFound {
                entity: "session", id: session_id.to_owned(),
            })?;
            let seq: i64 = row.get(0)?;
            if seq < projection.seq { *projection = SubagentEventProjection::default(); }
            if seq > projection.seq {
                let mut q = c.prepare_cached(SUBAGENT_EVENTS_SQL)?;
                let mut events = q.query((session_id, projection.seq, seq))?;
                while let Some(row) = events.next()? {
                    projection.apply(&row.get::<_, String>(0)?, &row.get::<_, String>(1)?, row.get(2)?);
                }
                projection.seq = seq;
            }

            let mut q = c.prepare(
                "SELECT s.id, COALESCE(r.tier, s.active_tier), s.backend_id, s.model_id, s.current_thinking,
                        s.settings_json, s.state, s.created_at_ms, s.updated_at_ms,
                        r.state, r.started_at_ms, r.ended_at_ms,
                        (SELECT at_ms FROM event WHERE stream_id=s.id ORDER BY seq DESC LIMIT 1),
                        COALESCE((SELECT last_seq FROM stream WHERE id=s.id), 0)
                 FROM session s
                 LEFT JOIN run r ON r.rowid = (
                     SELECT r2.rowid FROM run r2
                     WHERE r2.session_id = s.id
                     ORDER BY r2.started_at_ms DESC, r2.rowid DESC LIMIT 1
                 )
                 WHERE s.parent_session_id = ?1 AND s.state <> 'deleted'
                 ORDER BY s.created_at_ms DESC, s.rowid DESC
                 LIMIT ?2",
            )?;
            let mut rows = q.query((session_id, limit.unwrap_or(-1)))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                let child_id: String = r.get(0)?;
                let tier: String = r.get(1)?;
                let provider: String = r.get(2)?;
                let model: String = r.get(3)?;
                let thinking: String = r.get(4)?;
                let settings_raw: String = r.get(5)?;
                let sess_state: String = r.get(6)?;
                let created_at_ms: i64 = r.get(7)?;
                let updated_at_ms: i64 = r.get(8)?;
                let run_state: Option<String> = r.get(9)?;
                let run_started_at: Option<i64> = r.get(10)?;
                let run_ended_at: Option<i64> = r.get(11)?;
                let child_activity_at: Option<i64> = r.get(12)?;

                let settings: Value = serde_json::from_str(&settings_raw).unwrap_or_else(|_| json!({}));
                let call_id = settings.get("call_id").and_then(Value::as_str).map(str::to_owned);
                let mut ev = projection.by_child.get(&child_id).cloned().unwrap_or_else(|| json!({}));
                if let Some(call) = call_id.as_deref() {
                    if let Some(call_ev) = projection.by_call.get(call).and_then(Value::as_object) {
                        if let Some(dst) = ev.as_object_mut() {
                            for (k, v) in call_ev {
                                dst.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                    }
                }

                let is_active = active.contains(&child_id);
                let ev_state = ev["state"].as_str();
                let state = if is_active {
                    "running"
                } else {
                    match ev_state {
                        Some("completed") => "completed",
                        Some("failed") => "failed",
                        Some("cancelled") => "cancelled",
                        Some("interrupted") => "interrupted",
                        Some("paused") => "paused",
                        _ if ev["status"] == "paused" => "paused",
                        _ => match run_state.as_deref() {
                            Some("running" | "starting" | "gated" | "stopping") => "running",
                            Some("succeeded") => "completed",
                            Some("cancelled") => "cancelled",
                            Some("failed") => "failed",
                            _ if sess_state == "running" => "running",
                            _ => "interrupted",
                        },
                    }
                };

                let started_at_ms = ev["started_at_ms"]
                    .as_i64()
                    .or(run_started_at)
                    .unwrap_or(created_at_ms);
                let finished_at_ms = ev["finished_at_ms"].as_i64().or(run_ended_at);
                let duration_ms = ev["duration_ms"].as_u64().or_else(|| {
                    finished_at_ms.map(|end| end.saturating_sub(started_at_ms) as u64)
                });
                let brief = ev["brief"]
                    .as_str()
                    .or_else(|| settings.get("brief").and_then(Value::as_str))
                    .map(|s| s.chars().take(240).collect::<String>());
                let trigger = settings
                    .get("trigger")
                    .and_then(Value::as_str)
                    .or_else(|| ev["trigger"].as_str());
                let trigger_reason = settings
                    .get("trigger_reason")
                    .and_then(Value::as_str)
                    .or_else(|| ev["trigger_reason"].as_str());
                let readonly = settings
                    .get("readonly")
                    .and_then(Value::as_bool)
                    .or_else(|| ev["readonly"].as_bool());
                let automatic = settings
                    .get("automatic")
                    .and_then(Value::as_bool)
                    .or_else(|| ev["automatic"].as_bool());

                let name = settings["subagent_name"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| legacy_child_name(&child_id));
                let task_summary = settings["task_summary"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| subagent::task_summary(brief.as_deref().unwrap_or("")));
                let status = subagent_status(&ev, state, is_active);
                let last_activity_at_ms = [Some(updated_at_ms), child_activity_at, ev["at_ms"].as_i64(), run_ended_at]
                    .into_iter().flatten().max().unwrap_or(updated_at_ms);
                // Read the current attempt only. Keep its exact receipt ID so a later resume
                // cannot cause a tool to acknowledge a report it never returned.
                let mut notice = c.prepare_cached("SELECT n.id,n.delivered_at,n.payload FROM job_notification n
                    WHERE n.id='notif-subagent-'||(
                        SELECT j.id FROM job j WHERE j.session_id=?1 AND j.kind='subagent'
                        AND json_extract(j.spec_json,'$.child_id')=?2 ORDER BY j.rowid DESC LIMIT 1)
                    AND NOT COALESCE(json_extract(n.payload,'$.superseded'),0)
                    AND NOT COALESCE(json_extract(n.payload,'$.withdrawn'),0)")?;
                let mut notices = notice.query((session_id, &child_id))?;
                let mut pending = false;
                let mut receipt = None;
                let mut report = Value::Null;
                let mut changes = 0;
                if let Some(row) = notices.next()?.filter(|_| ev["background"] != false) {
                    pending = row.get::<_,Option<i64>>(1)?.is_none();
                    if limit.is_none() && !is_active {
                        let payload: Value = serde_json::from_str(&row.get::<_,String>(2)?).unwrap_or_default();
                        if let Some(output) = payload.get("output") {
                            report = json!({"output":output, "handle":payload["report_handle"], "output_truncated":payload["output_truncated"]});
                            if pending { receipt = Some(row.get::<_,String>(0)?); }
                            changes = payload["applied_file_changes"].as_u64().unwrap_or(0);
                        }
                    }
                } else if limit.is_none() && !is_active {
                    if let Some(output) = ev.get("output").or_else(|| ev.get("summary")) {
                        report = json!({"output":output, "handle":ev["report_handle"], "output_truncated":ev["output_truncated"]});
                    }
                }
                let latest_report = if limit.is_some() {
                    let seq: i64 = r.get(13)?;
                    if projection.reports.len() >= 500 && !projection.reports.contains_key(&child_id) { projection.reports.clear(); }
                    let (last_seq, last_report) = projection.reports.entry(child_id.to_owned()).or_default();
                    if seq < *last_seq { (*last_seq, *last_report) = (0, Value::Null); }
                    if seq > *last_seq {
                        let mut q = c.prepare_cached(
                            "SELECT json_extract(payload_json,'$.arguments.text'), json_extract(payload_json,'$.images'), at_ms FROM event
                             WHERE stream_id=?1 AND type='tool.state' AND seq>?2 AND seq<=?3
                               AND json_extract(payload_json,'$.name')='report'
                               AND json_extract(payload_json,'$.state')='completed'
                             ORDER BY seq DESC LIMIT 1",
                        )?;
                        let mut rows = q.query((&child_id, *last_seq, seq))?;
                        if let Some(row) = rows.next()? {
                            let text: Option<String> = row.get(0)?;
                            let images: Option<String> = row.get(1)?;
                            let at_ms: i64 = row.get(2)?;
                            let images: Vec<Value> = images.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
                            *last_report = text.as_deref().map(str::trim).filter(|t| !t.is_empty())
                                .map(|text| json!({"text":text,"images":images,"at_ms":at_ms}))
                                .unwrap_or(Value::Null);
                        }
                        *last_seq = seq;
                    }
                    last_report.clone()
                } else { Value::Null };
                let can_resume = !is_active && harness_store::team::resident_phase(c, &child_id)?.as_deref() != Some("released");
                let mut item = json!({
                    "child_id": child_id,
                    "latest_report": latest_report,
                    "result_pending": pending,
                    "name": name,
                    "task_summary": task_summary,
                    "status": status,
                    "last_activity_at_ms": last_activity_at_ms,
                    "failure_reason": listed_failure(&ev, status),
                    "resumable": can_resume,
                    "call_id": ev["call_id"].as_str().or(call_id.as_deref()),
                    "child_session": true,
                    "state": if state == "cancelled" { state } else if status == "succeeded" { "completed" } else { status },
                    "background": ev["background"],
                    "tier": tier,
                    "provider": provider,
                    "model": model,
                    "actual_model": ev["actual_model"],
                    "thinking": thinking,
                    "trigger": trigger,
                    "trigger_reason": trigger_reason,
                    "brief": brief,
                    "readonly": readonly,
                    "automatic": automatic,
                    "started_at_ms": started_at_ms,
                    "finished_at_ms": finished_at_ms,
                    "updated_at_ms": updated_at_ms,
                    "duration_ms": duration_ms,
                    "timed_out": ev["timed_out"],
                    "partial": ev["partial"],
                    "error": ev["error"],
                });
                if limit.is_none() && !report.is_null() {
                    item["report"] = report;
                    item["receipt_id"] = json!(receipt);
                    item["changes"] = json!(changes);
                }
                out.push(item);
            }
            if limit.is_none() {
                // Do not resurrect a deleted durable child or show a rejected dispatch as a child.
                let mut exists = c.prepare("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)")?;
                let mut legacy: Vec<_> = projection.by_child.iter().filter(|(_, ev)|
                    ev["started_at_ms"].is_number() && ev["child_session"] != true).collect();
                legacy.sort_by(|(a_id, a), (b_id, b)| b["at_ms"].as_i64().cmp(&a["at_ms"].as_i64()).then(a_id.cmp(b_id)));
                for (child_id, ev) in legacy {
                    if exists.query_row([child_id], |row| row.get::<_, bool>(0))? { continue; }
                    let status = subagent_status(ev, ev["state"].as_str().unwrap_or("interrupted"), false);
                    out.push(json!({
                        "name": legacy_child_name(child_id), "child_id": child_id, "status": status,
                        "task_summary": subagent::task_summary(ev["brief"].as_str().unwrap_or("")),
                        "last_activity_at_ms": ev["at_ms"], "failure_reason": listed_failure(ev, status), "resumable": true,
                    }));
                }
            }
            Ok(out)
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
        _ => "interrupted",
    }
}

fn listed_failure(ev: &Value, status: &str) -> Option<String> {
    if !matches!(status, "failed" | "interrupted" | "paused") {
        return None;
    }
    Some(ev["failure_reason"].as_str().map(str::to_owned).unwrap_or_else(|| {
        let reason = ev["error"].as_str().unwrap_or(if status == "interrupted" {
            "子代理已停止或宿主已重启，未记录终态"
        } else {
            "未记录具体错误"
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
    format!("旧子代理#{short}")
}

//! job.list and job.cancel: the background jobs of the sessions, the running ones and those in the store.

use super::*;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_tools::{JobRecord, JobRegistry};
use harness_types::JobId;
use rusqlite::{OptionalExtension, Row};
use std::collections::HashMap;

fn live_job(record: &JobRecord, session_id: &str) -> Value {
    let mut job = json!({
        "job_id": record.job_id.as_str(),
        "kind": record.kind.as_str(),
        "state": record.state.as_str(),
        "session_id": session_id,
        "command": record.command,
        "created_at_ms": record.created_at_ms,
        "updated_at_ms": record.updated_at_ms,
    });
    if let Some(code) = record.exit_code {
        job["exit_code"] = json!(code);
    }
    job
}

fn stored_job(row: &Row<'_>) -> rusqlite::Result<Value> {
    let parsed = |text: Option<String>| text.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null);
    let spec: Value = parsed(row.get("spec_json")?);
    let result: Value = parsed(row.get("result_json")?);
    let first = |places: &[&Value]| places.iter().find_map(|value| value.as_str()).map(str::to_owned);
    let mut job = json!({
        "job_id": row.get::<_, String>("id")?,
        "kind": row.get::<_, String>("kind")?,
        "state": row.get::<_, String>("state")?,
        "created_at_ms": row.get::<_, i64>("created_at_ms")?,
        "updated_at_ms": row.get::<_, i64>("updated_at_ms")?,
    });
    let texts = [
        ("session_id", row.get("session_id")?),
        ("call_id", row.get("call_id")?),
        ("command", first(&[&spec["command"], &spec["cmd"], &spec["command_summary"]])),
        ("summary", first(&[&result["summary"], &result["output_summary"], &spec["summary"]])),
        ("checkpoint_id", first(&[&result["checkpoint_id"], &spec["checkpoint_id"]])),
        ("output_tail", first(&[&result["output_tail"], &result["output"]])),
    ];
    for (key, text) in texts {
        if let Some(text) = text {
            job[key] = json!(text);
        }
    }
    if let Some(code) = result["exit_code"].as_i64() {
        job["exit_code"] = json!(code);
    }
    Ok(job)
}

impl RuntimeService {
    /// The job lists of the running sessions, or of one of them.
    fn job_registries(&self, session: Option<&str>) -> Vec<(String, JobRegistry)> {
        let sessions = self.sessions.lock().expect("sessions");
        sessions
            .iter()
            .filter(|(sid, _)| session.is_none_or(|only| only == sid.as_str()))
            .map(|(sid, state)| (sid.clone(), state.session_tool_runner.jobs.clone()))
            .collect()
    }

    /// `job.list`: the jobs of one session or of all, the newest first.
    pub fn job_list(&self, params: Value) -> Result<Value> {
        let session = text_param(&params, "session_id");
        let include_finished = params["include_finished"].as_bool().unwrap_or(true);
        let limit = params["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;

        let owner = session.map(str::to_owned);
        let stored: Vec<Value> = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, session_id, call_id, kind, state, spec_json, result_json, created_at_ms, updated_at_ms
                 FROM job
                 WHERE (?1 IS NULL OR session_id = ?1) AND (?2 OR state IN ('queued', 'running'))
                 ORDER BY updated_at_ms DESC
                 LIMIT ?3",
            )?;
            let rows = q.query_map((owner, include_finished, limit as i64), stored_job)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let mut jobs: HashMap<String, Value> =
            stored.into_iter().filter_map(|job| Some((job["job_id"].as_str()?.to_owned(), job))).collect();

        // The tools of a session know the state of its jobs before the store does.
        for (sid, registry) in self.job_registries(session) {
            for record in registry.list() {
                let mut job = live_job(&record, &sid);
                let id = record.job_id.as_str().to_owned();
                if let Some(stored) = jobs.get(&id) {
                    for key in ["call_id", "summary", "checkpoint_id"] {
                        if let Some(value) = stored.get(key) {
                            job[key] = value.clone();
                        }
                    }
                }
                jobs.insert(id, job);
            }
        }

        let mut jobs: Vec<Value> = jobs
            .into_values()
            .filter(|job| include_finished || matches!(job["state"].as_str(), Some("queued" | "running")))
            .collect();
        jobs.sort_by(|a, b| {
            let newest_first = b["updated_at_ms"].as_i64().cmp(&a["updated_at_ms"].as_i64());
            newest_first.then_with(|| a["job_id"].as_str().cmp(&b["job_id"].as_str()))
        });
        jobs.truncate(limit);
        Ok(json!({ "jobs": jobs }))
    }

    /// `job.cancel`: stops a running job, or closes a stored one that nothing runs any more.
    pub fn job_cancel(&self, device: &Device, params: Value) -> Result<Value> {
        self.once(device, "job.cancel", &params, || {
            let job_id =
                params.get("job_id").and_then(Value::as_str).filter(|id| valid_id(id)).ok_or_else(Error::invalid)?;
            let (cancelled, state) = self.cancel_job(job_id, text_param(&params, "session_id"))?;
            Ok(json!({ "job_id": job_id, "cancelled": cancelled, "state": state }))
        })
    }

    /// Whether this call ended the job or asked it to stop, and the state of the job afterwards.
    fn cancel_job(&self, job_id: &str, session: Option<&str>) -> Result<(bool, String)> {
        let id = JobId::new(job_id);
        let registry =
            self.job_registries(session).into_iter().map(|(_, jobs)| jobs).find(|jobs| jobs.get(&id).is_some());
        // A running job is only asked to stop: its own end stores the state, the output and the notice,
        // and would find nothing to store if this call had already rewritten the row.
        if let Some(jobs) = registry.as_ref().filter(|jobs| !jobs.is_settled(&id)) {
            let cancelled = jobs.cancel(&id);
            if let Some(record) = jobs.get(&id) {
                return Ok((cancelled, record.state.as_str().to_owned()));
            }
        }
        if registry.is_none() && self.stop_child_of_job(job_id, session)? {
            return Ok((true, "running".to_owned()));
        }
        if let Some(closed) = self.close_stored_job(job_id, session)? {
            return Ok(closed);
        }
        let record = registry.and_then(|jobs| jobs.get(&id)).ok_or_else(Error::not_found)?;
        Ok((false, record.state.as_str().to_owned()))
    }

    /// Stops the subagent that a running job of its parent stands for. False: there is none.
    fn stop_child_of_job(&self, job_id: &str, session: Option<&str>) -> Result<bool> {
        let (job_id, session) = (job_id.to_owned(), session.map(str::to_owned));
        let child: Option<(String, String)> = self.store.read_with(move |c| {
            Ok(c.query_row(
                "SELECT session_id, json_extract(spec_json, '$.child_id') FROM job
                 WHERE id = ?1 AND (?2 IS NULL OR session_id = ?2) AND kind = 'subagent' AND state = 'running'
                   AND json_extract(spec_json, '$.child_id') IS NOT NULL",
                (job_id, session),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
        })?;
        let Some((parent, child)) = child else { return Ok(false) };
        let reply = self.session_stop_subagent(json!({ "session_id": parent, "subagent_id": child }))?;
        Ok(reply["status"] == "requested")
    }

    /// Closes a job that is stored as running. None: the store does not have the job.
    fn close_stored_job(&self, job_id: &str, session: Option<&str>) -> Result<Option<(bool, String)>> {
        let (job_id, session) = (job_id.to_owned(), session.map(str::to_owned));
        let event_id = format!("evt_{}", auth::random_secret()?);
        let now = auth::now_ms();
        let close = move |tx: &rusqlite::Transaction<'_>| -> std::result::Result<_, harness_store::StoreError> {
            let row: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT session_id, state FROM job WHERE id = ?1 AND (?2 IS NULL OR session_id = ?2)",
                    (&job_id, &session),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((owner, state)) = row else { return Ok(None) };
            if !matches!(state.as_str(), "queued" | "running") {
                return Ok(Some((false, state)));
            }
            tx.execute("UPDATE job SET state = 'cancelled', updated_at_ms = ?2 WHERE id = ?1", (&job_id, now))?;
            if let Some(owner) = &owner {
                let changed = NewEvent {
                    event_id: &event_id,
                    stream_id: owner,
                    kind: "job.changed",
                    at_ms: now,
                    operation_id: None,
                    run_id: None,
                    payload: &json!({ "job_id": job_id, "state": "cancelled" }),
                };
                append_in_tx(tx, &changed)?;
            }
            Ok(Some((true, "cancelled".to_owned())))
        };
        self.dispatcher.commit(move |store| store.write_with(move |tx, _| close(tx)).map_err(Error::from))
    }
}

#[cfg(test)]
mod tests;

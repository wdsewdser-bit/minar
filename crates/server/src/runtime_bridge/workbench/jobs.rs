//! job.*: the background jobs of a session, the running ones and those in the store.

use super::*;
use harness_tools::JobRecord;
use harness_types::JobId;
use std::collections::HashMap;

fn live_job_to_json(record: &JobRecord, session_id: &str) -> Value {
    let mut obj = json!({
        "job_id": record.job_id.as_str(),
        "kind": record.kind.as_str(),
        "state": record.state.as_str(),
        "session_id": session_id,
        "command": record.command,
        "created_at_ms": record.created_at_ms,
        "updated_at_ms": record.updated_at_ms,
    });
    if let Some(code) = record.exit_code {
        obj["exit_code"] = json!(code);
    }
    obj
}

fn is_finished_job_state(state: &str) -> bool {
    matches!(state, "succeeded" | "failed" | "cancelled" | "timed_out" | "uncertain")
}

fn db_job_to_json(
    id: String,
    session_id: Option<String>,
    call_id: Option<String>,
    kind: String,
    state: String,
    spec_json: String,
    result_json: Option<String>,
    created_at_ms: i64,
    updated_at_ms: i64,
) -> Value {
    let spec: Value = serde_json::from_str(&spec_json).unwrap_or(Value::Null);
    let result: Value = result_json.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
    let mut obj = json!({
        "job_id": id,
        "kind": kind,
        "state": state,
        "created_at_ms": created_at_ms,
        "updated_at_ms": updated_at_ms,
    });
    if let Some(sid) = session_id {
        obj["session_id"] = json!(sid);
    }
    if let Some(cid) = call_id {
        obj["call_id"] = json!(cid);
    }
    if let Some(cmd) =
        spec.get("command").or_else(|| spec.get("cmd")).or_else(|| spec.get("command_summary")).and_then(Value::as_str)
    {
        obj["command"] = json!(cmd);
    }
    if let Some(summary) = result
        .get("summary")
        .or_else(|| result.get("output_summary"))
        .or_else(|| spec.get("summary"))
        .and_then(Value::as_str)
    {
        obj["summary"] = json!(summary);
    }
    if let Some(code) = result.get("exit_code").and_then(Value::as_i64) {
        obj["exit_code"] = json!(code);
    }
    if let Some(cp) = result.get("checkpoint_id").or_else(|| spec.get("checkpoint_id")).and_then(Value::as_str) {
        obj["checkpoint_id"] = json!(cp);
    }
    if let Some(tail) = result.get("output_tail").or_else(|| result.get("output")).and_then(Value::as_str) {
        obj["output_tail"] = json!(tail);
    }
    obj
}

impl RuntimeService {
    /// `job.list` — list live and persisted background jobs (optionally filtered by session).
    pub fn job_list(&self, params: Value) -> Result<Value> {
        let session_filter =
            params.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);
        let include_finished = params.get("include_finished").and_then(Value::as_bool).unwrap_or(true);
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100).clamp(1, 500) as usize;

        let mut by_id: HashMap<String, Value> = HashMap::new();
        let sf = session_filter.clone();
        let db_rows = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, session_id, call_id, kind, state, spec_json, result_json, created_at_ms, updated_at_ms
                 FROM job
                 WHERE (?1 IS NULL OR session_id = ?1)
                 ORDER BY updated_at_ms DESC
                 LIMIT ?2",
            )?;
            let rows = q.query_map((sf.as_deref(), limit as i64), |r| {
                Ok(db_job_to_json(
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        for job in db_rows {
            if let Some(id) = job["job_id"].as_str() {
                by_id.insert(id.to_owned(), job);
            }
        }

        // Overlay live in-memory job states from active session registries.
        let runners: Vec<(String, harness_tools::JobRegistry)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(sid, st)| (sid.clone(), st.session_tool_runner.jobs.clone()))
                .collect()
        };
        for (sid, registry) in runners {
            for rec in registry.list() {
                let id = rec.job_id.as_str().to_owned();
                let mut val = live_job_to_json(&rec, &sid);
                if let Some(existing) = by_id.get(&id) {
                    for extra in ["call_id", "summary", "checkpoint_id"] {
                        if val.get(extra).is_none() {
                            if let Some(v) = existing.get(extra) {
                                val[extra] = v.clone();
                            }
                        }
                    }
                }
                by_id.insert(id, val);
            }
        }

        let mut jobs: Vec<Value> = by_id
            .into_values()
            .filter(|j| include_finished || !j["state"].as_str().is_some_and(is_finished_job_state))
            .collect();
        jobs.sort_by(|a, b| {
            let bt = b["updated_at_ms"].as_i64().unwrap_or(0);
            let at = a["updated_at_ms"].as_i64().unwrap_or(0);
            bt.cmp(&at).then_with(|| a["job_id"].as_str().cmp(&b["job_id"].as_str()))
        });
        jobs.truncate(limit);
        Ok(json!({ "jobs": jobs }))
    }

    /// `job.get` — fetch details for one job by id.
    pub fn job_get(&self, params: Value) -> Result<Value> {
        let job_id =
            params.get("job_id").and_then(Value::as_str).filter(|s| valid_id(s)).ok_or_else(Error::invalid)?.to_owned();
        let session_filter =
            params.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);

        let jid_db = job_id.clone();
        let sf = session_filter.clone();
        let db_job = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT id, session_id, call_id, kind, state, spec_json, result_json, created_at_ms, updated_at_ms
                 FROM job WHERE id = ?1 AND (?2 IS NULL OR session_id = ?2)",
            )?;
            let mut rows = q.query((&jid_db, sf.as_deref()))?;
            Ok(if let Some(r) = rows.next()? {
                Some(db_job_to_json(
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            } else {
                None
            })
        })?;

        let runners: Vec<(String, harness_tools::JobRegistry)> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(sid, st)| (sid.clone(), st.session_tool_runner.jobs.clone()))
                .collect()
        };
        let mut found = db_job;
        let target_id = JobId::new(&job_id);
        for (sid, registry) in runners {
            if let Some(rec) = registry.get(&target_id) {
                let mut live = live_job_to_json(&rec, &sid);
                if let Some(existing) = found {
                    for extra in ["call_id", "summary", "checkpoint_id", "output_tail"] {
                        if live.get(extra).is_none() {
                            if let Some(v) = existing.get(extra) {
                                live[extra] = v.clone();
                            }
                        }
                    }
                }
                found = Some(live);
                break;
            }
        }
        let job = found.ok_or_else(Error::not_found)?;
        Ok(json!({ "job": job }))
    }

    /// `job.cancel` — cancel a running or queued background job.
    pub fn job_cancel(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = if params.get("command").is_some() {
            let c = parse_idempotent_command(device, "job.cancel", &params)?;
            if let Some(replayed) = lookup_dedupe(&self.store, &c)? {
                return Ok(replayed);
            }
            Some(c)
        } else {
            None
        };
        let job_id =
            params.get("job_id").and_then(Value::as_str).filter(|s| valid_id(s)).ok_or_else(Error::invalid)?.to_owned();
        let session_filter =
            params.get("session_id").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_owned);

        let runners: Vec<harness_tools::JobRegistry> = {
            let map = self.sessions.lock().expect("sessions");
            map.iter()
                .filter(|(sid, _)| session_filter.as_deref().is_none_or(|f| f == sid.as_str()))
                .map(|(_, st)| st.session_tool_runner.jobs.clone())
                .collect()
        };
        // 还在运行的作业只发停止请求，状态、输出和完成通知由它自己的结算写库；抢先改库会让结算落空。
        // A running job is only asked to stop: its own settlement stores the state, output and notice,
        // and finds nothing to settle if this call has already rewritten the row.
        let target_id = JobId::new(&job_id);
        let registry = runners.iter().find(|registry| registry.get(&target_id).is_some());
        let mut live =
            registry.filter(|registry| !registry.is_settled(&target_id)).map(|registry| registry.cancel(&target_id));
        let mut live_state =
            registry.and_then(|registry| registry.get(&target_id)).map(|r| r.state.as_str().to_owned());
        if registry.is_none() {
            let (jid, sf) = (job_id.clone(), session_filter.clone());
            let child: Option<(String, String)> = self.store.read_with(move |c| {
                let mut q = c.prepare("SELECT session_id, json_extract(spec_json,'$.child_id') FROM job
                    WHERE id=?1 AND kind='subagent' AND state='running' AND json_extract(spec_json,'$.child_id') IS NOT NULL
                      AND (?2 IS NULL OR session_id=?2)")?;
                let mut rows = q.query((&jid, sf.as_deref()))?;
                Ok(match rows.next()? { Some(r) => Some((r.get(0)?, r.get(1)?)), None => None })
            })?;
            if let Some((parent, child)) = child {
                let reply = self.session_stop_subagent(json!({ "session_id": parent, "subagent_id": child }))?;
                if reply["status"] == "requested" {
                    (live, live_state) = (Some(true), Some("running".to_owned()));
                }
            }
        }
        if let Some(cancelled) = live {
            return self.finish_job_cancel(cmd, job_id, cancelled, live_state);
        }

        let jid_db = job_id.clone();
        let sf = session_filter.clone();
        let now = auth::now_ms();
        let (db_found, db_cancelled, db_state) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    let row: Option<(Option<String>, String)> = tx
                        .query_row(
                            "SELECT session_id, state FROM job WHERE id=?1 AND (?2 IS NULL OR session_id=?2)",
                            (&jid_db, sf.as_deref()),
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    let Some((sid, state)) = row else {
                        return Ok((false, false, None));
                    };
                    if matches!(state.as_str(), "queued" | "running") {
                        tx.execute(
                            "UPDATE job SET state='cancelled', updated_at_ms=?2 WHERE id=?1",
                            (&jid_db, now),
                        )?;
                        if let Some(sid) = sid {
                            if let Ok(next_seq) = tx.query_row(
                                "SELECT last_seq + 1 FROM stream WHERE id=?1",
                                [&sid],
                                |r| r.get::<_, i64>(0),
                            ) {
                                tx.execute(
                                    "UPDATE stream SET last_seq=?1 WHERE id=?2",
                                    (next_seq, &sid),
                                )?;
                                let evt_id = format!("evt_job_cancel_{}_{}", next_seq, now);
                                let payload = json!({
                                    "job_id": jid_db,
                                    "state": "cancelled",
                                })
                                .to_string();
                                tx.execute(
                                    "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                                     VALUES (?1, ?2, ?3, 'job.changed', 1, ?4, ?5)",
                                    (&evt_id, &sid, next_seq, now, &payload),
                                )?;
                            }
                        }
                        Ok((true, true, Some("cancelled".to_owned())))
                    } else {
                        Ok((true, false, Some(state)))
                    }
                })
                .map_err(Error::from)
        })?;

        if !db_found && live_state.is_none() {
            return Err(Error::not_found());
        }
        self.finish_job_cancel(cmd, job_id, db_cancelled, db_state.or(live_state))
    }

    fn finish_job_cancel(
        &self,
        cmd: Option<IdempotentCommand>,
        job_id: String,
        cancelled: bool,
        state: Option<String>,
    ) -> Result<Value> {
        let state = state.unwrap_or_else(|| if cancelled { "cancelled".into() } else { "unknown".into() });
        let acceptance = json!({
            "job_id": job_id,
            "cancelled": cancelled,
            "state": state,
        });
        if let Some(cmd) = cmd {
            let acceptance_str = serde_json::to_string(&acceptance)?;
            return Ok(self.store.write_with(move |tx, _| {
                if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                    return Ok(prev);
                }
                let gseq: u64 =
                    tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                        r.get(0)
                    })?;
                insert_dedupe_in_tx(tx, &cmd, gseq, &acceptance_str)?;
                Ok(acceptance)
            })?);
        }
        Ok(acceptance)
    }
}

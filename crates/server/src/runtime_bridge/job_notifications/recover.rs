//! Settle the background jobs that a restart of the service left behind.

use super::*;

/// A persisted native job has no process owner after service restart.
pub(in crate::runtime_bridge) fn recover_bridge_jobs(store: &Store, dispatcher: &Dispatcher) -> Result<()> {
    store.write_with(|tx, _| {
        let jobs = {
            let mut query = tx.prepare("SELECT j.id,j.session_id,j.parent_run_id,j.kind,json_extract(j.spec_json,'$.command') FROM job j JOIN session s ON s.id=j.session_id WHERE j.state IN ('queued','running') AND json_extract(j.spec_json,'$.bridge_background')=1 AND s.state<>'deleted'")?;
            let rows = query.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?)))?;
            rows.collect::<std::result::Result<Vec<_>,_>>()?
        };
        let now = auth::now_ms();
        for (id, sid, run, kind, command) in &jobs {
            let payload = json!({"version":1,"job_id":id,"job_kind":kind,"status":"interrupted","command":command,
                "origin_run_id":run,"attribution":"pending","summary":"The service restarted while the background job was running. No final output is available."});
            tx.execute("UPDATE job SET state='uncertain',result_json=?2,updated_at_ms=?3 WHERE id=?1", (id,payload.to_string(),now))?;
            harness_store::enqueue_job_notification_in_tx(tx,&format!("notif-job-{id}"),sid,"job.bridge",&payload.to_string(),now)?;
        }
        Ok(())
    })?;
    // A crash after the row and notification commit may have skipped the UI event.
    // Reconcile from the durable outcome; this never starts or reattaches a process.
    // Use a watermark + per-session indexed scan instead of N correlated NOT EXISTS subqueries
    // so large databases never scan all historical job.changed events on every startup.
    const RECONCILE_WATERMARK_KEY: &str = "bridge_job_reconciled_at_ms";
    let (missing, max_seen_ms) = store.read_with(move |conn| {
        // Without a readable mark every job is compared again.
        let watermark: i64 = meta::get(conn, RECONCILE_WATERMARK_KEY).ok().flatten().unwrap_or(i64::MIN);
        let mut query = conn.prepare(
            "SELECT j.id,j.session_id,j.parent_run_id,j.kind,j.result_json,j.updated_at_ms
             FROM job j JOIN session s ON s.id=j.session_id
             WHERE j.state NOT IN ('queued','running') AND j.result_json IS NOT NULL
               AND json_extract(j.spec_json,'$.bridge_background')=1 AND s.state<>'deleted'
               AND j.updated_at_ms >= ?1",
        )?;
        let rows = query.query_map([watermark], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        let candidates: Vec<_> = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        let mut max_seen = watermark;
        let mut by_session: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, (_, sid, _, _, _, updated_at)) in candidates.iter().enumerate() {
            if *updated_at > max_seen {
                max_seen = *updated_at;
            }
            by_session.entry(sid.clone()).or_default().push(idx);
        }
        // Single indexed scan per affected session via `(stream_id, type, seq)`.
        let mut evt_stmt = conn.prepare_cached(
            "SELECT json_extract(payload_json,'$.job_id'), json_extract(payload_json,'$.state')
             FROM event
             WHERE stream_id=?1 AND type='job.changed'
               AND json_extract(payload_json,'$.background')=1",
        )?;
        let mut missing = Vec::new();
        for (sid, indices) in by_session {
            let mut present: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
            let mut erows = evt_stmt.query([&sid])?;
            while let Some(r) = erows.next()? {
                if let (Ok(Some(jid)), Ok(Some(st))) = (r.get::<_, Option<String>>(0), r.get::<_, Option<String>>(1)) {
                    present.insert((jid, st));
                }
            }
            for idx in indices {
                let item = &candidates[idx];
                let status =
                    serde_json::from_str::<Value>(&item.4).ok().and_then(|v| v["status"].as_str().map(str::to_owned));
                let already_present = status.as_ref().is_some_and(|st| present.contains(&(item.0.clone(), st.clone())));
                if !already_present {
                    missing.push(item.clone());
                }
            }
        }
        Ok((missing, max_seen))
    })?;
    for (id, sid, run, kind, data, at_ms) in missing {
        let result: Value = serde_json::from_str(&data)?;
        append_observed_event(
            dispatcher,
            &sid,
            "job.changed",
            Some(&run),
            json!({
                "job_id":id,"kind":kind,"state":result["status"],"background":true,"origin_run_id":run,
                "command_summary":result["command"],"output_summary":result["summary"],"exit_code":result["exit_code"],
                "output_refs":result.get("output_refs").cloned().unwrap_or_else(|| json!([])),
            }),
            Some(format!("ev-job-recovered-{id}")),
            at_ms,
        );
    }
    if max_seen_ms > i64::MIN {
        let next_watermark = max_seen_ms.saturating_add(1);
        let _ = store.write_with(move |tx, _| meta::set(tx, RECONCILE_WATERMARK_KEY, &next_watermark));
    }
    Ok(())
}

//! Process-local actors and approval waiters cannot survive a host restart.
use super::*;

impl RuntimeService {
    /// Atomically retire abandoned runs/approvals. Re-running emits no duplicate events.
    /// Only call for the whole store at startup, or a session known to have no live work.
    pub(super) fn recover_interrupted(&self, session: Option<&str>) -> Result<()> {
        let session = session.map(str::to_owned);
        let memory_session = session.clone();
        self.dispatcher.commit(move |store| store.write_with(move |tx, _| {
            let now = auth::now_ms();
            let reason = "宿主重启中断，可重试";
            let mut events: Vec<(String, String, Option<String>, Value, String)> = Vec::new();
            {
                let mut q = tx.prepare("SELECT e.stream_id, json_extract(e.payload_json,'$.permission_id'), e.event_id FROM event e
                    WHERE e.type='permission.requested' AND (?1 IS NULL OR (e.stream_id=?1 AND json_extract(e.payload_json,'$.background_child_id') IS NULL))
                    AND NOT EXISTS (SELECT 1 FROM event r WHERE r.stream_id=e.stream_id AND r.type='permission.resolved'
                      AND json_extract(r.payload_json,'$.permission_id')=json_extract(e.payload_json,'$.permission_id'))")?;
                let rows = q.query_map([&session], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?;
                for row in rows {
                    let (sid, id, source) = row?;
                    events.push((sid,"permission.resolved".into(),None,json!({"permission_id":id,"decision":"reject","reason":reason}),format!("evt_restart_{source}")));
                }
            }
            {
                let mut q = tx.prepare("SELECT stream_id,run_id FROM event e WHERE type='run.started' AND run_id IS NOT NULL
                    AND (?1 IS NULL OR stream_id=?1) AND NOT EXISTS (SELECT 1 FROM event r WHERE r.stream_id=e.stream_id AND r.type='run.finished' AND r.run_id=e.run_id)
                    UNION SELECT session_id,id FROM run WHERE state IN ('starting','running','gated','stopping') AND (?1 IS NULL OR session_id=?1)")?;
                let rows = q.query_map([&session], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?;
                for row in rows {
                    let (sid, rid) = row?;
                    let finished: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished')",(&sid,&rid),|r|r.get(0))?;
                    if !finished {
                        events.push((sid.clone(),"run.finished".into(),Some(rid.clone()),json!({"run_id":rid,"status":"cancelled","reason":reason,"retryable":true,"cancelled_pending_input_ids":[]}),format!("evt_restart_{sid}_{rid}")));
                    }
                }
            }
            for (sid, kind, run, payload, id) in events {
                harness_store::metering::project_event_in_tx(tx, &sid, &kind, run.as_deref(), &payload, now)?;
                tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1",[&sid])?;
                tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                    SELECT ?1,?2,last_seq,?3,1,?4,?5,?6 FROM stream WHERE id=?2",(&id,&sid,&kind,now,&run,payload.to_string()))?;
            }
            tx.execute("UPDATE run SET state='cancelled',ended_at_ms=?1 WHERE state IN ('starting','running','gated','stopping') AND (?2 IS NULL OR session_id=?2)",(now,&session))?;
            tx.execute("UPDATE inbox SET state='cancelled' WHERE state='pending' AND (?1 IS NULL OR session_id=?1)",[&session])?;
            tx.execute("UPDATE session SET state='idle',updated_at_ms=?1 WHERE state='running' AND (?2 IS NULL OR id=?2)",(now,&session))?;
            Ok(())
        }).map_err(Error::from))?;
        if let Some(sid) = memory_session.as_deref() {
            let pending = self.store.read_with(|c| harness_store::part_compaction::pending_runs_for(c, Some(sid)))?;
            for (sid, run) in pending {
                if let Err(error) = persistence::compact_turn_parts(&self.dispatcher, &sid, &run) {
                    eprintln!("recovery part compaction failed for {sid}/{run}: {error}");
                }
            }
        }
        for entry in self.permissions.entries.lock().expect("permissions").values_mut() {
            if memory_session.as_ref().is_none_or(|sid| sid == &entry.session_id) && entry.resolved_decision.is_none()
                && (memory_session.is_none() || entry.background_child.is_none()) {
                entry.resolved_decision = Some(PermissionDecisionKind::Reject);
                entry.waiter.take();
            }
        }
        Ok(())
    }
}

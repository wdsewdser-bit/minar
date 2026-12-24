//! Process-local actors and approval waiters cannot survive a host restart.
use super::*;

// 恢复语句在唯一的写线程里执行，期间所有会话的写入都在排队。全库版本只在启动时跑一次；
// 运行中只恢复单个会话，必须用按会话走 event_stream_type_seq 索引的版本。写成
// `?1 IS NULL OR stream_id=?1` 时规划器用不上索引，一次要扫完整张事件表（线上库实测 3–4 秒）。
// 计划由 recovery_tests::session_recovery_statements_use_the_stream_index 守住。
// Recovery statements run on the single writer thread while every session's writes queue behind
// them. The store-wide forms run once at startup; a running host recovers one session and must use
// the forms that go through event_stream_type_seq. Written as `?1 IS NULL OR stream_id=?1` the
// planner cannot use the index and scans the whole event table (3-4 s on the live database).
// recovery_tests::session_recovery_statements_use_the_stream_index guards the plans.
// Extract terminal IDs once rather than parsing the same events for every start.
// The global queries walk stream IDs and seek by type instead of reading unrelated event bodies.
pub(super) const ALL_OPEN_PERMISSIONS_SQL: &str = "WITH terminal AS MATERIALIZED (
    SELECT DISTINCT r.stream_id, json_extract(r.payload_json,'$.permission_id') AS id
    FROM stream s CROSS JOIN event r INDEXED BY event_stream_type_seq
    WHERE r.stream_id=s.id AND r.type='permission.resolved'
) SELECT e.stream_id, json_extract(e.payload_json,'$.permission_id'), e.event_id
    FROM stream s CROSS JOIN event e INDEXED BY event_stream_type_seq
    LEFT JOIN terminal t ON t.stream_id=e.stream_id AND t.id=json_extract(e.payload_json,'$.permission_id')
    WHERE e.stream_id=s.id AND e.type='permission.requested' AND ?1 IS NULL AND t.id IS NULL";
pub(super) const SESSION_OPEN_PERMISSIONS_SQL: &str = "WITH terminal AS MATERIALIZED (
    SELECT json_extract(r.payload_json,'$.permission_id') AS id FROM event r WHERE r.stream_id=?1 AND r.type='permission.resolved'
) SELECT e.stream_id, json_extract(e.payload_json,'$.permission_id'), e.event_id FROM event e
    WHERE e.stream_id=?1 AND e.type='permission.requested' AND json_extract(e.payload_json,'$.background_child_id') IS NULL
      AND (json_extract(e.payload_json,'$.permission_id') IS NULL OR json_extract(e.payload_json,'$.permission_id') NOT IN (SELECT id FROM terminal WHERE id IS NOT NULL))";
const ALL_OPEN_RUNS_SQL: &str =
    "SELECT stream_id,run_id FROM event e WHERE type='run.started' AND run_id IS NOT NULL AND ?1 IS NULL
    AND NOT EXISTS (SELECT 1 FROM event r WHERE r.stream_id=e.stream_id AND r.type='run.finished' AND r.run_id=e.run_id)
    UNION SELECT session_id,id FROM run WHERE state IN ('starting','running','gated','stopping')";
pub(super) const SESSION_OPEN_RUNS_SQL: &str =
    "SELECT stream_id,run_id FROM event e WHERE stream_id=?1 AND type='run.started' AND run_id IS NOT NULL
    AND NOT EXISTS (SELECT 1 FROM event r WHERE r.stream_id=e.stream_id AND r.type='run.finished' AND r.run_id=e.run_id)
    UNION SELECT session_id,id FROM run WHERE state IN ('starting','running','gated','stopping') AND session_id=?1";
pub(super) const ALL_OPEN_INPUTS_SQL: &str = "WITH terminal AS MATERIALIZED (
    SELECT DISTINCT r.stream_id, json_extract(r.payload_json,'$.input_id') AS id
    FROM stream s CROSS JOIN event r INDEXED BY event_stream_type_seq
    WHERE r.stream_id=s.id AND r.type IN ('input.delivered','input.uncertain')
) SELECT e.stream_id,e.run_id,e.event_id,e.payload_json
    FROM stream s CROSS JOIN event e INDEXED BY event_stream_type_seq
    LEFT JOIN terminal t ON t.stream_id=e.stream_id AND t.id=json_extract(e.payload_json,'$.input_id')
    WHERE e.stream_id=s.id AND e.type='input.dispatching' AND ?1 IS NULL AND t.id IS NULL";
pub(super) const SESSION_OPEN_INPUTS_SQL: &str = "WITH terminal AS MATERIALIZED (
    SELECT json_extract(r.payload_json,'$.input_id') AS id FROM event r WHERE r.stream_id=?1 AND r.type IN ('input.delivered','input.uncertain')
) SELECT e.stream_id,e.run_id,e.event_id,e.payload_json FROM event e
    WHERE e.stream_id=?1 AND e.type='input.dispatching'
      AND (json_extract(e.payload_json,'$.input_id') IS NULL OR json_extract(e.payload_json,'$.input_id') NOT IN (SELECT id FROM terminal WHERE id IS NOT NULL))";

// 热切接管时在 keeper 的 30 秒时限内跑，必须按会话走索引。原写法扫整张事件表，线上库冷缓存实测 28 秒，
// 超时后两个版本都没人接管。计划由 recovery_tests::pending_input_restore_seeks_the_stream_index 守住。
// Runs inside the keeper's 30 s serving deadline during a hot switch, so it must seek by session.
// The previous form scanned the whole event table (28 s with a cold cache on the live database) and
// the switch ended with no serving brain.
pub(super) const PENDING_INPUTS_SQL: &str = "SELECT e.stream_id,e.payload_json
    FROM session s CROSS JOIN event e INDEXED BY event_stream_type_seq
    WHERE e.stream_id=s.id AND (?1 IS NULL OR s.id=?1) AND s.state<>'deleted' AND e.type='input.enqueued'
      AND json_extract(e.payload_json,'$.admission_version')=1
      AND NOT EXISTS (SELECT 1 FROM event d INDEXED BY event_stream_type_seq
        WHERE d.stream_id=e.stream_id AND d.seq>e.seq
          AND d.type IN ('input.dispatching','input.delivered','input.uncertain','input.cancelled','run.started')
          AND ((d.type<>'run.started' AND json_extract(d.payload_json,'$.input_id')=json_extract(e.payload_json,'$.input_id'))
            OR (d.type='run.started' AND EXISTS (SELECT 1 FROM json_each(d.payload_json,'$.input_ids') j
              WHERE j.value=json_extract(e.payload_json,'$.input_id')))))
    ORDER BY e.stream_id,e.seq";

impl RuntimeService {
    pub(super) fn resume_cache_keepers(&self) -> Result<()> {
        // A hot adopter can already own live sessions. Their restored
        // actors, not idle timers, own the provider baseline.
        let attached: std::collections::HashSet<_> = self.hot_sessions().into_iter().map(|(sid, _, _)| sid).collect();
        for (sid, parent) in self.registry.durable_keeper_ids()? {
            if attached.contains(&sid) {
                continue;
            }
            if let Some(parent) = parent {
                self.registry.resume_child_keeper(&sid, parent);
            } else if let Err(error) = self.ensure_session(&sid) {
                eprintln!("could not restore cache keeper for {sid}: {error}");
            }
        }
        Ok(())
    }

    /// Restore only previously accepted inputs for which no run or dispatch was started.
    pub(super) fn resume_pending_inputs(&self) -> Result<()> {
        self.schedule_pending_inputs(self.pending_inputs(None)?);
        Ok(())
    }

    /// 已接收但还没开始执行的输入，不给会话就查全部 / Accepted inputs that never started, for one session or all.
    pub(super) fn pending_inputs(&self, session: Option<&str>) -> Result<Vec<(String, String)>> {
        Ok(self.store.read_with(|db| {
            let mut q = db.prepare(PENDING_INPUTS_SQL)?;
            let rows = q.query_map([session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?)
    }

    pub(super) fn schedule_pending_inputs(&self, pending: Vec<(String, String)>) {
        for (sid, body) in pending {
            let body = match serde_json::from_str::<Value>(&body) {
                Ok(value) => value,
                Err(error) => {
                    eprintln!("skipping malformed pending input in session {sid}: {error}");
                    continue;
                }
            };
            let Some(id) = body["input_id"].as_str().filter(|id| !id.trim().is_empty()) else {
                eprintln!("skipping pending input without a valid input_id in session {sid}");
                continue;
            };
            let restore = || -> Result<()> {
                let hash = body["content_ref"]["blake3"].as_str().ok_or_else(Error::invalid)?;
                let bytes = self.store.get_blob(hash)?.ok_or_else(Error::not_found)?;
                let blocks: Vec<Block> = serde_json::from_slice(&bytes)?;
                let mut request =
                    TurnRequest::new(crate::attachments::plain_text(&blocks)).with_input_id(id).with_content(blocks);
                request.accepted_message_id =
                    Some(harness_types::MessageId::new(body["message_id"].as_str().ok_or_else(Error::invalid)?));
                request.override_selector = serde_json::from_value(body["override_selector"].clone())?;
                let device = DeviceId::new(body["device_id"].as_str().ok_or_else(Error::invalid)?);
                let handle = self.ensure_session(&sid)?;
                self.schedule_accepted_input(
                    &sid,
                    handle,
                    request,
                    harness_runtime::InputPolicy::NextTurn,
                    device,
                    body["skip_prefetch"].as_bool() == Some(true),
                )
            };
            if let Err(error) = restore() {
                append_observed_event(
                    &self.dispatcher,
                    &sid,
                    "input.cancelled",
                    None,
                    json!({"input_id":id,"reason":format!("restart admission: {error}")}),
                    None,
                    auth::now_ms(),
                );
            }
        }
    }

    /// Atomically retire abandoned runs/approvals. Re-running emits no duplicate events.
    /// Only call for the whole store at startup, or a session known to have no live work.
    pub(super) fn recover_interrupted(&self, session: Option<&str>, reason: &'static str) -> Result<()> {
        if session.is_none() {
            harness_runtime::rewind::recover_interrupted_reverts(&self.store)?;
        }
        let session = session.map(str::to_owned);
        let scoped = session.is_some();
        let memory_session = session.clone();
        self.dispatcher.commit(move |store| store.write_with(move |tx, _| {
            let now = auth::now_ms();
            let mut events: Vec<(String, String, Option<String>, Value, String)> = Vec::new();
            {
                let mut q = tx.prepare(if scoped { SESSION_OPEN_PERMISSIONS_SQL } else { ALL_OPEN_PERMISSIONS_SQL })?;
                let rows = q.query_map([&session], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?;
                for row in rows {
                    let (sid, id, source) = row?;
                    events.push((sid,"permission.resolved".into(),None,json!({"permission_id":id,"decision":"reject","reason":reason}),format!("evt_restart_{source}")));
                }
            }
            {
                let mut q = tx.prepare(if scoped { SESSION_OPEN_RUNS_SQL } else { ALL_OPEN_RUNS_SQL })?;
                let rows = q.query_map([&session], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?;
                for row in rows {
                    let (sid, rid) = row?;
                    let finished: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished')",(&sid,&rid),|r|r.get(0))?;
                    if !finished {
                        events.push((sid.clone(),"run.finished".into(),Some(rid.clone()),json!({"run_id":rid,"status":"cancelled","reason":reason,"retryable":true,"cancelled_pending_input_ids":[]}),format!("evt_restart_{sid}_{rid}")));
                    }
                }
            }
            {
                let mut q = tx.prepare(if scoped { SESSION_OPEN_INPUTS_SQL } else { ALL_OPEN_INPUTS_SQL })?;
                let rows = q.query_map([&session], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?;
                for row in rows {
                    let (sid, rid, source, body) = row?;
                    let body: Value = serde_json::from_str(&body)?;
                    events.push((sid,"input.uncertain".into(),Some(rid.clone()),json!({"input_id":body["input_id"],"run_id":rid,"step_id":body["step_id"]}),format!("evt_restart_{source}")));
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
            tx.execute("UPDATE session SET state='idle',active_tier=baseline_tier,updated_at_ms=?1 WHERE state='running' AND (?2 IS NULL OR id=?2)",(now,&session))?;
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
            if memory_session.as_ref().is_none_or(|sid| sid == &entry.session_id)
                && entry.resolved_decision.is_none()
                && (memory_session.is_none() || entry.background_child.is_none())
            {
                entry.resolved_decision = Some(PermissionDecisionKind::Reject);
                entry.waiter.take();
            }
        }
        Ok(())
    }
}

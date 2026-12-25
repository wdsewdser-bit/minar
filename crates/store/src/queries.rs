use harness_types::{CallId, ChangeId, CheckpointId, EventId, OperationId, RunId, StreamId, WorkspaceId};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::part_compaction::{push_records, EventBounds, EVENT_COLS};
use crate::writer::Store;
use crate::StoreError;

/// Latest Claude bridge ledger entry per task at a live or historical session cut.
/// Keep the handoff budget for open tasks first, not for repeated or completed work.
pub fn latest_bridge_ledger(
    db: &Connection,
    session: &str,
    through_seq: Option<i64>,
) -> Result<Vec<Value>, StoreError> {
    let mut stmt = db.prepare(
        "WITH ranked AS (
           SELECT n.id, n.status, n.kind, e.seq,
                  ROW_NUMBER() OVER (PARTITION BY n.task_key ORDER BY e.seq DESC) AS revision
           FROM ledger_note n JOIN event e ON e.event_id=n.source_event_id
           WHERE n.session_id=?1 AND n.id LIKE 'bridge-ledger-%'
             AND (?2 IS NULL OR e.seq<=?2) AND json_valid(n.content)
         ), selected AS (
           SELECT id, seq, CASE WHEN status IN ('active','blocked') THEN 0 WHEN kind='decision' AND status<>'revoked' THEN 1 ELSE 2 END AS priority
           FROM ranked WHERE revision=1
         ), ordered AS (
           SELECT *, ROW_NUMBER() OVER (ORDER BY priority,seq DESC) AS pos FROM selected
         )
         SELECT n.content FROM ordered s JOIN ledger_note n ON n.id=s.id
         WHERE s.priority<2 OR s.pos<=25
          ORDER BY s.priority, s.seq DESC",
    )?;
    let mut rows = stmt.query((session, through_seq))?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        if let Ok(value) = serde_json::from_str(&row.get::<_, String>(0)?) {
            entries.push(value);
        }
    }
    Ok(entries)
}

/// The last eight completed actions of a run at a live or historical session cut, newest first.
pub fn recent_bridge_actions(
    db: &Connection,
    session: &str,
    run: &str,
    through_seq: Option<i64>,
) -> Result<Vec<Value>, StoreError> {
    let mut stmt = db.prepare(
        "SELECT seq, json_extract(payload_json,'$.name'), substr(json_extract(payload_json,'$.input'),1,460),
                substr(json_extract(payload_json,'$.output'),1,640), json_extract(payload_json,'$.is_error')
         FROM event
         WHERE stream_id=?1 AND run_id=?2 AND type='context.bridge_action' AND (?3 IS NULL OR seq<=?3)
         ORDER BY seq DESC LIMIT 8",
    )?;
    let rows = stmt.query_map((session, run, through_seq), |row| {
        Ok(json!({
            "seq": row.get::<_, u64>(0)?,
            "name": row.get::<_, String>(1)?,
            "input": row.get::<_, Option<String>>(2)?,
            "result": row.get::<_, Option<String>>(3)?,
            "error": row.get::<_, bool>(4)?,
        }))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Route and lifecycle guard for a durable Claude cache baseline.
pub struct CacheKeeperSession {
    pub guard: String,
    pub native_id: Option<String>,
    pub idle: bool,
    pub cwd: std::path::PathBuf,
}

pub fn cache_keeper_session(
    db: &Connection,
    id: &str,
    backend: &str,
) -> Result<Option<CacheKeeperSession>, StoreError> {
    Ok(db.query_row("SELECT s.backend_id,s.model_id,s.settings_json,s.features_json,s.policy_json,s.baseline_tier,s.current_thinking,
           s.state,w.path_display,
           (SELECT MAX(e.seq) FROM event e WHERE e.stream_id=s.id AND (e.type IN
             ('run.started','context.activated','context.bridge_handoff','session.deleted') OR
             (e.type='session.changed' AND json_type(e.payload_json,'$.patch.archived') IS NOT NULL))),
           (SELECT json_extract(m.value_json,'$.native_ref') FROM meta m WHERE m.key=?2),
           NOT EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id AND r.state IN ('starting','running','gated','stopping')),
           (SELECT MAX(e.seq) FROM event e WHERE e.stream_id=p.id AND e.type='session.changed'
             AND json_type(e.payload_json,'$.patch.archived') IS NOT NULL)
         FROM session s JOIN workspace w ON w.id=s.workspace_id LEFT JOIN session p ON p.id=s.parent_session_id
         WHERE s.id=?1 AND s.state NOT IN ('deleted','archived')
           AND (s.parent_session_id IS NULL OR (p.id IS NOT NULL AND p.state NOT IN ('deleted','archived')))",
        (id, format!("provider_resume:{backend}:{id}")), |row| {
            let identity: Vec<String> = (0..7).map(|i| row.get(i)).collect::<rusqlite::Result<_>>()?;
            let seq: Option<i64> = row.get(9)?;
            let parent_archive: Option<i64> = row.get(12)?;
            let cwd: String = row.get(8)?;
            let guard = blake3::hash(&serde_json::to_vec(&(&identity,&cwd,seq,parent_archive)).expect("cache identity")).to_hex().to_string();
            Ok(CacheKeeperSession { guard, idle: row.get::<_,String>(7)? == "idle" && row.get(11)?,
                cwd: cwd.into(), native_id: row.get(10)? })
        }).optional()?)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub gseq: u64,
    pub event_id: EventId,
    pub stream_id: StreamId,
    pub seq: u64,
    pub event_type: String,
    pub event_version: u32,
    pub at_ms: i64,
    pub operation_id: Option<OperationId>,
    pub run_id: Option<RunId>,
    pub payload_json: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeRecord {
    pub id: ChangeId,
    pub workspace_id: WorkspaceId,
    pub call_id: Option<CallId>,
    pub source_checkpoint_id: Option<CheckpointId>,
    pub path_display: String,
    pub path_key: String,
    pub operation: String,
    pub before_exists: bool,
    pub before_blob_hash: Option<String>,
    pub before_blake3: Option<String>,
    pub after_exists: bool,
    pub after_blob_hash: Option<String>,
    pub after_blake3: Option<String>,
    pub phase: String,
    pub prepared_gseq: u64,
    pub completed_gseq: Option<u64>,
}

pub fn get_stream_last_seq(conn: &Connection, stream_id: &str) -> Result<Option<u64>, StoreError> {
    let val: Option<i64> =
        conn.query_row("SELECT last_seq FROM stream WHERE id = ?1", params![stream_id], |row| row.get(0)).optional()?;
    Ok(val.map(|v| v as u64))
}

/// The rows that can hold a logical event inside `EventBounds` (?2 to ?5). A packed row carries the
/// sequence of its last part, so the first row past an upper bound may still belong to the range.
const IN_BOUNDS: &str = "stream_id=?1 AND seq>?2 AND gseq>?3
    AND seq<=IFNULL((SELECT min(seq) FROM event WHERE stream_id=?1 AND seq>?4),?4)
    AND gseq<=IFNULL((SELECT min(gseq) FROM event WHERE stream_id=?1 AND gseq>?5),?5)";

pub fn list_events(
    conn: &Connection,
    stream_id: &str,
    after_seq: u64,
    limit: u32,
) -> Result<Vec<EventRecord>, StoreError> {
    list_event_range(conn, stream_id, EventBounds { after_seq, ..Default::default() }, limit, true)
}

/// Legacy/event export queries keep their original logical row limit; runtime
/// reconstruction needs only compact envelopes, with the same logical endpoints.
pub fn list_event_range(
    conn: &Connection,
    stream_id: &str,
    bounds: EventBounds,
    limit: u32,
    raw: bool,
) -> Result<Vec<EventRecord>, StoreError> {
    let clamp = |n| i64::try_from(n).unwrap_or(i64::MAX);
    let mut stmt =
        conn.prepare_cached(&format!("SELECT {EVENT_COLS} FROM event WHERE {IN_BOUNDS} ORDER BY seq LIMIT ?6"))?;
    let mut rows = stmt.query((
        stream_id,
        clamp(bounds.after_seq),
        clamp(bounds.after_gseq),
        clamp(bounds.through_seq.unwrap_or(u64::MAX)),
        clamp(bounds.through_gseq.unwrap_or(u64::MAX)),
        limit,
    ))?;
    let limit = limit as usize;
    let mut events = Vec::new();
    while events.len() < limit {
        let Some(row) = rows.next()? else { break };
        push_records(row, bounds, raw, limit, &mut events)?;
    }
    Ok(events)
}

/// The events that a context is rebuilt from. A session has many times more others: streaming, telemetry and file
/// changes. The index tells them apart, so their rows are not read.
fn context_events_sql() -> String {
    format!(
        "SELECT {EVENT_COLS} FROM event WHERE gseq IN (
            SELECT gseq FROM event INDEXED BY event_stream_type_seq WHERE {IN_BOUNDS}
            AND type NOT IN ('message.part','tool.state','job.changed','context.usage','usage.recorded','context.bridge_action','file.preflight',
                             'file.change'))
         ORDER BY seq"
    )
}

/// Read only context-reconstruction events up to `bounds`, plus the exact `last_seq` at `bounds`.
pub fn list_context_events_up_to(
    conn: &Connection,
    stream_id: &str,
    bounds: EventBounds,
) -> Result<(u64, Vec<EventRecord>), StoreError> {
    let clamp = |n| i64::try_from(n).unwrap_or(i64::MAX);
    let seq_cap = clamp(bounds.through_seq.unwrap_or(u64::MAX));
    let gseq_cap = clamp(bounds.through_gseq.unwrap_or(u64::MAX));
    let mut tail = Vec::new();
    {
        let mut tail_stmt = conn
            .prepare_cached(&format!("SELECT {EVENT_COLS} FROM event WHERE {IN_BOUNDS} ORDER BY gseq DESC LIMIT 2"))?;
        let mut tail_rows =
            tail_stmt.query((stream_id, clamp(bounds.after_seq), clamp(bounds.after_gseq), seq_cap, gseq_cap))?;
        while let Some(row) = tail_rows.next()? {
            push_records(row, bounds, false, usize::MAX, &mut tail)?;
        }
    }
    let mut stmt = conn.prepare_cached(&context_events_sql())?;
    let mut rows = stmt.query((stream_id, clamp(bounds.after_seq), clamp(bounds.after_gseq), seq_cap, gseq_cap))?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        push_records(row, bounds, false, usize::MAX, &mut events)?;
    }
    let last_seq = tail.iter().chain(&events).map(|record| record.seq).max().unwrap_or(0);
    Ok((last_seq, events))
}

impl Store {
    pub fn get_stream_last_seq(&self, stream_id: &str) -> Result<Option<u64>, StoreError> {
        self.read_with(|conn| get_stream_last_seq(conn, stream_id))
    }

    pub fn list_events(&self, stream_id: &str, after_seq: u64, limit: u32) -> Result<Vec<EventRecord>, StoreError> {
        self.flush_stream_parts()?;
        self.read_with(|conn| list_events(conn, stream_id, after_seq, limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_page_ends_at_its_upper_bound_and_not_at_the_end_of_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(crate::StoreConfig::new(dir.path())).unwrap();
        let plan: Vec<String> = store
            .read_with(|c| {
                let sql = format!("EXPLAIN QUERY PLAN SELECT {EVENT_COLS} FROM event WHERE {IN_BOUNDS} ORDER BY seq");
                let mut q = c.prepare(&sql)?;
                let rows = q.query_map(("s", 1, 1, 9, 9), |r| r.get(3))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert!(plan[0].contains("(stream_id=? AND seq>? AND seq<?)"), "{plan:#?}");
    }

    #[test]
    fn a_context_is_read_without_the_rows_that_it_does_not_need() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(crate::StoreConfig::new(dir.path())).unwrap();
        let plan: Vec<String> = store
            .read_with(|c| {
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", context_events_sql()))?;
                let rows = q.query_map(("s", 1, 1, 9, 9), |r| r.get(3))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert!(plan[0].contains("USING INTEGER PRIMARY KEY"), "{plan:#?}");
        let picks = plan.iter().find(|step| step.contains("event_stream_type_seq")).unwrap();
        assert!(picks.contains("COVERING INDEX"), "{plan:#?}");
    }
}

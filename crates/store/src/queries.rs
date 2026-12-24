use harness_types::{
    CallId, ChangeId, CheckpointId, EventId, MessageId, OperationId, RevertMode, RunId, SessionId, StreamId,
    WorkspaceId,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    part_compaction::{read_event, record, slice_event, EventBounds, EVENT_COLS},
    StoreError,
};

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
pub struct MessageRecord {
    pub id: MessageId,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub role: String,
    pub finalized_seq: u64,
    pub body_hash: String,
    pub skeletal_summary: String,
    pub is_pinned: bool,
    pub complete: bool,
    pub source_event_id: EventId,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevertPlanQueryResult {
    pub mode: RevertMode,
    pub checkpoint_id: CheckpointId,
    pub session_id: SessionId,
    pub through_seq: u64,
    pub through_gseq: u64,
    pub file_change_cut: u64,
    pub epoch_no: i64,
    pub messages_after: Vec<MessageRecord>,
    pub events_after: Vec<EventRecord>,
    pub file_changes_after: Vec<FileChangeRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMessagesQuery {
    pub session_id: Option<SessionId>,
    pub query: String,
    pub from_seq: Option<u64>,
    pub to_seq: Option<u64>,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageSearchHit {
    pub message_id: MessageId,
    pub session_id: SessionId,
    pub seq: u64,
    pub snippet: String,
    pub rank: f64,
}

pub fn query_revert_plan(
    conn: &Connection,
    session_id: &SessionId,
    target_checkpoint_id: &CheckpointId,
    mode: RevertMode,
) -> Result<RevertPlanQueryResult, StoreError> {
    let tx = conn.unchecked_transaction()?;
    let cp: Option<(i64, i64, i64, i64, String)> = tx
        .query_row(
            "SELECT c.through_seq, c.through_gseq, c.file_change_cut, c.epoch_no, s.workspace_id
             FROM checkpoint c
             JOIN session s ON s.id = c.session_id
             WHERE c.id = ?1 AND c.session_id = ?2",
            params![target_checkpoint_id.as_str(), session_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;

    let Some((through_seq, through_gseq, file_change_cut, epoch_no, workspace_id)) = cp else {
        return Err(StoreError::NotFound { entity: "checkpoint", id: target_checkpoint_id.to_string() });
    };

    let mut messages_after = Vec::new();
    let mut events_after = Vec::new();
    let mut file_changes_after = Vec::new();

    if matches!(mode, RevertMode::ContextOnly | RevertMode::Both) {
        let mut msg_stmt = tx.prepare_cached(
            "SELECT id, session_id, run_id, role, finalized_seq, body_hash, skeletal_summary,
                    is_pinned, complete, source_event_id
             FROM message
             WHERE session_id = ?1 AND finalized_seq > ?2
             ORDER BY finalized_seq ASC, id ASC",
        )?;
        let rows = msg_stmt.query_map(params![session_id.as_str(), through_seq], |row| {
            Ok(MessageRecord {
                id: MessageId::new(row.get::<_, String>(0)?),
                session_id: SessionId::new(row.get::<_, String>(1)?),
                run_id: row.get::<_, Option<String>>(2)?.map(RunId::new),
                role: row.get(3)?,
                finalized_seq: row.get::<_, i64>(4)? as u64,
                body_hash: row.get(5)?,
                skeletal_summary: row.get(6)?,
                is_pinned: row.get::<_, i64>(7)? != 0,
                complete: row.get::<_, i64>(8)? != 0,
                source_event_id: EventId::new(row.get::<_, String>(9)?),
            })
        })?;
        for r in rows {
            messages_after.push(r?);
        }

        events_after = list_events(&tx, session_id.as_str(), through_seq as u64, u32::MAX)?;
    }

    if matches!(mode, RevertMode::FilesOnly | RevertMode::Both) {
        let mut fc_stmt = tx.prepare_cached(
            "SELECT fc.id, fc.workspace_id, fc.call_id, fc.source_checkpoint_id,
                    fc.path_display, fc.path_key, fc.operation,
                    fc.before_exists, fc.before_blob_hash, fc.before_blake3,
                    fc.after_exists, fc.after_blob_hash, fc.after_blake3,
                    fc.phase, fc.prepared_gseq, fc.completed_gseq
             FROM file_change fc
             JOIN event e ON e.gseq = fc.prepared_gseq
             WHERE fc.workspace_id = ?1
               AND fc.phase != 'restored'
               AND fc.checkpoint_gseq > ?2
               AND (e.stream_id = ?3 OR e.stream_id = 'global')
             ORDER BY fc.prepared_gseq DESC, fc.id DESC",
        )?;
        let fc_rows = fc_stmt.query_map(params![workspace_id, file_change_cut, session_id.as_str()], |row| {
            Ok(FileChangeRecord {
                id: ChangeId::new(row.get::<_, String>(0)?),
                workspace_id: WorkspaceId::new(row.get::<_, String>(1)?),
                call_id: row.get::<_, Option<String>>(2)?.map(CallId::new),
                source_checkpoint_id: row.get::<_, Option<String>>(3)?.map(CheckpointId::new),
                path_display: row.get(4)?,
                path_key: row.get(5)?,
                operation: row.get(6)?,
                before_exists: row.get::<_, i64>(7)? != 0,
                before_blob_hash: row.get(8)?,
                before_blake3: row.get(9)?,
                after_exists: row.get::<_, i64>(10)? != 0,
                after_blob_hash: row.get(11)?,
                after_blake3: row.get(12)?,
                phase: row.get(13)?,
                prepared_gseq: row.get::<_, i64>(14)? as u64,
                completed_gseq: row.get::<_, Option<i64>>(15)?.map(|v| v as u64),
            })
        })?;
        for r in fc_rows {
            file_changes_after.push(r?);
        }
    }

    tx.commit()?;

    Ok(RevertPlanQueryResult {
        mode,
        checkpoint_id: target_checkpoint_id.clone(),
        session_id: session_id.clone(),
        through_seq: through_seq as u64,
        through_gseq: through_gseq as u64,
        file_change_cut: file_change_cut as u64,
        epoch_no,
        messages_after,
        events_after,
        file_changes_after,
    })
}

pub fn search_messages(conn: &Connection, query: &SearchMessagesQuery) -> Result<Vec<MessageSearchHit>, StoreError> {
    let escaped_query = escape_fts5_query(&query.query);
    if escaped_query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = if query.limit == 0 { 100 } else { query.limit.min(500) } as i64;
    let session_filter = query.session_id.as_ref().map(|s| s.as_str().to_owned());
    let from_seq = query.from_seq.map(|v| v as i64);
    let to_seq = query.to_seq.map(|v| v as i64);

    let mut stmt = conn.prepare_cached(
        "SELECT message_id,
                session_id,
                CAST(seq AS INTEGER) AS seq_num,
                snippet(message_search, -1, '[', ']', '...', 16) AS frag,
                bm25(message_search) AS rank
         FROM message_search
         WHERE message_search MATCH ?1
           AND (?2 IS NULL OR session_id = ?2)
           AND (?3 IS NULL OR CAST(seq AS INTEGER) >= ?3)
           AND (?4 IS NULL OR CAST(seq AS INTEGER) <= ?4)
         ORDER BY rank ASC, seq_num ASC
         LIMIT ?5",
    )?;

    let rows = stmt
        .query_map(params![escaped_query, session_filter, from_seq, to_seq, limit], |row| {
            Ok(MessageSearchHit {
                message_id: MessageId::new(row.get::<_, String>(0)?),
                session_id: SessionId::new(row.get::<_, String>(1)?),
                seq: row.get::<_, i64>(2)? as u64,
                snippet: row.get(3)?,
                rank: row.get(4)?,
            })
        })
        .map_err(map_fts_query_err)?;

    let mut hits = Vec::new();
    for r in rows {
        hits.push(r.map_err(map_fts_query_err)?);
    }
    Ok(hits)
}

fn escape_fts5_query(raw: &str) -> String {
    raw.split_whitespace().map(|tok| format!("\"{}\"", tok.replace('"', "\"\""))).collect::<Vec<_>>().join(" ")
}

fn map_fts_query_err(err: rusqlite::Error) -> StoreError {
    let msg = err.to_string();
    if msg.contains("fts5:") {
        StoreError::InvalidArgument(format!("invalid search query: {msg}"))
    } else {
        StoreError::Sqlite(err)
    }
}

pub fn get_stream_last_seq(conn: &Connection, stream_id: &str) -> Result<Option<u64>, StoreError> {
    let val: Option<i64> =
        conn.query_row("SELECT last_seq FROM stream WHERE id = ?1", params![stream_id], |row| row.get(0)).optional()?;
    Ok(val.map(|v| v as u64))
}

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
    let mut stmt = conn.prepare_cached(&format!("SELECT {EVENT_COLS} FROM event
        WHERE stream_id=?1 AND seq>?2 AND gseq>?3 AND (seq<=?4 OR seq=(SELECT min(seq) FROM event WHERE stream_id=?1 AND seq>?4))
        AND (gseq<=?5 OR gseq=(SELECT min(gseq) FROM event WHERE stream_id=?1 AND gseq>?5)) ORDER BY seq LIMIT ?6"))?;
    let mut rows = stmt.query((
        stream_id,
        clamp(bounds.after_seq),
        clamp(bounds.after_gseq),
        clamp(bounds.through_seq.unwrap_or(u64::MAX)),
        clamp(bounds.through_gseq.unwrap_or(u64::MAX)),
        limit,
    ))?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let (event, meta) = read_event(row)?;
        for event in slice_event(event, meta.as_deref(), bounds, raw)?.take(limit as usize - events.len()) {
            events.push(record(event?)?);
            if events.len() == limit as usize {
                return Ok(events);
            }
        }
    }
    Ok(events)
}

/// Read only context-reconstruction events up to `bounds`, plus the exact `last_seq` at `bounds`.
/// Skips high-volume streaming/telemetry rows (`message.part`, `tool.state`, `job.changed`, etc.)
/// that runtime context reconstruction never consumes.
pub fn list_context_events_up_to(
    conn: &Connection,
    stream_id: &str,
    bounds: EventBounds,
) -> Result<(u64, Vec<EventRecord>), StoreError> {
    let clamp = |n| i64::try_from(n).unwrap_or(i64::MAX);
    let seq_cap = clamp(bounds.through_seq.unwrap_or(u64::MAX));
    let gseq_cap = clamp(bounds.through_gseq.unwrap_or(u64::MAX));
    let mut last_seq = 0u64;
    {
        let mut tail_stmt = conn.prepare_cached(&format!(
            "SELECT {EVENT_COLS} FROM event
             WHERE stream_id=?1 AND seq>?2 AND gseq>?3
               AND (seq<=?4 OR seq=(SELECT min(seq) FROM event WHERE stream_id=?1 AND seq>?4))
               AND (gseq<=?5 OR gseq=(SELECT min(gseq) FROM event WHERE stream_id=?1 AND gseq>?5))
             ORDER BY gseq DESC LIMIT 2"
        ))?;
        let mut tail_rows =
            tail_stmt.query((stream_id, clamp(bounds.after_seq), clamp(bounds.after_gseq), seq_cap, gseq_cap))?;
        while let Some(row) = tail_rows.next()? {
            let (event, meta) = read_event(row)?;
            for logical in slice_event(event, meta.as_deref(), bounds, false)? {
                let rec = record(logical?)?;
                last_seq = last_seq.max(rec.seq);
            }
        }
    }
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {EVENT_COLS} FROM event
         WHERE stream_id=?1 AND seq>?2 AND gseq>?3
           AND (seq<=?4 OR seq=(SELECT min(seq) FROM event WHERE stream_id=?1 AND seq>?4))
           AND (gseq<=?5 OR gseq=(SELECT min(gseq) FROM event WHERE stream_id=?1 AND gseq>?5))
           AND type NOT IN ('message.part','tool.state','job.changed','context.usage','usage.recorded','context.bridge_action','file.preflight')
         ORDER BY seq"
    ))?;
    let mut rows = stmt.query((stream_id, clamp(bounds.after_seq), clamp(bounds.after_gseq), seq_cap, gseq_cap))?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let (event, meta) = read_event(row)?;
        for logical in slice_event(event, meta.as_deref(), bounds, false)? {
            let rec = record(logical?)?;
            last_seq = last_seq.max(rec.seq);
            events.push(rec);
        }
    }
    Ok((last_seq, events))
}

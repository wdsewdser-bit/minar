use harness_types::{
    CallId, ChangeId, CheckpointId, EventId, MessageId, OperationId, RevertMode, RunId, SessionId,
    StreamId, WorkspaceId,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::StoreError;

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
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;

    let Some((through_seq, through_gseq, file_change_cut, epoch_no, workspace_id)) = cp else {
        return Err(StoreError::NotFound {
            entity: "checkpoint",
            id: target_checkpoint_id.to_string(),
        });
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

        let mut ev_stmt = tx.prepare_cached(
            "SELECT gseq, event_id, stream_id, seq, type, event_version, at_ms,
                    operation_id, run_id, payload_json
             FROM event
             WHERE stream_id = ?1 AND seq > ?2
             ORDER BY seq ASC",
        )?;
        let ev_rows = ev_stmt.query_map(params![session_id.as_str(), through_seq], |row| {
            let payload_str: String = row.get(9)?;
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? as u64,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)? as u32,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                payload_str,
            ))
        })?;
        for r in ev_rows {
            let (
                gseq,
                event_id,
                stream_id,
                seq,
                event_type,
                event_version,
                at_ms,
                operation_id,
                run_id,
                payload_str,
            ) = r?;
            events_after.push(EventRecord {
                gseq,
                event_id: EventId::new(event_id),
                stream_id: StreamId::new(stream_id),
                seq,
                event_type,
                event_version,
                at_ms,
                operation_id: operation_id.map(OperationId::new),
                run_id: run_id.map(RunId::new),
                payload_json: serde_json::from_str(&payload_str)?,
            });
        }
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
               AND (fc.prepared_gseq > ?2 OR (fc.completed_gseq IS NOT NULL AND fc.completed_gseq > ?2))
               AND (e.stream_id = ?3 OR e.stream_id = 'global')
             ORDER BY fc.prepared_gseq DESC, fc.id DESC",
        )?;
        let fc_rows = fc_stmt.query_map(
            params![workspace_id, file_change_cut, session_id.as_str()],
            |row| {
                Ok(FileChangeRecord {
                    id: ChangeId::new(row.get::<_, String>(0)?),
                    workspace_id: WorkspaceId::new(row.get::<_, String>(1)?),
                    call_id: row.get::<_, Option<String>>(2)?.map(CallId::new),
                    source_checkpoint_id: row
                        .get::<_, Option<String>>(3)?
                        .map(CheckpointId::new),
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
            },
        )?;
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

pub fn search_messages(
    conn: &Connection,
    query: &SearchMessagesQuery,
) -> Result<Vec<MessageSearchHit>, StoreError> {
    let escaped_query = escape_fts5_query(&query.query);
    if escaped_query.is_empty() {
        return Ok(Vec::new());
    }
    let limit = if query.limit == 0 {
        100
    } else {
        query.limit.min(500)
    } as i64;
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
        .query_map(
            params![escaped_query, session_filter, from_seq, to_seq, limit],
            |row| {
                Ok(MessageSearchHit {
                    message_id: MessageId::new(row.get::<_, String>(0)?),
                    session_id: SessionId::new(row.get::<_, String>(1)?),
                    seq: row.get::<_, i64>(2)? as u64,
                    snippet: row.get(3)?,
                    rank: row.get(4)?,
                })
            },
        )
        .map_err(map_fts_query_err)?;

    let mut hits = Vec::new();
    for r in rows {
        hits.push(r.map_err(map_fts_query_err)?);
    }
    Ok(hits)
}

fn escape_fts5_query(raw: &str) -> String {
    raw.split_whitespace()
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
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
    let val: Option<i64> = conn
        .query_row(
            "SELECT last_seq FROM stream WHERE id = ?1",
            params![stream_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(val.map(|v| v as u64))
}

pub fn list_events(
    conn: &Connection,
    stream_id: &str,
    after_seq: u64,
    limit: u32,
) -> Result<Vec<EventRecord>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT gseq, event_id, stream_id, seq, type, event_version, at_ms,
                operation_id, run_id, payload_json
         FROM event
         WHERE stream_id = ?1 AND seq > ?2
         ORDER BY seq ASC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![stream_id, after_seq as i64, limit as i64], |row| {
        Ok((
            row.get::<_, i64>(0)? as u64,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)? as u64,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)? as u32,
            row.get::<_, i64>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, String>(9)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (
            gseq,
            event_id,
            stream_id,
            seq,
            event_type,
            event_version,
            at_ms,
            operation_id,
            run_id,
            payload_str,
        ) = r?;
        out.push(EventRecord {
            gseq,
            event_id: EventId::new(event_id),
            stream_id: StreamId::new(stream_id),
            seq,
            event_type,
            event_version,
            at_ms,
            operation_id: operation_id.map(OperationId::new),
            run_id: run_id.map(RunId::new),
            payload_json: serde_json::from_str(&payload_str)?,
        });
    }
    Ok(out)
}

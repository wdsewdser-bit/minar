//! Conservative one-time acceptance/finalization repair, not text deduplication.
use std::path::Path;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use crate::{blobs::get_blob_with_conn, StoreError};
const MARKER: &str = "w16d_r2_duplicate_user_cleanup";

pub fn cleanup_duplicate_user_messages(conn: &mut Connection, root: &Path) -> Result<usize, StoreError> {
    if conn.query_row("SELECT 1 FROM meta WHERE key=?1", [MARKER], |_| Ok(())).optional()?.is_some() { return Ok(0); }
    // Includes committed WAL pages. Always precedes destructive repair on serve startup.
    let backup = root.join("before-w16d-r2-message-cleanup.sqlite");
    if !backup.exists() { conn.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])?; }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.query_row("SELECT 1 FROM meta WHERE key=?1", [MARKER], |_| Ok(())).optional()?.is_some() { return Ok(0); }
    let mut q = tx.prepare("WITH ordered AS (
        SELECT m.id,m.session_id,m.role,m.body_hash,e.type,e.gseq,e.run_id,
        lag(m.id) OVER (PARTITION BY m.session_id ORDER BY m.finalized_seq,m.id) AS previous_id
        FROM message m JOIN event e ON e.event_id=m.source_event_id
        ) SELECT d.id,p.id,d.session_id,d.body_hash,p.body_hash
        FROM ordered d JOIN message p ON p.id=d.previous_id
        JOIN event accepted ON accepted.event_id=p.source_event_id
        WHERE d.role='user' AND p.role='user' AND d.type='message.finalized'
        AND accepted.type='input.enqueued' AND accepted.gseq<d.gseq
        AND (json_extract(accepted.payload_json,'$.message_id') IS NULL
          OR json_extract(accepted.payload_json,'$.message_id')=p.id)
        AND EXISTS (SELECT 1 FROM event started WHERE started.stream_id=d.session_id
          AND started.type='run.started' AND started.run_id=d.run_id
          AND started.gseq>accepted.gseq AND started.gseq<d.gseq
          AND accepted.gseq>COALESCE((SELECT MAX(ended.gseq) FROM event ended WHERE ended.stream_id=d.session_id AND ended.type='run.finished' AND ended.gseq<started.gseq),0)
          AND NOT EXISTS (SELECT 1 FROM event other WHERE other.stream_id=d.session_id
            AND other.type='input.enqueued' AND other.event_id<>accepted.event_id
            AND other.gseq<d.gseq AND other.gseq>COALESCE((SELECT MAX(ended.gseq) FROM event ended
              WHERE ended.stream_id=d.session_id AND ended.type='run.finished' AND ended.gseq<started.gseq),0)))")?;
    let candidates = q.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)))?.collect::<Result<Vec<_>,_>>()?;
    drop(q);
    let mut removed = 0;
    for (duplicate, canonical, session, duplicate_hash, accepted_hash) in candidates {
        let Some(accepted) = get_blob_with_conn(&tx, root, &accepted_hash)? else { continue; };
        let Some(finalized) = get_blob_with_conn(&tx, root, &duplicate_hash)? else { continue; };
        let Ok(message) = serde_json::from_slice::<harness_types::Message>(&finalized) else { continue; };
        if message.id.as_str()!=duplicate || message.role!=harness_types::Role::User { continue; }
        let mut text = String::new();
        let mut text_only = true;
        for block in &message.blocks {
            if let harness_types::Block::Text { text: part } = block { text.push_str(part); }
            else { text_only = false; }
        }
        if !text_only || text.as_bytes()!=accepted { continue; }
        tx.execute("INSERT INTO message_alias VALUES (?1,?2,?3)", (&duplicate,&canonical,&session))?;
        tx.execute("DELETE FROM checkpoint_message WHERE message_id=?1 AND checkpoint_id IN (SELECT checkpoint_id FROM checkpoint_message WHERE message_id=?2)", (&duplicate,&canonical))?;
        tx.execute("UPDATE checkpoint_message SET message_id=?2 WHERE message_id=?1", (&duplicate,&canonical))?;
        // Keep all event IDs, sequence numbers and immutable blobs. Replays use aliases.
        tx.execute("UPDATE event SET payload_json=json_set(payload_json,'$.message_id',?2) WHERE stream_id=?3 AND type='message.finalized' AND json_extract(payload_json,'$.message_id')=?1", (&duplicate,&canonical,&session))?;
        removed += tx.execute("DELETE FROM message WHERE id=?1", [&duplicate])?;
    }
    tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2)", (MARKER,serde_json::json!({"removed":removed}).to_string()))?;
    tx.commit()?;
    Ok(removed)
}

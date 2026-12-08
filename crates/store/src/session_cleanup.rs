//! 会话级联硬删除与孤儿数据/共享 Blob 引用清理。
//! Transactional hard-delete of a session and all dependent records,
//! garbage-collecting unreferenced blobs without removing blobs shared by other sessions.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension, Transaction};

use crate::StoreError;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteSessionResult {
    pub prior_seq: u64,
    pub deleted_blobs: usize,
    pub blob_files_to_delete: Vec<PathBuf>,
    pub deleted_children: Vec<String>,
}

/// Remove unreferenced external blob files after the delete transaction has committed.
pub fn remove_blob_files(paths: &[PathBuf]) {
    for path in paths {
        if path.is_dir() { let _ = std::fs::remove_dir_all(path); } else { let _ = std::fs::remove_file(path); }
    }
}

fn collect_hashes(
    tx: &Transaction<'_>,
    sql: &str,
    session_id: &str,
    out: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(sql)?;
    let mut rows = stmt.query([session_id])?;
    while let Some(row) = rows.next()? {
        if let Some(hash) = row.get::<_, Option<String>>(0)? {
            if !hash.is_empty() {
                out.insert(hash);
            }
        }
    }
    Ok(())
}

fn collect_pair_hashes(
    tx: &Transaction<'_>,
    sql: &str,
    session_id: &str,
    out: &mut BTreeSet<String>,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(sql)?;
    let mut rows = stmt.query([session_id])?;
    while let Some(row) = rows.next()? {
        if let Some(h1) = row.get::<_, Option<String>>(0)? {
            if !h1.is_empty() {
                out.insert(h1);
            }
        }
        if let Some(h2) = row.get::<_, Option<String>>(1)? {
            if !h2.is_empty() {
                out.insert(h2);
            }
        }
    }
    Ok(())
}

pub(crate) fn is_blob_referenced(tx: &Transaction<'_>, hash: &str) -> Result<bool, StoreError> {
    let referenced: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM attachment WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM event_blob WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM artifact WHERE body_hash = ?1
            UNION ALL
            SELECT 1 FROM message WHERE body_hash = ?1 OR canonical_bytes_hash = ?1
            UNION ALL
            SELECT 1 FROM checkpoint WHERE context_spec_hash = ?1
            UNION ALL
            SELECT 1 FROM checkpoint_blob WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM backend_checkpoint WHERE binding_hash = ?1
            UNION ALL
            SELECT 1 FROM inbox WHERE content_hash = ?1
            UNION ALL
            SELECT 1 FROM tool_call WHERE args_hash = ?1 OR result_hash = ?1
            UNION ALL
            SELECT 1 FROM file_change WHERE before_blob_hash = ?1 OR after_blob_hash = ?1
            UNION ALL
            SELECT 1 FROM projection_checkpoint WHERE state_hash = ?1
            UNION ALL
            SELECT 1 FROM evidence_handle WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM file_workset WHERE current_blob_hash = ?1
        )",
        [hash],
        |r| r.get(0),
    )?;
    Ok(referenced)
}

fn is_safe_blob_relpath(relpath: &str) -> bool {
    let p = Path::new(relpath);
    let mut comps = p.components();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (Some(Component::Normal(dir)), Some(Component::Normal(_)), None)
        if dir == "blobs"
    )
}

/// Delete a session and all of its dependent records inside a single SQLite write transaction.
///
/// Rejects active/running sessions with `StoreError::SessionBusy` and enforces optional
/// `expected_seq` CAS against `stream.last_seq`.
/// Returns external blob paths to unlink *after* the transaction commits.
pub fn delete_session_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    session_id: &str,
    expected_seq: Option<u64>,
) -> Result<DeleteSessionResult, StoreError> {
    if session_id.is_empty() || session_id == "global" {
        return Err(StoreError::InvalidArgument(
            "invalid session_id for delete".into(),
        ));
    }

    let state: Option<String> = tx
        .query_row(
            "SELECT state FROM session WHERE id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(state) = state else {
        return Err(StoreError::NotFound {
            entity: "session",
            id: session_id.to_owned(),
        });
    };
    if state == "deleted" {
        return Err(StoreError::NotFound {
            entity: "session",
            id: session_id.to_owned(),
        });
    }

    let has_active_run: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM run
            WHERE session_id = ?1
              AND state IN ('starting', 'running', 'gated', 'stopping')
        )",
        [session_id],
        |r| r.get(0),
    )?;
    if state == "running" || has_active_run {
        return Err(StoreError::SessionBusy {
            session_id: session_id.to_owned(),
        });
    }

    let actual_seq: i64 = tx
        .query_row(
            "SELECT last_seq FROM stream WHERE id = ?1",
            [session_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            entity: "session",
            id: session_id.to_owned(),
        })?;
    let actual_seq_u64 = actual_seq.max(0) as u64;
    if let Some(expected) = expected_seq {
        if actual_seq_u64 != expected {
            return Err(StoreError::RevisionConflict {
                stream_id: session_id.to_owned(),
                expected_seq: expected,
                actual_seq: actual_seq_u64,
            });
        }
    }

    // Delete descendants through the same path, including their external blobs.
    let children = {
        let mut query = tx.prepare("SELECT id FROM session WHERE parent_session_id=?1")?;
        let rows = query.query_map([session_id], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut deleted_children = Vec::new();
    let mut deleted_blobs = 0usize;
    let mut blob_files_to_delete = Vec::new();
    for child in children {
        let deleted = delete_session_in_tx(tx, root_dir, &child, None)?;
        deleted_children.push(child);
        deleted_children.extend(deleted.deleted_children);
        deleted_blobs += deleted.deleted_blobs;
        blob_files_to_delete.extend(deleted.blob_files_to_delete);
    }

    // 1. Collect candidate blob hashes before deleting rows.
    let mut candidate_blobs = BTreeSet::new();
    collect_hashes(tx,"SELECT blob_hash FROM attachment WHERE session_id=?1",session_id,&mut candidate_blobs)?;
    let attachment_dir=root_dir.join("attachments").join(blake3::hash(session_id.as_bytes()).to_hex().as_str());
    collect_hashes(
        tx,
        "SELECT eb.blob_hash FROM event_blob eb
         JOIN event e ON e.event_id = eb.event_id
         WHERE e.stream_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT body_hash FROM artifact
         WHERE session_id = ?1
            OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_pair_hashes(
        tx,
        "SELECT body_hash, canonical_bytes_hash FROM message WHERE session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT context_spec_hash FROM checkpoint WHERE session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT cb.blob_hash FROM checkpoint_blob cb
         JOIN checkpoint cp ON cp.id = cb.checkpoint_id
         WHERE cp.session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT bc.binding_hash FROM backend_checkpoint bc
         JOIN checkpoint cp ON cp.id = bc.checkpoint_id
         WHERE cp.session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT content_hash FROM inbox WHERE session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_pair_hashes(
        tx,
        "SELECT tc.args_hash, tc.result_hash FROM tool_call tc
         JOIN run r ON r.id = tc.run_id
         WHERE r.session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_pair_hashes(
        tx,
        "SELECT before_blob_hash, after_blob_hash FROM file_change
         WHERE call_id IN (SELECT tc.id FROM tool_call tc JOIN run r ON tc.run_id = r.id WHERE r.session_id = ?1)
            OR source_checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)
            OR prepared_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)
            OR completed_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT state_hash FROM projection_checkpoint WHERE stream_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT current_blob_hash FROM file_workset WHERE session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;
    collect_hashes(
        tx,
        "SELECT blob_hash FROM evidence_handle WHERE session_id = ?1",
        session_id,
        &mut candidate_blobs,
    )?;

    // 2. Break circular and self-referential foreign keys.
    tx.execute(
        "UPDATE session
         SET active_checkpoint_id = NULL, tx_start_checkpoint_id = NULL
         WHERE id = ?1",
        [session_id],
    )?;
    tx.execute(
        "UPDATE checkpoint SET basis_checkpoint_id = NULL WHERE session_id = ?1",
        [session_id],
    )?;

    // 3. Delete dependent records from leaves up to session, event, and stream.
    tx.execute(
        "DELETE FROM permission
         WHERE session_id = ?1
            OR call_id IN (SELECT tc.id FROM tool_call tc JOIN run r ON tc.run_id = r.id WHERE r.session_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM file_change
         WHERE call_id IN (SELECT tc.id FROM tool_call tc JOIN run r ON tc.run_id = r.id WHERE r.session_id = ?1)
            OR source_checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)
            OR prepared_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)
            OR completed_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM job
         WHERE session_id = ?1
            OR parent_run_id IN (SELECT id FROM run WHERE session_id = ?1)
            OR call_id IN (SELECT tc.id FROM tool_call tc JOIN run r ON tc.run_id = r.id WHERE r.session_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM usage WHERE run_id IN (SELECT id FROM run WHERE session_id = ?1)",
        [session_id],
    )?;
    tx.execute("DELETE FROM job_notification WHERE session_id = ?1", [session_id])?;
    // System notices have no producer-card cascade.
    tx.execute("DELETE FROM team_fact WHERE recipient=?1 AND producer IS NULL", [session_id])?;
    tx.execute("DELETE FROM inbox WHERE session_id = ?1", [session_id])?;
    tx.execute(
        "DELETE FROM tool_call WHERE run_id IN (SELECT id FROM run WHERE session_id = ?1)",
        [session_id],
    )?;
    tx.execute("DELETE FROM run WHERE session_id = ?1", [session_id])?;

    tx.execute(
        "DELETE FROM backend_checkpoint
         WHERE checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM checkpoint_blob
         WHERE checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM checkpoint_message
         WHERE checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)
            OR message_id IN (SELECT id FROM message WHERE session_id = ?1)",
        [session_id],
    )?;
    tx.execute("DELETE FROM checkpoint WHERE session_id = ?1", [session_id])?;

    tx.execute("DELETE FROM message_alias WHERE session_id = ?1", [session_id])?;
    tx.execute("DELETE FROM message WHERE session_id = ?1", [session_id])?;
    tx.execute("DELETE FROM message_search WHERE session_id = ?1", [session_id])?;

    tx.execute(
        "DELETE FROM artifact
         WHERE session_id = ?1
            OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM ledger_note
         WHERE session_id = ?1
            OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM chapter_card
         WHERE session_id = ?1
            OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;
    tx.execute("DELETE FROM file_workset WHERE session_id = ?1", [session_id])?;
    // 证据表没有外键：不删就永久残留，只被它引用的大输出 blob 也留在盘上 / No FK on the evidence tables: without this they and their blobs outlive the session.
    tx.execute("DELETE FROM evidence_read_log WHERE session_id = ?1", [session_id])?;
    tx.execute("DELETE FROM evidence_handle WHERE session_id = ?1", [session_id])?;
    tx.execute(
        "DELETE FROM config_entry
         WHERE (scope = 'session' AND owner_id = ?1)
            OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM projection_checkpoint WHERE stream_id = ?1",
        [session_id],
    )?;
    tx.execute(
        "DELETE FROM event_blob
         WHERE event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;

    tx.execute(
        "DELETE FROM meta WHERE key IN ('auto_selection:'||?1, 'auto_slump_protection:'||?1,
                                        'pending_slump:'||?1, 'ultra_budget_notified:'||?1,
                                        'job_wake_paused:'||?1,'job_stop_fence:'||?1)",
        [session_id],
    )?;
    tx.execute("DELETE FROM session WHERE id = ?1", [session_id])?;
    tx.execute("DELETE FROM event WHERE stream_id = ?1", [session_id])?;
    tx.execute(
        "DELETE FROM event
         WHERE stream_id = 'global'
           AND type = 'session.listed'
           AND json_extract(payload_json, '$.session_id') = ?1",
        [session_id],
    )?;
    tx.execute("DELETE FROM stream WHERE id = ?1", [session_id])?;

    // 4. Garbage-collect blobs no longer referenced by any remaining record.
    blob_files_to_delete.push(attachment_dir);
    for hash in candidate_blobs {
        if is_blob_referenced(tx, &hash)? {
            continue;
        }
        let meta: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT storage, relpath FROM blob WHERE hash = ?1",
                [&hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((storage, relpath)) = meta {
            if storage == "file" {
                if let Some(rel) = relpath {
                    if is_safe_blob_relpath(&rel) {
                        blob_files_to_delete.push(root_dir.join(rel));
                    }
                }
            }
            deleted_blobs += tx.execute("DELETE FROM blob WHERE hash = ?1", [&hash])?;
        }
    }

    Ok(DeleteSessionResult {
        prior_seq: actual_seq_u64,
        deleted_blobs,
        blob_files_to_delete,
        deleted_children,
    })
}

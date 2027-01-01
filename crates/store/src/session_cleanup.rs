//! Deletes a session for good: its rows, its descendants, its attachment files and every blob that nothing else
//! refers to.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use rusqlite::{OptionalExtension, Transaction};

use crate::{Store, StoreError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteSessionResult {
    pub prior_seq: u64,
    pub deleted_blobs: usize,
    pub files_to_delete: DeletedSessionFiles,
    pub deleted_children: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlobFileToDelete {
    hash: String,
    path: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeletedSessionFiles {
    blobs: Vec<BlobFileToDelete>,
    attachment_dirs: Vec<PathBuf>,
}

impl Store {
    /// Clean up files from a committed session deletion. Blob cleanup is best-effort.
    pub fn cleanup_deleted_session_files(&self, files: DeletedSessionFiles) {
        self.remove_unreferenced_blob_files(files.blobs);
        for path in files.attachment_dirs {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    pub(crate) fn remove_unreferenced_blob_files(&self, files: Vec<BlobFileToDelete>) {
        if files.is_empty() {
            return;
        }
        // write_with holds an IMMEDIATE transaction on the Store writer. Keep the
        // lock through unlink so an upload can't reuse the file after the recheck.
        let result = self.write_with(move |tx, _| {
            let mut exists = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM blob WHERE hash = ?1)")?;
            for BlobFileToDelete { hash, path } in files {
                let has_metadata: bool = exists.query_row([&hash], |row| row.get(0))?;
                if has_metadata || is_blob_referenced(tx, &hash)? {
                    continue;
                }
                if let Err(err) = std::fs::remove_file(&path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        eprintln!("Failed to remove orphan blob {hash} at {}: {err}", path.display());
                    }
                }
            }
            Ok(())
        });
        if let Err(err) = result {
            eprintln!("Failed to clean up orphan blob files: {err}");
        }
    }
}

/// Keys of `meta` rows that belong to one session have the form `<prefix>:<session id>`.
/// Whoever adds such a key adds its prefix here: deleting a session must leave nothing of it behind.
const SESSION_META_PREFIXES: [&str; 29] = [
    "agy_route",
    "auto_selection",
    "auto_slump_protection",
    "cache_activity",
    "cache_keepalive_baseline_v1",
    "claude_native_model",
    "claude_window",
    "context_ack:agy",
    "context_ack:agy-bridge",
    "context_ack:claude",
    "context_ack:claude-bridge",
    "evidence_read_meter",
    "handoff_picture_plans",
    "job_stop_fence",
    "job_wake_failures",
    "job_wake_paused",
    "ledger_nudge",
    "pending_slump",
    "persistent_quota_rejection",
    "provider_resume:agy",
    "provider_resume:agy-bridge",
    "provider_resume:claude",
    "provider_resume:claude-bridge",
    "run_code_stored",
    "sdk_handoff_picture_active",
    "session_rule",
    "stable_tools",
    "subagent_done_when",
    "subagent_paused",
];

/// Exact keys, not LIKE: a session id may contain `_`, `%` or `:`.
fn delete_session_meta(tx: &Transaction<'_>, session_id: &str) -> Result<(), StoreError> {
    let mut delete = tx.prepare_cached("DELETE FROM meta WHERE key = ?1 || ':' || ?2")?;
    for prefix in SESSION_META_PREFIXES {
        delete.execute([prefix, session_id])?;
    }
    Ok(())
}

/// Seven tables of the first schema were never written by any version: artifact, backend_checkpoint,
/// checkpoint_message, inbox, permission, projection_checkpoint and tool_call. The statements below leave them out.
const BLOB_REFERENCED_SQL: &str = "SELECT EXISTS(
            SELECT 1 FROM attachment WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM event_blob WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM message WHERE body_hash = ?1 OR canonical_bytes_hash = ?1
            UNION ALL
            SELECT 1 FROM checkpoint WHERE context_spec_hash = ?1
            UNION ALL
            SELECT 1 FROM checkpoint_blob WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM file_change WHERE before_blob_hash = ?1 OR after_blob_hash = ?1
            UNION ALL
            SELECT 1 FROM evidence_handle WHERE blob_hash = ?1
            UNION ALL
            SELECT 1 FROM file_workset WHERE current_blob_hash = ?1
        )";

/// The blobs that the rows of a session refer to. ?1 is the session id; every column is a hash or NULL.
const SESSION_BLOBS_SQL: [&str; 8] = [
    "SELECT blob_hash FROM attachment WHERE session_id = ?1",
    "SELECT b.blob_hash FROM event_blob b JOIN event e ON e.event_id = b.event_id WHERE e.stream_id = ?1",
    "SELECT body_hash, canonical_bytes_hash FROM message WHERE session_id = ?1",
    "SELECT context_spec_hash FROM checkpoint WHERE session_id = ?1",
    "SELECT b.blob_hash FROM checkpoint_blob b JOIN checkpoint c ON c.id = b.checkpoint_id WHERE c.session_id = ?1",
    "SELECT before_blob_hash, after_blob_hash FROM file_change
     WHERE source_checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)
        OR prepared_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)
        OR completed_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)",
    "SELECT current_blob_hash FROM file_workset WHERE session_id = ?1",
    "SELECT blob_hash FROM evidence_handle WHERE session_id = ?1",
];

/// Deletes the rows of a session, each before the rows it refers to. ?1 is the session id.
const DELETE_SESSION_SQL: [&str; 26] = [
    // A session refers to two of its checkpoints, and checkpoints refer to each other.
    "UPDATE session SET active_checkpoint_id = NULL, tx_start_checkpoint_id = NULL WHERE id = ?1",
    "UPDATE checkpoint SET basis_checkpoint_id = NULL WHERE session_id = ?1",
    // Meta keys made of run and job ids: they need the rows that are deleted next.
    "DELETE FROM meta WHERE key IN (
        SELECT 'backend_anchor:'||?1||':'||id FROM run WHERE session_id = ?1
        UNION SELECT 'backend_anchor:'||?1||':'||run_id FROM event WHERE stream_id = ?1 AND run_id IS NOT NULL
        UNION SELECT 'team_exact_check:'||id FROM job
            WHERE session_id = ?1 OR parent_run_id IN (SELECT id FROM run WHERE session_id = ?1)
     )",
    "DELETE FROM file_change
     WHERE source_checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)
        OR prepared_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)
        OR completed_gseq IN (SELECT gseq FROM event WHERE stream_id = ?1)",
    "DELETE FROM job WHERE session_id = ?1 OR parent_run_id IN (SELECT id FROM run WHERE session_id = ?1)",
    "DELETE FROM usage WHERE run_id IN (SELECT id FROM run WHERE session_id = ?1)",
    "DELETE FROM job_notification WHERE session_id = ?1",
    // System notices have no producer card that would take them along.
    "DELETE FROM team_fact WHERE recipient = ?1 AND producer IS NULL",
    "DELETE FROM run WHERE session_id = ?1",
    "DELETE FROM checkpoint_blob WHERE checkpoint_id IN (SELECT id FROM checkpoint WHERE session_id = ?1)",
    "DELETE FROM checkpoint WHERE session_id = ?1",
    "DELETE FROM message_alias WHERE session_id = ?1",
    "DELETE FROM message WHERE session_id = ?1",
    "DELETE FROM message_search WHERE session_id = ?1",
    "DELETE FROM ledger_note
     WHERE session_id = ?1 OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
    "DELETE FROM chapter_card
     WHERE session_id = ?1 OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
    "DELETE FROM file_workset WHERE session_id = ?1",
    // No foreign key leads from these three to the session.
    "DELETE FROM evidence_read_log WHERE session_id = ?1",
    "DELETE FROM evidence_handle WHERE session_id = ?1",
    "DELETE FROM permission_always_rule WHERE session_id = ?1",
    "DELETE FROM config_entry
     WHERE (scope = 'session' AND owner_id = ?1)
        OR source_event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
    "DELETE FROM event_blob WHERE event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
    "DELETE FROM session WHERE id = ?1",
    "DELETE FROM event WHERE stream_id = ?1",
    "DELETE FROM event
     WHERE stream_id = 'global' AND type = 'session.listed' AND json_extract(payload_json, '$.session_id') = ?1",
    "DELETE FROM stream WHERE id = ?1",
];

fn session_blobs(tx: &Transaction<'_>, session_id: &str) -> Result<BTreeSet<String>, StoreError> {
    let mut hashes = BTreeSet::new();
    for sql in SESSION_BLOBS_SQL {
        let mut query = tx.prepare(sql)?;
        let columns = query.column_count();
        let mut rows = query.query([session_id])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                hashes.extend(row.get::<_, Option<String>>(column)?.filter(|hash| !hash.is_empty()));
            }
        }
    }
    Ok(hashes)
}

pub(crate) fn is_blob_referenced(tx: &Transaction<'_>, hash: &str) -> Result<bool, StoreError> {
    let mut stmt = tx.prepare_cached(BLOB_REFERENCED_SQL)?;
    Ok(stmt.query_row([hash], |r| r.get(0))?)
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

pub(crate) fn delete_unreferenced_blob_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    hash: String,
    files: &mut Vec<BlobFileToDelete>,
) -> Result<usize, StoreError> {
    if is_blob_referenced(tx, &hash)? {
        return Ok(0);
    }
    let relpath = tx
        .query_row("SELECT relpath FROM blob WHERE hash = ?1 AND storage = 'file'", [&hash], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten();
    let deleted = tx.execute("DELETE FROM blob WHERE hash = ?1", [&hash])?;
    if let Some(relpath) = relpath.filter(|rel| is_safe_blob_relpath(rel)) {
        files.push(BlobFileToDelete { hash, path: root_dir.join(relpath) });
    }
    Ok(deleted)
}

/// Refuses a session that is missing, is running or has moved past `expected_seq`. Returns its current seq.
fn check_deletable(tx: &Transaction<'_>, session_id: &str, expected_seq: Option<u64>) -> Result<u64, StoreError> {
    if session_id.is_empty() || session_id == "global" {
        return Err(StoreError::InvalidArgument("invalid session_id for delete".into()));
    }
    let not_found = || StoreError::NotFound { entity: "session", id: session_id.to_owned() };
    let state: String = tx
        .query_row("SELECT state FROM session WHERE id = ?1 AND state <> 'deleted'", [session_id], |r| r.get(0))
        .optional()?
        .ok_or_else(not_found)?;
    let has_active_run: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM run
                       WHERE session_id = ?1 AND state IN ('starting', 'running', 'gated', 'stopping'))",
        [session_id],
        |r| r.get(0),
    )?;
    if state == "running" || has_active_run {
        return Err(StoreError::SessionBusy { session_id: session_id.to_owned() });
    }
    let actual_seq = tx
        .query_row("SELECT last_seq FROM stream WHERE id = ?1", [session_id], |r| r.get::<_, i64>(0))
        .optional()?
        .ok_or_else(not_found)?
        .max(0) as u64;
    match expected_seq {
        Some(expected_seq) if expected_seq != actual_seq => {
            Err(StoreError::RevisionConflict { stream_id: session_id.to_owned(), expected_seq, actual_seq })
        }
        _ => Ok(actual_seq),
    }
}

/// Deletes a session with its descendants and all their rows in the transaction of the caller.
/// Pass the returned files to `Store::cleanup_deleted_session_files` after the commit.
pub fn delete_session_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    session_id: &str,
    expected_seq: Option<u64>,
) -> Result<DeleteSessionResult, StoreError> {
    let mut result = DeleteSessionResult {
        prior_seq: check_deletable(tx, session_id, expected_seq)?,
        deleted_blobs: 0,
        files_to_delete: DeletedSessionFiles::default(),
        deleted_children: Vec::new(),
    };
    let children = {
        let mut query = tx.prepare("SELECT id FROM session WHERE parent_session_id = ?1")?;
        let rows = query.query_map([session_id], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for child in children {
        let below = delete_session_in_tx(tx, root_dir, &child, None)?;
        result.deleted_children.push(child);
        result.deleted_children.extend(below.deleted_children);
        result.deleted_blobs += below.deleted_blobs;
        result.files_to_delete.blobs.extend(below.files_to_delete.blobs);
        result.files_to_delete.attachment_dirs.extend(below.files_to_delete.attachment_dirs);
    }

    let blobs = session_blobs(tx, session_id)?;
    for sql in DELETE_SESSION_SQL {
        tx.execute(sql, [session_id])?;
    }
    delete_session_meta(tx, session_id)?;

    let attachments = blake3::hash(session_id.as_bytes()).to_hex();
    result.files_to_delete.attachment_dirs.push(root_dir.join("attachments").join(attachments.as_str()));
    for hash in blobs {
        result.deleted_blobs += delete_unreferenced_blob_in_tx(tx, root_dir, hash, &mut result.files_to_delete.blobs)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_and_message_projection_seek_by_hash_and_message_id() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::migrate::apply_migrations(&mut db).unwrap();
        let plan = |sql: &str| {
            db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(["probe"], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n")
        };
        let refs = plan(BLOB_REFERENCED_SQL);
        assert!(!refs.lines().any(|s| s.starts_with("SCAN ") && s != "SCAN CONSTANT ROW"), "{refs}");
        for kind in ["message.part", "input.enqueued"] {
            let query = plan(&format!("SELECT payload_json FROM event WHERE stream_id='s' AND type='{kind}' AND json_extract(payload_json,'$.message_id')=?1 ORDER BY seq"));
            assert!(
                query.contains("event_project_message") && query.contains("<expr>=?") && !query.contains("TEMP B-TREE"),
                "{query}"
            );
        }
    }
}

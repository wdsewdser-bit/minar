//! 会话级联硬删除与孤儿数据/共享 Blob 引用清理。
//! Transactional hard-delete of a session and all dependent records,
//! garbage-collecting unreferenced blobs without removing blobs shared by other sessions.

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
const SESSION_META_PREFIXES: [&str; 23] = [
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
    "job_stop_fence",
    "job_wake_paused",
    "ledger_nudge",
    "pending_slump",
    "persistent_quota_rejection",
    "provider_resume:agy",
    "provider_resume:agy-bridge",
    "provider_resume:claude",
    "provider_resume:claude-bridge",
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

const BLOB_REFERENCED_SQL: &str = "SELECT EXISTS(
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
        )";

pub(crate) fn is_blob_referenced(tx: &Transaction<'_>, hash: &str) -> Result<bool, StoreError> {
    let mut stmt = tx.prepare_cached(BLOB_REFERENCED_SQL)?;
    Ok(stmt.query_row([hash], |r| r.get(0))?)
}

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

/// Delete a session and all of its dependent records inside a single SQLite write transaction.
///
/// Rejects active/running sessions with `StoreError::SessionBusy` and enforces optional
/// `expected_seq` CAS against `stream.last_seq`.
/// Pass the returned files to `Store::cleanup_deleted_session_files` after commit.
pub fn delete_session_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    session_id: &str,
    expected_seq: Option<u64>,
) -> Result<DeleteSessionResult, StoreError> {
    if session_id.is_empty() || session_id == "global" {
        return Err(StoreError::InvalidArgument("invalid session_id for delete".into()));
    }

    let state: Option<String> =
        tx.query_row("SELECT state FROM session WHERE id = ?1", [session_id], |r| r.get(0)).optional()?;
    let Some(state) = state else {
        return Err(StoreError::NotFound { entity: "session", id: session_id.to_owned() });
    };
    if state == "deleted" {
        return Err(StoreError::NotFound { entity: "session", id: session_id.to_owned() });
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
        return Err(StoreError::SessionBusy { session_id: session_id.to_owned() });
    }

    let actual_seq: i64 = tx
        .query_row("SELECT last_seq FROM stream WHERE id = ?1", [session_id], |r| r.get(0))
        .optional()?
        .ok_or_else(|| StoreError::NotFound { entity: "session", id: session_id.to_owned() })?;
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
    let mut files_to_delete = DeletedSessionFiles::default();
    for child in children {
        let deleted = delete_session_in_tx(tx, root_dir, &child, None)?;
        deleted_children.push(child);
        deleted_children.extend(deleted.deleted_children);
        deleted_blobs += deleted.deleted_blobs;
        files_to_delete.blobs.extend(deleted.files_to_delete.blobs);
        files_to_delete.attachment_dirs.extend(deleted.files_to_delete.attachment_dirs);
    }

    // 1. Collect candidate blob hashes before deleting rows.
    let mut candidate_blobs = BTreeSet::new();
    collect_hashes(tx, "SELECT blob_hash FROM attachment WHERE session_id=?1", session_id, &mut candidate_blobs)?;
    let attachment_dir = root_dir.join("attachments").join(blake3::hash(session_id.as_bytes()).to_hex().as_str());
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
    collect_hashes(tx, "SELECT content_hash FROM inbox WHERE session_id = ?1", session_id, &mut candidate_blobs)?;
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
    tx.execute("UPDATE checkpoint SET basis_checkpoint_id = NULL WHERE session_id = ?1", [session_id])?;

    // 3. Delete dependent records from leaves up to session, event, and stream.
    // Use exact run ownership, not LIKE (session ids may include _, % or :).
    tx.execute(
        "DELETE FROM meta WHERE key IN (
            SELECT 'backend_anchor:'||?1||':'||id FROM run WHERE session_id=?1
            UNION SELECT 'backend_anchor:'||?1||':'||run_id FROM event
               WHERE stream_id=?1 AND run_id IS NOT NULL
            UNION SELECT 'team_exact_check:'||id FROM job WHERE session_id=?1
               OR parent_run_id IN (SELECT id FROM run WHERE session_id=?1)
         )",
        [session_id],
    )?;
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
    tx.execute("DELETE FROM usage WHERE run_id IN (SELECT id FROM run WHERE session_id = ?1)", [session_id])?;
    tx.execute("DELETE FROM job_notification WHERE session_id = ?1", [session_id])?;
    // System notices have no producer-card cascade.
    tx.execute("DELETE FROM team_fact WHERE recipient=?1 AND producer IS NULL", [session_id])?;
    tx.execute("DELETE FROM inbox WHERE session_id = ?1", [session_id])?;
    tx.execute("DELETE FROM tool_call WHERE run_id IN (SELECT id FROM run WHERE session_id = ?1)", [session_id])?;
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
    tx.execute("DELETE FROM projection_checkpoint WHERE stream_id = ?1", [session_id])?;
    tx.execute(
        "DELETE FROM event_blob
         WHERE event_id IN (SELECT event_id FROM event WHERE stream_id = ?1)",
        [session_id],
    )?;

    delete_session_meta(tx, session_id)?;
    // Not tied to the session by a foreign key either.
    tx.execute("DELETE FROM permission_always_rule WHERE session_id = ?1", [session_id])?;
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
    files_to_delete.attachment_dirs.push(attachment_dir);
    for hash in candidate_blobs {
        deleted_blobs += delete_unreferenced_blob_in_tx(tx, root_dir, hash, &mut files_to_delete.blobs)?;
    }

    Ok(DeleteSessionResult { prior_seq: actual_seq_u64, deleted_blobs, files_to_delete, deleted_children })
}

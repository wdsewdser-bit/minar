//! The life of a file change: prepared before the write, then applied, uncertain or aborted.

use harness_types::{clock, BlobRef, CallId, ChangeId, CheckpointId, EventId, JobId, RunId, SessionId, WorkspaceId};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::blobs::{commit_staged_blob_in_tx, stage_blob_outside_tx, stage_blob_with_ref_outside_tx};
use crate::cached_sql::CachedSql;
use crate::writer::Store;
use crate::StoreError;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordFileChangeRequest {
    pub change_id: ChangeId,
    pub workspace_id: WorkspaceId,
    pub session_id: SessionId,
    pub call_id: Option<CallId>,
    pub source_checkpoint_id: Option<CheckpointId>,
    pub path_display: String,
    pub path_key: String,
    pub operation: String,
    pub before_bytes: Option<Vec<u8>>,
    pub after_bytes: Option<Vec<u8>>,
    pub unified_diff: String,
    pub phase: String,
    pub event_id: EventId,
    pub at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletePreparedFileChangeRequest {
    pub change_id: ChangeId,
    pub session_id: SessionId,
    pub after_bytes: Option<Vec<u8>>,
    pub unified_diff: String,
    pub event_id: EventId,
    pub at_ms: i64,
}

impl Store {
    pub fn record_file_change(&self, req: RecordFileChangeRequest) -> Result<u64, StoreError> {
        self.record_file_change_with_origin(req, None)
    }

    /// Record the prospective bridge owner in the same transaction as the pre-write row.
    /// It may never become a durable job if the execution finishes in the foreground.
    pub fn record_file_change_with_origin(
        &self,
        req: RecordFileChangeRequest,
        origin: Option<(JobId, RunId)>,
    ) -> Result<u64, StoreError> {
        validate_file_change_params(&req)?;
        let normalized_path_key = normalize_workspace_path_key(&req.path_key)?;
        self.ensure_writable()?;

        let mut stage_budget = self.disk_budget();
        let staged_before = match req.before_bytes.as_deref() {
            Some(bytes) => {
                let staged = stage_blob_outside_tx(self.root_dir(), bytes, "application/octet-stream", stage_budget)?;
                if staged.staged_new_file() {
                    if let Some(sim) = stage_budget.simulated_free_bytes.as_mut() {
                        *sim = sim.saturating_sub(bytes.len() as u64);
                    }
                }
                Some(staged)
            }
            None => None,
        };
        let (after_same_as_before, staged_after) = match req.after_bytes.as_deref() {
            Some(bytes) => {
                let after_ref = BlobRef::from_bytes(bytes, "application/octet-stream");
                if staged_before.as_ref().is_some_and(|b| b.blob_ref().blake3 == after_ref.blake3) {
                    (true, None)
                } else {
                    let staged = stage_blob_with_ref_outside_tx(self.root_dir(), bytes, after_ref, stage_budget)?;
                    (false, Some(staged))
                }
            }
            None => (false, None),
        };
        let RecordFileChangeRequest {
            change_id,
            workspace_id,
            session_id,
            call_id,
            source_checkpoint_id,
            path_display,
            operation,
            unified_diff,
            phase,
            event_id,
            at_ms,
            ..
        } = req;

        self.write_with_config(move |tx, cfg, created| {
            let session_ws: Option<String> = tx
                .query_row_cached(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    params![session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(session_ws) = session_ws else {
                return Err(StoreError::NotFound { entity: "session", id: session_id.to_string() });
            };
            if session_ws != workspace_id.as_str() {
                return Err(StoreError::InvalidArgument(format!(
                    "session {} belongs to workspace {}, not {}",
                    session_id, session_ws, workspace_id
                )));
            }

            let current_seq: i64 = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let (before_exists, before_blob_hash, before_blake3) = match staged_before {
                Some(staged) => {
                    let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let (after_exists, after_blob_hash, after_blake3) = if after_same_as_before {
                (1i64, before_blob_hash.clone(), before_blake3.clone())
            } else {
                match staged_after {
                    Some(staged) => {
                        let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                        (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                    }
                    None => (0i64, None, None),
                }
            };

            let next_seq = current_seq + 1;
            tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;

            let mut fc_payload = serde_json::json!({
                "change_id": change_id.as_str(),
                "workspace_id": workspace_id.as_str(),
                "path_key": &normalized_path_key,
                "phase": phase.as_str(),
                "before_blake3": &before_blake3,
                "after_blake3": &after_blake3,
                "call_id": call_id.as_ref().map(|c| c.as_str()),
            });
            let metadata = if let Some((job, run)) = origin {
                fc_payload["bridge_job_id"] = serde_json::json!(job);
                fc_payload["origin_run_id"] = serde_json::json!(run);
                serde_json::json!({"bridge_job_id":job,"origin_run_id":run}).to_string()
            } else {
                "{}".to_owned()
            };
            let fc_payload = fc_payload.to_string();
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                params![event_id.as_str(), session_id.as_str(), next_seq, at_ms, fc_payload],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            let completed_gseq: Option<i64> = match phase.as_str() {
                "applied" | "restored" => Some(gseq as i64),
                _ => None,
            };

            tx.execute_cached(
                "INSERT INTO file_change (
                    id, workspace_id, call_id, source_checkpoint_id, path_display, path_key,
                    operation, before_exists, before_blob_hash, before_blake3,
                    after_exists, after_blob_hash, after_blake3,
                    unified_diff, metadata_json, phase, prepared_gseq, completed_gseq
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                params![
                    change_id.as_str(),
                    workspace_id.as_str(),
                    call_id.as_ref().map(|v| v.as_str()),
                    source_checkpoint_id.as_ref().map(|v| v.as_str()),
                    path_display,
                    normalized_path_key,
                    operation,
                    before_exists,
                    before_blob_hash,
                    before_blake3,
                    after_exists,
                    after_blob_hash,
                    after_blake3,
                    unified_diff,
                    metadata,
                    phase,
                    gseq as i64,
                    completed_gseq,
                ],
            )?;

            if phase == "applied" {
                crate::team::notice_applied_change(
                    tx,
                    session_id.as_str(),
                    &normalized_path_key,
                    before_blake3.as_deref(),
                    after_blake3.as_deref(),
                )?;
            }

            Ok(gseq)
        })
    }

    /// Commit mixed syntax outcomes in one transaction, not one per file.
    pub fn update_file_change_preflight_results(&self, updates: Vec<(ChangeId, String)>) -> Result<usize, StoreError> {
        if updates.is_empty() {
            return Ok(0);
        }
        self.write_with(move |tx, _| {
            let mut updated = 0usize;
            let mut stmt = tx.prepare_cached("UPDATE file_change SET preflight_status = ?1 WHERE id = ?2")?;
            for (id, status) in &updates {
                if !matches!(status.as_str(), "passed" | "failed" | "skipped" | "not_run") {
                    return Err(StoreError::InvalidArgument(format!("invalid preflight_status: {status}")));
                }
                updated += stmt.execute(params![status, id.as_str()])?;
            }
            Ok(updated)
        })
    }

    pub fn complete_prepared_file_change(&self, req: CompletePreparedFileChangeRequest) -> Result<u64, StoreError> {
        if req.change_id.as_str().trim().is_empty()
            || req.session_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "change_id, session_id, and event_id must not be empty".to_owned(),
            ));
        }

        self.ensure_writable()?;
        let after_has = req.after_bytes.is_some();
        let staged_after = match req.after_bytes.as_deref() {
            Some(bytes) => {
                Some(stage_blob_outside_tx(self.root_dir(), bytes, "application/octet-stream", self.disk_budget())?)
            }
            None => None,
        };
        let CompletePreparedFileChangeRequest { change_id, session_id, unified_diff, event_id, at_ms, .. } = req;

        self.write_with_config(move |tx, cfg, created| {
            let existing: Option<(String, String, String, String, Option<String>, Option<String>)> = tx
                .query_row_cached(
                    "SELECT workspace_id, path_key, operation, phase, before_blake3, call_id
                     FROM file_change WHERE id = ?1",
                    params![change_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
                )
                .optional()?;
            let Some((fc_ws, fc_path_key, operation, phase, fc_before_blake3, fc_call_id)) = existing else {
                return Err(StoreError::NotFound { entity: "file_change", id: change_id.to_string() });
            };
            if phase != "prepared" {
                return Err(StoreError::InvalidArgument(format!(
                    "file_change {} is in phase '{}', expected 'prepared'",
                    change_id, phase
                )));
            }

            let session_ws: Option<String> = tx
                .query_row_cached(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    params![session_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(session_ws) = session_ws else {
                return Err(StoreError::NotFound { entity: "session", id: session_id.to_string() });
            };
            if session_ws != fc_ws {
                return Err(StoreError::InvalidArgument(format!(
                    "session {} belongs to workspace {}, not {}",
                    session_id, session_ws, fc_ws
                )));
            }

            match (operation.as_str(), after_has) {
                ("create" | "replace", true) | ("delete", false) => {}
                _ => {
                    return Err(StoreError::InvalidArgument(format!(
                        "invalid after_bytes presence ({after_has}) for applied operation {operation}"
                    )));
                }
            }

            let current_seq: i64 = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let (after_exists, after_blob_hash, after_blake3) = match staged_after {
                Some(staged) => {
                    let blob = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, at_ms, created)?;
                    (1i64, Some(blob.blake3.clone()), Some(blob.blake3))
                }
                None => (0i64, None, None),
            };

            let next_seq = current_seq + 1;
            tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;
            let applied_payload = serde_json::json!({
                "change_id": change_id.as_str(),
                "workspace_id": &fc_ws,
                "path_key": &fc_path_key,
                "phase": "applied",
                "before_blake3": &fc_before_blake3,
                "after_blake3": &after_blake3,
                "call_id": &fc_call_id,
            })
            .to_string();
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                params![event_id.as_str(), session_id.as_str(), next_seq, at_ms, applied_payload],
            )?;
            let gseq = tx.last_insert_rowid() as u64;

            tx.execute_cached(
                "UPDATE file_change
                 SET after_exists = ?1,
                     after_blob_hash = ?2,
                     after_blake3 = ?3,
                     unified_diff = ?4,
                     phase = 'applied',
                     completed_gseq = ?5,
                     attributed_gseq = ?5
                 WHERE id = ?6 AND phase = 'prepared'",
                params![after_exists, after_blob_hash, after_blake3, unified_diff, gseq as i64, change_id.as_str(),],
            )?;
            crate::team::notice_applied_change(
                tx,
                session_id.as_str(),
                &fc_path_key,
                fc_before_blake3.as_deref(),
                after_blake3.as_deref(),
            )?;
            Ok(gseq)
        })
    }

    pub fn mark_prepared_file_change_uncertain(
        &self,
        change_id: &ChangeId,
        session_id: &SessionId,
        event_id: &EventId,
        at_ms: i64,
    ) -> Result<bool, StoreError> {
        let change_str = change_id.as_str().to_owned();
        let sess_str = session_id.as_str().to_owned();
        let ev_str = event_id.as_str().to_owned();
        self.write_with(move |tx, _| {
            let meta: Option<(String, String, Option<String>, Option<String>)> = tx
                .query_row_cached(
                    "SELECT workspace_id, path_key, before_blake3, call_id
                     FROM file_change WHERE id = ?1 AND phase = 'prepared'",
                    params![change_str],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((fc_ws, fc_path_key, fc_before_blake3, fc_call_id)) = meta else {
                return Ok(false);
            };
            let changed = tx.execute_cached(
                "UPDATE file_change SET phase = 'uncertain' WHERE id = ?1 AND phase = 'prepared'",
                params![change_str],
            )?;
            if changed == 0 {
                return Ok(false);
            }
            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![sess_str], |row| row.get(0))
                .optional()?;
            if let Some(seq) = current_seq {
                let next_seq = seq + 1;
                tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, sess_str])?;
                let unc_payload = serde_json::json!({
                    "change_id": &change_str,
                    "workspace_id": fc_ws,
                    "path_key": fc_path_key,
                    "phase": "uncertain",
                    "before_blake3": fc_before_blake3,
                    "call_id": fc_call_id,
                })
                .to_string();
                tx.execute_cached(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms, payload_json
                     ) VALUES (?1, ?2, ?3, 'file.change', 1, ?4, ?5)",
                    params![ev_str, sess_str, next_seq, at_ms, unc_payload],
                )?;
            }
            Ok(true)
        })
    }

    /// 删除尚处于 'prepared' 阶段的 file_change 行，并在同一事务内往原会话事件流追加一条配对的
    /// 'file.change.aborted' 终止事件，以遵循 SPEC 1.4 仅追加事件日志契约并保持 seq 连续性。
    pub fn delete_prepared_file_change(&self, change_id: &ChangeId) -> Result<bool, StoreError> {
        let id = change_id.as_str().to_owned();
        let (deleted, blob_files) = self.write_with(move |tx, root| {
            let prep_row: Option<(
                String,
                String,
                Option<String>,
                Option<String>,
                i64,
                String,
                Option<String>,
                Option<String>,
            )> = tx
                .query_row_cached(
                    "SELECT fc.workspace_id, fc.path_key, fc.before_blake3, fc.call_id,
                            fc.prepared_gseq, e.stream_id,
                            fc.before_blob_hash, fc.after_blob_hash
                     FROM file_change fc
                     JOIN event e ON e.gseq = fc.prepared_gseq
                     WHERE fc.id = ?1 AND fc.phase = 'prepared'",
                    params![id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                fc_ws,
                fc_path_key,
                fc_before_blake3,
                fc_call_id,
                prepared_gseq,
                stream_id,
                fc_before_blob_hash,
                fc_after_blob_hash,
            )) = prep_row
            else {
                return Ok((false, Vec::new()));
            };
            let deleted =
                tx.execute_cached("DELETE FROM file_change WHERE id = ?1 AND phase = 'prepared'", params![id])?;
            if deleted == 0 {
                return Ok((false, Vec::new()));
            }
            // The deleted row was the only durable reference to its snapshot blobs; nothing
            // else (session deletion included) can find them once it is gone.
            let mut blob_files = Vec::new();
            for hash in fc_before_blob_hash.into_iter().chain(fc_after_blob_hash) {
                crate::session_cleanup::delete_unreferenced_blob_in_tx(tx, root, hash, &mut blob_files)?;
            }
            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![stream_id], |row| row.get(0))
                .optional()?;
            if let Some(seq) = current_seq {
                let next_seq = seq + 1;
                tx.execute_cached("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, stream_id])?;
                let now_ms = clock::now_ms();
                let ev_id = format!("ev-fc-abort-{id}-{next_seq}");
                let payload_str = serde_json::json!({
                    "change_id": id,
                    "workspace_id": fc_ws,
                    "path_key": fc_path_key,
                    "phase": "aborted",
                    "prior_phase": "prepared",
                    "prepared_gseq": prepared_gseq,
                    "before_blake3": fc_before_blake3,
                    "call_id": fc_call_id,
                    "aborted": true,
                    "reason": "prepared_aborted",
                })
                .to_string();
                tx.execute_cached(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms, payload_json
                     ) VALUES (?1, ?2, ?3, 'file.change.aborted', 1, ?4, ?5)",
                    params![ev_id, stream_id, next_seq, now_ms, payload_str],
                )?;
            }
            Ok((true, blob_files))
        })?;
        self.remove_unreferenced_blob_files(blob_files);
        Ok(deleted)
    }

    pub fn get_file_change_status(&self, change_id: &ChangeId) -> Result<Option<(String, String)>, StoreError> {
        self.read_with(|conn| {
            conn.query_row(
                "SELECT phase, preflight_status FROM file_change WHERE id = ?1",
                params![change_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)
        })
    }

    pub fn count_file_changes_in_phase(&self, workspace_id: &WorkspaceId, phase: &str) -> Result<usize, StoreError> {
        self.read_with(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM file_change WHERE workspace_id = ?1 AND phase = ?2",
                params![workspace_id.as_str(), phase],
                |row| row.get(0),
            )?;
            Ok(count as usize)
        })
    }
}

fn validate_file_change_params(req: &RecordFileChangeRequest) -> Result<(), StoreError> {
    if req.change_id.as_str().trim().is_empty()
        || req.workspace_id.as_str().trim().is_empty()
        || req.session_id.as_str().trim().is_empty()
        || req.path_display.trim().is_empty()
        || req.path_key.trim().is_empty()
        || req.event_id.as_str().trim().is_empty()
    {
        return Err(StoreError::InvalidArgument("file_change identifiers and paths must not be empty".to_owned()));
    }
    let before_exists = req.before_bytes.is_some();
    let after_exists = req.after_bytes.is_some();
    match (req.phase.as_str(), req.operation.as_str()) {
        ("prepared" | "uncertain", "create") if !before_exists && !after_exists => Ok(()),
        ("prepared" | "uncertain", "replace" | "delete") if before_exists && !after_exists => {
            Ok(())
        }
        ("applied", "create") if !before_exists && after_exists => Ok(()),
        ("applied", "replace") if before_exists && after_exists => Ok(()),
        ("applied", "delete") if before_exists && !after_exists => Ok(()),
        ("restored", "create") if !before_exists && after_exists => Ok(()),
        ("restored", "replace") if after_exists => Ok(()),
        ("restored", "delete") if before_exists && !after_exists => Ok(()),
        ("prepared" | "uncertain" | "applied" | "restored", "create" | "replace" | "delete") => {
            Err(StoreError::InvalidArgument(format!(
                "invalid file_change before/after combination for phase={} operation={}: before_exists={}, after_exists={}",
                req.phase, req.operation, before_exists, after_exists
            )))
        }
        ("prepared" | "uncertain" | "applied" | "restored", other) => Err(
            StoreError::InvalidArgument(format!("invalid file_change operation: {other}")),
        ),
        (other, _) => Err(StoreError::InvalidArgument(format!(
            "invalid file_change phase: {other}"
        ))),
    }
}

pub(crate) fn normalize_workspace_path_key(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidArgument("workspace path_key must not be empty".to_owned()));
    }
    let mut s = trimmed.replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    if cfg!(windows) {
        s = s.to_ascii_lowercase();
    }
    Ok(s)
}

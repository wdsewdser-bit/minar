//! The life of a file change: prepared before the write, then applied, uncertain or aborted.

use std::path::{Path, PathBuf};

use harness_types::{clock, BlobRef, CallId, ChangeId, CheckpointId, EventId, JobId, RunId, SessionId, WorkspaceId};
use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::blobs::{commit_staged_blob_in_tx, stage_blob_outside_tx, stage_blob_with_ref_outside_tx, StagedBlob};
use crate::cached_sql::CachedSql;
use crate::event_log::{append_in_tx, AppendedEvent, NewEvent};
use crate::session_cleanup::delete_unreferenced_blob_in_tx;
use crate::team::notice_applied_change;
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

const SNAPSHOT_TYPE: &str = "application/octet-stream";

/// Both sides of a change, written to disk but not yet part of the store.
struct StagedSnapshots {
    before: Option<StagedBlob>,
    after: Option<StagedBlob>,
    /// Both sides have the same content, which is staged as `before`.
    unchanged: bool,
}

impl StagedSnapshots {
    /// Returns the hashes of both sides.
    fn commit(
        self,
        tx: &Transaction<'_>,
        root: &Path,
        at_ms: i64,
        created: &mut Vec<PathBuf>,
    ) -> Result<(Option<String>, Option<String>), StoreError> {
        let mut commit = |staged: Option<StagedBlob>| -> Result<Option<String>, StoreError> {
            staged.map(|blob| Ok(commit_staged_blob_in_tx(tx, root, blob, at_ms, created)?.blake3)).transpose()
        };
        let before = commit(self.before)?;
        let after = if self.unchanged { before.clone() } else { commit(self.after)? };
        Ok((before, after))
    }
}

/// What every event of a file change says about it.
struct Change {
    id: String,
    workspace_id: String,
    path_key: String,
    before_blake3: Option<String>,
    call_id: Option<String>,
}

impl Change {
    fn payload(&self, phase: &str) -> Value {
        json!({
            "change_id": self.id,
            "workspace_id": self.workspace_id,
            "path_key": self.path_key,
            "phase": phase,
            "before_blake3": self.before_blake3,
            "call_id": self.call_id,
        })
    }
}

struct ChangeRow {
    change: Change,
    path_display: String,
    operation: String,
    phase: String,
}

fn load_change(tx: &Transaction<'_>, id: &str) -> Result<Option<ChangeRow>, StoreError> {
    Ok(tx
        .query_row_cached(
            "SELECT workspace_id, path_key, before_blake3, call_id, path_display, operation, phase
             FROM file_change WHERE id = ?1",
            params![id],
            |row| {
                let change = Change {
                    id: id.to_owned(),
                    workspace_id: row.get(0)?,
                    path_key: row.get(1)?,
                    before_blake3: row.get(2)?,
                    call_id: row.get(3)?,
                };
                Ok(ChangeRow { change, path_display: row.get(4)?, operation: row.get(5)?, phase: row.get(6)? })
            },
        )
        .optional()?)
}

/// Lets a client list a change without the tool result, which may be truncated or not replayed:
/// the path as the user spells it (path_key is lower case on Windows) and the size of the edit.
fn describe_applied_change(payload: &mut Value, path_display: &str, unified_diff: &str) {
    // Everything before the first hunk is a file header, not an edit.
    let hunks = || unified_diff.lines().skip_while(|line| !line.starts_with("@@ "));
    payload["path"] = path_display.into();
    payload["lines_added"] = hunks().filter(|line| line.starts_with('+')).count().into();
    payload["lines_removed"] = hunks().filter(|line| line.starts_with('-')).count().into();
}

fn append_change_event(
    tx: &Transaction<'_>,
    session_id: &SessionId,
    event_id: &EventId,
    at_ms: i64,
    payload: &Value,
) -> Result<AppendedEvent, StoreError> {
    append_in_tx(
        tx,
        &NewEvent {
            event_id: event_id.as_str(),
            stream_id: session_id.as_str(),
            kind: "file.change",
            at_ms,
            operation_id: None,
            run_id: None,
            payload,
        },
    )
}

fn check_session_workspace(tx: &Transaction<'_>, session_id: &SessionId, workspace_id: &str) -> Result<(), StoreError> {
    let found: Option<String> = tx
        .query_row_cached("SELECT workspace_id FROM session WHERE id = ?1", params![session_id.as_str()], |row| {
            row.get(0)
        })
        .optional()?;
    match found {
        Some(found) if found == workspace_id => Ok(()),
        Some(found) => Err(StoreError::InvalidArgument(format!(
            "session {session_id} belongs to workspace {found}, not {workspace_id}"
        ))),
        None => Err(StoreError::NotFound { entity: "session", id: session_id.to_string() }),
    }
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
        let path_key = normalize_workspace_path_key(&req.path_key)?;
        self.ensure_writable()?;
        let snapshots = self.stage_snapshots(req.before_bytes.as_deref(), req.after_bytes.as_deref())?;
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
            check_session_workspace(tx, &session_id, workspace_id.as_str())?;
            let (before, after) = snapshots.commit(tx, &cfg.root_dir, at_ms, created)?;
            let change = Change {
                id: change_id.0,
                workspace_id: workspace_id.0,
                path_key,
                before_blake3: before,
                call_id: call_id.map(|id| id.0),
            };
            let mut payload = change.payload(&phase);
            payload["after_blake3"] = json!(after);
            if phase == "applied" {
                describe_applied_change(&mut payload, &path_display, &unified_diff);
            }
            let metadata = match origin {
                Some((job, run)) => {
                    payload["bridge_job_id"] = json!(job);
                    payload["origin_run_id"] = json!(run);
                    json!({"bridge_job_id": job, "origin_run_id": run})
                }
                None => json!({}),
            };
            let gseq = append_change_event(tx, &session_id, &event_id, at_ms, &payload)?.gseq;
            let completed_gseq = matches!(phase.as_str(), "applied" | "restored").then_some(gseq);

            tx.execute_cached(
                "INSERT INTO file_change (
                    id, workspace_id, call_id, source_checkpoint_id, path_display, path_key,
                    operation, before_exists, before_blob_hash, before_blake3,
                    after_exists, after_blob_hash, after_blake3,
                    unified_diff, metadata_json, phase, prepared_gseq, completed_gseq
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    change.id,
                    change.workspace_id,
                    change.call_id,
                    source_checkpoint_id.as_ref().map(|v| v.as_str()),
                    path_display,
                    change.path_key,
                    operation,
                    change.before_blake3.is_some(),
                    change.before_blake3,
                    after.is_some(),
                    after,
                    unified_diff,
                    metadata.to_string(),
                    phase,
                    gseq,
                    completed_gseq,
                ],
            )?;
            if phase == "applied" {
                notice_applied_change(
                    tx,
                    session_id.as_str(),
                    &change.path_key,
                    change.before_blake3.as_deref(),
                    after.as_deref(),
                )?;
            }
            Ok(gseq)
        })
    }

    /// Writes both sides of a change to disk before the transaction that records them.
    fn stage_snapshots(&self, before: Option<&[u8]>, after: Option<&[u8]>) -> Result<StagedSnapshots, StoreError> {
        let mut budget = self.disk_budget();
        let before = match before {
            Some(bytes) => {
                let staged = stage_blob_outside_tx(self.root_dir(), bytes, SNAPSHOT_TYPE, budget)?;
                if let (true, Some(free)) = (staged.staged_new_file(), budget.simulated_free_bytes.as_mut()) {
                    *free = free.saturating_sub(bytes.len() as u64);
                }
                Some(staged)
            }
            None => None,
        };
        let Some(bytes) = after else { return Ok(StagedSnapshots { before, after: None, unchanged: false }) };
        let blob = BlobRef::from_bytes(bytes, SNAPSHOT_TYPE);
        if before.as_ref().is_some_and(|staged| staged.blob_ref().blake3 == blob.blake3) {
            return Ok(StagedSnapshots { before, after: None, unchanged: true });
        }
        let after = Some(stage_blob_with_ref_outside_tx(self.root_dir(), bytes, blob, budget)?);
        Ok(StagedSnapshots { before, after, unchanged: false })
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
        let snapshots = self.stage_snapshots(None, req.after_bytes.as_deref())?;
        let CompletePreparedFileChangeRequest { change_id, session_id, unified_diff, event_id, at_ms, .. } = req;

        self.write_with_config(move |tx, cfg, created| {
            let Some(row) = load_change(tx, change_id.as_str())? else {
                return Err(StoreError::NotFound { entity: "file_change", id: change_id.0 });
            };
            if row.phase != "prepared" {
                return Err(StoreError::InvalidArgument(format!(
                    "file_change {} is in phase '{}', expected 'prepared'",
                    change_id, row.phase
                )));
            }
            check_session_workspace(tx, &session_id, &row.change.workspace_id)?;
            let after_exists = snapshots.after.is_some();
            if !matches!((row.operation.as_str(), after_exists), ("create" | "replace", true) | ("delete", false)) {
                return Err(StoreError::InvalidArgument(format!(
                    "invalid after_bytes presence ({after_exists}) for applied operation {}",
                    row.operation
                )));
            }

            let (_, after) = snapshots.commit(tx, &cfg.root_dir, at_ms, created)?;
            let mut payload = row.change.payload("applied");
            payload["after_blake3"] = json!(after);
            describe_applied_change(&mut payload, &row.path_display, &unified_diff);
            let gseq = append_change_event(tx, &session_id, &event_id, at_ms, &payload)?.gseq;
            tx.execute_cached(
                "UPDATE file_change
                 SET after_exists = ?1, after_blob_hash = ?2, after_blake3 = ?2, unified_diff = ?3,
                     phase = 'applied', completed_gseq = ?4, attributed_gseq = ?4
                 WHERE id = ?5",
                params![after_exists, after, unified_diff, gseq, row.change.id],
            )?;
            notice_applied_change(
                tx,
                session_id.as_str(),
                &row.change.path_key,
                row.change.before_blake3.as_deref(),
                after.as_deref(),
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
        let (change_id, session_id, event_id) = (change_id.clone(), session_id.clone(), event_id.clone());
        self.write_with(move |tx, _| {
            let Some(row) = load_change(tx, change_id.as_str())?.filter(|row| row.phase == "prepared") else {
                return Ok(false);
            };
            tx.execute_cached("UPDATE file_change SET phase = 'uncertain' WHERE id = ?1", params![change_id.as_str()])?;
            match append_change_event(tx, &session_id, &event_id, at_ms, &row.change.payload("uncertain")) {
                // The mark counts even if the session is gone.
                Ok(_) | Err(StoreError::NotFound { .. }) => Ok(true),
                Err(error) => Err(error),
            }
        })
    }

    /// Removes a change that was prepared but never written, and appends the `file.change.aborted` event that ends
    /// it. The log is append-only, so the event of the preparation stays.
    pub fn delete_prepared_file_change(&self, change_id: &ChangeId) -> Result<bool, StoreError> {
        let id = change_id.as_str().to_owned();
        let (deleted, blob_files) = self.write_with(move |tx, root| {
            let Some(row) = load_change(tx, &id)?.filter(|row| row.phase == "prepared") else {
                return Ok((false, Vec::new()));
            };
            let prepared: Option<(u64, String)> = tx
                .query_row_cached(
                    "SELECT e.gseq, e.stream_id FROM file_change fc JOIN event e ON e.gseq = fc.prepared_gseq
                     WHERE fc.id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((prepared_gseq, session_id)) = prepared else { return Ok((false, Vec::new())) };
            tx.execute_cached("DELETE FROM file_change WHERE id = ?1", params![id])?;
            // The deleted row was the only durable reference to its snapshot. Nothing else, not even the deletion of
            // the session, can find the blob once it is gone.
            let mut blob_files = Vec::new();
            if let Some(hash) = &row.change.before_blake3 {
                delete_unreferenced_blob_in_tx(tx, root, hash.clone(), &mut blob_files)?;
            }

            let mut payload = row.change.payload("aborted");
            payload["prior_phase"] = json!("prepared");
            payload["prepared_gseq"] = json!(prepared_gseq);
            payload["aborted"] = json!(true);
            payload["reason"] = json!("prepared_aborted");
            append_in_tx(
                tx,
                &NewEvent {
                    event_id: &format!("ev-fc-abort-{id}-{prepared_gseq}"),
                    stream_id: &session_id,
                    kind: "file.change.aborted",
                    at_ms: clock::now_ms(),
                    operation_id: None,
                    run_id: None,
                    payload: &payload,
                },
            )?;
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

//! Edits, writes and deletions of single files, with an entry in the journal for each.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use harness_types::{BlobRef, RejectionCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::ToolGateway;
use crate::files::{atomic_write_bytes_cas, prepare_edit, prepare_write, EditHunk, WriteOptions};
use crate::journal::ChangeOperation;
use crate::preflight::TouchedFile;
use crate::ToolsError;

/// Return payload of h.edit or h.write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMutationResult {
    pub change_id: String,
    pub path: String,
    pub operation: ChangeOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_rev_short: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_blake3: Option<String>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

impl FileMutationResult {
    /// True when the call succeeded but the file bytes did not change (same BLAKE3 before and after).
    pub fn is_unchanged(&self) -> bool {
        self.before_blake3.as_deref() == Some(self.after_blake3.as_str())
    }
}

/// Take the write lease of a workspace. Another job of the session holds it for the moment of one write, so wait for a
/// quarter of a second; a verification holds it for minutes, and then the call is refused.
pub fn write_lease<'a>(lock: &'a Mutex<()>, refused: &str, detail: Value) -> Result<MutexGuard<'a, ()>, ToolsError> {
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            // The lock protects no data that a panic could have left half done.
            Err(TryLockError::Poisoned(guard)) => return Ok(guard.into_inner()),
            Err(TryLockError::WouldBlock) if started.elapsed() < Duration::from_millis(250) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                let message = format!("workspace write lease is held; {refused}");
                return Err(ToolsError::rejected(RejectionCode::WorkspaceLocked, message, detail));
            }
        }
    }
}

/// Content of a refused overwrite, so the model can write it by handle instead of resending it. Memory only.
pub(super) struct KeptWrite {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) content: String,
}

/// Shorter content is cheaper to resend.
const KEPT_WRITE_MIN_BYTES: usize = 1_000;

const KEPT_WRITES_MAX: usize = 8;

impl ToolGateway {
    /// h.edit: two phases (the old bytes go into the journal, then the file is replaced if it is still the same),
    /// with a check of the revision.
    /// h.edit: two-phase write (pre-write BLAKE3 snapshot -> CAS disk write -> mark Applied -> persist) + CAS check.
    pub fn edit(
        &mut self,
        path: &str,
        edits: Vec<EditHunk>,
        expected_rev: &str,
    ) -> Result<FileMutationResult, ToolsError> {
        let lock = self.write_lock();
        let _guard = write_lease(&lock, "cannot apply h.edit", json!({ "path": path }))?;
        let prepared = prepare_edit(&self.workspace_root, path, edits, expected_rev)?;
        self.commit_write(prepared)
    }

    /// h.write: creates or replaces a whole file in the same two phases; an existing file needs its revision or force.
    pub fn write(&mut self, path: &str, content: &str, opts: WriteOptions) -> Result<FileMutationResult, ToolsError> {
        let lock = self.write_lock();
        let _guard = write_lease(&lock, "cannot apply h.write", json!({ "path": path }))?;
        let prepared = prepare_write(&self.workspace_root, path, content, opts)?;
        self.commit_write(prepared)
    }

    /// Keep refused content and return its handle; None when it is short enough to resend.
    pub fn keep_refused_write(&self, path: &str, content: &str) -> Option<String> {
        if content.len() < KEPT_WRITE_MIN_BYTES {
            return None;
        }
        let id = crate::files::compute_blake3(content.as_bytes()).1;
        let mut kept = self.kept_writes.lock().expect("kept writes");
        kept.retain(|w| w.id != id || w.path != path);
        if kept.len() == KEPT_WRITES_MAX {
            kept.pop_front();
        }
        kept.push_back(KeptWrite { id: id.clone(), path: path.to_owned(), content: content.to_owned() });
        Some(id)
    }

    /// Content kept for exactly this path. It stays until pushed out, so a refused retry can use it again.
    pub fn kept_write(&self, path: &str, id: &str) -> Option<String> {
        self.kept_writes
            .lock()
            .expect("kept writes")
            .iter()
            .find(|w| w.id == id && w.path == path)
            .map(|w| w.content.clone())
    }

    pub(super) fn commit_write(
        &mut self,
        prepared: crate::files::PreparedWrite,
    ) -> Result<FileMutationResult, ToolsError> {
        let before_blake3 = prepared.before_blake3.as_deref();
        let entry_idx = self.begin_change(&prepared.wp, prepared.operation, prepared.before_bytes.as_deref())?;
        if let Err(err) = atomic_write_bytes_cas(&prepared.wp.abs, before_blake3, &prepared.after_bytes) {
            return Err(self.fail_change(entry_idx, before_blake3, err));
        }
        let after_blob = BlobRef::from_bytes(&prepared.after_bytes, "application/octet-stream");
        self.journal.mark_applied_in_memory(entry_idx, after_blob, prepared.unified_diff.clone());
        let result = FileMutationResult {
            change_id: self.journal.entries()[entry_idx].change_id.to_string(),
            path: prepared.wp.display,
            operation: prepared.operation,
            before_rev_short: prepared.before_rev_short,
            before_blake3: prepared.before_blake3,
            after_rev_short: prepared.after_rev_short,
            after_blake3: prepared.after_blake3,
            unified_diff: prepared.unified_diff,
        };
        let (before, after) = (prepared.before_bytes.as_deref(), Some(prepared.after_bytes.as_slice()));
        self.finish_change(entry_idx, prepared.wp.abs, result, before, after)
    }

    /// Delete a file (used by apply_patch): same two-phase journal as write, with path lock, symlink guard, and pre-delete CAS check.
    pub(super) fn delete_locked(&mut self, path: &str, expected_rev: &str) -> Result<FileMutationResult, ToolsError> {
        let wp = crate::files::resolve_workspace_path(&self.workspace_root, path)?;
        let meta = std::fs::symlink_metadata(&wp.abs).map_err(|err| {
            if crate::files::is_absent(&err) {
                ToolsError::NotFound { path: wp.display.clone() }
            } else {
                ToolsError::Io(err)
            }
        })?;
        if !meta.is_file() || meta.is_symlink() {
            return Err(ToolsError::rejected(
                RejectionCode::StaleRevision,
                format!("target {} is not a regular file (symlink or reparse point rejected)", wp.display),
                json!({ "path": wp.display, "expected_rev": expected_rev }),
            ));
        }
        let raw = std::fs::read(&wp.abs)?;
        let (full, short) = crate::files::compute_blake3(&raw);
        if expected_rev != short && expected_rev != full {
            return Err(ToolsError::rejected(
                RejectionCode::StaleRevision,
                format!("stale revision on {}: expected {}, actual {}", wp.display, expected_rev, short),
                json!({ "path": wp.display, "expected_rev": expected_rev, "actual_rev_short": short, "actual_blake3": full }),
            ));
        }
        let before_text = crate::text_codec::decode(&raw).map(|(t, _)| t).unwrap_or_default();
        let diff = crate::files::build_unified_diff(&wp.display, &before_text, "");
        let entry_idx = self.begin_change(&wp, ChangeOperation::Delete, Some(&raw))?;
        if let Err(err) = crate::files::atomic_remove_file_cas(&wp.abs, &full) {
            return Err(self.fail_change(entry_idx, Some(&full), err));
        }
        self.journal.mark_deleted_in_memory(entry_idx, diff.clone());
        let result = FileMutationResult {
            change_id: self.journal.entries()[entry_idx].change_id.to_string(),
            path: wp.display,
            operation: ChangeOperation::Delete,
            before_rev_short: Some(short),
            before_blake3: Some(full),
            after_rev_short: String::new(),
            after_blake3: String::new(),
            unified_diff: diff,
        };
        self.finish_change(entry_idx, wp.abs, result, Some(&raw), None)
    }

    /// First phase of a change: the content before it and a row `prepared` are stored before the disk changes. From
    /// here on the change is part of the active batch, so that a failure after the disk write is rolled back as well.
    fn begin_change(
        &mut self,
        wp: &crate::files::WorkspacePath,
        operation: ChangeOperation,
        before: Option<&[u8]>,
    ) -> Result<usize, ToolsError> {
        let (batch_id, origin) = self.active_batch.as_ref().map(|b| (b.batch_id, b.bridge_origin.clone())).unzip();
        let entry_idx = self.journal.prepare_change(batch_id, wp, operation, before, origin.flatten())?;
        if let Some(batch) = self.active_batch.as_mut() {
            batch.entry_indices.push(entry_idx);
        }
        Ok(entry_idx)
    }

    /// Last phase: the disk has the new state, the batch and the store learn about it.
    fn finish_change(
        &mut self,
        entry_idx: usize,
        abs_path: PathBuf,
        result: FileMutationResult,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<FileMutationResult, ToolsError> {
        if let Some(batch) = self.active_batch.as_mut() {
            batch.touched_files.push(TouchedFile {
                path_display: result.path.clone(),
                abs_path,
                operation: result.operation,
            });
            batch.changes.push(result.clone());
        }
        if let Err(err) = self.journal.persist_applied_in_store(entry_idx, before, after, &result.unified_diff) {
            if self.active_batch.is_none() {
                let _ = self.journal.rollback_entries(&[entry_idx]);
            }
            return Err(err);
        }
        Ok(result)
    }

    /// The disk write failed. In most cases the file is certain to be as before: then no trace of the change stays.
    fn fail_change(&mut self, entry_idx: usize, before_blake3: Option<&str>, err: ToolsError) -> ToolsError {
        let entry = &self.journal.entries()[entry_idx];
        let (path, change_id) = (entry.path_display.clone(), entry.change_id.to_string());
        if let ToolsError::Rejection(rejection) = &err {
            if rejection.code == RejectionCode::OperationUncertain {
                self.journal.mark_uncertain(entry_idx);
                return ToolsError::rejected(
                    RejectionCode::OperationUncertain,
                    format!("disk write failed for {path}: {}", rejection.message),
                    json!({
                        "change_id": change_id,
                        "path": path,
                        "before_blake3": before_blake3,
                        "cause": rejection.message,
                    }),
                );
            }
        }
        if let Some(batch) = self.active_batch.as_mut() {
            batch.entry_indices.pop();
        }
        self.journal.abort_prepared_change(entry_idx);
        let ToolsError::Io(cause) = err else { return err };
        let holder = if harness_process::is_held(&cause) { "; another program may have it open" } else { "" };
        ToolsError::Io(std::io::Error::new(cause.kind(), format!("{path} was not changed: {cause}{holder}")))
    }
}

//! Batches: the writes of one script, checked together at its end and undone together if that is asked for.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{JobId, RejectionCode, RunId};
use serde::{Deserialize, Serialize};

use super::write::FileMutationResult;
use super::ToolGateway;
use crate::journal::RollbackReport;
use crate::preflight::{
    run_preflight_gate, FileResults, PreflightDiagnostic, PreflightOutcome, PreflightStatus, TouchedFile,
    DEFAULT_SYNTAX_TOOL_TIMEOUT,
};
use crate::ToolsError;

static BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Batch commit and two-tier preflight configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchOptions {
    /// Whether Rewind-Squash is requested (SPEC 4.4: triggers Tier 2 check by default).
    pub squash_transaction: bool,
    /// Explicit override for Tier 2 execution (follows squash_transaction when None).
    pub run_tier2: Option<bool>,
    /// Tier 1 preflight total timeout budget (default: 10s).
    pub tier1_timeout: Duration,
    /// Tier 2 compiler/checker timeout budget (SPEC 4.4 default: 15s).
    pub tier2_timeout: Duration,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            squash_transaction: false,
            run_tier2: None,
            tier1_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            tier2_timeout: Duration::from_secs(15),
        }
    }
}

impl BatchOptions {
    /// Construct options enabling both Tier 1 and Tier 2.
    pub fn with_two_tier() -> Self {
        Self {
            squash_transaction: true,
            run_tier2: Some(true),
            tier1_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            tier2_timeout: Duration::from_secs(15),
        }
    }
}

/// Batch commit report (SPEC 1.8 & 4.4: writes stay landed on preflight failure; sets squash_allowed = false + diagnostics).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReport {
    pub batch_id: u64,
    pub changes: Vec<FileMutationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<PreflightOutcome>,
    /// Whether Rewind-Squash is allowed (false on preflight failure or readonly tx without squash_transaction=true).
    pub squash_allowed: bool,
    /// Deterministic code: PREFLIGHT_FAILED_NO_SQUASH on preflight error, or READONLY_TX_NO_AUTO_SQUASH on readonly tx.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_code: Option<RejectionCode>,
    /// Preflight error lines attached to the result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PreflightDiagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ActiveBatch {
    pub(super) batch_id: u64,
    options: BatchOptions,
    pub(super) bridge_origin: Option<(JobId, RunId)>,
    pub(super) entry_indices: Vec<usize>,
    pub(super) touched_files: Vec<TouchedFile>,
    pub(super) changes: Vec<FileMutationResult>,
}

/// A keeper fork owns the entire journal. Preserve its indices, not just the
/// successful changes: commit/preflight and rollback must see the original batch.
#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperBatch {
    pub(super) active: ActiveBatch,
    pub(super) entries: Vec<crate::journal::JournalEntry>,
    pub(super) last_verify_result: Option<crate::targeted_verify::VerifyTargetsResult>,
}

impl ToolGateway {
    pub fn begin_batch(&mut self, options: BatchOptions) -> Result<u64, ToolsError> {
        self.begin_batch_with_origin(options, None)
    }

    pub fn begin_batch_with_origin(
        &mut self,
        options: BatchOptions,
        bridge_origin: Option<(JobId, RunId)>,
    ) -> Result<u64, ToolsError> {
        if self.active_batch.is_some() {
            return Err(ToolsError::InvalidArgument("a batch is already active on this ToolGateway".to_owned()));
        }
        let batch_id = BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        self.active_batch = Some(ActiveBatch {
            batch_id,
            options,
            bridge_origin,
            entry_indices: Vec::new(),
            touched_files: Vec::new(),
            changes: Vec::new(),
        });
        Ok(batch_id)
    }

    /// Ends the current batch:
    /// - a batch that only read, without squash_transaction=true:
    ///   READONLY_TX_NO_AUTO_SQUASH and squash_allowed = false;
    /// - a batch with writes runs both checks if enable_silent_preflight is set:
    ///   - Passed, Skipped (time limit) or NotRun: the writes stay, squash_allowed = true;
    ///   - Failed (a real syntax or compiler error): the writes stay as well, the journal keeps the old bytes for an undo;
    ///     the result is PREFLIGHT_FAILED_NO_SQUASH with squash_allowed = false and the lines of the error.
    ///
    /// Commit active batch (SPEC 1.8 & 4.4):
    /// - Readonly batch without squash_transaction=true -> READONLY_TX_NO_AUTO_SQUASH + squash_allowed=false;
    /// - Mutating batch with enable_silent_preflight=true -> runs two-tier preflight:
    ///   - Passed / Skipped (timeout) / NotRun -> writes stay landed, squash_allowed=true;
    ///   - Failed -> writes stay landed (no rollback), snapshots preserved, returns PREFLIGHT_FAILED_NO_SQUASH,
    ///     squash_allowed=false, and diagnostic error lines.
    pub fn commit_batch(&mut self) -> Result<BatchReport, ToolsError> {
        let batch = self
            .active_batch
            .take()
            .ok_or_else(|| ToolsError::InvalidArgument("no active batch to commit".to_owned()))?;

        if batch.touched_files.is_empty() {
            if !batch.options.squash_transaction {
                return Ok(BatchReport {
                    batch_id: batch.batch_id,
                    changes: batch.changes,
                    preflight: None,
                    squash_allowed: false,
                    rejection_code: Some(RejectionCode::ReadonlyTxNoAutoSquash),
                    diagnostics: Vec::new(),
                });
            }
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: None,
                squash_allowed: true,
                rejection_code: None,
                diagnostics: Vec::new(),
            });
        }

        if !self.features.enable_silent_preflight {
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: None,
                squash_allowed: true,
                rejection_code: None,
                diagnostics: Vec::new(),
            });
        }

        let run_tier2 =
            batch.options.run_tier2.unwrap_or(batch.options.squash_transaction || self.features.enable_tier2_preflight);
        let file_results = FileResults::default();
        let for_batch = self.checker.for_batch(Arc::clone(&file_results), self.features.enable_tier2_preflight);
        let outcome = run_preflight_gate(
            for_batch.as_ref().unwrap_or(&self.checker),
            &self.workspace_root,
            &batch.touched_files,
            batch.options.tier1_timeout,
            run_tier2,
            batch.options.tier2_timeout,
        );
        let results = for_batch.map(|_| file_results.lock().expect("preflight files").clone());
        self.journal.set_preflight_results(batch.batch_id, &batch.entry_indices, &outcome, results.as_ref());

        if outcome.status == PreflightStatus::Failed {
            let diagnostics = outcome.diagnostics.clone();
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: Some(outcome),
                squash_allowed: false,
                rejection_code: Some(RejectionCode::PreflightFailedNoSquash),
                diagnostics,
            });
        }

        let squash_allowed = outcome.allow_squash;
        let diagnostics = outcome.diagnostics.clone();
        Ok(BatchReport {
            batch_id: batch.batch_id,
            changes: batch.changes,
            preflight: Some(outcome),
            squash_allowed,
            rejection_code: None,
            diagnostics,
        })
    }

    /// Explicitly roll back all applied changes in the active batch (with RESTORE_EXTERNAL_MODIFIED guard).
    pub fn rollback_batch(&mut self) -> Result<RollbackReport, ToolsError> {
        let batch = self
            .active_batch
            .take()
            .ok_or_else(|| ToolsError::InvalidArgument("no active batch to roll back".to_owned()))?;
        self.journal.rollback_entries(&batch.entry_indices)
    }

    /// Explicitly undo/rewind a previously committed batch using preserved BLAKE3 snapshots (with external-edit guard).
    pub fn rollback_committed_batch(&mut self, batch_id: u64) -> Result<RollbackReport, ToolsError> {
        self.journal.rollback_batch(batch_id)
    }

    /// Caller holds the gateway mutex throughout. Never mix a standalone edit
    /// into the suspended script's journal or commit its pending changes.
    pub fn standalone<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let suspended = self.active_batch.take();
        let result = f(self);
        self.active_batch = suspended;
        result
    }

    pub fn keeper_batch(&self) -> KeeperBatch {
        KeeperBatch {
            active: self.active_batch.clone().expect("active keeper batch"),
            entries: self.journal.entries().to_vec(),
            last_verify_result: self.last_verify_result.clone(),
        }
    }

    pub fn restore_keeper_batch(&mut self, saved: KeeperBatch, origin: (JobId, RunId)) -> Result<(), ToolsError> {
        if self.active_batch.is_some()
            || !self.journal.entries().is_empty()
            || saved.active.bridge_origin.as_ref() != Some(&origin)
            || saved.active.entry_indices.iter().any(|&i| i >= saved.entries.len())
        {
            return Err(ToolsError::InvalidArgument("inconsistent keeper batch".into()));
        }
        BATCH_SEQ.fetch_max(saved.active.batch_id + 1, Ordering::Relaxed);
        self.journal.restore_keeper_entries(saved.entries);
        self.active_batch = Some(saved.active);
        self.last_verify_result = saved.last_verify_result;
        Ok(())
    }

    /// An empty batch can be reconstructed under the same identity after GO.
    pub fn hot_empty_batch(&self) -> Option<u64> {
        self.active_batch
            .as_ref()
            .filter(|b| {
                !b.options.squash_transaction
                    && b.entry_indices.is_empty()
                    && b.touched_files.is_empty()
                    && b.changes.is_empty()
            })
            .map(|b| b.batch_id)
    }

    pub fn restore_hot_empty_batch(&mut self, id: u64, origin: (JobId, RunId)) -> Result<(), ToolsError> {
        let opts = BatchOptions { squash_transaction: false, ..BatchOptions::with_two_tier() };
        self.begin_batch_with_origin(opts, Some(origin))?;
        self.active_batch.as_mut().unwrap().batch_id = id;
        BATCH_SEQ.fetch_max(id + 1, Ordering::Relaxed);
        Ok(())
    }
}

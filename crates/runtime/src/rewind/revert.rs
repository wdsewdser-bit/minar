//! Takes a session back to an earlier point: its conversation, its files or both. The store changes in one
//! transaction. The files change before it and are put back if the store refuses.

use super::revert_plan::{RevertPlan, RevertedWindow};
use super::*;

pub fn execute_store_revert(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
) -> Result<RevertOutcome, RuntimeError> {
    execute_store_revert_with_hook(store, req, context_cfg, features, None)
}

/// Checks the plan that a revert would carry out. Changes nothing.
pub fn preflight_store_revert(store: &Store, req: &RevertRequest) -> Result<(), RuntimeError> {
    RevertPlan::load(store, req).map(drop)
}

/// The target and the files that a revert would change. Changes nothing.
pub fn preview_store_revert(store: &Store, req: &RevertRequest) -> Result<RevertPreview, RuntimeError> {
    RevertPlan::load(store, req)?.preview(req)
}

/// The hook lets a test change files or fail at a chosen moment.
pub fn execute_store_revert_with_hook(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
    hook: Option<Arc<dyn RestoreApplyHook>>,
) -> Result<RevertOutcome, RuntimeError> {
    let plan = RevertPlan::load(store, req)?;
    let backend_ref = plan.backend_ref();
    let RevertPlan { target, files, context, current } = plan;
    let operation_id = req.operation_id.clone().unwrap_or_else(|| OperationId(next_uid("op-revert")));
    let now_ms = clock::now_ms();
    let previous_epoch_id = current.tower_state.epoch_id.clone();
    let tower_state = match &context {
        Some(context) => context.next_tower(current.tower_state.epoch_no, context_cfg, features),
        None => current.tower_state,
    };

    let (intent_id, restored, file_report) = match files {
        Some(files) => {
            let (id, workspace) = (&req.session_id, &target.workspace_id);
            let intent_id = persist_rewind_intent(store, id, workspace, &files.workspace_root, &files.ready, now_ms)?;
            let (restored, report) = apply_prepared_file_restores(files.ready, files.conflicts, hook.as_deref());
            (intent_id, restored, Some(report))
        }
        None => (None, Vec::new(), None),
    };
    let rejection = file_report.as_ref().and_then(FileRestoreReport::into_rejection);
    // With only some of the files back, the conversation stays where it is.
    let files_incomplete = file_report.as_ref().is_some_and(|report| report.partial_io_error.is_some());

    let (window, truncated_message_ids, change) = match context {
        Some(context) => {
            let change = ContextRevert {
                target: target.checkpoint_id.clone(),
                through_seq: target.through_seq,
                file_change_cut: (req.mode == RevertMode::Both).then_some(target.file_change_cut),
                tower_state: tower_state.clone(),
                previous_epoch_id,
                backend_ref,
                input_usage: context.input_usage,
            };
            (context.window, context.truncated, (!files_incomplete).then_some(change))
        }
        None => (RevertedWindow { messages: current.window_messages, squash: None }, Vec::new(), None),
    };
    let context_reverted = change.is_some();
    let commit = RevertCommit {
        operation_id: operation_id.clone(),
        expected_seq: req.expected_seq,
        workspace_id: target.workspace_id,
        restored: restored.clone(),
        refused: rejection.clone().zip(file_report.clone()),
        context: change,
        window,
        intent_id: intent_id.clone(),
        hook: hook.clone(),
    };
    let committed = change_session(store, &req.session_id, now_ms, move |session| commit.write(session));
    let ((window, new_checkpoint), persisted_events) = match committed {
        Ok(committed) => committed,
        Err(err) => {
            undo_file_restore(store, intent_id.as_deref(), &restored, hook.as_deref(), &err)?;
            return Err(err.into());
        }
    };
    if let Some(hook) = &hook {
        hook.after_store_commit();
    }
    if let Some(id) = intent_id {
        if let Err(err) = clear_rewind_intent(store, &id, REWIND_COMPLETE) {
            eprintln!("could not clear completed revert record {id}: {err}");
        }
    }

    Ok(RevertOutcome {
        session_id: req.session_id.clone(),
        mode: req.mode,
        resolved_checkpoint_id: target.checkpoint_id,
        target_through_seq: target.through_seq,
        target_file_change_cut: target.file_change_cut,
        epoch_no: tower_state.epoch_no,
        epoch_id: tower_state.epoch_id.clone(),
        truncated_message_ids,
        squash_message: window.squash,
        active_messages: window.messages,
        file_report,
        rejection,
        new_checkpoint,
        tower_state: context_reverted.then_some(tower_state),
        persisted_events,
        operation_id,
    })
}

/// The store refused the revert: puts the files back to what they were before it.
fn undo_file_restore(
    store: &Store,
    intent_id: Option<&str>,
    restored: &[PlannedFileRestore],
    hook: Option<&dyn RestoreApplyHook>,
    refusal: &StoreError,
) -> Result<(), RuntimeError> {
    if let Some(id) = intent_id {
        // If the writer lost its acknowledgement, only compensate a proven rollback.
        let pending: bool = store.read_with(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM event WHERE event_id=?1 AND type=?2)",
                (id, REWIND_PENDING),
                |row| row.get(0),
            )?)
        })?;
        if !pending {
            return Ok(());
        }
    }
    let failures = compensate_restored_files(restored, hook);
    if !failures.is_empty() {
        let detail = failures.iter().map(|(path, reason)| format!("{path}: {reason}")).collect::<Vec<_>>().join("; ");
        return Err(RuntimeError::Io(format!(
            "revert store commit failed ({refusal}); in-process disk compensation failed for: {detail}"
        )));
    }
    if let Some(id) = intent_id {
        if let Err(err) = clear_rewind_intent(store, id, REWIND_PENDING) {
            eprintln!("could not clear undone revert record {id}: {err}");
        }
    }
    Ok(())
}

/// Everything a revert writes to the store.
struct RevertCommit {
    operation_id: OperationId,
    expected_seq: Option<u64>,
    workspace_id: WorkspaceId,
    restored: Vec<PlannedFileRestore>,
    refused: Option<(RejectionError, FileRestoreReport)>,
    context: Option<ContextRevert>,
    window: RevertedWindow,
    intent_id: Option<String>,
    hook: Option<Arc<dyn RestoreApplyHook>>,
}

impl RevertCommit {
    fn write(self, session: &mut SessionTx<'_, '_>) -> Result<(RevertedWindow, Option<CheckpointEntry>), StoreError> {
        session.operation_id = Some(self.operation_id);
        if let Some(expected_seq) = self.expected_seq.filter(|expected| *expected != session.last_seq()) {
            return Err(StoreError::RevisionConflict {
                stream_id: session.session_id.0.clone(),
                expected_seq,
                actual_seq: session.last_seq(),
            });
        }
        record_restored_files(session, self.restored, &self.workspace_id)?;
        if let Some((rejection, report)) = &self.refused {
            record_refused_files(session, rejection, report)?;
        }
        let mut window = self.window;
        let sealed = match self.context {
            Some(change) => Some(store_context_revert(session, change, &mut window)?),
            None => {
                session.touch()?;
                None
            }
        };
        if let Some(id) = &self.intent_id {
            complete_rewind_intent(session.tx, id)?;
        }
        if let Some(hook) = self.hook {
            hook.before_store_commit()?;
        }
        Ok((window, sealed))
    }
}

/// Records why some files were left as they are.
fn record_refused_files(
    session: &mut SessionTx<'_, '_>,
    rejection: &RejectionError,
    report: &FileRestoreReport,
) -> Result<(), StoreError> {
    let code = match rejection.code {
        RejectionCode::OperationUncertain => "OPERATION_UNCERTAIN",
        _ => "RESTORE_EXTERNAL_MODIFIED",
    };
    let paths: Vec<_> = report.conflicts.iter().map(|conflict| conflict.path_display.as_str()).collect();
    let detail_ref = Some(session.put_json(&serde_json::to_vec(rejection)?)?);
    session.append(PersistentEvent::ErrorRecorded {
        code: code.to_owned(),
        scope: "session.revert".to_owned(),
        session_id: Some(session.session_id.clone()),
        run_id: None,
        message_key: paths.join(", "),
        detail_ref,
        retryable: false,
    })?;
    Ok(())
}

/// Records that files are back at an earlier content.
fn record_restored_files(
    session: &mut SessionTx<'_, '_>,
    plans: Vec<PlannedFileRestore>,
    workspace_id: &WorkspaceId,
) -> Result<(), StoreError> {
    for plan in plans {
        for change_id in plan.change_ids {
            let restored = session.append(PersistentEvent::FileChange {
                change_id: change_id.clone(),
                workspace_id: workspace_id.clone(),
                path_key: plan.path_key.clone(),
                phase: FileChangePhase::Restored,
                before_blake3: plan.last_after_blake3.clone(),
                after_blake3: plan.before_blake3.clone(),
                unified_diff_ref: None,
                call_id: None,
            })?;
            session.tx.execute(
                "UPDATE file_change SET phase = 'restored', completed_gseq = ?1 WHERE id = ?2",
                (restored.gseq, change_id.as_str()),
            )?;
        }
    }
    Ok(())
}

struct ContextRevert {
    target: Option<CheckpointId>,
    through_seq: u64,
    /// None if the files stay as they are.
    file_change_cut: Option<u64>,
    tower_state: TowerStateSnapshot,
    previous_epoch_id: EpochId,
    backend_ref: Option<String>,
    input_usage: Option<HandoffInputUsage>,
}

/// Retires the messages after the target, brings back the kept ones and activates the restored window.
fn store_context_revert(
    session: &mut SessionTx<'_, '_>,
    revert: ContextRevert,
    window: &mut RevertedWindow,
) -> Result<CheckpointEntry, StoreError> {
    let (tx, sid, at_ms) = (session.tx, session.session_id.clone(), session.at_ms);
    // Files that stay as they are count as kept, all writes so far included: a later file revert must not undo them.
    let file_change_cut = match revert.file_change_cut {
        Some(cut) => cut,
        None => session.latest_gseq()?,
    };
    // is_squashed also archives context discarded by explicit revert, including text-only turns.
    // It is not an assertion that automatic write-triggered Rewind-Squash ran.
    tx.execute(
        "UPDATE message SET is_squashed = 1 WHERE session_id = ?1 AND finalized_seq > ?2",
        (sid.as_str(), revert.through_seq),
    )?;
    let mut bring_back = tx.prepare("UPDATE message SET is_squashed = 0 WHERE session_id = ?1 AND id = ?2")?;
    for msg in &window.messages {
        bring_back.execute((sid.as_str(), msg.id.as_str()))?;
    }
    harness_store::job_notifications::rewind_deferred_job_notifications(tx, sid.as_str(), revert.through_seq, at_ms)?;
    harness_store::job_notifications::restore_deferred_job_deliveries(tx, sid.as_str(), at_ms)?;

    if let Some(squash) = &mut window.squash {
        session.store_squash(squash, "revert_squash")?;
        // Only now it has its number.
        if let Some(last) = window.messages.last_mut().filter(|last| last.id == squash.id) {
            *last = squash.clone();
        }
    }

    let spec = build_context_spec_payload(
        &revert.tower_state,
        ContextActivationReason::Revert,
        window.messages.clone(),
        revert.target.clone(),
        Some(revert.through_seq),
        Some(file_change_cut),
        None,
        None,
        revert.input_usage,
    );
    let context_spec_ref = session.put_json(&serde_json::to_vec(&spec)?)?;
    let context_hash = context_spec_ref.blake3.clone();
    session.append(PersistentEvent::ContextActivated {
        epoch_id: revert.tower_state.epoch_id,
        reason: ContextActivationReason::Revert,
        context_spec_ref,
        previous_epoch_id: Some(revert.previous_epoch_id),
        tokens_freed: None,
        trigger: None,
    })?;

    let id = CheckpointId(next_uid("ckpt-revert"));
    let epoch_no = revert.tower_state.epoch_no;
    let entry = CheckpointEntry {
        backend_checkpoint_ref: revert.backend_ref,
        ..CheckpointEntry::unsealed(id, epoch_no, context_hash, file_change_cut)
    };
    let sealed = session.seal_checkpoint(entry, revert.target.as_ref())?;
    session.set_epoch(epoch_no)?;
    session.activate_checkpoint(&sealed.checkpoint_id)?;
    Ok(sealed)
}

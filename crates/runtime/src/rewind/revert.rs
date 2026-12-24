use super::*;

/// 在 Store 中执行三向回退（仅对话 / 仅文件 / 同步两者），全部经单写事务记事件并可从事件重建。
/// Execute three-way revert (ContextOnly, FilesOnly, Both) backed by single-write-tx event logging.
pub fn execute_store_revert(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
) -> Result<RevertOutcome, RuntimeError> {
    execute_store_revert_with_hook(store, req, context_cfg, features, None)
}

/// 带同步屏障/故障注入钩子的三向回退入口（供竞态与中途 I/O 失败测试使用）。
/// Three-way revert with an optional pre-apply hook for deterministic race and partial-I/O testing.
pub fn execute_store_revert_with_hook(
    store: &Store,
    req: &RevertRequest,
    context_cfg: &ContextAssemblyConfig,
    features: &HarnessFeatures,
    hook: Option<Arc<dyn RestoreApplyHook>>,
) -> Result<RevertOutcome, RuntimeError> {
    Ok(execute_store_revert_inner(store, req, Some((context_cfg, features)), hook, None)?
        .expect("applying a revert returns an outcome"))
}

/// Validate the same plan used by apply, without changing disk or context.
pub fn preflight_store_revert(store: &Store, req: &RevertRequest) -> Result<(), RuntimeError> {
    execute_store_revert_inner(store, req, None, None, None).map(|_| ())
}

/// Observe the exact planned target and file conflicts, without opening any writer.
pub fn preview_store_revert(store: &Store, req: &RevertRequest) -> Result<RevertPreview, RuntimeError> {
    let mut result = None;
    execute_store_revert_inner(store, req, None, None, Some(&mut result))?;
    Ok(result.expect("successful preview returns its plan"))
}

fn execute_store_revert_inner(
    store: &Store,
    req: &RevertRequest,
    apply: Option<(&ContextAssemblyConfig, &HarnessFeatures)>,
    hook: Option<Arc<dyn RestoreApplyHook>>,
    preview: Option<&mut Option<RevertPreview>>,
) -> Result<Option<RevertOutcome>, RuntimeError> {
    let resolved = resolve_target_from_store(store, &req.session_id, &req.target)?;

    // 预检前置：动磁盘之前校验 expected_seq 与流存在性。
    if let Some(exp) = req.expected_seq {
        let sid_chk = req.session_id.0.clone();
        let current_seq = store.read_with(move |conn| {
            let mut s_stmt = conn.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid_chk.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound { entity: "stream", id: sid_chk });
            };
            Ok(s_row.get::<_, i64>(0)? as u64)
        })?;
        if current_seq != exp {
            return Err(StoreError::RevisionConflict {
                stream_id: req.session_id.0.clone(),
                expected_seq: exp,
                actual_seq: current_seq,
            }
            .into());
        }
    }

    let do_files = matches!(req.mode, RevertMode::FilesOnly | RevertMode::Both);
    let do_context = matches!(req.mode, RevertMode::ContextOnly | RevertMode::Both);

    // 预检前置：加载并校验全部快照 Blob 与磁盘只读哈希，任一缺失或损坏则零盘改动失败。
    let prepared_files = if do_files {
        let unreachable: bool = store.read_with(|c| {
            Ok(c.query_row(
                &format!(
                    "{REWIND_FILE_SOURCES}
             SELECT EXISTS(SELECT 1 FROM file_change fc JOIN event source ON source.gseq=fc.prepared_gseq
             WHERE fc.workspace_id=?1 AND fc.phase='restored' AND fc.completed_gseq>?2
             AND source.stream_id IN (SELECT id FROM rewind_file_sources)
             AND fc.checkpoint_gseq <= ?2)"
                ),
                (resolved.workspace_id.as_str(), resolved.file_change_cut, req.session_id.as_str()),
                |r| r.get(0),
            )?)
        })?;
        if unreachable {
            return Err(RuntimeError::InvalidArgument(
                "UNREACHABLE_FILE_CHECKPOINT: target includes already restored writes".into(),
            ));
        }
        let ws_root = req.workspace_root.as_deref().ok_or_else(|| {
            RuntimeError::InvalidArgument("workspace_root is required for files_only or both revert".to_string())
        })?;
        let records =
            query_file_changes_after_cut(store, &resolved.workspace_id, &req.session_id, resolved.file_change_cut)?;
        Some(prepare_file_restores(store, ws_root, &records)?)
    } else {
        None
    };

    // 预检前置：先读取完整上下文与目标切点快照历史，确保切点/Blob 无误再动磁盘。
    let latest_ctx = reconstruct_session_context_up_to(store, &req.session_id, None, None)?;
    let prev_epoch_id = latest_ctx.tower_state.epoch_id.clone();
    let restored_backend_ref = resolved
        .checkpoint_id
        .as_ref()
        .and_then(|id| latest_ctx.checkpoints.iter().find(|c| &c.checkpoint_id == id))
        .and_then(|c| c.backend_checkpoint_ref.clone());

    let mut truncated_message_ids = Vec::new();
    let mut base_active_messages = latest_ctx.window_messages.clone();
    let mut squash_template: Option<Message> = None;
    let mut rebuilt_tower_state = latest_ctx.tower_state.clone();
    let mut restored_canonical_usage = latest_ctx.last_canonical_input_usage;

    if do_context {
        let target_ctx = reconstruct_session_context_up_to(
            store,
            &req.session_id,
            Some(resolved.through_seq),
            resolved.through_gseq,
        )?;
        restored_canonical_usage = target_ctx.last_canonical_input_usage;
        truncated_message_ids =
            latest_ctx.window_messages.iter().filter(|m| m.seq > resolved.through_seq).map(|m| m.id.clone()).collect();
        base_active_messages = target_ctx.window_messages.clone();

        if let ContextRevertMode::FoldToSquash { ref summary } = req.context_revert_mode {
            let fold_count = truncated_message_ids.len();
            if fold_count > 0 || summary.is_some() {
                let text = summary.clone().unwrap_or_else(|| {
                    format!("已回退至 seq #{}（截断并折叠 {} 条后续消息）", resolved.through_seq, fold_count)
                });
                let norm = normalize_newlines(&text);
                let squash_block =
                    Block::SystemSquash { summary: norm.clone(), squashed_through_seq: resolved.through_seq };
                let msg = Message {
                    id: MessageId(next_uid("msg-revert-squash")),
                    seq: resolved.through_seq,
                    role: Role::System,
                    blocks: vec![squash_block],
                    extracted_notes: Vec::new(),
                    skeletal_summary: norm,
                    canonical_bytes_ref: None,
                    source: Provenance::CoreSynthetic,
                    is_pinned: false,
                    complete: true,
                    native_items: Vec::new(),
                };
                base_active_messages.push(msg.clone());
                squash_template = Some(msg);
            }
        }

        if let Some((context_cfg, features)) = apply {
            let next_epoch = latest_ctx.tower_state.epoch_no + 1;
            let mut target_state = target_ctx.tower_state;
            target_state.epoch_no = next_epoch;
            target_state.epoch_id = EpochId(format!("epoch-{next_epoch}"));
            let mut tower_engine = TowerEngine::from_snapshot(context_cfg.clone(), target_state);
            if !tower_engine.state().pinned_items.is_empty()
                || !tower_engine.state().notes.is_empty()
                || !tower_engine.state().chapter_cards.is_empty()
                || !tower_engine.state().hot_files.is_empty()
                || !tower_engine.state().recent_skeletal_history.is_empty()
            {
                tower_engine.rebuild_sealed_layer3(features, &base_active_messages);
            } else {
                tower_engine.state_mut().sealed_layer3_text = None;
            }
            rebuilt_tower_state = tower_engine.state().clone();
        }
    }

    let context_changed = do_context
        && latest_ctx.window_messages.iter().map(|m| &m.id).collect::<Vec<_>>()
            != base_active_messages.iter().map(|m| &m.id).collect::<Vec<_>>();
    // The reconstructed window omits turns that never sealed a checkpoint (failed runs) and
    // everything before a window change, yet those messages are still visible on the timeline.
    // A context revert must be able to retire them (is_squashed) even if the window is unchanged.
    let timeline_changed = do_context
        && !context_changed
        && store.read_with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1 AND finalized_seq>?2
           AND is_squashed=0 AND role IN ('user','assistant'))",
                (req.session_id.as_str(), resolved.through_seq as i64),
                |r| r.get::<_, bool>(0),
            )?)
        })?;
    let context_changed = context_changed || timeline_changed;
    let files_changed =
        prepared_files.as_ref().is_some_and(|(prepared, conflicts)| !prepared.is_empty() || !conflicts.is_empty());
    if !context_changed && !files_changed {
        return Err(RuntimeError::InvalidArgument("NOTHING_TO_REVERT: 没有可回退的内容".into()));
    }

    if apply.is_none() {
        if let Some(preview) = preview {
            // Bind the reviewed scope to real journal rows, resolved paths and BLAKE3s,
            // not just the displayed filenames. No file bytes or absolute paths leave this function.
            let (ready, blocked) = prepared_files
                .as_ref()
                .map_or((&[][..], &[][..]), |(ready, blocked)| (ready.as_slice(), blocked.as_slice()));
            const MAX_DISPLAY: usize = 100;
            let current_ids: BTreeSet<_> = latest_ctx.window_messages.iter().map(|m| &m.id).collect();
            let restored_ids: Vec<_> = base_active_messages
                .iter()
                .filter(|m| !current_ids.contains(&m.id) && squash_template.as_ref().is_none_or(|s| s.id != m.id))
                .map(|m| &m.id)
                .collect();
            let final_ids: BTreeSet<_> = base_active_messages.iter().map(|m| &m.id).collect();
            let removed_ids: Vec<_> =
                latest_ctx.window_messages.iter().filter(|m| !final_ids.contains(&m.id)).map(|m| &m.id).collect();
            let signature = ready
                .iter()
                .map(|path| {
                    json!([
                        path.path_key,
                        path.abs_path.to_string_lossy(),
                        path.change_ids,
                        path.before_bytes.is_some(),
                        path.before_blake3,
                        path.sampled_disk_blake3,
                    ])
                })
                .collect::<Vec<_>>();
            let plan = serde_json::to_vec(&json!([
                "rewind-review-v1",
                req.session_id,
                req.mode,
                req.target,
                req.context_revert_mode,
                resolved.checkpoint_id,
                resolved.through_seq,
                resolved.through_gseq,
                resolved.file_change_cut,
                resolved.workspace_id,
                prev_epoch_id,
                removed_ids,
                restored_ids,
                signature,
                blocked,
            ]))
            .map_err(StoreError::from)?;
            *preview = Some(RevertPreview {
                target_through_seq: resolved.through_seq.to_string(),
                target_checkpoint_id: resolved.checkpoint_id,
                target_file_change_cut: resolved.file_change_cut.to_string(),
                mode: req.mode,
                context_messages_removed: removed_ids.len(),
                context_messages_restored: restored_ids.len(),
                paths: ready
                    .iter()
                    .take(MAX_DISPLAY)
                    .map(|path| RevertPreviewPath {
                        path: path.path_display.clone(),
                        action: if path.before_bytes.is_some() { "restore" } else { "remove" },
                    })
                    .collect(),
                conflicts: blocked
                    .iter()
                    .take(MAX_DISPLAY)
                    .map(|conflict| RevertPreviewConflict {
                        path: conflict.path_display.clone(),
                        code: conflict.code,
                        reason: if conflict.reason.starts_with("unsafe or unresolvable restore path:") {
                            "unsafe or unresolvable restore path".to_owned()
                        } else {
                            conflict.reason.clone()
                        },
                    })
                    .collect(),
                path_count: ready.len(),
                conflict_count: blocked.len(),
                fingerprint: blake3::hash(&plan).to_hex().to_string(),
            });
        }
        return Ok(None);
    }
    let operation_id = req.operation_id.clone().unwrap_or_else(|| OperationId(next_uid("op-revert")));
    let now_ms = clock::now_ms();
    let intent_id = match &prepared_files {
        Some((prepared, _)) => persist_rewind_intent(
            store,
            &req.session_id,
            &resolved.workspace_id,
            req.workspace_root.as_deref().expect("validated workspace"),
            prepared,
            now_ms,
        )?,
        None => None,
    };
    // 全部只读预检已通过，现在才执行 CAS 磁盘恢复与删除复核。
    let (planned_restores, file_report) = match prepared_files {
        Some((prepared, initial_conflicts)) => {
            let (planned, rep) = apply_prepared_file_restores(prepared, initial_conflicts, hook.as_deref());
            (planned, Some(rep))
        }
        None => (Vec::new(), None),
    };

    let commit_context = do_context && file_report.as_ref().and_then(|r| r.partial_io_error.as_ref()).is_none();

    let rejection = file_report.as_ref().and_then(FileRestoreReport::into_rejection);
    let rejection_detail_bytes = rejection.as_ref().map(|r| serde_json::to_vec(r).unwrap_or_default());
    let expected_seq = req.expected_seq;
    let op_id = operation_id.clone();
    let resolved_cp = resolved.checkpoint_id.clone();
    let through_seq = resolved.through_seq;
    let file_change_cut = resolved.file_change_cut;
    let epoch_no = rebuilt_tower_state.epoch_no;
    let epoch_id = rebuilt_tower_state.epoch_id.clone();
    let tower_state_tx = rebuilt_tower_state.clone();
    let restored_msgs_tx = base_active_messages.clone();
    let conflict_paths: Vec<String> =
        file_report.as_ref().map(|r| r.conflicts.iter().map(|c| c.path_display.clone()).collect()).unwrap_or_default();
    let rej_code_str = rejection
        .as_ref()
        .map(|r| match r.code {
            RejectionCode::OperationUncertain => "OPERATION_UNCERTAIN",
            _ => "RESTORE_EXTERNAL_MODIFIED",
        })
        .unwrap_or("RESTORE_EXTERNAL_MODIFIED")
        .to_string();

    let hook_for_tx = hook.clone();
    let planned_for_comp = planned_restores.clone();
    let intent_id_for_tx = intent_id.clone();
    let tx_res = change_session(store, &req.session_id, now_ms, move |session| {
        session.operation_id = Some(op_id);
        if let Some(expected_seq) = expected_seq.filter(|expected| *expected != session.last_seq()) {
            return Err(StoreError::RevisionConflict {
                stream_id: session.session_id.0.clone(),
                expected_seq,
                actual_seq: session.last_seq(),
            });
        }
        // A context-only revert leaves files alone, so every write so far counts as kept: a later file revert
        // must not undo it.
        let file_change_cut = if do_files { file_change_cut } else { session.latest_gseq()? };

        record_restored_files(session, planned_restores, &resolved.workspace_id)?;
        if let Some(detail) = rejection_detail_bytes {
            let detail_ref = session.put_json(&detail)?;
            session.append(PersistentEvent::ErrorRecorded {
                code: rej_code_str,
                scope: "session.revert".to_string(),
                session_id: Some(session.session_id.clone()),
                run_id: None,
                message_key: conflict_paths.join(", "),
                detail_ref: Some(detail_ref),
                retryable: false,
            })?;
        }

        let mut window = RevertedWindow { messages: restored_msgs_tx, squash: squash_template };
        let sealed = if commit_context {
            let change = ContextRevert {
                target: resolved_cp,
                through_seq,
                file_change_cut,
                tower_state: tower_state_tx,
                previous_epoch_id: prev_epoch_id,
                backend_ref: restored_backend_ref,
                input_usage: restored_canonical_usage,
            };
            Some(store_context_revert(session, change, &mut window)?)
        } else {
            session.touch()?;
            None
        };

        if let Some(id) = intent_id_for_tx {
            let completed = session.tx.execute(
                "UPDATE event SET type=?1 WHERE event_id=?2 AND type=?3",
                (REWIND_COMPLETE, &id, REWIND_PENDING),
            )?;
            if completed != 1 {
                return Err(StoreError::InvalidArgument(format!("missing pending rewind intent {id}")));
            }
            meta::delete(session.tx, &rewind_intent_key(&id))?;
        }
        if let Some(hook) = hook_for_tx {
            hook.before_store_commit()?;
        }
        Ok((window, sealed))
    });

    let ((window, new_checkpoint), persisted_events) = match tx_res {
        Ok(res) => {
            if let Some(h) = &hook {
                h.after_store_commit();
            }
            if let Some(id) = intent_id {
                if let Err(err) = clear_rewind_intent(store, &id, REWIND_COMPLETE) {
                    eprintln!("could not clear completed revert record {id}: {err}");
                }
            }
            res
        }
        Err(tx_err) => {
            if let Some(id) = &intent_id {
                // If the writer lost its acknowledgement, only compensate a proven rollback.
                let pending: bool = store.read_with(|conn| {
                    Ok(conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM event WHERE event_id=?1 AND type=?2)",
                        (id, REWIND_PENDING),
                        |row| row.get(0),
                    )?)
                })?;
                if !pending {
                    return Err(tx_err.into());
                }
            }
            if !planned_for_comp.is_empty() {
                let comp_failures = compensate_restored_files(&planned_for_comp, hook.as_deref());
                if !comp_failures.is_empty() {
                    let detail = comp_failures.iter().map(|(p, r)| format!("{p}: {r}")).collect::<Vec<_>>().join("; ");
                    return Err(RuntimeError::Io(format!(
                        "revert store commit failed ({tx_err}); in-process disk compensation failed for: {detail}"
                    )));
                }
            }
            if let Some(id) = intent_id {
                if let Err(err) = clear_rewind_intent(store, &id, REWIND_PENDING) {
                    eprintln!("could not clear undone revert record {id}: {err}");
                }
            }
            return Err(tx_err.into());
        }
    };

    Ok(Some(RevertOutcome {
        session_id: req.session_id.clone(),
        mode: req.mode,
        resolved_checkpoint_id: resolved.checkpoint_id,
        target_through_seq: resolved.through_seq,
        target_file_change_cut: resolved.file_change_cut,
        epoch_no,
        epoch_id,
        truncated_message_ids,
        squash_message: window.squash,
        active_messages: window.messages,
        file_report,
        rejection,
        new_checkpoint,
        tower_state: if commit_context { Some(rebuilt_tower_state) } else { None },
        persisted_events,
        operation_id,
    }))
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

/// The conversation after a revert. The squash message, if any, is also the last of the messages.
struct RevertedWindow {
    messages: Vec<Message>,
    squash: Option<Message>,
}

struct ContextRevert {
    target: Option<CheckpointId>,
    through_seq: u64,
    file_change_cut: u64,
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
        Some(revert.file_change_cut),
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
        ..CheckpointEntry::unsealed(id, epoch_no, context_hash, revert.file_change_cut)
    };
    let sealed = session.seal_checkpoint(entry, revert.target.as_ref())?;
    session.set_epoch(epoch_no)?;
    session.activate_checkpoint(&sealed.checkpoint_id)?;
    Ok(sealed)
}

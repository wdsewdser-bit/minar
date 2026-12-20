use super::*;

/// 在 Store 单写事务中切换 Pin 永驻状态并同步更新 Layer 3 锁定文本与事件日志。
/// Toggle permanent Pin status in Store & TowerEngine atomically in a single write tx.
pub fn execute_store_pin_toggle(
    store: &Store,
    session_id: &SessionId,
    tower_engine: &mut TowerEngine,
    features: &HarnessFeatures,
    window_messages: &mut [Message],
    target_kind: PinTargetKind,
    target_id: &str,
    pinned: bool,
) -> Result<PinToggleOutcome, RuntimeError> {
    // 写时复制：先在副本计算 Pin 变更与 Layer 3，Store 提交成功后再提交内存修改。
    let mut working_engine = tower_engine.clone();
    let mut working_msgs = window_messages.to_vec();
    let changed = working_engine.toggle_pin(
        features,
        &mut working_msgs,
        target_kind,
        target_id,
        pinned,
    );
    let now_ms = now_unix_ms();

    let state = working_engine.state().clone();
    let spec = build_context_spec_payload(
        &state,
        ContextActivationReason::FeatureChange,
        working_msgs.clone(),
        None,
        None,
        None,
        None,
        None,
        None,
    );
    let spec_bytes = serde_json::to_vec(&spec)
        .map_err(|e| RuntimeError::InvalidArgument(format!("serialize context spec failed: {e}")))?;
    let sid = session_id.clone();
    let tid = target_id.to_string();
    let epoch_id = state.epoch_id.clone();
    let pinned_i64 = i64::from(pinned);

    let (pin_seq, persisted_events) = store.write_with(move |tx, tx_root_dir| {
        let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
        let mut s_rows = s_stmt.query((sid.as_str(),))?;
        let Some(s_row) = s_rows.next()? else {
            return Err(StoreError::NotFound {
                entity: "stream",
                id: sid.0,
            });
        };
        let mut next_seq = s_row.get::<_, i64>(0)? as u64;
        drop(s_rows);
        drop(s_stmt);

        match target_kind {
            PinTargetKind::Message => {
                tx.execute(
                    "UPDATE message SET is_pinned = ?1 WHERE session_id = ?2 AND id = ?3",
                    (pinned_i64, sid.as_str(), tid.as_str()),
                )?;
            }
            PinTargetKind::Note => {
                tx.execute(
                    "UPDATE ledger_note SET is_pinned = ?1, updated_at_ms = ?2 WHERE session_id = ?3 AND id = ?4",
                    (pinned_i64, now_ms, sid.as_str(), tid.as_str()),
                )?;
            }
            PinTargetKind::FileSlice => {
                tx.execute(
                    "UPDATE file_workset SET is_pinned = ?1, updated_at_ms = ?2 WHERE session_id = ?3 AND (path_display = ?4 OR path_key = ?4)",
                    (pinned_i64, now_ms, sid.as_str(), tid.as_str()),
                )?;
            }
        }

        let mut events_out = Vec::new();
        next_seq += 1;
        let pin_seq_val = next_seq;
        let ev_id = next_uid("ev-pin");
        let pin_ev = PersistentEvent::PinChanged {
            session_id: sid.clone(),
            target_kind,
            target_id: tid.clone(),
            pinned,
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            pin_ev
        )?;
        events_out.push((next_seq, pin_ev));

        let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
            &spec_bytes,
            "application/json",
            now_ms
        )?;
        next_seq += 1;
        let ctx_ev_id = next_uid("ev-ctx-pin");
        let ctx_ev = PersistentEvent::ContextActivated {
            epoch_id: epoch_id.clone(),
            reason: ContextActivationReason::FeatureChange,
            context_spec_ref: spec_ref,
            previous_epoch_id: Some(epoch_id),
            tokens_freed: None,
            trigger: None,
        };
        let _ = append_persistent_event_in_tx!(
            tx,
            sid.as_str(),
            next_seq,
            ctx_ev_id.as_str(),
            now_ms,
            None::<&str>,
            None::<&str>,
            ctx_ev
        )?;
        events_out.push((next_seq, ctx_ev));

        tx.execute(
            "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
            (next_seq as i64, sid.as_str()),
        )?;
        tx.execute(
            "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
            (now_ms, sid.as_str()),
        )?;

        Ok((pin_seq_val, events_out))
    })?;

    *tower_engine = working_engine;
    window_messages.clone_from_slice(&working_msgs);

    Ok(PinToggleOutcome {
        session_id: session_id.clone(),
        target_kind,
        target_id: target_id.to_string(),
        pinned,
        changed,
        seq: pin_seq,
        persisted_events,
    })
}

/// 在 Store 单写事务中同步落盘一条结构化笔记（返回前即可重放）。
/// Persist a ledger note in Store before returning to caller.
pub fn execute_store_record_note(
    store: &Store,
    session_id: &SessionId,
    note: &LedgerNoteEntry,
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    let now_ms = now_unix_ms();
    let sid = session_id.clone();
    let note = note.clone();

    store
        .write_with(move |tx, _| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let mut next_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            next_seq += 1;
            let ev_id = next_uid("ev-note-rpc");
            let ev = PersistentEvent::NoteRecorded {
                note_id: NoteId(note.id.clone()),
                session_id: sid.clone(),
                kind: note.kind.clone(),
                task_key: note.task_key.clone(),
                status: note.status.clone(),
                content: note.content.clone(),
                evidence_seq: note.evidence_seq,
                evidence_status: None,
                is_pinned: note.is_pinned,
                source: NoteSource::UserRpc,
            };
            let _ = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                None::<&str>,
                ev
            )?;
            if let Some(seq) = note.evidence_seq {
                harness_store::part_compaction::materialize_seq(tx, sid.as_str(), seq)?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO ledger_note (
                    id, session_id, kind, task_key, status, content,
                    evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    note.id.as_str(),
                    sid.as_str(),
                    note.kind.as_str(),
                    note.task_key.as_deref(),
                    note.status.as_deref(),
                    note.content.as_str(),
                    note.evidence_seq.map(|v| v as i64),
                    i64::from(note.is_pinned),
                    ev_id.as_str(),
                    now_ms,
                    now_ms,
                ),
            )?;
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (next_seq as i64, sid.as_str()),
            )?;
            tx.execute(
                "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
                (now_ms, sid.as_str()),
            )?;
            Ok(vec![(next_seq, ev)])
        })
        .map_err(RuntimeError::from)
}

/// 在 Store 单写事务中同步落盘热文件工作集条目的更新（返回前即可重放）。
/// Persist a hot-file workset entry in Store before returning to caller.
pub fn execute_store_upsert_hot_file(
    store: &Store,
    session_id: &SessionId,
    file: &HotFileEntry,
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    execute_store_upsert_hot_files(store, session_id, std::slice::from_ref(file))
}

/// 在 Store 单写事务中批量落盘热文件工作集条目更新（合并为单事务写入）。
/// Persist a batch of hot-file workset entries in Store in a single write transaction.
pub fn execute_store_upsert_hot_files(
    store: &Store,
    session_id: &SessionId,
    files: &[HotFileEntry],
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let now_ms = now_unix_ms();
    let sid = session_id.clone();
    let files = files.to_vec();

    store
        .write_with(move |tx, _| {
            let mut s_stmt = tx.prepare("SELECT last_seq FROM stream WHERE id = ?1")?;
            let mut s_rows = s_stmt.query((sid.as_str(),))?;
            let Some(s_row) = s_rows.next()? else {
                return Err(StoreError::NotFound {
                    entity: "stream",
                    id: sid.0,
                });
            };
            let mut next_seq = s_row.get::<_, i64>(0)? as u64;
            drop(s_rows);
            drop(s_stmt);

            let workspace_id: String = tx.query_row(
                "SELECT workspace_id FROM session WHERE id = ?1",
                (sid.as_str(),),
                |r| r.get(0),
            )?;

            let mut events = Vec::with_capacity(files.len());
            for file in files {
                let path_key = file.path_display.replace('\\', "/").to_lowercase();
                // 调用方（在线 Actor）已完成唯一一次合并：此处与事件载荷都原样写入，
                // 不再参照库内旧行的 is_pinned 二次合并，避免表行/事件与在线内存状态分叉。
                // The live actor already performed the single merge: persist the payload verbatim so the
                // table row, the event payload, and the online state can never disagree.

                let blob_hash = if file.rev_short.is_empty() {
                    "hotfile"
                } else {
                    file.rev_short.as_str()
                };

                tx.execute(
                    "INSERT INTO file_workset (
                        workspace_id, session_id, path_key, path_display,
                        current_blob_hash, rev_short, last_touched_seq, is_hot, is_pinned, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)
                     ON CONFLICT(session_id, path_key) DO UPDATE SET
                        path_display = excluded.path_display,
                        current_blob_hash = excluded.current_blob_hash,
                        rev_short = excluded.rev_short,
                        last_touched_seq = excluded.last_touched_seq,
                        is_hot = 1,
                        is_pinned = excluded.is_pinned,
                        updated_at_ms = excluded.updated_at_ms",
                    (
                        workspace_id.as_str(),
                        sid.as_str(),
                        path_key.as_str(),
                        file.path_display.as_str(),
                        blob_hash,
                        file.rev_short.as_str(),
                        file.last_touched_seq as i64,
                        i64::from(file.is_pinned),
                        now_ms,
                    ),
                )?;

                next_seq += 1;
                let ev_id = next_uid("ev-hotfile");
                let ev = PersistentEvent::SessionChanged {
                    session_id: sid.clone(),
                    patch: json!({ "hot_file": file }),
                    revision_reason: "hot_file_upsert".to_string(),
                };
                let _ = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    None::<&str>,
                    ev
                )?;
                events.push((next_seq, ev));
            }
            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (next_seq as i64, sid.as_str()),
            )?;
            tx.execute(
                "UPDATE session SET updated_at_ms = ?1 WHERE id = ?2",
                (now_ms, sid.as_str()),
            )?;
            Ok(events)
        })
        .map_err(RuntimeError::from)
}

/// 查询目标微事务区间 (basis_checkpoint, now] 内真实的 applied 文件变更与最近批次预检状态。
/// Query real applied file changes and latest preflight status inside target micro-tx (basis, now].
pub fn query_tx_writes_and_preflight(
    store: &Store,
    session_id: &SessionId,
    basis_checkpoint: Option<&CheckpointEntry>,
) -> Result<TxAuditStatus, RuntimeError> {
    let sid = session_id.0.clone();
    let cut_gseq = basis_checkpoint
        .map(|c| c.through_gseq as i64)
        .unwrap_or(0);

    store
        .read_with(move |conn| {
            let mut ws_stmt = conn.prepare("SELECT workspace_id FROM session WHERE id = ?1")?;
            let mut ws_rows = ws_stmt.query((sid.as_str(),))?;
            let workspace_id: Option<String> = ws_rows.next()?.map(|r| r.get(0)).transpose()?;
            drop(ws_rows);
            drop(ws_stmt);

            let has_applied_file_writes: bool = if let Some(ref ws_id) = workspace_id {
                conn.query_row(
                    &format!(
                        "{REWIND_FILE_SOURCES}
                         SELECT EXISTS(
                             SELECT 1
                             FROM file_change fc
                             JOIN event e ON e.gseq = fc.prepared_gseq
                             WHERE fc.workspace_id = ?1
                               AND e.stream_id IN (SELECT id FROM rewind_file_sources)
                               AND fc.phase = 'applied'
                               AND fc.checkpoint_gseq > ?2
                         )"
                    ),
                    (ws_id.as_str(), cut_gseq, sid.as_str()),
                    |r| r.get::<_, i64>(0),
                )? != 0
            } else {
                false
            };

            let mut pf_stmt = conn.prepare(
                "SELECT payload_json
                 FROM event
                 WHERE stream_id = ?1 AND gseq > ?2 AND type = 'preflight.checked'
                 ORDER BY gseq DESC
                 LIMIT 1",
            )?;
            let mut pf_rows = pf_stmt.query((sid.as_str(), cut_gseq))?;
            let mut preflight_status = PreflightGateStatus::NotRun;
            let mut saw_preflight_event = false;
            if let Some(row) = pf_rows.next()? {
                saw_preflight_event = true;
                let payload_str: String = row.get(0)?;
                if let Ok(payload_val) = serde_json::from_str::<Value>(&payload_str) {
                    if let Ok(ev) = serde_json::from_value::<PersistentEvent>(json!({
                        "type": "preflight.checked",
                        "data": payload_val,
                    })) {
                        if let PersistentEvent::PreflightChecked {
                            tier1_syntax_passed,
                            tier1_syntax_failed,
                            tier2_compile_status,
                            ..
                        } = ev
                        {
                            // tier1_syntax_passed=false also covers a skipped tier 1 (e.g. plain text files);
                            // only an explicit tier-1 failure, a failed compile, or the legacy
                            // "syntax not passed but compile passed" shape blocks the rewind.
                            preflight_status = if tier1_syntax_failed
                                || (!tier1_syntax_passed && tier2_compile_status == PreflightCompileStatus::Passed)
                                || tier2_compile_status == PreflightCompileStatus::Failed
                            {
                                PreflightGateStatus::Failed {
                                    diagnostics: Vec::new(),
                                }
                            } else if tier2_compile_status == PreflightCompileStatus::Skipped {
                                PreflightGateStatus::SkippedTimeout
                            } else {
                                PreflightGateStatus::Passed
                            };
                        }
                    }
                }
            }
            drop(pf_rows);
            drop(pf_stmt);

            if !saw_preflight_event {
                if let Some(ref ws_id) = workspace_id {
                    let mut fc_pf_stmt = conn.prepare(&format!(
                        "{REWIND_FILE_SOURCES}
                         SELECT fc.preflight_status
                         FROM file_change fc
                         JOIN event e ON e.gseq = fc.prepared_gseq
                         WHERE fc.workspace_id = ?1
                           AND e.stream_id IN (SELECT id FROM rewind_file_sources)
                           AND fc.phase != 'restored'
                           AND fc.checkpoint_gseq > ?2
                         ORDER BY fc.checkpoint_gseq DESC
                         LIMIT 1"
                    ))?;
                    let mut fc_pf_rows = fc_pf_stmt.query((ws_id.as_str(), cut_gseq, sid.as_str()))?;
                    if let Some(row) = fc_pf_rows.next()? {
                        let st: String = row.get(0)?;
                        preflight_status = match st.as_str() {
                            "failed" => PreflightGateStatus::Failed {
                                diagnostics: Vec::new(),
                            },
                            "passed" => PreflightGateStatus::Passed,
                            "skipped" => PreflightGateStatus::SkippedTimeout,
                            _ => PreflightGateStatus::NotRun,
                        };
                    }
                }
            }

            Ok(TxAuditStatus {
                has_applied_file_writes,
                preflight_status,
            })
        })
        .map_err(RuntimeError::from)
}


use super::*;

/// Pins or unpins an item in the store and in the running tower.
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
    // Works on copies: the running state must not change if the store fails.
    let mut working_engine = tower_engine.clone();
    let mut working_msgs = window_messages.to_vec();
    let changed = working_engine.toggle_pin(features, &mut working_msgs, target_kind, target_id, pinned);

    let state = working_engine.state();
    let spec = build_context_spec_payload(
        state,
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
    let epoch_id = state.epoch_id.clone();
    let target = target_id.to_owned();

    let (pin_seq, persisted_events) = change_session(store, session_id, clock::now_ms(), move |session| {
        let (tx, sid) = (session.tx, session.session_id.clone());
        let updated = match target_kind {
            PinTargetKind::Message => tx.execute(
                "UPDATE message SET is_pinned = ?1 WHERE session_id = ?2 AND id = ?3",
                (pinned, sid.as_str(), &target),
            ),
            PinTargetKind::Note => {
                session.pin_note(&target, pinned)?;
                Ok(1)
            }
            PinTargetKind::FileSlice => tx.execute(
                "UPDATE file_workset SET is_pinned = ?1, updated_at_ms = ?4
                 WHERE session_id = ?2 AND (path_display = ?3 OR path_key = ?3)",
                (pinned, sid.as_str(), &target, session.at_ms),
            ),
        };
        updated?;

        let pin =
            session.append(PersistentEvent::PinChanged { session_id: sid, target_kind, target_id: target, pinned })?;
        let context_spec_ref = session.put_json(&spec_bytes)?;
        session.append(PersistentEvent::ContextActivated {
            epoch_id: epoch_id.clone(),
            reason: ContextActivationReason::FeatureChange,
            context_spec_ref,
            previous_epoch_id: Some(epoch_id),
            tokens_freed: None,
            trigger: None,
        })?;
        session.touch()?;
        Ok(pin.seq)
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

/// Persist a ledger note in Store before returning to caller.
pub fn execute_store_record_note(
    store: &Store,
    session_id: &SessionId,
    note: &LedgerNoteEntry,
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    let note = note.clone();
    let ((), events) = change_session(store, session_id, clock::now_ms(), move |session| {
        session.store_note(&note, None, NoteSource::UserRpc)?;
        session.touch()
    })?;
    Ok(events)
}

/// Deletes a note from the store. Returns the note as a running tower keeps it, revoked, or `None` where the session
/// has no such note, and the newest position of the session.
pub fn execute_store_delete_note(
    store: &Store,
    session_id: &SessionId,
    note_id: &str,
) -> Result<(Option<LedgerNoteEntry>, u64), RuntimeError> {
    let note_id = note_id.to_owned();
    let (deleted, _) = change_session(store, session_id, clock::now_ms(), move |session| {
        let note = session.delete_note(&note_id)?;
        Ok((note, session.last_seq()))
    })?;
    Ok(deleted)
}

/// Pins or unpins a note of a session without a running tower. Returns the position of the event.
pub fn execute_store_pin_note(
    store: &Store,
    session_id: &SessionId,
    note_id: &str,
    pinned: bool,
) -> Result<u64, RuntimeError> {
    let target_id = note_id.to_owned();
    let (seq, _) = change_session(store, session_id, clock::now_ms(), move |session| {
        session.pin_note(&target_id, pinned)?;
        let session_id = session.session_id.clone();
        let target_kind = PinTargetKind::Note;
        Ok(session.append(PersistentEvent::PinChanged { session_id, target_kind, target_id, pinned })?.seq)
    })?;
    Ok(seq)
}

/// Persist a batch of hot-file workset entries in Store in a single write transaction.
pub fn execute_store_upsert_hot_files(
    store: &Store,
    session_id: &SessionId,
    files: &[HotFileEntry],
) -> Result<Vec<(u64, PersistentEvent)>, RuntimeError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let files = files.to_vec();
    let ((), events) = change_session(store, session_id, clock::now_ms(), move |session| {
        let workspace_id: String = session.tx.query_row(
            "SELECT workspace_id FROM session WHERE id = ?1",
            (session.session_id.as_str(),),
            |r| r.get(0),
        )?;
        for file in files {
            let path_key = crate::tower::hot_file_path_key(&file.path_display);
            // The live actor already performed the single merge: persist the payload verbatim so the
            // table row, the event payload, and the online state can never disagree.

            let blob_hash = if file.rev_short.is_empty() { "hotfile" } else { file.rev_short.as_str() };

            session.tx.execute(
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
                    session.session_id.as_str(),
                    path_key.as_str(),
                    file.path_display.as_str(),
                    blob_hash,
                    file.rev_short.as_str(),
                    file.last_touched_seq as i64,
                    file.is_pinned,
                    session.at_ms,
                ),
            )?;

            session.append(PersistentEvent::SessionChanged {
                session_id: session.session_id.clone(),
                patch: json!({ "hot_file": file }),
                revision_reason: "hot_file_upsert".to_string(),
            })?;
        }
        session.touch()
    })?;
    Ok(events)
}

/// Query real applied file changes and latest preflight status inside target micro-tx (basis, now].
pub fn query_tx_writes_and_preflight(
    store: &Store,
    session_id: &SessionId,
    basis_checkpoint: Option<&CheckpointEntry>,
) -> Result<TxAuditStatus, RuntimeError> {
    let sid = session_id.0.clone();
    let cut_gseq = basis_checkpoint.map(|c| c.through_gseq as i64).unwrap_or(0);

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
                 ORDER BY seq DESC
                 LIMIT 1",
            )?;
            let mut pf_rows = pf_stmt.query((sid.as_str(), cut_gseq))?;
            let mut preflight_status = PreflightGateStatus::NotRun;
            let mut saw_preflight_event = false;
            if let Some(row) = pf_rows.next()? {
                saw_preflight_event = true;
                let payload: String = row.get(0)?;
                let event = serde_json::from_str::<Value>(&payload)
                    .ok()
                    .and_then(|payload| PersistentEvent::decode("preflight.checked", payload).ok());
                if let Some(PersistentEvent::PreflightChecked {
                    tier1_syntax_passed,
                    tier1_syntax_failed,
                    tier2_compile_status,
                    ..
                }) = event
                {
                    preflight_status =
                        Some(checked_preflight_status(tier1_syntax_passed, tier1_syntax_failed, tier2_compile_status))
                            .into();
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
                            "failed" => PreflightGateStatus::Failed { diagnostics: Vec::new() },
                            "passed" => PreflightGateStatus::Passed,
                            "skipped" => PreflightGateStatus::SkippedTimeout,
                            _ => PreflightGateStatus::NotRun,
                        };
                    }
                }
            }

            Ok(TxAuditStatus { has_applied_file_writes, preflight_status })
        })
        .map_err(RuntimeError::from)
}

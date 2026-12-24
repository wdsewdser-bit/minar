use super::*;

/// 在单写事务中提交回合产出的消息、内联笔记与封口检查点（供重启后事件重建）。
/// Commit turn messages, extracted notes, and a sealed checkpoint in one single-write transaction.
pub fn persist_turn_commit(store: &Store, req: &mut StoreTurnCommitRequest) -> Result<TurnCommitOutcome, RuntimeError> {
    persist_turn_commit_with_notifications(store, req, None, None)
}

pub(crate) struct NotificationTurnCommit {
    pub ids: Vec<String>,
    pub started: PersistentEvent,
    pub finished: PersistentEvent,
    pub pause_wakes: bool,
    pub quota_recovery_scheduled: bool,
}

// A job writes files only once the turn that launched it has begun, so its changes are looked for
// from there on instead of from the first row of the change log. Without a known turn, read it all.
const ATTRIBUTE_JOB_CHANGES: &str = "UPDATE file_change SET attributed_gseq=?3 WHERE phase='applied'
    AND prepared_gseq>=COALESCE((SELECT MIN(gseq) FROM event WHERE run_id=(SELECT parent_run_id FROM job WHERE id=?1)),0)
    AND json_extract(metadata_json,'$.bridge_job_id')=?1
    AND EXISTS(SELECT 1 FROM event WHERE gseq=file_change.prepared_gseq AND stream_id IN (?2,'global'))";

// Both a turn seal and an in-flight step commit publish exactly the same canonical message format.
macro_rules! append_canonical_message {
    ($tx:ident, $root:ident, $sid:ident, $run:ident, $now:ident, $seq:ident, $max:ident, $events:ident, $msg:ident) => {{
                $seq += 1;
                $msg.seq = $seq;
                let updated_bytes = serde_json::to_vec($msg)?;
                let body_ref = insert_blob_in_tx!(
                $tx,
                $root,
                    &updated_bytes,
                    "application/json",
                    $now
                )?;
                let ev_id = next_uid("ev-msg");
                let note_ids: Vec<NoteId> = $msg
                    .extracted_notes
                    .iter()
                    .enumerate()
                    .map(|(i, _)| NoteId(format!("note-{}-{}", $msg.id.0, i + 1)))
                    .collect();
                let ev = PersistentEvent::MessageFinalized {
                    message_id: $msg.id.clone(),
                    role: $msg.role,
                    content_ref: body_ref.clone(),
                    extracted_notes: note_ids,
                    finish: if $msg.complete { "stop" } else { "partial" }.to_string(),
                    complete: $msg.complete,
                };
                let gseq = append_persistent_event_in_tx!(
                    $tx,
                    $sid.as_str(),
                    $seq,
                    ev_id.as_str(),
                    $now,
                    None::<&str>,
                    Some($run.as_str()),
                    ev
                )?;
                $max = $max.max(gseq);

                let db_role = match $msg.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::System => "system_squash",
                };
                $tx.execute(
                    "INSERT OR IGNORE INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id, raw_thinking_tokens
                     ) VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(id) DO UPDATE SET finalized_seq=excluded.finalized_seq,body_hash=excluded.body_hash,skeletal_summary=excluded.skeletal_summary,complete=excluded.complete,source_event_id=excluded.source_event_id,raw_thinking_tokens=excluded.raw_thinking_tokens",
                    (
                        $msg.id.as_str(),
                        $sid.as_str(),
                        db_role,
                        $seq as i64,
                        body_ref.blake3.as_str(),
                        $msg.skeletal_summary.as_str(),
                        i64::from($msg.is_pinned),
                        i64::from($msg.complete),
                        ev_id.as_str(),
                        $msg.native_items.iter().rev().find(|i|i.kind=="token_usage")
                            .and_then(|i|i.payload["reasoning_tokens"].as_u64()).unwrap_or(0).min(i64::MAX as u64) as i64,
                    ),
                )?;
                $events.push(($seq, ev));
    }};
}

/// Commit step delivery independently of the run's eventual checkpoint. No file
/// cut, synthetic assistant message, epoch transition, or second usage entry.
pub(crate) fn persist_input_dispatch(
    store: &Store,
    sid: SessionId,
    run_id: RunId,
    mut messages: Vec<Message>,
    records: Vec<(harness_types::InputId, MessageId)>,
    step_id: harness_types::StepId,
    phase: crate::input_dispatch::DispatchPhase,
    mut extracted_notes: Vec<harness_types::NoteTag>,
) -> Result<(Vec<Message>, Vec<PersistentEvent>, u64, Vec<harness_types::NoteTag>), StoreError> {
    store.write_with(move |tx, tx_root_dir| {
        let now_ms = crate::actor::now_unix_ms_actor();
        let mut next_seq: u64 =
            tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [sid.as_str()], |r| r.get(0))?;
        let mut max_gseq = 0;
        let mut events_out = Vec::new();
        let segment_ref = if phase == crate::input_dispatch::DispatchPhase::Claim {
            Some(insert_blob_in_tx!(tx, tx_root_dir, &serde_json::to_vec(&messages)?, "application/json", now_ms)?)
        } else {
            None
        };
        if phase == crate::input_dispatch::DispatchPhase::Commit {
            // Remap tentative message seqs -> SQLite-assigned stream seqs inside message extracted_notes & notes,
            // never hijacking seqs that already exist in persisted session events or messages.
            let mut seq_remap: BTreeMap<u64, u64> = BTreeMap::new();
            let mut existing_seqs: BTreeSet<u64> = BTreeSet::new();
            if !extracted_notes.is_empty() || messages.iter().any(|m| !m.extracted_notes.is_empty()) {
                existing_seqs.extend(harness_store::part_compaction::session_seqs(tx, sid.as_str(), u64::MAX)?);
                let mut q = tx.prepare("SELECT finalized_seq FROM message WHERE session_id = ?1")?;
                let rows = q.query_map([sid.as_str()], |r| r.get::<_, i64>(0))?;
                for seq in rows {
                    let s = seq?;
                    if s > 0 {
                        existing_seqs.insert(s as u64);
                    }
                }
            }
            for (idx, msg) in messages.iter().enumerate() {
                let assigned = next_seq + 1 + idx as u64;
                if msg.seq != assigned && !existing_seqs.contains(&msg.seq) {
                    seq_remap.insert(msg.seq, assigned);
                }
            }
            if !seq_remap.is_empty() {
                for msg in &mut messages {
                    for note in &mut msg.extracted_notes {
                        if let Some(ev) = note.evidence_seq {
                            if let Some(&mapped) = seq_remap.get(&ev) {
                                note.evidence_seq = Some(mapped);
                            }
                        }
                    }
                }
                for note in &mut extracted_notes {
                    if let Some(ev) = note.evidence_seq {
                        if let Some(&mapped) = seq_remap.get(&ev) {
                            note.evidence_seq = Some(mapped);
                        }
                    }
                }
            }
            for msg in &mut messages {
                append_canonical_message!(tx, tx_root_dir, sid, run_id, now_ms, next_seq, max_gseq, events_out, msg);
            }
            for (idx, note) in extracted_notes.iter().enumerate() {
                next_seq += 1;
                let note_id = format!("note-{}-{}", step_id.0, idx + 1);
                let ev_id = next_uid("ev-note");
                let ev = PersistentEvent::NoteRecorded {
                    note_id: NoteId(note_id.clone()),
                    session_id: sid.clone(),
                    kind: note.kind.clone(),
                    task_key: note.task_key.clone(),
                    status: note.status.clone(),
                    content: note.content.clone(),
                    evidence_seq: note.evidence_seq,
                    evidence_status: note.evidence_status.clone(),
                    is_pinned: false,
                    source: NoteSource::InlineNote,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                if let Some(seq) = note.evidence_seq {
                    harness_store::part_compaction::materialize_seq(tx, sid.as_str(), seq)?;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO ledger_note (
                        id, session_id, kind, task_key, status, content,
                        evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?10)",
                    (
                        note_id.as_str(),
                        sid.as_str(),
                        note.kind.as_str(),
                        note.task_key.as_deref(),
                        note.status.as_deref(),
                        note.content.as_str(),
                        note.evidence_seq.map(|v| v as i64),
                        ev_id.as_str(),
                        now_ms,
                        now_ms,
                    ),
                )?;
                events_out.push((next_seq, ev));
            }
        }
        let _ = max_gseq;
        for (input_id, message_id) in records {
            let event = match &phase {
                crate::input_dispatch::DispatchPhase::Claim => PersistentEvent::InputDispatching {
                    input_id,
                    run_id: run_id.clone(),
                    message_id,
                    step_id: step_id.clone(),
                    segment_ref: segment_ref.clone().expect("claim has segment"),
                },
                crate::input_dispatch::DispatchPhase::Commit => PersistentEvent::InputDelivered {
                    input_id,
                    run_id: run_id.clone(),
                    effective_at: harness_types::events::EffectiveAt::NextStep,
                    message_id: Some(message_id),
                    step_id: Some(step_id.clone()),
                    backend_ack_ref: None,
                },
                crate::input_dispatch::DispatchPhase::Uncertain => {
                    PersistentEvent::InputUncertain { input_id, run_id: run_id.clone(), step_id: step_id.clone() }
                }
            };
            next_seq += 1;
            let ev_id = next_uid("ev-input");
            append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                next_seq,
                ev_id.as_str(),
                now_ms,
                None::<&str>,
                Some(run_id.as_str()),
                event
            )?;
            events_out.push((next_seq, event));
        }
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (sid.as_str(), next_seq))?;
        Ok((messages, events_out.into_iter().map(|(_, event)| event).collect(), next_seq, extracted_notes))
    })
}

pub(crate) fn persist_turn_commit_with_notifications(
    store: &Store,
    req: &mut StoreTurnCommitRequest,
    notification: Option<NotificationTurnCommit>,
    deferred_job_receipts: Option<(MessageId, Vec<String>)>,
) -> Result<TurnCommitOutcome, RuntimeError> {
    let sid = req.session_id.clone();
    let run_id = req.run_id.clone();
    let now_ms = req.at_ms;
    let cp_id = req.checkpoint_id.clone();
    let is_tx_start = req.is_tx_start;
    let has_applied_writes = req.has_applied_writes;
    let preflight_status = req.preflight_status;
    let mark_tx_start_cp_id = req.mark_tx_start_checkpoint_id.clone();
    let last_cache_activity_ms = req.last_cache_activity_ms;
    let last_canonical_input_usage = req.last_canonical_input_usage;
    let epoch_no = req.tower_state.epoch_no;
    let mut messages = req.messages.clone();
    let prior_messages = req.prior_window_messages.clone();
    let mut notes = req.extracted_notes.clone();
    let mut tower_state = req.tower_state.clone();
    // 订阅桥接仅保存已观察的工具闭合锚点 / Only observed tool-closed subscription anchors are persisted.
    let anchor_key = format!("backend_anchor:{}:{}", sid.as_str(), run_id.as_str());
    let backend_ref: Option<String> = store.read_with(|c| {
        let mut q = c.prepare("SELECT json_extract(value_json, '$.anchor') FROM meta WHERE key=?1")?;
        let mut rows = q.query([anchor_key])?;
        Ok(if let Some(row) = rows.next()? { row.get(0)? } else { None })
    })?;

    let (final_seq, persisted_events, updated_messages, updated_notes, sealed_cp, job_wakes_resumed) =
        store.write_with(move |tx, tx_root_dir| {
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

            if let (Some(at),Some(identity))=(last_cache_activity_ms,messages.iter().rev().flat_map(|m|m.native_items.iter().rev()).find(|i|i.kind=="request_backend")) {
                let ttl=identity.payload["ttl_secs"].as_u64().unwrap_or(0).saturating_mul(1000).min(i64::MAX as u64) as i64;
                let record=json!({"provider_id":identity.payload["provider_id"],"kind":identity.payload["kind"],"at_ms":at,"expires_at_ms":at.saturating_add(ttl)});
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(format!("cache_activity:{}",sid.as_str()),record.to_string()))?;
            }
            let mut events_out = Vec::new();
            // Provider ingress usually persists run.started. Early failures may not reach it.
            if let Some(wake) = &notification {
                let started: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.started')",
                    (sid.as_str(), run_id.as_str()), |row| row.get(0),
                )?;
                if !started {
                    next_seq += 1;
                    let event_id = next_uid("ev-wake-start");
                    append_persistent_event_in_tx!(tx, sid.as_str(), next_seq, event_id.as_str(), now_ms,
                        None::<&str>, Some(run_id.as_str()), wake.started)?;
                    let started_event = serde_json::to_value(&wake.started)?;
                    harness_store::metering::project_event_in_tx(tx, sid.as_str(), "run.started",
                        Some(run_id.as_str()), &started_event["data"], now_ms)?;
                }
            }
            let mut max_gseq: u64 = tx.query_row(
                "SELECT COALESCE(MAX(gseq), 0) FROM event",
                (),
                |r| r.get::<_, i64>(0),
            )? as u64;

            // Pre-compute tentative seq -> SQLite-assigned stream.last_seq mapping (never remapping prior
            // window seqs or already-persisted session event seqs) so `evidence_seq` pointing to a tentative
            // in-turn message seq resolves to its real SQLite seq without hijacking existing event seqs.
            let mut existing_seqs: BTreeSet<u64> = prior_messages.iter().map(|m| m.seq).collect();
            if !notes.is_empty() || messages.iter().any(|m| !m.extracted_notes.is_empty()) {
                existing_seqs.extend(harness_store::part_compaction::session_seqs(
                    tx,
                    sid.as_str(),
                    u64::MAX,
                )?);
            }
            let mut seq_remap: BTreeMap<u64, u64> = BTreeMap::new();
            for (idx, msg) in messages.iter().enumerate() {
                let assigned = next_seq + 1 + idx as u64;
                if msg.seq != assigned && !existing_seqs.contains(&msg.seq) {
                    seq_remap.insert(msg.seq, assigned);
                }
            }
            if !seq_remap.is_empty() {
                for msg in messages.iter_mut() {
                    for note in &mut msg.extracted_notes {
                        if let Some(ev) = note.evidence_seq {
                            if let Some(&mapped) = seq_remap.get(&ev) {
                                note.evidence_seq = Some(mapped);
                            }
                        }
                    }
                }
                for note in notes.iter_mut() {
                    if let Some(ev) = note.evidence_seq {
                        if let Some(&mapped) = seq_remap.get(&ev) {
                            note.evidence_seq = Some(mapped);
                        }
                    }
                }
            }

            for msg in messages.iter_mut() {
                append_canonical_message!(tx, tx_root_dir, sid, run_id, now_ms, next_seq, max_gseq, events_out, msg);
            }

            for note in &notes {
                next_seq += 1;
                let ev_id = next_uid("ev-note");
                let ev = PersistentEvent::NoteRecorded {
                    note_id: NoteId(note.id.clone()),
                    session_id: sid.clone(),
                    kind: note.kind.clone(),
                    task_key: note.task_key.clone(),
                    status: note.status.clone(),
                    content: note.content.clone(),
                    evidence_seq: note.evidence_seq,
                    evidence_status: messages.iter().flat_map(|m|&m.extracted_notes).find(|n|n.content==note.content && n.task_key==note.task_key).and_then(|n|n.evidence_status.clone()),
                    is_pinned: note.is_pinned,
                    source: NoteSource::InlineNote,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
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
                events_out.push((next_seq, ev));

                if let Some(existing) = tower_state.notes.iter_mut().find(|n| n.id == note.id) {
                    *existing = note.clone();
                } else {
                    tower_state.notes.push(note.clone());
                }
            }

            if let Some(pf_status) = preflight_status {
                let workspace_id: String = tx.query_row(
                    "SELECT workspace_id FROM session WHERE id = ?1",
                    (sid.as_str(),),
                    |r| r.get(0),
                )?;
                next_seq += 1;
                let ev_id = next_uid("ev-preflight");
                let ev = PersistentEvent::PreflightChecked {
                    call_id: CallId(next_uid("call-pf")),
                    workspace_id: WorkspaceId(workspace_id),
                    // The turn aggregate only carries overall status; skipped is not evidence of a syntax check.
                    tier1_syntax_passed: pf_status == PreflightCompileStatus::Passed,
                    // A failed aggregate is already carried by tier2_compile_status.
                    tier1_syntax_failed: false,
                    tier2_compile_status: pf_status,
                    diagnostics_summary: None,
                    duration_ms: 0,
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                events_out.push((next_seq, ev));
            }

            if let Some(ref mark_cp_id) = mark_tx_start_cp_id {
                next_seq += 1;
                let ev_id = next_uid("ev-tx-start");
                let ev = PersistentEvent::SessionChanged {
                    session_id: sid.clone(),
                    patch: json!({ "tx_start_checkpoint_id": mark_cp_id.0 }),
                    revision_reason: "tx_start_marked".to_string(),
                };
                let gseq = append_persistent_event_in_tx!(
                    tx,
                    sid.as_str(),
                    next_seq,
                    ev_id.as_str(),
                    now_ms,
                    None::<&str>,
                    Some(run_id.as_str()),
                    ev
                )?;
                max_gseq = max_gseq.max(gseq);
                tx.execute(
                    "UPDATE checkpoint SET is_tx_start = 1 WHERE id = ?1 AND session_id = ?2",
                    (mark_cp_id.as_str(), sid.as_str()),
                )?;
                events_out.push((next_seq, ev));
            }

            // 写入 CheckpointSealed + ContextSpecPayload（含完整窗口历史，保证重启/回退精确恢复）。
            let mut full_window = prior_messages;
            for msg in &messages {
                if let Some(existing) = full_window.iter_mut().find(|m| m.id == msg.id) {
                    *existing = msg.clone();
                } else {
                    full_window.push(msg.clone());
                }
            }
            let effective_tx_start = mark_tx_start_cp_id
                .clone()
                .or_else(|| if is_tx_start { Some(cp_id.clone()) } else { None });
            let spec = build_context_spec_payload(
                &tower_state,
                ContextActivationReason::Initial,
                full_window,
                None,
                Some(next_seq),
                Some(max_gseq),
                effective_tx_start.clone(),
                last_cache_activity_ms,
                last_canonical_input_usage,
            );
            let spec_bytes = serde_json::to_vec(&spec)?;
            let spec_ref = insert_blob_in_tx!(
                tx,
                tx_root_dir,
                &spec_bytes,
                "application/json",
                now_ms
            )?;

            next_seq += 1;
            let cp_through_seq = next_seq;
            let cp_ev_id = next_uid("ev-ckpt-turn");
            let cp_ev = PersistentEvent::CheckpointSealed {
                checkpoint_id: cp_id.clone(),
                through_seq: cp_through_seq,
                context_hash: spec_ref.blake3.clone(),
                backend_checkpoint_ref: backend_ref.clone(),
                file_change_cut: max_gseq.to_string(),
                is_tx_start,
            };
            let cp_gseq = append_persistent_event_in_tx!(
                tx,
                sid.as_str(),
                cp_through_seq,
                cp_ev_id.as_str(),
                now_ms,
                None::<&str>,
                Some(run_id.as_str()),
                cp_ev
            )?;
            events_out.push((cp_through_seq, cp_ev));

            tx.execute(
                "INSERT INTO checkpoint (
                    id, session_id, through_seq, through_gseq, epoch_no,
                    basis_checkpoint_id, context_spec_hash, context_hash,
                    file_change_cut, is_tx_start, has_applied_writes, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    cp_id.as_str(),
                    sid.as_str(),
                    cp_through_seq as i64,
                    cp_gseq as i64,
                    epoch_no as i64,
                    spec_ref.blake3.as_str(),
                    spec_ref.blake3.as_str(),
                    max_gseq as i64,
                    i64::from(is_tx_start),
                    i64::from(has_applied_writes),
                    now_ms,
                ),
            )?;

            tx.execute(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                (cp_through_seq as i64, sid.as_str()),
            )?;
            if let Some(ref tx_cp_id) = effective_tx_start {
                tx.execute(
                    "UPDATE session SET active_checkpoint_id = ?1, tx_start_checkpoint_id = ?2, updated_at_ms = ?3 WHERE id = ?4",
                    (cp_id.as_str(), tx_cp_id.as_str(), now_ms, sid.as_str()),
                )?;
            } else {
                tx.execute(
                    "UPDATE session SET active_checkpoint_id = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    (cp_id.as_str(), now_ms, sid.as_str()),
                )?;
            }

            let entry = CheckpointEntry {
                checkpoint_id: cp_id,
                through_seq: cp_through_seq,
                through_gseq: cp_gseq,
                epoch_no,
                file_change_cut: max_gseq,
                is_tx_start,
                context_hash: spec_ref.blake3,
                backend_checkpoint_ref: backend_ref,
                has_applied_writes,
                preflight_status,
            };

            let pause_wakes = notification.as_ref().is_some_and(|wake| wake.pause_wakes);
            let pause_key = format!("job_wake_paused:{sid}");
            if pause_wakes {
                // A fresh provider-fault pause re-arms a pause that quota recovery had taken over ('"quota"').
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true') ON CONFLICT(key) DO UPDATE SET value_json='true'", [&pause_key])?;
            }
            let deferred = deferred_job_receipts.as_ref().map(|(message_id, ids)| (Some(message_id), ids));
            let automatic = notification.as_ref().map(|wake| (None, &wake.ids));
            for (message_id, id) in automatic.into_iter().chain(deferred).flat_map(|(message_id, ids)| ids.iter().map(move |id| (message_id, id))) {
                // A failed wake still establishes the file checkpoint, but must not
                // acknowledge model delivery. Later delivery does not move that cutoff.
                let mut q = tx.prepare("SELECT json_extract(n.payload,'$.job_id') FROM job_notification n JOIN job j
                    ON j.id=json_extract(n.payload,'$.job_id') AND j.session_id=n.session_id
                    WHERE n.id=?1 AND n.session_id=?2 AND n.kind='job.bridge' AND n.delivered_at IS NULL
                      AND COALESCE(json_extract(j.result_json,'$.attribution'),'')<>'assigned'")?;
                let mut rows = q.query((id, sid.as_str()))?;
                let job_id: Option<String> = rows.next()?.map(|row| row.get(0)).transpose()?;
                if let Some(job_id) = job_id {
                    tx.execute(ATTRIBUTE_JOB_CHANGES, (&job_id, sid.as_str(), max_gseq))?;
                    tx.execute(
                        "UPDATE job SET result_json=json_set(result_json,
                         '$.attribution','assigned','$.notification_run_id',?3,'$.checkpoint_id',?4)
                         WHERE id=?1 AND session_id=?2 AND result_json IS NOT NULL",
                        (&job_id, sid.as_str(), run_id.as_str(), entry.checkpoint_id.as_str()),
                    )?;
                }
                if !pause_wakes {
                    if let Some(message_id) = message_id {
                        harness_store::job_notifications::mark_deferred_job_notification_delivered(tx, sid.as_str(), id, now_ms, message_id.as_str())?;
                    } else {
                        let parked = if notification.as_ref().is_some_and(|wake| wake.quota_recovery_scheduled) {
                            // Keep ordinary job results for a real user turn. A rejected quota
                            // notice is superseded by the already-persisted recovery.
                            tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
                                WHERE id=?1 AND session_id=?2 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'", (id, sid.as_str()))? != 0
                        } else { false };
                        if !parked { harness_store::mark_job_notification_delivered_in_tx(tx, id, now_ms)?; }
                    }
                }
            }
            let job_wakes_resumed = deferred_job_receipts.is_some() && tx.execute("DELETE FROM meta WHERE key=?1", [&pause_key])? != 0;
            if job_wakes_resumed {
                harness_store::job_notifications::settle_consumed_quota_resumes_in_tx(tx, sid.as_str(), now_ms)?;
                // Rows left over from the paused backlog stay queued for the next real input.
                // A new result enqueued after this transaction can use the normal wake path.
                tx.execute("UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
                    WHERE session_id=?1 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'
                      AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0)", [sid.as_str()])?;
            }
            if let Some(wake) = notification {
                let mut finished = wake.finished;
                if let PersistentEvent::RunFinished { status, usage, .. } = &mut finished {
                    harness_store::metering::project_event_in_tx(tx, sid.as_str(), "run.finished",
                        Some(run_id.as_str()), &json!({"status":status}), now_ms)?;
                    *usage = harness_store::metering::summarize_run_usage_in_tx(tx, run_id.as_str())?;
                }
                next_seq += 1;
                let event_id = next_uid("ev-wake-finish");
                append_persistent_event_in_tx!(tx, sid.as_str(), next_seq, event_id.as_str(), now_ms,
                    None::<&str>, Some(run_id.as_str()), finished)?;
                tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (sid.as_str(), next_seq))?;
                tx.execute("UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e
                    WHERE e.stream_id=?1 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f
                    WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,
                    updated_at_ms=?2 WHERE id=?1 AND state IN ('idle','running')", (sid.as_str(), now_ms))?;
                events_out.push((next_seq, finished));
            }
            Ok((next_seq, events_out, messages, notes, entry, job_wakes_resumed))
        })?;

    req.messages = updated_messages;
    req.extracted_notes = updated_notes;
    Ok(TurnCommitOutcome { job_wakes_resumed, final_seq, checkpoint: sealed_cp, persisted_events })
}

#[test]
fn a_finished_job_claims_its_files_without_reading_the_whole_change_log() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    store.write_with(|tx, _| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES('s','w','test','test','one','{}','{}','{}','running',1,1);
            INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                VALUES('origin','s',1,'med','test','one','medium','running','{}','{}',1);
            INSERT INTO job(id,session_id,parent_run_id,kind,state,spec_json,created_at_ms,updated_at_ms)
                VALUES('known','s','origin','run_code','succeeded','{}',1,1),('no-origin','s',NULL,'run_code','succeeded','{}',1,1);")?;
        Ok(())
    }).unwrap();
    let write = |job: &str, path: &str| {
        store
            .record_file_change_with_origin(
                harness_store::RecordFileChangeRequest {
                    change_id: ChangeId::new(path),
                    workspace_id: WorkspaceId::new("w"),
                    session_id: SessionId::new("s"),
                    call_id: None,
                    source_checkpoint_id: None,
                    path_display: path.into(),
                    path_key: path.into(),
                    operation: "create".into(),
                    before_bytes: None,
                    after_bytes: Some(b"x".to_vec()),
                    unified_diff: String::new(),
                    phase: "applied".into(),
                    event_id: harness_types::EventId::new(format!("ev-{path}")),
                    at_ms: 1,
                },
                Some((harness_types::JobId::new(job), RunId::new("origin"))),
            )
            .unwrap();
    };
    write("no-origin", "before.txt");
    store
        .write_with(|tx, _| {
            tx.execute_batch(
                "UPDATE stream SET last_seq=last_seq+1 WHERE id='s';
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                SELECT 'started','s',last_seq,'run.started',1,1,'origin','{}' FROM stream WHERE id='s';",
            )?;
            Ok(())
        })
        .unwrap();
    write("known", "own.txt");
    write("no-origin", "after.txt");

    let plan: String = store
        .read_with(|c| {
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {ATTRIBUTE_JOB_CHANGES}"))?;
            let rows = q.query_map(("known", "s", 1), |r| r.get::<_, String>(3))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?.join("\n"))
        })
        .unwrap();
    assert!(plan.contains("part_ref_file_prepared") && !plan.contains("SCAN"), "{plan}");

    store
        .write_with(|tx, _| {
            tx.execute(ATTRIBUTE_JOB_CHANGES, ("known", "s", 100))?;
            tx.execute(ATTRIBUTE_JOB_CHANGES, ("no-origin", "s", 200))?;
            Ok(())
        })
        .unwrap();
    let claimed: Vec<(String, Option<i64>)> = store
        .read_with(|c| {
            let mut q = c.prepare("SELECT path_key,attributed_gseq FROM file_change ORDER BY prepared_gseq")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(
        claimed,
        [("before.txt".into(), Some(200)), ("own.txt".into(), Some(100)), ("after.txt".into(), Some(200))]
    );
}

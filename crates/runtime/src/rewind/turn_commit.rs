use harness_store::{job_notifications, metering};

use crate::input_dispatch::DispatchPhase;

use super::*;

/// Commit turn messages, extracted notes, and a sealed checkpoint in one single-write transaction.
pub fn persist_turn_commit(store: &Store, req: &mut StoreTurnCommitRequest) -> Result<TurnCommitOutcome, RuntimeError> {
    persist_turn_commit_with_notifications(store, req, None, None)
}

pub(crate) struct NotificationTurnCommit {
    pub ids: Vec<String>,
    pub started: PersistentEvent,
    pub finished: PersistentEvent,
    pub pause: Option<job_notifications::WakePause>,
    pub quota_recovery_scheduled: bool,
}

// A job writes files only once the turn that launched it has begun, so its changes are looked for
// from there on instead of from the first row of the change log. Without a known turn, read it all.
const ATTRIBUTE_JOB_CHANGES: &str = "UPDATE file_change SET attributed_gseq=?3 WHERE phase='applied'
    AND prepared_gseq>=COALESCE((SELECT MIN(gseq) FROM event WHERE run_id=(SELECT parent_run_id FROM job WHERE id=?1)),0)
    AND json_extract(metadata_json,'$.bridge_job_id')=?1
    AND EXISTS(SELECT 1 FROM event WHERE gseq=file_change.prepared_gseq AND stream_id IN (?2,'global'))";

/// Stores what a step did to its inputs, independently of the run's eventual checkpoint. No file cut, synthetic
/// assistant message, epoch transition, or second usage entry.
pub(crate) fn persist_input_dispatch(
    store: &Store,
    sid: SessionId,
    run_id: RunId,
    mut messages: Vec<Message>,
    records: Vec<(harness_types::InputId, MessageId)>,
    step_id: harness_types::StepId,
    phase: DispatchPhase,
    mut notes: Vec<harness_types::NoteTag>,
) -> Result<(Vec<Message>, Vec<PersistentEvent>, u64, Vec<harness_types::NoteTag>), StoreError> {
    let change = change_session(store, &sid, clock::now_ms(), move |session| {
        session.run_id = Some(run_id.clone());
        let mut segment_ref = None;
        match phase {
            DispatchPhase::Claim => segment_ref = Some(session.put_json(&serde_json::to_vec(&messages)?)?),
            DispatchPhase::Commit => store_step(session, &step_id, &mut messages, &mut notes)?,
            DispatchPhase::Uncertain => {}
        }
        for (input_id, message_id) in records {
            let (run_id, step_id) = (run_id.clone(), step_id.clone());
            session.append(match phase {
                DispatchPhase::Claim => PersistentEvent::InputDispatching {
                    input_id,
                    run_id,
                    message_id,
                    step_id,
                    segment_ref: segment_ref.clone().expect("claim has segment"),
                },
                DispatchPhase::Commit => PersistentEvent::InputDelivered {
                    input_id,
                    run_id,
                    effective_at: harness_types::events::EffectiveAt::NextStep,
                    message_id: Some(message_id),
                    step_id: Some(step_id),
                    backend_ack_ref: None,
                },
                DispatchPhase::Uncertain => PersistentEvent::InputUncertain { input_id, run_id, step_id },
            })?;
        }
        Ok((messages, session.last_seq(), notes))
    });
    let ((messages, last_seq, notes), events) = change?;
    Ok((messages, events.into_iter().map(|(_, event)| event).collect(), last_seq, notes))
}

fn store_step(
    session: &mut SessionTx<'_, '_>,
    step_id: &harness_types::StepId,
    messages: &mut [Message],
    notes: &mut [harness_types::NoteTag],
) -> Result<(), StoreError> {
    let cited = notes.iter_mut().map(|note| &mut note.evidence_seq).collect();
    renumber_citations(session, messages, cited, BTreeSet::new())?;
    for msg in messages {
        session.store_message(msg)?;
    }
    for (n, note) in (1..).zip(notes) {
        let entry = LedgerNoteEntry {
            id: format!("note-{}-{n}", step_id.0),
            kind: note.kind.clone(),
            task_key: note.task_key.clone(),
            status: note.status.clone(),
            content: note.content.clone(),
            evidence_seq: note.evidence_seq,
            is_pinned: false,
        };
        session.store_note(&entry, note.evidence_status.clone(), NoteSource::InlineNote)?;
    }
    Ok(())
}

/// Notes cite the messages of their own turn by the numbers the runtime expected for them. The store is about to
/// number these messages, so the citations move along. A number in use belongs to something older and stays.
fn renumber_citations(
    session: &SessionTx<'_, '_>,
    messages: &mut [Message],
    notes: Vec<&mut Option<u64>>,
    mut in_use: BTreeSet<u64>,
) -> Result<(), StoreError> {
    if notes.is_empty() && messages.iter().all(|msg| msg.extracted_notes.is_empty()) {
        return Ok(());
    }
    let sid = session.session_id.as_str();
    in_use.extend(harness_store::part_compaction::session_seqs(session.tx, sid, u64::MAX)?);
    let mut stored =
        session.tx.prepare("SELECT finalized_seq FROM message WHERE session_id = ?1 AND finalized_seq > 0")?;
    for seq in stored.query_map([sid], |row| row.get::<_, u64>(0))? {
        in_use.insert(seq?);
    }

    let mut moved = BTreeMap::new();
    for (msg, seq) in messages.iter().zip(session.last_seq() + 1..) {
        if msg.seq != seq && !in_use.contains(&msg.seq) {
            moved.insert(msg.seq, seq);
        }
    }
    let in_messages = messages.iter_mut().flat_map(|msg| &mut msg.extracted_notes).map(|note| &mut note.evidence_seq);
    for cited in in_messages.chain(notes) {
        if let Some(seq) = cited.and_then(|seq| moved.get(&seq)) {
            *cited = Some(*seq);
        }
    }
    Ok(())
}

pub(crate) fn persist_turn_commit_with_notifications(
    store: &Store,
    req: &mut StoreTurnCommitRequest,
    notification: Option<NotificationTurnCommit>,
    deferred_job_receipts: Option<(MessageId, Vec<String>)>,
) -> Result<TurnCommitOutcome, RuntimeError> {
    let window = WindowRefs::of(store, &req.session_id, &req.prior_window_messages)?;
    let window_seqs = req.prior_window_messages.iter().map(|msg| msg.seq).collect();
    // Only observed tool-closed subscription anchors are persisted.
    let anchor_key = format!("backend_anchor:{}:{}", req.session_id, req.run_id);
    let anchor: Option<Value> = store.read_with(|conn| meta::get(conn, &anchor_key))?;
    let backend_ref = anchor.and_then(|record| record["anchor"].as_str().map(str::to_owned));

    // The transaction works on its own copy: the request only changes when the turn is stored.
    let prior_window = std::mem::take(&mut req.prior_window_messages);
    let mut turn = req.clone();
    req.prior_window_messages = prior_window;

    let change = change_session(store, &req.session_id, req.at_ms, move |session| {
        session.run_id = Some(turn.run_id.clone());
        store_cache_activity(session, &turn)?;
        if let Some(wake) = &notification {
            store_missing_run_start(session, &wake.started)?;
        }

        let cited = turn.extracted_notes.iter_mut().map(|note| &mut note.evidence_seq).collect();
        renumber_citations(session, &mut turn.messages, cited, window_seqs)?;
        for msg in &mut turn.messages {
            session.store_message(msg)?;
        }
        store_turn_notes(session, &mut turn)?;
        if let Some(status) = turn.preflight_status {
            store_preflight(session, status)?;
        }
        if let Some(checkpoint) = &turn.mark_tx_start_checkpoint_id {
            mark_tx_start(session, checkpoint)?;
        }

        let sealed = seal_turn(session, &turn, window, backend_ref)?;
        let wakes_resumed =
            settle_job_notifications(session, &sealed, notification.as_ref(), deferred_job_receipts.as_ref())?;
        if let Some(wake) = notification {
            finish_wake(session, wake.finished)?;
        }
        Ok((turn, sealed, wakes_resumed, session.last_seq()))
    });
    let ((turn, checkpoint, job_wakes_resumed, final_seq), persisted_events) = change?;

    req.messages = turn.messages;
    req.extracted_notes = turn.extracted_notes;
    Ok(TurnCommitOutcome { job_wakes_resumed, final_seq, checkpoint, persisted_events })
}

/// Remembers when the last backend used its prompt cache and when that cache expires.
fn store_cache_activity(session: &SessionTx<'_, '_>, turn: &StoreTurnCommitRequest) -> Result<(), StoreError> {
    let mut native_items = turn.messages.iter().rev().flat_map(|msg| msg.native_items.iter().rev());
    let backend = native_items.find(|item| item.kind == "request_backend");
    let (Some(at_ms), Some(backend)) = (turn.last_cache_activity_ms, backend) else { return Ok(()) };
    let ttl_ms = backend.payload["ttl_secs"].as_u64().unwrap_or(0).saturating_mul(1000).min(i64::MAX as u64) as i64;
    let record = json!({
        "provider_id": backend.payload["provider_id"], "kind": backend.payload["kind"],
        "at_ms": at_ms, "expires_at_ms": at_ms.saturating_add(ttl_ms),
    });
    meta::set(session.tx, &format!("cache_activity:{}", session.session_id), &record)
}

/// Provider ingress usually persists run.started. Early failures may not reach it.
fn store_missing_run_start(session: &mut SessionTx<'_, '_>, started: &PersistentEvent) -> Result<(), StoreError> {
    let (tx, sid, run_id) = (session.tx, session.session_id.clone(), session.run_id.clone());
    let run_id = run_id.as_ref().map(|id| id.as_str());
    let stored: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.started')",
        (sid.as_str(), run_id),
        |row| row.get(0),
    )?;
    if stored {
        return Ok(());
    }
    // The turn already has this event among its own.
    let event = serde_json::to_value(started)?;
    session.append_unreported("run.started", &event["data"])?;
    metering::project_event_in_tx(tx, sid.as_str(), "run.started", run_id, &event["data"], session.at_ms)
}

fn store_turn_notes(session: &mut SessionTx<'_, '_>, turn: &mut StoreTurnCommitRequest) -> Result<(), StoreError> {
    for note in &turn.extracted_notes {
        let mut tags = turn.messages.iter().flat_map(|msg| &msg.extracted_notes);
        let tag = tags.find(|tag| tag.content == note.content && tag.task_key == note.task_key);
        session.store_note(note, tag.and_then(|tag| tag.evidence_status.clone()), NoteSource::InlineNote)?;
        match turn.tower_state.notes.iter_mut().find(|known| known.id == note.id) {
            Some(known) => *known = note.clone(),
            None => turn.tower_state.notes.push(note.clone()),
        }
    }
    Ok(())
}

fn store_preflight(session: &mut SessionTx<'_, '_>, status: PreflightCompileStatus) -> Result<(), StoreError> {
    let workspace_id: String = session.tx.query_row(
        "SELECT workspace_id FROM session WHERE id = ?1",
        [session.session_id.as_str()],
        |row| row.get(0),
    )?;
    session.append(PersistentEvent::PreflightChecked {
        call_id: CallId(next_uid("call-pf")),
        workspace_id: WorkspaceId(workspace_id),
        // The turn aggregate only carries overall status; skipped is not evidence of a syntax check.
        tier1_syntax_passed: status == PreflightCompileStatus::Passed,
        // A failed aggregate is already carried by tier2_compile_status.
        tier1_syntax_failed: false,
        tier2_compile_status: status,
        diagnostics_summary: None,
        duration_ms: 0,
    })?;
    Ok(())
}

fn mark_tx_start(session: &mut SessionTx<'_, '_>, checkpoint: &CheckpointId) -> Result<(), StoreError> {
    session.append(PersistentEvent::SessionChanged {
        session_id: session.session_id.clone(),
        patch: json!({ "tx_start_checkpoint_id": checkpoint.0 }),
        revision_reason: "tx_start_marked".to_string(),
    })?;
    session.tx.execute(
        "UPDATE checkpoint SET is_tx_start = 1 WHERE id = ?1 AND session_id = ?2",
        (checkpoint.as_str(), session.session_id.as_str()),
    )?;
    Ok(())
}

fn seal_turn(
    session: &mut SessionTx<'_, '_>,
    turn: &StoreTurnCommitRequest,
    mut window: WindowRefs,
    backend_ref: Option<String>,
) -> Result<CheckpointEntry, StoreError> {
    // The checkpoint keeps the exact window, so that a restart or a revert restores it.
    window.add_stored(session.events());
    let marked = turn.mark_tx_start_checkpoint_id.clone();
    let tx_start = marked.or_else(|| turn.is_tx_start.then(|| turn.checkpoint_id.clone()));
    let file_change_cut = session.latest_gseq()?;
    let spec = build_context_spec_payload(
        &turn.tower_state,
        ContextActivationReason::Initial,
        Vec::new(),
        None,
        Some(session.last_seq()),
        Some(file_change_cut),
        tx_start.clone(),
        turn.last_cache_activity_ms,
        turn.last_canonical_input_usage,
    );
    let context_hash = session.put_json(&window.spec_bytes(&spec)?)?.blake3;
    let (id, epoch_no) = (turn.checkpoint_id.clone(), turn.tower_state.epoch_no);
    let entry = CheckpointEntry {
        is_tx_start: turn.is_tx_start,
        backend_checkpoint_ref: backend_ref,
        has_applied_writes: turn.has_applied_writes,
        preflight_status: turn.preflight_status,
        ..CheckpointEntry::unsealed(id, epoch_no, context_hash, file_change_cut)
    };
    let sealed = session.seal_checkpoint(entry, None)?;
    window.store_missing(session, &sealed.checkpoint_id)?;
    // An open file transaction goes on unless this turn starts a new one.
    session.tx.execute(
        "UPDATE session SET active_checkpoint_id=?1, tx_start_checkpoint_id=COALESCE(?2, tx_start_checkpoint_id),
                            updated_at_ms=?3 WHERE id=?4",
        (
            sealed.checkpoint_id.as_str(),
            tx_start.as_ref().map(|id| id.as_str()),
            session.at_ms,
            session.session_id.as_str(),
        ),
    )?;
    Ok(sealed)
}

/// Settles the job results this turn was started for or picked up. Returns whether paused wakes run again.
fn settle_job_notifications(
    session: &SessionTx<'_, '_>,
    sealed: &CheckpointEntry,
    wake: Option<&NotificationTurnCommit>,
    deferred: Option<&(MessageId, Vec<String>)>,
) -> Result<bool, StoreError> {
    let (tx, sid, at_ms) = (session.tx, session.session_id.as_str(), session.at_ms);
    let pause = wake.and_then(|wake| wake.pause);
    let pause_key = format!("job_wake_paused:{sid}");
    if let Some(pause) = pause {
        // A fresh provider-fault pause re-arms a pause that quota recovery had taken over ('"quota"').
        job_notifications::pause_wakes_in_tx(tx, sid, pause)?;
    } else if wake.is_some() {
        job_notifications::forget_wake_failures_in_tx(tx, sid)?;
    }

    let automatic = wake.into_iter().flat_map(|wake| wake.ids.iter().map(|id| (None, id)));
    let picked_up = deferred.into_iter().flat_map(|(message, ids)| ids.iter().map(move |id| (Some(message), id)));
    for (message_id, id) in automatic.chain(picked_up) {
        // A failed wake still establishes the file checkpoint, but must not
        // acknowledge model delivery. Later delivery does not move that cutoff.
        attribute_job_changes(session, id, sealed)?;
        if pause.is_some() {
            continue;
        }
        if let Some(message_id) = message_id {
            job_notifications::mark_deferred_job_notification_delivered(tx, sid, id, at_ms, message_id.as_str())?;
            continue;
        }
        // Keep ordinary job results for a real user turn. A rejected quota
        // notice is superseded by the already-persisted recovery.
        let parked = wake.is_some_and(|wake| wake.quota_recovery_scheduled)
            && tx.execute(
                "UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
                 WHERE id=?1 AND session_id=?2 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'",
                (id, sid),
            )? != 0;
        if !parked {
            harness_store::mark_job_notification_delivered_in_tx(tx, id, at_ms)?;
        }
    }

    let resumed = deferred.is_some() && meta::delete(tx, &pause_key)?;
    if resumed {
        job_notifications::forget_wake_failures_in_tx(tx, sid)?;
        job_notifications::settle_consumed_quota_resumes_in_tx(tx, sid, at_ms)?;
        // Rows left over from the paused backlog stay queued for the next real input.
        // A new result enqueued after this transaction can use the normal wake path.
        tx.execute(
            "UPDATE job_notification SET payload=json_set(payload,'$.deferred_until_user',json('true'))
             WHERE session_id=?1 AND delivered_at IS NULL AND kind NOT LIKE 'quota.%'
               AND NOT COALESCE(json_extract(payload,'$.deferred_until_user'),0)",
            [sid],
        )?;
    }
    Ok(resumed)
}

/// Counts the files a finished background job wrote among the changes before this checkpoint, once.
fn attribute_job_changes(
    session: &SessionTx<'_, '_>,
    notification_id: &str,
    sealed: &CheckpointEntry,
) -> Result<(), StoreError> {
    let (tx, sid) = (session.tx, session.session_id.as_str());
    let job_id: Option<String> = tx
        .query_row(
            "SELECT json_extract(n.payload,'$.job_id') FROM job_notification n JOIN job j
                 ON j.id=json_extract(n.payload,'$.job_id') AND j.session_id=n.session_id
             WHERE n.id=?1 AND n.session_id=?2 AND n.kind='job.bridge' AND n.delivered_at IS NULL
               AND COALESCE(json_extract(j.result_json,'$.attribution'),'')<>'assigned'",
            (notification_id, sid),
            |row| row.get(0),
        )
        .optional()?;
    let Some(job_id) = job_id else { return Ok(()) };
    tx.execute(ATTRIBUTE_JOB_CHANGES, (&job_id, sid, sealed.file_change_cut))?;
    tx.execute(
        "UPDATE job SET result_json=json_set(result_json,
             '$.attribution','assigned','$.notification_run_id',?3,'$.checkpoint_id',?4)
         WHERE id=?1 AND session_id=?2 AND result_json IS NOT NULL",
        (&job_id, sid, session.run_id.as_ref().map(|id| id.as_str()), sealed.checkpoint_id.as_str()),
    )?;
    Ok(())
}

/// Ends a run that a job result had started: its usage, its last event and the state of the session.
fn finish_wake(session: &mut SessionTx<'_, '_>, mut finished: PersistentEvent) -> Result<(), StoreError> {
    let (tx, sid, at_ms) = (session.tx, session.session_id.clone(), session.at_ms);
    if let (PersistentEvent::RunFinished { status, usage, .. }, Some(run_id)) = (&mut finished, &session.run_id) {
        let payload = json!({ "status": status });
        metering::project_event_in_tx(tx, sid.as_str(), "run.finished", Some(run_id.as_str()), &payload, at_ms)?;
        *usage = metering::summarize_run_usage_in_tx(tx, run_id.as_str())?;
    }
    session.append(finished)?;
    tx.execute(
        "UPDATE session SET active_tier=baseline_tier,state=CASE WHEN EXISTS(SELECT 1 FROM event e
             WHERE e.stream_id=?1 AND e.type='run.started' AND NOT EXISTS(SELECT 1 FROM event f
             WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id AND f.type='run.finished')) THEN 'running' ELSE 'idle' END,
             updated_at_ms=?2 WHERE id=?1 AND state IN ('idle','running')",
        (sid.as_str(), at_ms),
    )?;
    Ok(())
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

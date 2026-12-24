//! The outcome of a run: its events, its answer with the notes in it, and its terminal event.

use super::*;
use harness_store::event_log::{append_in_tx, NewEvent};

pub(in crate::runtime_bridge) fn finalize_turn_outcome(
    dispatcher: &Dispatcher,
    store: &Store,
    registry: &Arc<ProviderRegistry>,
    sid: &str,
    run_id_str: &str,
    features: &HarnessFeatures,
    outcome: &mut harness_runtime::TurnOutcome,
    pending_guard: PendingSubmission,
    terminal_committed: bool,
    delegation_partial: Option<&str>,
) -> Result<()> {
    let (msg_id, already_started, partial_text) =
        registry.take_message_id(run_id_str).unwrap_or_else(|| (format!("msg_{run_id_str}"), false, String::new()));
    if outcome.status != RunStatus::Succeeded {
        if let Some(text) = delegation_partial {
            outcome.assistant_text = text.to_owned();
        } else if !partial_text.is_empty() {
            outcome.assistant_text = partial_text;
        }
    }

    for ev in &outcome.events {
        if matches!(ev,PersistentEvent::EffortChanged{reason,..} if reason=="SLUMP_GUARD_ESCALATED") {
            continue;
        }
        if matches!(
            ev,
            PersistentEvent::MessageFinalized { .. }
                | PersistentEvent::InputDelivered { .. }
                | PersistentEvent::InputUncertain { .. }
                | PersistentEvent::NoteRecorded { .. }
                | PersistentEvent::CheckpointSealed { .. }
                | PersistentEvent::ContextActivated { .. }
                | PersistentEvent::ChapterSealed { .. }
                | PersistentEvent::PreflightChecked { .. }
                | PersistentEvent::RunFinished { .. }
        ) || matches!(
            ev,
            PersistentEvent::SessionChanged { revision_reason, .. }
                if revision_reason == "tx_start_marked"
        ) {
            continue;
        }
        if (already_started || terminal_committed) && matches!(ev, PersistentEvent::RunStarted { .. }) {
            continue;
        }
        if let Err(e) = commit_persistent_event(dispatcher, sid, Some(run_id_str), ev) {
            record_runtime_error(dispatcher, sid, Some(run_id_str), "run.event", &e.to_string());
        }
    }

    // The turn could not be stored and lives only in this process; the user must know a restart drops it.
    for warning in &outcome.warnings {
        if let harness_types::events::EphemeralNotification::ServerWarning { code, message } = warning {
            if code == "TURN_PERSIST_SKIPPED" {
                append_observed_event(
                    dispatcher,
                    sid,
                    "provider.warning",
                    Some(run_id_str),
                    json!({"code":code,"message":message}),
                    None,
                    auth::now_ms(),
                );
            }
        }
    }

    if outcome.status == RunStatus::Succeeded {
        if let Err(error) = quota_automation::recover_after_success(registry, store, sid, run_id_str) {
            eprintln!("could not lift quota cooldown after a successful turn in {sid}: {error}");
        }
    }

    let has_final_assistant = outcome.events.iter().any(|e| {
        matches!(e, PersistentEvent::MessageFinalized { role: Role::Assistant, message_id, .. }
            if delegation_partial.is_none() || message_id.as_str() == msg_id)
    });
    // Actor message events are returned only after their transaction commits.
    let interrupted_assistant_committed = matches!(outcome.status, RunStatus::Cancelled | RunStatus::Failed)
        && outcome.events.iter().any(|e| {
            matches!(e,
            PersistentEvent::MessageFinalized { role: Role::Assistant, message_id, .. }
                if message_id.as_str() == msg_id)
        });
    if interrupted_assistant_committed
        || ((terminal_committed || outcome.status == RunStatus::Succeeded) && has_final_assistant)
        || (outcome.status != RunStatus::Succeeded && delegation_partial == Some(""))
    {
        let _ = dispatcher.clear_live_message(sid, &msg_id);
        return finish_turn(dispatcher, sid, run_id_str, outcome, pending_guard, terminal_committed);
    }

    // Only a note refers to other events. Most replies have none, and a long session has many events.
    let has_notes = features.enable_inline_notes && outcome.assistant_text.contains("<note");
    let valid_seqs = if has_notes { load_session_seqs(store, sid) } else { BTreeSet::new() };
    let mut note_res = extract_notes_with_seqs(&outcome.assistant_text, features, &valid_seqs);
    let mut attribute_diagnostics = Vec::new();
    for note in &mut note_res.notes {
        if !matches!(note.kind.as_str(), "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice") {
            attribute_diagnostics.push(format!("INVALID_NOTE_KIND: {} -> progress", note.kind));
            note.kind = "progress".to_owned();
        }
        if let Some(status) = note.status.as_deref() {
            if status == "completed" {
                attribute_diagnostics.push("NORMALIZED_NOTE_STATUS: completed -> done".to_owned());
                note.status = Some("done".to_owned());
            } else if !matches!(status, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence") {
                attribute_diagnostics.push(format!("INVALID_NOTE_STATUS: {status} discarded"));
                note.status = None;
            }
        }
    }
    let finalized_text = note_res.cleaned_text.clone();
    let body_ref = match store.put_blob(finalized_text.as_bytes(), "text/plain") {
        Ok(blob) => Some(blob),
        Err(e) => {
            record_runtime_error(dispatcher, sid, Some(run_id_str), "message.blob", &e.to_string());
            None
        }
    };
    let fin_evt_id = format!("evt_{}", auth::random_secret().unwrap_or_else(|_| run_id_str.to_owned()));
    let now_fin = auth::now_ms();
    let complete = outcome.status == RunStatus::Succeeded && body_ref.is_some();

    let mut note_ids = Vec::new();
    let mut note_records = Vec::new();
    for n in &note_res.notes {
        let nid = format!("note_{}", auth::random_secret().unwrap_or_else(|_| format!("{now_fin}")));
        note_ids.push(nid.clone());
        note_records.push((nid, n.clone()));
    }

    let payload = json!({
        "message_id": msg_id,
        "role": "assistant",
        "content_ref": body_ref,
        "text": finalized_text,
        "extracted_notes": note_ids,
        "note_diagnostics": note_res.diagnostics,
        "note_attribute_diagnostics": attribute_diagnostics,
        "finish": if body_ref.is_none() { "error" } else if complete { "stop" } else { "cancelled" },
        "complete": complete,
    });
    let body_hash = body_ref.as_ref().map(|b| b.blake3.clone());
    let summary: String = finalized_text.chars().take(160).collect();

    let sid_owned = sid.to_owned();
    let run_owned = run_id_str.to_owned();
    let msg_owned = msg_id.clone();
    let finalized_commit = dispatcher.commit(move |s| {
        s.write_with(move |tx, _| {
            let append = |event_id: &str, kind: &str, payload: &Value| {
                append_in_tx(
                    tx,
                    &NewEvent {
                        event_id,
                        stream_id: &sid_owned,
                        kind,
                        at_ms: now_fin,
                        operation_id: None,
                        run_id: Some(&run_owned),
                        payload,
                    },
                )
            };
            for (nid, note) in &note_records {
                if let Some(seq) = note.evidence_seq {
                    harness_store::part_compaction::materialize_seq(tx, &sid_owned, seq)?;
                }
                let n_evt_id = format!("evt_{}", auth::random_secret().unwrap_or_else(|_| nid.clone()));
                let n_payload = json!({
                    "note_id": nid,
                    "session_id": sid_owned,
                    "kind": note.kind,
                    "task_key": note.task_key,
                    "status": note.status,
                    "content": note.content,
                    "evidence_seq": note.evidence_seq,
                    "evidence_status": note.evidence_status,
                    "is_pinned": false,
                    "source": "inline_note",
                });
                append(&n_evt_id, "note.recorded", &n_payload)?;
                tx.execute(
                    "INSERT INTO ledger_note (
                        id, session_id, kind, task_key, status, content,
                        evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?9)",
                    (
                        nid,
                        &sid_owned,
                        &note.kind,
                        &note.task_key,
                        &note.status,
                        &note.content,
                        note.evidence_seq.map(|v| v as i64),
                        &n_evt_id,
                        now_fin,
                    ),
                )?;
            }
            let finalized = append(&fin_evt_id, "message.finalized", &payload)?;
            if let Some(bh) = &body_hash {
                tx.execute(
                    "INSERT INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id
                     ) VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6, 0, ?7, ?8)",
                    (
                        &msg_owned,
                        &sid_owned,
                        &run_owned,
                        finalized.seq as i64,
                        bh,
                        &summary,
                        if complete { 1i64 } else { 0i64 },
                        &fin_evt_id,
                    ),
                )?;
            }
            Ok(())
        })
        .map_err(|e| {
            eprintln!("message finalization transaction failed: {e}");
            Error::from(e)
        })
    });
    if let Err(e) = finalized_commit {
        record_runtime_error(dispatcher, sid, Some(run_id_str), "message.finalize", &e.to_string());
        if let Err(fallback) = append_internal_event(
            dispatcher,
            sid,
            "message.finalized",
            Some(run_id_str),
            json!({"message_id": msg_id, "role": "assistant", "text": finalized_text,
                "complete": false, "finish": "error", "error": "FINALIZATION_FAILED"}),
            None,
            auth::now_ms(),
        ) {
            eprintln!("failed to persist finalization failure: {fallback}");
        }
    }
    let _ = dispatcher.clear_live_message(sid, &msg_id);
    finish_turn(dispatcher, sid, run_id_str, outcome, pending_guard, terminal_committed)
}

fn finish_turn(
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    outcome: &harness_runtime::TurnOutcome,
    pending: PendingSubmission,
    terminal_committed: bool,
) -> Result<()> {
    drop(pending);
    if !terminal_committed {
        persistence::persist_terminal(dispatcher, sid, run, &outcome.events)?;
    } else if let Err(error) = persistence::compact_turn_parts(dispatcher, sid, run) {
        eprintln!("part compaction failed for {sid}/{run}; will retry at startup: {error}");
    }
    Ok(())
}

fn load_session_seqs(store: &Store, session_id: &str) -> BTreeSet<u64> {
    let sid = session_id.to_owned();
    store.read_with(|c| harness_store::part_compaction::session_seqs(c, &sid, u64::MAX)).unwrap_or_default()
}

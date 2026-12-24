//! The outcome of a run: its events, its answer with the notes in it, and its terminal event.

use super::*;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::StoreError;
use harness_types::message::NoteTag;
use harness_types::BlobRef;
use rusqlite::Transaction;

/// Stores the outcome of a run. `terminal_committed`: its end is already stored (the turn of a notification).
/// `delegation_partial`: what a child that was cut short leaves as its answer; an empty text means that there is none.
pub(in crate::runtime_bridge) fn finalize_turn_outcome(
    dispatcher: &Dispatcher,
    store: &Store,
    registry: &Arc<ProviderRegistry>,
    sid: &str,
    run: &str,
    features: &HarnessFeatures,
    outcome: &mut harness_runtime::TurnOutcome,
    pending: PendingSubmission,
    terminal_committed: bool,
    delegation_partial: Option<&str>,
) -> Result<()> {
    let (message_id, already_started, partial_text) =
        registry.take_message_id(run).unwrap_or_else(|| (format!("msg_{run}"), false, String::new()));
    let succeeded = outcome.status == RunStatus::Succeeded;
    if !succeeded {
        if let Some(text) = delegation_partial {
            outcome.assistant_text = text.to_owned();
        } else if !partial_text.is_empty() {
            outcome.assistant_text = partial_text;
        }
    }
    store_events(dispatcher, sid, run, outcome, already_started || terminal_committed);
    if succeeded {
        if let Err(error) = quota_automation::recover_after_success(registry, store, sid, run) {
            eprintln!("could not lift quota cooldown after a successful turn in {sid}: {error}");
        }
    }
    let no_answer = !succeeded && delegation_partial == Some("");
    let ended_well = succeeded || terminal_committed;
    if !no_answer && !answer_is_stored(outcome, &message_id, ended_well, delegation_partial.is_some()) {
        store_answer(dispatcher, store, sid, run, &message_id, features, outcome);
    }
    let _ = dispatcher.clear_live_message(sid, &message_id);

    drop(pending);
    if !terminal_committed {
        persistence::persist_terminal(dispatcher, sid, run, &outcome.events)?;
    } else if let Err(error) = persistence::compact_turn_parts(dispatcher, sid, run) {
        eprintln!("part compaction failed for {sid}/{run}; will retry at startup: {error}");
    }
    Ok(())
}

/// Stores the events of the outcome that were not stored during the run.
fn store_events(dispatcher: &Dispatcher, sid: &str, run: &str, outcome: &harness_runtime::TurnOutcome, started: bool) {
    let is_stored = |event: &PersistentEvent| match event {
        PersistentEvent::RunStarted { .. } => started,
        PersistentEvent::EffortChanged { reason, .. } => reason == "SLUMP_GUARD_ESCALATED",
        PersistentEvent::SessionChanged { revision_reason, .. } => revision_reason == "tx_start_marked",
        PersistentEvent::MessageFinalized { .. }
        | PersistentEvent::InputDelivered { .. }
        | PersistentEvent::InputUncertain { .. }
        | PersistentEvent::NoteRecorded { .. }
        | PersistentEvent::CheckpointSealed { .. }
        | PersistentEvent::ContextActivated { .. }
        | PersistentEvent::ChapterSealed { .. }
        | PersistentEvent::PreflightChecked { .. }
        | PersistentEvent::RunFinished { .. } => true,
        _ => false,
    };
    for event in outcome.events.iter().filter(|event| !is_stored(event)) {
        if let Err(error) = commit_persistent_event(dispatcher, sid, Some(run), event) {
            record_runtime_error(dispatcher, sid, Some(run), "run.event", &error.to_string());
        }
    }
    // The turn could not be stored and lives only in this process; the user must know a restart drops it.
    for warning in &outcome.warnings {
        if let harness_types::events::EphemeralNotification::ServerWarning { code, message } = warning {
            if code == "TURN_PERSIST_SKIPPED" {
                let payload = json!({"code":code,"message":message});
                append_observed_event(dispatcher, sid, "provider.warning", Some(run), payload, None, auth::now_ms());
            }
        }
    }
}

/// Whether the actor has stored the answer: its message events come back only after their transaction. For a child and
/// for a run that was cut short only the message of this very run counts.
fn answer_is_stored(
    outcome: &harness_runtime::TurnOutcome,
    message_id: &str,
    ended_well: bool,
    is_child: bool,
) -> bool {
    let stored = |only_own: bool| {
        outcome.events.iter().any(|event| {
            matches!(event, PersistentEvent::MessageFinalized { role: Role::Assistant, message_id: id, .. }
                if !only_own || id.as_str() == message_id)
        })
    };
    let cut_short = matches!(outcome.status, RunStatus::Cancelled | RunStatus::Failed);
    (ended_well && stored(is_child)) || (cut_short && stored(true))
}

/// Stores the answer without its notes as the message of the run, and the notes in the ledger.
fn store_answer(
    dispatcher: &Dispatcher,
    store: &Store,
    sid: &str,
    run: &str,
    message_id: &str,
    features: &HarnessFeatures,
    outcome: &harness_runtime::TurnOutcome,
) {
    // Only a note refers to other events. Most replies have none, and a long session has many events.
    let has_notes = features.enable_inline_notes && outcome.assistant_text.contains("<note");
    let known_seqs = if has_notes { load_session_seqs(store, sid) } else { BTreeSet::new() };
    let mut found = extract_notes_with_seqs(&outcome.assistant_text, features, &known_seqs);
    let attribute_diagnostics: Vec<String> = found.notes.iter_mut().flat_map(correct_note).collect();
    let text = found.cleaned_text;
    let body = match store.put_blob(text.as_bytes(), "text/plain") {
        Ok(body) => Some(body),
        Err(error) => {
            record_runtime_error(dispatcher, sid, Some(run), "message.blob", &error.to_string());
            None
        }
    };
    let complete = outcome.status == RunStatus::Succeeded && body.is_some();
    let now = auth::now_ms();
    let notes: Vec<_> = found.notes.into_iter().map(|note| (new_id("note", &now), note)).collect();
    let note_ids: Vec<&String> = notes.iter().map(|(id, _)| id).collect();
    let payload = json!({
        "message_id": message_id,
        "role": "assistant",
        "content_ref": body,
        "text": text,
        "extracted_notes": note_ids,
        "note_diagnostics": found.diagnostics,
        "note_attribute_diagnostics": attribute_diagnostics,
        "finish": if body.is_none() { "error" } else if complete { "stop" } else { "cancelled" },
        "complete": complete,
    });
    let summary: String = text.chars().take(160).collect();
    let (session, run_id, message) = (sid.to_owned(), run.to_owned(), message_id.to_owned());
    let stored = dispatcher.commit(move |store| {
        let write = store.write_with(move |tx, _| {
            let scope = AnswerScope { sid: &session, run: &run_id, now };
            for (id, note) in &notes {
                insert_note(tx, &scope, id, note)?;
            }
            let event_id = new_id("evt", &run_id);
            let finalized = append_in_tx(tx, &scope.event(&event_id, "message.finalized", &payload))?;
            if let Some(BlobRef { blake3, .. }) = &body {
                tx.execute(
                    "INSERT INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id
                     ) VALUES (?1, ?2, ?3, 'assistant', ?4, ?5, ?6, 0, ?7, ?8)",
                    (&message, &session, &run_id, finalized.seq as i64, blake3, &summary, complete, &event_id),
                )?;
            }
            Ok(())
        });
        write.map_err(Error::from)
    });
    if let Err(error) = stored {
        record_runtime_error(dispatcher, sid, Some(run), "message.finalize", &error.to_string());
        let payload = json!({"message_id": message_id, "role": "assistant", "text": text,
            "complete": false, "finish": "error", "error": "FINALIZATION_FAILED"});
        let kind = "message.finalized";
        if let Err(error) = append_internal_event(dispatcher, sid, kind, Some(run), payload, None, auth::now_ms()) {
            eprintln!("failed to persist finalization failure: {error}");
        }
    }
}

/// Replaces a kind or a status that the ledger does not know. Returns what was wrong with them.
fn correct_note(note: &mut NoteTag) -> Vec<String> {
    let mut diagnostics = Vec::new();
    if !matches!(note.kind.as_str(), "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice") {
        diagnostics.push(format!("INVALID_NOTE_KIND: {} -> progress", note.kind));
        note.kind = "progress".to_owned();
    }
    match note.status.as_deref() {
        None | Some("todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence") => {}
        Some("completed") => {
            diagnostics.push("NORMALIZED_NOTE_STATUS: completed -> done".to_owned());
            note.status = Some("done".to_owned());
        }
        Some(status) => {
            diagnostics.push(format!("INVALID_NOTE_STATUS: {status} discarded"));
            note.status = None;
        }
    }
    diagnostics
}

/// What the events of one answer have in common.
struct AnswerScope<'a> {
    sid: &'a str,
    run: &'a str,
    now: i64,
}

impl AnswerScope<'_> {
    fn event<'a>(&'a self, event_id: &'a str, kind: &'a str, payload: &'a Value) -> NewEvent<'a> {
        NewEvent {
            event_id,
            stream_id: self.sid,
            kind,
            at_ms: self.now,
            operation_id: None,
            run_id: Some(self.run),
            payload,
        }
    }
}

fn insert_note(
    tx: &Transaction<'_>,
    scope: &AnswerScope<'_>,
    id: &str,
    note: &NoteTag,
) -> std::result::Result<(), StoreError> {
    if let Some(seq) = note.evidence_seq {
        harness_store::part_compaction::materialize_seq(tx, scope.sid, seq)?;
    }
    let event_id = new_id("evt", &id);
    let payload = json!({
        "note_id": id,
        "session_id": scope.sid,
        "kind": note.kind,
        "task_key": note.task_key,
        "status": note.status,
        "content": note.content,
        "evidence_seq": note.evidence_seq,
        "evidence_status": note.evidence_status,
        "is_pinned": false,
        "source": "inline_note",
    });
    append_in_tx(tx, &scope.event(&event_id, "note.recorded", &payload))?;
    tx.execute(
        "INSERT INTO ledger_note (
            id, session_id, kind, task_key, status, content,
            evidence_seq, is_pinned, source_event_id, created_at_ms, updated_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, ?9, ?9)",
        (
            id,
            scope.sid,
            &note.kind,
            &note.task_key,
            &note.status,
            &note.content,
            note.evidence_seq.map(|seq| seq as i64),
            &event_id,
            scope.now,
        ),
    )?;
    Ok(())
}

/// A new id. An answer must not get lost because the system has no random numbers: `fallback` takes their place.
fn new_id(prefix: &str, fallback: &dyn std::fmt::Display) -> String {
    let unique = auth::random_secret().unwrap_or_else(|_| fallback.to_string());
    format!("{prefix}_{unique}")
}

fn load_session_seqs(store: &Store, session_id: &str) -> BTreeSet<u64> {
    let sid = session_id.to_owned();
    store.read_with(|c| harness_store::part_compaction::session_seqs(c, &sid, u64::MAX)).unwrap_or_default()
}

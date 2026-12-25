//! Notes the model writes into its replies.

use std::fs;
use std::sync::Arc;

use harness_context::LedgerNoteEntry;
use harness_runtime::{ContextAssemblyConfig, SessionActorConfig, SessionActorHandle, TurnRequest};
use harness_types::events::RunStatus;
use harness_types::features::ContextLimits;
use harness_types::{ChannelKind, HarnessFeatures, ModelEvent, RequestCapabilities, SessionId, Tier, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{agy_claude_router, shared_opus_router, test_context_config};
use crate::support::{open_store_with_session, stored_config};

#[test]
fn a_deleted_note_is_revoked_for_everyone_who_replays_the_session() {
    use harness_runtime::rewind::{execute_store_delete_note, execute_store_pin_note, execute_store_record_note};
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("deleted-note");
    let store = open_store_with_session(tmp.path(), &root, &sid, &WorkspaceId::new("deleted-note-ws"));
    let note = LedgerNoteEntry {
        id: "n1".into(),
        kind: "decision".into(),
        task_key: Some("task".into()),
        status: Some("active".into()),
        content: "use WAL".into(),
        evidence_seq: None,
        is_pinned: false,
    };
    execute_store_record_note(&store, &sid, &note).unwrap();
    execute_store_pin_note(&store, &sid, "n1", true).unwrap();
    let revoked = LedgerNoteEntry { status: Some("revoked".into()), ..note };

    let (deleted, seq) = execute_store_delete_note(&store, &sid, "n1").unwrap();
    assert_eq!(deleted.as_ref(), Some(&revoked));
    let replayed = harness_runtime::reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert_eq!(replayed.tower_state.notes, [revoked]);

    // Nothing is left to delete or to pin, and nothing is written.
    assert_eq!(execute_store_delete_note(&store, &sid, "n1").unwrap(), (None, seq));
    assert!(execute_store_pin_note(&store, &sid, "n1", true).is_err());
}

#[test]
fn a_new_note_restores_its_packed_evidence_in_the_same_transaction() {
    use harness_runtime::rewind::execute_store_record_note;
    use harness_store::part_packing::pack_run;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("evidence");
    let store = open_store_with_session(tmp.path(), &root, &sid, &WorkspaceId::new("evidence-ws"));
    store.write_with(|tx, _| {
        tx.execute_batch(r#"INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES
            ('evidence-a','evidence',2,'message.part',1,2,'r','{"text":"中"}'),
            ('evidence-b','evidence',3,'message.part',1,3,'r','{"text":"🙂"}'),
            ('evidence-done','evidence',4,'run.finished',1,4,'r','{}');
            UPDATE stream SET last_seq=4 WHERE id='evidence';"#)?;
        assert_eq!(pack_run(tx, "evidence", "r")?, 1);
        tx.execute_batch("CREATE TEMP TRIGGER fail_note BEFORE INSERT ON ledger_note BEGIN SELECT RAISE(ABORT,'test note failure'); END;")?;
        Ok(())
    }).unwrap();
    let note = LedgerNoteEntry {
        id: "ref".into(),
        kind: "progress".into(),
        task_key: None,
        status: None,
        content: "retain evidence".into(),
        evidence_seq: Some(2),
        is_pinned: false,
    };
    let read = || {
        store.read_with(|c| Ok(c.query_row("SELECT count(*) FROM ledger_note n JOIN event e ON e.stream_id=n.session_id AND e.seq=n.evidence_seq WHERE n.id='ref' AND e.event_id='evidence-a' AND json_extract(e.payload_json,'$.text')='中'",[],|r|r.get::<_,u64>(0))?)).unwrap()
    };
    assert!(execute_store_record_note(&store, &sid, &note).is_err());
    assert_eq!(
        store
            .read_with(|c| Ok(
                c.query_row("SELECT count(*) FROM event WHERE event_id='evidence-a'", [], |r| r.get::<_, u64>(0))?
            ))
            .unwrap(),
        0
    );
    store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_note")?;
            Ok(())
        })
        .unwrap();
    execute_store_record_note(&store, &sid, &note).unwrap();
    assert_eq!(read(), 1);
    assert_eq!(store.write_with(|tx, _| pack_run(tx, "evidence", "r")).unwrap(), 0);
}

#[tokio::test]
async fn inline_notes_are_stripped_from_visible_text_and_evidence_seq_is_remapped_in_store() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let sid = SessionId::new("sess-note-strip");
    let wid = WorkspaceId::new("ws-note-strip");
    let store = open_store_with_session(tmp.path(), &ws, &sid, &wid);
    let sid_w = sid.clone();
    store
        .write_with(move |tx, _| {
            tx.execute("UPDATE stream SET last_seq = 10 WHERE id = ?1", [sid_w.as_str()])?;
            Ok(())
        })
        .unwrap();

    // Advance stream.last_seq to 10 so actor's tentative assistant seq (2) != SQLite-assigned seq (12),
    // while persisted event seq 1 (`session.created`) already exists and must NOT be hijacked.
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([FakeStepScript::text(
        "Visible answer.\n<note kind=\"decision\" task=\"t1\" status=\"active\" evidence=\"2\">Important decision</note><note kind=\"progress\" task=\"t2\" status=\"active\" evidence=\"1\">Existing event ref</note>",
    )]);
    let cfg = SessionActorConfig::new(
        sid.clone(),
        HarnessFeatures::ultra_saver(),
        shared_opus_router("sess-note-strip", Tier::Med),
    )
    .with_store(store.clone())
    .with_workspace(wid, ws)
    .with_context_config(ContextAssemblyConfig::default());
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();

    let out = actor.submit_turn(TurnRequest::new("question")).await.unwrap();
    assert!(
        !out.assistant_text.contains("<note"),
        "visible TurnOutcome.assistant_text must strip <note> tags: {}",
        out.assistant_text
    );
    assert!(out.assistant_text.contains("Visible answer."));

    let snap = actor.context_snapshot().await.unwrap();
    let user_seq = snap.window_messages[0].seq;
    let asst_seq = snap.window_messages[1].seq;
    assert_eq!(user_seq, 11, "SQLite assigned stream seq 11 to the user message");
    assert_eq!(asst_seq, 12, "SQLite assigned stream seq 12 to the assistant message");
    let asst_msg = &snap.window_messages[1];
    assert_eq!(
        asst_msg.extracted_notes.len(),
        2,
        "extracted_notes must record both inline notes while preserving canonical message blocks for replay/cache"
    );
    let remapped =
        snap.tower_state.notes.iter().find(|n| n.content == "Important decision").expect("remapped note recorded");
    assert_eq!(
        remapped.evidence_seq,
        Some(asst_seq),
        "tentative seq 2 (not in persisted events) must be remapped to SQLite-assigned seq 12"
    );
    let preserved = snap
        .tower_state
        .notes
        .iter()
        .find(|n| n.content == "Existing event ref")
        .expect("existing event ref note recorded");
    assert_eq!(preserved.evidence_seq, Some(1), "persisted event seq 1 must not be hijacked by tentative seq remap");
    actor.shutdown().await.unwrap();
}

/// The answer of a command line client has the text of many requests, and its model has a tool that asks for a window.
#[tokio::test]
async fn notes_in_the_answer_of_a_command_line_client_open_no_window() {
    let answer = "<note kind=\"progress\" task=\"check\" status=\"active\">a.rs is read</note>\nThe bug is in a.rs";
    for (channel, requests) in [(ChannelKind::AgyCli, 1), (ChannelKind::Chat, 2)] {
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)).with_channel(channel));
        let noted = vec![
            Ok(ModelEvent::TextDelta { text: answer.into() }),
            // So full that a new window is advised, but not so full that it has to be one.
            Ok(ModelEvent::ContextSnapshot { input_tokens: 140_000 }),
            Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
        ];
        backend.push_scripts([FakeStepScript::from_events(noted), FakeStepScript::text("The bug is in a.rs")]);
        let session = SessionId::new("notes-in-an-answer");
        let cfg = stored_config(session, HarnessFeatures::default(), agy_claude_router(Tier::Low))
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
            .with_in_turn_rollovers(2, None, json!({"tools":[]}));
        let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
        let outcome = actor.submit_turn(TurnRequest::new("look at a.rs")).await.unwrap();
        assert_eq!(outcome.status, RunStatus::Succeeded);
        let said: Vec<_> = outcome.assistant_text.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(said, vec!["The bug is in a.rs"; requests], "{channel:?}");
        assert_eq!(backend.recorded_requests().len(), requests, "{channel:?}");
        actor.shutdown().await.unwrap();
    }
}

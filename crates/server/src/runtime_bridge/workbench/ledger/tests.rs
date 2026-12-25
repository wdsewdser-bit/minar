use super::*;
use crate::runtime_bridge::test_support::{command as cmd, Fixture};
use harness_context::LedgerNoteEntry;

async fn add_note(f: &Fixture, sid: &str) -> String {
    let note = json!({
        "session_id": sid, "action": "upsert", "kind": "decision", "task_key": "task-1", "status": "active",
        "content": "Decision: use WAL NORMAL", "is_pinned": false
    });
    let reply = f.service.ledger_update(&f.admin, cmd("add-note", note)).await.unwrap();
    reply["note"]["id"].as_str().unwrap().to_owned()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes_and_messages_can_be_pinned_and_notes_deleted() {
    let f = Fixture::new();
    let sid = f.create();
    let turn = json!({ "session_id": sid, "skip_prefetch": true, "content": [{ "type": "text", "text": "hello" }] });
    f.service.turn_send(&f.admin, cmd("turn", turn)).await.unwrap();
    let message = f.finalized(&sid).await["message_id"].as_str().unwrap().to_owned();
    let note = add_note(&f, &sid).await;
    for (kind, id) in [("note", &note), ("message", &message)] {
        let pin = json!({ "session_id": sid, "target_kind": kind, "target_id": id, "pinned": true });
        let pinned = f.service.pin_toggle(&f.admin, cmd(&format!("pin-{kind}"), pin)).await.unwrap();
        assert_eq!(pinned["pinned"], true);
    }
    let ledger = f.service.ledger_get(json!({ "session_id": sid })).unwrap();
    assert_eq!(ledger["notes"].as_array().unwrap().len(), 1);
    assert_eq!(ledger["pins"]["notes"], json!([note]));
    assert_eq!(ledger["pins"]["messages"], json!([message]));

    let delete = json!({ "session_id": sid, "action": "delete", "note_id": note });
    assert_eq!(f.service.ledger_update(&f.admin, cmd("delete-note", delete)).await.unwrap()["deleted"], true);
    assert_eq!(f.service.ledger_get(json!({ "session_id": sid })).unwrap()["notes"], json!([]));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_script_reads_the_notes_and_cannot_write_one() {
    let f = Fixture::new();
    let sid = f.create();
    add_note(&f, &sid).await;
    let (store, dispatcher) = (&f.service.store, &f.service.dispatcher);
    let read = ledger_tool(store, dispatcher, &sid, None, &json!({ "action": "get" }), true).await.unwrap();
    assert_eq!(read["notes"].as_array().unwrap().len(), 1);
    let write = json!({ "action": "upsert", "content": "nope" });
    let refused = ledger_tool(store, dispatcher, &sid, None, &write, true).await;
    assert!(matches!(refused, Err(ToolsError::PermissionDenied(_))));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ledger_update_partial_upsert_preserves_fields_and_parses_string_evidence_seq() {
    let f = Fixture::new();
    let sid = f.create();

    // Creating a new note without content must still fail with INVALID_PARAMS.
    let missing_content = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "lu-missing-content",
                json!({
                    "session_id": sid,
                    "action": "upsert",
                    "note_id": "nonexistent-note",
                    "status": "done"
                }),
            ),
        )
        .await;
    assert!(missing_content.is_err());

    // Creating a note with decimal-string evidence_seq succeeds.
    let created = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "lu-create-str-seq",
                json!({
                    "session_id": sid,
                    "action": "upsert",
                    "kind": "constraint",
                    "task_key": "task-42",
                    "status": "active",
                    "content": "Never break wire compatibility",
                    "evidence_seq": "17",
                    "is_pinned": true
                }),
            ),
        )
        .await
        .unwrap();
    let note_id = created["note"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["note"]["evidence_seq"], 17);
    assert_eq!(created["note"]["kind"], "constraint");
    assert_eq!(created["note"]["is_pinned"], true);

    // Partial status toggle omitting content/kind/task_key/evidence_seq/is_pinned preserves them.
    let toggled = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "lu-toggle-status",
                json!({
                    "session_id": sid,
                    "action": "upsert",
                    "note_id": note_id,
                    "status": "done"
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(toggled["note"]["id"], note_id);
    assert_eq!(toggled["note"]["status"], "done");
    assert_eq!(toggled["note"]["content"], "Never break wire compatibility");
    assert_eq!(toggled["note"]["kind"], "constraint");
    assert_eq!(toggled["note"]["task_key"], "task-42");
    assert_eq!(toggled["note"]["evidence_seq"], 17);
    assert_eq!(toggled["note"]["is_pinned"], true);

    // Shared h.ledger tool helper also preserves omitted fields and accepts string evidence_seq.
    let tool_updated = ledger_tool(
        &f.service.store,
        &f.service.dispatcher,
        &sid,
        None,
        &json!({
            "action": "upsert",
            "note_id": note_id,
            "status": "blocked",
            "evidence_seq": "29"
        }),
        false,
    )
    .await
    .unwrap();
    assert_eq!(tool_updated["note"]["status"], "blocked");
    assert_eq!(tool_updated["note"]["content"], "Never break wire compatibility");
    assert_eq!(tool_updated["note"]["kind"], "constraint");
    assert_eq!(tool_updated["note"]["task_key"], "task-42");
    assert_eq!(tool_updated["note"]["evidence_seq"], 29);
    assert_eq!(tool_updated["note"]["is_pinned"], true);

    // Invalid non-numeric evidence_seq is rejected.
    let bad_seq = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "lu-bad-seq",
                json!({
                    "session_id": sid,
                    "action": "upsert",
                    "note_id": note_id,
                    "evidence_seq": "not-a-number"
                }),
            ),
        )
        .await;
    assert!(bad_seq.is_err());
}

/// Runs a script in the running session and returns its value.
async fn script(f: &Fixture, sid: &str, code: &str) -> Value {
    let runner = f.service.sessions.lock().unwrap()[sid].session_tool_runner.clone();
    let call = json!({ "code": code, "timeout_ms": 60_000 });
    let result = runner.execute(CallId::new("script"), "run_code".into(), call, CancellationToken::new()).await;
    assert!(!result.is_error, "{}", result.output);
    serde_json::from_str::<Value>(&result.output).unwrap()["value"].take()
}

/// The note as the running session holds it, from which the next window of the model is written.
async fn live_note(f: &Fixture, sid: &str, note_id: &str) -> LedgerNoteEntry {
    let context = f.service.live_handle(sid).expect("a running session").context_snapshot().await.unwrap();
    context.tower_state.notes.into_iter().find(|note| note.id == note_id).expect("the note in the running session")
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_that_a_script_changes_changes_in_the_running_session() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap();

    let written = script(
        &f,
        &sid,
        "return await h.ledger({ action: 'upsert', note_id: 'n1', kind: 'decision', content: 'use WAL' })",
    )
    .await;
    assert_eq!(written["note"]["content"], "use WAL");
    assert_eq!(live_note(&f, &sid, "n1").await.content, "use WAL");

    script(&f, &sid, "return await h.ledger({ action: 'pin', note_id: 'n1' })").await;
    assert!(live_note(&f, &sid, "n1").await.is_pinned);

    let deleted = script(&f, &sid, "return await h.ledger({ action: 'delete', note_id: 'n1' })").await;
    assert_eq!(deleted["deleted"], true);
    // A revoked note does not go into a new window.
    let note = live_note(&f, &sid, "n1").await;
    assert_eq!((note.status.as_deref(), note.is_pinned), (Some("revoked"), false));
    assert_eq!(f.service.ledger_get(json!({ "session_id": sid })).unwrap()["notes"], json!([]));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_note_that_the_user_deletes_leaves_the_running_session() {
    let f = Fixture::new();
    let sid = f.create();
    let note = json!({ "session_id": sid, "note_id": "n1", "content": "use WAL", "is_pinned": true });
    f.service.ledger_update(&f.admin, cmd("add", note)).await.unwrap();
    assert!(live_note(&f, &sid, "n1").await.is_pinned);

    let delete = json!({ "session_id": sid, "action": "delete", "note_id": "n1" });
    assert_eq!(f.service.ledger_update(&f.admin, cmd("delete", delete)).await.unwrap()["deleted"], true);
    let note = live_note(&f, &sid, "n1").await;
    assert_eq!((note.status.as_deref(), note.is_pinned), (Some("revoked"), false));

    let again = json!({ "session_id": sid, "action": "delete", "note_id": "n1" });
    assert_eq!(f.service.ledger_update(&f.admin, cmd("again", again)).await.unwrap()["deleted"], false);
}

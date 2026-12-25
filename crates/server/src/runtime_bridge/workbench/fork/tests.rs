use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};
use harness_context::LedgerNoteEntry;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_of_an_automation_run_is_an_ordinary_session() {
    let f = Fixture::new();
    let sid = f.create();
    let owner = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            let target = json!({ "provider_id": "test", "model_id": "one", "default_thinking": "medium" });
            tx.execute(
                "UPDATE session SET settings_json = json_patch(settings_json, ?2) WHERE id = ?1",
                (
                    &owner,
                    json!({
                        "origin": "auto_makefun", "automation_id": "nightly", "completion_markers": ["[done]"],
                        "child_override": { "target": target, "slots": 2, "label": "Nightly" }, "makefun_child": target,
                    })
                    .to_string(),
                ),
            )?;
            Ok(())
        })
        .unwrap();

    let branch = f.service.session_fork(&f.admin, command("branch", json!({ "session_id": sid }))).await.unwrap();
    let branch = branch["session_id"].as_str().unwrap().to_owned();
    f.service.ensure_session(&branch).unwrap();
    assert!(f.service.sessions.lock().unwrap()[&branch].session_tool_runner.child_override.is_none());
    let settings: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT settings_json FROM session WHERE id = ?1", [&branch], |r| r.get(0))?))
        .unwrap();
    let settings: Value = serde_json::from_str(&settings).unwrap();
    assert_eq!(settings["forked_from"]["session_id"], sid);
    for key in ["origin", "automation_id", "completion_markers", "child_override", "makefun_child"] {
        assert!(settings.get(key).is_none(), "{key} in {settings}");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_names_its_source_and_takes_the_notes_with_it() {
    let f = Fixture::new();
    let sid = f.create();
    let note =
        json!({ "session_id": sid, "action": "upsert", "kind": "decision", "content": "Decision: use WAL NORMAL" });
    f.service.ledger_update(&f.admin, command("note", note)).await.unwrap();
    let ask = command("branch", json!({ "session_id": sid, "title": "Forked Branch" }));
    let branch = f.service.session_fork(&f.admin, ask).await.unwrap();
    assert_ne!(branch["session_id"], sid);
    assert_eq!((&branch["parent_session_id"], &branch["title"]), (&json!(sid), &json!("Forked Branch")));
    let notes = |sid: &Value| f.service.ledger_get(json!({ "session_id": sid })).unwrap()["notes"].clone();
    assert_eq!(notes(&branch["session_id"]).as_array().unwrap().len(), 1);
    assert_eq!(notes(&branch["session_id"])[0]["content"], notes(&json!(sid))[0]["content"]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn forked_session_gives_the_model_the_parent_window_images_and_ledger() {
    use harness_types::{Block, Message, MessageId, PersistentEvent, Provenance, Role};
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            command(
                "fork-src-turn",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{ "type": "text", "text": "alpha needle" }]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    // One image message in the parent window and two revisions of one ledger task.
    let store = &f.service.store;
    let image = store.put_blob(b"fork image bytes", "image/png").unwrap();
    let message = Message {
        id: MessageId("with-image".into()),
        seq: 0,
        role: Role::User,
        blocks: vec![Block::Image { blob: image.clone(), alt_text: None }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    };
    let content_ref = store.put_blob(&serde_json::to_vec(&message).unwrap(), "application/json").unwrap();
    let event = serde_json::to_value(PersistentEvent::MessageFinalized {
        message_id: message.id,
        role: message.role,
        content_ref,
        extracted_notes: Vec::new(),
        finish: "stop".into(),
        complete: true,
    })
    .unwrap();
    commit_event(
        &f.service.dispatcher,
        &sid,
        "message.finalized",
        None,
        event["data"].clone(),
        Some("evt-with-image".into()),
        auth::now_ms(),
    )
    .unwrap();
    store.link_event_blob("evt-with-image", &image.blake3, "output").unwrap();
    for text in ["old", "new"] {
        harness_runtime::rewind::execute_store_record_note(
            store,
            &SessionId::new(&sid),
            &LedgerNoteEntry {
                id: format!("bridge-ledger-{text}"),
                kind: "progress".into(),
                task_key: Some("task".into()),
                status: Some("active".into()),
                content: json!({ "task_id": "task", "status": "in_progress", "text": text }).to_string(),
                evidence_seq: None,
                is_pinned: false,
            },
        )
        .unwrap();
    }

    let window =
        |id: &str| reconstruct_session_context_from_events(store, &SessionId::new(id)).unwrap().window_messages;
    let parent: Vec<_> = window(&sid).into_iter().map(|m| (m.role, m.blocks)).collect();
    let fork = f.service.session_fork(&f.admin, command("fork-src", json!({ "session_id": sid }))).await.unwrap();
    let forked = fork["session_id"].as_str().unwrap().to_owned();
    assert!(parent.len() >= 3);
    assert_eq!(window(&forked).into_iter().map(|m| (m.role, m.blocks)).collect::<Vec<_>>(), parent);
    let ledger = store.read_with(|c| harness_store::queries::latest_bridge_ledger(c, &forked, None)).unwrap();
    assert_eq!(ledger.iter().map(|e| e["text"].as_str().unwrap()).collect::<Vec<_>>(), ["new"]);

    // The branch still owns the image after its parent is gone.
    f.service
        .session_delete(&f.admin, command("fork-src-del", json!({ "session_id": sid, "expected_seq": f.seq(&sid) })))
        .await
        .unwrap();
    assert!(store.get_blob(&image.blake3).unwrap().is_some());
}

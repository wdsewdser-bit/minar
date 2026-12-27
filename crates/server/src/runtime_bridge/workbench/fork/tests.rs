use super::*;
use crate::bridge_mcp::window::experience::{Pool, EVENT};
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
async fn a_branch_names_its_source_and_takes_the_notes_and_the_stored_values_with_it() {
    use harness_store::stored_values;
    let f = Fixture::new();
    let sid = f.create();
    let owner = sid.clone();
    f.service.store.write_with(move |tx, _| stored_values::set(tx, &owner, "tests", Some("\"npm test\""))).unwrap();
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
    let branch = branch["session_id"].as_str().unwrap();
    let stored = f.service.store.read_with(|db| stored_values::get(db, branch)).unwrap();
    assert_eq!(json!(stored), json!({ "tests": "\"npm test\"" }));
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

    for change in
        [json!({ "add": [{ "n": 1, "text": "kept" }, { "n": 2, "text": "dropped" }] }), json!({ "drop": [2] })]
    {
        commit_event(&f.service.dispatcher, &sid, EVENT, None, change, None, auth::now_ms()).unwrap();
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
    let notes = store.read_with(|c| Pool::load(c, &forked, i64::MAX)).unwrap().snapshot();
    let kept = json!({ "add": [{ "n": 1, "text": "kept" }], "last": 2 });
    assert_eq!(notes, Some(kept), "a number that was given out before the fork stays taken");

    // The branch still owns the image after its parent is gone.
    f.service
        .session_delete(&f.admin, command("fork-src-del", json!({ "session_id": sid, "expected_seq": f.seq(&sid) })))
        .await
        .unwrap();
    assert!(store.get_blob(&image.blake3).unwrap().is_some());
}

fn note(task: &str, text: &str) -> LedgerNoteEntry {
    LedgerNoteEntry {
        id: format!("bridge-ledger-{task}-{text}"),
        kind: "progress".into(),
        task_key: Some(task.into()),
        status: Some("active".into()),
        content: json!({ "task_id": task, "status": "in_progress", "text": text }).to_string(),
        evidence_seq: None,
        is_pinned: false,
    }
}

/// Says `text` in a turn, writes the same into the ledger and into a file, and returns where the session is then.
async fn step(f: &Fixture, sid: &str, text: &'static str) -> u64 {
    let turn = json!({ "session_id": sid, "skip_prefetch": true, "content": [{ "type": "text", "text": text }] });
    f.service.turn_send(&f.admin, command(text, turn)).await.unwrap();
    let answered = || f.events(sid, "run.finished").len() == f.events(sid, "run.started").len();
    f.until("the turn to end", || !f.events(sid, "run.started").is_empty() && answered()).await;
    let store = &f.service.store;
    harness_runtime::rewind::execute_store_record_note(store, &SessionId::new(sid), &note("task", text)).unwrap();
    let blob = store.put_blob(text.as_bytes(), "text/plain").unwrap();
    let owner = sid.to_owned();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO file_workset(workspace_id, session_id, path_key, path_display, current_blob_hash,
                    rev_short, last_touched_seq, updated_at_ms)
                 SELECT s.workspace_id, s.id, ?2, ?2, ?3, '00000000', st.last_seq, 7
                 FROM session s JOIN stream st ON st.id = s.id WHERE s.id = ?1",
                (&owner, format!("{text}.rs"), &blob.blake3),
            )?;
            Ok(())
        })
        .unwrap();
    f.seq(sid).parse().unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_from_an_earlier_event_leaves_out_what_came_later() {
    let f = Fixture::new();
    let sid = f.create();
    let cut = step(&f, &sid, "alpha").await;
    step(&f, &sid, "omega").await;
    let store = &f.service.store;

    let ask = command("branch", json!({ "session_id": sid, "from_seq": cut.to_string() }));
    let reply = f.service.session_fork(&f.admin, ask.clone()).await.unwrap();
    assert_eq!(f.service.session_fork(&f.admin, ask).await.unwrap(), reply, "a repeat makes no second branch");
    let branch = reply["session_id"].as_str().unwrap().to_owned();

    let window = reconstruct_session_context_from_events(store, &SessionId::new(&branch)).unwrap().window_messages;
    let said: Vec<_> = window.iter().filter(|m| m.role == Role::User).map(message_text).collect();
    assert_eq!(said, ["alpha"]);
    let (notes, files, events, listed) = store
        .read_with(|db| {
            let texts = |sql: &str| -> rusqlite::Result<Vec<String>> {
                db.prepare(sql)?.query_map([&branch], |row| row.get(0))?.collect()
            };
            Ok((
                texts("SELECT json_extract(content, '$.text') FROM ledger_note WHERE session_id = ?1")?,
                texts("SELECT path_key FROM file_workset WHERE session_id = ?1")?,
                texts("SELECT seq || ' ' || type FROM event WHERE stream_id = ?1 ORDER BY gseq")?,
                texts(
                    "SELECT json_extract(payload_json, '$.title') FROM event
                     WHERE stream_id = 'global' AND type = 'session.listed' AND json_extract(payload_json, '$.session_id') = ?1",
                )?,
            ))
        })
        .unwrap();
    assert_eq!((notes, files), (vec!["alpha".to_owned()], vec!["alpha.rs".to_owned()]));
    // The context comes last: it is what the session starts from.
    let mut kinds = vec!["session.created"];
    kinds.extend(vec!["message.finalized"; window.len()]);
    kinds.push("context.activated");
    assert_eq!(events, kinds.iter().enumerate().map(|(i, kind)| format!("{} {kind}", i + 1)).collect::<Vec<_>>());
    assert_eq!((&reply["seq"], &reply["forked_from_seq"]), (&json!(events.len().to_string()), &json!(cut.to_string())));
    assert_eq!(listed, [reply["title"].as_str().unwrap()]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_keeps_the_automatic_choice_of_the_model() {
    let f = Fixture::new();
    let sid = f.create();
    let chosen = |sid: &str| auto_selection::load(&f.service.store, sid).unwrap();
    let mut automatic = chosen(&sid);
    (automatic.tier_auto, automatic.effort_auto) = (true, true);
    let patch =
        json!({ "session_id": sid, "expected_seq": f.seq(&sid), "patch": { "auto_tier_selection": automatic } });
    f.service.session_update(&f.admin, command("automatic", patch)).await.unwrap();
    let branch = f.service.session_fork(&f.admin, command("branch", json!({ "session_id": sid }))).await.unwrap();
    assert_eq!(chosen(branch["session_id"].as_str().unwrap()), automatic);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_starts_only_from_a_point_that_exists() {
    let f = Fixture::new();
    let sid = f.create();
    let beyond = f.seq(&sid).parse::<u64>().unwrap() + 1;
    for (id, ask, code) in [
        ("beyond", json!({ "session_id": sid, "from_seq": beyond }), -32602),
        ("checkpoint", json!({ "session_id": sid, "from_checkpoint_id": "none" }), -32004),
        ("type", json!({ "session_id": sid, "from_checkpoint_id": 5 }), -32602),
        ("session", json!({ "session_id": "none" }), -32004),
        ("global", json!({ "session_id": "global" }), -32602),
    ] {
        assert_eq!(f.service.session_fork(&f.admin, command(id, ask)).await.unwrap_err().code, code, "{id}");
    }
}

/// Inherited messages keep the numbers of the source, which can be higher than those of the branch.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revert_in_a_branch_takes_back_only_what_the_branch_added() {
    let f = Fixture::new();
    let sid = f.create();
    step(&f, &sid, "alpha").await;
    step(&f, &sid, "omega").await;
    let branch = f.service.session_fork(&f.admin, command("branch", json!({ "session_id": sid }))).await.unwrap();
    let branch = branch["session_id"].as_str().unwrap();
    step(&f, branch, "own").await;
    let window = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(branch)).unwrap();
    let own = window.window_messages.iter().rposition(|m| m.role == Role::User).unwrap();
    let ask = json!({
        "session_id": branch, "mode": "context_only", "before_message_id": window.window_messages[own].id,
    });
    let preview = f.service.session_revert_preview(&f.admin, ask).unwrap();
    assert_eq!(preview["context_messages_removed"], window.window_messages.len() - own, "{preview}");
}

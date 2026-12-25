use super::super::test_support::{command as cmd, Fixture};
use super::*;
use harness_context::LedgerNoteEntry;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn wired_ledger_pin_fork_history_and_host_ops() {
    let f = Fixture::new();
    let sid = f.create();

    // Send one turn so we have messages and events to pin, search, and fork.
    f.service
        .turn_send(
            &f.admin,
            cmd(
                "wb-turn-1",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{ "type": "text", "text": "alpha-unique-needle for workbench test" }]
                }),
            ),
        )
        .await
        .unwrap();
    let reply = f.finalized(&sid).await;
    let msg_id = reply["message_id"].as_str().unwrap().to_owned();

    // 1. ledger.update (upsert) -> ledger.get -> pin.toggle (without expected_seq!) -> ledger.update (delete)
    let up = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "wb-ledger-1",
                json!({
                    "session_id": sid,
                    "action": "upsert",
                    "kind": "decision",
                    "task_key": "task-1",
                    "status": "active",
                    "content": "Decision: use WAL NORMAL",
                    "is_pinned": false
                }),
            ),
        )
        .await
        .unwrap();
    let note_id = up["note"]["id"].as_str().unwrap().to_owned();

    let pin_res = f
        .service
        .pin_toggle(
            &f.admin,
            cmd(
                "wb-pin-1",
                json!({
                    "session_id": sid,
                    "target_kind": "note",
                    "target_id": note_id,
                    "pinned": true
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(pin_res["pinned"], true);

    let pin_msg = f
        .service
        .pin_toggle(
            &f.admin,
            cmd(
                "wb-pin-msg",
                json!({
                    "session_id": sid,
                    "target_kind": "message",
                    "target_id": msg_id,
                    "pinned": true
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(pin_msg["pinned"], true);

    let ledger = f.service.ledger_get(json!({ "session_id": sid })).unwrap();
    assert_eq!(ledger["notes"].as_array().unwrap().len(), 1);
    assert!(ledger["pins"]["notes"].as_array().unwrap().iter().any(|v| v == &note_id));
    assert!(ledger["pins"]["messages"].as_array().unwrap().iter().any(|v| v == &msg_id));

    // 2. h.history (search + read) and h.ledger (read + readonly denial on write)
    let h_search =
        history_tool_from_store(&f.service.store, &sid, &json!({ "action": "search", "query": "alpha-unique-needle" }))
            .unwrap();
    let hits = h_search["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "h.history search must find transcript hit: {h_search}");
    let hit_seq: u64 = hits[0]["seq"].as_str().unwrap().parse().unwrap();
    let h_read =
        history_tool_from_store(&f.service.store, &sid, &json!({ "action": "read", "seq": hit_seq, "max_bytes": 512 }))
            .unwrap();
    assert!(h_read["excerpt"].as_str().unwrap().contains("alpha-unique-needle"));

    let h_led_get = ledger_tool(&f.service.store, &f.service.dispatcher, &sid, None, &json!({ "action": "get" }), true)
        .await
        .unwrap();
    assert_eq!(h_led_get["notes"].as_array().unwrap().len(), 1);
    let h_led_ro_err = ledger_tool(
        &f.service.store,
        &f.service.dispatcher,
        &sid,
        None,
        &json!({ "action": "upsert", "content": "nope" }),
        true,
    )
    .await;
    assert!(matches!(h_led_ro_err, Err(ToolsError::PermissionDenied(_))));

    // 3. session.fork preserves active messages + ledger notes and leaves parent untouched.
    let fork = f
        .service
        .session_fork(
            &f.admin,
            cmd(
                "wb-fork-1",
                json!({
                    "session_id": sid,
                    "title": "Forked Branch"
                }),
            ),
        )
        .await
        .unwrap();
    let forked_sid = fork["session_id"].as_str().unwrap().to_owned();
    assert_ne!(forked_sid, sid);
    assert_eq!(fork["parent_session_id"], sid);
    assert_eq!(fork["title"], "Forked Branch");
    let forked_ledger = f.service.ledger_get(json!({ "session_id": forked_sid })).unwrap();
    assert_eq!(forked_ledger["notes"].as_array().unwrap().len(), 1);

    // 4. ledger.update (delete) removes note cleanly.
    let del = f
        .service
        .ledger_update(
            &f.admin,
            cmd(
                "wb-ledger-del",
                json!({
                    "session_id": sid,
                    "action": "delete",
                    "note_id": note_id
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(del["deleted"], true);
    let after = f.service.ledger_get(json!({ "session_id": sid })).unwrap();
    assert!(after["notes"].as_array().unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn forked_session_gives_the_model_the_parent_window_images_and_ledger() {
    use harness_types::{Block, Message, MessageId, PersistentEvent, Provenance, Role};
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            cmd(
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
    let fork = f.service.session_fork(&f.admin, cmd("fork-src", json!({ "session_id": sid }))).await.unwrap();
    let forked = fork["session_id"].as_str().unwrap().to_owned();
    assert!(parent.len() >= 3);
    assert_eq!(window(&forked).into_iter().map(|m| (m.role, m.blocks)).collect::<Vec<_>>(), parent);
    let ledger = store.read_with(|c| harness_store::queries::latest_bridge_ledger(c, &forked, None)).unwrap();
    assert_eq!(ledger.iter().map(|e| e["text"].as_str().unwrap()).collect::<Vec<_>>(), ["new"]);

    // The branch still owns the image after its parent is gone.
    f.service
        .session_delete(&f.admin, cmd("fork-src-del", json!({ "session_id": sid, "expected_seq": f.seq(&sid) })))
        .await
        .unwrap();
    assert!(store.get_blob(&image.blake3).unwrap().is_some());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn wired_job_and_daemon_rpcs_and_lifecycle_cleanup() {
    let f = Fixture::new();
    let sid = f.create();
    let _ = f.service.ensure_session(&sid).unwrap();

    // job.list / job.get / job.cancel against persisted + live job.
    let now = auth::now_ms();
    f.service
        .store
        .write_with({
            let sid = sid.clone();
            move |tx, _| {
                tx.execute(
                    "INSERT INTO job (id, session_id, kind, state, spec_json, created_at_ms, updated_at_ms)
                         VALUES ('job_test_1', ?1, 'exec', 'running', '{\"command\":\"echo hi\"}', ?2, ?2)",
                    (&sid, now),
                )?;
                Ok(())
            }
        })
        .unwrap();
    let listed = f.service.job_list(json!({ "session_id": sid })).unwrap();
    assert!(listed["jobs"].as_array().unwrap().iter().any(|j| j["job_id"] == "job_test_1"));
    let fetched = f.service.job_get(json!({ "job_id": "job_test_1" })).unwrap();
    assert_eq!(fetched["job"]["state"], "running");
    let cancelled = f.service.job_cancel(&f.admin, cmd("wb-job-cancel", json!({ "job_id": "job_test_1" }))).unwrap();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["state"], "cancelled");

    // daemon.list works cleanly on active session.
    let daemons = f.service.daemon_list(json!({ "session_id": sid })).unwrap();
    assert!(daemons["daemons"].is_array());

    // features.set invalid model_overrides fails atomically without committing command_dedupe.
    let bad_feat = f
        .service
        .features_set(
            &f.admin,
            cmd(
                "feat-atomic-bad",
                json!({
                    "scope": "machine",
                    "model_overrides": { "invalid_no_slash": { "context_window": 1000 } }
                }),
            ),
        )
        .await;
    assert!(bad_feat.is_err());
    let dedupe_n: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM command_dedupe WHERE command_id='feat-atomic-bad'", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(dedupe_n, 0, "failed features.set must not commit command_dedupe");

    // session.archive releases ActiveSessionState; session.delete cleans all per-session maps.
    let seq = f.seq(&sid);
    f.service
        .session_archive(&f.admin, cmd("wb-arch", json!({ "session_id": sid, "expected_seq": seq, "archived": true })))
        .await
        .unwrap();
    assert!(
        !f.service.sessions.lock().unwrap().contains_key(&sid),
        "archiving a session must release ActiveSessionState"
    );

    let seq2 = f.seq(&sid);
    f.service
        .session_delete(&f.admin, cmd("wb-del", json!({ "session_id": sid, "expected_seq": seq2 })))
        .await
        .unwrap();
    assert!(!f.service.session_init_locks.lock().unwrap().contains_key(&sid));
    assert!(!f.service.session_gates.lock().unwrap().contains_key(&sid));
    assert!(!f.service.usage_projections.lock().unwrap().contains_key(&sid));
    assert!(!f.service.registry.subagent_projections.lock().unwrap().contains_key(&sid));
    assert!(!f.service.registry.safety_window_switch.lock().unwrap().contains(&sid));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_gen_is_gated_by_permissions_under_deny_unapproved() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            cmd(
                "create-image-deny",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "deny_unapproved",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = f.service.ensure_session(&sid).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let res = runner
        .execute(
            CallId::new("call-image-deny"),
            "run_code".into(),
            json!({
                "code": "return h.image_gen({ prompt: 'fox', path: 'fox.png' });"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_error, "h.image_gen must be denied under deny_unapproved: {}", res.output);
    assert!(
        res.output.contains("PERMISSION_DENIED"),
        "expected PERMISSION_DENIED from permission gate, got: {}",
        res.output
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn makefun_deliver_is_gated_by_permissions_under_deny_unapproved() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            cmd(
                "create-deliver-deny",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "deny_unapproved",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = f.service.ensure_session(&sid).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let res = runner
        .execute(
            CallId::new("call-deliver-deny"),
            "run_code".into(),
            json!({
                "code": "return h.makefun_deliver({ competition: 'demo', repo: '.' });"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_error, "h.makefun_deliver must be denied under deny_unapproved: {}", res.output);
    assert!(
        res.output.contains("PERMISSION_DENIED"),
        "expected PERMISSION_DENIED from permission gate, got: {}",
        res.output
    );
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

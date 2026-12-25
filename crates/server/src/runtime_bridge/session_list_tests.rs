use super::test_support::{command, Fixture};
use super::*;
use harness_types::DeviceScope;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_session_is_listed_once_for_the_devices_that_follow_all_sessions() {
    let f = Fixture::new();
    let create = command("create-listed", json!({"workspace_id": "isolated", "title": "Desktop session"}));
    let id = f.service.session_create(&f.admin, create.clone()).unwrap()["session_id"].clone();
    // A client that did not see the answer sends the same command again.
    assert_eq!(f.service.session_create(&f.admin, create).unwrap()["session_id"], id);
    assert_eq!(f.events("global", "session.listed"), [json!({"session_id": id, "title": "Desktop session"})]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn backdated_job_advances_directory_cursor_without_regressing_activity() {
    let f = Fixture::new();
    let other = create_named(&f, "activity-other", "Other");
    let path = f._dir.path().join("activity-workspace");
    std::fs::create_dir_all(&path).unwrap();
    let created = f
        .service
        .session_create(
            &f.admin,
            command(
                "activity-new",
                json!({
                    "workspace_id": path.to_string_lossy(), "workspace_path": path.to_string_lossy(), "title": "Recent"
                }),
            ),
        )
        .unwrap();
    let sid = created["session_id"].as_str().unwrap();
    let workspace_id = &created["workspace_id"];
    let recent = auth::now_ms() + 60_000;
    commit_event(
        &f.service.dispatcher,
        sid,
        "message.part",
        Some("activity-run"),
        json!({"text":"latest"}),
        None,
        recent - 100,
    )
    .unwrap();
    let sid_owned = sid.to_owned();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE event SET part_max_at_ms=?2 WHERE stream_id=?1 AND type='message.part'",
                (&sid_owned, recent),
            )?;
            Ok(())
        })
        .unwrap();
    let before = f.service.session_list(json!({})).unwrap();
    commit_event(
        &f.service.dispatcher,
        sid,
        "job.changed",
        None,
        json!({"job_id":"old-job","status":"succeeded"}),
        None,
        1,
    )
    .unwrap();
    let full = f.service.session_list(json!({"limit":1})).unwrap();
    let delta = f.service.session_list(json!({"after_gseq":before["directory_gseq"]})).unwrap();
    assert_eq!(delta["items"].as_array().unwrap().len(), 1);
    assert_eq!(delta["items"][0]["session_id"], sid);
    assert_eq!(delta["items"][0]["last_event_gseq"], delta["directory_gseq"]);
    assert_eq!(delta["items"][0]["last_active_at_ms"], recent);
    assert_eq!(full["items"][0]["session_id"], sid, "must not drop behind {other}");
    let workspaces = full["workspaces"].as_array().unwrap();
    let custom = workspaces.iter().position(|ws| ws["workspace_id"] == *workspace_id).unwrap();
    let isolated = workspaces.iter().position(|ws| ws["workspace_id"] == "isolated").unwrap();
    // The synthetic default workspace can be prepended when there is no default workspace row.
    assert!(custom < isolated, "the backfill must not regress workspace order");
    assert_eq!(workspaces[custom]["last_active_at_ms"], recent);
}

fn create_named(f: &Fixture, cmd_id: &str, title: &str) -> String {
    f.service.session_create(&f.admin, command(cmd_id, json!({"workspace_id": "isolated", "title": title}))).unwrap()
        ["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn list_ids(svc: &RuntimeService, params: Value) -> Vec<String> {
    svc.session_list(params).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["session_id"].as_str().unwrap().to_owned())
        .collect()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_delta_pages_activity_and_reports_running_without_history() {
    let f = Fixture::new();
    let since = f.service.session_list(json!({})).unwrap()["directory_gseq"].clone();
    let first = create_named(&f, "delta-first", "First");
    let second = create_named(&f, "delta-second", "Second");
    f.service.store.write_with({ let first = first.clone(); move |tx, _| {
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms) VALUES ('delta-run',?1,1,'med','test','test','medium','running','{}','{}',0)", [first])?;
        Ok(())
    }}).unwrap();

    let page1 = f.service.session_list(json!({"after_gseq":since,"limit":1})).unwrap();
    assert_eq!(page1["items"][0]["session_id"], first);
    assert_eq!(page1["items"][0]["active_run_id"], "delta-run");
    let page2 = f.service.session_list(json!({"after_gseq":page1["directory_gseq"],"limit":1})).unwrap();
    assert_eq!(page2["items"][0]["session_id"], second);
    assert_eq!(page2["items"][0]["active_run_id"], Value::Null);
    let empty = f.service.session_list(json!({"after_gseq":page2["directory_gseq"]})).unwrap();
    assert_eq!(empty["items"], json!([]));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_sorts_by_last_event_time_and_reorders_on_activity() {
    let f = Fixture::new();
    let s1 = create_named(&f, "create-s1", "First");
    tokio::time::sleep(Duration::from_millis(5)).await;
    let s2 = create_named(&f, "create-s2", "Second");

    // Newly created s2 must appear at the top.
    let initial = f.service.session_list(json!({})).unwrap();
    let items = initial["items"].as_array().unwrap();
    assert_eq!(items[0]["session_id"], s2);
    assert_eq!(items[1]["session_id"], s1);
    let s1_initial_active = items[1]["last_active_at_ms"].as_i64().unwrap();
    assert!(items[0]["last_active_at_ms"].as_i64().unwrap() >= s1_initial_active);

    // Send a turn on s1; both user message and turn completion advance s1's last_active_at_ms to top.
    tokio::time::sleep(Duration::from_millis(5)).await;
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "reply".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "send-s1",
                json!({"session_id": s1, "skip_prefetch": true, "content": [{"type": "text", "text": "hello"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&s1).await;

    let after = f.service.session_list(json!({})).unwrap();
    let after_items = after["items"].as_array().unwrap();
    assert_eq!(after_items[0]["session_id"], s1, "s1 must move to top after activity");
    assert_eq!(after_items[1]["session_id"], s2);
    assert!(after_items[0]["last_active_at_ms"].as_i64().unwrap() > s1_initial_active);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_and_unarchive_persist_across_restart() {
    let f = Fixture::new();
    let s1 = create_named(&f, "arch-create-1", "Keep");
    let s2 = create_named(&f, "arch-create-2", "Archive Me");

    // Archive s2 via session.archive.
    f.service
        .session_archive(
            &f.admin,
            command("arch-s2", json!({"session_id": s2, "expected_seq": f.seq(&s2), "archived": true})),
        )
        .await
        .unwrap();

    assert_eq!(list_ids(&f.service, json!({"archived": false})), vec![s1.clone()]);
    assert_eq!(list_ids(&f.service, json!({"archived": true})), vec![s2.clone()]);

    // Reopen Store + RuntimeService on same data dir to verify persistence across restart.
    let data_dir = f.service.store.root_dir().to_path_buf();
    let reopened_store = Store::open(harness_store::StoreConfig::new(data_dir)).unwrap();
    let reopened_disp = Dispatcher::new(reopened_store.clone()).unwrap();
    let restarted = RuntimeService::new(
        reopened_store,
        reopened_disp,
        f.service.registry.clone(),
        f.service.default_bindings.lock().unwrap().clone(),
    )
    .unwrap();

    assert_eq!(list_ids(&restarted, json!({"archived": false})), vec![s1.clone()]);
    assert_eq!(list_ids(&restarted, json!({"archived": true})), vec![s2.clone()]);
    let archived_item = restarted.session_list(json!({"archived": true})).unwrap()["items"][0].clone();
    assert_eq!(archived_item["archived"], true);

    // Unarchive s2 on restarted service.
    let s2_seq = archived_item["seq"].as_str().unwrap().to_owned();
    restarted
        .session_archive(
            &f.admin,
            command("unarch-s2", json!({"session_id": s2, "expected_seq": s2_seq, "archived": false})),
        )
        .await
        .unwrap();

    assert_eq!(list_ids(&restarted, json!({"archived": true})), Vec::<String>::new());
    let active = list_ids(&restarted, json!({"archived": false}));
    assert_eq!(active, vec![s2, s1]);
    restarted.store.shutdown().unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_session_cannot_be_deleted_and_delete_leaves_no_orphans() {
    let f = Fixture::new();
    let s1 = create_named(&f, "del-create-1", "Active Turn");
    let s2 = create_named(&f, "del-create-2", "Survivor");

    // Pause a turn mid-flight so s1 is actively running.
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::clone(&gate));
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "step1".into() },
        ModelEvent::TextDelta { text: "step2".into() },
    ]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "run-s1",
                json!({"session_id": s1, "skip_prefetch": true, "content": [{"type": "text", "text": "work"}]}),
            ),
        )
        .await
        .unwrap();

    // Wait until first delta is emitted and stream is parked on gate.notified().
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let live = f
                .service
                .registry
                .run_live_states
                .lock()
                .unwrap()
                .values()
                .any(|st| st.lock().unwrap().text.contains("step1"));
            if live {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Deleting while running must be rejected with SESSION_BUSY (-32006).
    let busy_err = f
        .service
        .session_delete(&f.admin, command("del-while-running", json!({"session_id": s1, "expected_seq": f.seq(&s1)})))
        .await
        .unwrap_err();
    assert_eq!(busy_err.code, -32006);
    assert_eq!(busy_err.message, "SESSION_BUSY");

    // Archiving while running must also be rejected with SESSION_BUSY (-32006).
    let arch_busy = f
        .service
        .session_archive(
            &f.admin,
            command("arch-while-running", json!({"session_id": s1, "expected_seq": f.seq(&s1), "archived": true})),
        )
        .await
        .unwrap_err();
    assert_eq!(arch_busy.code, -32006);

    // Stop the turn first, then verify deletion succeeds.
    let run_id = f.events(&s1, "run.started")[0]["run_id"].clone();
    f.service
        .turn_interrupt(
            &f.admin,
            command("stop-s1", json!({"session_id": s1, "run_id": run_id, "reason": "user_stop"})),
        )
        .await
        .unwrap();
    f.runs_finish(&s1, 1).await;
    gate.notify_waiters();

    // Non-manage device must be rejected with FORBIDDEN (-32002).
    let reader = Device {
        id: "dev-reader".into(),
        label: "phone".into(),
        scopes: vec![DeviceScope::Read, DeviceScope::Send],
        auth_revision: 1,
        created_at_ms: 1000,
        expires_at_ms: None,
        revoked_at_ms: None,
    };
    let forbidden = f
        .service
        .session_delete(&reader, command("del-no-manage", json!({"session_id": s1, "expected_seq": f.seq(&s1)})))
        .await
        .unwrap_err();
    assert_eq!(forbidden.code, -32002);

    // Now admin deletes s1.
    let del_cmd = command("del-s1-ok", json!({"session_id": s1, "expected_seq": f.seq(&s1)}));
    let res = f.service.session_delete(&f.admin, del_cmd.clone()).await.unwrap();
    assert_eq!(res["deleted"], true);
    assert_eq!(res["session_id"], s1);

    // Idempotent retry with same command_id returns the exact same result without error.
    let retry = f.service.session_delete(&f.admin, del_cmd).await.unwrap();
    assert_eq!(retry, res);

    // Only s2 remains in session list, and ZERO orphans exist for s1.
    assert_eq!(list_ids(&f.service, json!({})), vec![s2.clone()]);
    let sid_check = s1.clone();
    f.service
        .store
        .read_with(|c| {
            for (name, sql) in [
                ("session", "SELECT COUNT(*) FROM session WHERE id=?1"),
                ("stream", "SELECT COUNT(*) FROM stream WHERE id=?1"),
                ("event", "SELECT COUNT(*) FROM event WHERE stream_id=?1"),
                ("message", "SELECT COUNT(*) FROM message WHERE session_id=?1"),
                ("checkpoint", "SELECT COUNT(*) FROM checkpoint WHERE session_id=?1"),
                ("run", "SELECT COUNT(*) FROM run WHERE session_id=?1"),
                ("inbox", "SELECT COUNT(*) FROM inbox WHERE session_id=?1"),
                ("global listed", "SELECT COUNT(*) FROM event WHERE stream_id='global' AND type='session.listed' AND json_extract(payload_json,'$.session_id')=?1"),
            ] {
                let cnt: i64 = c.query_row(sql, [&sid_check], |r| r.get(0))?;
                assert_eq!(cnt, 0, "orphan remained in {name}");
            }
            let deleted_evts: i64 = c.query_row(
                "SELECT COUNT(*) FROM event WHERE stream_id='global' AND type='session.deleted' AND json_extract(payload_json,'$.session_id')=?1",
                [&sid_check],
                |r| r.get(0),
            )?;
            assert_eq!(deleted_evts, 1, "global session.deleted must be emitted");
            Ok(())
        })
        .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_create_validates_explicit_workspace_path_and_lists_workspaces() {
    let f = Fixture::new();
    let custom_dir = f._dir.path().join("custom-project");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let file_path = f._dir.path().join("not-a-dir.txt");
    std::fs::write(&file_path, b"hello").unwrap();

    // Non-existent path must be rejected.
    let missing_dir = f._dir.path().join("does-not-exist");
    let err_missing = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-missing",
                json!({
                    "workspace_id": missing_dir.to_string_lossy(),
                    "workspace_path": missing_dir.to_string_lossy(),
                    "title": "Bad"
                }),
            ),
        )
        .unwrap_err();
    assert_eq!(err_missing.code, -32602);
    assert_eq!(err_missing.message, "WORKSPACE_PATH_INVALID");

    // File path (not directory) must be rejected.
    let err_file = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-file",
                json!({
                    "workspace_id": file_path.to_string_lossy(),
                    "workspace_path": file_path.to_string_lossy(),
                }),
            ),
        )
        .unwrap_err();
    assert_eq!(err_file.code, -32602);
    assert_eq!(err_file.message, "WORKSPACE_PATH_INVALID");

    // Parent traversal must be rejected.
    let err_parent = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-parent",
                json!({
                    "workspace_id": "../escape",
                    "workspace_path": "../escape",
                }),
            ),
        )
        .unwrap_err();
    assert_eq!(err_parent.code, -32602);

    // Valid existing directory succeeds and appears in session.list workspaces.
    let ok1 = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-ok-1",
                json!({
                    "workspace_id": custom_dir.to_string_lossy(),
                    "workspace_path": custom_dir.to_string_lossy(),
                    "title": "Custom WS"
                }),
            ),
        )
        .unwrap();
    let ws1 = ok1["workspace_id"].as_str().unwrap().to_owned();

    // Reusing the same path with forward slashes reuses the same workspace cleanly without UNIQUE(path_key) error.
    let slash_variant = custom_dir.to_string_lossy().replace('\\', "/");
    let ok2 = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-ok-2",
                json!({
                    "workspace_id": slash_variant,
                    "workspace_path": slash_variant,
                    "title": "Custom WS 2"
                }),
            ),
        )
        .unwrap();
    assert_eq!(ok2["workspace_id"].as_str().unwrap(), ws1);

    let list = f.service.session_list(json!({})).unwrap();
    let workspaces = list["workspaces"].as_array().unwrap();
    assert!(workspaces.iter().any(|w| w["workspace_id"] == "default"));
    assert!(workspaces.iter().any(|w| w["workspace_id"] == ws1));
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_user_message_sets_server_title_once_and_explicit_titles_stay() {
    let f = Fixture::new();
    let sid = create_named(&f, "title-create-1", "会话 9");
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "reply".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "title-send-1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "Fix the worker startup\nwith the long path C:/repo/src/main.rs"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    let changed = f.events(&sid, "session.changed");
    assert_eq!(changed.len(), 1, "the first user message emits exactly one title change");
    assert_eq!(changed[0]["patch"]["title"], "Fix the worker startup");
    assert_eq!(changed[0]["revision_reason"], "first_user_message");
    let listed = f.service.session_list(json!({})).unwrap();
    assert_eq!(listed["items"][0]["title"], "Fix the worker startup");

    // A restart/replay sees the same canonical title.
    let restarted = f.restart();
    let replayed = restarted.session_list(json!({})).unwrap();
    assert_eq!(replayed["items"][0]["title"], "Fix the worker startup");

    // Later messages never rewrite a settled title.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "reply 2".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "title-send-2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "second message"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    assert_eq!(f.events(&sid, "session.changed").len(), 1);
    assert_eq!(f.service.session_list(json!({})).unwrap()["items"][0]["title"], "Fix the worker startup");

    // An explicit title is never replaced by the first message.
    let explicit = create_named(&f, "title-create-2", "Deploy fix");
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "reply 3".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "title-send-3",
                json!({"session_id": explicit, "skip_prefetch": true, "content": [{"type": "text", "text": "automatic title text"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&explicit).await;
    assert!(f.events(&explicit, "session.changed").is_empty());
    let explicit_item = f.service.session_list(json!({})).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == explicit)
        .cloned()
        .unwrap();
    assert_eq!(explicit_item["title"], "Deploy fix");
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_list_workspaces_follow_recent_activity_include_archived_and_mark_missing_dirs() {
    let f = Fixture::new();
    let custom = f._dir.path().join("recent-project");
    std::fs::create_dir_all(&custom).unwrap();
    // The service persists a canonical path. Windows TEMP can use an 8.3 alias;
    // resolve it before removing the test workspace, not after it disappears.
    let expected_path = RuntimeService::display_workspace_path(&custom.canonicalize().unwrap());

    let older = create_named(&f, "ws-recent-old", "Older");
    tokio::time::sleep(Duration::from_millis(8)).await;
    let created = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-recent-custom",
                json!({
                    "workspace_id": custom.to_string_lossy(),
                    "workspace_path": custom.to_string_lossy(),
                    "title": "Recent project"
                }),
            ),
        )
        .unwrap();
    let custom_id = created["workspace_id"].as_str().unwrap().to_owned();
    let newer = created["session_id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(8)).await;
    f.service
        .session_archive(
            &f.admin,
            command("ws-recent-archive", json!({"session_id": newer, "expected_seq": f.seq(&newer), "archived": true})),
        )
        .await
        .unwrap();

    let listed = f.service.session_list(json!({})).unwrap();
    let workspaces = listed["workspaces"].as_array().unwrap();
    let ids: Vec<&str> = workspaces.iter().map(|w| w["workspace_id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"default"), "default workspace must be retained");
    let custom_pos = ids.iter().position(|id| *id == custom_id).expect("custom workspace listed");
    let older_pos = ids.iter().position(|id| *id == "isolated").expect("isolated workspace listed");
    assert!(custom_pos < older_pos, "most recently active workspace comes first: {ids:?}");
    let custom_item = &workspaces[custom_pos];
    assert_eq!(custom_item["session_count"], 1, "archived sessions still count");
    assert_eq!(custom_item["exists"], true);

    // 子会话不在列表里，也不能计入目录的会话数 / Child sessions are not listed, so the directory must not count them either.
    let child = f
        .service
        .session_create(
            &f.admin,
            command(
                "ws-recent-child",
                json!({
                    "workspace_id": custom.to_string_lossy(),
                    "workspace_path": custom.to_string_lossy(),
                    "title": "Child"
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let count_of = |listed: &Value| {
        listed["workspaces"].as_array().unwrap().iter().find(|w| w["workspace_id"] == custom_id).unwrap()
            ["session_count"]
            .clone()
    };
    assert_eq!(count_of(&f.service.session_list(json!({})).unwrap()), 2);
    f.service
        .store
        .write_with({
            let (child, parent) = (child.clone(), newer.clone());
            move |tx, _| {
                tx.execute("UPDATE session SET parent_session_id=?2 WHERE id=?1", (&child, &parent))?;
                Ok(())
            }
        })
        .unwrap();
    assert_eq!(count_of(&f.service.session_list(json!({})).unwrap()), 1, "child sessions are not counted");

    // A directory that disappeared is kept but marked, never silently hidden.
    std::fs::remove_dir_all(&custom).unwrap();
    let after = f.service.session_list(json!({})).unwrap();
    let gone =
        after["workspaces"].as_array().unwrap().iter().find(|w| w["workspace_id"] == custom_id).cloned().unwrap();
    assert_eq!(gone["exists"], false);
    assert_eq!(gone["path_display"], expected_path);
    let _ = older;
}

fn insert_legacy_user_message(f: &Fixture, sid: &str, text: &str) {
    // 模拟 0920590 之前的旧会话数据：首条用户消息已在库里，但标题仍是占位符。
    // Simulate pre-0920590 data: the first user message exists while the title is still a placeholder.
    let blob = f.service.store.put_blob(text.as_bytes(), "text/plain").unwrap();
    let body_hash = blob.blake3.clone();
    let evt_id = format!("evt_legacy_{sid}");
    let msg_id = format!("umsg_legacy_{sid}");
    let now = auth::now_ms();
    let summary = text.to_owned();
    let payload = json!({
        "input_id": format!("inp_legacy_{sid}"),
        "message_id": &msg_id,
        // 与真实数据一致：正文只在 blob 里，payload 没有 text 字段。
        // Matches real data: the body is only in the blob, no text field in the payload.
        "content_deferred": false,
        "content_ref": blob,
        "requested_delivery": "next_turn",
        "device_id": "dev-legacy",
    })
    .to_string();
    let sid = sid.to_owned();
    f.service
        .store
        .write_with(move |tx, _| {
            let current: i64 = tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
            let seq = current + 1;
            tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (seq, &sid))?;
            tx.execute(
                "INSERT INTO event (event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 VALUES (?1,?2,?3,'input.enqueued',1,?4,?5)",
                (&evt_id, &sid, seq, now, &payload),
            )?;
            tx.execute(
                "INSERT INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, NULL, 'user', ?3, ?4, ?5, 0, 1, ?6)",
                (&msg_id, &sid, seq, &body_hash, &summary, &evt_id),
            )?;
            Ok(())
        })
        .unwrap();
}

/// 去掉完成标记，让下一次启动看到“尚未回填”的旧库。
/// Drop the completion marker so the next startup sees a legacy database.
fn clear_title_backfill_marker(f: &Fixture) {
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM meta WHERE key='session_title_backfill_v2'", [])?;
            Ok(())
        })
        .unwrap();
}

fn title_of(svc: &RuntimeService, sid: &str) -> String {
    svc.session_list(json!({})).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == sid)
        .expect("session listed")["title"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_session_with_first_message_is_backfilled_on_startup() {
    let f = Fixture::new();
    let sid = create_named(&f, "legacy-title-1", "会话 7");
    insert_legacy_user_message(&f, &sid, "Fix the worker startup\nwith the long path C:/repo/src/main.rs");
    clear_title_backfill_marker(&f);

    let restarted = f.restart();
    assert_eq!(title_of(&restarted, &sid), "Fix the worker startup");

    let changed = f.events(&sid, "session.changed");
    assert_eq!(changed.len(), 1, "backfill emits exactly one session.changed");
    assert_eq!(changed[0]["patch"]["title"], "Fix the worker startup");
    assert_eq!(changed[0]["revision_reason"], "legacy_title_backfill");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn renamed_session_is_not_overwritten_by_backfill() {
    let f = Fixture::new();
    let sid = create_named(&f, "legacy-title-2", "Deploy fix");
    insert_legacy_user_message(&f, &sid, "automatic title text");
    clear_title_backfill_marker(&f);

    let restarted = f.restart();
    assert_eq!(title_of(&restarted, &sid), "Deploy fix");
    assert!(f.events(&sid, "session.changed").is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn title_backfill_is_marked_done_and_never_runs_twice() {
    let f = Fixture::new();
    let sid = create_named(&f, "legacy-title-3", "Session 3");
    insert_legacy_user_message(&f, &sid, "Backfill me once");
    clear_title_backfill_marker(&f);

    let first = f.restart();
    assert_eq!(title_of(&first, &sid), "Backfill me once");
    assert_eq!(f.events(&sid, "session.changed").len(), 1);

    // 再把标题改成占位符并新增一个旧会话：完成标记存在时第二次启动必须原样放过。
    // Reset the title and add another legacy session: with the completion marker set, a second
    // startup must leave both alone.
    let sid_reset = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE session SET title='Session 3' WHERE id=?1", [&sid_reset])?;
            Ok(())
        })
        .unwrap();
    let late = create_named(&f, "legacy-title-3b", "会话 4");
    insert_legacy_user_message(&f, &late, "must not be backfilled");

    let second = f.restart();
    assert_eq!(title_of(&second, &sid), "Session 3");
    assert_eq!(title_of(&second, &late), "会话 4");
    assert_eq!(f.events(&sid, "session.changed").len(), 1);
    assert!(f.events(&late, "session.changed").is_empty());
    let marked: bool = second
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key='session_title_backfill_v2')", [], |r| {
                r.get(0)
            })?)
        })
        .unwrap();
    assert!(marked);
}

/// 线上曾因这两条语句对每个会话扫一遍事件再排序，一次目录请求近 1 秒并占满读池。
/// These two statements once scanned and sorted every session's events, costing about a second
/// per directory request and exhausting the read pool.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_queries_use_event_indexes() {
    let f = Fixture::new();
    let plans = f
        .service
        .store
        .read_with(|c| {
            let mut list = Vec::<String>::new();
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", sessions::SESSION_LIST_SQL))?;
            let mut rows = q.query((None::<String>, None::<i64>, 100_i64, None::<i64>))?;
            while let Some(r) = rows.next()? {
                list.push(r.get(3)?);
            }
            let mut ws = Vec::<String>::new();
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", sessions::WORKSPACE_LIST_SQL))?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                ws.push(r.get(3)?);
            }
            Ok([list, ws])
        })
        .unwrap();
    for plan in &plans {
        let event_steps: Vec<&String> =
            plan.iter().filter(|step| step.contains(" e USING ") || step.contains("SCAN e")).collect();
        assert!(!event_steps.is_empty(), "{plan:#?}");
        // 用户最后发言走 quota_recent_user_input 部分索引取 MAX（每会话一行）；活动时间走 event_stream_activity_at 直接取第一行；其余只读 event_stream_gseq 的索引页。
        // 旧计划是按 stream_id 取出整个会话的事件行再排序（非覆盖的 event_stream_gseq）。
        // Activity reads the first row of event_stream_activity_at; everything else stays inside
        // event_stream_gseq. The old plan fetched every event row of the session and sorted it.
        for step in &event_steps {
            assert!(
                step.starts_with("SEARCH e USING COVERING INDEX event_stream_gseq ")
                    || (step.starts_with("SEARCH e USING ") && step.contains("INDEX event_stream_activity_at "))
                    || step.starts_with("SEARCH e USING INDEX quota_recent_user_input "),
                "event lookup must not fetch or sort a session's events: {plan:#?}"
            );
        }
        assert!(event_steps.iter().any(|step| step.contains("event_stream_activity_at")), "{plan:#?}");
    }
}

/// 子代理列表每 5 秒取一次；它的事件查询只能按类型走索引，不能把整条流读一遍。
/// The subagent list is fetched every 5 seconds; its event query must go through the type index
/// and never read the whole stream.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_event_query_uses_the_type_index() {
    let f = Fixture::new();
    let plan = f
        .service
        .store
        .read_with(|c| {
            let mut steps = Vec::<String>::new();
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", sessions::SUBAGENT_EVENTS_SQL))?;
            let mut rows = q.query(("s", 100, 105))?;
            while let Some(r) = rows.next()? {
                steps.push(r.get(3)?);
            }
            Ok(steps)
        })
        .unwrap();
    let event_steps: Vec<&String> = plan.iter().filter(|step| step.contains(" event")).collect();
    assert_eq!(event_steps.len(), 2, "{plan:#?}");
    for step in event_steps {
        assert!(
            step.starts_with("SEARCH event USING INDEX event_stream_type_seq (stream_id=? AND type=?")
                && step.contains("seq>? AND seq<?"),
            "{plan:#?}"
        );
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_session_rejects_new_input_until_unarchived() {
    let f = Fixture::new();
    let sid = create_named(&f, "arch-send-create", "Archived");
    f.service
        .session_archive(
            &f.admin,
            command("arch-send-on", json!({"session_id": sid, "expected_seq": f.seq(&sid), "archived": true})),
        )
        .await
        .unwrap();
    let before = f.seq(&sid);
    let send = |id: &str| {
        command(id, json!({"session_id": sid, "content": [{"type": "text", "text": "hello"}], "skip_prefetch": true}))
    };

    let err = f.service.turn_send(&f.admin, send("arch-send-denied")).await.unwrap_err();
    assert_eq!(err.message, "SESSION_ARCHIVED");
    assert_eq!(f.seq(&sid), before, "a rejected send must not write events");
    assert!(f.events(&sid, "input.enqueued").is_empty());
    assert_eq!(list_ids(&f.service, json!({"archived": true})), vec![sid.clone()], "the session stays archived");

    f.service
        .session_archive(
            &f.admin,
            command("arch-send-off", json!({"session_id": sid, "expected_seq": f.seq(&sid), "archived": false})),
        )
        .await
        .unwrap();
    f.service.turn_send(&f.admin, send("arch-send-ok")).await.unwrap();
    f.finalized(&sid).await;
}

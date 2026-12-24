//! The input of a turn is stored once, however often it is sent.

use super::test_support::{command, until, Fixture};
use super::*;

// 接受与定稿共用一条用户消息；幂等重试也不能再创建一条。
// Acceptance and finalization share one user message, including idempotent retries.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_successful_turn_has_one_canonical_user_message_even_after_retry() {
    let f = Fixture::new();
    let sid = f.create();
    let params = command(
        "r2-one-input",
        json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"one canonical message"}]}),
    );
    let first = f.service.turn_send(&f.admin, params.clone()).await.unwrap();
    f.finalized(&sid).await;
    assert_eq!(f.service.turn_send(&f.admin, params).await.unwrap(), first);
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    let users: Vec<_> = f.events(&sid, "message.finalized").into_iter().filter(|e| e["role"] == "user").collect();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["message_id"], inputs[0]["message_id"]);
    let count: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 1);
    let replay = f.restart();
    let timeline = replay.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), 1);
}

// 相同文本不是幂等键；并发工具及进程重启共享同一持久会话。
// Identical text is not an idempotency key; concurrent tools and restarted processes share one session.
#[test]
fn r2_repeated_input_concurrent_write_child() {
    let Ok(root) = std::env::var("HARNESS_R2_COMBINED_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let store = Store::open(harness_store::StoreConfig::new(root.join("data"))).unwrap();
    let sid = std::env::var("HARNESS_R2_COMBINED_SID").unwrap();
    let round = std::env::var("HARNESS_R2_COMBINED_ROUND").unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let (store, root, sid, round, barrier) =
                (store.clone(), root.clone(), sid.clone(), round.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut gateway = ToolGateway::new(root.join("workspace"), store, HarnessFeatures::vanilla_classic());
                gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(sid));
                barrier.wait();
                let path = format!("round-{round}-write-{index}.txt");
                gateway
                    .write(&path, "concurrent write", harness_tools::WriteOptions::default())
                    .expect("concurrent write must persist without constraint conflicts");
                assert_eq!(std::fs::read_to_string(root.join("workspace").join(path)).unwrap(), "concurrent write");
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_repeated_text_distinct_commands_with_concurrent_writes_persist_once() {
    const SENDS: usize = 4;
    let f = Fixture::new();
    let sid = f.create();
    std::fs::create_dir(f._dir.path().join("workspace")).unwrap();
    // Hold the first turn open until both fresh tool processes have finished: tool writes
    // necessarily occur while this session has an accepted, unfinished user turn.
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "pending tools".into() }]);
    let send = |index| {
        command(
            &format!("r2-identical-{index}"),
            json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"same repeated input"}]}),
        )
    };
    f.service.turn_send(&f.admin, send(0)).await.unwrap();
    until("the first turn to start", || !f.events(&sid, "run.started").is_empty()).await;
    let root = f._dir.path().to_owned();
    let child_sid = sid.clone();
    let writes = tokio::task::spawn_blocking(move || {
        (0..2)
            .map(|round| {
                let output = harness_process::command(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "runtime_bridge::turn_input_tests::r2_repeated_input_concurrent_write_child",
                        "--nocapture",
                    ])
                    .env("HARNESS_R2_COMBINED_ROOT", &root)
                    .env("HARNESS_R2_COMBINED_SID", &child_sid)
                    .env("HARNESS_R2_COMBINED_ROUND", round.to_string())
                    .output()
                    .unwrap();
                (
                    output.status.success(),
                    format!(
                        "round {round}: {}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ),
                )
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap();
    assert!(f.events(&sid, "run.finished").is_empty(), "writes must overlap the first turn");
    gate.notify_one();
    f.finalized(&sid).await;
    for index in 1..SENDS {
        f.service.turn_send(&f.admin, send(index)).await.unwrap();
        until("the repeated turn to finish", || f.events(&sid, "run.finished").len() > index).await;
    }
    let inputs = f.events(&sid, "input.enqueued");
    let users: Vec<_> =
        f.events(&sid, "message.finalized").into_iter().filter(|event| event["role"] == "user").collect();
    let (user_rows, event_rows, distinct_event_ids, file_rows): (i64, i64, i64, i64) = f.service.store.read_with(|c| {
        Ok((
            c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?,
            c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?,
            c.query_row("SELECT COUNT(DISTINCT event_id) FROM event", [], |r| r.get(0))?,
            c.query_row("SELECT COUNT(*) FROM file_change fc JOIN event e ON e.gseq=fc.completed_gseq WHERE e.stream_id=?1 AND fc.phase='applied'", [&sid], |r| r.get(0))?,
        ))
    }).unwrap();
    // Aggregate failures so the negative control exposes both independent P0 regressions.
    let mut failures = Vec::new();
    if user_rows != SENDS as i64 {
        failures.push(format!("expected {SENDS} user rows, got {user_rows}"));
    }
    for (ok, diagnostic) in &writes {
        if !ok {
            failures.push(diagnostic.clone());
        }
    }
    if file_rows != 8 {
        failures.push(format!("expected 8 applied file changes, got {file_rows}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(inputs.len(), SENDS);
    assert_eq!(users.len(), SENDS);
    let accepted_ids: BTreeSet<_> = inputs.iter().map(|e| e["message_id"].as_str().unwrap()).collect();
    assert_eq!(accepted_ids.len(), SENDS, "distinct commands must not dedupe identical text");
    for (input, user) in inputs.iter().zip(&users) {
        assert_eq!(input["text"], "same repeated input");
        assert_eq!(input["message_id"], user["message_id"]);
        let rows: i64 = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM message WHERE session_id=?1 AND id=?2 AND role='user'",
                    (&sid, input["message_id"].as_str().unwrap()),
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(rows, 1, "each accepted send must have exactly one durable user row");
    }
    assert_eq!(event_rows, distinct_event_ids);
    assert_eq!(f.events(&sid, "run.finished").len(), SENDS);
    assert!(f.events(&sid, "run.finished").iter().all(|e| e["status"] == "succeeded"));
    assert_eq!(f.events(&sid, "file.change").iter().filter(|e| e["phase"] == "applied").count(), 8);
    let replay = f.restart().session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert_eq!(replay["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), SENDS);
}

// The durable idempotency key is (device_id, command_id), never message text.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_same_message_idempotency_key_concurrently_persists_one_row() {
    let f = Fixture::new();
    let sid = f.create();
    let params = command(
        "r2-same-key",
        json!({
            "session_id": sid, "skip_prefetch": true,
            "content": [{"type": "text", "text": "one accepted input"}]
        }),
    );
    let (first, second) =
        tokio::join!(f.service.turn_send(&f.admin, params.clone()), f.service.turn_send(&f.admin, params.clone()),);
    let first = first.unwrap();
    assert_eq!(second.unwrap(), first);
    f.finalized(&sid).await;
    let restarted = f.restart();
    assert_eq!(restarted.turn_send(&f.admin, params).await.unwrap(), first);
    assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    let enqueued = &f.events(&sid, "input.enqueued")[0];
    assert_eq!(enqueued["command_id"], "r2-same-key");
    assert_eq!(enqueued["device_id"], f.admin.id);
    let accepted = enqueued["message_id"].clone();
    let (rows, dedupe): (i64, i64) = f
        .service
        .store
        .read_with(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?,
                c.query_row("SELECT COUNT(*) FROM command_dedupe WHERE command_id='r2-same-key'", [], |r| r.get(0))?,
            ))
        })
        .unwrap();
    assert_eq!((rows, dedupe), (1, 1));
    let finalized: Vec<_> = f.events(&sid, "message.finalized").into_iter().filter(|e| e["role"] == "user").collect();
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0]["message_id"], accepted);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_user_message_upsert_by_canonical_id_is_idempotent() {
    use harness_runtime::{persist_turn_commit, StoreTurnCommitRequest, TowerStateSnapshot};
    let f = Fixture::new();
    let sid = f.create();
    let message = Message {
        id: harness_types::MessageId::new("accepted-canonical-id"),
        seq: 0,
        role: Role::User,
        blocks: vec![Block::Text { text: "same accepted message".into() }],
        extracted_notes: vec![],
        skeletal_summary: "same accepted message".into(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId::new(&f.admin.id) },
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let mut finalized_seq = 0;
    for attempt in 0..2 {
        let mut request = StoreTurnCommitRequest {
            session_id: SessionId::new(&sid),
            run_id: RunId::new("same-accepted-run"),
            messages: vec![message.clone()],
            prior_window_messages: vec![],
            extracted_notes: vec![],
            checkpoint_id: harness_types::CheckpointId::new(format!("retry-checkpoint-{attempt}")),
            is_tx_start: false,
            has_applied_writes: false,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
            tower_state: TowerStateSnapshot::default(),
            context_hash: String::new(),
            at_ms: auth::now_ms(),
        };
        persist_turn_commit(&f.service.store, &mut request).unwrap();
        let (count, seq): (i64, i64) = f
            .service
            .store
            .read_with(|c| {
                Ok((
                    c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| {
                        r.get(0)
                    })?,
                    c.query_row("SELECT finalized_seq FROM message WHERE id='accepted-canonical-id'", [], |r| {
                        r.get(0)
                    })?,
                ))
            })
            .unwrap();
        assert_eq!(count, 1, "repeated writes of the same canonical key must keep one row");
        assert!(seq > finalized_seq, "finalization must update, not silently ignore the canonical row");
        finalized_seq = seq;
    }
}

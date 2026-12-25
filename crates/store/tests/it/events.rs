//! Commands, the events they append, and reading them back.

use std::sync::{Arc, Barrier};

use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::{AppendEventRequest, CreateSessionRequest, IdempotentCommand, Store, StoreConfig, StoreError};
use harness_types::{CommandId, DeviceId, EventId, RpcErrorCode, SessionId, StreamId, Tier, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::support::{insert_device, setup_base};

#[test]
fn a_command_sent_by_eight_threads_runs_once() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (device_id, _ws, session_id) = setup_base(&store);

    let threads = 8;
    let rounds = 10;

    for round in 0..rounds {
        let expected_seq = 1 + round as u64;
        let cmd_id = CommandId::new(format!("cmd-round-{round}"));
        let event_id = EventId::new(format!("ev-round-{round}"));
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);

        for tid in 0..threads {
            let store_c = store.clone();
            let device_c = device_id.clone();
            let session_c = session_id.clone();
            let cmd_c = cmd_id.clone();
            let ev_c = event_id.clone();
            let barrier_c = Arc::clone(&barrier);

            handles.push(std::thread::spawn(move || {
                barrier_c.wait();
                store_c
                    .append_event_idempotent(
                        IdempotentCommand {
                            device_id: device_c,
                            command_id: cmd_c,
                            method: "turn.send".to_owned(),
                            params_hash: format!("hash-{round}"),
                            expected_seq: Some(expected_seq),
                            created_at_ms: 2_000 + round as i64 + tid as i64,
                        },
                        AppendEventRequest {
                            event_id: ev_c,
                            stream_id: StreamId::new(session_c.as_str()),
                            event_type: "input.enqueued".to_owned(),
                            event_version: 1,
                            at_ms: 2_000 + round as i64,
                            operation_id: None,
                            run_id: None,
                            payload_json: json!({"round": round}),
                        },
                    )
                    .expect("idempotent append must succeed")
            }));
        }

        let mut outcomes = Vec::with_capacity(threads);
        for h in handles {
            outcomes.push(h.join().expect("thread join"));
        }

        let fresh_count = outcomes.iter().filter(|o| !o.replayed).count();
        let replay_count = outcomes.iter().filter(|o| o.replayed).count();
        assert_eq!(fresh_count, 1, "exactly one thread must execute fresh write");
        assert_eq!(replay_count, threads - 1);

        let first = &outcomes[0];
        for o in &outcomes {
            assert_eq!(o.accepted_gseq, first.accepted_gseq);
            assert_eq!(o.result, first.result);
        }
        assert_eq!(first.result.seq, expected_seq + 1);
    }

    // Total seq should be 1 (session.created) + 10 rounds = 11.
    let last_seq = store.get_stream_last_seq(session_id.as_str()).expect("get last seq").expect("stream exists");
    assert_eq!(last_seq, 11);

    let events = store.list_events(session_id.as_str(), 0, 100).expect("list events");
    assert_eq!(events.len(), 11);

    // Same command_id with different params_hash must fail with CommandConflict.
    let conflict = store
        .append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new("cmd-round-0"),
                method: "turn.send".to_owned(),
                params_hash: "different-hash".to_owned(),
                expected_seq: Some(1),
                created_at_ms: 9_999,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-unused"),
                stream_id: StreamId::new(session_id.as_str()),
                event_type: "input.enqueued".to_owned(),
                event_version: 1,
                at_ms: 9_999,
                operation_id: None,
                run_id: None,
                payload_json: json!({}),
            },
        )
        .expect_err("different params must conflict");
    assert!(matches!(conflict, StoreError::CommandConflict { .. }));
    assert_eq!(conflict.rpc_code(), RpcErrorCode::CommandConflict);
}

#[test]
fn a_stale_expected_seq_is_a_conflict() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (device_id, _ws, session_id) = setup_base(&store);

    let err = store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: device_id.clone(),
                command_id: CommandId::new("cmd-stale-1"),
                method: "session.update".to_owned(),
                params_hash: "p1".to_owned(),
                expected_seq: Some(99),
                created_at_ms: 3_000,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-stale-1"),
                stream_id: StreamId::new(session_id.as_str()),
                event_type: "session.changed".to_owned(),
                event_version: 1,
                at_ms: 3_000,
                operation_id: None,
                run_id: None,
                payload_json: json!({}),
            },
        )
        .expect_err("stale expected_seq must fail");

    assert!(matches!(err, StoreError::RevisionConflict { expected_seq: 99, actual_seq: 1, .. }));
    assert_eq!(err.rpc_code(), RpcErrorCode::RevisionConflict);
    assert_eq!(err.code_name(), "REVISION_CONFLICT");

    // Failed command must not advance seq or poison command_dedupe.
    assert_eq!(store.get_stream_last_seq(session_id.as_str()).expect("last seq"), Some(1));
    let ok = store
        .append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new("cmd-stale-1"),
                method: "session.update".to_owned(),
                params_hash: "p1".to_owned(),
                expected_seq: Some(1),
                created_at_ms: 3_001,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-stale-1"),
                stream_id: StreamId::new(session_id.as_str()),
                event_type: "session.changed".to_owned(),
                event_version: 1,
                at_ms: 3_001,
                operation_id: None,
                run_id: None,
                payload_json: json!({}),
            },
        )
        .expect("retry with correct expected_seq must succeed");
    assert!(!ok.replayed);
    assert_eq!(ok.result.seq, 2);
}

/// The search table has no reader, so the store turns the triggers off that fill it. They cost a
/// scan of the whole table for each message.
#[test]
fn message_writes_leave_the_unused_search_table_alone() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, _ws, session_id) = setup_base(&store);

    let body = store.put_blob(b"hello", "text/plain").expect("body");
    store
        .write_with(move |tx, _| {
            let payload = json!({});
            let event = append_in_tx(
                tx,
                &NewEvent {
                    event_id: "ev-msg-1",
                    stream_id: session_id.as_str(),
                    kind: "message.finalized",
                    at_ms: 1_100,
                    operation_id: None,
                    run_id: None,
                    payload: &payload,
                },
            )?;
            tx.execute(
                "INSERT INTO message (id, session_id, role, finalized_seq, body_hash, skeletal_summary, complete, source_event_id)
                 VALUES ('msg-1', ?1, 'user', ?2, ?3, 'hello', 1, 'ev-msg-1')",
                (session_id.as_str(), event.seq as i64, &body.blake3),
            )?;
            Ok(())
        })
        .expect("write a message");
    let search_rows = || -> i64 {
        store
            .read_with(|conn| Ok(conn.query_row("SELECT count(*) FROM message_search", [], |r| r.get(0))?))
            .expect("count search rows")
    };
    assert_eq!(search_rows(), 0);

    // A row written by an older version is only removed together with its session.
    store
        .write_with(|tx, _| {
            tx.execute("INSERT INTO message_search(message_id, skeletal_text) VALUES ('msg-1', 'old')", [])?;
            tx.execute("UPDATE message SET is_squashed = 1 WHERE id = 'msg-1'", [])?;
            tx.execute("DELETE FROM message WHERE id = 'msg-1'", [])?;
            Ok(())
        })
        .expect("squash and delete the message");
    assert_eq!(search_rows(), 1);
}

/// The envelope check is a temporary trigger on the connection whose schema triggers are off.
#[test]
fn an_event_without_an_object_payload_is_refused_by_an_open_store() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    setup_base(&store);

    let append = |payload: &'static str| {
        store.write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO event(event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                 VALUES ('ev-direct', 'sess-1', 2, 'message.finalized', 1, 1100, ?1)",
                [payload],
            )?;
            Ok(())
        })
    };
    let refused = append("[]").expect_err("an array is not an event payload");
    assert!(refused.to_string().contains("invalid persistent event envelope"), "{refused}");
    append("{}").expect("an object payload is stored");
}

#[test]
fn bridge_ledger_selects_latest_states_at_the_requested_cut() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    let (_, _, session) = setup_base(&store);
    let session_for_write = session.clone();
    store.write_with(move |tx, _| {
        let session = &session_for_write;
        for (seq, note, task, row_status, wire_status) in [
            (2, "bridge-ledger-2", "older", "active", "in_progress"),
            (3, "bridge-ledger-3", "newer", "blocked", "blocked"),
            (4, "bridge-ledger-4", "older", "done", "done"),
            (5, "manual-note-5", "newer", "active", "in_progress"),
        ] {
            let event = format!("ledger-test-{seq}");
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 VALUES (?1,?2,?3,'note.recorded',1,?3,'{}')",
                (&event, session.as_str(), seq),
            )?;
            tx.execute(
                "INSERT INTO ledger_note(id,session_id,kind,task_key,status,content,source_event_id,created_at_ms,updated_at_ms)
                 VALUES (?1,?2,'progress',?3,?4,?5,?6,?7,?7)",
                (note, session.as_str(), task, row_status,
                 json!({"task_id":task,"status":wire_status}).to_string(), &event, seq),
            )?;
        }
        Ok(())
    }).unwrap();

    let read =
        |cut| store.read_with(|db| harness_store::queries::latest_bridge_ledger(db, session.as_str(), cut)).unwrap();
    assert_eq!(read(Some(2)), vec![json!({"task_id":"older","status":"in_progress"})]);
    assert_eq!(
        read(Some(3)),
        vec![json!({"task_id":"newer","status":"blocked"}), json!({"task_id":"older","status":"in_progress"}),]
    );
    assert_eq!(
        read(None),
        vec![json!({"task_id":"newer","status":"blocked"}), json!({"task_id":"older","status":"done"}),]
    );
    assert_eq!(read(Some(5)), read(None));
}

#[test]
fn workspace_ids_keep_their_path_and_a_new_session_checks_its_expected_seq() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

    let dev = insert_device(&store, "dev-1");

    // 1. create_workspace normalizes path_key and rejects conflicting rebind.
    let ws1 = WorkspaceId::new("ws-norm");
    store.create_workspace(ws1.clone(), r"D:\MyProj\", r"D:\MyProj\", 1_000).expect("create ws");
    // Re-calling with equivalent path_key is idempotent.
    let equiv = if cfg!(windows) { "d:/myproj" } else { "D:/MyProj" };
    store.create_workspace(ws1.clone(), "D:/MyProj", equiv, 1_001).expect("idempotent normalized ws");
    // Re-calling same id with different path_key must fail.
    let rebind_err = store
        .create_workspace(ws1.clone(), "D:/Other", "d:/other", 1_002)
        .expect_err("rebind workspace id to different path_key must fail");
    assert!(matches!(rebind_err, StoreError::InvalidArgument(_)));

    // 2. create_session enforces expected_seq.
    let sess = SessionId::new("sess-seq");
    let seq_err = store
        .create_session(CreateSessionRequest {
            session_id: sess.clone(),
            workspace_id: ws1.clone(),
            title: "t".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "b".to_owned(),
            model_id: "m".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_000,
            event_id: EventId::new("ev-s-bad"),
            command: Some(IdempotentCommand {
                device_id: dev.clone(),
                command_id: CommandId::new("cmd-create-bad"),
                method: "session.create".to_owned(),
                params_hash: "h".to_owned(),
                expected_seq: Some(5),
                created_at_ms: 1_000,
            }),
        })
        .expect_err("expected_seq=5 on new session must return RevisionConflict");
    assert!(matches!(seq_err, StoreError::RevisionConflict { expected_seq: 5, actual_seq: 0, .. }));

    let created = store
        .create_session(CreateSessionRequest {
            session_id: sess.clone(),
            workspace_id: ws1,
            title: "t".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "b".to_owned(),
            model_id: "m".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_001,
            event_id: EventId::new("ev-s-ok"),
            command: Some(IdempotentCommand {
                device_id: dev.clone(),
                command_id: CommandId::new("cmd-create-ok"),
                method: "session.create".to_owned(),
                params_hash: "h".to_owned(),
                expected_seq: Some(0),
                created_at_ms: 1_001,
            }),
        })
        .expect("expected_seq=0 must succeed");
    assert_eq!(created.result.seq, 1);
}

#[test]
fn empty_inputs_are_refused() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

    assert!(matches!(
        store.create_workspace(WorkspaceId::new("w1"), "D:/a", "   ", 1),
        Err(StoreError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.append_event_idempotent(
            IdempotentCommand {
                device_id: DeviceId::new("missing"),
                command_id: CommandId::new("c1"),
                method: "m".to_owned(),
                params_hash: "p".to_owned(),
                expected_seq: None,
                created_at_ms: 1,
            },
            AppendEventRequest {
                event_id: EventId::new("e1"),
                stream_id: StreamId::new("missing-stream"),
                event_type: "t".to_owned(),
                event_version: 1,
                at_ms: 1,
                operation_id: None,
                run_id: None,
                payload_json: json!({}),
            }
        ),
        Err(StoreError::NotFound { .. })
    ));
}

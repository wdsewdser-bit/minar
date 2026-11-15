use std::fs;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use harness_store::{
    apply_migrations_with, AppendEventRequest, BlobStorageKind, CreateCheckpointRequest,
    CreateSessionRequest, IdempotentCommand, MessageSearchEntry, Migration,
    RecordFileChangeRequest, RecordMessageRequest, SearchMessagesQuery, Store, StoreConfig,
    StoreError, INLINE_BLOB_THRESHOLD, MIGRATIONS,
};
use harness_types::{
    BlobRef, ChangeId, CheckpointId, CommandId, DeviceId, DeviceScope, EventId, MessageId,
    RevertMode, SessionId, StreamId, Tier, WorkspaceId,
};
use rusqlite::{params, Connection};
use serde_json::json;
use tempfile::TempDir;

fn setup_base(store: &Store) -> (DeviceId, WorkspaceId, SessionId) {
    let device_id = DeviceId::new("dev-1");
    let workspace_id = WorkspaceId::new("ws-1");
    let session_id = SessionId::new("sess-1");

    store
        .register_device(
            device_id.clone(),
            "test-device",
            "native",
            "tok-hash-1",
            &[DeviceScope::Read, DeviceScope::Send, DeviceScope::Exec],
            1_000,
        )
        .expect("register device");
    store
        .create_workspace(workspace_id.clone(), "D:/Harness", "d:/harness", 1_000)
        .expect("create workspace");
    store
        .create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "regression session".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "fake".to_owned(),
            model_id: "fake-model".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_001,
            event_id: EventId::new("ev-session-created"),
            command: None,
        })
        .expect("create session");

    (device_id, workspace_id, session_id)
}

#[test]
fn high1_disk_fail_closed_protects_all_record_entries_and_post_write_space() {
    // 1. Under < 1 GiB, record_message, record_file_change, create_checkpoint must fail closed.
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(512 * 1024 * 1024); // 512 MiB < 1 GiB
    let store = Store::open(cfg).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);

    let big = vec![0x5Au8; INLINE_BLOB_THRESHOLD + 1024];

    let msg_err = store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-full"),
            session_id: sess.clone(),
            run_id: None,
            role: "user".to_owned(),
            body_bytes: big.clone(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "big".to_owned(),
            rationale_text: String::new(),
            is_pinned: false,
            complete: true,
            at_ms: 2_000,
            event_id: EventId::new("ev-msg-full"),
        })
        .expect_err("record_message > 32KiB must fail closed");
    assert!(matches!(msg_err, StoreError::StorageFull { .. }));

    let fc_err = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-full"),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/big.bin".to_owned(),
            path_key: "src/big.bin".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(big.clone()),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-full"),
            at_ms: 2_001,
        })
        .expect_err("record_file_change > 32KiB must fail closed");
    assert!(matches!(fc_err, StoreError::StorageFull { .. }));

    let big_spec = json!({ "padding": "x".repeat(INLINE_BLOB_THRESHOLD + 512) });
    let cp_err = store
        .create_checkpoint(CreateCheckpointRequest {
            checkpoint_id: CheckpointId::new("cp-full"),
            session_id: sess.clone(),
            through_seq: 1,
            through_gseq: 1,
            epoch_no: 1,
            basis_checkpoint_id: None,
            context_spec_json: big_spec,
            context_hash: "ctx-full".to_owned(),
            file_change_cut: 1,
            is_tx_start: false,
            has_applied_writes: false,
            created_at_ms: 2_002,
        })
        .expect_err("create_checkpoint > 32KiB must fail closed");
    assert!(matches!(cp_err, StoreError::StorageFull { .. }));

    // Ensure no blob files or temp files were created.
    let blobs_entries: Vec<_> = fs::read_dir(tmp.path().join("blobs"))
        .expect("read blobs")
        .collect();
    assert!(blobs_entries.is_empty(), "no blobs or tmp files should remain");

    // 2. Post-write remaining space check: 1 GiB + 16 KiB available, writing 64 KiB drops below 1 GiB.
    let tmp2 = TempDir::new().expect("tempdir 2");
    let mut cfg2 = StoreConfig::new(tmp2.path());
    cfg2.simulated_free_bytes = Some(1024 * 1024 * 1024 + 16 * 1024);
    let store2 = Store::open(cfg2).expect("open store2");
    assert!(!store2.disk_space_status().expect("status").fail_closed);

    let err_post = store2
        .put_blob(&vec![0x77u8; 64 * 1024], "application/octet-stream")
        .expect_err("post-write remaining space < 1 GiB must reject before creating tmp file");
    assert!(matches!(err_post, StoreError::StorageFull { .. }));
    assert_eq!(
        fs::read_dir(tmp2.path().join("blobs")).expect("dir").count(),
        0
    );

    // 3. Combined before + after blobs in record_file_change exceeding post-write margin.
    let tmp3 = TempDir::new().expect("tempdir 3");
    let mut cfg3 = StoreConfig::new(tmp3.path());
    cfg3.simulated_free_bytes = Some(1024 * 1024 * 1024 + 80 * 1024);
    let store3 = Store::open(cfg3).expect("open store3");
    let (_d3, ws3, sess3) = setup_base(&store3);

    let err_combo = store3
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-combo"),
            workspace_id: ws3,
            session_id: sess3,
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/combo.bin".to_owned(),
            path_key: "src/combo.bin".to_owned(),
            operation: "replace".to_owned(),
            before_bytes: Some(vec![0x11u8; 64 * 1024]),
            after_bytes: Some(vec![0x22u8; 64 * 1024]),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-combo"),
            at_ms: 2_100,
        })
        .expect_err("combined before+after pushing below fail_closed must reject and rollback before blob");
    assert!(matches!(err_combo, StoreError::StorageFull { .. }));
    assert_eq!(
        fs::read_dir(tmp3.path().join("blobs")).expect("dir3").count(),
        0,
        "before_bytes blob must be cleaned up on after_bytes StorageFull"
    );
}

#[test]
fn high2_record_file_change_completed_gseq_workspace_ownership_and_operation_rules() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws1, sess1) = setup_base(&store);

    let ws2 = WorkspaceId::new("ws-2");
    store
        .create_workspace(ws2.clone(), "D:/Other", "d:/other", 1_000)
        .expect("create ws2");

    // 1. prepared & uncertain must have completed_gseq = NULL; applied & restored must have Some(gseq).
    let g_prep = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-prep"),
            workspace_id: ws1.clone(),
            session_id: sess1.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_owned(),
            event_id: EventId::new("ev-fc-prep"),
            at_ms: 2_000,
        })
        .expect("prepared change");

    let g_unc = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-unc"),
            workspace_id: ws1.clone(),
            session_id: sess1.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "replace".to_owned(),
            before_bytes: Some(b"old".to_vec()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "uncertain".to_owned(),
            event_id: EventId::new("ev-fc-unc"),
            at_ms: 2_001,
        })
        .expect("uncertain change");

    let g_app = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-app"),
            workspace_id: ws1.clone(),
            session_id: sess1.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"new".to_vec()),
            unified_diff: "+new".to_owned(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-app"),
            at_ms: 2_002,
        })
        .expect("applied change");

    let g_res = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-res"),
            workspace_id: ws1.clone(),
            session_id: sess1.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "delete".to_owned(),
            before_bytes: Some(b"new".to_vec()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "restored".to_owned(),
            event_id: EventId::new("ev-fc-res"),
            at_ms: 2_003,
        })
        .expect("restored change");

    let phases: Vec<(String, i64, Option<i64>)> = store
        .read_with(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, prepared_gseq, completed_gseq FROM file_change ORDER BY prepared_gseq ASC",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .expect("query phases");
    assert_eq!(
        phases,
        vec![
            ("fc-prep".to_owned(), g_prep as i64, None),
            ("fc-unc".to_owned(), g_unc as i64, None),
            ("fc-app".to_owned(), g_app as i64, Some(g_app as i64)),
            ("fc-res".to_owned(), g_res as i64, Some(g_res as i64)),
        ]
    );

    // 2. Cross-workspace session mismatch must fail with InvalidArgument.
    let cross_err = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-cross"),
            workspace_id: ws2,
            session_id: sess1.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/x.rs".to_owned(),
            path_key: "src/x.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"x".to_vec()),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-cross"),
            at_ms: 2_004,
        })
        .expect_err("session belonging to ws1 must reject ws2");
    assert!(matches!(cross_err, StoreError::InvalidArgument(_)));

    // 3. Invalid operation + before/after combinations must fail with InvalidArgument.
    let invalid_cases = [
        ("create", "applied", Some(b"old".as_slice()), None),
        ("replace", "applied", None, Some(b"new".as_slice())),
        ("delete", "applied", Some(b"old".as_slice()), Some(b"new".as_slice())),
        ("create", "prepared", Some(b"old".as_slice()), None),
        ("replace", "prepared", Some(b"old".as_slice()), Some(b"new".as_slice())),
        ("rename", "applied", Some(b"old".as_slice()), Some(b"new".as_slice())),
        ("create", "bogus", None, Some(b"new".as_slice())),
    ];
    for (idx, (op, phase, before, after)) in invalid_cases.iter().enumerate() {
        let err = store
            .record_file_change(RecordFileChangeRequest {
                change_id: ChangeId::new(format!("fc-bad-{idx}")),
                workspace_id: ws1.clone(),
                session_id: sess1.clone(),
                call_id: None,
                source_checkpoint_id: None,
                path_display: "src/bad.rs".to_owned(),
                path_key: "src/bad.rs".to_owned(),
                operation: (*op).to_owned(),
                before_bytes: before.map(|b| b.to_vec()),
                after_bytes: after.map(|b| b.to_vec()),
                unified_diff: String::new(),
                phase: (*phase).to_owned(),
                event_id: EventId::new(format!("ev-bad-{idx}")),
                at_ms: 2_010 + idx as i64,
            })
            .expect_err("invalid operation/phase/before/after must be rejected");
        assert!(matches!(err, StoreError::InvalidArgument(_)));
    }

    // 4. DDL CHECK must also reject raw SQL insert with after_exists=1 and after_blob_hash=NULL.
    store.shutdown().expect("shutdown");
    let raw = Connection::open(tmp.path().join("database.sqlite")).expect("raw open");
    let ddl_err = raw.execute(
        "INSERT INTO file_change (
            id, workspace_id, path_display, path_key, operation,
            before_exists, after_exists, after_blob_hash, after_blake3,
            metadata_json, phase, prepared_gseq, completed_gseq
         ) VALUES ('raw-1', 'ws-1', 'a', 'a', 'create', 0, 1, NULL, 'deadbeef', '{}', 'applied', 1, 1)",
        [],
    );
    assert!(ddl_err.is_err(), "DDL CHECK must reject after_blob_hash IS NULL");
}

#[test]
fn high3_concurrent_shutdown_drains_writes_and_propagates_errors_and_panics() {
    // 1. Concurrent writers racing with shutdown: every Ok write must persist; no dropped writes.
    for round in 0..5 {
        let tmp = TempDir::new().expect("tempdir");
        let mut cfg = StoreConfig::new(tmp.path());
        cfg.queue_capacity = 4;
        let store = Store::open(cfg).expect("open");
        let (_d, _w, sess) = setup_base(&store);

        let barrier = Arc::new(Barrier::new(5));
        let mut writer_handles = Vec::new();
        for tid in 0..4 {
            let s = store.clone();
            let b = Arc::clone(&barrier);
            let sid = sess.clone();
            writer_handles.push(std::thread::spawn(move || {
                b.wait();
                let mut committed = Vec::new();
                for i in 0..10 {
                    let mid = format!("m-{round}-{tid}-{i}");
                    let eid = format!("e-{round}-{tid}-{i}");
                    match s.record_message(RecordMessageRequest {
                        message_id: MessageId::new(&mid),
                        session_id: sid.clone(),
                        run_id: None,
                        role: "user".to_owned(),
                        body_bytes: mid.as_bytes().to_vec(),
                        media_type: "text/plain".to_owned(),
                        skeletal_summary: mid.clone(),
                        rationale_text: String::new(),
                        is_pinned: false,
                        complete: true,
                        at_ms: 3_000 + i,
                        event_id: EventId::new(&eid),
                    }) {
                        Ok(_) => committed.push(mid),
                        Err(StoreError::ChannelClosed) => break,
                        Err(other) => panic!("unexpected write error during shutdown race: {other}"),
                    }
                }
                committed
            }));
        }

        let s_shut = store.clone();
        let b_shut = Arc::clone(&barrier);
        let shut_handle = std::thread::spawn(move || {
            b_shut.wait();
            std::thread::sleep(Duration::from_millis(2));
            s_shut.shutdown().expect("shutdown must succeed");
        });

        let mut expected_ids = Vec::new();
        for h in writer_handles {
            expected_ids.extend(h.join().expect("writer join"));
        }
        shut_handle.join().expect("shutdown join");

        // Verify in database.sqlite directly that ALL Ok writes are durable.
        let raw = Connection::open(tmp.path().join("database.sqlite")).expect("raw");
        let count: i64 = raw
            .query_row("SELECT COUNT(*) FROM message", [], |r| r.get(0))
            .expect("count");
        assert_eq!(count as usize, expected_ids.len());
    }

    // 2. Active external reader blocking wal_checkpoint(TRUNCATE) must propagate error on shutdown().
    {
        let tmp = TempDir::new().expect("tempdir busy");
        let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
        let (_d, _w, sess) = setup_base(&store);

        let ext = Connection::open(tmp.path().join("database.sqlite")).expect("ext open");
        ext.execute_batch("BEGIN; SELECT COUNT(*) FROM stream;")
            .expect("hold read snapshot");

        // Perform a write so WAL has frames that cannot be truncated while ext holds snapshot.
        store
            .record_message(RecordMessageRequest {
                message_id: MessageId::new("m-wal"),
                session_id: sess,
                run_id: None,
                role: "user".to_owned(),
                body_bytes: b"wal".to_vec(),
                media_type: "text/plain".to_owned(),
                skeletal_summary: "wal".to_owned(),
                rationale_text: String::new(),
                is_pinned: false,
                complete: true,
                at_ms: 4_000,
                event_id: EventId::new("ev-wal"),
            })
            .expect("record message");

        let shut_err = store
            .shutdown()
            .expect_err("blocked wal_checkpoint(TRUNCATE) must propagate error");
        assert!(matches!(shut_err, StoreError::Sqlite(_)));
    }

    // 3. Writer thread panic must propagate from shutdown().
    {
        let tmp = TempDir::new().expect("tempdir panic");
        let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
        let write_err = store
            .write_with(|_, _| -> Result<(), StoreError> { panic!("boom in writer") })
            .expect_err("panicking write_with returns ChannelClosed");
        assert!(matches!(write_err, StoreError::ChannelClosed));

        let shut_err = store
            .shutdown()
            .expect_err("shutdown must report writer thread panic");
        assert!(matches!(shut_err, StoreError::WriterPanicked(_)));
    }
}

#[test]
fn high4_fts5_escaping_dedup_and_trigger_sync() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, _w, sess) = setup_base(&store);

    // 1. Insert via record_message with special characters and rationale.
    store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-punct"),
            session_id: sess.clone(),
            run_id: None,
            role: "assistant".to_owned(),
            body_bytes: b"body".to_vec(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "call foo-bar and fn() plus a:b".to_owned(),
            rationale_text: "secret_rationale_alpha".to_owned(),
            is_pinned: false,
            complete: true,
            at_ms: 2_000,
            event_id: EventId::new("ev-punct"),
        })
        .expect("record message");

    for q in ["foo-bar", "fn()", "a:b", "secret_rationale_alpha"] {
        let hits = store
            .search_messages(&SearchMessagesQuery {
                session_id: Some(sess.clone()),
                query: q.to_owned(),
                from_seq: None,
                to_seq: None,
                limit: 10,
            })
            .expect("query with punctuation must succeed");
        assert_eq!(hits.len(), 1, "expected 1 hit for query {q:?}");
        assert_eq!(hits[0].message_id.as_str(), "msg-punct");
    }

    // Punctuation-only / unbalanced quotes must not trigger fts5 syntax error.
    for q in ["", "   ", "---", r#"\""#, "((()))", "AND OR NOT"] {
        let res = store.search_messages(&SearchMessagesQuery {
            session_id: Some(sess.clone()),
            query: q.to_owned(),
            from_seq: None,
            to_seq: None,
            limit: 10,
        });
        assert!(res.is_ok(), "query {q:?} must not fail: {:?}", res);
    }

    // 2. Re-indexing via index_message_search_batch must deduplicate.
    store
        .index_message_search_batch(vec![
            MessageSearchEntry {
                message_id: MessageId::new("msg-punct"),
                session_id: sess.clone(),
                seq: 2,
                skeletal_text: "updated_dedup_token".to_owned(),
                rationale_text: "secret_rationale_beta".to_owned(),
            },
            MessageSearchEntry {
                message_id: MessageId::new("msg-punct"),
                session_id: sess.clone(),
                seq: 2,
                skeletal_text: "updated_dedup_token".to_owned(),
                rationale_text: "secret_rationale_beta".to_owned(),
            },
        ])
        .expect("reindex");
    let dedup_hits = store
        .search_messages(&SearchMessagesQuery {
            session_id: Some(sess.clone()),
            query: "updated_dedup_token".to_owned(),
            from_seq: None,
            to_seq: None,
            limit: 10,
        })
        .expect("search dedup");
    assert_eq!(dedup_hits.len(), 1);

    // 3. Trigger sync: updating message (squashing + pruning thinking) updates message_search,
    //    and deleting message removes it from message_search.
    store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE message SET skeletal_summary = 'squashed_marker', is_squashed = 1, is_thinking_pruned = 1 WHERE id = 'msg-punct'",
                [],
            )?;
            Ok(())
        })
        .expect("squash and prune");
    assert_eq!(
        store
            .search_messages(&SearchMessagesQuery {
                session_id: Some(sess.clone()),
                query: "secret_rationale_beta".to_owned(),
                from_seq: None,
                to_seq: None,
                limit: 10,
            })
            .expect("pruned rationale")
            .len(),
        0
    );
    assert_eq!(
        store
            .search_messages(&SearchMessagesQuery {
                session_id: Some(sess.clone()),
                query: "squashed_marker".to_owned(),
                from_seq: None,
                to_seq: None,
                limit: 10,
            })
            .expect("squashed summary")
            .len(),
        1
    );

    store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM message WHERE id = 'msg-punct'", [])?;
            Ok(())
        })
        .expect("delete message");
    assert_eq!(
        store
            .search_messages(&SearchMessagesQuery {
                session_id: Some(sess),
                query: "squashed_marker".to_owned(),
                from_seq: None,
                to_seq: None,
                limit: 10,
            })
            .expect("deleted message")
            .len(),
        0
    );
}

#[test]
fn medium5_revert_plan_excludes_restored_and_includes_crossing_cut_in_single_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, ws, sess) = setup_base(&store);

    // Prepare fc-cross before checkpoint.
    let g_cross_prep = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-cross"),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/cross.rs".to_owned(),
            path_key: "src/cross.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_owned(),
            event_id: EventId::new("ev-cross-prep"),
            at_ms: 2_000,
        })
        .expect("cross prep");

    let cp1 = store
        .create_checkpoint(CreateCheckpointRequest {
            checkpoint_id: CheckpointId::new("cp-1"),
            session_id: sess.clone(),
            through_seq: 2,
            through_gseq: g_cross_prep,
            epoch_no: 1,
            basis_checkpoint_id: None,
            context_spec_json: json!({}),
            context_hash: "ctx-1".to_owned(),
            file_change_cut: g_cross_prep,
            is_tx_start: true,
            has_applied_writes: false,
            created_at_ms: 2_050,
        })
        .expect("cp1");

    // Simulate fc-cross completing AFTER checkpoint cut (prepared_gseq <= cut, completed_gseq > cut).
    let b_ref = store
        .put_blob(b"cross", "application/octet-stream")
        .expect("put cross blob");
    store
        .write_with({
            let sess = sess.clone();
            move |tx, _root| {
                tx.execute("UPDATE stream SET last_seq = 3 WHERE id = ?1", params![sess.as_str()])?;
                tx.execute(
                    "INSERT INTO event (event_id, stream_id, seq, type, event_version, at_ms, payload_json)
                     VALUES ('ev-cross-done', ?1, 3, 'file.change.completed', 1, 2100, '{}')",
                    params![sess.as_str()],
                )?;
                let done_gseq = tx.last_insert_rowid();
                tx.execute(
                    "UPDATE file_change
                     SET after_exists = 1, after_blob_hash = ?1, after_blake3 = ?1, phase = 'applied', completed_gseq = ?2
                     WHERE id = 'fc-cross'",
                    params![b_ref.blake3, done_gseq],
                )?;
                Ok(())
            }
        })
        .expect("complete fc-cross after cut");

    // Record an applied change and a restored change after cut.
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-applied-after"),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: Some(cp1.clone()),
            path_display: "src/app.rs".to_owned(),
            path_key: "src/app.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"app".to_vec()),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-app-after"),
            at_ms: 2_200,
        })
        .expect("applied after");

    store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-restored-after"),
            workspace_id: ws,
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: Some(cp1.clone()),
            path_display: "src/app.rs".to_owned(),
            path_key: "src/app.rs".to_owned(),
            operation: "delete".to_owned(),
            before_bytes: Some(b"app".to_vec()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "restored".to_owned(),
            event_id: EventId::new("ev-res-after"),
            at_ms: 2_300,
        })
        .expect("restored after");

    let plan = store
        .query_revert_plan(&sess, &cp1, RevertMode::FilesOnly)
        .expect("revert plan");
    let ids: Vec<&str> = plan.file_changes_after.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["fc-applied-after", "fc-cross"]);
}

#[test]
fn medium6_orphan_blob_cleanup_corrupted_file_repair_and_tmp_gc() {
    let tmp = TempDir::new().expect("tempdir");
    let blobs_dir = tmp.path().join("blobs");
    fs::create_dir_all(&blobs_dir).expect("create blobs");
    let stale_tmp = blobs_dir.join(".tmp-stale-999-0");
    fs::write(&stale_tmp, b"partial").expect("write stale tmp");

    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    assert!(!stale_tmp.exists(), "Store::open must clean up .tmp-* files");

    let (_d, ws, sess) = setup_base(&store);

    // Trigger failure AFTER before_bytes (> 32KiB) would be written (e.g., duplicate event_id).
    let big_before = vec![0xABu8; INLINE_BLOB_THRESHOLD + 256];
    let expected_hash = BlobRef::from_bytes(&big_before, "application/octet-stream").blake3;

    let err = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-orphan-test"),
            workspace_id: ws,
            session_id: sess,
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/o.bin".to_owned(),
            path_key: "src/o.bin".to_owned(),
            operation: "delete".to_owned(),
            before_bytes: Some(big_before.clone()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-session-created"), // collides with existing event!
            at_ms: 2_000,
        })
        .expect_err("duplicate event_id must fail and roll back");
    assert!(matches!(err, StoreError::Sqlite(_)));
    assert!(
        !blobs_dir.join(&expected_hash).exists(),
        "rolled-back tx must not leave orphan blob file on disk"
    );

    // Put valid large blob, then corrupt disk file to 0 bytes, then put again -> must repair.
    let big_data = vec![0xCDu8; INLINE_BLOB_THRESHOLD + 512];
    let r1 = store
        .put_blob(&big_data, "application/octet-stream")
        .expect("put valid");
    let blob_path = blobs_dir.join(&r1.blake3);
    assert_eq!(fs::read(&blob_path).expect("read").len(), big_data.len());

    fs::write(&blob_path, b"").expect("corrupt to 0 bytes");
    let r2 = store
        .put_blob(&big_data, "application/octet-stream")
        .expect("re-put must detect 0-byte corruption and repair");
    assert_eq!(r2, r1);
    assert_eq!(fs::read(&blob_path).expect("repaired"), big_data);
    let meta = store.get_blob_meta(&r1.blake3).expect("meta").expect("some");
    assert_eq!(meta.storage, BlobStorageKind::File);
}

#[test]
fn medium7_device_workspace_session_checkpoint_contracts() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

    // 1. register_device updates token_hash, client_kind, and increments auth_revision.
    let dev = DeviceId::new("dev-rot");
    store
        .register_device(
            dev.clone(),
            "first",
            "native",
            "tok-1",
            &[DeviceScope::Read],
            1_000,
        )
        .expect("reg 1");
    store
        .register_device(
            dev.clone(),
            "rotated",
            "web",
            "tok-2",
            &[DeviceScope::Read, DeviceScope::Send],
            2_000,
        )
        .expect("reg 2");
    let (kind, tok, rev): (String, String, i64) = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT client_kind, token_hash, auth_revision FROM device WHERE id = 'dev-rot'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(StoreError::from)
        })
        .expect("read device");
    assert_eq!((kind.as_str(), tok.as_str(), rev), ("web", "tok-2", 2));

    // 2. create_workspace normalizes path_key and rejects conflicting rebind.
    let ws1 = WorkspaceId::new("ws-norm");
    store
        .create_workspace(ws1.clone(), r"D:\MyProj\", r"D:\MyProj\", 1_000)
        .expect("create ws");
    // Re-calling with equivalent path_key is idempotent.
    let equiv = if cfg!(windows) {
        "d:/myproj"
    } else {
        "D:/MyProj"
    };
    store
        .create_workspace(ws1.clone(), "D:/MyProj", equiv, 1_001)
        .expect("idempotent normalized ws");
    // Re-calling same id with different path_key must fail.
    let rebind_err = store
        .create_workspace(ws1.clone(), "D:/Other", "d:/other", 1_002)
        .expect_err("rebind workspace id to different path_key must fail");
    assert!(matches!(rebind_err, StoreError::InvalidArgument(_)));

    // 3. create_session enforces expected_seq.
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
    assert!(matches!(
        seq_err,
        StoreError::RevisionConflict {
            expected_seq: 5,
            actual_seq: 0,
            ..
        }
    ));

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

    // 4. create_checkpoint validates through_gseq matches (session_id, through_seq) and sets tx_start_checkpoint_id.
    let bad_cp = store
        .create_checkpoint(CreateCheckpointRequest {
            checkpoint_id: CheckpointId::new("cp-bad"),
            session_id: sess.clone(),
            through_seq: 1,
            through_gseq: created.result.gseq + 99,
            epoch_no: 1,
            basis_checkpoint_id: None,
            context_spec_json: json!({}),
            context_hash: "h".to_owned(),
            file_change_cut: 0,
            is_tx_start: true,
            has_applied_writes: false,
            created_at_ms: 1_002,
        })
        .expect_err("mismatched through_gseq must fail");
    assert!(matches!(bad_cp, StoreError::InvalidArgument(_)));

    let good_cp = store
        .create_checkpoint(CreateCheckpointRequest {
            checkpoint_id: CheckpointId::new("cp-tx-start"),
            session_id: sess.clone(),
            through_seq: 1,
            through_gseq: created.result.gseq,
            epoch_no: 1,
            basis_checkpoint_id: None,
            context_spec_json: json!({}),
            context_hash: "h".to_owned(),
            file_change_cut: created.result.gseq,
            is_tx_start: true,
            has_applied_writes: false,
            created_at_ms: 1_003,
        })
        .expect("good tx_start checkpoint");
    let (active_cp, tx_start_cp): (Option<String>, Option<String>) = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT active_checkpoint_id, tx_start_checkpoint_id FROM session WHERE id = ?1",
                params![sess.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(StoreError::from)
        })
        .expect("read session checkpoints");
    assert_eq!(active_cp.as_deref(), Some(good_cp.as_str()));
    assert_eq!(tx_start_cp.as_deref(), Some(good_cp.as_str()));
}

#[test]
fn low8_read_pool_panic_recovery_immediate_tx_and_migration_downgrade_guard() {
    // 1. ReadPool recovers from closure panics without leaking connections.
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    for _ in 0..store.read_pool_size() {
        let s = store.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ = s.read_with(|_| -> Result<(), StoreError> {
                panic!("simulated reader panic");
            });
        }));
        assert!(res.is_err());
    }
    let val = store
        .read_with(|conn| {
            conn.query_row("SELECT 42", [], |r| r.get::<_, i64>(0))
                .map_err(StoreError::from)
        })
        .expect("read pool must still serve after panics");
    assert_eq!(val, 42);

    // 2. BEGIN IMMEDIATE prevents SQLITE_BUSY_SNAPSHOT when external writer holds a transaction.
    let db_path = tmp.path().join("database.sqlite");
    let b1 = Arc::new(Barrier::new(2));
    let b1_ext = Arc::clone(&b1);
    let ext_handle = std::thread::spawn(move || {
        let ext = Connection::open(&db_path).expect("open ext");
        ext.execute_batch("PRAGMA busy_timeout = 5000;")
            .expect("busy timeout");
        ext.execute_batch("BEGIN IMMEDIATE;").expect("ext begin immediate");
        ext.execute(
            "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
             VALUES ('ws-ext', 'D:/ext', 'd:/ext', 1)",
            [],
        )
        .expect("ext insert");
        b1_ext.wait();
        std::thread::sleep(Duration::from_millis(120));
        ext.execute_batch("COMMIT;").expect("ext commit");
    });

    b1.wait();
    store
        .write_with(|tx, _| {
            let _cnt: i64 = tx.query_row("SELECT COUNT(*) FROM workspace", [], |r| r.get(0))?;
            std::thread::sleep(Duration::from_millis(150));
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES ('ws-int', 'D:/int', 'd:/int', 2)",
                [],
            )?;
            Ok(())
        })
        .expect("BEGIN IMMEDIATE writer tx must wait cleanly without SQLITE_BUSY_SNAPSHOT");
    ext_handle.join().expect("ext join");

    // 3. apply_migrations_with rejects opening a database with unknown higher migration version.
    let tmp2 = TempDir::new().expect("tempdir 2");
    let mut conn = Connection::open(tmp2.path().join("mig.sqlite")).expect("open");
    let v1 = MIGRATIONS[0];
    let v2 = Migration {
        version: 2,
        sql: "CREATE TABLE future_table (id TEXT PRIMARY KEY);",
    };
    apply_migrations_with(&mut conn, &[v1, v2]).expect("apply v1+v2");
    let downgrade_err = apply_migrations_with(&mut conn, &[v1])
        .expect_err("opening DB with unknown newer migration version must fail");
    assert!(matches!(
        downgrade_err,
        StoreError::UnsupportedMigrationVersion { version: 2 }
    ));
}

#[test]
fn boundary_empty_inputs_rejected_deterministically() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

    assert!(matches!(
        store.register_device(
            DeviceId::new(""),
            "lbl",
            "native",
            "tok",
            &[DeviceScope::Read],
            1
        ),
        Err(StoreError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.register_device(
            DeviceId::new("d1"),
            "lbl",
            "native",
            "   ",
            &[DeviceScope::Read],
            1
        ),
        Err(StoreError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.create_workspace(WorkspaceId::new("w1"), "D:/a", "   ", 1),
        Err(StoreError::InvalidArgument(_))
    ));
    assert!(matches!(
        store.index_message_search_batch(vec![]),
        Ok(0)
    ));
    assert!(matches!(
        store.index_message_search_batch(vec![MessageSearchEntry {
            message_id: MessageId::new(""),
            session_id: SessionId::new("s"),
            seq: 1,
            skeletal_text: "x".to_owned(),
            rationale_text: String::new(),
        }]),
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

#[test]
fn round2_workspace_case_variant_rebind_idempotent_and_file_change_path_key_normalized() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let dev = DeviceId::new("dev-r2");
    store
        .register_device(dev, "d", "native", "tok-r2", &[DeviceScope::Read], 1_000)
        .expect("reg");

    // Seed an unnormalized legacy workspace row directly via SQL.
    store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES ('ws-legacy', 'D:/LegacyProj', 'D:/LegacyProj', 100)",
                [],
            )?;
            Ok(())
        })
        .expect("seed legacy workspace");

    let ws_legacy = WorkspaceId::new("ws-legacy");
    let variant_key = if cfg!(windows) {
        r"d:\legacyproj\"
    } else {
        "D:/LegacyProj/"
    };
    store
        .create_workspace(ws_legacy.clone(), "D:/LegacyProj", variant_key, 200)
        .expect("rebind same workspace with normalized variant must be idempotent");

    let ws_dup = WorkspaceId::new("ws-dup");
    let dup_err = store
        .create_workspace(ws_dup, "D:/LegacyProj", variant_key, 201)
        .expect_err("different workspace id with equivalent normalized path_key must fail");
    assert!(matches!(dup_err, StoreError::InvalidArgument(_)));

    // record_file_change normalizes path_key identically.
    let sess = SessionId::new("sess-r2");
    store
        .create_session(CreateSessionRequest {
            session_id: sess.clone(),
            workspace_id: ws_legacy.clone(),
            title: "r2".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "b".to_owned(),
            model_id: "m".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 210,
            event_id: EventId::new("ev-r2-sess"),
            command: None,
        })
        .expect("create sess");

    store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-norm-key"),
            workspace_id: ws_legacy,
            session_id: sess,
            call_id: None,
            source_checkpoint_id: None,
            path_display: r"Src\Sub\File.rs".to_owned(),
            path_key: r"Src\Sub\File.rs/".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"hello".to_vec()),
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-r2-fc"),
            at_ms: 220,
        })
        .expect("record fc");

    let stored_key: String = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT path_key FROM file_change WHERE id = 'fc-norm-key'",
                [],
                |r| r.get(0),
            )
            .map_err(StoreError::from)
        })
        .expect("query path_key");
    let expected_key = if cfg!(windows) {
        "src/sub/file.rs"
    } else {
        "Src/Sub/File.rs"
    };
    assert_eq!(stored_key, expected_key);
}

#[test]
fn round2_same_length_tampered_blob_repaired_and_rollback_cleans_rewritten_invalid_file() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, ws, sess) = setup_base(&store);

    let data = vec![0x42u8; INLINE_BLOB_THRESHOLD + 256];
    let r1 = store
        .put_blob(&data, "application/octet-stream")
        .expect("put valid blob");
    let blob_path = tmp.path().join("blobs").join(&r1.blake3);

    // 1. Tamper disk file keeping exact same length.
    let mut tampered = data.clone();
    tampered[0] ^= 0xFF;
    assert_eq!(tampered.len(), data.len());
    fs::write(&blob_path, &tampered).expect("tamper same-length");

    // Re-putting must verify blake3 (not just length) and repair disk file.
    let r2 = store
        .put_blob(&data, "application/octet-stream")
        .expect("put must repair same-length tampered blob");
    assert_eq!(r2, r1);
    assert_eq!(fs::read(&blob_path).expect("read repaired"), data);

    // 2. If a corrupted orphan file exists on disk (no DB record), and rewriting it is followed by tx rollback,
    //    the rewritten file must also be cleaned up (not left behind because existed_before was true).
    let orphan_data = vec![0x99u8; INLINE_BLOB_THRESHOLD + 512];
    let orphan_hash = BlobRef::from_bytes(&orphan_data, "application/octet-stream").blake3;
    let orphan_path = tmp.path().join("blobs").join(&orphan_hash);
    fs::write(&orphan_path, vec![0x00u8; orphan_data.len()]).expect("seed same-length corrupt orphan");

    let err = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-corrupt-rb"),
            workspace_id: ws,
            session_id: sess,
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/z.bin".to_owned(),
            path_key: "src/z.bin".to_owned(),
            operation: "delete".to_owned(),
            before_bytes: Some(orphan_data),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-session-created"), // forces rollback after blob write
            at_ms: 2_000,
        })
        .expect_err("colliding event_id must fail and roll back");
    assert!(matches!(err, StoreError::Sqlite(_)));
    assert!(
        !orphan_path.exists(),
        "rewritten invalid disk file must be cleaned up on tx rollback"
    );
}

#[test]
fn round2_index_message_search_batch_dedups_preexisting_multi_duplicates() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, _w, sess) = setup_base(&store);

    // Seed two duplicate rows for the same message_id directly in message_search.
    store
        .write_with({
            let sess = sess.clone();
            move |tx, _| {
                for tag in ["legacy_dup_one", "legacy_dup_two"] {
                    tx.execute(
                        "INSERT INTO message_search (message_id, session_id, seq, skeletal_text, rationale_text)
                         VALUES ('msg-multi-dup', ?1, 2, ?2, 'old_rationale')",
                        params![sess.as_str(), tag],
                    )?;
                }
                Ok(())
            }
        })
        .expect("seed duplicate fts rows");

    let pre_count: i64 = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM message_search WHERE message_id = 'msg-multi-dup'",
                [],
                |r| r.get(0),
            )
            .map_err(StoreError::from)
        })
        .expect("pre count");
    assert_eq!(pre_count, 2);

    store
        .index_message_search_batch(vec![MessageSearchEntry {
            message_id: MessageId::new("msg-multi-dup"),
            session_id: sess.clone(),
            seq: 2,
            skeletal_text: "clean_rebuilt_token".to_owned(),
            rationale_text: "new_rationale".to_owned(),
        }])
        .expect("rebuild message_search");

    let post_count: i64 = store
        .read_with(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM message_search WHERE message_id = 'msg-multi-dup'",
                [],
                |r| r.get(0),
            )
            .map_err(StoreError::from)
        })
        .expect("post count");
    assert_eq!(post_count, 1);

    let hits = store
        .search_messages(&SearchMessagesQuery {
            session_id: Some(sess.clone()),
            query: "clean_rebuilt_token".to_owned(),
            from_seq: None,
            to_seq: None,
            limit: 10,
        })
        .expect("search rebuilt");
    assert_eq!(hits.len(), 1);

    let old_hits = store
        .search_messages(&SearchMessagesQuery {
            session_id: Some(sess),
            query: "legacy_dup_one".to_owned(),
            from_seq: None,
            to_seq: None,
            limit: 10,
        })
        .expect("search old");
    assert!(old_hits.is_empty());
}

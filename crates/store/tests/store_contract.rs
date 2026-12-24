use std::sync::{Arc, Barrier};
use std::time::Instant;

use harness_store::{
    apply_migrations_with, sql_checksum, AppendEventRequest, BlobStorageKind, CreateCheckpointRequest,
    CreateSessionRequest, IdempotentCommand, Migration, RecordFileChangeRequest, RecordMessageRequest, Store,
    StoreConfig, StoreError, INLINE_BLOB_THRESHOLD, MIGRATIONS,
};
use harness_types::{
    BlobRef, ChangeId, CheckpointId, CommandId, DeviceId, DeviceScope, EventId, MessageId, RevertMode, RpcErrorCode,
    SessionId, StreamId, Tier, WorkspaceId,
};
use rusqlite::Connection;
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
    store.create_workspace(workspace_id.clone(), "D:/Harness", "d:/harness", 1_000).expect("create workspace");
    let created = store
        .create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "contract session".to_owned(),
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
    assert_eq!(created.result.seq, 1);

    (device_id, workspace_id, session_id)
}

#[test]
fn migration_idempotent_and_checksum_tamper_rejected() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();

    {
        let store = Store::open(StoreConfig::new(&root)).expect("first open");
        assert!(root.join("database.sqlite").exists());
        assert!(root.join("blobs").is_dir());
        assert!(root.join("exports").is_dir());
        assert_eq!(store.read_pool_size(), 8);

        let (checksum, mode, fk, r_cache, r_temp): (String, String, i64, i64, i64) = store
            .read_with(|conn| {
                let c: String =
                    conn.query_row("SELECT checksum FROM schema_migration WHERE version = 1", [], |r| r.get(0))?;
                let m: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                let f: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                Ok((c, m, f, cache, temp))
            })
            .expect("read pragmas");
        let (w_mode, w_fk, w_sync, w_cache, w_temp): (String, i64, i64, i64, i64) = store
            .write_with(|tx, _| {
                let m: String = tx.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                let f: i64 = tx.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
                let s: i64 = tx.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
                let cache: i64 = tx.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = tx.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                Ok((m, f, s, cache, temp))
            })
            .expect("writer pragmas");
        assert_eq!(checksum, sql_checksum(MIGRATIONS[0].sql));
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(fk, 1);
        assert_eq!(r_cache, -64000);
        assert_eq!(r_temp, 2); // MEMORY = 2
        assert_eq!(w_mode.to_lowercase(), "wal");
        assert_eq!(w_fk, 1);
        assert_eq!(w_sync, 1); // NORMAL = 1
        assert_eq!(w_cache, -64000);
        assert_eq!(w_temp, 2); // MEMORY = 2
        store.shutdown().expect("shutdown");
    }

    // Reopen must be idempotent.
    {
        let store = Store::open(StoreConfig::new(&root)).expect("second open idempotent");
        store.flush().expect("flush");
        store.shutdown().expect("shutdown");
    }

    // Tamper stored checksum in schema_migration.
    {
        let conn = Connection::open(root.join("database.sqlite")).expect("raw open");
        conn.execute("UPDATE schema_migration SET checksum = 'tampered-deadbeef' WHERE version = 1", [])
            .expect("tamper checksum");
    }

    let err = match Store::open(StoreConfig::new(&root)) {
        Ok(_) => panic!("tampered checksum must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, StoreError::MigrationChecksumMismatch { version: 1, .. }));

    // Also verify apply_migrations_with rejects modified SQL text for an applied version.
    let tmp2 = TempDir::new().expect("tempdir 2");
    let mut conn2 = Connection::open(tmp2.path().join("m2.sqlite")).expect("open m2");
    apply_migrations_with(&mut conn2, MIGRATIONS).expect("apply v1");
    let mut altered = MIGRATIONS.to_vec();
    altered[0] = Migration { version: 1, sql: "CREATE TABLE dummy(id TEXT PRIMARY KEY);" };
    let err2 = apply_migrations_with(&mut conn2, &altered).expect_err("altered sql must fail");
    assert!(matches!(err2, StoreError::MigrationChecksumMismatch { version: 1, .. }));
}

#[test]
fn concurrent_command_idempotency_across_8_threads() {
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
fn expected_seq_revision_conflict() {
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

#[test]
fn a_body_stays_readable_when_its_bytes_were_first_stored_under_another_media_type() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(tmp.path())).unwrap();
    store.put_blob(b"same words", "text/plain").unwrap();
    let body = store.put_blob(b"same words", "text/plain; charset=utf-8").unwrap();
    assert_eq!(body.media_type, "text/plain; charset=utf-8", "references keep the type their writer asked for");
    let read = store
        .read_with(|conn| harness_store::blobs::read_verified_blob_with_conn(conn, tmp.path(), &body, 1024))
        .unwrap();
    assert_eq!(read.as_deref(), Some(&b"same words"[..]));
}

#[test]
fn blobs_inline_file_dedup_and_disk_fail_closed() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");

    // 1. Exactly 32 KiB -> inline
    let inline_bytes = vec![0x41u8; INLINE_BLOB_THRESHOLD];
    let inline_ref = store.put_blob(&inline_bytes, "text/plain").expect("put inline blob");
    assert_eq!(inline_ref, BlobRef::from_bytes(&inline_bytes, "text/plain"));
    assert_eq!(inline_ref.rev_short, inline_ref.blake3[..8]);

    let meta_inline = store.get_blob_meta(&inline_ref.blake3).expect("get meta").expect("exists");
    assert_eq!(meta_inline.storage, BlobStorageKind::Inline);
    assert_eq!(meta_inline.relpath, None);
    assert!(!tmp.path().join("blobs").join(&inline_ref.blake3).exists());
    assert_eq!(store.get_blob(&inline_ref.blake3).expect("read inline").expect("bytes"), inline_bytes);

    // 2. 32 KiB + 1 -> file under blobs/<blake3>
    let file_bytes = vec![0x42u8; INLINE_BLOB_THRESHOLD + 1];
    let file_ref = store.put_blob(&file_bytes, "application/octet-stream").expect("put file blob");
    let meta_file = store.get_blob_meta(&file_ref.blake3).expect("get meta").expect("exists");
    assert_eq!(meta_file.storage, BlobStorageKind::File);
    assert_eq!(meta_file.relpath.as_deref(), Some(format!("blobs/{}", file_ref.blake3).as_str()));
    let blob_path = tmp.path().join("blobs").join(&file_ref.blake3);
    assert!(blob_path.exists());
    assert_eq!(store.get_blob(&file_ref.blake3).expect("read file blob").expect("bytes"), file_bytes);

    // No leftover temp files in blobs/.
    let entries: Vec<String> = std::fs::read_dir(tmp.path().join("blobs"))
        .expect("read blobs dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![file_ref.blake3.clone()]);

    // 3. Deduplication: putting identical content again returns same ref and keeps 1 row & 1 file.
    let file_ref_dup = store.put_blob(&file_bytes, "application/octet-stream").expect("put duplicate blob");
    assert_eq!(file_ref_dup, file_ref);
    let blob_count: i64 = store
        .read_with(|conn| conn.query_row("SELECT COUNT(*) FROM blob", [], |r| r.get(0)).map_err(StoreError::from))
        .expect("count blobs");
    assert_eq!(blob_count, 2);

    // 4. Disk space warning (< 2 GiB) & fail-closed (< 1 GiB)
    let tmp_low = TempDir::new().expect("tempdir low");
    let mut cfg_low = StoreConfig::new(tmp_low.path());
    cfg_low.simulated_free_bytes = Some(512 * 1024 * 1024); // 512 MiB < 1 GiB
    let store_low = Store::open(cfg_low).expect("open low-space store");
    let status = store_low.disk_space_status().expect("disk status");
    assert!(status.warning_below_threshold);
    assert!(status.fail_closed);

    let full_err = store_low
        .put_blob(&file_bytes, "application/octet-stream")
        .expect_err("large blob must fail closed under 1 GiB");
    assert!(matches!(full_err, StoreError::StorageFull { .. }));
    assert_eq!(full_err.rpc_code(), RpcErrorCode::StorageFull);
}

#[test]
fn three_way_revert_queries() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, workspace_id, session_id) = setup_base(&store);

    // seq 2: msg1 before checkpoint
    let m1 = store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-1"),
            session_id: session_id.clone(),
            run_id: None,
            role: "user".to_owned(),
            body_bytes: b"hello 1".to_vec(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "hello 1".to_owned(),
            rationale_text: String::new(),
            is_pinned: false,
            complete: true,
            at_ms: 1_100,
            event_id: EventId::new("ev-msg-1"),
        })
        .expect("msg1");
    assert_eq!(m1.seq, 2);

    // seq 3: file_change 1 before checkpoint
    let fc1_gseq = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-1"),
            workspace_id: workspace_id.clone(),
            session_id: session_id.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"v1".to_vec()),
            unified_diff: "+v1".to_owned(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-1"),
            at_ms: 1_200,
        })
        .expect("fc1");

    // Checkpoint 1 at seq=3, file_change_cut = fc1_gseq
    let cp1 = store
        .create_checkpoint(CreateCheckpointRequest {
            checkpoint_id: CheckpointId::new("cp-1"),
            session_id: session_id.clone(),
            through_seq: 3,
            through_gseq: fc1_gseq,
            epoch_no: 1,
            basis_checkpoint_id: None,
            context_spec_json: json!({"v": 1}),
            context_hash: "ctx-hash-1".to_owned(),
            file_change_cut: fc1_gseq,
            is_tx_start: false,
            has_applied_writes: true,
            created_at_ms: 1_250,
        })
        .expect("cp1");

    // seq 4: msg2 after cp1
    let m2 = store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-2"),
            session_id: session_id.clone(),
            run_id: None,
            role: "assistant".to_owned(),
            body_bytes: b"reply 2".to_vec(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "reply 2".to_owned(),
            rationale_text: "plan".to_owned(),
            is_pinned: false,
            complete: true,
            at_ms: 1_300,
            event_id: EventId::new("ev-msg-2"),
        })
        .expect("msg2");
    assert_eq!(m2.seq, 4);

    // seq 5: file_change 2 after cp1
    let fc2_gseq = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-2"),
            workspace_id: workspace_id.clone(),
            session_id: session_id.clone(),
            call_id: None,
            source_checkpoint_id: Some(cp1.clone()),
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "replace".to_owned(),
            before_bytes: Some(b"v1".to_vec()),
            after_bytes: Some(b"v2".to_vec()),
            unified_diff: "-v1
+v2"
            .to_owned(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-2"),
            at_ms: 1_400,
        })
        .expect("fc2");

    // seq 6: msg3 after cp1
    store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-3"),
            session_id: session_id.clone(),
            run_id: None,
            role: "user".to_owned(),
            body_bytes: b"hello 3".to_vec(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "hello 3".to_owned(),
            rationale_text: String::new(),
            is_pinned: false,
            complete: true,
            at_ms: 1_500,
            event_id: EventId::new("ev-msg-3"),
        })
        .expect("msg3");

    // seq 7: file_change 3 after cp1
    let fc3_gseq = store
        .record_file_change(RecordFileChangeRequest {
            change_id: ChangeId::new("fc-3"),
            workspace_id,
            session_id: session_id.clone(),
            call_id: None,
            source_checkpoint_id: Some(cp1.clone()),
            path_display: "src/b.rs".to_owned(),
            path_key: "src/b.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: Some(b"b1".to_vec()),
            unified_diff: "+b1".to_owned(),
            phase: "applied".to_owned(),
            event_id: EventId::new("ev-fc-3"),
            at_ms: 1_600,
        })
        .expect("fc3");

    // 1. ContextOnly
    let ctx_only = store.query_revert_plan(&session_id, &cp1, RevertMode::ContextOnly).expect("context_only");
    assert_eq!(ctx_only.through_seq, 3);
    assert_eq!(ctx_only.messages_after.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["msg-2", "msg-3"]);
    assert_eq!(ctx_only.events_after.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![4, 5, 6, 7]);
    assert!(ctx_only.file_changes_after.is_empty());

    // 2. FilesOnly (ordered newest first for reverse replay)
    let files_only = store.query_revert_plan(&session_id, &cp1, RevertMode::FilesOnly).expect("files_only");
    assert!(files_only.messages_after.is_empty());
    assert!(files_only.events_after.is_empty());
    assert_eq!(files_only.file_changes_after.len(), 2);
    assert_eq!(files_only.file_changes_after[0].id.as_str(), "fc-3");
    assert_eq!(files_only.file_changes_after[0].prepared_gseq, fc3_gseq);
    assert!(!files_only.file_changes_after[0].before_exists);
    assert_eq!(
        files_only.file_changes_after[0].after_blake3.as_deref(),
        Some(BlobRef::from_bytes(b"b1", "application/octet-stream").blake3.as_str())
    );
    assert_eq!(files_only.file_changes_after[1].id.as_str(), "fc-2");
    assert_eq!(files_only.file_changes_after[1].prepared_gseq, fc2_gseq);
    let expected_v1_hash = BlobRef::from_bytes(b"v1", "application/octet-stream").blake3;
    let expected_v2_hash = BlobRef::from_bytes(b"v2", "application/octet-stream").blake3;
    assert_eq!(files_only.file_changes_after[1].before_blake3.as_deref(), Some(expected_v1_hash.as_str()));
    assert_eq!(files_only.file_changes_after[1].after_blake3.as_deref(), Some(expected_v2_hash.as_str()));
    assert_eq!(
        store
            .get_blob(files_only.file_changes_after[1].before_blob_hash.as_deref().expect("before blob"))
            .expect("get v1")
            .as_deref(),
        Some(b"v1".as_slice())
    );

    // 3. Both
    let both = store.query_revert_plan(&session_id, &cp1, RevertMode::Both).expect("both");
    assert_eq!(both.messages_after.len(), 2);
    assert_eq!(both.events_after.len(), 4);
    assert_eq!(both.file_changes_after.len(), 2);
}

/// The search table has no reader, so the store turns the triggers off that fill it. They cost a
/// scan of the whole table for each message.
#[test]
fn message_writes_leave_the_unused_search_table_alone() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, _ws, session_id) = setup_base(&store);

    store
        .record_message(RecordMessageRequest {
            message_id: MessageId::new("msg-1"),
            session_id,
            run_id: None,
            role: "user".to_owned(),
            body_bytes: b"hello".to_vec(),
            media_type: "text/plain".to_owned(),
            skeletal_summary: "hello".to_owned(),
            rationale_text: "plan".to_owned(),
            is_pinned: false,
            complete: true,
            at_ms: 1_100,
            event_id: EventId::new("ev-msg-1"),
        })
        .expect("record message");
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
fn read_pool_concurrency_empty_blob_and_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, _ws, session_id) = setup_base(&store);

    // 0-byte blob must store inline cleanly
    let empty_ref = store.put_blob(b"", "application/octet-stream").expect("empty blob");
    let empty_meta = store.get_blob_meta(&empty_ref.blake3).expect("meta").expect("exists");
    assert_eq!(empty_meta.storage, BlobStorageKind::Inline);
    assert_eq!(store.get_blob(&empty_ref.blake3).expect("read empty"), Some(Vec::new()));

    // 4 concurrent readers sharing 2 read-only connections
    let barrier = Arc::new(Barrier::new(4));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        let sid = session_id.clone();
        readers.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..10 {
                let seq = s.get_stream_last_seq(sid.as_str()).expect("read seq").expect("exists");
                assert_eq!(seq, 1);
            }
        }));
    }
    for r in readers {
        r.join().expect("reader join");
    }

    store.flush().expect("flush");
    store.shutdown().expect("shutdown");

    let after_shutdown = store.put_blob(b"after", "text/plain");
    assert!(matches!(after_shutdown, Err(StoreError::ChannelClosed)));
}

#[test]
fn an_applied_file_change_event_names_the_file_and_counts_its_lines() {
    use harness_store::CompletePreparedFileChangeRequest;

    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);
    let request = |id: &str, phase: &str, diff: &str| RecordFileChangeRequest {
        change_id: ChangeId::new(id),
        workspace_id: ws.clone(),
        session_id: sess.clone(),
        call_id: None,
        source_checkpoint_id: None,
        path_display: "src/App.sql".to_owned(),
        path_key: "src/app.sql".to_owned(),
        operation: "replace".to_owned(),
        before_bytes: Some(b"-- old\nz\n".to_vec()),
        after_bytes: (phase == "applied").then(|| b"++ new\nx\nz\n".to_vec()),
        unified_diff: diff.to_owned(),
        phase: phase.to_owned(),
        event_id: EventId::new(format!("ev-{id}-{phase}")),
        at_ms: 100,
    };
    let event = |id: &str| -> serde_json::Value {
        let id = format!("ev-{id}");
        let raw: String = store
            .read_with(
                move |c| Ok(c.query_row("SELECT payload_json FROM event WHERE event_id=?1", [id], |r| r.get(0))?),
            )
            .expect("event payload");
        serde_json::from_str(&raw).expect("payload json")
    };
    // The edited lines themselves look like the file headers above them.
    let diff = "--- src/App.sql\n+++ src/App.sql\n@@ -1,2 +1,3 @@\n--- old\n+++ new\n+x\n z\n";

    store.record_file_change(request("two-phase", "prepared", "")).expect("prepared");
    assert!(event("two-phase-prepared").get("lines_added").is_none());
    store
        .complete_prepared_file_change(CompletePreparedFileChangeRequest {
            change_id: ChangeId::new("two-phase"),
            session_id: sess.clone(),
            after_bytes: Some(b"++ new\nx\nz\n".to_vec()),
            unified_diff: diff.to_owned(),
            event_id: EventId::new("ev-two-phase-done"),
            at_ms: 101,
        })
        .expect("applied");
    store.record_file_change(request("direct", "applied", diff)).expect("applied in one step");

    for id in ["two-phase-done", "direct-applied"] {
        let event = event(id);
        assert_eq!(event["path"], "src/App.sql", "{id}");
        assert_eq!(event["path_key"], "src/app.sql", "{id}");
        assert_eq!((event["lines_added"].as_u64(), event["lines_removed"].as_u64()), (Some(2), Some(1)), "{id}");
    }
}

#[test]
fn file_change_prepared_lifecycle_and_preflight_status_update() {
    use harness_store::CompletePreparedFileChangeRequest;

    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);

    let chg_apply = ChangeId::new("fc-life-apply");
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: chg_apply.clone(),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/a.rs".to_owned(),
            path_key: "src/a.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_owned(),
            event_id: EventId::new("ev-prep-1"),
            at_ms: 100,
        })
        .expect("record prepared");
    assert_eq!(
        store.get_file_change_status(&chg_apply).expect("get"),
        Some(("prepared".to_owned(), "not_run".to_owned()))
    );

    store
        .complete_prepared_file_change(CompletePreparedFileChangeRequest {
            change_id: chg_apply.clone(),
            session_id: sess.clone(),
            after_bytes: Some(b"hello".to_vec()),
            unified_diff: "+hello".to_owned(),
            event_id: EventId::new("ev-apply-1"),
            at_ms: 101,
        })
        .expect("complete prepared -> applied");
    assert_eq!(
        store.get_file_change_status(&chg_apply).expect("get"),
        Some(("applied".to_owned(), "not_run".to_owned()))
    );

    let updated = store
        .update_file_change_preflight_status(std::slice::from_ref(&chg_apply), "passed")
        .expect("update preflight_status");
    assert_eq!(updated, 1);
    assert_eq!(
        store.get_file_change_status(&chg_apply).expect("get"),
        Some(("applied".to_owned(), "passed".to_owned()))
    );

    let bad_status = store.update_file_change_preflight_status(std::slice::from_ref(&chg_apply), "bogus");
    assert!(matches!(bad_status, Err(StoreError::InvalidArgument(_))));

    // Abort / delete & uncertain transitions from prepared:
    let chg_abort = ChangeId::new("fc-life-abort");
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: chg_abort.clone(),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/b.rs".to_owned(),
            path_key: "src/b.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_owned(),
            event_id: EventId::new("ev-prep-2"),
            at_ms: 102,
        })
        .expect("record abort candidate");
    assert!(store.delete_prepared_file_change(&chg_abort).expect("delete prepared"));
    assert_eq!(store.get_file_change_status(&chg_abort).expect("get"), None);
    let abort_events = store.list_events(sess.as_str(), 0, 100).expect("list events after delete_prepared");
    assert!(abort_events.iter().any(|ev| {
        ev.event_type == "file.change.aborted"
            && ev.payload_json["change_id"] == chg_abort.as_str()
            && ev.payload_json["aborted"] == true
    }));

    let chg_unc = ChangeId::new("fc-life-unc");
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: chg_unc.clone(),
            workspace_id: ws.clone(),
            session_id: sess.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: "src/c.rs".to_owned(),
            path_key: "src/c.rs".to_owned(),
            operation: "create".to_owned(),
            before_bytes: None,
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_owned(),
            event_id: EventId::new("ev-prep-3"),
            at_ms: 103,
        })
        .expect("record uncertain candidate");
    assert!(store
        .mark_prepared_file_change_uncertain(&chg_unc, &sess, &EventId::new("ev-unc-3"), 104)
        .expect("mark uncertain"));
    assert_eq!(
        store.get_file_change_status(&chg_unc).expect("get"),
        Some(("uncertain".to_owned(), "not_run".to_owned()))
    );
    assert_eq!(store.count_file_changes_in_phase(&ws, "prepared").expect("count"), 0);
}

#[test]
fn delete_prepared_file_change_collects_unreferenced_before_blob() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, ws, sess) = setup_base(&store);

    let record = |id: &str, path: &str, before: &[u8], phase: &str, at_ms: i64| {
        store
            .record_file_change(RecordFileChangeRequest {
                change_id: ChangeId::new(id),
                workspace_id: ws.clone(),
                session_id: sess.clone(),
                call_id: None,
                source_checkpoint_id: None,
                path_display: path.to_owned(),
                path_key: path.to_owned(),
                // Before-only rows: a pending replace, or an applied delete.
                operation: if phase == "prepared" { "replace" } else { "delete" }.to_owned(),
                before_bytes: Some(before.to_vec()),
                after_bytes: None,
                unified_diff: String::new(),
                phase: phase.to_owned(),
                event_id: EventId::new(format!("ev-{id}")),
                at_ms,
            })
            .expect("record file change");
    };

    // Unique before snapshot, large enough to be stored as a blob file.
    let unique = vec![b'u'; INLINE_BLOB_THRESHOLD * 4];
    let unique_hash = BlobRef::from_bytes(&unique, "application/octet-stream").blake3;
    record("fc-gc-unique", "src/u.rs", &unique, "prepared", 200);
    let unique_path = tmp.path().join("blobs").join(&unique_hash);
    assert!(store.get_blob_meta(&unique_hash).expect("meta").is_some());
    assert!(unique_path.exists());

    assert!(store.delete_prepared_file_change(&ChangeId::new("fc-gc-unique")).expect("delete prepared"));
    assert!(store.get_blob_meta(&unique_hash).expect("meta").is_none());
    assert!(!unique_path.exists());

    // A before snapshot still referenced by another change must be kept.
    let shared = vec![b's'; INLINE_BLOB_THRESHOLD * 4];
    let shared_hash = BlobRef::from_bytes(&shared, "application/octet-stream").blake3;
    record("fc-gc-keep", "src/s.rs", &shared, "applied", 201);
    record("fc-gc-shared", "src/s2.rs", &shared, "prepared", 202);
    assert!(store.delete_prepared_file_change(&ChangeId::new("fc-gc-shared")).expect("delete prepared"));
    assert!(store.get_blob_meta(&shared_hash).expect("meta").is_some());
    assert!(tmp.path().join("blobs").join(&shared_hash).exists());
}

#[test]
fn evidence_slice_contract_range_bounds_clip_acl_corruption_truncation_and_utf8() {
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).expect("open store");
    let (dev, ws, sess_a) = setup_base(&store);

    // Create second session B in the same workspace
    let sess_b = SessionId::new("sess-contract-b");
    store
        .create_session(CreateSessionRequest {
            session_id: sess_b.clone(),
            workspace_id: ws.clone(),
            title: "Session B".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "claude".to_owned(),
            model_id: "claude-opus".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1005,
            event_id: EventId::new("ev-sess-b-created"),
            command: None,
        })
        .expect("create session B");

    // Same output bytes cannot confer provenance on a different session's JSON metadata.
    let shared = store.put_blob(b"same output", "text/plain").unwrap();
    let other_meta = store
        .put_blob(
            &serde_json::to_vec(&json!({
                "output_ref": shared, "truncated": true,
            }))
            .unwrap(),
            "application/json",
        )
        .unwrap();
    for (suffix, session, refs) in [("a", &sess_a, json!([shared])), ("b", &sess_b, json!([shared, other_meta]))] {
        store
            .append_event_idempotent(
                IdempotentCommand {
                    device_id: dev.clone(),
                    command_id: CommandId::new(format!("cmd-shared-{suffix}")),
                    method: "job.changed".into(),
                    params_hash: format!("shared-{suffix}"),
                    expected_seq: None,
                    created_at_ms: 1006,
                },
                AppendEventRequest {
                    event_id: EventId::new(format!("ev-shared-{suffix}")),
                    stream_id: StreamId::new(session.as_str()),
                    event_type: "job.changed".into(),
                    event_version: 1,
                    at_ms: 1006,
                    operation_id: None,
                    run_id: None,
                    payload_json: json!({"output_refs":refs}),
                },
            )
            .unwrap();
    }
    assert!(!store.read_evidence_slice(sess_a.as_str(), &shared.blake3, 0, None).unwrap().truncated);
    assert!(store.read_evidence_slice(sess_b.as_str(), &shared.blake3, 0, None).unwrap().truncated);

    // 1. Exact range, multi-byte UTF-8 boundary, and truncated=false via output_meta
    let utf8_body = "prefix:你好世界🚀suffix";
    let body_ref = store.put_blob(utf8_body.as_bytes(), "text/plain; charset=utf-8").expect("put utf8 blob");
    let meta_clean = json!({
        "job_id": "job-utf8-1",
        "output_ref": body_ref,
        "max_capture_bytes": 1048576,
        "stdout_truncated": false,
        "stderr_truncated": false,
    });
    let meta_clean_ref =
        store.put_blob(&serde_json::to_vec(&meta_clean).unwrap(), "application/json").expect("put clean meta");

    store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: dev.clone(),
                command_id: CommandId::new("cmd-ev-utf8-1"),
                method: "job.changed".to_owned(),
                params_hash: "h-utf8-1".to_owned(),
                expected_seq: None,
                created_at_ms: 1010,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-job-utf8-1"),
                stream_id: StreamId::new(sess_a.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: 1010,
                operation_id: None,
                run_id: None,
                payload_json: json!({
                    "job_id": "job-utf8-1",
                    "kind": "exec",
                    "state": "succeeded",
                    "output_refs": [body_ref, meta_clean_ref],
                }),
            },
        )
        .expect("append job.changed event");

    // "prefix:" is 7 bytes; "你" is bytes 7..10, "好" is 10..13, "世" is 13..16, "界" is 16..19, "🚀" is 19..23, "suffix" is 23..29.
    // Request limit=11 from offset=0 -> 0..11 lands inside "好" (10..13), must snap back to byte 10 ("prefix:你").
    let s1 = store.read_evidence_slice(sess_a.as_str(), &body_ref.blake3, 0, Some(11)).expect("slice s1");
    assert_eq!(s1.blob_ref, body_ref.blake3);
    assert_eq!(s1.offset, 0);
    assert_eq!(s1.len, 10);
    assert_eq!(s1.total_len, utf8_body.len());
    assert_eq!(s1.text, "prefix:你");
    assert!(!s1.eof);
    assert!(!s1.truncated);
    assert!(!s1.clipped);
    assert_eq!(s1.content_type, "text/plain; charset=utf-8");

    // Continue from s1.offset + s1.len = 10, limit=11 -> 10..21 lands inside "🚀" (19..23), must snap back to byte 19 ("好世界").
    let s2 =
        store.read_evidence_slice(sess_a.as_str(), &body_ref.blake3, s1.offset + s1.len, Some(11)).expect("slice s2");
    assert_eq!(s2.offset, 10);
    assert_eq!(s2.len, 9);
    assert_eq!(s2.text, "好世界");
    assert!(!s2.eof);

    // Continue from 19 to end -> "🚀suffix", eof=true.
    let s3 =
        store.read_evidence_slice(sess_a.as_str(), &body_ref.blake3, s2.offset + s2.len, Some(100)).expect("slice s3");
    assert_eq!(s3.offset, 19);
    assert_eq!(s3.len, 10);
    assert_eq!(s3.text, "🚀suffix");
    assert!(s3.eof);
    assert!(!s3.clipped);

    // Unaligned start offset inside 4-byte emoji "🚀" (bytes 19..23): offset=21 snaps back to 19 without cutting char.
    let s_unaligned =
        store.read_evidence_slice(sess_a.as_str(), &body_ref.blake3, 21, Some(4)).expect("unaligned start slice");
    assert_eq!(s_unaligned.offset, 19);
    assert_eq!(s_unaligned.len, 4);
    assert_eq!(s_unaligned.text, "🚀");

    // 2. Out-of-bounds offset rejected
    let oob_eq = store
        .read_evidence_slice(sess_a.as_str(), &body_ref.blake3, utf8_body.len(), Some(10))
        .expect_err("offset == total_len must fail");
    assert!(oob_eq.to_string().contains("OUT_OF_BOUNDS"));
    let oob_gt = store
        .read_evidence_slice(sess_a.as_str(), &body_ref.blake3, utf8_body.len() + 50, Some(10))
        .expect_err("offset > total_len must fail");
    assert!(oob_gt.to_string().contains("OUT_OF_BOUNDS"));

    // 3. Cross-session unreadable, and error does not leak whether blob exists
    let cross_err = store
        .read_evidence_slice(sess_b.as_str(), &body_ref.blake3, 0, Some(10))
        .expect_err("session B must not read session A evidence");
    let missing_ref_err = store
        .read_evidence_slice(
            sess_b.as_str(),
            "0000000000000000000000000000000000000000000000000000000000000000",
            0,
            Some(10),
        )
        .expect_err("nonexistent ref must fail");
    assert_eq!(
        cross_err.to_string(),
        missing_ref_err.to_string(),
        "cross-session rejection must not leak whether the blob exists"
    );

    // 4. Limit clamping (> 8192 -> clipped: true, len == 8192) and truncated=true via output_meta, plus disk blob corruption/deletion
    let big_body = "A".repeat(40_000); // > 32 KiB -> stored as file blob on disk
    let big_ref = store.put_blob(big_body.as_bytes(), "text/plain; charset=utf-8").expect("put big file blob");
    let meta_trunc = json!({
        "job_id": "job-big-1",
        "output_ref": big_ref,
        "max_capture_bytes": 40000,
        "stdout_truncated": true,
        "stderr_truncated": false,
    });
    let meta_trunc_ref =
        store.put_blob(&serde_json::to_vec(&meta_trunc).unwrap(), "application/json").expect("put trunc meta");

    store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: dev.clone(),
                command_id: CommandId::new("cmd-ev-big-1"),
                method: "job.changed".to_owned(),
                params_hash: "h-big-1".to_owned(),
                expected_seq: None,
                created_at_ms: 1020,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-job-big-1"),
                stream_id: StreamId::new(sess_a.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: 1020,
                operation_id: None,
                run_id: None,
                payload_json: json!({
                    "job_id": "job-big-1",
                    "kind": "exec",
                    "state": "succeeded",
                    "output_refs": [big_ref, meta_trunc_ref],
                }),
            },
        )
        .expect("append big job.changed");

    let clipped_slice =
        store.read_evidence_slice(sess_a.as_str(), &big_ref.blake3, 0, Some(20_000)).expect("read clipped slice");
    assert!(clipped_slice.clipped);
    assert_eq!(clipped_slice.len, 8192);
    assert_eq!(clipped_slice.total_len, 40_000);
    assert!(clipped_slice.truncated);
    assert!(!clipped_slice.eof);

    // 5. Disk blob corruption (is_valid_disk_blob fails) and deletion
    let disk_path = tmp.path().join("blobs").join(&big_ref.blake3);
    assert!(disk_path.exists());
    std::fs::write(&disk_path, "B".repeat(40_000)).expect("corrupt disk blob bytes");
    let corrupt_err = store
        .read_evidence_slice(sess_a.as_str(), &big_ref.blake3, 0, Some(100))
        .expect_err("corrupted disk blob must fail is_valid_disk_blob");
    assert!(corrupt_err.to_string().contains("EVIDENCE_BLOB_CORRUPTED"), "unexpected error: {corrupt_err}");

    std::fs::remove_file(&disk_path).expect("delete disk blob file");
    let missing_file_err = store
        .read_evidence_slice(sess_a.as_str(), &big_ref.blake3, 0, Some(100))
        .expect_err("deleted disk blob must fail");
    assert!(
        matches!(missing_file_err, StoreError::NotFound { entity: "blob_file", .. }),
        "unexpected error: {missing_file_err:?}"
    );
}

#[test]
fn evidence_handle_contract_tail_utf8_bare_blake3_rejected_quota_metering_and_fail_open() {
    use harness_store::{EvidenceAnchor, EvidenceHandleMeta, EvidenceSliceRequest};

    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).expect("open store");
    let (_dev, ws, sess_a) = setup_base(&store);

    let sess_b = SessionId::new("sess-handle-b");
    store
        .create_session(CreateSessionRequest {
            session_id: sess_b.clone(),
            workspace_id: ws.clone(),
            title: "Session B".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "claude".to_owned(),
            model_id: "claude-opus".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1005,
            event_id: EventId::new("ev-sess-b-handle"),
            command: None,
        })
        .expect("create session B");

    let utf8_body = "prefix:你好世界🚀suffix";
    let body_ref = store.put_blob(utf8_body.as_bytes(), "text/plain; charset=utf-8").expect("put utf8 blob");
    let handle_utf8 = store
        .issue_evidence_handle(
            sess_a.as_str(),
            &body_ref.blake3,
            EvidenceHandleMeta {
                captured_bytes: utf8_body.len(),
                stdout_truncated: false,
                stderr_truncated: false,
                stdout_lossy: true,
                stderr_lossy: false,
                streams_merged_not_interleaved: true,
                source_tool: "bash".to_owned(),
            },
        )
        .expect("issue handle_utf8");
    assert!(handle_utf8.starts_with("evh_"));
    assert_ne!(handle_utf8, body_ref.blake3);

    // Tail anchor + UTF-8 forward boundary snap
    let t1 = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &handle_utf8,
            anchor: EvidenceAnchor::Tail,
            offset: 0,
            limit: Some(9),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("tail slice t1");
    assert_eq!(t1.anchor, "tail");
    assert_eq!(t1.slice_start, 23);
    assert_eq!(t1.slice_end, 29);
    assert_eq!(t1.text, "suffix");
    assert!(t1.has_more);
    assert_eq!(t1.next_offset, 6);
    assert!(t1.stdout_lossy);
    assert!(t1.streams_merged_not_interleaved);

    // Bare BLAKE3 rejected as handle
    let bare_err = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &body_ref.blake3,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(10),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect_err("bare BLAKE3 hash must be rejected");
    assert!(bare_err.to_string().contains("opaque session handle"));

    // Cross-session handle rejected without leaking existence
    let cross_err = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_b.as_str(),
            handle: &handle_utf8,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(10),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect_err("session B must not read session A handle");
    let missing_handle_err = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_b.as_str(),
            handle: "evh_000000000000000000000000",
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(10),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect_err("nonexistent handle must fail");
    assert_eq!(cross_err.to_string(), missing_handle_err.to_string());

    // Big file blob: 8 KiB clip, metering, quota, and fail-open on corruption/deletion
    let big_body = "A".repeat(40_000);
    let big_ref = store.put_blob(big_body.as_bytes(), "text/plain; charset=utf-8").expect("put big file blob");
    let handle_big = store
        .issue_evidence_handle(
            sess_a.as_str(),
            &big_ref.blake3,
            EvidenceHandleMeta {
                captured_bytes: big_body.len(),
                stdout_truncated: true,
                stderr_truncated: true,
                stdout_lossy: false,
                stderr_lossy: true,
                streams_merged_not_interleaved: false,
                source_tool: "bash".to_owned(),
            },
        )
        .expect("issue handle_big");

    let clipped = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &handle_big,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(20_000),
            caller: "ptc",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("clipped slice");
    assert!(clipped.clipped);
    assert_eq!(clipped.slice_end - clipped.slice_start, 8192);
    assert!(clipped.stdout_truncated && clipped.stderr_truncated && clipped.stderr_lossy);
    assert!(clipped.available);

    let meter = store.evidence_read_meter(sess_a.as_str()).unwrap().unwrap();
    assert_eq!(meter["total_bytes"].as_u64().unwrap(), 6 + 8192);

    let quota_err = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &handle_big,
            anchor: EvidenceAnchor::Head,
            offset: 8192,
            limit: Some(100),
            caller: "classic",
            max_handle_bytes: Some(8192),
            max_session_bytes: None,
        })
        .expect_err("quota exhausted must reject");
    assert!(quota_err.to_string().contains("QUOTA_EXCEEDED"));

    // Fail-open when disk blob corrupted or deleted
    let disk_path = tmp.path().join("blobs").join(&big_ref.blake3);
    std::fs::write(&disk_path, "B".repeat(40_000)).expect("corrupt disk blob");
    let corrupt_res = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &handle_big,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(100),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("corrupted blob fail-open");
    assert!(!corrupt_res.available);
    assert!(!corrupt_res.has_more);
    assert_eq!(corrupt_res.error_code.as_deref(), Some("EVIDENCE_UNAVAILABLE"));
    assert!(corrupt_res.message.as_deref().unwrap().contains("证据缺失"));

    std::fs::remove_file(&disk_path).expect("delete disk blob");
    let missing_res = store
        .read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess_a.as_str(),
            handle: &handle_big,
            anchor: EvidenceAnchor::Head,
            offset: 0,
            limit: Some(100),
            caller: "classic",
            max_handle_bytes: None,
            max_session_bytes: None,
        })
        .expect("missing blob fail-open");
    assert!(!missing_res.available);
    assert_eq!(missing_res.error_code.as_deref(), Some("EVIDENCE_UNAVAILABLE"));
}

#[test]
fn evidence_slice_quota_smaller_than_next_utf8_char_reports_quota_exceeded() {
    use harness_store::{EvidenceAnchor, EvidenceHandleMeta, EvidenceSliceRequest};

    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = StoreConfig::new(tmp.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).expect("open store");
    let (dev, _ws, sess) = setup_base(&store);

    // 1000 x "中" = 3000 bytes, every character is 3 bytes wide.
    let cjk_body = "中".repeat(1000);
    let body_ref = store.put_blob(cjk_body.as_bytes(), "text/plain; charset=utf-8").expect("put cjk blob");
    let issue = |source: &str| {
        store
            .issue_evidence_handle(
                sess.as_str(),
                &body_ref.blake3,
                EvidenceHandleMeta {
                    captured_bytes: cjk_body.len(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    stdout_lossy: false,
                    stderr_lossy: false,
                    streams_merged_not_interleaved: false,
                    source_tool: source.to_owned(),
                },
            )
            .expect("issue cjk handle")
    };
    let read = |handle: &str, anchor: EvidenceAnchor, offset: usize, limit: Option<usize>| {
        store.read_evidence_slice_by_handle(EvidenceSliceRequest {
            session_id: sess.as_str(),
            handle,
            anchor,
            offset,
            limit,
            caller: "classic",
            max_handle_bytes: Some(10),
            max_session_bytes: None,
        })
    };

    for anchor in [EvidenceAnchor::Head, EvidenceAnchor::Tail] {
        let handle = issue("bash");
        let first = read(&handle, anchor, 0, None).expect("first slice");
        assert_eq!(first.slice_end - first.slice_start, 9);
        assert_eq!(first.next_offset, 9);
        // 1 byte of handle quota left, next character needs 3.
        let err = read(&handle, anchor, first.next_offset, None).expect_err("quota smaller than next char must reject");
        assert!(err.to_string().contains("QUOTA_EXCEEDED"), "{err}");
        // An explicit tiny limit chosen by the caller is still a valid empty page.
        let fresh = issue("bash");
        let tiny = read(&fresh, anchor, 0, Some(2)).expect("tiny caller limit");
        assert!(tiny.text.is_empty());
        assert!(tiny.has_more);
    }

    // Ref path: session quota smaller than the next character.
    store
        .append_event_idempotent(
            IdempotentCommand {
                device_id: dev.clone(),
                command_id: CommandId::new("cmd-ev-cjk-quota"),
                method: "job.changed".to_owned(),
                params_hash: "h-cjk-quota".to_owned(),
                expected_seq: None,
                created_at_ms: 1010,
            },
            AppendEventRequest {
                event_id: EventId::new("ev-job-cjk-quota"),
                stream_id: StreamId::new(sess.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: 1010,
                operation_id: None,
                run_id: None,
                payload_json: json!({
                    "job_id": "job-cjk-quota",
                    "kind": "exec",
                    "state": "succeeded",
                    "output_refs": [body_ref],
                }),
            },
        )
        .expect("append job.changed event");
    let meter = store.evidence_read_meter(sess.as_str()).unwrap().unwrap();
    let used = usize::try_from(meter["total_bytes"].as_u64().unwrap()).unwrap();
    let ref_err = store
        .read_evidence_slice_metered(sess.as_str(), &body_ref.blake3, 0, None, "classic", Some(used + 2))
        .expect_err("ref quota smaller than next char must reject");
    assert!(ref_err.to_string().contains("QUOTA_EXCEEDED"), "{ref_err}");
}

#[test]
fn periodic_checkpoint_retries_when_reader_releases_during_idle() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, _w, sess) = setup_base(&store);
    let wal_path = tmp.path().join("database.sqlite-wal");

    // Pin the WAL before crossing the periodic threshold. No writes follow reader release.
    let reader = Connection::open(tmp.path().join("database.sqlite")).unwrap();
    reader.execute_batch("BEGIN; SELECT count(*) FROM event;").unwrap();
    let payload = json!({"message_id":"m-wal","kind":"text","text":"x".repeat(20_000)}).to_string();
    for i in 0..260 {
        let sid = sess.as_str().to_owned();
        let p = payload.clone();
        store
            .write_with(move |tx, _| {
                let seq: i64 = tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
                tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (seq, &sid))?;
                tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                     VALUES (?1,?2,?3,'message.part',1,?4,'run-wal',?5)",
                    (format!("ev-wal-{i}"), &sid, seq, 1000 + i as i64, &p),
                )?;
                Ok(())
            })
            .expect("append");
    }

    let wal_len = || std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert!(wal_len() >= 2 * 1024 * 1024, "pinned reader must prevent truncation");
    reader.execute_batch("ROLLBACK").unwrap();
    // The retry backs off, and a loaded machine adds to that. Waiting costs nothing when the cut comes early.
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    while wal_len() >= 512 * 1024 && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(wal_len() < 512 * 1024, "idle truncation did not run: {} bytes", wal_len());
    store.shutdown().expect("shutdown");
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
